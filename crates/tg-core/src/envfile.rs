//! `.env` files: reading them, changing variables in place, and the per-user settings file.
//!
//! The settings file lives in `$XDG_CONFIG_HOME/telegram-mcp/.env` (`~/.config` when unset) or
//! `%APPDATA%\telegram-mcp\.env` on Windows; `TELEGRAM_MCP_ENV_FILE` names another file. The
//! setup page writes it and the server reads it, so a client configuration only needs the
//! command.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// Names a settings file other than the default one.
pub const ENV_FILE_VAR: &str = "TELEGRAM_MCP_ENV_FILE";

/// Variables of a `.env` file: `KEY=value` lines, `export` prefixes, quotes and trailing
/// ` # comments`; blank lines, comments and lines without `=` are skipped.
#[must_use]
pub fn parse(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = split_line(line) else {
            continue;
        };
        out.insert(key.to_owned(), value_of(value.trim()));
    }
    out
}

/// The key and raw value of a variable line.
fn split_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    (!key.is_empty()).then_some((key, value))
}

fn value_of(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"')
        && let Some(value) = unescape(inner)
    {
        return value;
    }
    if let Some(inner) = raw.strip_prefix('\'')
        && let Some(end) = inner.find('\'')
    {
        return inner.get(..end).unwrap_or_default().to_owned();
    }
    match raw.find(" #") {
        Some(i) => raw.get(..i).unwrap_or(raw).trim_end().to_owned(),
        None => raw.to_owned(),
    }
}

/// The text of a double-quoted value up to its closing quote, with `\\`, `\"`, `\n` and `\r`
/// turned back into the characters they stand for. Other backslashes are kept as they are, so a
/// hand-written `"C:\Users"` reads unchanged. `None` when the closing quote is missing.
fn unescape(inner: &str) -> Option<String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return None,
            },
            other => out.push(other),
        }
    }
    None
}

/// A value as written to a file: quoted when it would not read back unchanged.
fn quoted(value: &str) -> String {
    let plain = !value.is_empty()
        && !value.contains(" #")
        && !value.starts_with(['"', '\''])
        && !value.contains(['\n', '\r'])
        && value.trim() == value;
    if plain {
        value.to_owned()
    } else {
        format!(
            "\"{}\"",
            value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
        )
    }
}

/// `contents` with each variable set to its value, or removed for `None`. Existing lines keep
/// their place; new variables are appended. Comments and other variables stay as they are.
#[must_use]
pub fn set(contents: &str, changes: &[(&str, Option<&str>)]) -> String {
    let mut done = vec![false; changes.len()];
    let mut out = String::with_capacity(contents.len() + 64);
    for line in contents.split_inclusive('\n') {
        let key = split_line(line).map(|(k, _)| k);
        match key.and_then(|k| changes.iter().position(|(name, _)| *name == k)) {
            Some(i) => {
                if !done[i]
                    && let Some(value) = changes[i].1
                {
                    out.push_str(changes[i].0);
                    out.push('=');
                    out.push_str(&quoted(value));
                    out.push('\n');
                }
                done[i] = true;
            }
            None => out.push_str(line),
        }
    }
    for (i, (name, value)) in changes.iter().enumerate() {
        if let (false, Some(value)) = (done[i], value) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(name);
            out.push('=');
            out.push_str(&quoted(value));
            out.push('\n');
        }
    }
    out
}

/// The per-user settings file. `get` reads the environment.
#[must_use]
pub fn user_path(get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    if let Some(path) = set(ENV_FILE_VAR) {
        return Some(PathBuf::from(path));
    }
    let dir = if cfg!(windows) {
        PathBuf::from(set("APPDATA")?)
    } else if let Some(config) = set("XDG_CONFIG_HOME") {
        PathBuf::from(config)
    } else {
        PathBuf::from(set("HOME")?).join(".config")
    };
    Some(dir.join("telegram-mcp").join(".env"))
}

/// Writes a file only its owner can read (mode 0600 on Unix, an access list for the current
/// user alone on Windows), through a temporary file and a rename so a reader
/// never sees half of it. Missing directories are created, private to the owner as well.
///
/// # Errors
/// Any failure creating the directory or writing the file.
pub fn write_private(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        // Before anything is written, and the rename keeps the access list.
        tg_perms::restrict_or_warn(&tmp);
        io::Write::write_all(&mut file, contents.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        b
    };
    builder.create(dir)
}

/// Variables `./.env` may not set while a per-user settings file exists. Every
/// `TELEGRAM_SESSION_STRING*` (`TELEGRAM_SESSION_STRINGS` included) and `TELEGRAM_SESSION_NAME*`
/// variable is protected as well.
pub const PROTECTED: [&str; 16] = [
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
    "TELEGRAM_STORE_PASSPHRASE",
];

/// Whether `./.env` may not set `key` while a settings file exists (compared in upper case, as
/// Windows does).
#[must_use]
pub fn is_protected(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("TELEGRAM_SESSION_STRING")
        || key.starts_with("TELEGRAM_SESSION_NAME")
        || PROTECTED.contains(&key.as_str())
}

/// The settings file's variables (`None` when there is no settings file) merged with those of
/// `./.env`: the settings file wins, and while it exists the [`PROTECTED`] variables of
/// `./.env` are dropped, because MCP clients often start the programs inside a project folder
/// whose `.env` belongs to someone else. Also returns the
/// names of the dropped variables.
#[must_use]
pub fn merge_local(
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
    fn set_replaces_appends_and_removes() {
        let before = "# keep\nA=1\nB=2\nA=dup\nC=3";
        let after = set(
            before,
            &[("A", Some("x")), ("B", None), ("D", Some("a b "))],
        );
        assert_eq!(after, "# keep\nA=x\nC=3\nD=\"a b \"\n");
        let back = parse(&after);
        assert_eq!(back.get("D").map(String::as_str), Some("a b "));
        assert_eq!(set("", &[("E", Some("1"))]), "E=1\n");
    }

    #[test]
    fn values_read_back_unchanged() {
        for value in [
            "plain",
            "with \"quotes\"",
            "x #y",
            "'single",
            "",
            "multi\nline",
        ] {
            let text = set("", &[("V", Some(value))]);
            assert_eq!(
                parse(&text).get("V").map(String::as_str),
                Some(value),
                "{text}"
            );
        }
    }

    #[test]
    fn escapes_read_back_unchanged() {
        for value in [
            r"back\slash",
            r"C:\Users\me\.env",
            r"trailing\",
            r"\\server\share",
            r#"quote " inside"#,
            r#"escaped \" quote"#,
            r#""starts with a quote"#,
            "hash # after a space",
            "hash#without space",
            "#leading hash",
            "  spaces around  ",
            r"literal \n is not a newline",
            "real\nnewline and \r return",
            r#"all \ of " them # here \n"#,
        ] {
            let text = set("", &[("V", Some(value))]);
            assert_eq!(
                parse(&text).get("V").map(String::as_str),
                Some(value),
                "{text}"
            );
            // A line written after it is not swallowed by the escapes.
            let text = set(&text, &[("W", Some("next"))]);
            let back = parse(&text);
            assert_eq!(back.get("V").map(String::as_str), Some(value), "{text}");
            assert_eq!(back.get("W").map(String::as_str), Some("next"), "{text}");
        }
    }

    #[test]
    fn hand_written_quotes_and_backslashes() {
        let env = parse(
            "A=\"C:\\Users\\me\"\nB=\"say \\\"hi\\\"\" # note\nC=\"C:\\temp\"\nD='x\\\\y'\nE=\"open\n",
        );
        assert_eq!(env.get("A").map(String::as_str), Some(r"C:\Users\me"));
        assert_eq!(env.get("B").map(String::as_str), Some(r#"say "hi""#));
        assert_eq!(env.get("C").map(String::as_str), Some(r"C:\temp"));
        assert_eq!(env.get("D").map(String::as_str), Some(r"x\\y"));
        assert_eq!(env.get("E").map(String::as_str), Some("\"open"));
    }

    #[test]
    fn user_path_follows_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(
            user_path(env(&[(ENV_FILE_VAR, "/tmp/x.env"), ("HOME", "/h")])),
            Some(PathBuf::from("/tmp/x.env"))
        );
        if !cfg!(windows) {
            assert_eq!(
                user_path(env(&[("HOME", "/h")])),
                Some(PathBuf::from("/h/.config/telegram-mcp/.env"))
            );
            assert_eq!(
                user_path(env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")])),
                Some(PathBuf::from("/c/telegram-mcp/.env"))
            );
            assert_eq!(user_path(env(&[])), None);
        }
    }

    #[test]
    fn private_files_are_written_whole() {
        let dir = std::env::temp_dir().join(format!("envfile-test-{}", std::process::id()));
        let path = dir.join("sub").join(".env");
        write_private(&path, "A=1\n").unwrap();
        write_private(&path, "A=2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "A=2\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_settings_file_wins_over_local_env() {
        let (vars, ignored) = merge_local(
            Some(parse(
                "TELEGRAM_FLOODGATE=1\nTELEGRAM_ALLOWED_CHAT_IDS=-100\n",
            )),
            parse("TELEGRAM_FLOODGATE=0\nTELEGRAM_LOG_FORMAT=json\nTELEGRAM_ALLOWED_CHAT_IDS=\n"),
        );
        assert_eq!(vars["TELEGRAM_FLOODGATE"], "1");
        assert_eq!(vars["TELEGRAM_LOG_FORMAT"], "json");
        // An empty value in ./.env cannot clear the user's chat limit.
        assert_eq!(vars["TELEGRAM_ALLOWED_CHAT_IDS"], "-100");
        assert_eq!(ignored, Vec::<String>::new());
    }

    #[test]
    fn local_env_cannot_set_protected_keys_next_to_a_settings_parse() {
        let local = parse(
            "TELEGRAM_SESSION_STRING=x\nTELEGRAM_SESSION_STRING_WORK=y\n\
             TELEGRAM_SESSION_NAME_HOME=h\nTELEGRAM_SESSION_STRINGS=a,b\n\
             TELEGRAM_API_ID=1\nTELEGRAM_API_HASH=h\nTELEGRAM_BLOCKED_CHAT_IDS=\n\
             TELEGRAM_READ_STATUS_CHAT_IDS=5\nTELEGRAM_EXPOSED_TOOLS=all\n\
             TELEGRAM_ALLOWED_ROOTS=/\nTELEGRAM_TRANSCRIBE_OPENAI_URL=http://x\n\
             TELEGRAM_TRANSCRIBE_OPENAI_API_KEY=k\nGROQ_API_KEY=k\n\
             TELEGRAM_MCP_HTTP_TOKEN=t\nMCP_HOST=0.0.0.0\nMCP_ALLOWED_HOSTS=*\n\
             MCP_ALLOWED_ORIGINS=*\nTELEGRAM_STORE_KEY_FILE=/k\n\
             TELEGRAM_STORE_PASSPHRASE=p\nTELEGRAM_LOG_FORMAT=json\n",
        );
        let (vars, ignored) = merge_local(Some(BTreeMap::new()), local.clone());
        assert_eq!(vars.keys().collect::<Vec<_>>(), ["TELEGRAM_LOG_FORMAT"]);
        assert_eq!(ignored.len(), local.len() - 1);
        // Without a settings file, ./.env is the whole configuration.
        let (vars, ignored) = merge_local(None, local.clone());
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
}
