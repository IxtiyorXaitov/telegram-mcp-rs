//! Metadata-only audit log for destructive message operations.
//!
//! Each event is one JSON line appended to `TELEGRAM_AUDIT_LOG` (or `telegram_audit.log` in
//! the per-user state folder). Message text is never written. On Unix the file is created
//! readable by its owner only. A failure to write the log never fails the tool; the first one
//! is logged as a warning.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value};

use crate::json;
use crate::strconv;
use crate::time::DateTime;

/// Default file name in the default folder.
pub const DEFAULT_AUDIT_FILE: &str = "telegram_audit.log";

/// The stripped `TELEGRAM_AUDIT_LOG` made absolute, or
/// `<default_dir>/telegram_audit.log`.
#[must_use]
pub fn audit_log_path(env_value: Option<&str>, default_dir: &Path) -> PathBuf {
    let configured = env_value.map_or("", strconv::strip);
    if configured.is_empty() {
        return default_dir.join(DEFAULT_AUDIT_FILE);
    }
    let path = PathBuf::from(configured);
    // Resolution is not strict: a missing file still gives an absolute path.
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir().map_or(path.clone(), |cwd| cwd.join(&path))
    };
    fs::canonicalize(&absolute).unwrap_or(absolute)
}

/// One audit event.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuditEvent<'a> {
    /// Tool name.
    pub tool: &'a str,
    /// The chat argument as given (integer or string).
    pub chat_id: Value,
    /// `attempted`, `refused`, `deleted`, `failed`, ...
    pub outcome: &'a str,
    /// Account label, if any.
    pub account: Option<&'a str>,
    /// Message IDs involved.
    pub message_ids: Option<Vec<i64>>,
    /// The `revoke` flag of a deletion.
    pub revoke: Option<bool>,
    /// Extra metadata; left out when empty.
    pub extra: Option<Map<String, Value>>,
}

impl AuditEvent<'_> {
    /// The JSON line (with its trailing newline) for this event at time `now`, in
    /// [`json::dumps`] layout.
    #[must_use]
    pub fn to_line(&self, now: DateTime) -> String {
        let mut record = Map::new();
        record.insert("timestamp".into(), Value::from(now.isoformat()));
        record.insert(
            "account".into(),
            self.account.map_or(Value::Null, Value::from),
        );
        record.insert("tool".into(), Value::from(self.tool));
        record.insert("chat_id".into(), self.chat_id.clone());
        record.insert(
            "message_ids".into(),
            self.message_ids.clone().map_or(Value::Null, Value::from),
        );
        record.insert(
            "revoke".into(),
            self.revoke.map_or(Value::Null, Value::from),
        );
        record.insert("outcome".into(), Value::from(self.outcome));
        if let Some(extra) = self.extra.as_ref().filter(|e| !e.is_empty()) {
            record.insert("extra".into(), Value::Object(extra.clone()));
        }
        let mut line = json::dumps_value(&Value::Object(record));
        line.push('\n');
        line
    }
}

/// An append-only audit log file.
#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    lock: Mutex<()>,
    /// Whether a failed write was already reported.
    warned: AtomicBool,
}

impl AuditLog {
    /// A log writing to `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
            warned: AtomicBool::new(false),
        }
    }

    /// The log file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one event. Errors are swallowed so that the audit log can never break a tool;
    /// the first failure of this log is a warning, later ones are logged at debug level.
    pub fn record(&self, event: &AuditEvent<'_>, now: DateTime) {
        if let Err(err) = self.try_record(event, now) {
            if self.first_failure() {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "cannot write the audit log; deletions are not being recorded (set \
                     TELEGRAM_AUDIT_LOG to a writable file)"
                );
            } else {
                tracing::debug!(error = %err, "audit log write failed");
            }
        }
    }

    /// Whether this is the first failed write (marks it seen).
    fn first_failure(&self) -> bool {
        !self.warned.swap(true, Ordering::Relaxed)
    }

    fn try_record(&self, event: &AuditEvent<'_>, now: DateTime) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        let line = event.to_line(now);
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        file.write_all(line.as_bytes())
    }
}

/// Creates a folder and its missing parents; on Unix the ones created are owner-only.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn line_format() {
        let now = DateTime::utc(1_714_953_600, 1);
        let event = AuditEvent {
            tool: "delete_message",
            chat_id: json!(-100),
            outcome: "deleted",
            account: None,
            message_ids: Some(vec![1, 2]),
            revoke: Some(true),
            extra: Some(Map::new()),
        };
        assert_eq!(
            event.to_line(now),
            "{\"timestamp\": \"2024-05-06T00:00:00.000001+00:00\", \"account\": null, \"tool\": \
             \"delete_message\", \"chat_id\": -100, \"message_ids\": [1, 2], \"revoke\": true, \
             \"outcome\": \"deleted\"}\n"
        );
        let mut extra = Map::new();
        extra.insert("reason".into(), json!("блок"));
        let event = AuditEvent {
            tool: "t",
            chat_id: json!("@x"),
            outcome: "refused",
            account: Some("work"),
            extra: Some(extra),
            ..AuditEvent::default()
        };
        assert!(event.to_line(now).ends_with(
            "\"account\": \"work\", \"tool\": \"t\", \"chat_id\": \"@x\", \"message_ids\": null, \
             \"revoke\": null, \"outcome\": \"refused\", \"extra\": {\"reason\": \"блок\"}}\n"
        ));
    }

    #[test]
    fn appends_and_never_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("audit.log");
        let log = AuditLog::new(path.clone());
        let event = AuditEvent {
            tool: "t",
            chat_id: json!(1),
            outcome: "attempted",
            ..AuditEvent::default()
        };
        log.record(&event, DateTime::utc(0, 0));
        log.record(&event, DateTime::utc(0, 0));
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert_eq!(log.path(), path);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&dir.path().join("nested")), 0o700);
        }

        // A directory in the way of the file: the write fails quietly, warning once.
        let blocked = AuditLog::new(dir.path().to_path_buf());
        blocked.record(&event, DateTime::utc(0, 0));
        assert!(!blocked.first_failure());
        assert!(AuditLog::new(path).first_failure());
    }

    #[test]
    fn paths() {
        let root = Path::new("/srv/app");
        assert_eq!(audit_log_path(None, root), root.join(DEFAULT_AUDIT_FILE));
        assert_eq!(
            audit_log_path(Some("  "), root),
            root.join(DEFAULT_AUDIT_FILE)
        );
        assert!(audit_log_path(Some(" rel/audit.log "), root).is_absolute());
        assert!(audit_log_path(Some("rel/audit.log"), root).ends_with("rel/audit.log"));
    }
}
