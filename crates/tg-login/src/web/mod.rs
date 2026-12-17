//! `--web`: the setup page, served on 127.0.0.1 for as long as it is in use.
//!
//! The page logs in, saves the session to the settings file, lets the user choose the chats
//! the assistant may use and connects MCP clients. Only this machine can reach it: it listens
//! on the loopback address, answers only requests for its own host name, and every API call
//! carries a token that exists only in the address printed (and opened) at start.

mod chats;
pub(crate) mod clients;
pub(crate) mod config_file;
mod folders;
mod login;
#[cfg(test)]
mod route_tests;
pub(crate) mod settings;
mod update;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tg_core::secrets::SecretStore;
use tl_api::{enums, functions};
use tokio::sync::{Mutex, Notify};

use crate::{Credentials, Env, TgClient, server_binary, text};

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// The page stops after this long without a request.
const IDLE_LIMIT: Duration = Duration::from_hours(1);
/// How long connecting and logging out may each take before the page offers to remove the
/// account locally.
const LOGOUT_LIMIT: Duration = Duration::from_secs(15);

/// A failed request: HTTP status and a message for the user.
#[derive(Debug)]
pub(crate) struct Failure {
    status: StatusCode,
    pub(crate) message: String,
}

impl Failure {
    pub(crate) fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }
    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }
    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: message.into(),
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

type Reply = Result<Json<Value>, Failure>;

/// What the page has done so far.
#[derive(Default)]
pub(crate) struct Setup {
    /// Credentials typed on the page (they win over the environment).
    creds: Option<Credentials>,
    login: Option<login::Login>,
    next_login: u64,
    /// A logged-in client for the chat picker, with its account label.
    chats: Option<(String, Arc<TgClient>)>,
    /// The chat list of the picker, loaded as the user scrolls.
    pager: Option<Arc<chats::Pager>>,
}

/// A lookup of environment variables.
pub(crate) type Vars = Box<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// Shared state of the page.
pub(crate) struct App {
    token: String,
    port: u16,
    pub(crate) env: Env,
    /// The settings file, when one can be named.
    pub(crate) settings: Option<PathBuf>,
    /// The system keychain, through the server binary.
    pub(crate) secrets: Arc<dyn SecretStore>,
    /// Whether the keychain answered at start.
    pub(crate) keychain: bool,
    /// The first read of the saved keychain items (see [`settings::read_secrets`]).
    pub(crate) reading: tokio::sync::watch::Sender<settings::Reading>,
    pub(crate) setup: Mutex<Setup>,
    /// Reads the process environment for client locations (`HOME`, `APPDATA`, `PATH`, ...).
    pub(crate) vars: Vars,
    /// The telegram-mcp binary clients are pointed at.
    pub(crate) server: PathBuf,
    /// Tests reach this scripted Telegram instead; without one every connection fails as if
    /// Telegram were down.
    #[cfg(test)]
    pub(crate) telegram: Option<tg_client::testkit::MockTelegram>,
    last_seen: AtomicU64,
    stop: Notify,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Serves the setup page until the user finishes, presses Ctrl-C or leaves it idle.
pub(crate) fn run(env: Env, open: bool) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            println!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(serve(env, open))
}

async fn serve(env: Env, open: bool) -> ExitCode {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(l) => l,
        Err(e) => {
            println!("Error: the setup page cannot listen on 127.0.0.1: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => {
            println!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut raw = [0u8; 24];
    if getrandom::fill(&mut raw).is_err() {
        println!("Error: no random numbers are available for the page token.");
        return ExitCode::FAILURE;
    }
    let token = hex::encode(raw);
    let settings = tg_core::envfile::user_path(|k| std::env::var(k).ok());
    let secrets: Arc<dyn SecretStore> = Arc::new(crate::keychain::Helper::new(server_binary()));
    let probe = Arc::clone(&secrets);
    let keychain = tokio::task::spawn_blocking(move || probe.available())
        .await
        .unwrap_or(false);
    let app = Arc::new(App {
        token: token.clone(),
        port,
        env,
        settings,
        secrets,
        keychain,
        reading: tokio::sync::watch::Sender::new(settings::Reading::Idle),
        setup: Mutex::new(Setup::default()),
        vars: Box::new(|k| std::env::var_os(k)),
        server: server_binary(),
        #[cfg(test)]
        telegram: None,
        last_seen: AtomicU64::new(now_secs()),
        stop: Notify::new(),
    });

    let url = format!("http://127.0.0.1:{port}/#{token}");
    println!("telegram-mcp setup\n");
    println!("Open this address in your browser to continue:\n\n  {url}\n");
    if open && open_browser(&url) {
        println!("It should have opened by itself.");
    }
    println!("Leave this window open while you use the page. Press Ctrl-C to stop.");

    let router = routes(Arc::clone(&app));
    let watch = Arc::clone(&app);
    let shutdown = async move {
        let idle = async {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let seen = watch.last_seen.load(Ordering::Relaxed);
                if now_secs().saturating_sub(seen) > IDLE_LIMIT.as_secs() {
                    println!("\nThe page was not used for an hour; stopping.");
                    break;
                }
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => println!(),
            () = watch.stop.notified() => println!("\nSetup finished."),
            () = idle => {}
        }
    };
    let served = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await;
    let mut setup = app.setup.lock().await;
    if let Some(l) = setup.login.take() {
        l.stop(true);
    }
    setup.pager = None;
    if let Some((_, client)) = setup.chats.take() {
        client.disconnect().await;
    }
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Opens `url` in the default browser.
fn open_browser(url: &str) -> bool {
    let mut cmd = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

fn routes(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/state", get(state))
        .route("/credentials", post(set_credentials))
        .route("/keychain/read", post(read_keychain))
        .route("/login", get(login_step))
        .route("/login/start", post(login_start))
        .route("/login/phone", post(login_phone))
        .route("/login/code", post(login_code))
        .route("/login/password", post(login_password))
        .route("/login/cancel", post(login_cancel))
        .route("/countries", get(countries))
        .route("/account", post(account))
        .route("/accounts/remove", post(remove_account))
        .route("/chats", post(chats))
        .route("/access", post(set_access))
        .route("/folders", post(set_folders))
        .route("/clients", get(client_list))
        .route("/clients/{id}", post(connect_client))
        .route("/clients/{id}/disconnect", post(disconnect_client))
        .route("/update", get(update_notice))
        .route("/finish", post(finish))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            require_token,
        ));
    Router::new()
        .nest("/api", api)
        .fallback(asset)
        .layer(middleware::from_fn_with_state(Arc::clone(&app), guard))
        .with_state(app)
}

fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Answers only requests addressed to this page (no DNS rebinding) from this page (no
/// cross-site posts).
async fn guard(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let ours = [
        format!("127.0.0.1:{}", app.port),
        format!("localhost:{}", app.port),
    ];
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !ours.iter().any(|o| o == host) {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    if req.method() != Method::GET
        && let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
        && !ours.iter().any(|o| origin == format!("http://{o}"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    app.last_seen.store(now_secs(), Ordering::Relaxed);
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
             connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        ),
    );
    res
}

/// API calls carry the page token.
async fn require_token(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Response {
    let given = headers
        .get("x-setup-token")
        .map_or_default(HeaderValue::as_bytes);
    if same_bytes(given, app.token.as_bytes()) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, Json(json!({ "error": "This page address is out of date. Open the address printed in the terminal." })))
            .into_response()
    }
}

async fn asset(req: Request) -> Response {
    let path = req.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let found = ASSETS.iter().find(|(p, _)| *p == path).or_else(|| {
        // Unknown paths without an extension are routes of the page itself.
        (!path.contains('.'))
            .then(|| ASSETS.iter().find(|(p, _)| *p == "index.html"))
            .flatten()
    });
    match found {
        Some((p, bytes)) => {
            let mut res = Response::new(Body::from(*bytes));
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime(p)));
            res
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "woff2" => "font/woff2",
        "json" => "application/json",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------------------------
// State

/// The credentials to log in with: typed on the page, else from the environment.
async fn credentials(app: &App) -> Option<(Credentials, &'static str)> {
    if let Some(c) = app.setup.lock().await.creds.clone() {
        return Some((c, "page"));
    }
    if let Ok(c) = crate::credentials(&app.env) {
        return Some((c, "saved"));
    }
    bundled_credentials(option_env!("TGMCP_APP_ID"), option_env!("TGMCP_APP_HASH"))
        .map(|c| (c, "app"))
}

fn bundled_credentials(id: Option<&str>, hash: Option<&str>) -> Option<Credentials> {
    let api_id: i32 = id?.trim().parse().ok()?;
    let hash = hash?.trim();
    (api_id > 0 && hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| {
        Credentials {
            api_id,
            api_hash: hash.to_owned(),
        }
    })
}

/// Variables a client entry needs besides the command: the settings file, when it is not the
/// default one.
fn client_env(app: &App) -> Vec<(String, String)> {
    let named = (app.vars)(tg_core::envfile::ENV_FILE_VAR)
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty());
    match (named, &app.settings) {
        (Some(_), Some(path)) => vec![(
            tg_core::envfile::ENV_FILE_VAR.to_owned(),
            path.display().to_string(),
        )],
        _ => Vec::new(),
    }
}

#[derive(Serialize)]
struct AccountView {
    label: String,
}

/// How long `/api/state` waits for the first keychain read, so the page does not flash its
/// notice when no dialog comes up.
const QUICK_READ: Duration = Duration::from_millis(600);

async fn state(State(app): State<Arc<App>>) -> Reply {
    // The page is open: read the saved secrets now, while the user can see why macOS asks.
    settings::read_secrets(&app, false);
    let _ = tokio::time::timeout(QUICK_READ, settings::secrets_read(&app)).await;
    let reading = app.reading.borrow().json();
    let creds = credentials(&app).await;
    let saved = settings::read(&app);
    let accounts: Vec<AccountView> = settings::accounts(&saved)
        .into_iter()
        .map(|label| AccountView { label })
        .collect();
    let login = app
        .setup
        .lock()
        .await
        .login
        .as_ref()
        .map(|l| l.step.clone());
    let server = &app.server;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "settings_file": app.settings.as_ref().map(|p| p.display().to_string()),
        "secrets": settings::backend(&app, &saved),
        "test_dc": tg_net::DcEnvironment::from_flag(app.env.get("TELEGRAM_TEST_DC").as_deref()) == tg_net::DcEnvironment::Test,
        "credentials": creds.as_ref().map(|(c, from)| json!({ "api_id": c.api_id, "from": from })),
        "accounts": accounts,
        "access": settings::access(&saved),
        "folders": folders::saved(&saved),
        "folder_suggestions": folders::suggestions(|k| std::env::var(k).ok()),
        "login": login,
        "server": { "path": server.display().to_string(), "found": server.is_file() },
        "keychain_read": reading,
        "os": std::env::consts::OS,
    })))
}

/// Reads the saved secrets again after the keychain refused.
async fn read_keychain(State(app): State<Arc<App>>) -> Reply {
    settings::read_secrets(&app, true);
    let _ = tokio::time::timeout(QUICK_READ, settings::secrets_read(&app)).await;
    Ok(Json(app.reading.borrow().json()))
}

#[derive(Deserialize)]
struct CredentialsIn {
    api_id: String,
    api_hash: String,
}

async fn set_credentials(State(app): State<Arc<App>>, Json(input): Json<CredentialsIn>) -> Reply {
    let api_id: i32 = input
        .api_id
        .trim()
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| Failure::bad("The API ID is a number, like 1234567."))?;
    let api_hash = input.api_hash.trim().to_ascii_lowercase();
    if api_hash.len() != 32 || !api_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Failure::bad(
            "The API hash is 32 characters of 0-9 and a-f.",
        ));
    }
    app.setup.lock().await.creds = Some(Credentials { api_id, api_hash });
    Ok(Json(json!({ "api_id": api_id, "from": "page" })))
}

// ---------------------------------------------------------------------------------------------
// Login

fn step_json(step: &login::Step) -> Json<Value> {
    Json(serde_json::to_value(step).unwrap_or(Value::Null))
}

async fn login_step(State(app): State<Arc<App>>) -> Reply {
    let step = app
        .setup
        .lock()
        .await
        .login
        .as_ref()
        .map(|l| l.step.clone());
    Ok(Json(step.map_or(Value::Null, |s| {
        serde_json::to_value(s).unwrap_or(Value::Null)
    })))
}

#[derive(Deserialize)]
struct StartIn {
    #[serde(default)]
    label: String,
    method: String,
    /// Log in again to an account that is already saved, replacing its session.
    #[serde(default)]
    replace: bool,
}

async fn login_start(State(app): State<Arc<App>>, Json(input): Json<StartIn>) -> Reply {
    // The saved API hash may still be on its way from the keychain.
    settings::secrets_read(&app).await;
    let (creds, _) = credentials(&app)
        .await
        .ok_or_else(|| Failure::bad("Enter your API ID and hash first."))?;
    let label = text::canonical_label(&input.label);
    if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Failure::bad(
            "Use only letters, digits and _ in the account name.",
        ));
    }
    let saved = settings::read(&app)
        .get(&text::env_var_name(&label))
        .is_some_and(|v| !v.trim().is_empty());
    if input.replace {
        if !saved {
            return Err(Failure::conflict(
                "This account is no longer saved. Add it again.",
            ));
        }
    } else if text::is_reserved_label(&label) {
        return Err(Failure::bad(
            "The name default belongs to the main account. Choose another name.",
        ));
    } else if saved {
        return Err(Failure::conflict(format!(
            "An account named {} is already saved. Use Log in again on it to replace its session.",
            if label.is_empty() { "main" } else { &label }
        )));
    }
    let others = settings::accounts(&settings::read(&app))
        .iter()
        .any(|l| *l != label);
    if others && let Some(message) = mismatch(saved_credentials(&app).await.as_ref(), &creds) {
        return Err(Failure::conflict(message));
    }
    let step = login::start(&app, creds, label, input.method == "qr").await?;
    Ok(step_json(&step))
}

/// The API ID and hash in the settings file; the hash is `None` when it cannot be read.
async fn saved_credentials(app: &App) -> Option<(i32, Option<String>)> {
    let id = settings::read(app)
        .get("TELEGRAM_API_ID")
        .and_then(|v| v.trim().parse().ok())?;
    let hash = settings::value(app, "TELEGRAM_API_HASH")
        .await
        .ok()
        .flatten();
    Some((id, hash))
}

/// Why `creds` cannot be used for one more account: the server uses one API ID and hash for
/// every account, and the saved accounts use `saved`.
fn mismatch(saved: Option<&(i32, Option<String>)>, creds: &Credentials) -> Option<String> {
    let (id, hash) = saved?;
    let same = *id == creds.api_id
        && hash
            .as_deref()
            .is_none_or(|h| h.trim().eq_ignore_ascii_case(&creds.api_hash));
    (!same).then(|| {
        format!(
            "Your saved accounts use the API ID {id}, and telegram-mcp uses one API ID and hash \
             for all accounts. Log in with the same pair (go back and enter it under Developer \
             mode), or remove the other accounts first."
        )
    })
}

#[derive(Deserialize)]
struct TextIn {
    value: String,
}

async fn login_phone(State(app): State<Arc<App>>, Json(input): Json<TextIn>) -> Reply {
    Ok(step_json(&login::phone(&app, &input.value).await?))
}

async fn login_code(State(app): State<Arc<App>>, Json(input): Json<TextIn>) -> Reply {
    Ok(step_json(&login::code(&app, &input.value).await?))
}

async fn login_password(State(app): State<Arc<App>>, Json(input): Json<TextIn>) -> Reply {
    let password = zeroize::Zeroizing::new(input.value);
    Ok(step_json(&login::password(&app, &password).await?))
}

async fn login_cancel(State(app): State<Arc<App>>) -> Reply {
    login::cancel(&app).await;
    Ok(Json(Value::Null))
}

/// Countries with their calling codes and number layouts, and the one Telegram guesses the
/// user is in, for the phone number field.
async fn countries(State(app): State<Arc<App>>) -> Reply {
    let client = {
        let setup = app.setup.lock().await;
        setup.login.as_ref().map(|l| Arc::clone(&l.client))
    }
    .ok_or_else(|| Failure::conflict("No login is in progress. Start again."))?;
    let list = client
        .invoke(&functions::help::GetCountriesList {
            lang_code: "en".to_owned(),
            hash: 0,
        })
        .await
        .map_err(|e| Failure::unavailable(crate::describe(&e, "help.getCountriesList")))?;
    let nearest = match client.invoke(&functions::help::GetNearestDc).await {
        Ok(enums::NearestDc::NearestDc(n)) => Some(n.country),
        _ => None,
    };
    let mut out = Vec::new();
    if let enums::help::CountriesList::CountriesList(list) = list {
        for country in list.countries {
            let enums::help::Country::Country(c) = country else {
                continue;
            };
            if c.hidden {
                continue;
            }
            let codes: Vec<Value> = c
                .country_codes
                .iter()
                .filter_map(|code| match code {
                    enums::help::CountryCode::CountryCode(code) => Some(json!({
                        "code": code.country_code,
                        "prefixes": code.prefixes.clone().unwrap_or_default(),
                        "patterns": code.patterns.clone().unwrap_or_default(),
                    })),
                    _ => None,
                })
                .collect();
            out.push(json!({
                "iso2": c.iso2,
                "name": c.name.unwrap_or(c.default_name),
                "codes": codes,
            }));
        }
    }
    Ok(Json(json!({ "countries": out, "nearest": nearest })))
}

/// Who a saved session belongs to.
async fn account(State(app): State<Arc<App>>, Json(input): Json<LabelIn>) -> Reply {
    let label = text::canonical_label(&input.label);
    let client = chat_client(&app, &label).await?;
    let me = match client.get_me().await {
        Ok(Some(me)) => me,
        Ok(None) => {
            return Err(Failure::conflict(
                "The saved session is no longer valid. Log in again.",
            ));
        }
        Err(e) => return Err(Failure::unavailable(crate::describe(&e, "users.getUsers"))),
    };
    Ok(Json(
        serde_json::to_value(login::account_of(label, &me)).unwrap_or(Value::Null),
    ))
}

#[derive(Deserialize)]
struct LabelIn {
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct RemoveIn {
    #[serde(default)]
    label: String,
    /// Only delete the session here, without logging it out on Telegram.
    #[serde(default)]
    local: bool,
}

/// Logs the account out on Telegram, then deletes its session from the settings file and the
/// keychain. When Telegram cannot be reached nothing is deleted, and the page offers `local`.
async fn remove_account(State(app): State<Arc<App>>, Json(input): Json<RemoveIn>) -> Reply {
    let label = text::canonical_label(&input.label);
    let var = text::env_var_name(&label);
    let client = {
        let mut setup = app.setup.lock().await;
        if setup.pager.as_ref().is_some_and(|p| p.label == label) {
            setup.pager = None;
        }
        if setup.chats.as_ref().is_some_and(|(l, _)| *l == label) {
            setup.chats.take().map(|(_, c)| c)
        } else {
            None
        }
    };
    let logged_out = if input.local {
        Ok(false)
    } else {
        log_out(&app, &label, client.clone()).await
    };
    if let Some(client) = client {
        tokio::spawn(async move { client.disconnect().await });
    }
    let logged_out = logged_out?;
    settings::save(&app, &[(var.as_str(), None)]).await?;
    Ok(Json(json!({ "logged_out": logged_out })))
}

/// Ends the saved session of `label` on Telegram. `Ok(false)` when there is nothing to end: no
/// session is saved, or Telegram no longer accepts it.
async fn log_out(
    app: &Arc<App>,
    label: &str,
    client: Option<Arc<TgClient>>,
) -> Result<bool, Failure> {
    let session = match settings::value(app, &text::env_var_name(label)).await {
        Ok(Some(s)) => zeroize::Zeroizing::new(s),
        Ok(None) | Err(settings::Unreadable::Missing) => return Ok(false),
        Err(settings::Unreadable::Failed(e)) => {
            return Err(Failure::unavailable(format!(
                "The session could not be read from the system keychain ({e}), so it was not \
                 logged out."
            )));
        }
    };
    if tg_session::StringSession::decode(&session).is_err() {
        return Ok(false);
    }
    let client = if let Some(c) = client {
        c
    } else {
        let (creds, _) = credentials(app).await.ok_or_else(|| {
            Failure::unavailable("Without the API ID and hash the session cannot be logged out.")
        })?;
        let connect = login::connect(app, &creds, label, Some(&session));
        match tokio::time::timeout(LOGOUT_LIMIT, connect).await {
            Ok(Ok((client, incoming))) => {
                drain(incoming);
                client
            }
            Ok(Err(e)) if e.status == StatusCode::CONFLICT => return Ok(false),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(not_in_time()),
        }
    };
    let result = tokio::time::timeout(LOGOUT_LIMIT, tg_auth::log_out(&*client)).await;
    {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.disconnect().await });
    }
    match result {
        Ok(Ok(())) => Ok(true),
        Ok(Err(e)) if login::session_dead(&e) => Ok(false),
        Ok(Err(e)) => Err(Failure::unavailable(format!(
            "Telegram could not log the session out: {}",
            crate::describe(&e, "auth.logOut")
        ))),
        Err(_) => Err(not_in_time()),
    }
}

fn not_in_time() -> Failure {
    Failure::unavailable("Telegram did not answer in time, so the session was not logged out.")
}

/// Reads and drops the updates of a client that does not need them.
fn drain(mut incoming: tokio::sync::mpsc::Receiver<tg_mtsender::Incoming>) {
    tokio::spawn(async move { while incoming.recv().await.is_some() {} });
}

// ---------------------------------------------------------------------------------------------
// Chats and access

/// A logged-in client for `label`: the page's own, or one restored from the saved session.
async fn chat_client(app: &Arc<App>, label: &str) -> Result<Arc<TgClient>, Failure> {
    if let Some((l, c)) = app.setup.lock().await.chats.as_ref()
        && l == label
    {
        return Ok(Arc::clone(c));
    }
    let session = match settings::value(app, &text::env_var_name(label)).await {
        Ok(Some(s)) => zeroize::Zeroizing::new(s),
        Ok(None) => return Err(Failure::conflict("Log in first.")),
        Err(settings::Unreadable::Missing) => {
            return Err(Failure::conflict(
                "The saved session is missing from the system keychain. Log in again.",
            ));
        }
        Err(settings::Unreadable::Failed(e)) => {
            return Err(Failure::unavailable(format!(
                "The session could not be read from the system keychain: {e}"
            )));
        }
    };
    let (creds, _) = credentials(app)
        .await
        .ok_or_else(|| Failure::bad("Enter your API ID and hash first."))?;
    let (client, incoming) = login::connect(app, &creds, label, Some(&session)).await?;
    // Updates are not needed here.
    drain(incoming);
    match client.get_me().await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Err(Failure::conflict(
                "The saved session is no longer valid. Log in again.",
            ));
        }
        Err(e) => return Err(Failure::unavailable(crate::describe(&e, "users.getUsers"))),
    }
    let mut setup = app.setup.lock().await;
    if let Some((_, old)) = setup.chats.replace((label.to_owned(), Arc::clone(&client))) {
        tokio::spawn(async move { old.disconnect().await });
    }
    Ok(client)
}

#[derive(Deserialize)]
struct ChatsIn {
    #[serde(default)]
    label: String,
    /// Search text; without it, a page of the chat list.
    #[serde(default)]
    query: String,
    #[serde(default)]
    offset: usize,
}

/// A page of the chat list, or the chats matching `query`.
async fn chats(State(app): State<Arc<App>>, Json(input): Json<ChatsIn>) -> Reply {
    let label = text::canonical_label(&input.label);
    let client = chat_client(&app, &label).await?;
    let pager = {
        let mut setup = app.setup.lock().await;
        let fresh = setup
            .pager
            .as_ref()
            .is_none_or(|p| !p.serves(&label, &client));
        if fresh {
            setup.pager = Some(Arc::new(chats::Pager::start(label.clone(), client)));
        }
        setup.pager.clone()
    }
    .ok_or_else(|| Failure::unavailable("The chat list could not be started."))?;
    let page = if input.query.trim().is_empty() {
        pager.page(input.offset, chats::PAGE).await
    } else {
        pager.search(input.query).await
    }
    .map_err(Failure::unavailable)?;
    Ok(Json(serde_json::to_value(page).unwrap_or(Value::Null)))
}

#[derive(Deserialize)]
struct AccessIn {
    mode: String,
    /// Chat ids, and entries such as `@team` or `-100123:4` as the page received them.
    #[serde(default)]
    chats: Vec<settings::Entry>,
}

async fn set_access(State(app): State<Arc<App>>, Json(input): Json<AccessIn>) -> Reply {
    let changes = settings::access_changes(&settings::read(&app), &input.mode, &input.chats)
        .map_err(Failure::bad)?;
    let changes: Vec<(&str, Option<&str>)> =
        changes.iter().map(|(k, v)| (*k, v.as_deref())).collect();
    settings::save(&app, &changes).await?;
    Ok(Json(settings::access(&settings::read(&app))))
}

#[derive(Deserialize)]
struct FoldersIn {
    folders: Vec<String>,
}

/// Saves the folders the assistant may use; new ones must exist.
async fn set_folders(State(app): State<Arc<App>>, Json(input): Json<FoldersIn>) -> Reply {
    let changes = folders::changes(&settings::read(&app), &input.folders, |k| {
        std::env::var(k).ok()
    })
    .map_err(Failure::bad)?;
    let changes: Vec<(&str, Option<&str>)> =
        changes.iter().map(|(k, v)| (*k, v.as_deref())).collect();
    settings::save(&app, &changes).await?;
    Ok(Json(
        json!({ "folders": folders::saved(&settings::read(&app)) }),
    ))
}

// ---------------------------------------------------------------------------------------------
// Clients

async fn client_list(State(app): State<Arc<App>>) -> Reply {
    let targets = clients::targets(&*app.vars);
    // Each check may run the client's command; they run side by side.
    let tasks: Vec<_> = targets
        .into_iter()
        .map(|t| tokio::spawn(async move { t.view().await }))
        .collect();
    let mut views = Vec::with_capacity(tasks.len());
    for t in tasks {
        if let Ok(v) = t.await {
            views.push(v);
        }
    }
    Ok(Json(json!({
        "clients": views,
        "snippet": clients::snippet(&app.server, &client_env(&app)),
    })))
}

async fn connect_client(State(app): State<Arc<App>>, UrlPath(id): UrlPath<String>) -> Reply {
    let target = clients::targets(&*app.vars)
        .into_iter()
        .find(|t| t.id() == id)
        .ok_or_else(|| Failure::bad("Unknown client."))?;
    let server = &app.server;
    if !server.is_file() {
        return Err(Failure::bad(format!(
            "{} is missing. Keep telegram-mcp next to telegram-mcp-login.",
            server.display()
        )));
    }
    let message = target.connect(server, &client_env(&app)).await?;
    Ok(Json(
        json!({ "message": message, "client": target.view().await }),
    ))
}

async fn disconnect_client(State(app): State<Arc<App>>, UrlPath(id): UrlPath<String>) -> Reply {
    let target = clients::targets(&*app.vars)
        .into_iter()
        .find(|t| t.id() == id)
        .ok_or_else(|| Failure::bad("Unknown client."))?;
    let message = target.disconnect().await?;
    Ok(Json(
        json!({ "message": message, "client": target.view().await }),
    ))
}

/// A newer release, if there is one; the page asks once when it loads.
async fn update_notice(State(app): State<Arc<App>>) -> Reply {
    let found = if update::disabled(app.env.get(update::OPT_OUT).as_deref()) {
        None
    } else {
        update::check(update::LATEST, env!("CARGO_PKG_VERSION"), update::TIMEOUT).await
    };
    Ok(Json(json!({ "update": found })))
}

async fn finish(State(app): State<Arc<App>>) -> Reply {
    app.stop.notify_one();
    Ok(Json(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_app_requires_a_complete_valid_pair() {
        let hash = "a".repeat(32);
        assert!(bundled_credentials(Some("123"), Some(&hash)).is_some());
        assert!(bundled_credentials(None, Some(&hash)).is_none());
        assert!(bundled_credentials(Some("123"), None).is_none());
        assert!(bundled_credentials(Some("-1"), Some(&hash)).is_none());
        assert!(bundled_credentials(Some("123"), Some("invalid")).is_none());
    }

    #[test]
    fn another_account_must_use_the_saved_pair() {
        let creds = |id, hash: &str| Credentials {
            api_id: id,
            api_hash: hash.to_owned(),
        };
        let hash = "a".repeat(32);
        assert_eq!(mismatch(None, &creds(5, &hash)), None);
        assert_eq!(
            mismatch(Some(&(5, Some(hash.clone()))), &creds(5, &hash)),
            None
        );
        assert_eq!(
            mismatch(Some(&(5, Some(hash.to_uppercase()))), &creds(5, &hash)),
            None
        );
        // An unreadable hash compares by the ID alone.
        assert_eq!(mismatch(Some(&(5, None)), &creds(5, &hash)), None);
        assert!(
            mismatch(Some(&(5, Some(hash.clone()))), &creds(6, &hash))
                .is_some_and(|m| m.contains("API ID 5"))
        );
        assert!(mismatch(Some(&(5, Some(hash))), &creds(5, &"b".repeat(32))).is_some());
        assert!(mismatch(Some(&(5, None)), &creds(6, "x")).is_some());
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same_bytes(b"abc", b"abc"));
        assert!(!same_bytes(b"abc", b"abd"));
        assert!(!same_bytes(b"abc", b"ab"));
        assert!(!same_bytes(b"", b"a"));
    }

    #[test]
    fn known_files_get_their_type() {
        assert_eq!(mime("index.html"), "text/html; charset=utf-8");
        assert_eq!(mime("assets/app.js"), "text/javascript; charset=utf-8");
        assert_eq!(mime("x.unknown"), "application/octet-stream");
    }
}
