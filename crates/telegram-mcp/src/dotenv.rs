//! `.env` in the working directory, read at start-up.
//!
//! The process environment cannot be changed safely once the program runs (and this workspace
//! forbids `unsafe`), so variables found only in `.env` are passed on by starting the server
//! again with them set: `exec` on Unix, a child process elsewhere. Variables already in the
//! environment always win.

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};

/// Set on the restarted process so `.env` is applied only once.
const APPLIED: &str = "TELEGRAM_MCP_DOTENV_APPLIED";

/// Variables of a `.env` file: `KEY=value` lines, `export` prefixes, quotes and trailing
/// ` # comments`; blank lines, comments and lines without `=` are skipped.
pub(crate) fn parse(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        out.insert(key.to_owned(), value_of(value.trim()));
    }
    out
}

fn value_of(raw: &str) -> String {
    for quote in ['"', '\''] {
        if let Some(inner) = raw.strip_prefix(quote)
            && let Some(end) = inner.find(quote)
        {
            let inner = inner.get(..end).unwrap_or_default();
            return if quote == '"' {
                inner.replace("\\n", "\n").replace("\\\"", "\"")
            } else {
                inner.to_owned()
            };
        }
    }
    match raw.find(" #") {
        Some(i) => raw.get(..i).unwrap_or(raw).trim_end().to_owned(),
        None => raw.to_owned(),
    }
}

/// The `.env` variables that the environment does not set yet.
fn missing(
    file: BTreeMap<String, String>,
    present: impl Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    file.into_iter().filter(|(k, _)| !present(k)).collect()
}

/// Applies `./.env`. Returns `None` to carry on in this process (nothing to add, or already
/// applied), or the exit code of the restarted server.
pub(crate) fn apply() -> Option<ExitCode> {
    if std::env::var_os(APPLIED).is_some() {
        return None;
    }
    let text = std::fs::read_to_string(".env").ok()?;
    let vars = missing(parse(&text), |k| std::env::var_os(k).is_some());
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
    fn parses_the_usual_forms() {
        let env = parse(
            "# comment\nTELEGRAM_API_ID=123\nexport TELEGRAM_API_HASH = \"ab#c\" \n\
             X='y z'\nY=plain # note\nbroken\n=v\n",
        );
        assert_eq!(env.get("TELEGRAM_API_ID").map(String::as_str), Some("123"));
        assert_eq!(
            env.get("TELEGRAM_API_HASH").map(String::as_str),
            Some("ab#c")
        );
        assert_eq!(env.get("X").map(String::as_str), Some("y z"));
        assert_eq!(env.get("Y").map(String::as_str), Some("plain"));
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn the_environment_wins() {
        let file = parse("A=from-file\nB=from-file\n");
        let left = missing(file, |k| k == "A");
        assert_eq!(left.keys().collect::<Vec<_>>(), ["B"]);
    }
}
