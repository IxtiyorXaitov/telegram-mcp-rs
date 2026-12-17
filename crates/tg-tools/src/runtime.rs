//! Accounts and their clients: discovery from the environment, connecting, the authorization and
//! expected-username checks, and picking the client for a tool call.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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
    /// Kept in the system keychain, which did not give it in time at start-up (see
    /// [`tg_core::secrets::WAITING_VAR`]). The account cannot connect until the server starts
    /// again.
    Keychain,
}

impl std::fmt::Debug for SessionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(_) => f.write_str("String(***)"),
            Self::File(p) => write!(f, "File({})", p.display()),
            Self::Memory => f.write_str("Memory"),
            Self::Keychain => f.write_str("Keychain"),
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
        "Error: TELEGRAM_API_ID and TELEGRAM_API_HASH must be set. Run `telegram-mcp-login --web` to set them up, or create an .env file with your credentials from https://my.telegram.org/apps"
    )]
    MissingCredentials,
    /// API id is not a number.
    #[error("Error: TELEGRAM_API_ID must be an integer")]
    BadApiId,
    /// No session at all.
    #[error(
        "Error: No Telegram session configured. Run `telegram-mcp-login --web` to log in, or set TELEGRAM_SESSION_STRING or TELEGRAM_SESSION_STRING_<LABEL>."
    )]
    NoAccounts,
    /// A failure that may pass by itself (no network, Telegram unreachable, the session lock
    /// held by another process): the account is retried with backoff.
    #[error("{0}")]
    Start(String),
    /// A failure only the user can fix (logged out, wrong account, broken configuration):
    /// retried rarely, and only when the session lives in a file a new login can change.
    #[error("{0}")]
    Config(String),
}

/// The message for an account whose session Telegram no longer accepts.
#[must_use]
pub fn logged_out_message(label: &str) -> String {
    let who = if label == "default" {
        "The Telegram account".to_owned()
    } else {
        format!("Telegram account '{label}'")
    };
    let again = if label == "default" {
        "log in again".to_owned()
    } else {
        format!("log in to '{label}' again")
    };
    format!(
        "{who} is logged out: Telegram no longer accepts its session. Run `telegram-mcp-login --web` and {again}, then restart the MCP server."
    )
}

/// The message for an account whose session (or the API hash) the system keychain did not give
/// in time at start-up.
#[must_use]
pub fn keychain_waiting_message(label: &str) -> String {
    let who = if label == "default" {
        "The Telegram account".to_owned()
    } else {
        format!("Telegram account '{label}'")
    };
    if cfg!(target_os = "macos") {
        format!(
            "{who} is kept in the macOS keychain, and macOS is waiting for permission to let \
             telegram-mcp read it; this happens after an update. Run `telegram-mcp-login --web` \
             once and choose Always Allow when macOS asks, then restart the MCP server."
        )
    } else {
        format!(
            "{who} is kept in the system credential store, which did not answer in time. Run \
             `telegram-mcp-login --web` to check the saved accounts, then restart the MCP server."
        )
    }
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

/// Like [`credentials`], but when the API hash is among the `waiting` keychain variables (see
/// [`tg_core::secrets::waiting`]) and therefore unset, returns credentials without a hash:
/// [`with_keychain_waiting`] then keeps every account from connecting.
///
/// # Errors
/// As [`credentials`].
pub fn credentials_or_waiting(
    get: impl Fn(&str) -> Option<String>,
    waiting: &[String],
) -> Result<Credentials, RuntimeError> {
    match credentials(&get) {
        Err(RuntimeError::MissingCredentials) if waiting.iter().any(|v| v == API_HASH) => {
            Ok(Credentials {
                api_id: get("TELEGRAM_API_ID")
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or_default(),
                api_hash: String::new(),
            })
        }
        other => other,
    }
}

const API_HASH: &str = "TELEGRAM_API_HASH";

/// Adds the accounts whose session string the keychain did not give in time (`waiting`, the
/// variable names) to the `discovered` ones, as [`SessionSource::Keychain`]. When the API hash
/// is waiting, no account can connect, so every account waits for the keychain.
///
/// # Errors
/// The error of `discovered`, unless the waiting accounts make up for a missing session.
pub fn with_keychain_waiting(
    discovered: Result<Vec<AccountSpec>, RuntimeError>,
    waiting: &[String],
) -> Result<Vec<AccountSpec>, RuntimeError> {
    let mut accounts = match discovered {
        Ok(accounts) => accounts,
        Err(RuntimeError::NoAccounts) if !waiting.is_empty() => Vec::new(),
        Err(e) => return Err(e),
    };
    for name in waiting {
        let label = if name == "TELEGRAM_SESSION_STRING" {
            "default".to_owned()
        } else if let Some(x) = name.strip_prefix("TELEGRAM_SESSION_STRING_") {
            canonical_label(x)
        } else {
            continue;
        };
        // The session pool decides the default account before TELEGRAM_SESSION_STRING does.
        let pooled =
            |a: &AccountSpec| a.label == "default" && matches!(a.source, SessionSource::String(_));
        if !accounts.iter().any(|a| a.label == label && pooled(a)) {
            put(&mut accounts, label, SessionSource::Keychain, false);
        }
    }
    if waiting.iter().any(|v| v == API_HASH) {
        for account in &mut accounts {
            account.source = SessionSource::Keychain;
            account.optional = false;
        }
    }
    if accounts.is_empty() {
        return Err(RuntimeError::NoAccounts);
    }
    Ok(accounts)
}

/// Resolves a session name: empty, absolute and `:memory:` names are kept; a relative name
/// is taken from `project_root` when the file (or `<name>.redb`, the store that is opened, or a
/// `<name>.session` to import) exists there or `cwd` is inside the project, else it is left
/// relative.
#[must_use]
pub fn resolve_session_path(name: &str, project_root: &Path, cwd: &Path) -> PathBuf {
    let p = Path::new(name);
    if name.is_empty() || p.is_absolute() || name == ":memory:" {
        return p.to_path_buf();
    }
    let candidate = project_root.join(name);
    let exists = |c: &Path| {
        c.exists()
            || [".redb", ".session"].iter().any(|ext| {
                let mut s = c.as_os_str().to_owned();
                s.push(ext);
                Path::new(&s).exists()
            })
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
        |e: &dyn std::fmt::Display| RuntimeError::Config(format!("Error starting client: {e}"));
    match &spec.source {
        SessionSource::Memory => Ok(Arc::new(tg_session::Store::memory())),
        SessionSource::Keychain => Err(RuntimeError::Config(keychain_waiting_message(&spec.label))),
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
    if spec.source == SessionSource::Keychain {
        return Err(RuntimeError::Config(keychain_waiting_message(label)));
    }
    // Taken before the session store is opened: a redb file still open in an exiting process
    // would otherwise fail at once instead of waiting out the grace period.
    let session_lock = acquire_session_lock(&spec.source, &get).await?;
    let dc_env = DcEnvironment::from_flag(get("TELEGRAM_TEST_DC").as_deref());
    let store = SessionStore::new(open_store(spec).await?, dc_env);
    let proxy = tg_net::proxy_from_env(label)
        .map_err(|e| RuntimeError::Config(format!("Error starting client: {e}")))?;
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
                // Logged in when updates.getState succeeds; Telegram answers 401 when not.
                match client.invoke(&functions::updates::GetState).await {
                    Ok(_) => Ok((client, incoming, true)),
                    Err(e) if is_unauthorized(&e) => Ok((client, incoming, false)),
                    Err(e) => {
                        client.disconnect().await;
                        Err(e)
                    }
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
            Err(e) if is_unauthorized(&e) => {
                return Err(RuntimeError::Config(logged_out_message(label)));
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
        return Err(RuntimeError::Config(logged_out_message(label)));
    }
    client.set_authorized(true);
    let me = match client.get_me().await {
        Ok(me) => me,
        Err(e) => {
            client.disconnect().await;
            return Err(if is_unauthorized(&e) {
                RuntimeError::Config(logged_out_message(label))
            } else {
                RuntimeError::Start(format!("Error starting client: {e}"))
            });
        }
    };
    let expected = expected_username(label, &get);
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
            return Err(RuntimeError::Config(format!(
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

/// Whether Telegram refused the session itself (401: logged out, revoked, deactivated).
fn is_unauthorized(e: &tg_client::Error) -> bool {
    matches!(e, tg_client::Error::Rpc(r) if r.code == 401)
}

/// The username an account must be logged in as: `TELEGRAM_EXPECTED_USERNAME_<LABEL>`, else
/// `TELEGRAM_EXPECTED_USERNAME`, lowercased without `@`. An empty value counts as unset, so an
/// empty per-account value falls back to the global one instead of turning the check off.
fn expected_username(label: &str, get: &impl Fn(&str) -> Option<String>) -> Option<String> {
    let clean = |v: String| {
        let v = v.trim().trim_start_matches('@').to_lowercase();
        (!v.is_empty()).then_some(v)
    };
    get(&format!(
        "TELEGRAM_EXPECTED_USERNAME_{}",
        label.to_uppercase()
    ))
    .and_then(clean)
    .or_else(|| get("TELEGRAM_EXPECTED_USERNAME").and_then(clean))
}

/// Lock identity of a configured source. `None` for sessions no other process can share:
/// `:memory:` and string sessions without an auth key. Undecodable strings also give `None`; opening the store reports them.
fn session_identity(source: &SessionSource, cwd: &Path) -> Option<Vec<u8>> {
    match source {
        SessionSource::Memory | SessionSource::Keychain => None,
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
    let shared = singleton::lock_shared(get).map_err(RuntimeError::Config)?;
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

/// How long start-up waits for the first connection attempts before the MCP handshake goes
/// ahead; accounts still connecting then carry on in the background.
const START_WAIT: Duration = Duration::from_secs(20);
/// First wait before retrying an account that failed for a reason that may pass.
const RETRY_FIRST: Duration = Duration::from_secs(5);
/// Longest wait between retries of an account that keeps failing.
const RETRY_MAX: Duration = Duration::from_secs(300);
/// Wait between retries of a file session that needs the user (a new login may fix it).
const RETRY_NEEDS_USER: Duration = Duration::from_secs(600);

/// The next retry wait after `previous`, doubling up to [`RETRY_MAX`].
fn next_retry(previous: Duration) -> Duration {
    previous.saturating_mul(2).min(RETRY_MAX)
}

/// The wait before retrying an account after `error`, or `None` to stop retrying. A failure
/// that may pass waits `backoff` (the caller doubles it each time, see [`next_retry`]). A
/// failure only the user can fix (logged out, revoked, wrong account) is never retried in a
/// tight loop: only a file session is retried, every [`RETRY_NEEDS_USER`], since a new login
/// rewrites the file; a session string or `:memory:` cannot change while the server runs.
fn retry_after(
    error: &RuntimeError,
    source: &SessionSource,
    backoff: Duration,
) -> Option<Duration> {
    match error {
        RuntimeError::Config(_) => {
            matches!(source, SessionSource::File(_)).then_some(RETRY_NEEDS_USER)
        }
        _ => Some(backoff),
    }
}

/// The error a tool gets for an account that is not connected yet.
fn not_connected_message(label: &str, error: &RuntimeError) -> String {
    let reason = error.to_string();
    let reason = reason
        .strip_prefix("Error starting client: ")
        .unwrap_or(&reason);
    match error {
        RuntimeError::Config(_) => {
            format!("Error: Telegram account '{label}' is not connected. {reason}")
        }
        _ => format!(
            "Error: Telegram account '{label}' is not connected yet ({reason}). The server keeps \
             retrying in the background; check the network connection (and proxy settings, if \
             any) and try again in a moment."
        ),
    }
}

/// Server start-up: connects every account concurrently and reports progress. Accounts that
/// fail are kept and retried in the background (see [`retry_after`]), so one bad or offline
/// account never stops the server; their tools answer with the reason until they connect.
/// Returns once every account has had its first attempt, or after [`START_WAIT`].
///
/// # Errors
/// None at present: every account failure is kept for its tools to report.
pub async fn start(
    specs: Vec<AccountSpec>,
    creds: &Credentials,
    get: impl Fn(&str) -> Option<String> + Clone + Send + Sync + 'static,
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
    // The update runner fetches the difference itself after every reconnect and gap, so a
    // periodic catch-up is not needed.
    if get("TELEGRAM_CATCH_UP_INTERVAL").is_some_and(|v| !v.trim().is_empty()) {
        tracing::warn!(
            "TELEGRAM_CATCH_UP_INTERVAL has no effect and is ignored: missed updates are fetched after every reconnect and gap"
        );
    }
    let checks = connection_check_interval(get("TELEGRAM_CONNECTION_CHECK_INTERVAL"));
    let accounts = Accounts::pending(specs.iter().map(|s| s.label.clone()));
    let (first_tx, mut first_rx) = mpsc::channel::<()>(specs.len().max(1));
    for spec in specs.clone() {
        let ctx = Retry {
            accounts: accounts.clone(),
            creds: creds.clone(),
            report: Arc::clone(&report),
            checks,
        };
        let get = get.clone();
        let first = first_tx.clone();
        let task = tokio::spawn(async move { keep_connecting(spec, ctx, get, first).await });
        accounts.track(task);
    }
    drop(first_tx);
    let waited = tokio::time::timeout(START_WAIT, async {
        let mut left = specs.len();
        while left > 0 && first_rx.recv().await.is_some() {
            left -= 1;
        }
    })
    .await;
    if waited.is_err() {
        report(
            "Some Telegram accounts are still connecting; starting the MCP server without waiting for them.",
        );
    }
    Ok(accounts)
}

/// What a background connection task needs.
struct Retry {
    accounts: Accounts,
    creds: Credentials,
    report: Arc<dyn Fn(&str) + Send + Sync>,
    checks: Option<Duration>,
}

/// Connects one account, retrying with backoff while it fails (see [`retry_after`]); `first`
/// hears when the first attempt is over.
async fn keep_connecting(
    spec: AccountSpec,
    ctx: Retry,
    get: impl Fn(&str) -> Option<String> + Clone,
    first: mpsc::Sender<()>,
) {
    let label = spec.label.clone();
    let mut first = Some(first);
    let mut wait = RETRY_FIRST;
    let mut reported: Option<String> = None;
    loop {
        let outcome = connect_account(&spec, &ctx.creds, get.clone(), ctx.report.as_ref()).await;
        match outcome {
            Ok(ConnectOutcome::Connected(account)) => {
                if reported.is_some() {
                    (ctx.report)(&format!("Telegram account '{label}' is connected now."));
                }
                ctx.accounts.connected(&account);
                after_connect(&account, &ctx);
                break;
            }
            Ok(ConnectOutcome::Skipped(msg)) => {
                (ctx.report)(&msg);
                ctx.accounts.remove(&label);
                break;
            }
            Err(e) => {
                let message = not_connected_message(&label, &e);
                ctx.accounts.failed(&label, message.clone());
                let pause = retry_after(&e, &spec.source, wait);
                if reported.as_deref() == Some(e.to_string().as_str()) {
                    tracing::debug!(account = %label, error = %e, "account still not connected");
                } else {
                    let plan = match pause {
                        Some(pause) => format!(" Retrying in {}s.", pause.as_secs()),
                        None => " Not retrying; fix the problem and restart the server.".to_owned(),
                    };
                    (ctx.report)(&format!("{e}{plan}"));
                    reported = Some(e.to_string());
                }
                if let Some(first) = first.take() {
                    let _ = first.send(()).await;
                }
                let Some(pause) = pause else { break };
                tokio::time::sleep(pause).await;
                wait = next_retry(wait);
            }
        }
    }
    if let Some(first) = first.take() {
        let _ = first.send(()).await;
    }
}

/// Background work for a newly connected account: the entity cache warm-up and the optional
/// connection checks.
fn after_connect(account: &Arc<Account>, ctx: &Retry) {
    let warm = Arc::clone(account);
    let report = Arc::clone(&ctx.report);
    tokio::spawn(async move {
        match warm_entity_cache(&warm, report.as_ref()).await {
            Warm::Done => tracing::info!(account = %warm.label, "entity cache warmed"),
            Warm::Failed => report(&format!(
                "Entity cache warm-up for '{}' finished with errors; chats are resolved on first use.",
                warm.label
            )),
            Warm::Stopped => {}
        }
    });
    if let Some(interval) = ctx.checks {
        let account = Arc::clone(account);
        let report = Arc::clone(&ctx.report);
        tokio::spawn(async move {
            periodic_connection_check(&account, interval, report.as_ref()).await;
        });
    }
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
const MIN_CONNECTION_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Longest `TELEGRAM_CONNECTION_CHECK_INTERVAL` (one week); larger values are clamped.
const MAX_CONNECTION_CHECK_INTERVAL: Duration = Duration::from_hours(7 * 24);
/// Time one connection check may take.
const CONNECTION_CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait between failing checks (unless the interval is longer).
const MAX_CONNECTION_RETRY_INTERVAL: Duration = Duration::from_secs(300);

/// `TELEGRAM_CONNECTION_CHECK_INTERVAL`: the time between checks, `None` when off (unset, not a
/// number, not finite or not positive); clamped to 30 s .. one week.
fn connection_check_interval(raw: Option<String>) -> Option<Duration> {
    let value = crate::singleton::parse_float_text(&raw?)?;
    if !(value.is_finite() && value > 0.0) {
        return None;
    }
    let interval = Duration::try_from_secs_f64(value).unwrap_or(MAX_CONNECTION_CHECK_INTERVAL);
    Some(interval.clamp(MIN_CONNECTION_CHECK_INTERVAL, MAX_CONNECTION_CHECK_INTERVAL))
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
    interval: Duration,
    report: &(dyn Fn(&str) + Send + Sync),
) {
    let label = &account.label;
    let maximum = interval.max(MAX_CONNECTION_RETRY_INTERVAL);
    let mut delay = interval;
    let mut failed = false;
    loop {
        tokio::time::sleep(delay).await;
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
            delay = delay.saturating_mul(2).min(maximum);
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
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// One configured account: connected, or the error its tools answer with.
#[derive(Debug, Clone)]
enum Slot {
    Connected(Arc<Account>),
    Pending(String),
}

/// Something to run for every account once it is connected (see [`Accounts::on_connect`]).
type ConnectHook = Arc<dyn Fn(&Arc<Account>) + Send + Sync>;

#[derive(Default)]
struct AccountsInner {
    /// Every configured account in configuration order, by label.
    slots: std::sync::RwLock<Vec<(String, Slot)>>,
    hook: std::sync::Mutex<Option<ConnectHook>>,
    /// The background connection tasks, stopped on [`Accounts::close`].
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Every configured account, in configuration order. Accounts that are not connected yet stay
/// listed: a tool call for one gets the reason and the fix. Cloning shares the same list.
#[derive(Clone, Default)]
pub struct Accounts {
    inner: Arc<AccountsInner>,
}

impl std::fmt::Debug for Accounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Accounts")
            .field("labels", &self.labels())
            .finish_non_exhaustive()
    }
}

fn read<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn guard<T>(lock: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Accounts {
    /// Wraps connected accounts.
    #[must_use]
    pub fn new(list: Vec<Arc<Account>>) -> Self {
        let slots = list
            .into_iter()
            .map(|a| (a.label.clone(), Slot::Connected(a)))
            .collect();
        Self::with_slots(slots)
    }

    /// Accounts that are still connecting.
    #[must_use]
    pub fn pending(labels: impl IntoIterator<Item = String>) -> Self {
        let slots = labels
            .into_iter()
            .map(|label| {
                let message = format!(
                    "Error: Telegram account '{label}' is still connecting; try again in a moment."
                );
                (label, Slot::Pending(message))
            })
            .collect();
        Self::with_slots(slots)
    }

    fn with_slots(slots: Vec<(String, Slot)>) -> Self {
        Self {
            inner: Arc::new(AccountsInner {
                slots: std::sync::RwLock::new(slots),
                ..AccountsInner::default()
            }),
        }
    }

    /// Marks an account connected and runs the connect hook for it.
    pub fn connected(&self, account: &Arc<Account>) {
        let hook = {
            let mut slots = write(&self.inner.slots);
            match slots.iter_mut().find(|(l, _)| *l == account.label) {
                Some((_, slot)) => *slot = Slot::Connected(Arc::clone(account)),
                None => slots.push((account.label.clone(), Slot::Connected(Arc::clone(account)))),
            }
            // Read under the slot lock, so `on_connect` sees every account exactly once.
            guard(&self.inner.hook).clone()
        };
        if let Some(hook) = hook {
            hook(account);
        }
    }

    /// Records why an account is not connected; `message` is what its tools answer.
    pub fn failed(&self, label: &str, message: String) {
        let mut slots = write(&self.inner.slots);
        if let Some((_, slot)) = slots.iter_mut().find(|(l, _)| l == label)
            && matches!(slot, Slot::Pending(_))
        {
            *slot = Slot::Pending(message);
        }
    }

    /// Drops an account that turned out not to be used (an optional session not logged in).
    pub fn remove(&self, label: &str) {
        write(&self.inner.slots).retain(|(l, _)| l != label);
    }

    /// Keeps a background task to stop on [`Self::close`].
    pub fn track(&self, task: tokio::task::JoinHandle<()>) {
        guard(&self.inner.tasks).push(task);
    }

    /// Runs `hook` for every connected account: now for those already connected, and later
    /// for each one that connects.
    pub fn on_connect(&self, hook: impl Fn(&Arc<Account>) + Send + Sync + 'static) {
        let hook: ConnectHook = Arc::new(hook);
        let now: Vec<Arc<Account>> = {
            let slots = read(&self.inner.slots);
            *guard(&self.inner.hook) = Some(Arc::clone(&hook));
            slots
                .iter()
                .filter_map(|(_, s)| match s {
                    Slot::Connected(a) => Some(Arc::clone(a)),
                    Slot::Pending(_) => None,
                })
                .collect()
        };
        for account in &now {
            hook(account);
        }
    }

    /// Labels of every configured account, connected or not, in order.
    #[must_use]
    pub fn labels(&self) -> Vec<String> {
        read(&self.inner.slots)
            .iter()
            .map(|(l, _)| l.clone())
            .collect()
    }

    /// The connected accounts in order.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<Account>> {
        self.entries()
            .into_iter()
            .filter_map(|(_, a)| a.ok())
            .collect()
    }

    /// Every configured account in order: the connected account, or the error its tools
    /// answer with.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Result<Arc<Account>, String>)> {
        read(&self.inner.slots)
            .iter()
            .map(|(label, slot)| {
                let state = match slot {
                    Slot::Connected(a) => Ok(Arc::clone(a)),
                    Slot::Pending(message) => Err(message.clone()),
                };
                (label.clone(), state)
            })
            .collect()
    }

    /// Shutdown: stops the background connection attempts, disconnects every client, then
    /// releases the session locks, so a waiting successor connects only after this process
    /// has let go.
    ///
    /// Cancel-safe: a lock not yet released is released on drop or by the OS at exit.
    pub async fn close(&self) {
        for task in guard(&self.inner.tasks).drain(..) {
            task.abort();
        }
        let list = self.all();
        futures::future::join_all(list.iter().map(|a| async move {
            if tokio::time::timeout(CLOSE_TIMEOUT, a.client.disconnect())
                .await
                .is_err()
            {
                tracing::warn!(account = %a.label, "disconnect timed out on shutdown");
            }
        }))
        .await;
        for a in &list {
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
        read(&self.inner.slots).len() > 1
    }

    /// The account a tool call uses: the named one, or the only one when none is named.
    ///
    /// # Errors
    /// `Account is required...`, `Unknown account...`, or why the account is not connected.
    pub fn get(&self, account: Option<&str>) -> Result<Arc<Account>, String> {
        let slots = read(&self.inner.slots);
        let available = slots
            .iter()
            .map(|(l, _)| l.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let slot = match account {
            None => match slots.as_slice() {
                [(_, one)] => one,
                _ => {
                    return Err(format!(
                        "Account is required. Available accounts: {available}"
                    ));
                }
            },
            Some(raw) => {
                let label = canonical_label(raw);
                match slots.iter().find(|(l, _)| *l == label) {
                    Some((_, slot)) => slot,
                    None => {
                        return Err(format!(
                            "Unknown account '{raw}'. Available accounts: {available}"
                        ));
                    }
                }
            }
        };
        match slot {
            Slot::Connected(a) => Ok(Arc::clone(a)),
            Slot::Pending(message) => Err(message.clone()),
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
            "Error: TELEGRAM_API_ID and TELEGRAM_API_HASH must be set. Run `telegram-mcp-login --web` to set them up, or create an .env file with your credentials from https://my.telegram.org/apps"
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
    fn accounts_that_are_not_connected_answer_with_the_reason() {
        let accounts = Accounts::pending(["work".to_owned(), "home".to_owned()]);
        assert!(accounts.is_multi());
        assert_eq!(accounts.labels(), ["work", "home"]);
        assert!(accounts.all().is_empty());
        assert_eq!(
            accounts.get(Some("Work")).unwrap_err(),
            "Error: Telegram account 'work' is still connecting; try again in a moment."
        );
        accounts.failed("home", "Error: home is logged out".to_owned());
        assert_eq!(
            accounts.get(Some("home")).unwrap_err(),
            "Error: home is logged out"
        );
        assert_eq!(
            accounts.get(None).unwrap_err(),
            "Account is required. Available accounts: work, home"
        );
        let entries = accounts.entries();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|(_, a)| a.is_err()));
        // An optional account that is not logged in disappears.
        accounts.remove("home");
        assert!(!accounts.is_multi());
        assert!(accounts.get(None).unwrap_err().contains("'work'"));
    }

    #[test]
    fn connect_hook_sees_late_accounts_once() {
        // No account connects in an offline test; the hook is registered and kept.
        let accounts = Accounts::pending(["work".to_owned()]);
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        accounts.on_connect(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(guard(&accounts.inner.hook).is_some());
    }

    #[test]
    fn retry_policy() {
        let transient = RuntimeError::Start("Error starting client: could not connect".into());
        let logged_out = RuntimeError::Config(logged_out_message("work"));
        let file = SessionSource::File(PathBuf::from("s"));
        let string = SessionSource::String("x".into());
        assert_eq!(
            retry_after(&transient, &string, RETRY_FIRST),
            Some(RETRY_FIRST)
        );
        // A logged-out session is never retried in a tight loop.
        assert_eq!(retry_after(&logged_out, &string, RETRY_FIRST), None);
        assert_eq!(
            retry_after(&logged_out, &SessionSource::Memory, RETRY_FIRST),
            None
        );
        assert_eq!(
            retry_after(&logged_out, &file, RETRY_FIRST),
            Some(RETRY_NEEDS_USER)
        );
        let mut wait = RETRY_FIRST;
        for _ in 0..20 {
            wait = next_retry(wait);
        }
        assert_eq!(wait, RETRY_MAX);
        assert_eq!(next_retry(Duration::MAX), RETRY_MAX);
    }

    #[test]
    fn logged_out_and_not_connected_messages() {
        assert_eq!(
            logged_out_message("work"),
            "Telegram account 'work' is logged out: Telegram no longer accepts its session. Run `telegram-mcp-login --web` and log in to 'work' again, then restart the MCP server."
        );
        assert!(logged_out_message("default").starts_with("The Telegram account is logged out"));
        let msg = not_connected_message(
            "work",
            &RuntimeError::Start("Error starting client: could not connect: timeout".into()),
        );
        assert!(
            msg.contains("'work'") && msg.contains("could not connect: timeout"),
            "{msg}"
        );
        assert!(msg.contains("retrying"), "{msg}");
        let msg = not_connected_message("work", &RuntimeError::Config(logged_out_message("work")));
        assert!(msg.contains("telegram-mcp-login --web"), "{msg}");
    }

    #[test]
    fn empty_per_account_username_falls_back_to_the_global_one() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let get = env(&[
            ("TELEGRAM_EXPECTED_USERNAME_WORK", " "),
            ("TELEGRAM_EXPECTED_USERNAME", "@Boss"),
        ]);
        assert_eq!(expected_username("work", &get), Some("boss".to_owned()));
        let get = env(&[
            ("TELEGRAM_EXPECTED_USERNAME_WORK", "@Me"),
            ("TELEGRAM_EXPECTED_USERNAME", "boss"),
        ]);
        assert_eq!(expected_username("work", &get), Some("me".to_owned()));
        assert_eq!(expected_username("work", &env(&[])), None);
        assert_eq!(
            expected_username("work", &env(&[("TELEGRAM_EXPECTED_USERNAME", "")])),
            None
        );
    }

    #[tokio::test]
    async fn start_keeps_going_when_accounts_fail() {
        let specs = vec![
            AccountSpec {
                label: "work".into(),
                source: SessionSource::String("not a session".into()),
                optional: false,
            },
            AccountSpec {
                label: "home".into(),
                source: SessionSource::String("also broken".into()),
                optional: false,
            },
        ];
        let creds = Credentials {
            api_id: 1,
            api_hash: "h".into(),
        };
        let started = std::time::Instant::now();
        let accounts = start(specs, &creds, |_| None, Arc::new(|_: &str| {}))
            .await
            .unwrap();
        // Both failures are final (a session string cannot change), so start-up does not wait.
        assert!(started.elapsed() < START_WAIT);
        assert_eq!(accounts.labels(), ["work", "home"]);
        let err = accounts.get(Some("home")).unwrap_err();
        assert!(
            err.starts_with("Error: Telegram account 'home' is not connected."),
            "{err}"
        );
        accounts.close().await;
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn sessions_the_keychain_did_not_give_still_show_up() {
        let resolve = |n: &str| PathBuf::from(n);
        let first = |_: &[String]| Ok(0);
        let found = discover_accounts(
            &vars(&[("TELEGRAM_SESSION_STRING_HOME", "s1")]),
            resolve,
            first,
        );
        let a = with_keychain_waiting(
            found,
            &names(&["TELEGRAM_SESSION_STRING_WORK", "TELEGRAM_SESSION_STRING"]),
        )
        .unwrap();
        assert_eq!(labels(&a), ["home", "work", "default"]);
        assert_eq!(a[0].source, SessionSource::String("s1".into()));
        assert_eq!(a[1].source, SessionSource::Keychain);
        assert_eq!(a[2].source, SessionSource::Keychain);

        // Only waiting accounts: no "no session" error.
        let found = discover_accounts(&vars(&[]), resolve, first);
        let a = with_keychain_waiting(found, &names(&["TELEGRAM_SESSION_STRING_WORK"])).unwrap();
        assert_eq!(labels(&a), ["work"]);
        // Nothing waiting: the discovery stands as it is.
        let found = discover_accounts(&vars(&[]), resolve, first);
        assert!(matches!(
            with_keychain_waiting(found, &[]),
            Err(RuntimeError::NoAccounts)
        ));
        // The session pool keeps the default account.
        let found = discover_accounts(&vars(&[("TELEGRAM_SESSION_STRINGS", "a")]), resolve, first);
        let a = with_keychain_waiting(found, &names(&["TELEGRAM_SESSION_STRING"])).unwrap();
        assert_eq!(a[0].source, SessionSource::String("a".into()));

        // Without the API hash nothing can connect.
        let found = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_HOME", "s1"),
                ("TELEGRAM_SESSION_NAME", "tg"),
            ]),
            resolve,
            first,
        );
        let a = with_keychain_waiting(found, &names(&["TELEGRAM_API_HASH"])).unwrap();
        assert_eq!(labels(&a), ["home", "default"]);
        assert!(
            a.iter()
                .all(|s| s.source == SessionSource::Keychain && !s.optional)
        );
    }

    #[test]
    fn a_waiting_api_hash_is_not_a_missing_one() {
        let get = |k: &str| (k == "TELEGRAM_API_ID").then(|| "77".to_owned());
        assert!(matches!(
            credentials_or_waiting(get, &[]),
            Err(RuntimeError::MissingCredentials)
        ));
        let creds = credentials_or_waiting(get, &names(&["TELEGRAM_API_HASH"])).unwrap();
        assert_eq!(creds.api_id, 77);
        assert_eq!(creds.api_hash, "");
        // A waiting session does not excuse a missing hash.
        assert!(credentials_or_waiting(get, &names(&["TELEGRAM_SESSION_STRING"])).is_err());
    }

    #[tokio::test]
    async fn accounts_waiting_for_the_keychain_say_how_to_fix_it() {
        let specs = vec![AccountSpec {
            label: "work".into(),
            source: SessionSource::Keychain,
            optional: false,
        }];
        let creds = Credentials {
            api_id: 1,
            api_hash: String::new(),
        };
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        let started = std::time::Instant::now();
        let accounts = start(
            specs,
            &creds,
            |_| None,
            Arc::new(move |l: &str| seen.lock().unwrap().push(l.to_owned())),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        let err = accounts.get(None).unwrap_err();
        assert!(
            err.starts_with("Error: Telegram account 'work' is not connected. Telegram account 'work' is kept in the"),
            "{err}"
        );
        assert!(err.contains("telegram-mcp-login --web"), "{err}");
        if cfg!(target_os = "macos") {
            assert!(err.contains("Always Allow"), "{err}");
        }
        // Reported once, and not retried: the environment cannot change while the server runs.
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines.iter().any(|l| l.contains("Not retrying")),
            "{lines:?}"
        );
        assert!(keychain_waiting_message("default").starts_with("The Telegram account is kept"));
        accounts.close().await;
    }

    #[test]
    fn relative_session_names_find_the_redb_store() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = Path::new("/elsewhere");
        assert_eq!(
            resolve_session_path("tg", root.path(), elsewhere),
            PathBuf::from("tg")
        );
        std::fs::write(root.path().join("tg.redb"), b"").unwrap();
        assert_eq!(
            resolve_session_path("tg", root.path(), elsewhere),
            root.path().join("tg")
        );
        std::fs::write(root.path().join("old.session"), b"").unwrap();
        assert_eq!(
            resolve_session_path("old", root.path(), elsewhere),
            root.path().join("old")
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
        assert_eq!(f("10"), Some(Duration::from_secs(30)));
        assert_eq!(f(" 90.5 "), Some(Duration::from_millis(90_500)));
        assert_eq!(f("1e3"), Some(Duration::from_secs(1000)));
        // Huge values no longer overflow: they are clamped to a week.
        assert_eq!(f("1e300"), Some(MAX_CONNECTION_CHECK_INTERVAL));
        assert_eq!(f("1e12"), Some(MAX_CONNECTION_CHECK_INTERVAL));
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
