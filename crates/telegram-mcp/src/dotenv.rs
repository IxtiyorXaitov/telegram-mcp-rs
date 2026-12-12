//! `.env` in the working directory and the per-user settings file, read at start-up.
//!
//! The working directory's file wins over the settings file (`~/.config/telegram-mcp/.env`,
//! see [`tg_core::envfile`]), and the environment wins over both.
//!
//! The process environment cannot be changed safely once the program runs (and this workspace
//! forbids `unsafe`), so variables found only in `.env` are passed on by starting the server
//! again with them set: `exec` on Unix, a child process elsewhere. Variables already in the
//! environment always win.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};

use tg_core::envfile;

/// Set on the restarted process so `.env` is applied only once.
const APPLIED: &str = "TELEGRAM_MCP_DOTENV_APPLIED";

/// The `.env` variables that the environment does not set yet.
fn missing(
    file: BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    file.into_iter().filter(|(k, _)| !present(k)).collect()
}

/// The variables of the settings file overlaid with those of `./.env`.
fn files() -> BTreeMap<String, String> {
    let read = |path: &std::path::Path| {
        std::fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |t| envfile::parse(&t))
    };
    let mut vars =
        envfile::user_path(|k| std::env::var(k).ok()).map_or_else(BTreeMap::new, |p| read(&p));
    vars.extend(read(std::path::Path::new(".env")));
    vars
}

/// Applies `./.env` and the settings file. Returns `None` to carry on in this process (nothing to add, or already
/// applied), or the exit code of the restarted server.
pub(crate) fn apply() -> Option<ExitCode> {
    if std::env::var_os(APPLIED).is_some() {
        return None;
    }
    let vars = missing(files(), |k| std::env::var_os(k).is_some());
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
