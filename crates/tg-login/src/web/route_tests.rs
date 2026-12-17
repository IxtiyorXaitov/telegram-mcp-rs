//! The API of the setup page, called through its router. Settings file, client configurations
//! and `PATH` live in a temporary directory, the keychain is kept in memory, and Telegram is
//! either the scripted one of `tg_client::testkit` or unreachable (see `App::telegram`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use tg_client::testkit::{MockTelegram, Reply};
use tg_core::envfile;
use tg_core::secrets::{self, Op, Outcome, SecretStore};
use tokio::sync::Notify;
use tower::ServiceExt as _;

use super::{App, routes, settings};

const TOKEN: &str = "5f0c1e8a9b7d6c5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c";
const PORT: u16 = 48_123;
const HOST: &str = "127.0.0.1:48123";
const HASH: &str = "0123456789abcdef0123456789abcdef";
const OUT_OF_DATE: &str =
    "This page address is out of date. Open the address printed in the terminal.";
const NO_LOGIN: &str = "No login is in progress. Start again.";

/// A keychain in memory that can be told to refuse everything.
#[derive(Default)]
struct Keychain {
    items: Mutex<BTreeMap<String, String>>,
    refuse: AtomicBool,
}

impl SecretStore for Keychain {
    fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
        if self.refuse.load(Ordering::SeqCst) {
            return Outcome::all_failed(ops, "refused");
        }
        let mut items = self.items.lock().unwrap();
        ops.iter()
            .map(|op| match op {
                Op::Probe => Outcome::Value(None),
                Op::Get { account } => Outcome::Value(items.get(account).cloned()),
                Op::Set { account, value } => {
                    items.insert(account.clone(), value.clone());
                    Outcome::Value(None)
                }
                Op::Delete { account } => {
                    items.remove(account);
                    Outcome::Value(None)
                }
            })
            .collect()
    }
}

/// How a test page is set up.
#[derive(Default)]
struct Setup<'a> {
    /// Settings file contents; `None` leaves the file out.
    file: Option<&'a str>,
    /// Keychain items of the settings file: variable and value.
    items: &'a [(&'a str, &'a str)],
    /// No settings file can be named.
    no_settings: bool,
    /// `TELEGRAM_MCP_ENV_FILE` names the settings file.
    named: bool,
    /// The server binary is missing.
    no_server: bool,
    /// The Telegram the page reaches; unreachable without one.
    telegram: Option<MockTelegram>,
}

/// A page on a temporary directory: `home/` is `HOME`, `bin/` is `PATH`, `settings/.env` is
/// the settings file and `server/` holds the server binary.
struct Page {
    dir: tempfile::TempDir,
    app: Arc<App>,
    keychain: Arc<Keychain>,
}

impl Page {
    fn new(file: &str) -> Self {
        Self::with(&Setup {
            file: Some(file),
            ..Setup::default()
        })
    }

    fn with(setup: &Setup<'_>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let home = root.join("home");
        let bin = root.join("bin");
        let settings = root.join("settings").join(".env");
        let server = root
            .join("server")
            .join(format!("telegram-mcp{}", std::env::consts::EXE_SUFFIX));
        for d in [&home, &bin, &root.join("settings"), &root.join("server")] {
            std::fs::create_dir_all(d).unwrap();
        }
        if let Some(text) = setup.file {
            std::fs::write(&settings, text).unwrap();
        }
        if !setup.no_server {
            std::fs::write(&server, "").unwrap();
        }
        let keychain = Arc::new(Keychain::default());
        {
            let mut items = keychain.items.lock().unwrap();
            for (var, value) in setup.items {
                items.insert(secrets::account(&settings, var), (*value).to_owned());
            }
        }
        let mut vars: BTreeMap<&'static str, OsString> = BTreeMap::from([
            ("HOME", home.clone().into_os_string()),
            (
                "APPDATA",
                home.join("AppData").join("Roaming").into_os_string(),
            ),
            ("XDG_CONFIG_HOME", home.join(".config").into_os_string()),
            ("PATH", bin.into_os_string()),
        ]);
        if setup.named {
            vars.insert(envfile::ENV_FILE_VAR, settings.clone().into_os_string());
        }
        let settings = (!setup.no_settings).then_some(settings);
        let env = crate::Env {
            dotenv: envfile::parse(setup.file.unwrap_or_default()),
            secrets: RwLock::default(),
            settings: settings.clone(),
        };
        let app = Arc::new(App {
            token: TOKEN.to_owned(),
            port: PORT,
            env,
            settings,
            secrets: Arc::clone(&keychain) as Arc<dyn SecretStore>,
            keychain: true,
            reading: tokio::sync::watch::Sender::new(settings::Reading::Idle),
            setup: tokio::sync::Mutex::default(),
            vars: Box::new(move |k| vars.get(k).cloned()),
            server,
            telegram: setup.telegram.clone(),
            last_seen: AtomicU64::new(0),
            stop: Notify::new(),
        });
        Self { dir, app, keychain }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn home(&self) -> PathBuf {
        self.root().join("home")
    }

    fn settings_path(&self) -> PathBuf {
        self.root().join("settings").join(".env")
    }

    /// The settings file as written; empty when there is none.
    fn file(&self) -> String {
        std::fs::read_to_string(self.settings_path()).unwrap_or_default()
    }

    fn vars(&self) -> BTreeMap<String, String> {
        envfile::parse(&self.file())
    }

    fn item(&self, var: &str) -> Option<String> {
        let account = secrets::account(&self.settings_path(), var);
        self.keychain.items.lock().unwrap().get(&account).cloned()
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        send(&self.app, call(Method::GET, path, Some(TOKEN), None)).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        send(
            &self.app,
            call(Method::POST, path, Some(TOKEN), Some(&body)),
        )
        .await
    }

    /// Credentials typed on the page.
    async fn type_credentials(&self) {
        let (status, _) = self
            .post(
                "/api/credentials",
                json!({ "api_id": "5", "api_hash": HASH }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Whether no credentials reach the page from the environment or the build.
    async fn without_credentials(&self) -> bool {
        super::credentials(&self.app).await.is_none()
    }
}

/// A request from the page itself, with `token` when given.
fn call(method: Method, path: &str, token: Option<&str>, body: Option<&Value>) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST);
    if let Some(t) = token {
        req = req.header("x-setup-token", t);
    }
    match body {
        Some(v) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    }
}

async fn send(app: &Arc<App>, req: Request<Body>) -> (StatusCode, Value) {
    let res = routes(Arc::clone(app)).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn error(body: &Value) -> &str {
    body["error"].as_str().unwrap_or_default()
}

/// A well-formed session string (its key is made up).
fn session() -> String {
    tg_session::StringSession {
        dc_id: 2,
        addr: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 443,
        auth_key: Some(tg_session::AuthKey::from_bytes([7; 256])),
    }
    .encode()
    .to_string()
}

/// Whether the process environment sets the credentials, which win over the settings file.
fn credentials_in_process_env() -> bool {
    std::env::var_os("TELEGRAM_API_ID").is_some() || std::env::var_os("TELEGRAM_API_HASH").is_some()
}

// ---------------------------------------------------------------------------------------------
// Token, host and origin

/// Every API route, with a body that passes the token check and what it answers then.
fn api_routes() -> Vec<(Method, &'static str, Option<Value>, StatusCode)> {
    let ok = StatusCode::OK;
    let bad = StatusCode::BAD_REQUEST;
    let conflict = StatusCode::CONFLICT;
    vec![
        (Method::GET, "/api/state", None, ok),
        (
            Method::POST,
            "/api/credentials",
            Some(json!({ "api_id": "5", "api_hash": HASH })),
            ok,
        ),
        (Method::POST, "/api/keychain/read", Some(json!({})), ok),
        (Method::GET, "/api/login", None, ok),
        (
            Method::POST,
            "/api/login/start",
            Some(json!({ "label": "default", "method": "phone" })),
            bad,
        ),
        (
            Method::POST,
            "/api/login/phone",
            Some(json!({ "value": "+10000000000" })),
            conflict,
        ),
        (
            Method::POST,
            "/api/login/code",
            Some(json!({ "value": "12345" })),
            conflict,
        ),
        (
            Method::POST,
            "/api/login/password",
            Some(json!({ "value": "secret" })),
            conflict,
        ),
        (Method::POST, "/api/login/cancel", Some(json!({})), ok),
        (Method::GET, "/api/countries", None, conflict),
        (
            Method::POST,
            "/api/account",
            Some(json!({ "label": "nobody" })),
            conflict,
        ),
        (
            Method::POST,
            "/api/accounts/remove",
            Some(json!({ "label": "nobody", "local": true })),
            ok,
        ),
        (
            Method::POST,
            "/api/chats",
            Some(json!({ "label": "nobody" })),
            conflict,
        ),
        (
            Method::POST,
            "/api/access",
            Some(json!({ "mode": "all" })),
            ok,
        ),
        (Method::GET, "/api/clients", None, ok),
        (Method::POST, "/api/clients/unknown", Some(json!({})), bad),
        (Method::POST, "/api/finish", Some(json!({})), ok),
    ]
}

#[tokio::test]
async fn every_api_route_needs_the_page_token() {
    let page = Page::with(&Setup::default());
    let mut same_length = TOKEN.to_owned();
    same_length.pop();
    same_length.push('0');
    let wrong = [
        None,
        Some("wrong"),
        Some(same_length.as_str()),
        TOKEN.get(..TOKEN.len() - 1),
        Some(""),
    ];
    for (method, path, body, _) in api_routes() {
        for token in wrong {
            let (status, answer) =
                send(&page.app, call(method.clone(), path, token, body.as_ref())).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{method} {path} {token:?}"
            );
            assert_eq!(error(&answer), OUT_OF_DATE);
        }
        // The token is read from its header only.
        let query = format!("{path}?token={TOKEN}");
        let (status, _) = send(&page.app, call(method.clone(), &query, None, body.as_ref())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {query}");
    }
    // Nothing was done: no file written, no credentials kept, the page still runs.
    assert!(!page.settings_path().exists());
    assert!(page.app.setup.lock().await.creds.is_none());
    let stopped = tokio::time::timeout(Duration::from_millis(20), page.app.stop.notified()).await;
    assert!(stopped.is_err());

    for (method, path, body, expected) in api_routes() {
        let (status, answer) = send(
            &page.app,
            call(method.clone(), path, Some(TOKEN), body.as_ref()),
        )
        .await;
        assert_eq!(status, expected, "{method} {path}: {answer}");
    }
}

#[tokio::test]
async fn the_page_answers_only_its_own_host_and_origin() {
    let page = Page::new("");
    let with = |host: Option<&str>, origin: Option<&str>, method: Method| {
        let mut req = Request::builder()
            .method(method)
            .uri("/api/access")
            .header("x-setup-token", TOKEN)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(h) = host {
            req = req.header(header::HOST, h);
        }
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        req.body(Body::from(json!({ "mode": "all" }).to_string()))
            .unwrap()
    };
    for host in [
        None,
        Some("example.com"),
        Some("127.0.0.1:1"),
        Some("localhost"),
    ] {
        let (status, _) = send(&page.app, with(host, None, Method::POST)).await;
        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{host:?}");
    }
    for origin in ["http://example.com", "https://127.0.0.1:48123", "null"] {
        let (status, _) = send(&page.app, with(Some(HOST), Some(origin), Method::POST)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
    }
    for (host, origin) in [
        (HOST, None),
        (HOST, Some("http://127.0.0.1:48123")),
        ("localhost:48123", Some("http://localhost:48123")),
        // Either name of the page may post to the other.
        (HOST, Some("http://localhost:48123")),
    ] {
        let (status, _) = send(&page.app, with(Some(host), origin, Method::POST)).await;
        assert_eq!(status, StatusCode::OK, "{host} {origin:?}");
    }

    // Answers are not cached or framed, and the page itself needs no token.
    let req = Request::builder()
        .uri("/")
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap();
    let res = routes(Arc::clone(&page.app)).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let h = res.headers();
    assert_eq!(h[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
    let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    let (status, _) = send(&page.app, call(Method::GET, "/missing.js", None, None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------------------------
// State, credentials and keychain

#[tokio::test]
async fn state_reports_the_saved_settings() {
    let session = session();
    let page = Page::with(&Setup {
        file: Some(
            "# written by hand\nTELEGRAM_API_ID=5\nTELEGRAM_API_HASH=@keychain\n\
             TELEGRAM_SESSION_STRING=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n\
             TELEGRAM_ALLOWED_CHAT_IDS=-100123,@team\n",
        ),
        items: &[
            ("TELEGRAM_API_HASH", HASH),
            ("TELEGRAM_SESSION_STRING", &session),
            ("TELEGRAM_SESSION_STRING_WORK", &session),
        ],
        ..Setup::default()
    });
    let (status, state) = page.get("/api/state").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        state["settings_file"],
        page.settings_path().display().to_string()
    );
    assert_eq!(state["secrets"], "keychain");
    assert_eq!(
        state["accounts"],
        json!([{ "label": "" }, { "label": "work" }])
    );
    assert_eq!(
        state["access"],
        json!({ "mode": "allow", "chats": [-100_123, "@team"] })
    );
    assert_eq!(state["login"], Value::Null);
    assert_eq!(
        state["server"],
        json!({ "path": page.app.server.display().to_string(), "found": true })
    );
    assert_eq!(
        state["keychain_read"],
        json!({ "state": "done", "error": null })
    );
    assert_eq!(state["os"], std::env::consts::OS);
    if !credentials_in_process_env() {
        // The hash came from the keychain.
        assert_eq!(
            state["credentials"],
            json!({ "api_id": 5, "from": "saved" })
        );
    }
}

#[tokio::test]
async fn state_of_a_new_setup() {
    let page = Page::with(&Setup::default());
    let (status, state) = page.get("/api/state").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state["accounts"], json!([]));
    assert_eq!(state["access"], json!({ "mode": "all", "chats": [] }));
    assert_eq!(state["secrets"], "keychain");
    assert_eq!(state["keychain_read"]["state"], "done");
    if page.without_credentials().await {
        assert_eq!(state["credentials"], Value::Null);
    }
    // Plain secrets in the file are reported as kept there.
    let page = Page::new("TELEGRAM_SESSION_STRING=1abc\n");
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["secrets"], "file");
    assert_eq!(state["accounts"], json!([{ "label": "" }]));
    // Without a settings file there is nothing to name.
    let page = Page::with(&Setup {
        no_settings: true,
        no_server: true,
        ..Setup::default()
    });
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["settings_file"], Value::Null);
    assert_eq!(state["server"]["found"], false);
}

#[tokio::test]
async fn credentials_are_checked_and_kept_for_the_page() {
    let page = Page::with(&Setup::default());
    let upper = HASH.to_ascii_uppercase();
    let (status, answer) = page
        .post(
            "/api/credentials",
            json!({ "api_id": " 42 ", "api_hash": format!(" {upper} ") }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({ "api_id": 42, "from": "page" }));
    let kept = page.app.setup.lock().await.creds.clone().unwrap();
    assert_eq!((kept.api_id, kept.api_hash.as_str()), (42, HASH));
    let (_, state) = page.get("/api/state").await;
    assert_eq!(
        state["credentials"],
        json!({ "api_id": 42, "from": "page" })
    );

    let id_message = "The API ID is a number, like 1234567.";
    let hash_message = "The API hash is 32 characters of 0-9 and a-f.";
    let g32 = "g".repeat(32);
    for (id, hash, message) in [
        ("abc", HASH, id_message),
        ("0", HASH, id_message),
        ("-3", HASH, id_message),
        ("", HASH, id_message),
        ("99999999999", HASH, id_message),
        ("5", "abc", hash_message),
        ("5", g32.as_str(), hash_message),
        ("5", HASH.get(..31).unwrap(), hash_message),
    ] {
        let (status, answer) = page
            .post(
                "/api/credentials",
                json!({ "api_id": id, "api_hash": hash }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id} {hash}");
        assert_eq!(error(&answer), message);
    }
    let (status, _) = page
        .post("/api/credentials", json!({ "api_id": "5" }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut req = call(Method::POST, "/api/credentials", Some(TOKEN), None);
    *req.body_mut() = Body::from(json!({ "api_id": "5", "api_hash": HASH }).to_string());
    let (status, _) = send(&page.app, req).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Refused input changes nothing, and typed credentials stay off the disk.
    let kept = page.app.setup.lock().await.creds.clone().unwrap();
    assert_eq!(kept.api_id, 42);
    assert!(!page.settings_path().exists());
}

#[tokio::test]
async fn the_keychain_is_read_again_after_a_refusal() {
    let page = Page::with(&Setup {
        file: Some("TELEGRAM_API_ID=5\nTELEGRAM_API_HASH=@keychain\n"),
        items: &[("TELEGRAM_API_HASH", HASH)],
        ..Setup::default()
    });
    page.keychain.refuse.store(true, Ordering::SeqCst);
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["keychain_read"]["state"], "failed");
    assert!(
        state["keychain_read"]["error"]
            .as_str()
            .unwrap()
            .contains("refused")
    );
    if !credentials_in_process_env() && page.without_credentials().await {
        assert_eq!(state["credentials"], Value::Null);
    }
    let (status, reading) = page.post("/api/keychain/read", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reading["state"], "failed");

    page.keychain.refuse.store(false, Ordering::SeqCst);
    let (status, reading) = page.post("/api/keychain/read", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reading, json!({ "state": "done", "error": null }));
    // Done stays done, even when the keychain would refuse now.
    page.keychain.refuse.store(true, Ordering::SeqCst);
    let (_, reading) = page.post("/api/keychain/read", json!({})).await;
    assert_eq!(reading["state"], "done");
    if !credentials_in_process_env() {
        let (_, state) = page.get("/api/state").await;
        assert_eq!(
            state["credentials"],
            json!({ "api_id": 5, "from": "saved" })
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Login

#[tokio::test]
async fn login_start_checks_the_account_name() {
    let session = session();
    let file =
        format!("TELEGRAM_SESSION_STRING={session}\nTELEGRAM_SESSION_STRING_WORK=@keychain\n");
    let page = Page::with(&Setup {
        file: Some(&file),
        items: &[("TELEGRAM_SESSION_STRING_WORK", &session)],
        ..Setup::default()
    });
    let start = |label: &str, replace: bool| json!({ "label": label, "method": "phone", "replace": replace });
    if page.without_credentials().await {
        let (status, answer) = page.post("/api/login/start", start("new", false)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error(&answer), "Enter your API ID and hash first.");
    }
    page.type_credentials().await;

    let cases = [
        (
            start("a.b", false),
            StatusCode::BAD_REQUEST,
            "Use only letters, digits and _ in the account name.",
        ),
        (
            start(" Default ", false),
            StatusCode::BAD_REQUEST,
            "The name default belongs to the main account. Choose another name.",
        ),
        (
            start("", false),
            StatusCode::CONFLICT,
            "An account named main is already saved. Use Log in again on it to replace its \
             session.",
        ),
        (
            start("Work", false),
            StatusCode::CONFLICT,
            "An account named work is already saved. Use Log in again on it to replace its \
             session.",
        ),
        (
            start("new", true),
            StatusCode::CONFLICT,
            "This account is no longer saved. Add it again.",
        ),
    ];
    for (input, expected, message) in cases {
        let (status, answer) = page.post("/api/login/start", input.clone()).await;
        assert_eq!(status, expected, "{input}");
        assert_eq!(error(&answer), message);
    }
    let (status, _) = page
        .post("/api/login/start", json!({ "label": "new" }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.app.setup.lock().await.login.is_none());
}

#[tokio::test]
async fn login_start_reports_that_telegram_cannot_be_reached() {
    let session = session();
    let page = Page::with(&Setup {
        file: Some("TELEGRAM_SESSION_STRING_WORK=@keychain\n"),
        items: &[("TELEGRAM_SESSION_STRING_WORK", &session)],
        ..Setup::default()
    });
    page.type_credentials().await;
    for input in [
        json!({ "label": "new", "method": "phone" }),
        json!({ "label": "my-team", "method": "qr" }),
        // Logging in again to a saved account passes the name checks.
        json!({ "label": "work", "method": "qr", "replace": true }),
    ] {
        let (status, answer) = page.post("/api/login/start", input.clone()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{input}");
        assert!(
            error(&answer).starts_with("Telegram cannot be reached: "),
            "{answer}"
        );
    }
    let (status, step) = page.get("/api/login").await;
    assert_eq!((status, step), (StatusCode::OK, Value::Null));
    // The saved session was left alone.
    assert_eq!(page.file(), "TELEGRAM_SESSION_STRING_WORK=@keychain\n");
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), Some(session));
}

#[tokio::test]
async fn login_steps_need_a_login_in_progress() {
    let page = Page::new("");
    page.type_credentials().await;
    let (status, step) = page.get("/api/login").await;
    assert_eq!((status, step), (StatusCode::OK, Value::Null));
    for (path, value) in [
        ("/api/login/phone", "+10000000000"),
        ("/api/login/phone", ""),
        ("/api/login/code", "12345"),
        ("/api/login/password", "secret"),
        ("/api/login/password", ""),
    ] {
        let (status, answer) = page.post(path, json!({ "value": value })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert_eq!(error(&answer), NO_LOGIN);
    }
    let (status, answer) = page.get("/api/countries").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error(&answer), NO_LOGIN);
    let (status, _) = page.post("/api/login/phone", json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Cancelling without a login is fine, more than once.
    for _ in 0..2 {
        let (status, answer) = page.post("/api/login/cancel", json!({})).await;
        assert_eq!((status, answer), (StatusCode::OK, Value::Null));
    }
    assert_eq!(page.file(), "");
}

// ---------------------------------------------------------------------------------------------
// Accounts

#[tokio::test]
async fn account_and_chats_need_a_usable_session() {
    let session = session();
    for path in ["/api/account", "/api/chats"] {
        let page = Page::with(&Setup {
            file: Some(
                "TELEGRAM_SESSION_STRING_GONE=@keychain\n\
                 TELEGRAM_SESSION_STRING_BROKEN=not-a-session\n\
                 TELEGRAM_SESSION_STRING_WORK=@keychain\n",
            ),
            items: &[("TELEGRAM_SESSION_STRING_WORK", &session)],
            ..Setup::default()
        });
        let check = async |label: &str, expected: StatusCode| {
            let (status, answer) = page.post(path, json!({ "label": label })).await;
            assert_eq!(status, expected, "{path} {label}: {answer}");
            error(&answer).to_owned()
        };
        assert_eq!(check("nobody", StatusCode::CONFLICT).await, "Log in first.");
        assert_eq!(
            check("gone", StatusCode::CONFLICT).await,
            "The saved session is missing from the system keychain. Log in again."
        );
        if page.without_credentials().await {
            assert_eq!(
                check("work", StatusCode::BAD_REQUEST).await,
                "Enter your API ID and hash first."
            );
        }
        page.type_credentials().await;
        assert!(
            check("broken", StatusCode::BAD_REQUEST)
                .await
                .starts_with("The saved session cannot be read: ")
        );
        assert!(
            check("Work", StatusCode::BAD_GATEWAY)
                .await
                .starts_with("Telegram cannot be reached: ")
        );
        page.keychain.refuse.store(true, Ordering::SeqCst);
        assert_eq!(
            check("gone", StatusCode::BAD_GATEWAY).await,
            "The session could not be read from the system keychain: refused"
        );
        assert!(page.app.setup.lock().await.chats.is_none());
    }
}

#[tokio::test]
async fn an_account_is_removed_locally() {
    let session = session();
    let page = Page::with(&Setup {
        file: Some(
            "# accounts\nTELEGRAM_API_ID=5\nTELEGRAM_SESSION_STRING=@keychain\n\
             TELEGRAM_SESSION_STRING_WORK=@keychain\n",
        ),
        items: &[
            ("TELEGRAM_SESSION_STRING", &session),
            ("TELEGRAM_SESSION_STRING_WORK", &session),
        ],
        ..Setup::default()
    });
    let (status, answer) = page
        .post(
            "/api/accounts/remove",
            json!({ "label": "Work", "local": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({ "logged_out": false }));
    assert_eq!(
        page.file(),
        "# accounts\nTELEGRAM_API_ID=5\nTELEGRAM_SESSION_STRING=@keychain\n"
    );
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), None);
    assert_eq!(page.item("TELEGRAM_SESSION_STRING"), Some(session));
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["accounts"], json!([{ "label": "" }]));
}

#[tokio::test]
async fn an_account_without_a_live_session_is_removed_at_once() {
    let page = Page::with(&Setup {
        file: Some(
            "TELEGRAM_SESSION_STRING_BROKEN=not-a-session\nTELEGRAM_SESSION_STRING_GONE=@keychain\n\
             OTHER=1\n",
        ),
        ..Setup::default()
    });
    // Nothing saved, a session that cannot be read, a keychain item that is gone: there is
    // nothing to log out, so the account just goes.
    for label in ["nobody", "broken", "gone"] {
        let (status, answer) = page
            .post("/api/accounts/remove", json!({ "label": label }))
            .await;
        assert_eq!(status, StatusCode::OK, "{label}: {answer}");
        assert_eq!(answer, json!({ "logged_out": false }));
    }
    assert_eq!(page.file(), "OTHER=1\n");
}

#[tokio::test]
async fn an_account_stays_when_telegram_cannot_log_it_out() {
    let session = session();
    let file = "TELEGRAM_API_ID=5\nTELEGRAM_SESSION_STRING_WORK=@keychain\n";
    let page = Page::with(&Setup {
        file: Some(file),
        items: &[("TELEGRAM_SESSION_STRING_WORK", &session)],
        ..Setup::default()
    });
    let remove = json!({ "label": "work" });
    if !credentials_in_process_env() && page.without_credentials().await {
        let (status, answer) = page.post("/api/accounts/remove", remove.clone()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            error(&answer),
            "Without the API ID and hash the session cannot be logged out."
        );
    }
    page.type_credentials().await;
    let (status, answer) = page.post("/api/accounts/remove", remove.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        error(&answer).starts_with("Telegram cannot be reached: "),
        "{answer}"
    );
    page.keychain.refuse.store(true, Ordering::SeqCst);
    let (status, answer) = page.post("/api/accounts/remove", remove).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        error(&answer),
        "The session could not be read from the system keychain (refused), so it was not \
         logged out."
    );
    // Nothing was deleted.
    assert_eq!(page.file(), file);
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), Some(session));

    // The page then offers to remove it here only.
    page.keychain.refuse.store(false, Ordering::SeqCst);
    let (status, answer) = page
        .post(
            "/api/accounts/remove",
            json!({ "label": "work", "local": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({ "logged_out": false }));
    assert_eq!(page.file(), "TELEGRAM_API_ID=5\n");
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), None);
}

#[tokio::test]
async fn a_local_removal_does_not_need_the_keychain() {
    let session = session();
    let page = Page::with(&Setup {
        file: Some("TELEGRAM_SESSION_STRING_WORK=@keychain\n"),
        items: &[("TELEGRAM_SESSION_STRING_WORK", &session)],
        ..Setup::default()
    });
    page.keychain.refuse.store(true, Ordering::SeqCst);
    let (status, _) = page
        .post(
            "/api/accounts/remove",
            json!({ "label": "work", "local": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.file(), "");
}

// ---------------------------------------------------------------------------------------------
// Access

#[tokio::test]
async fn access_is_saved_with_written_entries_kept() {
    let page = Page::new(
        "# chosen by hand\nTELEGRAM_ALLOWED_CHAT_IDS=-100123,@team,-100555:7\n\
         TELEGRAM_BLOCKED_CHAT_IDS=@spam\nOTHER_SETTING=1\n",
    );
    let (status, access) = page
        .post(
            "/api/access",
            json!({ "mode": "allow", "chats": [-100_123, "@team", "-100555:7", 42, 42] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        access,
        json!({ "mode": "allow", "chats": [-100_123, "@team", "-100555:7", 42] })
    );
    let text = page.file();
    assert!(text.starts_with("# chosen by hand\n"), "{text}");
    // The blocklist behind the shown allowlist stays as written.
    assert!(
        text.contains("\nTELEGRAM_BLOCKED_CHAT_IDS=@spam\n"),
        "{text}"
    );
    let vars = page.vars();
    assert_eq!(
        vars["TELEGRAM_ALLOWED_CHAT_IDS"],
        "-100123,@team,-100555:7,42"
    );
    assert_eq!(vars["OTHER_SETTING"], "1");
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["access"], access);

    let (status, access) = page
        .post(
            "/api/access",
            json!({ "mode": "block", "chats": ["@team"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(access, json!({ "mode": "block", "chats": ["@team"] }));
    let vars = page.vars();
    assert!(!vars.contains_key("TELEGRAM_ALLOWED_CHAT_IDS"));
    assert_eq!(vars["TELEGRAM_BLOCKED_CHAT_IDS"], "@team");

    let (status, access) = page.post("/api/access", json!({ "mode": "all" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(access, json!({ "mode": "all", "chats": [] }));
    assert_eq!(page.file(), "# chosen by hand\nOTHER_SETTING=1\n");
}

#[tokio::test]
async fn access_refuses_bad_input() {
    let file = "TELEGRAM_ALLOWED_CHAT_IDS=1\n";
    let page = Page::new(file);
    for (input, message) in [
        (
            json!({ "mode": "allow", "chats": [] }),
            "Choose at least one chat.",
        ),
        (json!({ "mode": "block" }), "Choose at least one chat."),
        (
            json!({ "mode": "some", "chats": [1] }),
            "Unknown access mode.",
        ),
        (
            json!({ "mode": "allow", "chats": ["a b"] }),
            "\"a b\" is not a chat id, @username or chat:topic entry.",
        ),
        (
            json!({ "mode": "allow", "chats": ["1,2"] }),
            "\"1,2\" is not a chat id, @username or chat:topic entry.",
        ),
    ] {
        let (status, answer) = page.post("/api/access", input.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{input}");
        assert_eq!(error(&answer), message);
    }
    let (status, _) = page.post("/api/access", json!({ "chats": [1] })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(page.file(), file);

    let page = Page::with(&Setup {
        no_settings: true,
        ..Setup::default()
    });
    let (status, answer) = page.post("/api/access", json!({ "mode": "all" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        "No settings file can be named: set HOME or TELEGRAM_MCP_ENV_FILE."
    );
}

// ---------------------------------------------------------------------------------------------
// Clients

/// The listed client with `id`.
async fn listed(page: &Page, id: &str) -> Value {
    let (status, list) = page.get("/api/clients").await;
    assert_eq!(status, StatusCode::OK);
    list["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn clients_are_listed_from_the_given_home() {
    let page = Page::new("");
    let (status, list) = page.get("/api/clients").await;
    assert_eq!(status, StatusCode::OK);
    let clients = list["clients"].as_array().unwrap();
    assert_eq!(clients.len(), 6);
    let home = page.home().display().to_string();
    for c in clients {
        assert_eq!(c["detected"], false, "{c}");
        assert_eq!(c["connected"], false, "{c}");
        let location = c["location"].as_str().unwrap();
        assert!(
            location.starts_with(&home) || location.ends_with(" mcp add"),
            "{location}"
        );
    }
    let server = page.app.server.display().to_string();
    let snippet: Value = serde_json::from_str(list["snippet"].as_str().unwrap()).unwrap();
    assert_eq!(
        snippet,
        json!({ "mcpServers": { "telegram": { "command": server } } })
    );

    // A settings file named in the environment is passed on to the clients.
    let page = Page::with(&Setup {
        file: Some(""),
        named: true,
        ..Setup::default()
    });
    let (_, list) = page.get("/api/clients").await;
    let snippet: Value = serde_json::from_str(list["snippet"].as_str().unwrap()).unwrap();
    assert_eq!(
        snippet["mcpServers"]["telegram"]["env"],
        json!({ "TELEGRAM_MCP_ENV_FILE": page.settings_path().display().to_string() })
    );

    // Without a home directory no client can be placed.
    let mut page = Page::new("");
    Arc::get_mut(&mut page.app).unwrap().vars = Box::new(|_| None);
    let (status, list) = page.get("/api/clients").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["clients"], json!([]));
}

#[tokio::test]
async fn a_client_file_gets_the_server_entry() {
    let page = Page::new("");
    let server = page.app.server.display().to_string();
    let config = page.home().join(".cursor").join("mcp.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let before = r#"{"theme": "dark", "mcpServers": {"other": {"command": "x"}}}"#;
    std::fs::write(&config, before).unwrap();
    let client = listed(&page, "cursor").await;
    assert_eq!(client["detected"], true);
    assert_eq!(client["connected"], false);
    assert_eq!(client["location"], config.display().to_string());

    let (status, answer) = page.post("/api/clients/cursor", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let message = answer["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!("Added to {}. ", config.display())),
        "{message}"
    );
    assert_eq!(answer["client"]["connected"], true);
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(written.ends_with('\n'));
    let doc: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(
        doc,
        json!({
            "theme": "dark",
            "mcpServers": { "other": { "command": "x" }, "telegram": { "command": server } }
        })
    );
    let mut backup = config.clone().into_os_string();
    backup.push(".bak");
    assert_eq!(std::fs::read_to_string(backup).unwrap(), before);
    assert_eq!(listed(&page, "cursor").await["connected"], true);
}

#[tokio::test]
async fn a_new_client_file_names_the_settings_file() {
    let page = Page::with(&Setup {
        file: Some(""),
        named: true,
        ..Setup::default()
    });
    let location = listed(&page, "vscode").await["location"]
        .as_str()
        .unwrap()
        .to_owned();
    let config = PathBuf::from(&location);
    assert!(config.starts_with(page.home()), "{location}");
    assert!(!config.exists());
    let (status, answer) = page.post("/api/clients/vscode", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(
        doc,
        json!({ "servers": { "telegram": {
            "type": "stdio",
            "command": page.app.server.display().to_string(),
            "env": { "TELEGRAM_MCP_ENV_FILE": page.settings_path().display().to_string() },
        } } })
    );
    // No backup of a file that did not exist.
    let mut backup = config.into_os_string();
    backup.push(".bak");
    assert!(!PathBuf::from(backup).exists());
}

#[tokio::test]
async fn connecting_a_client_can_fail() {
    let page = Page::new("");
    let (status, answer) = page.post("/api/clients/unknown", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "Unknown client.");

    let config = page.home().join(".cursor").join("mcp.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "{broken").unwrap();
    let (status, answer) = page.post("/api/clients/cursor", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error(&answer).contains("is not valid JSON"), "{answer}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "{broken");
    std::fs::write(&config, r#"{"mcpServers": []}"#).unwrap();
    let (status, answer) = page.post("/api/clients/cursor", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error(&answer).contains("is not an object"), "{answer}");

    // A client run as a command must be on PATH (here an empty directory).
    let (status, answer) = page.post("/api/clients/codex", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "The codex command was not found on PATH.");

    let page = Page::with(&Setup {
        file: Some(""),
        no_server: true,
        ..Setup::default()
    });
    let (status, answer) = page.post("/api/clients/cursor", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        format!(
            "{} is missing. Keep telegram-mcp next to telegram-mcp-login.",
            page.app.server.display()
        )
    );
    assert!(!page.home().join(".cursor").exists());
}

/// Puts an executable shell script named `name` into the page's `PATH`.
#[cfg(unix)]
fn script(page: &Page, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = page.root().join("bin").join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_client_is_connected_through_its_program() {
    let page = Page::with(&Setup {
        file: Some(""),
        named: true,
        ..Setup::default()
    });
    // Logs its arguments; `mcp get` succeeds once something was added.
    let program = script(
        &page,
        "codex",
        "echo \"$*\" >> \"$0.log\"\n\
         if [ \"$1 $2\" = \"mcp get\" ]; then grep -q '^mcp add' \"$0.log\"; exit $?; fi\n",
    );
    let client = listed(&page, "codex").await;
    assert_eq!(client["detected"], true);
    assert_eq!(client["connected"], false);
    let (status, answer) = page.post("/api/clients/codex", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .starts_with("Added with codex mcp add. ")
    );
    assert_eq!(answer["client"]["connected"], true);
    let log = std::fs::read_to_string(format!("{}.log", program.display())).unwrap();
    let calls: Vec<&str> = log.lines().collect();
    let add = format!(
        "mcp add telegram --env TELEGRAM_MCP_ENV_FILE={} -- {}",
        page.settings_path().display(),
        page.app.server.display()
    );
    assert_eq!(
        calls,
        [
            "mcp get telegram",
            "mcp remove telegram",
            add.as_str(),
            "mcp get telegram"
        ]
    );

    // The program's complaint is passed on.
    let page = Page::new("");
    script(
        &page,
        "codex",
        "if [ \"$1 $2\" = \"mcp add\" ]; then echo 'no access' >&2; exit 3; fi\nexit 0\n",
    );
    let (status, answer) = page.post("/api/clients/codex", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "codex mcp add failed: no access");
}

// ---------------------------------------------------------------------------------------------
// Finish

#[tokio::test]
async fn finish_stops_the_page() {
    let page = Page::new("");
    let (status, answer) = page.post("/api/finish", json!({})).await;
    assert_eq!((status, answer), (StatusCode::OK, Value::Null));
    let stopped = tokio::time::timeout(Duration::from_secs(1), page.app.stop.notified()).await;
    assert!(stopped.is_ok());
}

// ---------------------------------------------------------------------------------------------
// With a scripted Telegram

/// Telegram's 2048-bit prime for two-step passwords.
const PRIME: &str = concat!(
    "c71caeb9c6b1c9048e6c522f70f13f73980d40238e3e21c14934d037563d930f",
    "48198a0aa7c14058229493d22530f4dbfa336f6e0ac925139543aed44cce7c37",
    "20fd51f69458705ac68cd4fe6b6b13abdc9746512969328454f18faf8c595f64",
    "2477fe96bb2a941d5bcd1d4ac8cc49880708fa9b378e3c4f3a9060bee67cf9a4",
    "a4a695811051907e162753b56b0f6b410dba74d8a84b2a14b3144e0ef1284754",
    "fd17ed950d5965b4b9dd46582db1178d169c6bc465b0d6ff9ca3928fef5b9ae4",
    "e418fc15e83ebea0f87fa9ff5eed70050ded2849f47bf959d956850ce929851f",
    "0d8115f635b105ee2e4e15d04b2454bf6f4fadf034b10403119cd8e3b92fcc5b",
);

fn me() -> Value {
    json!({
        "_": "user", "id": 77, "self": true, "access_hash": 5,
        "first_name": "Ann", "last_name": "Lee", "username": "ann", "phone": "15550001",
    })
}

fn me_view(label: &str) -> Value {
    json!({
        "label": label, "name": "Ann Lee", "username": "ann", "phone": "+15550001", "id": 77,
    })
}

fn authorization(user: &Value) -> Value {
    json!({ "_": "auth.authorization", "user": user })
}

fn code_sent() -> Value {
    json!({
        "_": "auth.sentCode",
        "type": { "_": "auth.sentCodeTypeApp", "length": 5 },
        "phone_code_hash": "h1",
    })
}

/// A scripted Telegram that knows who is logged in.
fn telegram() -> MockTelegram {
    let tg = MockTelegram::new();
    tg.on("users.getUsers", &json!([me()]));
    tg
}

/// A page with typed credentials whose Telegram is `tg`.
async fn scripted(tg: &MockTelegram, file: &str, items: &[(&str, &str)]) -> Page {
    let page = Page::with(&Setup {
        file: Some(file),
        items,
        telegram: Some(tg.clone()),
        ..Setup::default()
    });
    page.type_credentials().await;
    page
}

/// Waits until the login reaches `step`, as the page does by asking again.
async fn reach(page: &Page, step: &str) -> Value {
    for _ in 0..500 {
        let (_, now) = page.get("/api/login").await;
        if now["step"] == step {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the login did not reach {step}");
}

async fn start(page: &Page, label: &str, method: &str) -> Value {
    let (status, step) = page
        .post(
            "/api/login/start",
            json!({ "label": label, "method": method }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{step}");
    step
}

#[tokio::test]
async fn a_phone_login_saves_the_session() {
    let tg = telegram();
    tg.on("auth.sendCode", &code_sent());
    tg.on("auth.signIn", &authorization(&me()));
    let page = scripted(&tg, "# mine\n", &[]).await;
    assert_eq!(
        start(&page, "Work", "phone").await,
        json!({ "step": "phone" })
    );
    assert_eq!(page.get("/api/login").await.1, json!({ "step": "phone" }));

    let (status, step) = page
        .post("/api/login/phone", json!({ "value": " +1 (555) 000-1 " }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        step,
        json!({ "step": "code", "phone": "15550001", "delivery": "app" })
    );
    let sent = tg.sent_once("auth.sendCode");
    assert_eq!(sent["phone_number"], "15550001");
    assert_eq!(sent["api_id"], 5);
    assert_eq!(sent["api_hash"], HASH);

    let (status, answer) = page.post("/api/login/code", json!({ "value": "-" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "Enter the code Telegram sent you.");
    let (status, step) = page
        .post("/api/login/code", json!({ "value": "1 2-3 4 5" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(step, json!({ "step": "done", "account": me_view("work") }));
    let sent = tg.sent_once("auth.signIn");
    assert_eq!(sent["phone_code"], "12345");
    assert_eq!(sent["phone_code_hash"], "h1");
    assert_eq!(sent["phone_number"], "15550001");

    // The credentials and the session went to the settings file, the secrets to the keychain.
    assert_eq!(
        page.file(),
        "# mine\nTELEGRAM_API_ID=5\nTELEGRAM_API_HASH=@keychain\n\
         TELEGRAM_SESSION_STRING_WORK=@keychain\n"
    );
    assert_eq!(page.item("TELEGRAM_API_HASH").as_deref(), Some(HASH));
    let saved = page.item("TELEGRAM_SESSION_STRING_WORK").unwrap();
    assert!(tg_session::StringSession::decode(&saved).is_ok());
    let (_, state) = page.get("/api/state").await;
    assert_eq!(state["accounts"], json!([{ "label": "work" }]));
    assert_eq!(state["login"]["step"], "done");

    // The page keeps the client for the chat list and the account.
    let asked = tg.sent("users.getUsers").len();
    let (status, account) = page.post("/api/account", json!({ "label": "work" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(account, me_view("work"));
    assert_eq!(tg.sent("users.getUsers").len(), asked + 1);
    assert!(page.app.setup.lock().await.chats.is_some());

    // A second login with the same name is refused now.
    let (status, _) = page
        .post(
            "/api/login/start",
            json!({ "label": "work", "method": "phone" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn login_steps_come_in_order() {
    let tg = telegram();
    tg.on("auth.sendCode", &code_sent());
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "phone").await;
    let (status, answer) = page.post("/api/login/code", json!({ "value": "1" })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error(&answer), "No code was requested. Start again.");
    let (status, answer) = page
        .post("/api/login/password", json!({ "value": "x" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error(&answer), "No password was asked for. Start again.");
    let (status, answer) = page.post("/api/login/phone", json!({ "value": " " })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "Enter your phone number.");
    assert_eq!(tg.sent("auth.sendCode"), Vec::<Value>::new());

    let (status, _) = page
        .post("/api/login/phone", json!({ "value": "15550001" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = page
        .post("/api/login/password", json!({ "value": "x" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error(&answer), "No password was asked for. Start again.");

    // Cancelling ends the login; its steps are refused afterwards.
    let (status, _) = page.post("/api/login/cancel", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.get("/api/login").await.1, Value::Null);
    let (status, answer) = page.post("/api/login/code", json!({ "value": "1" })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error(&answer), NO_LOGIN);
    assert_eq!(page.file(), "");
}

async fn enter_phone(page: &Page) -> (StatusCode, Value) {
    page.post("/api/login/phone", json!({ "value": "15550001" }))
        .await
}

#[tokio::test]
async fn wrong_numbers_and_codes_are_explained() {
    let tg = telegram();
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "phone").await;
    for (code, message, shown) in [
        (
            400,
            "PHONE_NUMBER_INVALID",
            "This phone number is not valid. Include the country code.",
        ),
        (
            400,
            "PHONE_NUMBER_BANNED",
            "This phone number is banned by Telegram.",
        ),
    ] {
        tg.once_fn("auth.sendCode", move |_| Reply::error(code, message));
        let (status, answer) = enter_phone(&page).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error(&answer), shown);
        assert_eq!(page.get("/api/login").await.1, json!({ "step": "phone" }));
    }

    tg.on("auth.sendCode", &code_sent());
    assert_eq!(enter_phone(&page).await.0, StatusCode::OK);
    tg.once_fn("auth.signIn", |_| Reply::error(400, "PHONE_CODE_INVALID"));
    let (status, answer) = page.post("/api/login/code", json!({ "value": "1" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        "That code is not right. Check the newest message from Telegram."
    );
    assert_eq!(page.get("/api/login").await.1["step"], "code");
    tg.once(
        "auth.signIn",
        &json!({ "_": "auth.authorizationSignUpRequired" }),
    );
    let (status, answer) = page.post("/api/login/code", json!({ "value": "1" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        "This phone number has no Telegram account. Sign up in the Telegram app first."
    );
    tg.once_fn("auth.signIn", |_| Reply::error(400, "PHONE_CODE_EXPIRED"));
    let (status, answer) = page.post("/api/login/code", json!({ "value": "1" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        "The code has expired. Enter your number again for a new one."
    );
    // Back to the number.
    assert_eq!(page.get("/api/login").await.1, json!({ "step": "phone" }));

    // A flood wait is reported last: the client then holds back further codes.
    tg.once_fn("auth.sendCode", |_| Reply::error(420, "FLOOD_WAIT_600"));
    let (status, answer) = enter_phone(&page).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error(&answer),
        "Telegram asks to wait 10 minutes before sending another code."
    );
    assert_eq!(page.file(), "");
}

#[tokio::test]
async fn a_two_step_password_finishes_the_login() {
    let tg = telegram();
    tg.on("auth.sendCode", &code_sent());
    tg.fail("auth.signIn", 401, "SESSION_PASSWORD_NEEDED");
    let p: Vec<u8> = hex::decode(PRIME).unwrap();
    tg.on(
        "account.getPassword",
        &json!({
            "_": "account.password",
            "has_password": true,
            "hint": "pet",
            "current_algo": {
                "_": "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow",
                "salt1": [1, 2, 3, 4],
                "salt2": [5, 6, 7, 8],
                "g": 3,
                "p": p,
            },
            "srp_B": vec![0x55_u8; 256],
            "srp_id": 7,
        }),
    );
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "phone").await;
    page.post("/api/login/phone", json!({ "value": "15550001" }))
        .await;
    let (status, step) = page
        .post("/api/login/code", json!({ "value": "12345" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(step, json!({ "step": "password", "hint": "pet" }));
    assert_eq!(page.get("/api/login").await.1, step);

    let (status, answer) = page
        .post("/api/login/password", json!({ "value": "" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "Enter your password.");
    tg.once_fn("auth.checkPassword", |_| {
        Reply::error(400, "PASSWORD_HASH_INVALID")
    });
    let (status, answer) = page
        .post("/api/login/password", json!({ "value": "wrong" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error(&answer), "That password is not right.");
    assert_eq!(page.file(), "");

    tg.on("auth.checkPassword", &authorization(&me()));
    let (status, step) = page
        .post("/api/login/password", json!({ "value": "right" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(step, json!({ "step": "done", "account": me_view("") }));
    let checks = tg.sent("auth.checkPassword");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[1]["password"]["srp_id"], 7);
    assert_eq!(page.vars()["TELEGRAM_SESSION_STRING"], "@keychain");
}

#[tokio::test]
async fn a_bot_token_logs_in_as_the_bot() {
    let tg = MockTelegram::new();
    // `bot` shares its flag with `bot_info_version`, so a bot carries both.
    let bot = json!({
        "_": "user", "id": 99, "bot": true, "bot_info_version": 1,
        "first_name": "Helper", "username": "helper_bot",
    });
    tg.on("users.getUsers", &json!([bot]));
    tg.on("auth.importBotAuthorization", &authorization(&bot));
    let page = scripted(&tg, "", &[]).await;
    start(&page, "bot", "phone").await;
    let token = "123456:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
    let (status, step) = page
        .post("/api/login/phone", json!({ "value": token }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        step,
        json!({ "step": "done", "account": {
            "label": "bot", "name": "Helper", "username": "helper_bot", "phone": null, "id": 99,
        } })
    );
    let sent = tg.sent_once("auth.importBotAuthorization");
    assert_eq!(sent["bot_auth_token"], token);
    assert_eq!(tg.sent("auth.sendCode"), Vec::<Value>::new());
    assert_eq!(page.vars()["TELEGRAM_SESSION_STRING_BOT"], "@keychain");

    // A refused token is explained and saves nothing.
    let tg = MockTelegram::new();
    tg.fail("auth.importBotAuthorization", 400, "ACCESS_TOKEN_INVALID");
    let page = scripted(&tg, "", &[]).await;
    start(&page, "bot", "phone").await;
    let (status, answer) = page
        .post("/api/login/phone", json!({ "value": token }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        error(&answer).ends_with("(caused by auth.importBotAuthorization)"),
        "{answer}"
    );
    assert_eq!(page.file(), "");
}

#[tokio::test]
async fn a_qr_login_shows_the_code_until_it_is_scanned() {
    let tg = telegram();
    let expires = i64::try_from(super::now_secs()).unwrap() + 600;
    tg.on(
        "auth.exportLoginToken",
        &json!({ "_": "auth.loginToken", "expires": expires, "token": [1, 2, 3, 4] }),
    );
    let page = scripted(&tg, "", &[]).await;
    assert_eq!(
        start(&page, "", "qr").await,
        json!({ "step": "connecting" })
    );
    let shown = reach(&page, "qr").await;
    assert_eq!(shown["expires"], expires);
    let size = usize::try_from(shown["size"].as_u64().unwrap()).unwrap();
    let modules = shown["modules"].as_str().unwrap();
    assert_eq!(modules.len(), size * size);
    let sent = tg.sent_once("auth.exportLoginToken");
    assert_eq!(
        (sent["api_id"].clone(), sent["api_hash"].clone()),
        (json!(5), json!(HASH))
    );

    // Cancelling stops the rounds.
    page.post("/api/login/cancel", json!({})).await;
    assert_eq!(page.get("/api/login").await.1, Value::Null);

    // Scanned: the next export logs in.
    let tg = telegram();
    tg.on(
        "auth.exportLoginToken",
        &json!({ "_": "auth.loginTokenSuccess", "authorization": authorization(&me()) }),
    );
    let page = scripted(&tg, "", &[]).await;
    start(&page, "Home", "qr").await;
    let done = reach(&page, "done").await;
    assert_eq!(done["account"], me_view("home"));
    assert_eq!(page.vars()["TELEGRAM_SESSION_STRING_HOME"], "@keychain");

    // Scanned by an account with a password.
    let tg = telegram();
    tg.fail("auth.exportLoginToken", 401, "SESSION_PASSWORD_NEEDED");
    tg.on(
        "account.getPassword",
        &json!({ "_": "account.password", "hint": "" }),
    );
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "qr").await;
    assert_eq!(
        reach(&page, "password").await,
        json!({ "step": "password", "hint": null })
    );

    // Refused by Telegram.
    let tg = telegram();
    tg.fail("auth.exportLoginToken", 400, "API_ID_INVALID");
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "qr").await;
    let failed = reach(&page, "failed").await;
    assert_eq!(
        failed["message"],
        "The api_id/api_hash combination is invalid (caused by auth.exportLoginToken)"
    );
}

#[tokio::test]
async fn a_new_login_replaces_the_one_in_progress() {
    let tg = telegram();
    tg.on("auth.sendCode", &code_sent());
    let page = scripted(&tg, "", &[]).await;
    start(&page, "one", "phone").await;
    page.post("/api/login/phone", json!({ "value": "15550001" }))
        .await;
    assert_eq!(page.get("/api/login").await.1["step"], "code");
    start(&page, "two", "phone").await;
    assert_eq!(page.get("/api/login").await.1, json!({ "step": "phone" }));
    let setup = page.app.setup.lock().await;
    let login = setup.login.as_ref().unwrap();
    assert_eq!((login.label.as_str(), login.id), ("two", 2));
}

#[tokio::test]
async fn countries_come_from_telegram() {
    let tg = telegram();
    tg.on(
        "help.getCountriesList",
        &json!({
            "_": "help.countriesList",
            "countries": [
                {
                    "_": "help.country", "iso2": "US", "default_name": "United States",
                    "country_codes": [{
                        "_": "help.countryCode", "country_code": "1",
                        "patterns": ["XXX XXX XXXX"],
                    }],
                },
                {
                    "_": "help.country", "iso2": "DE", "default_name": "Germany",
                    "name": "Deutschland",
                    "country_codes": [{
                        "_": "help.countryCode", "country_code": "49", "prefixes": ["15"],
                    }],
                },
                { "_": "help.country", "hidden": true, "iso2": "XX", "default_name": "Hidden" },
            ],
            "hash": 1,
        }),
    );
    tg.on(
        "help.getNearestDc",
        &json!({ "_": "nearestDc", "country": "DE", "this_dc": 2, "nearest_dc": 2 }),
    );
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "phone").await;
    let (status, list) = page.get("/api/countries").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list,
        json!({
            "countries": [
                { "iso2": "US", "name": "United States",
                  "codes": [{ "code": "1", "prefixes": [], "patterns": ["XXX XXX XXXX"] }] },
                { "iso2": "DE", "name": "Deutschland",
                  "codes": [{ "code": "49", "prefixes": ["15"], "patterns": [] }] },
            ],
            "nearest": "DE",
        })
    );
    assert_eq!(tg.sent_once("help.getCountriesList")["lang_code"], "en");

    let tg = telegram();
    tg.fail("help.getCountriesList", 400, "LANG_CODE_INVALID");
    let page = scripted(&tg, "", &[]).await;
    start(&page, "", "phone").await;
    let (status, answer) = page.get("/api/countries").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        error(&answer),
        "The specified language code is invalid (caused by help.getCountriesList)"
    );
}

fn dialog(peer: &Value) -> Value {
    json!({ "_": "dialog", "peer": peer, "notify_settings": { "_": "peerNotifySettings" } })
}

#[tokio::test]
async fn a_saved_session_lists_the_account_and_its_chats() {
    let tg = telegram();
    tg.on(
        "messages.getDialogs",
        &json!({
            "_": "messages.dialogs",
            "dialogs": [
                dialog(&json!({ "_": "peerUser", "user_id": 77 })),
                dialog(&json!({ "_": "peerUser", "user_id": 88 })),
                dialog(&json!({ "_": "peerUser", "user_id": 89 })),
                dialog(&json!({ "_": "peerChannel", "channel_id": 100 })),
                dialog(&json!({ "_": "peerChannel", "channel_id": 200 })),
                dialog(&json!({ "_": "peerChat", "chat_id": 300 })),
            ],
            "messages": [],
            "chats": [
                { "_": "channel", "id": 100, "access_hash": 1, "broadcast": true,
                  "title": "News", "username": "news" },
                { "_": "channel", "id": 200, "access_hash": 2, "megagroup": true,
                  "title": "Team" },
                { "_": "chat", "id": 300, "title": "Family" },
            ],
            "users": [
                me(),
                { "_": "user", "id": 88, "access_hash": 3, "bot": true, "bot_info_version": 1,
                  "first_name": "Helper", "username": "helper_bot" },
                { "_": "user", "id": 89, "access_hash": 4, "first_name": "Bob" },
            ],
        }),
    );
    let session = session();
    let page = scripted(
        &tg,
        "TELEGRAM_SESSION_STRING_WORK=@keychain\n",
        &[("TELEGRAM_SESSION_STRING_WORK", &session)],
    )
    .await;
    let (status, account) = page.post("/api/account", json!({ "label": "Work" })).await;
    assert_eq!(status, StatusCode::OK, "{account}");
    assert_eq!(account, me_view("work"));
    let (status, chats) = page.post("/api/chats", json!({ "label": "work" })).await;
    assert_eq!(status, StatusCode::OK, "{chats}");
    assert_eq!(
        chats,
        json!({ "chats": [
            { "id": 77, "title": "Ann Lee", "kind": "saved", "username": "ann" },
            { "id": 88, "title": "Helper", "kind": "bot", "username": "helper_bot" },
            { "id": 89, "title": "Bob", "kind": "user", "username": null },
            { "id": -1_000_000_000_100_i64, "title": "News", "kind": "channel", "username": "news" },
            { "id": -1_000_000_000_200_i64, "title": "Team", "kind": "group", "username": null },
            { "id": -300, "title": "Family", "kind": "group", "username": null },
        ], "more": false })
    );
    // One connection serves both: the session was checked once, then its client kept.
    assert_eq!(tg.sent("users.getUsers").len(), 2);
    assert_eq!(tg.sent_once("messages.getDialogs")["limit"], 100);

    // A failed chat list is reported.
    let tg = telegram();
    tg.fail("messages.getDialogs", 400, "TAKEOUT_REQUIRED");
    let page = scripted(
        &tg,
        "TELEGRAM_SESSION_STRING=@keychain\n",
        &[("TELEGRAM_SESSION_STRING", &session)],
    )
    .await;
    let (status, answer) = page.post("/api/chats", json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        error(&answer).starts_with("The chat list could not be loaded: "),
        "{answer}"
    );
    assert!(error(&answer).contains("TAKEOUT_REQUIRED"), "{answer}");
}

#[tokio::test]
async fn a_session_telegram_no_longer_accepts_is_reported() {
    let session = session();
    let tg = MockTelegram::new();
    tg.fail("users.getUsers", 401, "AUTH_KEY_UNREGISTERED");
    let page = scripted(
        &tg,
        "TELEGRAM_SESSION_STRING=@keychain\n",
        &[("TELEGRAM_SESSION_STRING", &session)],
    )
    .await;
    for path in ["/api/account", "/api/chats"] {
        let (status, answer) = page.post(path, json!({ "label": "" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert_eq!(
            error(&answer),
            "The saved session is no longer valid. Log in again."
        );
    }
    assert!(page.app.setup.lock().await.chats.is_none());

    let tg = MockTelegram::new();
    tg.fail("users.getUsers", 400, "USER_ID_INVALID");
    let page = scripted(
        &tg,
        "TELEGRAM_SESSION_STRING=@keychain\n",
        &[("TELEGRAM_SESSION_STRING", &session)],
    )
    .await;
    let (status, answer) = page.post("/api/account", json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        error(&answer).ends_with("(caused by users.getUsers)"),
        "{answer}"
    );
}

#[tokio::test]
async fn an_account_is_logged_out_on_telegram_first() {
    let session = session();
    let file = "TELEGRAM_API_ID=5\nTELEGRAM_SESSION_STRING_WORK=@keychain\n";
    let items = [("TELEGRAM_SESSION_STRING_WORK", session.as_str())];

    let tg = telegram();
    tg.on("auth.logOut", &json!({ "_": "auth.loggedOut" }));
    let page = scripted(&tg, file, &items).await;
    let (status, answer) = page
        .post("/api/accounts/remove", json!({ "label": "work" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({ "logged_out": true }));
    assert_eq!(tg.sent_once("auth.logOut"), json!({ "_": "auth.logOut" }));
    assert_eq!(page.file(), "TELEGRAM_API_ID=5\n");
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), None);

    // The page's own client for the account is the one logged out, and then dropped.
    let tg = telegram();
    tg.on("auth.logOut", &json!({ "_": "auth.loggedOut" }));
    let page = scripted(&tg, file, &items).await;
    assert_eq!(
        page.post("/api/account", json!({ "label": "work" }))
            .await
            .0,
        StatusCode::OK
    );
    assert!(page.app.setup.lock().await.chats.is_some());
    let (status, answer) = page
        .post("/api/accounts/remove", json!({ "label": "work" }))
        .await;
    assert_eq!(
        (status, answer),
        (StatusCode::OK, json!({ "logged_out": true }))
    );
    assert!(page.app.setup.lock().await.chats.is_none());
    assert_eq!(page.file(), "TELEGRAM_API_ID=5\n");

    // A session Telegram already ended is just removed.
    let tg = telegram();
    tg.fail("auth.logOut", 401, "AUTH_KEY_UNREGISTERED");
    let page = scripted(&tg, file, &items).await;
    let (status, answer) = page
        .post("/api/accounts/remove", json!({ "label": "work" }))
        .await;
    assert_eq!(
        (status, answer),
        (StatusCode::OK, json!({ "logged_out": false }))
    );
    assert_eq!(page.file(), "TELEGRAM_API_ID=5\n");

    // Any other refusal keeps the account, and the page offers to remove it here only.
    let tg = telegram();
    tg.fail("auth.logOut", 400, "LOGOUT_REFUSED");
    let page = scripted(&tg, file, &items).await;
    let (status, answer) = page
        .post("/api/accounts/remove", json!({ "label": "work" }))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        error(&answer).starts_with("Telegram could not log the session out: "),
        "{answer}"
    );
    assert!(error(&answer).contains("auth.logOut"), "{answer}");
    assert_eq!(page.file(), file);
    assert_eq!(page.item("TELEGRAM_SESSION_STRING_WORK"), Some(session));
    let (status, answer) = page
        .post(
            "/api/accounts/remove",
            json!({ "label": "work", "local": true }),
        )
        .await;
    assert_eq!(
        (status, answer),
        (StatusCode::OK, json!({ "logged_out": false }))
    );
    assert_eq!(tg.sent("auth.logOut").len(), 1);
    assert_eq!(page.file(), "TELEGRAM_API_ID=5\n");
}
