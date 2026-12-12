//! Accounts and their clients: discovery from the environment, connecting, the authorization and
//! expected-username checks, and picking the client for a tool call.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tg_client::updates::{OwnUpdates, RunnerConfig};
use tg_client::{Client, ClientConfig, SessionStore, TcpNetwork};
use tg_net::{Connector, DcEnvironment};
use tg_session::{SessionData, StringSession};

use crate::singleton::{self, SessionLock, SessionLockError};
use tl_api::{enums, functions};
use tokio::sync::{Mutex, mpsc};

/// The client type every tool uses.
pub type TgClient = Client<TcpNetwork, SessionStore>;

/// `canonical_account_label`.
#[must_use]
pub fn canonical_label(s: &str) -> String {
    s.trim().to_lowercase().replace('-', "_")
}

/// Where an account's session comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum SessionSource {
    /// `TELEGRAM_SESSION_STRING[_X]`.
    String(String),
    /// `TELEGRAM_SESSION_NAME[_X]`, resolved.
    File(PathBuf),
    /// `:memory:`.
    Memory,
}

impl std::fmt::Debug for SessionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(_) => f.write_str("String(***)"),
            Self::File(p) => write!(f, "File({})", p.display()),
            Self::Memory => f.write_str("Memory"),
        }
    }
}

/// One configured account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSpec {
    /// Canonical label.
    pub label: String,
    /// Session source.
    pub source: SessionSource,
    /// Skipped instead of failing when not logged in.
    pub optional: bool,
}

/// Start-up errors, with the messages printed to the user.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// Credentials missing.
    #[error(
        "Error: TELEGRAM_API_ID and TELEGRAM_API_HASH must be set. Create an .env file with your credentials from https://my.telegram.org/apps"
    )]
    MissingCredentials,
    /// API id is not a number.
    #[error("Error: TELEGRAM_API_ID must be an integer")]
    BadApiId,
    /// No session at all.
    #[error(
        "Error: No Telegram session configured. Set TELEGRAM_SESSION_STRING or TELEGRAM_SESSION_STRING_<LABEL> in .env"
    )]
    NoAccounts,
    /// Anything else while starting a client.
    #[error("{0}")]
    Start(String),
}

/// API credentials.
#[derive(Clone)]
pub struct Credentials {
    /// `TELEGRAM_API_ID`.
    pub api_id: i32,
    /// `TELEGRAM_API_HASH`.
    pub api_hash: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("api_id", &self.api_id)
            .finish_non_exhaustive()
    }
}

/// Reads `TELEGRAM_API_ID` and `TELEGRAM_API_HASH`; both are required and the id must be an
/// integer.
///
/// # Errors
/// [`RuntimeError::MissingCredentials`] or [`RuntimeError::BadApiId`].
pub fn credentials(get: impl Fn(&str) -> Option<String>) -> Result<Credentials, RuntimeError> {
    let id = get("TELEGRAM_API_ID").filter(|v| !v.is_empty());
    let hash = get("TELEGRAM_API_HASH").filter(|v| !v.is_empty());
    let (Some(id), Some(hash)) = (id, hash) else {
        return Err(RuntimeError::MissingCredentials);
    };
    let api_id = id.trim().parse().map_err(|_| RuntimeError::BadApiId)?;
    Ok(Credentials {
        api_id,
        api_hash: hash,
    })
}

/// Resolves a session name: empty, absolute and `:memory:` names are kept; a relative name
/// is taken from `project_root` when the file (or `<name>.session`) exists there or `cwd` is
/// inside the project, else it is left relative.
#[must_use]
pub fn resolve_session_path(name: &str, project_root: &Path, cwd: &Path) -> PathBuf {
    let p = Path::new(name);
    if name.is_empty() || p.is_absolute() || name == ":memory:" {
        return p.to_path_buf();
    }
    let candidate = project_root.join(name);
    let exists = |c: &Path| {
        c.exists() || {
            let mut s = c.as_os_str().to_owned();
            s.push(".session");
            Path::new(&s).exists()
        }
    };
    if exists(&candidate) {
        return candidate;
    }
    if cwd != project_root && cwd.starts_with(project_root) {
        return candidate;
    }
    p.to_path_buf()
}

/// Finds the configured accounts in `(name, value)` environment pairs, in process order. For
/// the session pool (`TELEGRAM_SESSION_STRINGS`, de-duplicated) `claim` picks the entry this
/// process uses and returns its index.
///
/// # Errors
/// [`RuntimeError::NoAccounts`], or the error of `claim`.
pub fn discover_accounts(
    vars: &[(String, String)],
    resolve: impl Fn(&str) -> PathBuf,
    claim: impl FnOnce(&[String]) -> Result<usize, RuntimeError>,
) -> Result<Vec<AccountSpec>, RuntimeError> {
    const STRING: &str = "TELEGRAM_SESSION_STRING_";
    const NAME: &str = "TELEGRAM_SESSION_NAME_";
    let source_of_name = |v: &str| {
        if v == ":memory:" {
            SessionSource::Memory
        } else {
            SessionSource::File(resolve(v))
        }
    };
    let mut accounts: Vec<AccountSpec> = Vec::new();
    for (k, v) in vars {
        if v.is_empty() {
            continue;
        }
        if let Some(x) = k.strip_prefix(STRING) {
            put(
                &mut accounts,
                canonical_label(x),
                SessionSource::String(v.clone()),
                false,
            );
        } else if let Some(x) = k.strip_prefix(NAME) {
            put(&mut accounts, canonical_label(x), source_of_name(v), false);
        }
    }
    let get = |name: &str| {
        vars.iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    if !accounts.iter().any(|a| a.label == "default") {
        let mut pool: Vec<String> = Vec::new();
        for tok in get("TELEGRAM_SESSION_STRINGS")
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        {
            if !tok.is_empty() && !pool.iter().any(|p| p == tok) {
                pool.push(tok.to_owned());
            }
        }
        let others = !accounts.is_empty();
        if !pool.is_empty() {
            let idx = claim(&pool)?;
            let session = pool.get(idx).cloned().unwrap_or_default();
            put(
                &mut accounts,
                "default".into(),
                SessionSource::String(session),
                false,
            );
        } else if let Some(s) = get("TELEGRAM_SESSION_STRING").filter(|s| !s.is_empty()) {
            put(
                &mut accounts,
                "default".into(),
                SessionSource::String(s.to_owned()),
                false,
            );
        } else if let Some(n) = get("TELEGRAM_SESSION_NAME").filter(|s| !s.is_empty()) {
            put(&mut accounts, "default".into(), source_of_name(n), others);
        }
    }
    if accounts.is_empty() {
        return Err(RuntimeError::NoAccounts);
    }
    Ok(accounts)
}

/// Adds or updates an account: a repeated label keeps its first position, the last value wins.
fn put(accounts: &mut Vec<AccountSpec>, label: String, source: SessionSource, optional: bool) {
    if let Some(a) = accounts.iter_mut().find(|a| a.label == label) {
        a.source = source;
        a.optional = optional;
    } else {
        accounts.push(AccountSpec {
            label,
            source,
            optional,
        });
    }
}

/// A connected account.
pub struct Account {
    /// Canonical label.
    pub label: String,
    /// The client.
    pub client: TgClient,
    /// Ordered update batches (consumed by the events feature).
    pub updates: Mutex<mpsc::Receiver<tg_updates::Batch>>,
    /// Input for answers to our own requests.
    pub own: OwnUpdates,
    /// The session lock, held until [`Accounts::close`] or drop.
    pub session_lock: std::sync::Mutex<Option<SessionLock>>,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// `client_identity` overrides.
fn init_params(api_id: i32, get: &impl Fn(&str) -> Option<String>) -> tg_client::InitParams {
    let mut p = tg_client::InitParams::new(api_id);
    let set = |field: &mut String, name: &str| {
        if let Some(v) = get(name).filter(|v| !v.is_empty()) {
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

async fn open_store(spec: &AccountSpec) -> Result<Arc<tg_session::Store>, RuntimeError> {
    let err =
        |e: &dyn std::fmt::Display| RuntimeError::Start(format!("Error starting client: {e}"));
    match &spec.source {
        SessionSource::Memory => Ok(Arc::new(tg_session::Store::memory())),
        SessionSource::String(s) => {
            let session = StringSession::decode(s).map_err(|e| err(&e))?;
            let store = tg_session::Store::memory();
            let mut dc =
                tg_session::DcAuth::new(i32::from(session.dc_id), session.addr, session.port);
            dc.auth_key = session.auth_key;
            let data = SessionData {
                home_dc: Some(i32::from(session.dc_id)),
                dcs: vec![dc],
                ..SessionData::default()
            };
            store.import(data).await.map_err(|e| err(&e))?;
            Ok(Arc::new(store))
        }
        SessionSource::File(path) => {
            let mut redb = path.as_os_str().to_owned();
            redb.push(".redb");
            let redb = PathBuf::from(redb);
            let fresh = !redb.exists();
            let key = tg_session::KeyChain::from_env();
            let store = tg_session::Store::open(tg_session::StoreConfig::new(&redb, key))
                .await
                .map_err(|e| err(&e))?;
            let mut sqlite = path.as_os_str().to_owned();
            sqlite.push(".session");
            let sqlite = PathBuf::from(sqlite);
            if fresh && sqlite.is_file() {
                let data = tg_session::SqliteSessionFile::read(&sqlite)
                    .and_then(|s| s.to_session_data(&sqlite))
                    .map_err(|e| err(&e))?;
                store.import(data).await.map_err(|e| err(&e))?;
                tracing::info!(path = %sqlite.display(), "imported the existing .session file");
            }
            Ok(Arc::new(store))
        }
    }
}

/// Why an account was not connected.
#[derive(Debug)]
pub enum ConnectOutcome {
    /// Ready.
    Connected(Arc<Account>),
    /// Optional and not logged in.
    Skipped(String),
}

/// Seconds of `FLOOD_WAIT` the client sleeps through
/// (default 60, negative means 0, anything else not an integer means 60).
fn flood_sleep_threshold(raw: Option<String>) -> u64 {
    let raw = raw.unwrap_or_else(|| "60".to_owned());
    let Some(v) = tg_core::strconv::parse_int(tg_core::strconv::strip(&raw)) else {
        tracing::warn!("Invalid TELEGRAM_FLOOD_SLEEP_THRESHOLD; falling back to default 60s");
        return 60;
    };
    match v.as_i64() {
        Some(n) if n < 0 => {
            tracing::warn!("Negative TELEGRAM_FLOOD_SLEEP_THRESHOLD clamped to 0 (fail-fast mode)");
            0
        }
        Some(n) => u64::try_from(n).unwrap_or(u64::MAX),
        // An integer beyond 64 bits: negative clamps to 0, positive sleeps through anything.
        None if raw.trim_start().starts_with('-') => 0,
        None => u64::MAX,
    }
}

/// Connection attempts while Telegram answers `AUTH_KEY_DUPLICATED`.
const AUTH_KEY_DUPLICATED_ATTEMPTS: u32 = 4;

/// Connects one account: takes the session lock, connects, checks the login and the expected
/// username.
///
/// # Errors
/// [`RuntimeError::Start`] with the message shown to the user.
pub async fn connect_account(
    spec: &AccountSpec,
    creds: &Credentials,
    get: impl Fn(&str) -> Option<String>,
    report: &(dyn Fn(&str) + Send + Sync),
) -> Result<ConnectOutcome, RuntimeError> {
    let label = &spec.label;
    // Taken before the session store is opened: a redb file still open in an exiting process
    // would otherwise fail at once instead of waiting out the grace period.
    let session_lock = acquire_session_lock(&spec.source, &get).await?;
    let dc_env = DcEnvironment::from_flag(get("TELEGRAM_TEST_DC").as_deref());
    let store = SessionStore::new(open_store(spec).await?, dc_env);
    let proxy = tg_net::proxy_from_env(label)
        .map_err(|e| RuntimeError::Start(format!("Error starting client: {e}")))?;
    // A session briefly seen from two addresses (a VPN reconnect, say) gets
    // AUTH_KEY_DUPLICATED from Telegram; that is retried a few times before giving up.
    let mut attempt = 1u32;
    let (client, incoming, authorized) = loop {
        let net = TcpNetwork::new(Connector::new(proxy.clone()), dc_env, false);
        let mut cfg = ClientConfig::new(creds.api_id);
        cfg.init = init_params(creds.api_id, &get);
        cfg.retry.flood_sleep_threshold = std::time::Duration::from_secs(flood_sleep_threshold(
            get("TELEGRAM_FLOOD_SLEEP_THRESHOLD"),
        ));
        let duplicated = |e: &tg_client::Error| matches!(e, tg_client::Error::Rpc(r) if r.message == "AUTH_KEY_DUPLICATED");
        let outcome = match Client::connect(cfg, net, store.clone()).await {
            Ok((client, incoming)) => {
                // Logged in when updates.getState succeeds.
                match client.invoke(&functions::updates::GetState).await {
                    Ok(_) => Ok((client, incoming, true)),
                    Err(e) if duplicated(&e) => {
                        client.disconnect().await;
                        Err(e)
                    }
                    Err(_) => Ok((client, incoming, false)),
                }
            }
            Err(e) => Err(e),
        };
        match outcome {
            Ok(done) => break done,
            Err(e) if duplicated(&e) && attempt < AUTH_KEY_DUPLICATED_ATTEMPTS => {
                let delay = 2u64.pow(attempt).min(15);
                report(&format!(
                    "AuthKeyDuplicatedError connecting '{label}' (attempt {attempt}/{AUTH_KEY_DUPLICATED_ATTEMPTS}): session in use from another IP. Retrying in {delay}s. If this persists, give each concurrent client its own session via TELEGRAM_SESSION_STRINGS or TELEGRAM_SESSION_STRING_<LABEL>."
                ));
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                attempt += 1;
            }
            Err(e) => return Err(RuntimeError::Start(format!("Error starting client: {e}"))),
        }
    };
    if !authorized {
        client.disconnect().await;
        if spec.optional {
            return Ok(ConnectOutcome::Skipped(format!(
                "Skipping account '{label}': TELEGRAM_SESSION_NAME names a session that is not logged in, and labelled accounts are configured. Unset TELEGRAM_SESSION_NAME or log that session in to use it as the default account."
            )));
        }
        return Err(RuntimeError::Start(format!(
            "Error starting client: Telegram client '{label}' is not authorized. Interactive phone login is disabled for the MCP server because it runs over stdio. Generate a session string with `telegram-mcp-login`, then set TELEGRAM_SESSION_STRING or TELEGRAM_SESSION_STRING_<LABEL> in .env. For existing file sessions, run the login outside the MCP server first."
        )));
    }
    client.set_authorized(true);
    let me = client
        .get_me()
        .await
        .map_err(|e| RuntimeError::Start(format!("Error starting client: {e}")))?;
    let expected = get(&format!(
        "TELEGRAM_EXPECTED_USERNAME_{}",
        label.to_uppercase()
    ))
    .or_else(|| get("TELEGRAM_EXPECTED_USERNAME"))
    .map(|v| v.trim().trim_start_matches('@').to_lowercase())
    .filter(|v| !v.is_empty());
    if let Some(expected) = expected {
        let matches = me.as_ref().is_some_and(|me| {
            me.username
                .as_deref()
                .is_some_and(|u| u.to_lowercase() == expected)
                || me.usernames.iter().flatten().any(|u| {
                    matches!(u, enums::Username::Username(u)
                        if u.active && u.username.to_lowercase() == expected)
                })
        });
        if !matches {
            client.disconnect().await;
            return Err(RuntimeError::Start(format!(
                "Error starting client: Telegram client '{label}' is logged in to a different account than TELEGRAM_EXPECTED_USERNAME_{} / TELEGRAM_EXPECTED_USERNAME expects.",
                label.to_uppercase()
            )));
        }
    }
    let bot = me.as_ref().is_some_and(|m| m.bot);
    let (batches, own, _task) = tg_client::updates::spawn(
        client.clone(),
        store,
        incoming,
        RunnerConfig {
            bot,
            ..RunnerConfig::default()
        },
    );
    client.set_own_updates(own.clone());
    Ok(ConnectOutcome::Connected(Arc::new(Account {
        label: label.clone(),
        client,
        updates: Mutex::new(batches),
        own,
        session_lock: std::sync::Mutex::new(session_lock),
    })))
}

/// Lock identity of a configured source. `None` for sessions no other process can share:
/// `:memory:` and string sessions without an auth key. Undecodable strings also give `None`; opening the store reports them.
fn session_identity(source: &SessionSource, cwd: &Path) -> Option<Vec<u8>> {
    match source {
        SessionSource::Memory => None,
        SessionSource::File(path) => Some(singleton::file_identity(path, cwd)),
        SessionSource::String(s) => {
            let saved = StringSession::decode(s).ok()?.encode();
            (!saved.is_empty()).then(|| singleton::string_identity(&saved))
        }
    }
}

/// First step of connecting an account: waits up to `TELEGRAM_LOCK_GRACE_SECONDS` for the
/// session lock in the mode `TELEGRAM_SESSION_LOCK` selects.
async fn acquire_session_lock(
    source: &SessionSource,
    get: &impl Fn(&str) -> Option<String>,
) -> Result<Option<SessionLock>, RuntimeError> {
    let shared = singleton::lock_shared(get).map_err(RuntimeError::Start)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let Some(identity) = session_identity(source, &cwd) else {
        return Ok(None);
    };
    let grace = singleton::lock_grace(get);
    let dir = singleton::default_lock_dir(get);
    let acquired = tokio::task::spawn_blocking(move || {
        let mut lock = SessionLock::new(&identity, &dir)?;
        lock.acquire(grace, singleton::DEFAULT_POLL_INTERVAL, shared)?;
        Ok::<_, SessionLockError>(lock)
    })
    .await
    .map_err(|e| RuntimeError::Start(format!("Error starting client: {e}")))?;
    match acquired {
        Ok(lock) => Ok(Some(lock)),
        Err(e @ SessionLockError::Held { .. }) => Err(RuntimeError::Start(format!(
            "Error starting client: {e}\n{}",
            singleton::SESSION_LOCK_HINT
        ))),
        Err(e) => Err(RuntimeError::Start(format!("Error starting client: {e}"))),
    }
}

/// Server start-up: connects every account concurrently, reports progress, and warms
/// the dialog caches in the background.
///
/// # Errors
/// The first start-up failure.
pub async fn start(
    specs: Vec<AccountSpec>,
    creds: &Credentials,
    get: impl Fn(&str) -> Option<String> + Clone,
    report: Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<Accounts, RuntimeError> {
    let labels = specs
        .iter()
        .map(|s| s.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    report(&format!(
        "Starting {} Telegram client(s) ({labels})...",
        specs.len()
    ));
    // The first failure ends start-up at once; the other connections are dropped, which
    // releases their session locks.
    let outcomes = futures::future::try_join_all(
        specs
            .iter()
            .map(|spec| connect_account(spec, creds, get.clone(), report.as_ref())),
    )
    .await?;
    let mut list = Vec::new();
    for outcome in outcomes {
        match outcome {
            ConnectOutcome::Connected(a) => list.push(a),
            ConnectOutcome::Skipped(msg) => report(&msg),
        }
    }
    report("Warming entity caches (background)...");
    let warm: Vec<Arc<Account>> = list.clone();
    let warm_report = Arc::clone(&report);
    tokio::spawn(async move {
        let report = &warm_report;
        let runs = warm
            .iter()
            .map(|a| async move { warm_entity_cache(a, report.as_ref()).await });
        let outcomes = futures::future::join_all(runs).await;
        // Nothing is reported when the server stopped before the warm-up finished.
        if outcomes.iter().all(|o| *o == Warm::Done) {
            report("Entity caches warmed.");
        } else if outcomes.contains(&Warm::Failed) {
            report("Entity cache warm-up finished with errors; chats are resolved on first use.");
        }
    });
    // The update runner fetches the difference itself after every reconnect and gap, so a
    // periodic catch-up is not needed.
    if get("TELEGRAM_CATCH_UP_INTERVAL")
        .and_then(|v| crate::singleton::parse_float_text(&v))
        .is_some_and(|v| v > 0.0)
    {
        tracing::info!(
            "TELEGRAM_CATCH_UP_INTERVAL is not needed: missed updates are fetched after every reconnect and gap"
        );
    }
    if let Some(interval) = connection_check_interval(get("TELEGRAM_CONNECTION_CHECK_INTERVAL")) {
        for account in &list {
            let account = Arc::clone(account);
            let report = Arc::clone(&report);
            tokio::spawn(async move {
                periodic_connection_check(&account, interval, report.as_ref()).await;
            });
        }
    }
    Ok(Accounts::new(list))
}

/// How one account's entity cache warm-up ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Warm {
    /// Every dialog was read (or the account is a bot, which cannot list dialogs).
    Done,
    /// A request failed; the failure was reported.
    Failed,
    /// The client was disconnected first (server shutdown).
    Stopped,
}

/// Reads every dialog of `account` so its chats and users are cached before the first call.
async fn warm_entity_cache(account: &Account, report: &(dyn Fn(&str) + Send + Sync)) -> Warm {
    let fail = |e: &tg_client::ResolveError| {
        if matches!(e, tg_client::ResolveError::Rpc(c) if c.is_disconnected()) {
            return Warm::Stopped;
        }
        if e.to_string().contains("BOT_METHOD_INVALID") {
            report(&format!(
                "Skipping entity cache pre-warm for bot client '{}' (dialogs restricted for bots).",
                account.label
            ));
            return Warm::Done;
        }
        report(&format!(
            "Entity cache warm failed for '{}': {e}",
            account.label
        ));
        Warm::Failed
    };
    let mut dialogs = match account
        .client
        .iter_dialogs(tg_client::DialogParams::default())
        .await
    {
        Ok(it) => it,
        Err(e) => return fail(&e),
    };
    loop {
        match dialogs.next().await {
            Ok(Some(_)) => {}
            Ok(None) => return Warm::Done,
            Err(e) => return fail(&e),
        }
    }
}

/// Shortest `TELEGRAM_CONNECTION_CHECK_INTERVAL`.
const MIN_CONNECTION_CHECK_INTERVAL: f64 = 30.0;
/// Time one connection check may take.
const CONNECTION_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Longest wait between failing checks (unless the interval is longer).
const MAX_CONNECTION_RETRY_INTERVAL: f64 = 300.0;

/// `TELEGRAM_CONNECTION_CHECK_INTERVAL`: seconds between checks, `None` when off (unset, not a
/// number, not finite or not positive); at least 30 s.
fn connection_check_interval(raw: Option<String>) -> Option<f64> {
    let value = crate::singleton::parse_float_text(&raw?)?;
    (value.is_finite() && value > 0.0).then(|| value.max(MIN_CONNECTION_CHECK_INTERVAL))
}

/// Error class name reported for a failed check.
fn check_failure_name(e: &tg_client::Error) -> &'static str {
    match e {
        tg_client::Error::Rpc(r) => r.class_name,
        tg_client::Error::Connect(_) | tg_client::Error::Closed(_) => "ConnectionError",
        _ => "RuntimeError",
    }
}

/// A round trip every `interval` seconds, with the
/// first failure and the recovery reported once and the delay doubling while it fails.
async fn periodic_connection_check(
    account: &Account,
    interval: f64,
    report: &(dyn Fn(&str) + Send + Sync),
) {
    let label = &account.label;
    let maximum = interval.max(MAX_CONNECTION_RETRY_INTERVAL);
    let mut delay = interval;
    let mut failed = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
        let probe = tokio::time::timeout(
            CONNECTION_CHECK_TIMEOUT,
            account.client.invoke(&functions::help::GetNearestDc),
        )
        .await;
        let failure = match probe {
            Ok(Ok(_)) => None,
            Ok(Err(tg_client::Error::Rpc(r))) if r.message == "AUTH_KEY_DUPLICATED" => {
                report(&format!(
                    "Telegram session for '{label}' requires manual re-authorization. Proactive connection checks stopped for this account."
                ));
                return;
            }
            Ok(Err(e)) => Some(check_failure_name(&e)),
            Err(_) => Some("TimeoutError"),
        };
        if let Some(name) = failure {
            if !failed {
                report(&format!(
                    "Telegram connection check failed for '{label}': {name}"
                ));
            }
            failed = true;
            delay = (delay * 2.0).min(maximum);
        } else {
            if failed {
                report(&format!("Telegram connection recovered for '{label}'"));
            }
            failed = false;
            delay = interval;
        }
    }
}

/// Upper bound for disconnecting one client on shutdown.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Every connected account, in configuration order.
#[derive(Debug, Default)]
pub struct Accounts {
    list: Vec<Arc<Account>>,
}

impl Accounts {
    /// Wraps connected accounts.
    #[must_use]
    pub fn new(list: Vec<Arc<Account>>) -> Self {
        Self { list }
    }

    /// Labels in order.
    #[must_use]
    pub fn labels(&self) -> Vec<&str> {
        self.list.iter().map(|a| a.label.as_str()).collect()
    }

    /// All accounts in order.
    #[must_use]
    pub fn all(&self) -> &[Arc<Account>] {
        &self.list
    }

    /// Shutdown: disconnects every client, then releases the session
    /// locks, so a waiting successor connects only after this process has let go.
    ///
    /// Cancel-safe: a lock not yet released is released on drop or by the OS at exit.
    pub async fn close(&self) {
        futures::future::join_all(self.list.iter().map(|a| async move {
            if tokio::time::timeout(CLOSE_TIMEOUT, a.client.disconnect())
                .await
                .is_err()
            {
                tracing::warn!(account = %a.label, "disconnect timed out on shutdown");
            }
        }))
        .await;
        for a in &self.list {
            if let Ok(mut lock) = a.session_lock.lock()
                && let Some(mut lock) = lock.take()
            {
                lock.release();
            }
        }
    }

    /// Whether more than one account is configured.
    #[must_use]
    pub fn is_multi(&self) -> bool {
        self.list.len() > 1
    }

    /// The account a tool call uses: the named one, or the only one when none is named.
    ///
    /// # Errors
    /// `Account is required...` or `Unknown account...`.
    pub fn get(&self, account: Option<&str>) -> Result<&Arc<Account>, String> {
        let available = self.labels().join(", ");
        match account {
            None => match self.list.as_slice() {
                [one] => Ok(one),
                _ => Err(format!(
                    "Account is required. Available accounts: {available}"
                )),
            },
            Some(raw) => {
                let label = canonical_label(raw);
                self.list.iter().find(|a| a.label == label).ok_or_else(|| {
                    format!("Unknown account '{raw}'. Available accounts: {available}")
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn vars(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    fn labels(a: &[AccountSpec]) -> Vec<&str> {
        a.iter().map(|a| a.label.as_str()).collect()
    }

    #[test]
    fn discovery_follows_reference() {
        let resolve = |n: &str| PathBuf::from(n);
        let first = |_: &[String]| Ok(0);
        let a = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_WORK", "s1"),
                ("TELEGRAM_SESSION_NAME_My-Home", "home"),
                ("TELEGRAM_SESSION_STRINGS", "a, b"),
                ("TELEGRAM_SESSION_NAME", "telegram_session"),
            ]),
            resolve,
            first,
        )
        .unwrap();
        assert_eq!(labels(&a), ["work", "my_home", "default"]);
        assert_eq!(a[2].source, SessionSource::String("a".into()));

        // The pool is de-duplicated and the claimed slot is used.
        let a = discover_accounts(
            &vars(&[("TELEGRAM_SESSION_STRINGS", "a;b, a\tc")]),
            resolve,
            |pool: &[String]| {
                assert_eq!(pool, ["a", "b", "c"]);
                Ok(2)
            },
        )
        .unwrap();
        assert_eq!(a[0].source, SessionSource::String("c".into()));

        let a = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_X", "s1"),
                ("TELEGRAM_SESSION_NAME", "tg"),
            ]),
            resolve,
            first,
        )
        .unwrap();
        assert!(a[1].optional);
        let a = discover_accounts(
            &vars(&[("TELEGRAM_SESSION_NAME", ":memory:")]),
            resolve,
            first,
        )
        .unwrap();
        assert_eq!(
            (a[0].source.clone(), a[0].optional),
            (SessionSource::Memory, false)
        );

        // The last spelling of a label wins; DEFAULT suppresses the plain variables.
        let a = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_MY-WORK", "1"),
                ("TELEGRAM_SESSION_STRING_MY_WORK", "2"),
                ("TELEGRAM_SESSION_STRING_DEFAULT", "d"),
                ("TELEGRAM_SESSION_STRING", "x"),
            ]),
            resolve,
            first,
        )
        .unwrap();
        assert_eq!(labels(&a), ["my_work", "default"]);
        assert_eq!(a[0].source, SessionSource::String("2".into()));
        assert_eq!(a[1].source, SessionSource::String("d".into()));

        assert!(matches!(
            discover_accounts(&[], resolve, first),
            Err(RuntimeError::NoAccounts)
        ));
    }

    #[test]
    fn credentials_messages() {
        let none = |_: &str| None;
        assert_eq!(
            credentials(none).unwrap_err().to_string(),
            "Error: TELEGRAM_API_ID and TELEGRAM_API_HASH must be set. Create an .env file with your credentials from https://my.telegram.org/apps"
        );
        let bad = |k: &str| Some(if k == "TELEGRAM_API_ID" { "abc" } else { "h" }.to_owned());
        assert_eq!(
            credentials(bad).unwrap_err().to_string(),
            "Error: TELEGRAM_API_ID must be an integer"
        );
    }

    #[test]
    fn account_lookup_messages() {
        let accounts = Accounts::default();
        assert_eq!(
            accounts.get(None).unwrap_err(),
            "Account is required. Available accounts: "
        );
        assert_eq!(
            accounts.get(Some("Work")).unwrap_err(),
            "Unknown account 'Work'. Available accounts: "
        );
    }

    #[test]
    fn session_paths() {
        let root = Path::new("/nonexistent/project");
        assert_eq!(
            resolve_session_path(":memory:", root, root),
            PathBuf::from(":memory:")
        );
        assert_eq!(
            resolve_session_path("/abs/x", root, root),
            PathBuf::from("/abs/x")
        );
        assert_eq!(
            resolve_session_path("s", root, &root.join("sub")),
            root.join("s")
        );
        assert_eq!(
            resolve_session_path("s", root, Path::new("/elsewhere")),
            PathBuf::from("s")
        );
    }

    #[test]
    fn connection_check_interval_follows_reference() {
        let f = |v: &str| connection_check_interval(Some(v.to_owned()));
        assert_eq!(connection_check_interval(None), None);
        assert_eq!(f(""), None);
        assert_eq!(f("abc"), None);
        assert_eq!(f("0"), None);
        assert_eq!(f("-5"), None);
        assert_eq!(f("inf"), None);
        assert_eq!(f("nan"), None);
        assert_eq!(f("10"), Some(30.0));
        assert_eq!(f(" 90.5 "), Some(90.5));
        assert_eq!(f("1e3"), Some(1000.0));
    }

    #[test]
    fn flood_sleep_threshold_follows_reference() {
        let f = |v: Option<&str>| flood_sleep_threshold(v.map(str::to_owned));
        assert_eq!(f(None), 60);
        assert_eq!(f(Some(" 120 ")), 120);
        assert_eq!(f(Some("-3")), 0);
        assert_eq!(f(Some("abc")), 60);
        assert_eq!(f(Some("1.5")), 60);
        assert_eq!(f(Some("0")), 0);
    }
}
