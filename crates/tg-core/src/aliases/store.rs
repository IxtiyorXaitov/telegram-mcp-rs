//! The aliases file: location, tolerant reads and atomic, owner-only writes.

use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use super::record::{Aliases, records_from_json, records_to_json};
use crate::json;

/// Errors from reading or writing the aliases file.
#[derive(Debug, thiserror::Error)]
pub enum AliasStoreError {
    /// The file exists but could not be read or parsed, so a write would destroy it.
    #[error(
        "Saved contacts could not be read; no changes were written. Check the aliases file and retry."
    )]
    Unreadable,
    /// Creating, writing or renaming a file failed.
    #[error("aliases file I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The aliases could not be serialized.
    #[error("aliases could not be serialized: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// `TELEGRAM_ALIASES_FILE` when set and non-empty, else
/// `$XDG_STATE_HOME/telegram-mcp/aliases.json`, with `~/.local/state` standing in for an unset
/// or empty `XDG_STATE_HOME`.
#[must_use]
pub fn aliases_file_path(
    aliases_file_env: Option<&str>,
    xdg_state_home: Option<&str>,
    home: &Path,
) -> PathBuf {
    if let Some(path) = aliases_file_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    let base = match xdg_state_home.filter(|v| !v.is_empty()) {
        Some(base) => PathBuf::from(base),
        None => home.join(".local").join("state"),
    };
    base.join("telegram-mcp").join("aliases.json")
}

fn system_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The aliases file.
#[derive(Debug, Clone)]
pub struct AliasStore {
    path: PathBuf,
    legacy_path: Option<PathBuf>,
    clock: fn() -> u64,
}

enum ReadOutcome {
    Missing,
    Unreadable,
    Object(Map<String, Value>),
}

impl AliasStore {
    /// A store at `path`. `legacy_path` is read instead when `path` does not exist; pass it
    /// only when no explicit `TELEGRAM_ALIASES_FILE` override is configured. The legacy file
    /// is never written.
    #[must_use]
    pub fn new(path: PathBuf, legacy_path: Option<PathBuf>) -> Self {
        Self {
            path,
            legacy_path,
            clock: system_unix_seconds,
        }
    }

    /// The store the environment describes: [`aliases_file_path`] for the location, and the
    /// legacy file as a read fallback only when the override variable is unset or empty.
    #[must_use]
    pub fn from_env(
        aliases_file_env: Option<&str>,
        xdg_state_home: Option<&str>,
        home: &Path,
        legacy_path: Option<PathBuf>,
    ) -> Self {
        let override_set = aliases_file_env.is_some_and(|v| !v.is_empty());
        Self::new(
            aliases_file_path(aliases_file_env, xdg_state_home, home),
            if override_set { None } else { legacy_path },
        )
    }

    /// Replaces the clock used to name quarantined files (Unix seconds).
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = clock;
        self
    }

    /// The file this store writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_object(path: &Path) -> ReadOutcome {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return ReadOutcome::Missing,
            Err(_) => return ReadOutcome::Unreadable,
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => ReadOutcome::Object(map),
            _ => ReadOutcome::Unreadable,
        }
    }

    /// Loads all aliases.
    ///
    /// A missing file is empty. A damaged one (unreadable, not JSON, not an object) is empty
    /// too, because this runs on every chat resolution and must not take tools down; with
    /// `strict` it is an error instead, so a read-modify-write never overwrites data it could
    /// not read. Bad rows are skipped and good ones kept.
    ///
    /// # Errors
    /// [`AliasStoreError::Unreadable`] when `strict` and the file is damaged.
    pub fn load(&self, strict: bool) -> Result<Aliases, AliasStoreError> {
        let path = match &self.legacy_path {
            Some(legacy) if !self.path.exists() => legacy.as_path(),
            _ => self.path.as_path(),
        };
        match Self::read_object(path) {
            ReadOutcome::Missing => Ok(Aliases::new()),
            ReadOutcome::Unreadable => {
                tracing::warn!("Ignoring unreadable aliases file; saved aliases were not changed.");
                if strict {
                    Err(AliasStoreError::Unreadable)
                } else {
                    Ok(Aliases::new())
                }
            }
            ReadOutcome::Object(map) => Ok(records_from_json(&map)),
        }
    }

    /// Tolerant [`Self::load`]: a damaged file reads as empty.
    #[must_use]
    pub fn load_lenient(&self) -> Aliases {
        self.load(false).unwrap_or_default()
    }

    /// Writes all aliases atomically with owner-only permissions.
    ///
    /// The parent directory is created. An existing file that cannot be read as a JSON object
    /// is moved aside to `<stem>.corrupt-<unix seconds>` rather than overwritten. Keys are
    /// re-normalised. The new content goes to a fresh `0600` temporary file with an
    /// unpredictable name in the same directory, is synced, and replaces the old file by a
    /// rename, so a crash leaves either the old or the new file.
    ///
    /// # Errors
    /// I/O failures while creating, writing or renaming files.
    pub fn save(&self, aliases: &Aliases) -> Result<(), AliasStoreError> {
        let parent = parent_dir(&self.path);
        fs::create_dir_all(&parent)?;
        if self.path.exists() && matches!(Self::read_object(&self.path), ReadOutcome::Unreadable) {
            let quarantine = with_suffix(&self.path, &format!(".corrupt-{}", (self.clock)()));
            fs::rename(&self.path, quarantine)?;
        }
        let text = json::dumps_indent2(&Value::Object(records_to_json(aliases)))?;
        let (tmp_path, file) = create_temp(&parent, &self.path)?;
        let written =
            write_synced(file, text.as_bytes()).and_then(|()| fs::rename(&tmp_path, &self.path));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        sync_dir(&parent);
        Ok(())
    }

    /// Load (strictly), apply `mutate`, save, all under an exclusive
    /// lock on `<path>.lock`, so two concurrent read-modify-write cycles cannot lose a write.
    ///
    /// # Errors
    /// [`AliasStoreError::Unreadable`] when the existing file is damaged (nothing is written),
    /// or an I/O error.
    pub fn update<R>(&self, mutate: impl FnOnce(&mut Aliases) -> R) -> Result<R, AliasStoreError> {
        fs::create_dir_all(parent_dir(&self.path))?;
        let lock = open_lock_file(&self.path)?;
        lock.lock()?;
        let mut aliases = self.load(true)?;
        let result = mutate(&mut aliases);
        self.save(&aliases)?;
        // Closing the file releases the lock.
        drop(lock);
        Ok(result)
    }
}

fn write_synced(mut file: File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Replaces the last suffix of the file name: the suffix is `name[i..]` for the last dot `i`
/// with `0 < i < len(name) - 1`; otherwise the name has no suffix and the new one is appended.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let stem = match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name.get(..i).unwrap_or(&name),
        _ => name.as_str(),
    };
    path.with_file_name(format!("{stem}{suffix}"))
}

fn temp_name(target: &Path, attempt: u64) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let token = RandomState::new().hash_one((n, attempt, nanos, std::process::id()));
    let name = target
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    format!("{name}.{token:016x}.tmp")
}

fn create_temp(dir: &Path, target: &Path) -> io::Result<(PathBuf, File)> {
    let mut last_err = None;
    for attempt in 0..16 {
        let path = dir.join(temp_name(target, attempt));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("no free temporary file name")))
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(PathBuf::from(lock_path))
}

/// Makes the rename durable. Best effort: some platforms cannot open directories.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aliases::AliasRecord;

    fn ids(a: &Aliases) -> Vec<(String, i64)> {
        a.iter().map(|(k, v)| (k.clone(), v.id())).collect()
    }

    fn one(alias: &str, id: i64) -> Aliases {
        let mut a = Aliases::new();
        a.insert(alias.to_owned(), AliasRecord::from_id(id));
        a
    }

    #[test]
    fn default_paths() {
        let home = Path::new("/home/u");
        assert_eq!(
            aliases_file_path(Some("/x/a.json"), Some("/s"), home),
            PathBuf::from("/x/a.json")
        );
        assert_eq!(
            aliases_file_path(Some(""), Some("/s"), home),
            PathBuf::from("/s/telegram-mcp/aliases.json")
        );
        assert_eq!(
            aliases_file_path(None, Some(""), home),
            PathBuf::from("/home/u/.local/state/telegram-mcp/aliases.json")
        );
        let s = AliasStore::from_env(Some("/x/a.json"), None, home, Some("/l".into()));
        assert!(s.legacy_path.is_none());
        let s = AliasStore::from_env(Some(""), None, home, Some("/l".into()));
        assert_eq!(s.legacy_path.as_deref(), Some(Path::new("/l")));
    }

    #[test]
    fn suffixes() {
        let f = |p: &str| with_suffix(Path::new(p), ".corrupt-1");
        assert_eq!(f("/d/aliases.json"), PathBuf::from("/d/aliases.corrupt-1"));
        assert_eq!(f("/d/aliases"), PathBuf::from("/d/aliases.corrupt-1"));
        assert_eq!(f("/d/.hidden"), PathBuf::from("/d/.hidden.corrupt-1"));
        assert_eq!(f("/d/a."), PathBuf::from("/d/a..corrupt-1"));
        assert_eq!(f("/d/a.b.c"), PathBuf::from("/d/a.b.corrupt-1"));
        assert_eq!(parent_dir(Path::new("x.json")), PathBuf::from("."));
    }

    #[test]
    fn missing_and_corrupt_reads() {
        let dir = tempfile::tempdir().unwrap();
        let store = AliasStore::new(dir.path().join("aliases.json"), None);
        assert!(store.load(true).unwrap().is_empty());
        fs::write(store.path(), "not json").unwrap();
        assert!(store.load(false).unwrap().is_empty());
        assert!(matches!(store.load(true), Err(AliasStoreError::Unreadable)));
        fs::write(store.path(), r#"["a list, not an object"]"#).unwrap();
        assert!(store.load_lenient().is_empty());
        fs::write(store.path(), r#"{"ok": 5, "bad": {"id": "not-an-int"}}"#).unwrap();
        assert_eq!(ids(&store.load_lenient()), [("ok".to_owned(), 5)]);
        assert_eq!(
            AliasStoreError::Unreadable.to_string(),
            "Saved contacts could not be read; no changes were written. Check the aliases file and retry."
        );
    }

    #[test]
    fn save_writes_reference_bytes_with_owner_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("missing")
            .join("nested")
            .join("aliases.json");
        let store = AliasStore::new(path.clone(), None);
        let mut a = Aliases::new();
        a.insert("Работа".into(), AliasRecord::from_id(-1_001_234_567_890));
        a.insert(
            "b".into(),
            AliasRecord::new(2, Some("Bob \"B\""), Some("work")),
        );
        store.save(&a).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"работа\": {\n    \"id\": -1001234567890\n  },\n  \"b\": {\n    \"id\": 2,\n    \"name\": \"Bob \\\"B\\\"\",\n    \"account\": \"work\"\n  }\n}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let loaded = store.load(true).unwrap();
        assert_eq!(
            ids(&loaded),
            [
                ("работа".to_owned(), -1_001_234_567_890),
                ("b".to_owned(), 2)
            ]
        );
        assert_eq!(loaded["работа"].name(), None);
        assert_eq!(loaded["b"].account(), Some("work"));
    }

    #[test]
    fn round_trip_keeps_unknown_keys_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = AliasStore::new(dir.path().join("aliases.json"), None);
        fs::write(
            store.path(),
            r#"{"x": {"extra": [1], "id": "7", "account": "a"}}"#,
        )
        .unwrap();
        let loaded = store.load(true).unwrap();
        store.save(&loaded).unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            "{\n  \"x\": {\n    \"extra\": [\n      1\n    ],\n    \"id\": 7,\n    \"account\": \"a\",\n    \"name\": null\n  }\n}"
        );
    }

    #[test]
    fn corrupt_files_are_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            AliasStore::new(dir.path().join("aliases.json"), None).with_clock(|| 1_712_345_678);
        fs::write(store.path(), "{ broken").unwrap();
        store.save(&one("андрей", 1)).unwrap();
        assert_eq!(ids(&store.load_lenient()), [("андрей".to_owned(), 1)]);
        let q = dir.path().join("aliases.corrupt-1712345678");
        assert_eq!(fs::read_to_string(q).unwrap(), "{ broken");

        fs::write(store.path(), r#"["not", "an", "object"]"#).unwrap();
        let store = store.with_clock(|| 1_712_345_679);
        store.save(&one("андрей", 1)).unwrap();
        assert!(dir.path().join("aliases.corrupt-1712345679").exists());
    }

    #[test]
    fn legacy_file_is_read_but_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.json");
        fs::write(&legacy, r#"{"старый": 42}"#).unwrap();
        let path = dir
            .path()
            .join("empty")
            .join("telegram-mcp")
            .join("aliases.json");
        let store = AliasStore::new(path.clone(), Some(legacy.clone()));
        assert_eq!(ids(&store.load_lenient()), [("старый".to_owned(), 42)]);
        store
            .update(|a| a.insert("новый".into(), AliasRecord::from_id(1)))
            .unwrap();
        assert_eq!(fs::read_to_string(&legacy).unwrap(), r#"{"старый": 42}"#);
        assert_eq!(
            ids(&store.load_lenient()),
            [("старый".to_owned(), 42), ("новый".to_owned(), 1)]
        );
        assert!(path.with_file_name("aliases.json.lock").exists());
    }

    #[test]
    fn update_keeps_every_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = AliasStore::new(dir.path().join("m").join("aliases.json"), None);
        store.save(&one("первый", 1)).unwrap();
        store
            .update(|a| a.insert("второй".into(), AliasRecord::from_id(2)))
            .unwrap();
        let existed = store
            .update(|a| a.insert("третий".into(), AliasRecord::from_id(3)).is_some())
            .unwrap();
        assert!(!existed);
        assert_eq!(
            ids(&store.load_lenient()),
            [
                ("первый".to_owned(), 1),
                ("второй".to_owned(), 2),
                ("третий".to_owned(), 3)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn update_refuses_to_overwrite_an_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = AliasStore::new(dir.path().join("aliases.json"), None);
        store.save(&one("важный", 1)).unwrap();
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read anything; the check is meaningless then.
        let readable = fs::read(store.path()).is_ok();
        let result = store.update(|a| a.insert("новый".into(), AliasRecord::from_id(2)));
        if !readable {
            assert!(matches!(result, Err(AliasStoreError::Unreadable)));
            assert!(store.load_lenient().is_empty());
        }
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(ids(&store.load_lenient())[0], ("важный".to_owned(), 1));
    }

    #[test]
    fn save_reports_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        // The parent "directory" is a file, so it cannot be created.
        let blocker = dir.path().join("file");
        fs::write(&blocker, "x").unwrap();
        let store = AliasStore::new(blocker.join("aliases.json"), None);
        let err = store.save(&Aliases::new()).unwrap_err();
        assert!(matches!(err, AliasStoreError::Io(_)));
        assert!(err.to_string().starts_with("aliases file I/O failed"));
    }
}
