//! `.env` in the working directory and the per-user settings file, read at start-up.
//!
//! The environment wins over both files, and the per-user settings file
//! (`~/.config/telegram-mcp/.env`, see [`tg_core::envfile`]) wins over `./.env`. MCP clients
//! often start the server inside a project folder, so `./.env` may belong to someone else: while
//! a settings file exists, `./.env` cannot set the security-relevant variables listed in
//! [`envfile::PROTECTED`] (accounts, credentials, chat limits, exposed tools, file roots, transcription
//! endpoints and keys, HTTP exposure, the store key). Without a settings file `./.env` is the
//! only configuration and is read in full.
//! Values the setup page put in the system keychain are read from there (see
//! [`tg_core::secrets`]), waiting a few seconds at most: after an update macOS asks the user
//! before the new build reads them, and the server must not hang on that question.
//!
//! The process environment cannot be changed safely once the program runs (and this workspace
//! forbids `unsafe`), so variables found only in the files are passed on by starting the server
//! again with them set: `exec` on Unix, a child process elsewhere. A keychain read that is still
//! waiting does not hold that up: `exec` ends its thread, and a child process does not inherit it.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use tg_core::envfile;
use tg_core::secrets::{self, SecretStore};

/// Set on the restarted process so `.env` is applied only once.
const APPLIED: &str = "TELEGRAM_MCP_DOTENV_APPLIED";

/// The `.env` variables that the environment does not set yet.
fn missing(
    file: BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    file.into_iter().filter(|(k, _)| !present(k)).collect()
}

/// Reads both files and merges them (see [`envfile::merge_local`]). Also returns the settings file, when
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
    let (vars, ignored) = envfile::merge_local(user, read(std::path::Path::new(".env")));
    (vars, ignored, settings)
}

/// How long start-up waits for the system keychain, for all items together. On macOS a new
/// build reads its items only after the user allows it in a dialog, which an AI app that
/// starts the server cannot show or wait for.
const KEYCHAIN_WAIT: Duration = Duration::from_secs(5);

/// Replaces the keychain markers in `vars` with the stored values. A value that cannot be read
/// is left out, with a warning on stderr. Values the keychain did not give in time are left out
/// as well and named in [`secrets::WAITING_VAR`], so the accounts that need them say why.
fn resolve_secrets(vars: &mut BTreeMap<String, String>, settings: Option<&Path>) {
    if !vars.values().any(|v| secrets::is_marker(v)) {
        return;
    }
    // Without a settings file there is no item to look for.
    let (path, store): (&Path, Box<dyn SecretStore>) = match settings {
        Some(path) => (
            path,
            crate::keychain::store(&secrets::service(|k| std::env::var(k).ok())),
        ),
        None => (Path::new(".env"), Box::new(secrets::NoStore)),
    };
    resolve_within(vars, path, store, KEYCHAIN_WAIT, crate::report);
}

/// [`resolve_secrets`] with the store, the wait and the reporter given.
fn resolve_within(
    vars: &mut BTreeMap<String, String>,
    settings: &Path,
    store: Box<dyn SecretStore>,
    limit: Duration,
    report: impl Fn(&str),
) {
    let done = secrets::resolve_within(vars, settings, store, limit);
    for u in done.unresolved {
        report(&format!(
            "Warning: {} is kept in the system keychain but cannot be read ({}). \
             Run telegram-mcp-login --web to log in again.",
            u.var, u.reason
        ));
    }
    if !done.waiting.is_empty() {
        report(&waiting_message(&done.waiting));
        vars.insert(secrets::WAITING_VAR.to_owned(), done.waiting.join(","));
    }
}

/// The start-up line for items the keychain did not give in time.
fn waiting_message(vars: &[String]) -> String {
    let vars = vars.join(", ");
    if cfg!(target_os = "macos") {
        format!(
            "Warning: macOS is waiting for permission to let telegram-mcp read its keychain \
             items ({vars}); this happens after an update. Run telegram-mcp-login --web once \
             and choose Always Allow when macOS asks, then restart the MCP server."
        )
    } else {
        format!(
            "Warning: the system credential store did not answer in time ({vars}). Run \
             telegram-mcp-login --web to check the saved accounts, then restart the MCP server."
        )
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
    use std::cell::RefCell;
    use std::time::Instant;

    use tg_core::secrets::{Op, Outcome};

    use super::*;

    /// A keychain that answers after `delay`, like one waiting for the user.
    struct Asking {
        delay: Duration,
    }

    impl SecretStore for Asking {
        fn apply(&self, ops: &[Op]) -> Vec<Outcome> {
            std::thread::sleep(self.delay);
            ops.iter()
                .map(|_| Outcome::Value(Some("1secret".to_owned())))
                .collect()
        }
    }

    fn settings() -> BTreeMap<String, String> {
        envfile::parse(
            "TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=@keychain\nTELEGRAM_SESSION_STRING_WORK=@keychain\n",
        )
    }

    #[test]
    fn a_keychain_that_waits_for_the_user_is_not_waited_for() {
        let limit = Duration::from_millis(300);
        let mut vars = settings();
        let lines = RefCell::new(Vec::new());
        let started = Instant::now();
        resolve_within(
            &mut vars,
            Path::new("/home/me/.config/telegram-mcp/.env"),
            Box::new(Asking {
                delay: Duration::from_secs(30),
            }),
            limit,
            |line| lines.borrow_mut().push(line.to_owned()),
        );
        let took = started.elapsed();
        assert!(took >= limit && took < limit * 4, "{took:?}");
        // The secrets stay unset; the restarted server learns why.
        assert_eq!(vars.get("TELEGRAM_API_HASH"), None);
        assert_eq!(vars.get("TELEGRAM_SESSION_STRING_WORK"), None);
        assert_eq!(
            vars.get(secrets::WAITING_VAR).map(String::as_str),
            Some("TELEGRAM_API_HASH,TELEGRAM_SESSION_STRING_WORK")
        );
        assert_eq!(vars.get("TELEGRAM_API_ID").map(String::as_str), Some("1"));
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("telegram-mcp-login --web"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("TELEGRAM_API_HASH, TELEGRAM_SESSION_STRING_WORK"),
            "{}",
            lines[0]
        );
        if cfg!(target_os = "macos") {
            assert!(lines[0].contains("Always Allow"), "{}", lines[0]);
        }
    }

    #[test]
    fn a_keychain_that_answers_in_time_is_used() {
        let mut vars = settings();
        let lines = RefCell::new(Vec::new());
        resolve_within(
            &mut vars,
            Path::new("/home/me/.config/telegram-mcp/.env"),
            Box::new(Asking {
                delay: Duration::ZERO,
            }),
            Duration::from_secs(5),
            |line| lines.borrow_mut().push(line.to_owned()),
        );
        assert_eq!(lines.into_inner(), Vec::<String>::new());
        assert_eq!(vars.get(secrets::WAITING_VAR), None);
        assert_eq!(
            vars.get("TELEGRAM_SESSION_STRING_WORK").map(String::as_str),
            Some("1secret")
        );
    }

    #[test]
    fn the_environment_wins() {
        let file = envfile::parse("A=from-file\nB=from-file\n");
        let left = missing(file, |k| k == "A");
        assert_eq!(left.keys().collect::<Vec<_>>(), ["B"]);
    }
}
