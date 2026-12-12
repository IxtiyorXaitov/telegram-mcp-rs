//! Metadata-only audit log for destructive message operations.
//!
//! Each event is one JSON line appended to `TELEGRAM_AUDIT_LOG` (or `telegram_audit.log` in
//! the install directory). Message text is never written. A failure to write the log never
//! fails the tool.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::json;
use crate::strconv;
use crate::time::DateTime;

/// Default file name next to the installation.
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
}

impl AuditLog {
    /// A log writing to `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    /// The log file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one event. Errors are swallowed (and logged at debug level) so that the audit
    /// log can never break a tool.
    pub fn record(&self, event: &AuditEvent<'_>, now: DateTime) {
        if let Err(err) = self.try_record(event, now) {
            tracing::debug!(error = %err, "audit log write failed");
        }
    }

    fn try_record(&self, event: &AuditEvent<'_>, now: DateTime) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let line = event.to_line(now);
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())
    }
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

        // A directory in the way of the file: the write fails quietly.
        let blocked = AuditLog::new(dir.path().to_path_buf());
        blocked.record(&event, DateTime::utc(0, 0));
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
