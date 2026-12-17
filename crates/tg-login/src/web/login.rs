//! The login on the setup page: QR code or phone number, code and two-step password.

use std::sync::Arc;

use serde::Serialize;
use tg_auth::{CodeRequest, CodeToken, QrState, SignInError};
use tg_client::{Client, ClientConfig, SessionStore, TcpNetwork};
use tg_net::{Connector, DcEnvironment};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{App, Failure, settings};
use crate::{Credentials, TgClient, describe, describe_sign_in, text};

/// QR codes shown before the page asks to start again (about ten minutes).
const QR_ROUNDS: u32 = 20;

/// Where a login stands, as the page shows it.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub(crate) enum Step {
    /// Connecting to Telegram.
    Connecting,
    /// Show this QR code (`modules` is `size`×`size` cells, `1` dark) until `expires`.
    Qr {
        /// Cells per side.
        size: usize,
        /// Row-major cells, `'1'` for dark.
        modules: String,
        /// Unix time the code stops working.
        expires: i64,
    },
    /// Waiting for the phone number.
    Phone,
    /// A code was sent; waiting for it.
    Code {
        /// The number as entered, normalised.
        phone: String,
        /// Where the code went: `app`, `sms`, `call`, `email`, ...
        delivery: &'static str,
        #[serde(skip)]
        token: CodeToken,
    },
    /// The account has a two-step password.
    Password {
        /// The password hint, if the account has one.
        hint: Option<String>,
    },
    /// Logged in; the session is saved.
    Done {
        /// Who logged in.
        account: Account,
    },
    /// The login stopped; start again.
    Failed {
        /// Why, for the user.
        message: String,
    },
}

/// The account that logged in.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Account {
    /// Account label (empty for the default account).
    pub(crate) label: String,
    /// Display name.
    pub(crate) name: String,
    /// `@username`, if any.
    pub(crate) username: Option<String>,
    /// Phone number, if visible.
    pub(crate) phone: Option<String>,
    /// Telegram user id.
    pub(crate) id: i64,
}

/// A login in progress.
pub(crate) struct Login {
    /// Distinguishes this login from later ones, so stale tasks do not touch them.
    pub(crate) id: u64,
    pub(crate) client: Arc<TgClient>,
    pub(crate) label: String,
    pub(crate) creds: Credentials,
    pub(crate) step: Step,
    tasks: Vec<JoinHandle<()>>,
}

impl Login {
    /// Stops the background tasks and disconnects (unless the client is kept for chats).
    pub(crate) fn stop(self, disconnect: bool) {
        for t in &self.tasks {
            t.abort();
        }
        if disconnect {
            let client = self.client;
            tokio::spawn(async move { client.disconnect().await });
        }
    }
}

/// Connects a fresh client, with a session restored from `session` when given.
pub(crate) async fn connect(
    app: &App,
    creds: &Credentials,
    label: &str,
    session: Option<&str>,
) -> Result<
    (
        Arc<TgClient>,
        tokio::sync::mpsc::Receiver<tg_mtsender::Incoming>,
    ),
    Failure,
> {
    let env = &app.env;
    let proxy = tg_net::env_proxy::proxy_from_lookup(label, |name| env.get(name))
        .map_err(|e| Failure::bad(e.to_string()))?;
    let dc_env = DcEnvironment::from_flag(env.get("TELEGRAM_TEST_DC").as_deref());
    let memory = tg_session::Store::memory();
    if let Some(s) = session {
        let decoded = tg_session::StringSession::decode(s)
            .map_err(|e| Failure::bad(format!("The saved session cannot be read: {e}")))?;
        let mut dc = tg_session::DcAuth::new(i32::from(decoded.dc_id), decoded.addr, decoded.port);
        dc.auth_key = decoded.auth_key;
        memory
            .import(tg_session::SessionData {
                home_dc: Some(i32::from(decoded.dc_id)),
                dcs: vec![dc],
                ..tg_session::SessionData::default()
            })
            .await
            .map_err(|e| Failure::bad(format!("The saved session cannot be read: {e}")))?;
    }
    let store = SessionStore::new(Arc::new(memory), dc_env);
    let net = TcpNetwork::new(Connector::new(proxy), dc_env, false);
    let mut cfg = ClientConfig::new(creds.api_id);
    cfg.init = crate::init_params(creds.api_id, env);
    #[cfg(test)]
    let (net, store, cfg) = scripted(app, (net, store, cfg)).await?;
    let (client, incoming) = Client::connect(cfg, net, store).await.map_err(|e| {
        if session.is_some() && session_dead(&e) {
            Failure::conflict("The saved session is no longer valid. Log in again.")
        } else {
            Failure::unavailable(format!("Telegram cannot be reached: {e}"))
        }
    })?;
    Ok((Arc::new(client), incoming))
}

/// In tests, the scripted Telegram of the page in place of the network, store and settings
/// (its store holds the key of every data center, so the restored session is not used).
#[cfg(test)]
async fn scripted(
    app: &App,
    parts: (TcpNetwork, SessionStore, ClientConfig),
) -> Result<(TcpNetwork, SessionStore, ClientConfig), Failure> {
    let Some(tg) = &app.telegram else {
        return Err(Failure::unavailable(
            "Telegram cannot be reached: no scripted Telegram in this test",
        ));
    };
    let (_, _, real) = parts;
    let mut cfg = tg_client::testkit::config();
    cfg.init = real.init;
    Ok((
        TcpNetwork::mock(tg.clone()),
        tg_client::testkit::store().await,
        cfg,
    ))
}

/// Whether Telegram refused a request because the session was logged out or its key is gone.
pub(crate) fn session_dead(e: &tg_client::Error) -> bool {
    match e {
        tg_client::Error::Rpc(r) => r.code == 401,
        tg_client::Error::Closed(tg_mtsender::Closed::AuthKeyNotFound) => true,
        _ => false,
    }
}

/// Starts a login with `method` (`qr` or `phone`), replacing any login in progress.
pub(crate) async fn start(
    app: &Arc<App>,
    creds: Credentials,
    label: String,
    qr: bool,
) -> Result<Step, Failure> {
    let id = {
        let mut setup = app.setup.lock().await;
        if let Some(old) = setup.login.take() {
            old.stop(true);
        }
        setup.next_login += 1;
        setup.next_login
    };
    let (client, incoming) = connect(app, &creds, &label, None).await?;
    let scanned = Arc::new(Notify::new());
    let mut tasks = vec![tokio::spawn(crate::watch_login_token(
        incoming,
        Arc::clone(&scanned),
    ))];
    let step = if qr {
        tasks.push(tokio::spawn(qr_rounds(
            Arc::clone(app),
            id,
            Arc::clone(&client),
            creds.clone(),
            scanned,
        )));
        Step::Connecting
    } else {
        Step::Phone
    };
    let mut setup = app.setup.lock().await;
    if setup.next_login != id {
        // A newer login started meanwhile.
        for t in &tasks {
            t.abort();
        }
        return Err(Failure::conflict("Another login was started."));
    }
    setup.login = Some(Login {
        id,
        client,
        label,
        creds,
        step: step.clone(),
        tasks,
    });
    Ok(step)
}

/// Sets the step of login `id`, if it is still the current one.
async fn set_step(app: &App, id: u64, step: Step) {
    let mut setup = app.setup.lock().await;
    if let Some(login) = setup.login.as_mut().filter(|l| l.id == id) {
        login.step = step;
    }
}

/// The QR cells of `url`, row by row.
fn qr_modules(url: &str) -> Option<(usize, String)> {
    let code = qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::Q).ok()?;
    let size = code.width();
    let modules = code
        .to_colors()
        .iter()
        .map(|c| if *c == qrcode::Color::Dark { '1' } else { '0' })
        .collect();
    Some((size, modules))
}

async fn qr_rounds(
    app: Arc<App>,
    id: u64,
    client: Arc<TgClient>,
    creds: Credentials,
    scanned: Arc<Notify>,
) {
    for _ in 0..QR_ROUNDS {
        match tg_auth::qr_export(&client, &creds.api_hash, &[]).await {
            Ok(QrState::Pending(token)) => {
                let Some((size, modules)) = qr_modules(&token.url()) else {
                    set_step(&app, id, failed("The QR code could not be drawn.")).await;
                    return;
                };
                let expires = i64::from(token.expires);
                set_step(
                    &app,
                    id,
                    Step::Qr {
                        size,
                        modules,
                        expires,
                    },
                )
                .await;
                let wait = text::wait_for_expiry(expires, crate::now_millis());
                let _ = tokio::time::timeout(wait, scanned.notified()).await;
            }
            Ok(QrState::LoggedIn(_)) => {
                finish(&app, id).await;
                return;
            }
            Err(SignInError::PasswordRequired) => {
                ask_password(&app, id, &client).await;
                return;
            }
            Err(e) => {
                set_step(
                    &app,
                    id,
                    failed(&describe_sign_in(&e, "auth.exportLoginToken")),
                )
                .await;
                return;
            }
        }
    }
    set_step(
        &app,
        id,
        failed("The QR code expired. Start again to get a new one."),
    )
    .await;
}

fn failed(message: &str) -> Step {
    Step::Failed {
        message: message.to_owned(),
    }
}

async fn ask_password(app: &App, id: u64, client: &TgClient) {
    let hint = match tg_auth::password_token(client).await {
        Ok(p) => p.hint.filter(|h| !h.is_empty()),
        Err(_) => None,
    };
    set_step(app, id, Step::Password { hint }).await;
}

/// The current login, cloned out of the lock: id, client and credentials.
async fn current(app: &App) -> Result<(u64, Arc<TgClient>, Credentials, Step), Failure> {
    let setup = app.setup.lock().await;
    let login = setup
        .login
        .as_ref()
        .ok_or_else(|| Failure::conflict("No login is in progress. Start again."))?;
    Ok((
        login.id,
        Arc::clone(&login.client),
        login.creds.clone(),
        login.step.clone(),
    ))
}

/// The phone number (or a bot token) was entered.
pub(crate) async fn phone(app: &Arc<App>, input: &str) -> Result<Step, Failure> {
    let (id, client, creds, _) = current(app).await?;
    let input = input.trim();
    if input.is_empty() {
        return Err(Failure::bad("Enter your phone number."));
    }
    if text::is_bot_token(input) {
        return match tg_auth::bot_sign_in(&client, input, &creds.api_hash).await {
            Ok(_) => Ok(finish(app, id).await),
            Err(e) => Err(Failure::bad(describe_sign_in(
                &e,
                "auth.importBotAuthorization",
            ))),
        };
    }
    let phone = text::normalize_phone(input);
    match tg_auth::request_code(&client, &phone, &creds.api_hash).await {
        Ok(CodeRequest::Sent(token)) => {
            let step = Step::Code {
                phone: token.phone.clone(),
                delivery: delivery_name(token.delivery),
                token,
            };
            set_step(app, id, step.clone()).await;
            Ok(step)
        }
        Ok(CodeRequest::LoggedIn(_)) => Ok(finish(app, id).await),
        Err(SignInError::Other(tg_client::Error::Rpc(r))) if r.flood_wait_secs().is_some() => {
            Err(Failure::bad(format!(
                "Telegram asks to wait {} before sending another code.",
                wait_text(r.flood_wait_secs().unwrap_or(0))
            )))
        }
        Err(SignInError::Other(tg_client::Error::Rpc(r)))
            if r.message == "PHONE_NUMBER_INVALID" =>
        {
            Err(Failure::bad(
                "This phone number is not valid. Include the country code.",
            ))
        }
        Err(SignInError::Other(tg_client::Error::Rpc(r))) if r.message == "PHONE_NUMBER_BANNED" => {
            Err(Failure::bad("This phone number is banned by Telegram."))
        }
        Err(e) => Err(Failure::bad(describe_sign_in(&e, "auth.sendCode"))),
    }
}

/// The code from the Telegram message was entered.
pub(crate) async fn code(app: &Arc<App>, code: &str) -> Result<Step, Failure> {
    let (id, client, _, step) = current(app).await?;
    let Step::Code { token, .. } = step else {
        return Err(Failure::conflict("No code was requested. Start again."));
    };
    let code: String = code.chars().filter(char::is_ascii_digit).collect();
    if code.is_empty() {
        return Err(Failure::bad("Enter the code Telegram sent you."));
    }
    match tg_auth::sign_in(&client, &token, &code).await {
        Ok(_) => Ok(finish(app, id).await),
        Err(SignInError::PasswordRequired) => {
            ask_password(app, id, &client).await;
            Ok(current(app).await?.3)
        }
        Err(SignInError::InvalidCode) => Err(Failure::bad(
            "That code is not right. Check the newest message from Telegram.",
        )),
        Err(SignInError::CodeExpired) => {
            set_step(app, id, Step::Phone).await;
            Err(Failure::bad(
                "The code has expired. Enter your number again for a new one.",
            ))
        }
        Err(SignInError::SignUpRequired) => Err(Failure::bad(
            "This phone number has no Telegram account. Sign up in the Telegram app first.",
        )),
        Err(e) => Err(Failure::bad(describe_sign_in(&e, "auth.signIn"))),
    }
}

/// The two-step password was entered.
pub(crate) async fn password(app: &Arc<App>, password: &str) -> Result<Step, Failure> {
    let (id, client, _, step) = current(app).await?;
    if !matches!(step, Step::Password { .. }) {
        return Err(Failure::conflict("No password was asked for. Start again."));
    }
    if password.is_empty() {
        return Err(Failure::bad("Enter your password."));
    }
    match tg_auth::check_password(&client, password).await {
        Ok(_) => Ok(finish(app, id).await),
        Err(SignInError::InvalidPassword | SignInError::PasswordRequired) => {
            Err(Failure::bad("That password is not right."))
        }
        Err(e) => Err(Failure::bad(describe_sign_in(&e, "auth.checkPassword"))),
    }
}

/// Stops the login in progress.
pub(crate) async fn cancel(app: &App) {
    let mut setup = app.setup.lock().await;
    if let Some(login) = setup.login.take() {
        login.stop(true);
    }
}

/// Completes login `id`: reads the account, saves the session and returns the final step.
async fn finish(app: &App, id: u64) -> Step {
    let step = match finish_inner(app, id).await {
        Ok(account) => Step::Done { account },
        Err(message) => Step::Failed { message },
    };
    set_step(app, id, step.clone()).await;
    step
}

async fn finish_inner(app: &App, id: u64) -> Result<Account, String> {
    let (client, label, creds) = {
        let setup = app.setup.lock().await;
        let login = setup
            .login
            .as_ref()
            .filter(|l| l.id == id)
            .ok_or_else(|| "The login was cancelled.".to_owned())?;
        (
            Arc::clone(&login.client),
            login.label.clone(),
            login.creds.clone(),
        )
    };
    let me = match client.get_me().await {
        Ok(Some(me)) => me,
        Ok(None) => return Err("Telegram did not authorize the session. Start again.".to_owned()),
        Err(e) => return Err(describe(&e, "users.getUsers")),
    };
    let session = crate::session_string(&client)
        .await
        .ok_or_else(|| "The session has no key for its home data center.".to_owned())?;
    let var = text::env_var_name(&label);
    let api_id = creds.api_id.to_string();
    settings::save(
        app,
        &[
            ("TELEGRAM_API_ID", Some(api_id.as_str())),
            ("TELEGRAM_API_HASH", Some(creds.api_hash.as_str())),
            (var.as_str(), Some(session.as_str())),
        ],
    )
    .await
    .map_err(|e| e.message)?;
    // The page keeps using this client to list chats.
    app.setup.lock().await.chats = Some((label.clone(), Arc::clone(&client)));
    Ok(account_of(label, &me))
}

/// The account record of a logged-in user.
pub(crate) fn account_of(label: String, me: &tl_api::types::User) -> Account {
    Account {
        label,
        name: tg_core::format::person_name(
            me.first_name.as_deref(),
            me.last_name.as_deref(),
            false,
        ),
        username: me.username.clone(),
        phone: me.phone.clone().map(|p| format!("+{p}")),
        id: me.id,
    }
}

const fn delivery_name(d: tg_auth::CodeDelivery) -> &'static str {
    use tg_auth::CodeDelivery as D;
    match d {
        D::App => "app",
        D::Sms | D::FragmentSms => "sms",
        D::Call | D::FlashCall | D::MissedCall => "call",
        D::Email => "email",
        _ => "other",
    }
}

fn wait_text(secs: u32) -> String {
    match secs {
        s if s < 90 => format!("{s} seconds"),
        s if s < 5400 => format!("{} minutes", s.div_ceil(60)),
        s => format!("{} hours", s.div_ceil(3600)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_cells_cover_the_square() {
        let (size, modules) = qr_modules("tg://login?token=abc").unwrap_or_default();
        assert!(size >= 21);
        assert_eq!(modules.len(), size * size);
        assert!(modules.chars().all(|c| c == '0' || c == '1'));
    }

    #[test]
    fn waits_read_naturally() {
        assert_eq!(wait_text(30), "30 seconds");
        assert_eq!(wait_text(600), "10 minutes");
        assert_eq!(wait_text(7200), "2 hours");
    }
}
