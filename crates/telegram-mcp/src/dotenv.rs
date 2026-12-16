//! `.env` in the working directory and the per-user settings file, read at start-up.
//!
//! The working directory's file wins over the settings file (`~/.config/telegram-mcp/.env`,
//! see [`tg_core::envfile`]), and the environment wins over both. Values the setup page put in
//! the system keychain are read from there (see [`tg_core::secrets`]).
//!
//! The process environment cannot be changed safely once the program runs (and this workspace
//! forbids `unsafe`), so variables found only in `.env` are passed on by starting the server
//! again with them set: `exec` on Unix, a child process elsewhere. Variables already in the
//! environment always win.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};

use tg_core::{envfile, secrets};

/// Set on the restarted process so `.env` is applied only once.
const APPLIED: &str = "TELEGRAM_MCP_DOTENV_APPLIED";

/// The `.env` variables that the environment does not set yet.
fn missing(
    file: BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    file.into_iter().filter(|(k, _)| !present(k)).collect()
}

/// The variables of the settings file overlaid with those of `./.env`, and the settings file.
fn files() -> (BTreeMap<String, String>, Option<std::path::PathBuf>) {
    let read = |path: &std::path::Path| {
        std::fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |t| envfile::parse(&t))
    };
    let settings = envfile::user_path(|k| std::env::var(k).ok());
    let mut vars = settings.as_deref().map_or_else(BTreeMap::new, read);
    vars.extend(read(std::path::Path::new(".env")));
    (vars, settings)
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
    let (vars, settings) = files();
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

    #[test]
    fn the_environment_wins() {
        let file = envfile::parse("A=from-file\nB=from-file\n");
        let left = missing(file, |k| k == "A");
        assert_eq!(left.keys().collect::<Vec<_>>(), ["B"]);
    }
}
