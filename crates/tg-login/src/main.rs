//! `telegram-mcp-login`: logs in to Telegram interactively (QR code, phone code with two-step
//! password, or bot token) and prints the session string to put in `.env`. With `--web` it
//! serves a local setup page instead.

// This program is a terminal dialogue: printing to stdout and stderr is how it works.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod args;
mod keychain;
mod term;
mod text;
mod uninstall;
mod web;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tg_auth::{CodeRequest, QrState, QrToken, SignInError};
use tg_client::{Client, ClientConfig, InitParams, SessionStore, TcpNetwork};
use tg_core::secrets;
use tg_mtsender::Incoming;
use tg_net::{Connector, DcEnvironment};
use tg_session::StringSession;
use tl_api::enums;
use tl_api::runtime::Deserializable as _;
use tokio::sync::{Notify, mpsc};
use zeroize::Zeroizing;

use crate::args::{Command, Method};

pub(crate) type TgClient = Client<TcpNetwork, SessionStore>;

/// Why the login stopped early.
#[derive(Debug)]
enum Stop {
    /// The reason was already printed; exit with status 1.
    Exit,
    /// An unexpected failure, printed with the generic "Failed to generate" lines.
    Error(String),
}

impl From<term::Eof> for Stop {
    fn from(e: term::Eof) -> Self {
        Self::Error(e.to_string())
    }
}

/// Process environment first, then the per-user settings file, then `.env` in the working
/// directory, which cannot set accounts, credentials or chat limits while a settings file
/// exists (see [`tg_core::envfile::merge_local`]). Values kept in the system keychain are read
/// from there: at once in the terminal, in the background on the setup page (see
/// [`Self::read_secrets`]).
pub(crate) struct Env {
    /// The files' variables; keychain markers stay until their values are read.
    dotenv: BTreeMap<String, String>,
    /// The values read for the markers in `dotenv`.
    secrets: std::sync::RwLock<BTreeMap<String, String>>,
    /// The settings file, when it exists.
    settings: Option<PathBuf>,
}

impl Env {
    /// Reads the files and the keychain items they name.
    fn load() -> Self {
        let env = Self::files();
        for u in env.read_secrets(&keychain::Helper::new(server_binary())) {
            eprintln!(
                "Warning: {} is kept in the system keychain but cannot be read ({}).",
                u.var, u.reason
            );
        }
        env
    }

    /// Reads the files; the keychain is left for [`Self::read_secrets`].
    fn files() -> Self {
        let read = |path: &Path| {
            std::fs::read_to_string(path).map_or_default(|t| tg_core::envfile::parse(&t))
        };
        let settings =
            tg_core::envfile::user_path(|k| std::env::var(k).ok()).filter(|p| p.is_file());
        let (mut dotenv, ignored) =
            tg_core::envfile::merge_local(settings.as_deref().map(read), read(Path::new(".env")));
        let ignored: Vec<String> = ignored
            .into_iter()
            .filter(|k| std::env::var_os(k).is_none())
            .collect();
        if !ignored.is_empty() {
            eprintln!(
                "Ignoring {} from ./.env: the per-user settings file decides these.",
                ignored.join(", ")
            );
        }
        // The environment wins, so its variables need no keychain lookup.
        dotenv.retain(|k, v| !(secrets::is_marker(v) && std::env::var_os(k).is_some()));
        Self {
            dotenv,
            secrets: std::sync::RwLock::default(),
            settings,
        }
    }

    /// Reads the keychain items the files name from `store` (the server binary, see
    /// [`keychain::Helper`]) and keeps their values. Blocks for as long as the keychain does: on
    /// macOS until the user answers when it asks whether this build of `telegram-mcp` may read
    /// them. Returns what could not be read.
    pub(crate) fn read_secrets(
        &self,
        store: &dyn secrets::SecretStore,
    ) -> Vec<secrets::Unresolved> {
        let mut marked: BTreeMap<String, String> = self
            .dotenv
            .iter()
            .filter(|(_, v)| secrets::is_marker(v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if marked.is_empty() {
            return Vec::new();
        }
        let unresolved = match &self.settings {
            Some(path) => secrets::resolve(&mut marked, path, store),
            None => secrets::resolve(&mut marked, Path::new(".env"), &secrets::NoStore),
        };
        self.secrets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(marked);
        unresolved
    }

    /// Keeps a value the page saved (or forgets it, for `None`), so it is not read again.
    pub(crate) fn remember(&self, name: &str, value: Option<&str>) {
        let mut known = self
            .secrets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match value {
            Some(v) => known.insert(name.to_owned(), v.to_owned()),
            None => known.remove(name),
        };
    }

    /// A secret value read from the keychain, or saved by the page, since the start.
    pub(crate) fn secret(&self, name: &str) -> Option<String> {
        self.secrets
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| match self.dotenv.get(name) {
                Some(v) if secrets::is_marker(v) => self.secret(name),
                other => other.cloned(),
            })
    }
}

/// The telegram-mcp binary next to this one.
pub(crate) fn server_binary() -> PathBuf {
    let name = format!("telegram-mcp{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(&name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

#[derive(Clone)]
pub(crate) struct Credentials {
    pub(crate) api_id: i32,
    pub(crate) api_hash: String,
}

pub(crate) fn credentials(env: &Env) -> Result<Credentials, &'static str> {
    let id = env.get("TELEGRAM_API_ID").filter(|v| !v.is_empty());
    let hash = env.get("TELEGRAM_API_HASH").filter(|v| !v.is_empty());
    let (Some(id), Some(api_hash)) = (id, hash) else {
        return Err(text::MISSING_CREDENTIALS);
    };
    let api_id = id.trim().parse().map_err(|_| text::BAD_API_ID)?;
    Ok(Credentials { api_id, api_hash })
}

/// Device identity overrides (`client_identity_kwargs`).
pub(crate) fn init_params(api_id: i32, env: &Env) -> InitParams {
    let mut p = InitParams::new(api_id);
    let set = |field: &mut String, name: &str| {
        if let Some(v) = env.get(name).filter(|v| !v.is_empty()) {
            *field = v;
        }
    };
    set(&mut p.device_model, "TELEGRAM_DEVICE_MODEL");
    set(&mut p.system_version, "TELEGRAM_SYSTEM_VERSION");
    set(&mut p.app_version, "TELEGRAM_APP_VERSION");
    set(&mut p.lang_code, "TELEGRAM_LANG_CODE");
    set(&mut p.system_lang_code, "TELEGRAM_SYSTEM_LANG_CODE");
    p
}

/// The RPC error explained, naming the request that caused it; the plain message otherwise.
pub(crate) fn describe(e: &tg_client::Error, request: &str) -> String {
    match e {
        tg_client::Error::Rpc(r) => r.display(request),
        other => other.to_string(),
    }
}

pub(crate) fn describe_sign_in(e: &SignInError, request: &str) -> String {
    match e {
        SignInError::Other(e) => describe(e, request),
        other => other.to_string(),
    }
}

pub(crate) fn now_millis() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_millis()).unwrap_or(i128::MAX))
}

/// Whether an update batch carries `updateLoginToken` (a QR code was scanned).
fn has_login_token(updates: &enums::Updates) -> bool {
    let list: &[enums::Update] = match updates {
        enums::Updates::UpdateShort(s) => std::slice::from_ref(&s.update),
        enums::Updates::Combined(c) => &c.updates,
        enums::Updates::Updates(u) => &u.updates,
        _ => &[],
    };
    list.iter().any(|u| matches!(u, enums::Update::LoginToken))
}

/// Drains the home connection's update stream and signals scanned QR codes.
pub(crate) async fn watch_login_token(
    mut incoming: mpsc::Receiver<Incoming>,
    scanned: Arc<Notify>,
) {
    while let Some(event) = incoming.recv().await {
        if let Incoming::Updates(bytes) = event
            && enums::Updates::from_bytes(&bytes).is_ok_and(|u| has_login_token(&u))
        {
            scanned.notify_one();
        }
    }
}

async fn qr_password(client: &TgClient) -> Result<(), Stop> {
    loop {
        let pw =
            term::password("\nTwo-factor authentication enabled. Please enter your password: ")?;
        match tg_auth::check_password(client, &pw).await {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidPassword) => println!("Invalid password, please try again."),
            Err(e) => return Err(Stop::Error(describe_sign_in(&e, "auth.checkPassword"))),
        }
    }
}

fn render_qr(token: &QrToken) {
    println!("{}", text::qr_text(&token.url(), i64::from(token.expires)));
}

async fn qr_login(client: &TgClient, creds: &Credentials, scanned: &Notify) -> Result<(), Stop> {
    let export = async || tg_auth::qr_export(client, &creds.api_hash, &[]).await;
    let mut token = match export().await {
        Ok(QrState::LoggedIn(_)) => return Ok(()),
        Ok(QrState::Pending(t)) => t,
        Err(SignInError::PasswordRequired) => return qr_password(client).await,
        Err(e) => return Err(Stop::Error(describe_sign_in(&e, "auth.exportLoginToken"))),
    };
    render_qr(&token);
    for _ in 0..text::QR_MAX_REFRESHES {
        let wait = text::wait_for_expiry(i64::from(token.expires), now_millis());
        let was_scanned = tokio::time::timeout(wait, scanned.notified()).await.is_ok();
        match export().await {
            Ok(QrState::LoggedIn(_)) => return Ok(()),
            Ok(QrState::Pending(t)) => {
                token = t;
                if !was_scanned {
                    println!("\nQR code expired, here is a fresh one.");
                }
                render_qr(&token);
            }
            Err(SignInError::PasswordRequired) => return qr_password(client).await,
            Err(e) => return Err(Stop::Error(describe_sign_in(&e, "auth.exportLoginToken"))),
        }
    }
    println!("\nQR code expired too many times. Please run the generator again.");
    Err(Stop::Exit)
}

async fn phone_login(client: &TgClient, creds: &Credentials) -> Result<(), Stop> {
    let answer = term::input("Please enter your phone (or bot token): ")?;
    if text::is_bot_token(answer.trim()) {
        return match tg_auth::bot_sign_in(client, answer.trim(), &creds.api_hash).await {
            Ok(_) => Ok(()),
            Err(e) => Err(Stop::Error(describe_sign_in(
                &e,
                "auth.importBotAuthorization",
            ))),
        };
    }
    let phone = text::normalize_phone(&answer);

    let token = match tg_auth::request_code(client, &phone, &creds.api_hash).await {
        Ok(CodeRequest::Sent(t)) => t,
        Ok(CodeRequest::LoggedIn(_)) => return Ok(()),
        Err(SignInError::Other(tg_client::Error::Rpc(r))) if r.flood_wait_secs().is_some() => {
            let secs = r.flood_wait_secs().unwrap_or(0);
            println!("\nFlood wait error; you must wait {secs} seconds before trying again.");
            return Err(Stop::Exit);
        }
        Err(SignInError::Other(tg_client::Error::Rpc(r)))
            if r.message == "PHONE_NUMBER_INVALID" =>
        {
            println!("\nThe phone number is invalid.");
            return Err(Stop::Exit);
        }
        Err(e) => {
            println!(
                "\nError sending code: {}",
                describe_sign_in(&e, "auth.sendCode")
            );
            return Err(Stop::Exit);
        }
    };

    println!(
        "\nTelegram sent the login code {}.",
        text::delivery_hint(token.delivery)
    );
    println!("Enter only the newest code; older codes stop working after a new request.");

    let mut password_needed = false;
    for _ in 0..3 {
        let code = term::input("\nPlease enter the code you received: ")?;
        let code = code.trim();
        if code.is_empty() {
            println!("No code entered, nothing was submitted. Try again.");
            continue;
        }
        match tg_auth::sign_in(client, &token, code).await {
            // A phone without an account is reported by the authorization check that follows.
            Ok(_) | Err(SignInError::SignUpRequired) => return Ok(()),
            Err(SignInError::PasswordRequired) => {
                password_needed = true;
                break;
            }
            Err(SignInError::InvalidCode) => {
                println!("Telegram rejected that code. Check the newest message and try again.");
            }
            Err(SignInError::CodeExpired) => {
                println!("\nThe code has expired. Run the generator again.");
                return Err(Stop::Exit);
            }
            Err(e) => return Err(Stop::Error(describe_sign_in(&e, "auth.signIn"))),
        }
    }
    if !password_needed {
        println!("\nToo many invalid codes. Run the generator again.");
        return Err(Stop::Exit);
    }

    let rule = "=".repeat(60);
    println!("\n{rule}\n{}\n{rule}", text::TWO_FA_BANNER);
    loop {
        let pw = term::password("2FA password: ")?;
        if pw.is_empty() {
            println!("Password cannot be empty. Try again.");
            continue;
        }
        match tg_auth::check_password(client, &pw).await {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidPassword | SignInError::PasswordRequired) => {
                println!("Password not accepted. Try again.");
            }
            Err(e) => return Err(Stop::Error(describe_sign_in(&e, "auth.checkPassword"))),
        }
    }
}

/// The home DC address and auth key as a session string.
pub(crate) async fn session_string(client: &TgClient) -> Option<Zeroizing<String>> {
    let session = client.store().session();
    let home = match client.home_dc().await {
        Some(dc) => dc,
        None => session.home_dc()?,
    };
    let dc = session.dc(home)?;
    let encoded = StringSession {
        dc_id: u8::try_from(dc.dc_id).ok()?,
        addr: dc.addr,
        port: dc.port,
        auth_key: Some(dc.auth_key?),
    }
    .encode();
    (!encoded.is_empty()).then_some(encoded)
}

async fn login(
    client: &TgClient,
    creds: &Credentials,
    method: Method,
    scanned: &Notify,
) -> Result<Zeroizing<String>, Stop> {
    match method {
        Method::Qr => qr_login(client, creds, scanned).await?,
        Method::Phone | Method::Ask => phone_login(client, creds).await?,
    }
    match client.get_me().await {
        Ok(Some(_)) => {}
        Ok(None) => {
            println!("\nError: Telegram did not authorize the session.");
            println!("No session string was saved. Run the generator again.");
            return Err(Stop::Exit);
        }
        Err(e) => return Err(Stop::Error(describe(&e, "users.getUsers"))),
    }
    session_string(client)
        .await
        .ok_or_else(|| Stop::Error("the session has no auth key for its home DC".to_owned()))
}

async fn connect_and_login(
    env: &Env,
    creds: &Credentials,
    label: &str,
    method: Method,
) -> Result<Zeroizing<String>, Stop> {
    let proxy = tg_net::env_proxy::proxy_from_lookup(label, |name| env.get(name))
        .map_err(|e| Stop::Error(e.to_string()))?;
    let dc_env = DcEnvironment::from_flag(env.get("TELEGRAM_TEST_DC").as_deref());
    if dc_env == DcEnvironment::Test {
        println!("Using Telegram's test servers (TELEGRAM_TEST_DC).");
    }
    let store = SessionStore::new(Arc::new(tg_session::Store::memory()), dc_env);
    let net = TcpNetwork::new(Connector::new(proxy), dc_env, false);
    let mut cfg = ClientConfig::new(creds.api_id);
    cfg.init = init_params(creds.api_id, env);
    let (client, incoming) = Client::connect(cfg, net, store)
        .await
        .map_err(|e| Stop::Error(e.to_string()))?;
    let scanned = Arc::new(Notify::new());
    let watcher = tokio::spawn(watch_login_token(incoming, Arc::clone(&scanned)));
    let result = login(&client, creds, method, &scanned).await;
    watcher.abort();
    client.disconnect().await;
    result
}

fn update_env_file(path: &Path, var: &str, value: &str) -> std::io::Result<()> {
    let contents = std::fs::read_to_string(path)?;
    std::fs::write(path, text::update_env_contents(&contents, var, value))
}

/// Ends the process on Ctrl-C, turning terminal echo back on first. The main thread may be
/// blocked reading stdin, so returning from `main` is not possible here.
#[allow(clippy::exit)]
fn interrupted() -> ! {
    term::restore_echo();
    println!();
    std::process::exit(130)
}

fn fail(e: &str) -> ExitCode {
    println!("\nError: {e}");
    println!("Failed to generate session string. Please try again.");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let method = match args::parse(std::env::args().skip(1)) {
        Command::Run(m) => m,
        Command::Web { open } => return web::run(Env::files(), open),
        Command::Uninstall { yes } => return uninstall::run(yes),
        Command::Help(t) => {
            print!("{t}");
            return ExitCode::SUCCESS;
        }
        Command::Usage(t) => {
            eprint!("{t}");
            return ExitCode::from(2);
        }
    };

    let env = Env::load();
    let creds = match credentials(&env) {
        Ok(c) => c,
        Err(msg) => {
            println!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    println!("{}", text::INTRO);

    // Closed stdin falls back to the default label.
    let label =
        term::input("Account label (optional, e.g. 'work', 'personal'; leave empty for default): ")
            .map_or_default(|l| text::canonical_label(&l));

    let method = match method {
        Method::Ask => {
            println!("\nChoose login method:");
            println!("  1) QR code login (recommended -- scan from your Telegram app)");
            println!("  2) Phone number + verification code");
            let answer = match term::input("\nEnter 1 or 2 [default: 1]: ") {
                Ok(a) => a,
                Err(e) => return fail(&e.to_string()),
            };
            match answer.trim() {
                "" | "1" => Method::Qr,
                _ => Method::Phone,
            }
        }
        chosen => chosen,
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return fail(&e.to_string()),
    };
    runtime.spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupted();
        }
    });

    let session = match runtime.block_on(connect_and_login(&env, &creds, &label, method)) {
        Ok(s) => s,
        Err(Stop::Exit) => return ExitCode::FAILURE,
        Err(Stop::Error(e)) => return fail(&e),
    };

    let env_var = text::env_var_name(&label);
    print!("{}", text::success_text(&env_var, &session));

    let choice = term::input(
        "\nWould you like to automatically update your .env file with this session string? (y/N): ",
    )
    .unwrap_or_else(|_| "n".to_owned());
    if choice.to_lowercase() == "y" {
        match update_env_file(Path::new(".env"), &env_var, &session) {
            Ok(()) => println!("\n.env file updated successfully!"),
            Err(e) => {
                println!("\nError updating .env file: {e}");
                println!("Please manually add the session string to your .env file.");
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use tl_api::types;

    use super::*;

    #[test]
    fn login_token_updates() {
        let short = enums::Updates::UpdateShort(Box::new(types::UpdateShort {
            update: enums::Update::LoginToken,
            date: 0,
        }));
        assert!(has_login_token(&short));
        assert!(!has_login_token(&enums::Updates::TooLong));
    }

    #[test]
    fn keychain_values_count_once_read() {
        let env = Env {
            dotenv: tg_core::envfile::parse("TGMCP_TEST_PLAIN=1\nTGMCP_TEST_SECRET=@keychain\n"),
            secrets: std::sync::RwLock::default(),
            settings: None,
        };
        assert_eq!(env.get("TGMCP_TEST_PLAIN").as_deref(), Some("1"));
        // A marker is never a value.
        assert_eq!(env.get("TGMCP_TEST_SECRET"), None);
        env.remember("TGMCP_TEST_SECRET", Some("s"));
        assert_eq!(env.get("TGMCP_TEST_SECRET").as_deref(), Some("s"));
        env.remember("TGMCP_TEST_SECRET", None);
        assert_eq!(env.secret("TGMCP_TEST_SECRET"), None);
        // Without a settings file no item can be named, so nothing is read.
        let unresolved = env.read_secrets(&secrets::NoStore);
        assert_eq!(unresolved.len(), 1);
        assert_eq!(env.get("TGMCP_TEST_SECRET"), None);
    }

    #[test]
    fn credential_messages() {
        let env = |pairs: &[(&str, &str)]| Env {
            dotenv: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            secrets: std::sync::RwLock::default(),
            settings: None,
        };
        // Only meaningful when the test process does not set these variables itself.
        if std::env::var_os("TELEGRAM_API_ID").is_none()
            && std::env::var_os("TELEGRAM_API_HASH").is_none()
        {
            assert_eq!(
                credentials(&env(&[])).err(),
                Some(text::MISSING_CREDENTIALS)
            );
            assert_eq!(
                credentials(&env(&[
                    ("TELEGRAM_API_ID", "12x"),
                    ("TELEGRAM_API_HASH", "h")
                ]))
                .err(),
                Some(text::BAD_API_ID)
            );
            let ok = credentials(&env(&[
                ("TELEGRAM_API_ID", " 42 "),
                ("TELEGRAM_API_HASH", "h"),
            ]));
            assert_eq!(ok.map(|c| (c.api_id, c.api_hash)), Ok((42, "h".to_owned())));
        }
    }
}
