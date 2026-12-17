//! Allowed roots: server roots from the command line and `TELEGRAM_ALLOWED_ROOTS`, client
//! MCP Roots, and how the two combine.

use std::fs;
use std::path::{Path, PathBuf};

use super::ConfigError;
use super::paths::{canonicalize, is_separator, resolve_lenient};
use crate::strconv;

/// JSON-RPC "method not found": the client does not implement `roots/list`.
pub const ROOTS_UNSUPPORTED_ERROR_CODE: i64 = -32601;

/// Seconds to wait for the client's `roots/list` reply. Some clients accept the request and
/// never answer it, which would otherwise hang every file-path tool.
pub const ROOTS_REQUEST_TIMEOUT_DEFAULT: f64 = 10.0;

/// Default `TELEGRAM_DOWNLOAD_SUBDIR`.
pub const DEFAULT_DOWNLOAD_SUBDIR: &str = "downloads";

/// How the effective roots were obtained. When the roots are empty, the status picks the
/// refusal text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootsStatus {
    /// Usable roots: server roots without an MCP context, or client roots.
    Ready,
    /// No roots anywhere.
    NotConfigured,
    /// The client does not support Roots; server roots apply.
    UnsupportedFallback,
    /// The client sent an empty Roots list: deny everything.
    ClientDenyAll,
    /// Server roots used in place of empty or failed client roots (opt-in).
    ServerFallback,
    /// `TELEGRAM_SERVER_ROOTS_ONLY`: server roots, `roots/list` never sent.
    ServerOnly,
    /// `roots/list` failed in an unexpected way.
    Error,
    /// The client never answered `roots/list`.
    Timeout,
}

impl RootsStatus {
    /// The status as a lowercase string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotConfigured => "not_configured",
            Self::UnsupportedFallback => "unsupported_fallback",
            Self::ClientDenyAll => "client_deny_all",
            Self::ServerFallback => "server_fallback",
            Self::ServerOnly => "server_only",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

/// The roots a file-path tool works with, and how they were chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRoots {
    /// Resolved roots, deduplicated; empty means file-path tools are disabled.
    pub roots: Vec<PathBuf>,
    /// Where they came from.
    pub status: RootsStatus,
}

/// What happened when the server asked the client for its roots. The MCP layer fills this in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootsOutcome {
    /// The call has no MCP request context (internal calls, tests).
    NoContext,
    /// The client did not answer within the timeout.
    Timeout,
    /// The request failed.
    Failed {
        /// Bare paths recovered from a client that sent plain paths instead of `file://`
        /// URIs (see [`recover_bare_root_paths`]).
        recovered_paths: Vec<PathBuf>,
        /// The failure means "not supported" (see [`is_roots_unsupported_error`]).
        unsupported: bool,
    },
    /// The client answered with these root URIs.
    Listed(Vec<String>),
}

/// The start-up and environment settings that shape root selection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RootsConfig {
    /// Server roots, already resolved (see [`configure_server_roots`]).
    pub server_roots: Vec<PathBuf>,
    /// `TELEGRAM_SERVER_ROOTS_ONLY`.
    pub server_roots_only: bool,
    /// `TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK`.
    pub allow_server_fallback: bool,
    /// `TELEGRAM_ROOTS_TIMEOUT_SECONDS`; `None` waits forever.
    pub request_timeout: Option<f64>,
}

impl RootsConfig {
    /// Whether the client must be asked for its roots at all. When this is false the MCP layer
    /// passes any outcome (conventionally [`RootsOutcome::NoContext`] if there is no context).
    #[must_use]
    pub fn should_request_client_roots(&self) -> bool {
        self.server_roots.is_empty() || !self.server_roots_only
    }
}

/// `None` gives `default`; otherwise true for `1`, `true`, `yes`, `on` (stripped,
/// case-insensitive).
#[must_use]
pub fn parse_bool_env(value: Option<&str>, default: bool) -> bool {
    match value {
        None => default,
        Some(v) => matches!(
            strconv::lower(strconv::strip(v)).as_str(),
            "1" | "true" | "yes" | "on"
        ),
    }
}

/// `TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK` (off by default).
#[must_use]
pub fn server_roots_fallback_enabled(raw: Option<&str>) -> bool {
    parse_bool_env(raw, false)
}

/// `TELEGRAM_SERVER_ROOTS_ONLY` (off by default).
#[must_use]
pub fn server_roots_only_enabled(raw: Option<&str>) -> bool {
    parse_bool_env(raw, false)
}

/// Unset, blank or unparsable gives 10 seconds; zero, negative or NaN means wait forever
/// (`None`).
#[must_use]
pub fn roots_request_timeout(raw: Option<&str>) -> Option<f64> {
    let Some(raw) = raw.filter(|r| !strconv::strip(r).is_empty()) else {
        return Some(ROOTS_REQUEST_TIMEOUT_DEFAULT);
    };
    match strconv::parse_float(raw) {
        Some(t) if t > 0.0 => Some(t),
        Some(_) => None,
        None => Some(ROOTS_REQUEST_TIMEOUT_DEFAULT),
    }
}

/// Whether an MCP error means the client does not support Roots: code -32601, or a message
/// saying "method not found" or "not implemented". Other ways a client can lack Roots are
/// mapped to `unsupported = true` by the MCP layer itself.
#[must_use]
pub fn is_roots_unsupported_error(code: Option<i64>, message: &str) -> bool {
    if code == Some(ROOTS_UNSUPPORTED_ERROR_CODE) {
        return true;
    }
    let message = strconv::lower(message);
    message.contains("method not found") || message.contains("not implemented")
}

/// Removes repeated paths, keeping the first occurrence.
#[must_use]
pub fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for path in paths {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Some clients (Cursor) send plain absolute paths instead of `file://` URIs in a roots
/// listing. Keeps the values that look like a POSIX absolute path or a Windows drive path,
/// resolved leniently and deduplicated.
#[must_use]
pub fn recover_bare_root_paths(values: &[String]) -> Vec<PathBuf> {
    let recovered = values
        .iter()
        .map(|v| strconv::strip(v))
        .filter(|c| c.starts_with('/') || (c.chars().count() > 2 && c.chars().nth(1) == Some(':')))
        .map(|c| resolve_lenient(Path::new(c)))
        .collect();
    dedupe_paths(recovered)
}

/// Why a root URI was skipped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RootUriError {
    /// Not a `file:` URI.
    #[error("Unsupported root URI scheme: {0}")]
    UnsupportedScheme(String),
    /// The URI could not be parsed.
    #[error("Invalid root URI.")]
    Invalid,
    /// The path does not exist or cannot be resolved.
    #[error("Root path does not exist.")]
    Missing,
}

/// Splits off a lowercased URL scheme: a letter, then letters, digits, `+`, `-`, `.`, before
/// the first `:`. Anything else has no scheme.
fn split_scheme(url: &str) -> (String, &str) {
    if let Some((scheme, rest)) = url.split_once(':') {
        let mut chars = scheme.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid {
            return (scheme.to_ascii_lowercase(), rest);
        }
    }
    (String::new(), url)
}

/// Percent-decoding: `%XX` runs are decoded as UTF-8 with replacement characters;
/// malformed escapes stay as written.
fn unquote(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut run: Vec<u8> = Vec::new();
    let mut literal_start = 0usize;
    let mut i = 0usize;
    let hex = |b: u8| char::from(b).to_digit(16);
    while i < bytes.len() {
        let escaped = (bytes.get(i) == Some(&b'%'))
            .then(|| Some((hex(*bytes.get(i + 1)?)?, hex(*bytes.get(i + 2)?)?)))
            .flatten();
        if let Some((hi, lo)) = escaped {
            out.push_str(s.get(literal_start..i).unwrap_or(""));
            run.push(u8::try_from(hi * 16 + lo).unwrap_or(0));
            i += 3;
            literal_start = i;
            continue;
        }
        if !run.is_empty() {
            out.push_str(&String::from_utf8_lossy(&run));
            run.clear();
        }
        i += 1;
    }
    out.push_str(&String::from_utf8_lossy(&run));
    out.push_str(s.get(literal_start..).unwrap_or(""));
    out
}

/// The filesystem path a root URI names, before resolution: the URI path with `%XX` escapes
/// decoded, with `file://host/x` (other than `localhost`) becoming the UNC path `//host/x`.
///
/// # Errors
/// [`RootUriError::UnsupportedScheme`] for anything but `file:`, [`RootUriError::Invalid`]
/// for a malformed authority.
pub fn root_uri_path(uri: &str) -> Result<String, RootUriError> {
    // Leading C0 controls and spaces are dropped, and tab/CR/LF anywhere.
    let cleaned: String = uri
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let (scheme, rest) = split_scheme(&cleaned);
    if scheme != "file" {
        return Err(RootUriError::UnsupportedScheme(scheme));
    }
    let (netloc, rest) = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            (
                after.get(..end).unwrap_or(""),
                after.get(end..).unwrap_or(""),
            )
        }
        None => ("", rest),
    };
    if netloc.contains('[') != netloc.contains(']') {
        return Err(RootUriError::Invalid);
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let decoded = unquote(path);
    if netloc.is_empty() || netloc == "localhost" {
        Ok(decoded)
    } else {
        Ok(format!("//{netloc}{decoded}"))
    }
}

/// The resolved path of a client root URI. The path must exist. On Windows `file:///C:/tmp`
/// and `file:///c%3A/tmp` become `C:\tmp`, and `file:///C:` the root of the drive.
///
/// # Errors
/// See [`root_uri_path`]; [`RootUriError::Missing`] when the path cannot be resolved.
pub fn coerce_root_uri_to_path(uri: &str) -> Result<PathBuf, RootUriError> {
    let path = root_uri_path(uri)?;
    let path = if cfg!(windows) {
        windows_drive_path(&path)
    } else {
        path
    };
    canonicalize(Path::new(&path)).map_err(|_| RootUriError::Missing)
}

/// A URI path such as `/C:/tmp` without the slash before the drive; a bare drive (`/C:`)
/// gets a separator, since `C:` alone means the current folder of that drive.
fn windows_drive_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let drive = bytes.first() == Some(&b'/')
        && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(2) == Some(&b':');
    match path.get(1..) {
        Some(rest) if drive && rest.len() == 2 => format!("{rest}/"),
        Some(rest) if drive => rest.to_owned(),
        _ => path.to_owned(),
    }
}

/// The effective allowed roots and their status, given the outcome of the client request.
///
/// Client roots replace server roots. An empty client list means deny-all unless the server
/// fallback is enabled; a client that does not support Roots falls back to server roots; any
/// other failure (or a timeout) disables file-path tools unless the fallback is enabled.
#[must_use]
pub fn decide_effective_roots(config: &RootsConfig, outcome: RootsOutcome) -> EffectiveRoots {
    let server = &config.server_roots;
    let make = |roots: Vec<PathBuf>, status| EffectiveRoots { roots, status };
    let fallback = || !server.is_empty() && config.allow_server_fallback;
    if outcome == RootsOutcome::NoContext {
        return if server.is_empty() {
            make(Vec::new(), RootsStatus::NotConfigured)
        } else {
            make(server.clone(), RootsStatus::Ready)
        };
    }
    if !server.is_empty() && config.server_roots_only {
        return make(server.clone(), RootsStatus::ServerOnly);
    }
    match outcome {
        RootsOutcome::NoContext => make(Vec::new(), RootsStatus::NotConfigured),
        RootsOutcome::Timeout => {
            if fallback() {
                tracing::warn!(
                    "MCP client did not answer roots/list before the configured timeout \
                     (TELEGRAM_ROOTS_TIMEOUT_SECONDS); falling back to server CLI roots \
                     (TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK)."
                );
                return make(server.clone(), RootsStatus::ServerFallback);
            }
            tracing::error!(
                "MCP client did not answer roots/list before the configured timeout \
                 (TELEGRAM_ROOTS_TIMEOUT_SECONDS); disabling file-path tools instead of \
                 hanging."
            );
            make(Vec::new(), RootsStatus::Timeout)
        }
        RootsOutcome::Failed {
            recovered_paths,
            unsupported,
        } => {
            if !recovered_paths.is_empty() {
                tracing::warn!("MCP client returned non-URI roots; recovered validated paths.");
                return make(dedupe_paths(recovered_paths), RootsStatus::Ready);
            }
            if unsupported {
                return if server.is_empty() {
                    make(Vec::new(), RootsStatus::NotConfigured)
                } else {
                    make(server.clone(), RootsStatus::UnsupportedFallback)
                };
            }
            if fallback() {
                tracing::warn!(
                    "MCP roots request failed; falling back to server CLI roots \
                     (TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK)."
                );
                return make(server.clone(), RootsStatus::ServerFallback);
            }
            tracing::error!("MCP roots request failed; disabling file-path tools for safety.");
            make(Vec::new(), RootsStatus::Error)
        }
        RootsOutcome::Listed(uris) => {
            // Invalid entries supplied by a client are ignored.
            let client: Vec<PathBuf> = uris
                .iter()
                .filter_map(|uri| coerce_root_uri_to_path(uri).ok())
                .collect();
            if !client.is_empty() {
                return make(dedupe_paths(client), RootsStatus::Ready);
            }
            if fallback() {
                make(server.clone(), RootsStatus::ServerFallback)
            } else {
                make(Vec::new(), RootsStatus::ClientDenyAll)
            }
        }
    }
}

/// What a refusal tells the user to do: choose the folders on the setup page.
const OPEN_SETUP: &str = "To choose the folders the assistant may read and save files in, run \
                          `telegram-mcp-login --web` in a terminal and add them under Folders, \
                          then restart this app.";

/// The refusal text when no roots are available, by status. The assistant usually passes it
/// on, so it is written for the person at the keyboard.
#[must_use]
pub fn roots_error_message(tool: &str, status: RootsStatus) -> String {
    match status {
        RootsStatus::ClientDenyAll => format!(
            "{tool} cannot use files: this app shares no folders with telegram-mcp. {OPEN_SETUP} \
             (Technical: the client sent an empty MCP Roots list.)"
        ),
        RootsStatus::Error => format!(
            "{tool} cannot use files: telegram-mcp could not check which folders this app \
             shares, so it uses none. {OPEN_SETUP} (Technical: the MCP roots/list request \
             failed; see the server log.)"
        ),
        RootsStatus::Timeout => format!(
            "{tool} cannot use files: this app did not say which folders it shares. \
             {OPEN_SETUP} (Technical: the client never answered roots/list; \
             TELEGRAM_ROOTS_TIMEOUT_SECONDS sets how long to wait.)"
        ),
        _ => format!(
            "{tool} cannot use files yet: no folders are shared with telegram-mcp. {OPEN_SETUP}"
        ),
    }
}

/// The roots, or the refusal when there are none.
///
/// # Errors
/// [`roots_error_message`] when `roots` is empty.
pub fn ensure_allowed_roots<'a>(
    roots: &'a EffectiveRoots,
    tool: &str,
) -> Result<&'a [PathBuf], String> {
    if roots.roots.is_empty() {
        Err(roots_error_message(tool, roots.status))
    } else {
        Ok(&roots.roots)
    }
}

/// True for the colon of a Windows drive prefix such as `C:\path`: a single ASCII letter that
/// starts the value or follows a separator, space or quote. `/data/a:/data/b` is a one-letter
/// folder followed by a separator.
fn is_drive_colon(chars: &[char], index: usize) -> bool {
    if index < 1 || !chars.get(index - 1).is_some_and(char::is_ascii_alphabetic) {
        return false;
    }
    index == 1
        || chars
            .get(index - 2)
            .is_some_and(|c| matches!(c, ';' | ',' | ' ' | '\t' | '\r' | '\n' | '"' | '\''))
}

/// Splits `TELEGRAM_ALLOWED_ROOTS` on `;`, `,` and `:` (except a drive colon), strips quotes
/// and whitespace from each part and drops empty parts.
#[must_use]
pub fn parse_allowed_roots_env(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let raw = strconv::strip(value);
    if raw.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let split = match c {
            ';' | ',' => true,
            ':' => !is_drive_colon(&chars, i),
            _ => false,
        };
        if split {
            tokens.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    tokens.push(current);
    tokens
        .iter()
        .map(|t| t.trim_matches(['"', '\'', ' ', '\t', '\r', '\n']))
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Expands `~` and `~/...` (on Windows also `~\...`) to the home directory; other spellings
/// (`~user`) are returned unchanged.
fn expand_user(raw: &str, home: Option<&Path>) -> PathBuf {
    match (raw.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home.to_path_buf(),
        (Some(rest), Some(home)) if rest.starts_with(is_separator) => {
            home.join(rest.trim_start_matches(is_separator))
        }
        _ => PathBuf::from(raw),
    }
}

/// Command-line roots first, then `TELEGRAM_ALLOWED_ROOTS`. Each is `~`-expanded, created
/// when missing, resolved and deduplicated.
///
/// # Errors
/// [`ConfigError::AllowedRootMissing`] when a root cannot be created or resolved.
pub fn configure_server_roots(
    cli_roots: &[String],
    env_value: Option<&str>,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>, ConfigError> {
    let mut raw_roots: Vec<String> = cli_roots.to_vec();
    if env_value.is_some_and(|v| !v.is_empty()) {
        raw_roots.extend(parse_allowed_roots_env(env_value));
    }
    let mut resolved = Vec::with_capacity(raw_roots.len());
    for raw in &raw_roots {
        let root = expand_user(raw, home);
        let missing = || ConfigError::AllowedRootMissing(root.display().to_string());
        if !root.exists() {
            fs::create_dir_all(&root).map_err(|_| missing())?;
        }
        resolved.push(canonicalize(&root).map_err(|_| missing())?);
    }
    Ok(dedupe_paths(resolved))
}

#[cfg(test)]
mod tests {
    use super::super::golden;
    use super::*;

    fn tmp_root(name: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonicalize(tmp.path()).unwrap().join(name);
        fs::create_dir(&root).unwrap();
        (tmp, root)
    }

    /// `file:///C:/x` for `C:\x` on Windows, `file:///x` for `/x` elsewhere.
    fn file_uri(path: &Path) -> String {
        let path = path.display().to_string().replace('\\', "/");
        let slash = if path.starts_with('/') { "" } else { "/" };
        format!("file://{slash}{path}")
    }

    #[test]
    fn allowed_roots_env_matches_reference() {
        let g = golden::load();
        for case in g["allowed_roots_env"].as_array().unwrap() {
            let input = case["input"].as_str();
            let want: Vec<String> = serde_json::from_value(case["ok"].clone()).unwrap();
            assert_eq!(parse_allowed_roots_env(input), want, "{input:?}");
        }
    }

    #[test]
    fn bool_env_and_timeouts_match_reference() {
        let g = golden::load();
        for case in g["bool_env"].as_array().unwrap() {
            let input = case["input"].as_str();
            assert_eq!(
                parse_bool_env(input, false),
                case["default_false"],
                "{input:?}"
            );
            assert_eq!(
                parse_bool_env(input, true),
                case["default_true"],
                "{input:?}"
            );
        }
        for case in g["timeouts"].as_array().unwrap() {
            let input = case["input"].as_str();
            let got = roots_request_timeout(input).map(crate::strconv::float_repr);
            assert_eq!(got.as_deref(), case["roots"].as_str(), "{input:?}");
        }
        assert!(server_roots_only_enabled(Some("yes")));
        assert!(!server_roots_fallback_enabled(None));
    }

    #[test]
    fn root_uris_match_reference() {
        let g = golden::load();
        for case in g["root_uris"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let got = root_uri_path(input);
            match case["path"].as_str() {
                Some(path) => assert_eq!(got.as_deref(), Ok(path), "{input:?}"),
                None => assert_eq!(
                    got.unwrap_err().to_string(),
                    case["error"].as_str().unwrap(),
                    "{input:?}"
                ),
            }
        }
        assert_eq!(root_uri_path("file://[::1/x"), Err(RootUriError::Invalid));
        assert_eq!(root_uri_path(" \tfile:///a\n/b"), Ok("/a/b".to_owned()));
    }

    #[test]
    fn unquote_cases() {
        assert_eq!(unquote("a%20b%"), "a b%");
        assert_eq!(unquote("%C3%A9%C3"), "é\u{fffd}");
        assert_eq!(unquote("%e2%9c%93x%G1"), "✓x%G1");
        assert_eq!(unquote("é%41"), "éA");
    }

    #[test]
    fn coerce_resolves_existing_paths_only() {
        let (_tmp, root) = tmp_root("client root");
        let uri = file_uri(&root).replace(' ', "%20");
        assert_eq!(coerce_root_uri_to_path(&uri), Ok(root.clone()));
        assert_eq!(
            coerce_root_uri_to_path(&format!("{uri}/missing")),
            Err(RootUriError::Missing)
        );
        assert_eq!(
            coerce_root_uri_to_path("https://x/y"),
            Err(RootUriError::UnsupportedScheme("https".into()))
        );
    }

    #[test]
    fn drive_paths_from_uris() {
        assert_eq!(windows_drive_path("/C:/tmp"), "C:/tmp");
        assert_eq!(windows_drive_path("/c:"), "c:/");
        assert_eq!(windows_drive_path("/c:/"), "c:/");
        assert_eq!(windows_drive_path("//srv/share/x"), "//srv/share/x");
        assert_eq!(windows_drive_path("/tmp/x"), "/tmp/x");
        assert_eq!(windows_drive_path("/1:/x"), "/1:/x");
        assert_eq!(windows_drive_path(""), "");
    }

    /// How VS Code sends a Windows root: lowercase drive, escaped colon.
    #[cfg(windows)]
    #[test]
    fn coerce_accepts_escaped_drive_colons() {
        let (_tmp, root) = tmp_root("client root");
        let text = root
            .to_str()
            .unwrap()
            .replace('\\', "/")
            .replace(' ', "%20");
        let (drive, rest) = text.split_once(':').unwrap();
        let uri = format!("file:///{}%3A{rest}", drive.to_lowercase());
        assert_eq!(coerce_root_uri_to_path(&uri), Ok(root.clone()));
        assert!(!root.to_str().unwrap().starts_with(r"\\?\"));
        let drive_root = coerce_root_uri_to_path(&format!("file:///{drive}:")).unwrap();
        assert_eq!(
            drive_root,
            PathBuf::from(format!(r"{}:\", drive.to_uppercase()))
        );
    }

    fn config(server: Vec<PathBuf>, only: bool, fallback: bool) -> RootsConfig {
        RootsConfig {
            server_roots: server,
            server_roots_only: only,
            allow_server_fallback: fallback,
            request_timeout: Some(10.0),
        }
    }

    #[test]
    fn decision_table() {
        let (_tmp, server) = tmp_root("server");
        let client_dir = server.parent().unwrap().join("client");
        fs::create_dir(&client_dir).unwrap();
        let s = vec![server.clone()];
        let status = |c: &RootsConfig, o: RootsOutcome| decide_effective_roots(c, o).status;

        assert_eq!(
            status(&config(vec![], false, false), RootsOutcome::NoContext),
            RootsStatus::NotConfigured
        );
        assert_eq!(
            decide_effective_roots(&config(s.clone(), false, false), RootsOutcome::NoContext),
            EffectiveRoots {
                roots: s.clone(),
                status: RootsStatus::Ready
            }
        );
        assert_eq!(
            status(&config(s.clone(), true, false), RootsOutcome::Timeout),
            RootsStatus::ServerOnly
        );
        assert!(!config(s.clone(), true, false).should_request_client_roots());
        assert!(config(vec![], true, false).should_request_client_roots());
        assert_eq!(
            status(&config(vec![], true, false), RootsOutcome::Timeout),
            RootsStatus::Timeout
        );
        assert_eq!(
            status(&config(s.clone(), false, false), RootsOutcome::Timeout),
            RootsStatus::Timeout
        );
        assert_eq!(
            status(&config(s.clone(), false, true), RootsOutcome::Timeout),
            RootsStatus::ServerFallback
        );

        let failed = |unsupported| RootsOutcome::Failed {
            recovered_paths: vec![],
            unsupported,
        };
        assert_eq!(
            status(&config(s.clone(), false, false), failed(true)),
            RootsStatus::UnsupportedFallback
        );
        assert_eq!(
            status(&config(vec![], false, true), failed(true)),
            RootsStatus::NotConfigured
        );
        assert_eq!(
            status(&config(s.clone(), false, false), failed(false)),
            RootsStatus::Error
        );
        assert_eq!(
            status(&config(s.clone(), false, true), failed(false)),
            RootsStatus::ServerFallback
        );
        let recovered = RootsOutcome::Failed {
            recovered_paths: vec![client_dir.clone(), client_dir.clone()],
            unsupported: true,
        };
        assert_eq!(
            decide_effective_roots(&config(s.clone(), false, false), recovered),
            EffectiveRoots {
                roots: vec![client_dir.clone()],
                status: RootsStatus::Ready
            }
        );

        // Client roots replace server roots; invalid entries are skipped.
        let listed = RootsOutcome::Listed(vec![
            "not a uri".into(),
            file_uri(&client_dir),
            file_uri(&client_dir),
        ]);
        assert_eq!(
            decide_effective_roots(&config(s.clone(), false, false), listed),
            EffectiveRoots {
                roots: vec![client_dir],
                status: RootsStatus::Ready
            }
        );
        assert_eq!(
            status(
                &config(s.clone(), false, false),
                RootsOutcome::Listed(vec![])
            ),
            RootsStatus::ClientDenyAll
        );
        assert_eq!(
            status(
                &config(s.clone(), false, true),
                RootsOutcome::Listed(vec![])
            ),
            RootsStatus::ServerFallback
        );
        assert_eq!(
            status(&config(vec![], false, true), RootsOutcome::Listed(vec![])),
            RootsStatus::ClientDenyAll
        );
    }

    #[test]
    fn error_messages() {
        let msg = |s| roots_error_message("send_file", s);
        let setup = "To choose the folders the assistant may read and save files in, run \
                     `telegram-mcp-login --web` in a terminal and add them under Folders, then \
                     restart this app.";
        assert_eq!(
            msg(RootsStatus::NotConfigured),
            format!(
                "send_file cannot use files yet: no folders are shared with telegram-mcp. {setup}"
            )
        );
        assert_eq!(
            msg(RootsStatus::ClientDenyAll),
            format!(
                "send_file cannot use files: this app shares no folders with telegram-mcp. {setup} \
                 (Technical: the client sent an empty MCP Roots list.)"
            )
        );
        assert!(msg(RootsStatus::Error).contains("could not check which folders"));
        assert!(msg(RootsStatus::Timeout).contains("TELEGRAM_ROOTS_TIMEOUT_SECONDS"));
        for status in [RootsStatus::Error, RootsStatus::Timeout] {
            assert!(msg(status).starts_with("send_file cannot use files: "));
            assert!(msg(status).contains(setup));
        }
        let statuses = [
            RootsStatus::Ready,
            RootsStatus::NotConfigured,
            RootsStatus::UnsupportedFallback,
            RootsStatus::ClientDenyAll,
            RootsStatus::ServerFallback,
            RootsStatus::ServerOnly,
            RootsStatus::Error,
            RootsStatus::Timeout,
        ];
        let names: Vec<_> = statuses.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            names,
            [
                "ready",
                "not_configured",
                "unsupported_fallback",
                "client_deny_all",
                "server_fallback",
                "server_only",
                "error",
                "timeout"
            ]
        );
    }

    #[test]
    fn unsupported_classification() {
        assert!(is_roots_unsupported_error(Some(-32601), "whatever"));
        assert!(is_roots_unsupported_error(None, "Method Not Found"));
        assert!(is_roots_unsupported_error(
            Some(1),
            "roots NOT IMPLEMENTED yet"
        ));
        assert!(!is_roots_unsupported_error(
            Some(-32600),
            "transport failure"
        ));
    }

    #[test]
    fn bare_path_recovery() {
        let got = recover_bare_root_paths(&[
            " /tmp/x ".into(),
            "relative".into(),
            "/tmp/x".into(),
            "C:".into(),
        ]);
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with("x"));
    }

    #[test]
    fn server_roots_from_cli_and_env() {
        let (_tmp, base) = tmp_root("base");
        let cli = base.join("cli_root");
        let env = base.join("env_root");
        fs::create_dir(&cli).unwrap();
        fs::create_dir(&env).unwrap();
        let got = configure_server_roots(
            &[cli.display().to_string()],
            Some(&format!("{};{}", env.display(), cli.display())),
            None,
        )
        .unwrap();
        assert_eq!(got, [cli.clone(), env.clone()]);

        let missing = base.join("auto_created");
        let got = configure_server_roots(&[], Some(missing.to_str().unwrap()), None).unwrap();
        assert!(missing.is_dir());
        assert_eq!(got, [missing]);

        let got =
            configure_server_roots(&["~/cli_root".into(), "~".into()], None, Some(&base)).unwrap();
        assert_eq!(got, [cli, base.clone()]);
        assert_eq!(
            configure_server_roots(&[], Some(""), None).unwrap(),
            Vec::<PathBuf>::new()
        );

        let file = base.join("file");
        fs::write(&file, "x").unwrap();
        let bad = file.join("sub");
        assert_eq!(
            configure_server_roots(&[bad.display().to_string()], None, None)
                .unwrap_err()
                .to_string(),
            format!("Allowed root does not exist: {}", bad.display())
        );
        assert_eq!(
            expand_user("~other/x", Some(&base)),
            PathBuf::from("~other/x")
        );
        assert_eq!(
            expand_user("~\\x", Some(&base)) == base.join("x"),
            cfg!(windows)
        );
    }
}
