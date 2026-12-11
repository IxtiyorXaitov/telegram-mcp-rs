//! Accounts and their clients: discovery from the environment, connecting, the authorization and
//! expected-username checks, and `get_client(account)`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tg_client::updates::{OwnUpdates, RunnerConfig};
use tg_client::{Client, ClientConfig, SessionStore, TcpNetwork};
use tg_net::{Connector, DcEnvironment};
use tg_session::{SessionData, StringSession};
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

/// `_require_api_credentials`.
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

/// `_resolve_session_path`.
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

/// `_discover_accounts` over `(name, value)` pairs in process order. The session pool
/// (`TELEGRAM_SESSION_STRINGS`) takes its first entry; slot locking is not done here.
///
/// # Errors
/// [`RuntimeError::NoAccounts`].
pub fn discover_accounts(
    vars: &[(String, String)],
    resolve: impl Fn(&str) -> PathBuf,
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
        let pool = get("TELEGRAM_SESSION_STRINGS").and_then(|p| {
            p.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                .find(|s| !s.is_empty())
        });
        let others = !accounts.is_empty();
        if let Some(first) = pool {
            put(
                &mut accounts,
                "default".into(),
                SessionSource::String(first.to_owned()),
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
            let mut tl = path.as_os_str().to_owned();
            tl.push(".session");
            let tl = PathBuf::from(tl);
            if fresh && tl.is_file() {
                let data = tg_session::SqliteSessionFile::read(&tl)
                    .and_then(|s| s.to_session_data(&tl))
                    .map_err(|e| err(&e))?;
                store.import(data).await.map_err(|e| err(&e))?;
                tracing::info!(path = %tl.display(), "imported the session file");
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

/// `_connect_authorized_client` for one account.
///
/// # Errors
pub async fn connect_account(
    spec: &AccountSpec,
    creds: &Credentials,
    get: impl Fn(&str) -> Option<String>,
) -> Result<ConnectOutcome, RuntimeError> {
    let label = &spec.label;
    let store = SessionStore::new(open_store(spec).await?, DcEnvironment::Production);
    let proxy = tg_net::proxy_from_env(label)
        .map_err(|e| RuntimeError::Start(format!("Error starting client: {e}")))?;
    let net = TcpNetwork::new(Connector::new(proxy), DcEnvironment::Production, false);
    let mut cfg = ClientConfig::new(creds.api_id);
    cfg.init = init_params(creds.api_id, &get);
    let (client, incoming) = Client::connect(cfg, net, store.clone())
        .await
        .map_err(|e| RuntimeError::Start(format!("Error starting client: {e}")))?;

    let authorized = client.invoke(&functions::updates::GetState).await.is_ok();
    if !authorized {
        client.disconnect().await;
        if spec.optional {
            return Ok(ConnectOutcome::Skipped(format!(
                "Skipping account '{label}': TELEGRAM_SESSION_NAME names a session that is not logged in, and labelled accounts are configured. Unset TELEGRAM_SESSION_NAME or log that session in to use it as the default account."
            )));
        }
        return Err(RuntimeError::Start(format!(
            "Error starting client: Telegram client '{label}' is not authorized. Interactive phone login is disabled for the MCP server because it runs over stdio. Generate a session string with `uv run session_string_generator.py`, then set TELEGRAM_SESSION_STRING or TELEGRAM_SESSION_STRING_<LABEL> in .env. For existing file sessions, run the login outside the MCP server first."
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
    })))
}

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
    let outcomes = futures::future::join_all(
        specs
            .iter()
            .map(|spec| connect_account(spec, creds, get.clone())),
    )
    .await;
    let mut list = Vec::new();
    for outcome in outcomes {
        match outcome? {
            ConnectOutcome::Connected(a) => list.push(a),
            ConnectOutcome::Skipped(msg) => report(&msg),
        }
    }
    report("Warming entity caches (background)...");
    let warm: Vec<Arc<Account>> = list.clone();
    tokio::spawn(async move {
        let report = &report;
        let runs = warm.iter().map(|a| async move {
            match a.client.iter_dialogs(tg_client::DialogParams::default()).await {
                Ok(mut it) => loop {
                    match it.next().await {
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(e) => {
                            if e.to_string().contains("BOT_METHOD_INVALID") {
                                report(&format!("Skipping entity cache pre-warm for bot client '{}' (dialogs restricted for bots).",
                                    a.label));
                            } else {
                                report(&format!("Entity cache warm failed for '{}': {e}", a.label));
                            }
                            break;
                        }
                    }
                },
                Err(e) => report(&format!("Entity cache warm failed for '{}': {e}", a.label)),
            }
        });
        futures::future::join_all(runs).await;
        report("Entity caches warmed.");
    });
    Ok(Accounts::new(list))
}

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

    /// `is_multi_mode()`.
    #[must_use]
    pub fn is_multi(&self) -> bool {
        self.list.len() > 1
    }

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
        let a = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_WORK", "s1"),
                ("TELEGRAM_SESSION_NAME_My-Home", "home"),
                ("TELEGRAM_SESSION_STRINGS", "a, b"),
                ("TELEGRAM_SESSION_NAME", "telegram_session"),
            ]),
            resolve,
        )
        .unwrap();
        assert_eq!(labels(&a), ["work", "my_home", "default"]);
        assert_eq!(a[2].source, SessionSource::String("a".into()));

        let a = discover_accounts(
            &vars(&[
                ("TELEGRAM_SESSION_STRING_X", "s1"),
                ("TELEGRAM_SESSION_NAME", "tg"),
            ]),
            resolve,
        )
        .unwrap();
        assert!(a[1].optional);
        let a =
            discover_accounts(&vars(&[("TELEGRAM_SESSION_NAME", ":memory:")]), resolve).unwrap();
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
        )
        .unwrap();
        assert_eq!(labels(&a), ["my_work", "default"]);
        assert_eq!(a[0].source, SessionSource::String("2".into()));
        assert_eq!(a[1].source, SessionSource::String("d".into()));

        assert!(matches!(
            discover_accounts(&[], resolve),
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
}
