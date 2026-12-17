//! The settings file the page writes: credentials, sessions and chat access.
//!
//! The API hash and the session strings go to the system keychain when it takes them (see
//! [`tg_core::secrets`]); the file then holds only a marker for them.
//!
//! The page reads every item the file names once, when it is first opened ([`read_secrets`]).
//! After an update macOS asks the user whether the new build of `telegram-mcp` may read them;
//! that question is better asked here, with the page explaining it, than when an AI app starts
//! the server, which cannot wait for it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tg_core::envfile;
use tg_core::secrets::{self, SecretStore};

use super::{App, Failure};

/// Prefix of the session variables.
const SESSION_VAR: &str = "TELEGRAM_SESSION_STRING";
const ALLOWED: &str = "TELEGRAM_ALLOWED_CHAT_IDS";
const BLOCKED: &str = "TELEGRAM_BLOCKED_CHAT_IDS";

/// The settings file's variables as written, markers included (empty when it does not exist).
pub(crate) fn read(app: &App) -> BTreeMap<String, String> {
    app.settings
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or_else(BTreeMap::new, |t| envfile::parse(&t))
}

/// How far the page is with reading the keychain items of the settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reading {
    /// Not started: the page has not been opened yet.
    Idle,
    /// Waiting for the keychain, on macOS often for the user's answer.
    Pending,
    /// Read, or nothing to read. Items that are missing are reported by the accounts that
    /// need them.
    Done,
    /// The keychain refused or failed, with the reason.
    Failed(String),
}

impl Reading {
    pub(crate) fn json(&self) -> Value {
        match self {
            Self::Idle | Self::Pending => json!({ "state": "reading", "error": null }),
            Self::Done => json!({ "state": "done", "error": null }),
            Self::Failed(e) => json!({ "state": "failed", "error": e }),
        }
    }
}

/// Starts reading the keychain items of the settings file in the background, unless that is
/// under way or done. With `again`, a read that failed starts over. No time limit: on macOS
/// the user may be answering a dialog.
pub(crate) fn read_secrets(app: &Arc<App>, again: bool) {
    let start = app.reading.send_if_modified(|r| {
        let go = matches!(r, Reading::Idle) || (again && matches!(r, Reading::Failed(_)));
        if go {
            *r = Reading::Pending;
        }
        go
    });
    if !start {
        return;
    }
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let reader = Arc::clone(&app);
        let outcome =
            tokio::task::spawn_blocking(move || reader.env.read_secrets(&*reader.secrets)).await;
        let reading = match outcome {
            Ok(unresolved) => unresolved
                .into_iter()
                .find(|u| !u.missing)
                .map_or(Reading::Done, |u| Reading::Failed(u.reason)),
            Err(e) => Reading::Failed(e.to_string()),
        };
        app.reading.send_replace(reading);
    });
}

/// Waits until a read started by [`read_secrets`] is over, so no second keychain dialog asks
/// for the same items.
pub(crate) async fn secrets_read(app: &App) {
    let mut rx = app.reading.subscribe();
    let _ = rx.wait_for(|r| *r != Reading::Pending).await;
}

/// Why a saved value cannot be read from the keychain.
pub(crate) enum Unreadable {
    /// The keychain has no item for it (deleted by hand, or another computer's file).
    Missing,
    /// The keychain failed or refused.
    Failed(String),
}

/// The value of `var`, read from the keychain when the file holds a marker for it. `Ok(None)`
/// when nothing is saved.
pub(crate) async fn value(app: &App, var: &str) -> Result<Option<String>, Unreadable> {
    let Some(saved) = read(app).remove(var).filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    if !secrets::is_marker(&saved) {
        return Ok(Some(saved));
    }
    secrets_read(app).await;
    if let Some(known) = app.env.secret(var) {
        return Ok(Some(known));
    }
    let Some(path) = app.settings.clone() else {
        return Err(Unreadable::Failed(
            "no settings file can be named".to_owned(),
        ));
    };
    let store = Arc::clone(&app.secrets);
    let var = var.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut one = BTreeMap::from([(var.clone(), saved)]);
        match secrets::resolve(&mut one, &path, &*store).pop() {
            Some(u) if u.missing => Err(Unreadable::Missing),
            Some(u) => Err(Unreadable::Failed(u.reason)),
            None => Ok(one.remove(&var)),
        }
    })
    .await
    .map_err(|e| Unreadable::Failed(e.to_string()))?
}

/// Sets (or removes, for `None`) variables in the settings file. Secrets are put in the
/// keychain when it takes them, and secrets still in the file move there as well; a removed
/// secret is deleted from the keychain.
pub(crate) async fn save(app: &App, changes: &[(&str, Option<&str>)]) -> Result<(), Failure> {
    let path = app.settings.clone().ok_or_else(|| {
        Failure::bad("No settings file can be named: set HOME or TELEGRAM_MCP_ENV_FILE.")
    })?;
    let store = Arc::clone(&app.secrets);
    let changes: Vec<(String, Option<String>)> = changes
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
        .collect();
    let saved = changes.clone();
    tokio::task::spawn_blocking(move || write(&path, &changes, &*store))
        .await
        .map_err(|e| Failure::bad(e.to_string()))??;
    // What the page wrote is known now and need not be read back from the keychain.
    for (name, value) in &saved {
        if secrets::is_secret(name) {
            let value = value.as_deref().filter(|v| !v.trim().is_empty());
            app.env.remember(name, value);
        }
    }
    Ok(())
}

fn write(
    path: &Path,
    changes: &[(String, Option<String>)],
    store: &dyn SecretStore,
) -> Result<(), Failure> {
    let before = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(Failure::bad(format!(
                "{} cannot be read: {e}",
                path.display()
            )));
        }
    };
    let changes: Vec<(&str, Option<&str>)> = changes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();
    let planned = secrets::store_changes(&envfile::parse(&before), &changes, path, store);
    let planned: Vec<(&str, Option<&str>)> = planned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();
    envfile::write_private(path, &envfile::set(&before, &planned))
        .map_err(|e| Failure::bad(format!("{} cannot be written: {e}", path.display())))
}

/// Where the saved secrets are kept: `keychain` or `file`.
pub(crate) fn backend(app: &App, vars: &BTreeMap<String, String>) -> &'static str {
    if secrets::kept_in_store(vars).unwrap_or(app.keychain) {
        "keychain"
    } else {
        "file"
    }
}

/// Labels of the saved sessions: `""` for the default account.
pub(crate) fn accounts(vars: &BTreeMap<String, String>) -> Vec<String> {
    vars.iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .filter_map(|(k, _)| {
            let rest = k.strip_prefix(SESSION_VAR)?;
            if rest.is_empty() {
                Some(String::new())
            } else {
                rest.strip_prefix('_').map(str::to_ascii_lowercase)
            }
        })
        .collect()
}

/// Entries of a list variable, as written.
fn entries(vars: &BTreeMap<String, String>, name: &str) -> Vec<String> {
    vars.get(name).map_or_default(|v| {
        v.split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// Chat ids of a list variable; names and topic entries are kept as text.
fn list(vars: &BTreeMap<String, String>, name: &str) -> Vec<Value> {
    entries(vars, name)
        .into_iter()
        .map(|t| t.parse::<i64>().map_or_else(|_| json!(t), |n| json!(n)))
        .collect()
}

/// The access rule as the page shows it.
pub(crate) fn access(vars: &BTreeMap<String, String>) -> Value {
    let allow = list(vars, ALLOWED);
    let block = list(vars, BLOCKED);
    if !allow.is_empty() {
        json!({ "mode": "allow", "chats": allow })
    } else if !block.is_empty() {
        json!({ "mode": "block", "chats": block })
    } else {
        json!({ "mode": "all", "chats": [] })
    }
}

/// An entry of an access list: a chat id, or text such as `@team` or `-100123:4`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Entry {
    Id(i64),
    Text(String),
}

/// The changes that save the access rule `mode` with `chosen`. The page shows one list (the
/// allowlist when it has entries, else the blocklist); a blocklist kept beside a shown
/// allowlist is left as it is.
pub(crate) fn access_changes(
    saved: &BTreeMap<String, String>,
    mode: &str,
    chosen: &[Entry],
) -> Result<Vec<(&'static str, Option<String>)>, String> {
    let mut list: Vec<String> = Vec::new();
    for entry in chosen {
        let text = match entry {
            Entry::Id(n) => n.to_string(),
            Entry::Text(t) => t.trim().to_owned(),
        };
        if text.is_empty() || text.contains(',') || text.chars().any(char::is_whitespace) {
            return Err(format!(
                "{text:?} is not a chat id, @username or chat:topic entry."
            ));
        }
        if !list.contains(&text) {
            list.push(text);
        }
    }
    let joined = list.join(",");
    let allow_shown = !entries(saved, ALLOWED).is_empty();
    match mode {
        "all" => Ok(vec![(ALLOWED, None), (BLOCKED, None)]),
        "allow" | "block" if list.is_empty() => Err("Choose at least one chat.".to_owned()),
        "allow" if allow_shown => Ok(vec![(ALLOWED, Some(joined))]),
        "allow" => Ok(vec![(ALLOWED, Some(joined)), (BLOCKED, None)]),
        "block" => Ok(vec![(ALLOWED, None), (BLOCKED, Some(joined))]),
        _ => Err("Unknown access mode.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tg_core::secrets::{Op, Outcome};

    use super::*;

    #[test]
    fn sessions_are_read_by_label() {
        let vars = envfile::parse(
            "TELEGRAM_SESSION_STRING=abc\nTELEGRAM_SESSION_STRING_WORK=def\nTELEGRAM_SESSION_STRING_X=\nOTHER=1\n",
        );
        assert_eq!(accounts(&vars), vec![String::new(), "work".to_owned()]);
        let vars = envfile::parse("TELEGRAM_SESSION_STRING_WORK=@keychain\n");
        assert_eq!(accounts(&vars), vec!["work".to_owned()]);
    }

    #[test]
    fn access_prefers_the_allowlist() {
        let vars = envfile::parse(
            "TELEGRAM_ALLOWED_CHAT_IDS=-100123, @team\nTELEGRAM_BLOCKED_CHAT_IDS=5\n",
        );
        assert_eq!(
            access(&vars),
            json!({"mode": "allow", "chats": [-100_123, "@team"]})
        );
        let vars = envfile::parse("TELEGRAM_BLOCKED_CHAT_IDS=5\n");
        assert_eq!(access(&vars), json!({"mode": "block", "chats": [5]}));
        assert_eq!(
            access(&BTreeMap::new()),
            json!({"mode": "all", "chats": []})
        );
    }

    fn chosen(json: Value) -> Vec<Entry> {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn saving_access_keeps_written_entries() {
        let saved = envfile::parse(
            "TELEGRAM_ALLOWED_CHAT_IDS=-100123,@team,-100555:7\nTELEGRAM_BLOCKED_CHAT_IDS=@spam\n",
        );
        // Names and topics come back as the page sends them; the hidden blocklist stays.
        assert_eq!(
            access_changes(
                &saved,
                "allow",
                &chosen(json!([-100_123, "@team", "-100555:7", 42, 42]))
            ),
            Ok(vec![(
                ALLOWED,
                Some("-100123,@team,-100555:7,42".to_owned())
            )])
        );
        // Moving the shown list to the blocklist clears the allowlist.
        assert_eq!(
            access_changes(&saved, "block", &chosen(json!(["@team"]))),
            Ok(vec![(ALLOWED, None), (BLOCKED, Some("@team".to_owned()))])
        );
        // From a shown blocklist, an allowlist replaces it.
        let saved = envfile::parse("TELEGRAM_BLOCKED_CHAT_IDS=@spam\n");
        assert_eq!(
            access_changes(&saved, "allow", &chosen(json!([1]))),
            Ok(vec![(ALLOWED, Some("1".to_owned())), (BLOCKED, None)])
        );
        assert_eq!(
            access_changes(&saved, "all", &[]),
            Ok(vec![(ALLOWED, None), (BLOCKED, None)])
        );
        assert!(access_changes(&saved, "allow", &[]).is_err());
        assert!(access_changes(&saved, "other", &chosen(json!([1]))).is_err());
        assert!(access_changes(&saved, "allow", &chosen(json!(["a,b"]))).is_err());
        assert!(access_changes(&saved, "allow", &chosen(json!(["a b"]))).is_err());
        assert!(access_changes(&saved, "allow", &chosen(json!([" "]))).is_err());
    }

    /// A keychain that holds items in memory, or refuses everything.
    #[derive(Default)]
    struct Memory {
        items: Mutex<BTreeMap<String, String>>,
        refuse: bool,
    }

    impl SecretStore for Memory {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            if self.refuse {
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

    #[test]
    fn the_file_keeps_markers_or_plain_values() {
        let dir = std::env::temp_dir().join(format!("tg-login-settings-{}", std::process::id()));
        let path = dir.join(".env");
        let change = |k: &str, v: Option<&str>| vec![(k.to_owned(), v.map(str::to_owned))];

        let keychain = Memory::default();
        write(
            &path,
            &change("TELEGRAM_SESSION_STRING", Some("1abc")),
            &keychain,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "TELEGRAM_SESSION_STRING=@keychain\n");
        assert_eq!(keychain.items.lock().unwrap().len(), 1);
        write(&path, &change("TELEGRAM_SESSION_STRING", None), &keychain).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert!(keychain.items.lock().unwrap().is_empty());

        let refusing = Memory {
            refuse: true,
            ..Memory::default()
        };
        write(
            &path,
            &change("TELEGRAM_SESSION_STRING", Some("1abc")),
            &refusing,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "TELEGRAM_SESSION_STRING=1abc\n");
        // The next save with a working keychain moves it there.
        write(&path, &change("TELEGRAM_API_ID", Some("5")), &keychain).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "TELEGRAM_SESSION_STRING=@keychain\nTELEGRAM_API_ID=5\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A keychain that asks the user before every read: each answer sent on the channel lets
    /// one read through (`true`) or refuses it.
    struct Asking {
        items: BTreeMap<String, String>,
        answers: Mutex<std::sync::mpsc::Receiver<bool>>,
    }

    impl SecretStore for Asking {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            let allowed = self
                .answers
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or(false);
            if !allowed {
                return Outcome::all_failed(ops, "denied");
            }
            ops.iter()
                .map(|op| match op {
                    Op::Get { account } => Outcome::Value(self.items.get(account).cloned()),
                    _ => Outcome::Value(None),
                })
                .collect()
        }
    }

    fn page(store: Asking, settings: &Path) -> Arc<App> {
        let env = crate::Env {
            dotenv: envfile::parse(
                "TELEGRAM_API_ID=5\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n",
            ),
            secrets: std::sync::RwLock::default(),
            settings: Some(settings.to_path_buf()),
        };
        Arc::new(App {
            token: String::new(),
            port: 0,
            env,
            settings: Some(settings.to_path_buf()),
            secrets: Arc::new(store),
            keychain: true,
            reading: tokio::sync::watch::Sender::new(Reading::Idle),
            setup: tokio::sync::Mutex::default(),
            vars: Box::new(|_| None),
            server: std::path::PathBuf::new(),
            telegram: None,
            last_seen: std::sync::atomic::AtomicU64::new(0),
            stop: tokio::sync::Notify::new(),
        })
    }

    async fn settled(app: &App) -> Reading {
        tokio::time::timeout(std::time::Duration::from_secs(5), secrets_read(app))
            .await
            .unwrap();
        app.reading.borrow().clone()
    }

    #[tokio::test]
    async fn the_page_reads_the_keychain_once_and_waits_for_the_answer() {
        let dir = std::env::temp_dir().join(format!("tg-login-reading-{}", std::process::id()));
        let path = dir.join(".env");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &path,
            "TELEGRAM_API_ID=5\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n",
        )
        .unwrap();
        let items = [
            ("TELEGRAM_API_HASH", "hash"),
            ("TELEGRAM_SESSION_STRING_WORK", "1work"),
        ]
        .into_iter()
        .map(|(var, value)| (secrets::account(&path, var), value.to_owned()))
        .collect();
        let (answer, answers) = std::sync::mpsc::channel();
        let app = page(
            Asking {
                items,
                answers: Mutex::new(answers),
            },
            &path,
        );

        read_secrets(&app, false);
        assert_eq!(*app.reading.borrow(), Reading::Pending);
        assert_eq!(app.reading.borrow().json()["state"], "reading");
        // A second start while the first waits does not ask again.
        read_secrets(&app, true);
        // Accounts wait for the answer instead of asking a second time.
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            value(&app, "TELEGRAM_SESSION_STRING_WORK"),
        )
        .await;
        assert!(early.is_err());

        answer.send(false).unwrap();
        assert_eq!(settled(&app).await, Reading::Failed("denied".to_owned()));
        assert_eq!(app.reading.borrow().json()["error"], "denied");
        assert_eq!(app.env.get("TELEGRAM_API_HASH"), None);
        // Only an explicit retry reads again.
        read_secrets(&app, false);
        assert_eq!(*app.reading.borrow(), Reading::Failed("denied".to_owned()));
        read_secrets(&app, true);
        answer.send(true).unwrap();
        assert_eq!(settled(&app).await, Reading::Done);
        assert_eq!(app.env.get("TELEGRAM_API_HASH").as_deref(), Some("hash"));
        // Known now: no further read (none would be allowed).
        assert_eq!(
            value(&app, "TELEGRAM_SESSION_STRING_WORK")
                .await
                .ok()
                .flatten()
                .as_deref(),
            Some("1work")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
