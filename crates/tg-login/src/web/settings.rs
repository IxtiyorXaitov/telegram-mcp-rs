//! The settings file the page writes: credentials, sessions and chat access.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use tg_core::envfile;

use super::{App, Failure};

/// Prefix of the session variables.
const SESSION_VAR: &str = "TELEGRAM_SESSION_STRING";

/// The settings file's variables (empty when it does not exist yet).
pub(crate) fn read(app: &App) -> BTreeMap<String, String> {
    app.settings
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or_else(BTreeMap::new, |t| envfile::parse(&t))
}

/// Sets (or removes, for `None`) variables in the settings file.
pub(crate) fn save(app: &App, changes: &[(&str, Option<&str>)]) -> Result<(), Failure> {
    let path = app.settings.as_ref().ok_or_else(|| {
        Failure::bad("No settings file can be named: set HOME or TELEGRAM_MCP_ENV_FILE.")
    })?;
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
    envfile::write_private(path, &envfile::set(&before, changes))
        .map_err(|e| Failure::bad(format!("{} cannot be written: {e}", path.display())))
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

/// Chat ids of a list variable; names and topic entries are kept as text.
fn list(vars: &BTreeMap<String, String>, name: &str) -> Vec<Value> {
    vars.get(name).map_or_default(|v| {
        v.split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<i64>().map_or_else(|_| json!(t), |n| json!(n)))
            .collect()
    })
}

/// The access rule as the page shows it.
pub(crate) fn access(vars: &BTreeMap<String, String>) -> Value {
    let allow = list(vars, "TELEGRAM_ALLOWED_CHAT_IDS");
    let block = list(vars, "TELEGRAM_BLOCKED_CHAT_IDS");
    if !allow.is_empty() {
        json!({ "mode": "allow", "chats": allow })
    } else if !block.is_empty() {
        json!({ "mode": "block", "chats": block })
    } else {
        json!({ "mode": "all", "chats": [] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_read_by_label() {
        let vars = envfile::parse(
            "TELEGRAM_SESSION_STRING=abc\nTELEGRAM_SESSION_STRING_WORK=def\nTELEGRAM_SESSION_STRING_X=\nOTHER=1\n",
        );
        assert_eq!(accounts(&vars), vec![String::new(), "work".to_owned()]);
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
}
