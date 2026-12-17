//! Secrets of the settings file kept in the system credential store.
//!
//! The setup page puts the API hash and the session strings into the system keychain (macOS)
//! or Credential Manager (Windows) when it can, and writes only [`MARKER`] for them in the
//! settings file. Whoever reads the file swaps each marker for the stored value with
//! [`resolve`], so the rest of the program sees the variables exactly as if the file held them.
//! Where no credential store can be used the values stay in the file, as before.
//!
//! Each item is named by [`SERVICE`] and an account of the variable name and the settings
//! file's path ([`account`]), so a second settings file (`TELEGRAM_MCP_ENV_FILE`) never shares
//! items with the default one.
//!
//! On macOS a keychain item may be read without a confirmation only by the program that wrote
//! it. The server reads the items, so the server binary does every keychain operation: other
//! programs send it [`Request`]s on stdin (`telegram-mcp --keychain-helper`) and read a
//! [`Response`] from its stdout.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The value written to the settings file for a variable kept in the credential store.
pub const MARKER: &str = "@keychain";

/// Service name of the credential store items.
pub const SERVICE: &str = "telegram-mcp";

/// Prefix of throwaway services that tests may use instead of [`SERVICE`].
pub const TEST_SERVICE_PREFIX: &str = "telegram-mcp-test-";

/// Environment variable that names a test service ([`TEST_SERVICE_PREFIX`]) to use instead of
/// [`SERVICE`], so a test never touches the real items. Other values are ignored.
pub const SERVICE_VAR: &str = "TELEGRAM_MCP_KEYCHAIN_SERVICE";

/// The service of the items: [`SERVICE`], or the test service [`SERVICE_VAR`] names.
#[must_use]
pub fn service(get: impl Fn(&str) -> Option<String>) -> String {
    get(SERVICE_VAR)
        .filter(|s| s.starts_with(TEST_SERVICE_PREFIX) && allowed_service(s))
        .unwrap_or_else(|| SERVICE.to_owned())
}

/// The command-line flag that runs the server binary as the credential store helper.
pub const HELPER_FLAG: &str = "--keychain-helper";

/// Whether the variable holds a secret that belongs in the credential store: the API hash and
/// the session strings.
#[must_use]
pub fn is_secret(name: &str) -> bool {
    name == "TELEGRAM_API_HASH"
        || name == "TELEGRAM_SESSION_STRING"
        || name.starts_with("TELEGRAM_SESSION_STRING_")
}

/// Whether a settings file value says that the real value is in the credential store.
#[must_use]
pub fn is_marker(value: &str) -> bool {
    value.trim() == MARKER
}

/// Whether a helper may use this service: the real one or a test's own.
#[must_use]
pub fn allowed_service(service: &str) -> bool {
    service == SERVICE
        || service
            .strip_prefix(TEST_SERVICE_PREFIX)
            .is_some_and(|rest| !rest.is_empty())
}

/// The account of the item that holds `var` of the settings file at `settings`.
#[must_use]
pub fn account(settings: &Path, var: &str) -> String {
    let path = std::path::absolute(settings).unwrap_or_else(|_| settings.to_path_buf());
    format!("{var}@{}", path.display())
}

/// One credential store operation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Checks that the store can be used, without touching any item.
    Probe,
    /// Reads an item: `Value(None)` when there is none.
    Get {
        /// Item account.
        account: String,
    },
    /// Creates or replaces an item.
    Set {
        /// Item account.
        account: String,
        /// The secret.
        value: String,
    },
    /// Deletes an item; deleting a missing item succeeds.
    Delete {
        /// Item account.
        account: String,
    },
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Probe => f.write_str("Probe"),
            Self::Get { account } => write!(f, "Get({account})"),
            Self::Set { account, .. } => write!(f, "Set({account}, ***)"),
            Self::Delete { account } => write!(f, "Delete({account})"),
        }
    }
}

/// The result of one [`Op`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Done; for [`Op::Get`] the value, if the item exists.
    Value(Option<String>),
    /// Failed, with the reason (never the secret).
    Error(String),
}

impl Outcome {
    /// The same failure for every operation.
    #[must_use]
    pub fn all_failed(ops: &[Op], reason: &str) -> Vec<Self> {
        ops.iter().map(|_| Self::Error(reason.to_owned())).collect()
    }

    const fn ok(&self) -> bool {
        matches!(self, Self::Value(_))
    }
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Value(None) => f.write_str("Done"),
            Self::Value(Some(_)) => f.write_str("Value(***)"),
            Self::Error(e) => write!(f, "Error({e})"),
        }
    }
}

/// What a helper reads on stdin.
#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    /// [`SERVICE`], or a test service.
    pub service: String,
    /// Operations, run in order.
    pub ops: Vec<Op>,
}

/// What a helper writes on stdout: one outcome per operation.
#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    /// In the order of the operations.
    pub results: Vec<Outcome>,
}

/// A credential store.
pub trait SecretStore: Send + Sync {
    /// Runs the operations in order and returns one outcome for each.
    fn apply(&self, ops: &[Op]) -> Vec<Outcome>;

    /// Whether the store can be used at all.
    fn available(&self) -> bool {
        self.apply(&[Op::Probe]).first().is_some_and(Outcome::ok)
    }
}

/// The store of systems without a supported credential store: every operation fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoStore;

impl SecretStore for NoStore {
    fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
        Outcome::all_failed(ops, "no system credential store is available")
    }
}

/// A variable whose marker could not be replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    /// Variable name.
    pub var: String,
    /// Why: the item is missing or the store failed.
    pub reason: String,
    /// The store answered, but has no such item.
    pub missing: bool,
}

/// The variables of `vars` that hold a marker, and the operations that read their items.
fn lookups(vars: &BTreeMap<String, String>, settings: &Path) -> (Vec<String>, Vec<Op>) {
    let names: Vec<String> = vars
        .iter()
        .filter(|(_, v)| is_marker(v))
        .map(|(k, _)| k.clone())
        .collect();
    let ops = names
        .iter()
        .map(|var| Op::Get {
            account: account(settings, var),
        })
        .collect();
    (names, ops)
}

/// Puts the read values into `vars` and removes the variables that could not be read.
/// `results[i]` answers `names[i]`; `None` means no answer came in time.
fn settle(
    vars: &mut BTreeMap<String, String>,
    names: Vec<String>,
    results: Vec<Option<Outcome>>,
) -> Resolved {
    let mut done = Resolved::default();
    let mut results = results.into_iter();
    for var in names {
        let reason = match results.next().flatten() {
            Some(Outcome::Value(Some(value))) => {
                vars.insert(var, value);
                continue;
            }
            Some(Outcome::Value(None)) => None,
            Some(Outcome::Error(e)) => Some(e),
            None => {
                vars.remove(&var);
                done.waiting.push(var);
                continue;
            }
        };
        vars.remove(&var);
        done.unresolved.push(Unresolved {
            var,
            missing: reason.is_none(),
            reason: reason.unwrap_or_else(|| "the item is missing".to_owned()),
        });
    }
    done
}

/// Replaces every marker in `vars` with the value from `store`. Variables whose item cannot be
/// read are removed and returned, so the caller can say why they are missing.
pub fn resolve(
    vars: &mut BTreeMap<String, String>,
    settings: &Path,
    store: &dyn SecretStore,
) -> Vec<Unresolved> {
    let (names, ops) = lookups(vars, settings);
    if names.is_empty() {
        return Vec::new();
    }
    let mut results = store.apply(&ops).into_iter();
    let results = ops
        .iter()
        .map(|_| {
            Some(results.next().unwrap_or_else(|| {
                Outcome::Error("no answer from the credential store".to_owned())
            }))
        })
        .collect();
    settle(vars, names, results).unresolved
}

/// What [`resolve_within`] could not put into the variables.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// Items that are missing or that the store refused.
    pub unresolved: Vec<Unresolved>,
    /// Variables whose item gave no answer in time: on macOS the system is most likely asking
    /// the user whether this program may read it.
    pub waiting: Vec<String>,
}

/// Like [`resolve`], but waits at most `limit` for the store, for all items together.
///
/// The keychain of macOS asks the user before a program it does not know yet (a new build
/// after an update) reads an item, and that question has no time limit. The items are read
/// one by one on a thread of their own; whatever has not been answered when `limit` is over is
/// left out of `vars` and listed in [`Resolved::waiting`]. The thread is left behind: it holds
/// nothing but the store, and it ends with the process (or its `exec`).
pub fn resolve_within(
    vars: &mut BTreeMap<String, String>,
    settings: &Path,
    store: Box<dyn SecretStore>,
    limit: std::time::Duration,
) -> Resolved {
    let (names, ops) = lookups(vars, settings);
    if names.is_empty() {
        return Resolved::default();
    }
    let deadline = std::time::Instant::now() + limit;
    let mut results: Vec<Option<Outcome>> = vec![None; ops.len()];
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Outcome)>();
    let reader = std::thread::Builder::new()
        .name("keychain".to_owned())
        .spawn(move || {
            for (i, op) in ops.iter().enumerate() {
                let outcome = store
                    .apply(std::slice::from_ref(op))
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| {
                        Outcome::Error("no answer from the credential store".to_owned())
                    });
                if tx.send((i, outcome)).is_err() {
                    break;
                }
            }
        });
    if let Err(e) = reader {
        let reason = format!("cannot start reading the credential store: {e}");
        results.fill(Some(Outcome::Error(reason)));
        return settle(vars, names, results);
    }
    let mut left = names.len();
    while left > 0 {
        let wait = deadline.saturating_duration_since(std::time::Instant::now());
        let Ok((i, outcome)) = rx.recv_timeout(wait) else {
            break;
        };
        if let Some(slot) = results.get_mut(i) {
            *slot = Some(outcome);
        }
        left -= 1;
    }
    settle(vars, names, results)
}

/// Set by the server on itself when it starts again with the settings applied: the variables
/// whose keychain item gave no answer in time, separated by commas (see [`resolve_within`]).
pub const WAITING_VAR: &str = "TELEGRAM_MCP_KEYCHAIN_WAITING";

/// The secret variables named in [`WAITING_VAR`].
#[must_use]
pub fn waiting(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    get(WAITING_VAR).map_or_else(Vec::new, |v| {
        v.split(',')
            .map(str::trim)
            .filter(|n| is_secret(n))
            .map(str::to_owned)
            .collect()
    })
}

/// Puts the secrets among `changes` into `store` and returns the changes to write to the
/// settings file instead: [`MARKER`] for each secret the store took, the plain value for each it
/// refused. Secrets already in the file as plain values (`before`) move to the store as well.
/// A removed secret (`None`) is deleted from the store.
pub fn store_changes(
    before: &BTreeMap<String, String>,
    changes: &[(&str, Option<&str>)],
    settings: &Path,
    store: &dyn SecretStore,
) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = changes
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
        .collect();
    // Index into `out` of each operation's variable.
    let mut targets: Vec<usize> = Vec::new();
    let mut ops: Vec<Op> = Vec::new();
    let movable = |v: &str| !v.is_empty() && !is_marker(v);
    for (i, (name, value)) in changes.iter().enumerate() {
        if !is_secret(name) {
            continue;
        }
        let account = account(settings, name);
        match value {
            Some(v) if movable(v) => ops.push(Op::Set {
                account,
                value: (*v).to_owned(),
            }),
            Some(_) => continue,
            None => ops.push(Op::Delete { account }),
        }
        targets.push(i);
    }
    for (name, value) in before {
        if is_secret(name) && movable(value) && !changes.iter().any(|(k, _)| k == name) {
            ops.push(Op::Set {
                account: account(settings, name),
                value: value.clone(),
            });
            out.push((name.clone(), None));
            targets.push(out.len() - 1);
        }
    }
    if ops.is_empty() {
        return out;
    }
    let results = store.apply(&ops);
    let mut keep = vec![true; out.len()];
    for (n, (op, i)) in ops.iter().zip(targets).enumerate() {
        let stored = results.get(n).is_some_and(Outcome::ok);
        match op {
            Op::Set { .. } if stored => out[i].1 = Some(MARKER.to_owned()),
            // The store refused: a changed value stays plain in the file, a value that was
            // only being moved stays where it is.
            Op::Set { .. } if i >= changes.len() => keep[i] = false,
            _ => {}
        }
    }
    let mut keep = keep.into_iter();
    out.retain(|_| keep.next().unwrap_or(true));
    out
}

/// Where the saved secrets are: `Some(true)` in the store, `Some(false)` in the file (at least
/// one is plain), `None` when the file has none.
#[must_use]
pub fn kept_in_store(vars: &BTreeMap<String, String>) -> Option<bool> {
    let mut any = None;
    for (name, value) in vars {
        if !is_secret(name) || value.trim().is_empty() {
            continue;
        }
        if !is_marker(value) {
            return Some(false);
        }
        any = Some(true);
    }
    any
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    /// An in-memory store that can be told to fail.
    #[derive(Default)]
    struct FakeStore {
        items: Mutex<BTreeMap<String, String>>,
        broken: bool,
        calls: Mutex<Vec<Op>>,
    }

    impl SecretStore for FakeStore {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            self.calls
                .lock()
                .map(|mut c| c.extend(ops.iter().cloned()))
                .ok();
            if self.broken {
                return Outcome::all_failed(ops, "locked");
            }
            let Ok(mut items) = self.items.lock() else {
                return Outcome::all_failed(ops, "poisoned");
            };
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

    impl FakeStore {
        fn item(&self, account: &str) -> Option<String> {
            self.items.lock().ok()?.get(account).cloned()
        }
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
        fn put(&self, account: String, value: &str) {
            if let Ok(mut items) = self.items.lock() {
                items.insert(account, value.to_owned());
            }
        }
    }

    fn path() -> PathBuf {
        PathBuf::from("/home/me/.config/telegram-mcp/.env")
    }

    fn vars(text: &str) -> BTreeMap<String, String> {
        crate::envfile::parse(text)
    }

    #[test]
    fn secrets_and_markers() {
        assert!(is_secret("TELEGRAM_API_HASH"));
        assert!(is_secret("TELEGRAM_SESSION_STRING"));
        assert!(is_secret("TELEGRAM_SESSION_STRING_WORK"));
        assert!(!is_secret("TELEGRAM_API_ID"));
        assert!(!is_secret("TELEGRAM_SESSION_STRINGS"));
        assert!(!is_secret("TELEGRAM_ALLOWED_CHAT_IDS"));
        assert!(is_marker("@keychain"));
        assert!(is_marker(" @keychain "));
        assert!(!is_marker("@keychain2"));
        assert!(!is_marker("1BVts"));
        assert!(allowed_service("telegram-mcp"));
        assert!(allowed_service("telegram-mcp-test-1234"));
        assert!(!allowed_service("telegram-mcp-test-"));
        assert!(!allowed_service("login"));
        let named = |v: &'static str| move |k: &str| (k == SERVICE_VAR).then(|| v.to_owned());
        assert_eq!(service(named("telegram-mcp-test-1")), "telegram-mcp-test-1");
        assert_eq!(service(named("other")), SERVICE);
        assert_eq!(service(named("telegram-mcp-test-")), SERVICE);
        assert_eq!(service(|_| None), SERVICE);
    }

    #[test]
    fn accounts_name_the_settings_file() {
        let a = account(&path(), "TELEGRAM_SESSION_STRING");
        let b = account(Path::new("/srv/other.env"), "TELEGRAM_SESSION_STRING");
        assert_ne!(a, b);
        assert!(a.starts_with("TELEGRAM_SESSION_STRING@"));
        assert!(
            a.ends_with("/.config/telegram-mcp/.env") || cfg!(windows),
            "{a}"
        );
        assert_ne!(a, account(&path(), "TELEGRAM_SESSION_STRING_WORK"));
    }

    #[test]
    fn markers_resolve_from_the_store() {
        let store = FakeStore::default();
        store.put(account(&path(), "TELEGRAM_SESSION_STRING"), "1session");
        store.put(account(&path(), "TELEGRAM_API_HASH"), "hash");
        let mut env = vars(
            "TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING=@keychain\n\
             TELEGRAM_SESSION_STRING_WORK=@keychain\nTELEGRAM_SESSION_STRING_OLD=plain\n",
        );
        let missing = resolve(&mut env, &path(), &store);
        assert_eq!(env.get("TELEGRAM_API_ID").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("TELEGRAM_API_HASH").map(String::as_str),
            Some("hash")
        );
        assert_eq!(
            env.get("TELEGRAM_SESSION_STRING").map(String::as_str),
            Some("1session")
        );
        assert_eq!(
            env.get("TELEGRAM_SESSION_STRING_OLD").map(String::as_str),
            Some("plain")
        );
        assert!(!env.contains_key("TELEGRAM_SESSION_STRING_WORK"));
        assert_eq!(
            missing,
            vec![Unresolved {
                var: "TELEGRAM_SESSION_STRING_WORK".into(),
                reason: "the item is missing".into(),
                missing: true,
            }]
        );
        // One batch for all markers.
        assert_eq!(store.calls(), 3);
    }

    #[test]
    fn a_broken_store_drops_the_markers() {
        let store = FakeStore {
            broken: true,
            ..FakeStore::default()
        };
        let mut env = vars("TELEGRAM_SESSION_STRING=@keychain\nA=1\n");
        let missing = resolve(&mut env, &path(), &store);
        assert_eq!(env.len(), 1);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].reason, "locked");
        assert!(!missing[0].missing);
        // Nothing to resolve: the store is not asked.
        let quiet = FakeStore::default();
        let mut env = vars("A=1\n");
        assert_eq!(resolve(&mut env, &path(), &quiet), []);
        assert_eq!(quiet.calls(), 0);
    }

    /// A store that answers the first `quick` reads at once and then takes `delay` for each.
    struct Slow {
        items: BTreeMap<String, String>,
        quick: usize,
        delay: std::time::Duration,
        reads: Mutex<usize>,
    }

    impl SecretStore for Slow {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            ops.iter()
                .map(|op| {
                    let n = {
                        let mut reads = self.reads.lock().unwrap();
                        *reads += 1;
                        *reads
                    };
                    if n > self.quick {
                        std::thread::sleep(self.delay);
                    }
                    match op {
                        Op::Get { account } => Outcome::Value(self.items.get(account).cloned()),
                        _ => Outcome::Value(None),
                    }
                })
                .collect()
        }
    }

    fn slow(quick: usize, delay: std::time::Duration) -> Box<dyn SecretStore> {
        let items = [
            ("TELEGRAM_API_HASH", "hash"),
            ("TELEGRAM_SESSION_STRING", "1main"),
            ("TELEGRAM_SESSION_STRING_WORK", "1work"),
        ]
        .into_iter()
        .map(|(var, value)| (account(&path(), var), value.to_owned()))
        .collect();
        Box::new(Slow {
            items,
            quick,
            delay,
            reads: Mutex::new(0),
        })
    }

    const MARKED: &str = "TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=@keychain\n\
                          TELEGRAM_SESSION_STRING=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n";

    #[test]
    fn a_quick_store_resolves_within_the_limit() {
        let mut env = vars(MARKED);
        let done = resolve_within(
            &mut env,
            &path(),
            slow(3, std::time::Duration::ZERO),
            std::time::Duration::from_secs(5),
        );
        assert_eq!(done, Resolved::default());
        assert_eq!(
            env.get("TELEGRAM_API_HASH").map(String::as_str),
            Some("hash")
        );
        assert_eq!(
            env.get("TELEGRAM_SESSION_STRING_WORK").map(String::as_str),
            Some("1work")
        );
        // Missing items and refusals are reported as before.
        let mut env = vars("TELEGRAM_SESSION_STRING_GONE=@keychain\n");
        let done = resolve_within(
            &mut env,
            &path(),
            Box::new(FakeStore::default()),
            std::time::Duration::from_secs(5),
        );
        assert!(env.is_empty());
        assert_eq!(done.waiting, Vec::<String>::new());
        assert!(done.unresolved[0].missing);
        // Nothing to read: no thread, no wait.
        let mut env = vars("A=1\n");
        let started = std::time::Instant::now();
        let done = resolve_within(
            &mut env,
            &path(),
            slow(0, std::time::Duration::from_secs(60)),
            std::time::Duration::from_secs(60),
        );
        assert_eq!(done, Resolved::default());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_store_that_does_not_answer_is_given_up_on() {
        let limit = std::time::Duration::from_millis(300);
        let mut env = vars(MARKED);
        let started = std::time::Instant::now();
        // The first read answers, the second hangs well past the limit.
        let done = resolve_within(
            &mut env,
            &path(),
            slow(1, std::time::Duration::from_secs(30)),
            limit,
        );
        let took = started.elapsed();
        assert!(took >= limit && took < limit * 4, "{took:?}");
        assert_eq!(done.unresolved, []);
        assert_eq!(
            done.waiting,
            ["TELEGRAM_SESSION_STRING", "TELEGRAM_SESSION_STRING_WORK"]
        );
        // Unset, not left as markers.
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["TELEGRAM_API_HASH", "TELEGRAM_API_ID"]
        );
        assert_eq!(
            env.get("TELEGRAM_API_HASH").map(String::as_str),
            Some("hash")
        );
    }

    #[test]
    fn the_waiting_list_names_only_secrets() {
        let get = |v: &'static str| move |k: &str| (k == WAITING_VAR).then(|| v.to_owned());
        assert_eq!(
            waiting(get("TELEGRAM_API_HASH, TELEGRAM_SESSION_STRING_WORK,PATH,")),
            ["TELEGRAM_API_HASH", "TELEGRAM_SESSION_STRING_WORK"]
        );
        assert_eq!(waiting(|_| None), Vec::<String>::new());
    }

    #[test]
    fn saving_moves_secrets_to_the_store() {
        let store = FakeStore::default();
        let before = vars("TELEGRAM_API_ID=1\nTELEGRAM_SESSION_STRING_OLD=old-plain\n");
        let changes = [
            ("TELEGRAM_API_ID", Some("1")),
            ("TELEGRAM_API_HASH", Some("hash")),
            ("TELEGRAM_SESSION_STRING", Some("1new")),
        ];
        let out = store_changes(&before, &changes, &path(), &store);
        let marker = Some(MARKER.to_owned());
        assert_eq!(
            out,
            vec![
                ("TELEGRAM_API_ID".into(), Some("1".into())),
                ("TELEGRAM_API_HASH".into(), marker.clone()),
                ("TELEGRAM_SESSION_STRING".into(), marker.clone()),
                ("TELEGRAM_SESSION_STRING_OLD".into(), marker),
            ]
        );
        assert_eq!(
            store.item(&account(&path(), "TELEGRAM_SESSION_STRING")),
            Some("1new".into())
        );
        assert_eq!(
            store.item(&account(&path(), "TELEGRAM_SESSION_STRING_OLD")),
            Some("old-plain".into())
        );
        // The file now reads back to the same values.
        let text = crate::envfile::set(
            "TELEGRAM_API_ID=1\nTELEGRAM_SESSION_STRING_OLD=old-plain\n",
            &out.iter()
                .map(|(k, v)| (k.as_str(), v.as_deref()))
                .collect::<Vec<_>>(),
        );
        assert!(
            !text.contains("old-plain") && !text.contains("1new"),
            "{text}"
        );
        let mut env = vars(&text);
        assert_eq!(kept_in_store(&env), Some(true));
        assert_eq!(resolve(&mut env, &path(), &store), []);
        assert_eq!(
            env.get("TELEGRAM_SESSION_STRING_OLD").map(String::as_str),
            Some("old-plain")
        );
    }

    #[test]
    fn removing_a_secret_deletes_its_item() {
        let store = FakeStore::default();
        let key = account(&path(), "TELEGRAM_SESSION_STRING_WORK");
        store.put(key.clone(), "s");
        let before = vars("TELEGRAM_SESSION_STRING_WORK=@keychain\n");
        let out = store_changes(
            &before,
            &[("TELEGRAM_SESSION_STRING_WORK", None)],
            &path(),
            &store,
        );
        assert_eq!(out, vec![("TELEGRAM_SESSION_STRING_WORK".into(), None)]);
        assert_eq!(store.item(&key), None);
    }

    #[test]
    fn a_refusing_store_keeps_values_in_the_file() {
        let store = FakeStore {
            broken: true,
            ..FakeStore::default()
        };
        let before = vars("TELEGRAM_SESSION_STRING_OLD=old-plain\nX=1\n");
        let out = store_changes(
            &before,
            &[("TELEGRAM_SESSION_STRING", Some("1new")), ("X", None)],
            &path(),
            &store,
        );
        // The new value is written as is; the old one is left alone.
        assert_eq!(
            out,
            vec![
                ("TELEGRAM_SESSION_STRING".into(), Some("1new".into())),
                ("X".into(), None),
            ]
        );
        assert_eq!(kept_in_store(&before), Some(false));
        assert_eq!(kept_in_store(&vars("X=1\n")), None);
        assert!(!store.available());
        assert!(FakeStore::default().available());
        assert!(!NoStore.available());
    }

    #[test]
    fn nothing_secret_asks_nothing() {
        let store = FakeStore::default();
        let out = store_changes(
            &vars("TELEGRAM_SESSION_STRING=@keychain\n"),
            &[("TELEGRAM_ALLOWED_CHAT_IDS", Some("1,2"))],
            &path(),
            &store,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(store.calls(), 0);
    }

    #[test]
    fn the_protocol_hides_secrets_in_debug_output() {
        let op = Op::Set {
            account: "A@/x".into(),
            value: "secret".into(),
        };
        assert!(!format!("{op:?}").contains("secret"));
        assert!(!format!("{:?}", Outcome::Value(Some("secret".into()))).contains("secret"));
        let json = serde_json::to_string(&Request {
            service: SERVICE.into(),
            ops: vec![op.clone(), Op::Probe],
        })
        .unwrap_or_default();
        assert_eq!(
            json,
            r#"{"service":"telegram-mcp","ops":[{"op":"set","account":"A@/x","value":"secret"},{"op":"probe"}]}"#
        );
        let back: Request = serde_json::from_str(&json).unwrap_or(Request {
            service: String::new(),
            ops: Vec::new(),
        });
        assert_eq!(back.ops, vec![op, Op::Probe]);
        let reply = serde_json::to_string(&Response {
            results: vec![
                Outcome::Value(None),
                Outcome::Value(Some("v".into())),
                Outcome::Error("e".into()),
            ],
        })
        .unwrap_or_default();
        assert_eq!(
            reply,
            r#"{"results":[{"value":null},{"value":"v"},{"error":"e"}]}"#
        );
    }
}
