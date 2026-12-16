//! `.env` in the working directory and the per-user settings file, read at start-up.
//!
//! The environment wins over both files, and the per-user settings file
//! (`~/.config/telegram-mcp/.env`, see [`tg_core::envfile`]) wins over `./.env`. MCP clients
//! often start the server inside a project folder, so `./.env` may belong to someone else: while
//! a settings file exists, `./.env` cannot set the security-relevant variables listed in
//! [`PROTECTED`] (accounts, credentials, chat limits, exposed tools, file roots, transcription
//! endpoints and keys, HTTP exposure, the store key). Without a settings file `./.env` is the
//! only configuration and is read in full.
//! Values the setup page put in the system keychain are read from there (see
//! [`tg_core::secrets`]).
//!
//! The process environment cannot be changed safely once the program runs (and this workspace
//! forbids `unsafe`), so variables found only in the files are passed on by starting the server
//! again with them set: `exec` on Unix, a child process elsewhere.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};

use tg_core::{envfile, secrets};

/// Set on the restarted process so `.env` is applied only once.
const APPLIED: &str = "TELEGRAM_MCP_DOTENV_APPLIED";

/// Variables `./.env` may not set while a per-user settings file exists. Every
/// `TELEGRAM_SESSION_STRING*` (`TELEGRAM_SESSION_STRINGS` included) and `TELEGRAM_SESSION_NAME*`
/// variable is protected as well.
pub(crate) const PROTECTED: [&str; 15] = [
    "TELEGRAM_API_ID",
    "TELEGRAM_API_HASH",
    "TELEGRAM_ALLOWED_CHAT_IDS",
    "TELEGRAM_BLOCKED_CHAT_IDS",
    "TELEGRAM_READ_STATUS_CHAT_IDS",
    "TELEGRAM_EXPOSED_TOOLS",
    "TELEGRAM_ALLOWED_ROOTS",
    "TELEGRAM_TRANSCRIBE_OPENAI_URL",
    "TELEGRAM_TRANSCRIBE_OPENAI_API_KEY",
    "GROQ_API_KEY",
    "TELEGRAM_MCP_HTTP_TOKEN",
    "MCP_HOST",
    "MCP_ALLOWED_HOSTS",
    "MCP_ALLOWED_ORIGINS",
    "TELEGRAM_STORE_KEY_FILE",
];

/// Whether `./.env` may not set `key` while a settings file exists (compared in upper case, as
/// Windows does).
fn is_protected(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("TELEGRAM_SESSION_STRING")
        || key.starts_with("TELEGRAM_SESSION_NAME")
        || PROTECTED.contains(&key.as_str())
}

/// The `.env` variables that the environment does not set yet.
fn missing(
    file: BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    file.into_iter().filter(|(k, _)| !present(k)).collect()
}

/// The variables of both files merged: the settings file (`None` when there is none) wins, and
/// with a settings file the protected variables of `./.env` are dropped. Also returns the
/// names of the dropped variables.
fn merge(
    user: Option<BTreeMap<String, String>>,
    local: BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let guarded = user.is_some();
    let mut vars = user.unwrap_or_default();
    let mut ignored = Vec::new();
    for (k, v) in local {
        if vars.contains_key(&k) {
            continue;
        }
        if guarded && is_protected(&k) {
            ignored.push(k);
            continue;
        }
        vars.insert(k, v);
    }
    (vars, ignored)
}

/// Reads both files and merges them (see [`merge`]). Also returns the settings file, when
/// there is one.
fn files() -> (
    BTreeMap<String, String>,
    Vec<String>,
    Option<std::path::PathBuf>,
) {
    let read = |path: &std::path::Path| {
        std::fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |t| envfile::parse(&t))
    };
    let settings = envfile::user_path(|k| std::env::var(k).ok()).filter(|p| p.is_file());
    let user = settings.as_deref().map(read);
    let (vars, ignored) = merge(user, read(std::path::Path::new(".env")));
    (vars, ignored, settings)
}

/// Replaces the keychain markers in `vars` with the stored values. A value that cannot be read
/// is left out, with a warning on stderr.
fn resolve_secrets(vars: &mut BTreeMap<String, String>, settings: Option<&std::path::Path>) {
    if !vars.values().any(|v| secrets::is_marker(v)) {
        return;
    }
    // Without a settings file there is no item to look for.
    let unresolved = match settings {
        Some(path) => secrets::resolve(vars, path, &*crate::keychain::store(secrets::SERVICE)),
        None => secrets::resolve(vars, std::path::Path::new(".env"), &secrets::NoStore),
    };
    for u in unresolved {
        crate::report(&format!(
            "Warning: {} is kept in the system keychain but cannot be read ({}). \
             Run telegram-mcp-login --web to log in again.",
            u.var, u.reason
        ));
    }
}

/// Applies `./.env` and the settings file. Returns `None` to carry on in this process (nothing to add, or already
/// applied), or the exit code of the restarted server.
pub(crate) fn apply() -> Option<ExitCode> {
    if std::env::var_os(APPLIED).is_some() {
        return None;
    }
    let (vars, ignored, settings) = files();
    let ignored: Vec<String> = ignored
        .into_iter()
        .filter(|k| std::env::var_os(k).is_none())
        .collect();
    if !ignored.is_empty() {
        // Logging is not set up yet; this goes to stderr like the other start-up messages.
        crate::report(&format!(
            "Ignoring {} from ./.env: the per-user settings file decides these. Set them with \
             `telegram-mcp-login --web` or in the settings file instead.",
            ignored.join(", ")
        ));
    }
    let mut vars = missing(vars, |k| std::env::var_os(k).is_some());
    resolve_secrets(&mut vars, settings.as_deref());
    if vars.is_empty() {
        return None;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            crate::report(&format!("Error: cannot apply .env: {e}"));
            return Some(ExitCode::FAILURE);
        }
    };
    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .envs(&vars)
        .env(APPLIED, "1");
    Some(restart(cmd))
}

#[cfg(unix)]
fn restart(mut cmd: Command) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    // Only returns on failure.
    let e = cmd.exec();
    crate::report(&format!("Error: cannot apply .env: {e}"));
    ExitCode::FAILURE
}

#[cfg(not(unix))]
fn restart(mut cmd: Command) -> ExitCode {
    match cmd.status() {
        Ok(status) => status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from),
        Err(e) => {
            crate::report(&format!("Error: cannot apply .env: {e}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> BTreeMap<String, String> {
        envfile::parse(text)
    }

    #[test]
    fn the_settings_file_wins_over_local_env() {
        let (vars, ignored) = merge(
            Some(file(
                "TELEGRAM_FLOODGATE=1\nTELEGRAM_ALLOWED_CHAT_IDS=-100\n",
            )),
            file("TELEGRAM_FLOODGATE=0\nTELEGRAM_LOG_FORMAT=json\nTELEGRAM_ALLOWED_CHAT_IDS=\n"),
        );
        assert_eq!(vars["TELEGRAM_FLOODGATE"], "1");
        assert_eq!(vars["TELEGRAM_LOG_FORMAT"], "json");
        // An empty value in ./.env cannot clear the user's chat limit.
        assert_eq!(vars["TELEGRAM_ALLOWED_CHAT_IDS"], "-100");
        assert_eq!(ignored, Vec::<String>::new());
    }

    #[test]
    fn local_env_cannot_set_protected_keys_next_to_a_settings_file() {
        let local = file(
            "TELEGRAM_SESSION_STRING=x\nTELEGRAM_SESSION_STRING_WORK=y\n\
             TELEGRAM_SESSION_NAME_HOME=h\nTELEGRAM_SESSION_STRINGS=a,b\n\
             TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=h\nTELEGRAM_BLOCKED_CHAT_IDS=\n\
             TELEGRAM_READ_STATUS_CHAT_IDS=5\nTELEGRAM_EXPOSED_TOOLS=all\n\
             TELEGRAM_ALLOWED_ROOTS=/\nTELEGRAM_TRANSCRIBE_OPENAI_URL=http://x\n\
             TELEGRAM_TRANSCRIBE_OPENAI_API_KEY=k\nGROQ_API_KEY=k\n\
             TELEGRAM_MCP_HTTP_TOKEN=t\nMCP_HOST=0.0.0.0\nMCP_ALLOWED_HOSTS=*\n\
             MCP_ALLOWED_ORIGINS=*\nTELEGRAM_STORE_KEY_FILE=/k\nTELEGRAM_LOG_FORMAT=json\n",
        );
        let (vars, ignored) = merge(Some(BTreeMap::new()), local.clone());
        assert_eq!(vars.keys().collect::<Vec<_>>(), ["TELEGRAM_LOG_FORMAT"]);
        assert_eq!(ignored.len(), local.len() - 1);
        // Without a settings file, ./.env is the whole configuration.
        let (vars, ignored) = merge(None, local.clone());
        assert_eq!(vars, local);
        assert_eq!(ignored, Vec::<String>::new());
    }

    #[test]
    fn protection_ignores_case() {
        assert!(is_protected("mcp_host"));
        assert!(is_protected("Telegram_Session_Name_X"));
        assert!(!is_protected("MCP_PORT"));
        assert!(!is_protected("TELEGRAM_EXPECTED_USERNAME"));
    }

    #[test]
    fn the_environment_wins() {
        let file = envfile::parse("A=from-file\nB=from-file\n");
        let left = missing(file, |k| k == "A");
        assert_eq!(left.keys().collect::<Vec<_>>(), ["B"]);
    }
}
