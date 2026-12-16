//! Server-shell configuration from the command line and the environment.
//!
//! Command line:
//!
//! ```text
//! telegram-mcp [ALLOWED_ROOT ...] [--transport stdio|http|sse] [--host H] [--port N]
//! ```
//!
//! - Unknown flags are ignored; long options may be abbreviated to any
//!   unambiguous prefix and written as `--opt value` or `--opt=value`.
//! - A CLI `--transport` other than `stdio`, `--host` and `--port` override
//!   `MCP_TRANSPORT`, `MCP_HOST` and `MCP_PORT`. `--transport stdio` does not
//!   override an `MCP_TRANSPORT` set in the environment.
//! - `MCP_TRANSPORT` defaults to `stdio`; `MCP_HOST`/`MCP_PORT` default to
//!   `127.0.0.1:8765` and are only read for HTTP transports. An empty `MCP_HOST` counts as
//!   unset. `sse` is refused at start-up: this build does not serve it.
//! - `TELEGRAM_TOOL_TIMEOUT_SECONDS`: default 55, `<= 0` disables the limit,
//!   unparsable values fall back to the default.
//! - `MCP_ALLOWED_HOSTS` / `MCP_ALLOWED_ORIGINS`: comma lists for DNS
//!   rebinding protection on HTTP. `host:*` means any port. Custom hosts
//!   without custom origins reject every browser `Origin`.
//! - `TELEGRAM_MCP_HTTP_TOKEN`: bearer token required on `/mcp`; read only
//!   for HTTP transports. When set (and not empty) it must be at least 32 printable ASCII
//!   characters, otherwise startup fails (exit status 1). Without it the HTTP transport only
//!   binds to a loopback address (`127.0.0.0/8`, `::1`, `localhost`).
//! - `TELEGRAM_LOG_FORMAT=json|pretty` selects the log format (the level
//!   comes from `RUST_LOG`).
//!
//! Allowed roots from the command line and `TELEGRAM_ALLOWED_ROOTS` are only
//! collected here; resolving and creating them is the file tools' job.

use std::net::IpAddr;
use std::time::Duration;

use crate::http_security::HttpToken;
use crate::server::DEFAULT_TOOL_TIMEOUT;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8765;
const DEFAULT_ALLOWED_HOSTS: [&str; 3] = ["127.0.0.1:*", "localhost:*", "[::1]:*"];
const DEFAULT_ALLOWED_ORIGINS: [&str; 3] =
    ["http://127.0.0.1:*", "http://localhost:*", "http://[::1]:*"];

/// MCP transport selected by `MCP_TRANSPORT` / `--transport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Newline-delimited JSON-RPC over stdin/stdout.
    Stdio,
    /// Streamable HTTP on `/mcp`.
    Http,
    /// Legacy HTTP+SSE (`/sse` + `/messages/`).
    Sse,
}

impl Transport {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "stdio" => Some(Self::Stdio),
            "http" => Some(Self::Http),
            "sse" => Some(Self::Sse),
            _ => None,
        }
    }

    /// Name as used in configuration.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// Human-readable lines.
    #[default]
    Pretty,
    /// One JSON object per line.
    Json,
}

/// Configuration errors, each with its process exit status.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    /// Bad command line (exit status 2).
    #[error("telegram-mcp: error: {0}")]
    Usage(String),
    /// Bad environment value (exit status 1).
    #[error("{0}")]
    Invalid(String),
}

impl SettingsError {
    /// Process exit status for this error.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => 2,
            Self::Invalid(_) => 1,
        }
    }
}

/// Resolved server-shell settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Selected transport.
    pub transport: Transport,
    /// Bind host for HTTP transports.
    pub host: String,
    /// Bind port for HTTP transports.
    pub port: u16,
    /// Raw allowed roots: positional arguments, then `TELEGRAM_ALLOWED_ROOTS`.
    pub allowed_roots: Vec<String>,
    /// Per-call timeout; `None` means unbounded.
    pub tool_timeout: Option<Duration>,
    /// Accepted `Host` header values: exact, or `host:*` for `host:` and
    /// any port.
    pub allowed_hosts: Vec<String>,
    /// Accepted browser `Origin` values; `scheme://host:*` means any port.
    pub allowed_origins: Vec<String>,
    /// Reject every browser `Origin` when `allowed_origins` is empty
    /// (custom hosts without custom origins).
    pub reject_all_origins: bool,
    /// Bearer token for HTTP transports (`TELEGRAM_MCP_HTTP_TOKEN`).
    pub http_token: Option<HttpToken>,
    /// Log format.
    pub log_format: LogFormat,
}

#[derive(Default)]
struct Cli {
    transport: Option<Transport>,
    host: Option<String>,
    port: Option<u16>,
    roots: Vec<String>,
}

const OPTIONS: [&str; 3] = ["--transport", "--host", "--port"];

fn resolve_option(flag: &str) -> Option<&'static str> {
    if let Some(exact) = OPTIONS.iter().find(|o| **o == flag) {
        return Some(exact);
    }
    // Unambiguous prefixes of long options are accepted.
    let mut matches = OPTIONS
        .iter()
        .filter(|o| flag.len() > 2 && o.starts_with(flag));
    match (matches.next(), matches.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn parse_cli(args: &[String]) -> Result<Cli, SettingsError> {
    let mut cli = Cli::default();
    let mut i = 0;
    let mut only_positional = false;
    while let Some(arg) = args.get(i) {
        i += 1;
        if only_positional || arg == "-" || !arg.starts_with('-') {
            cli.roots.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_positional = true;
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        let Some(option) = resolve_option(flag) else {
            continue;
        };
        let value = if let Some(value) = inline {
            value
        } else {
            match args.get(i) {
                Some(next) if !next.starts_with('-') || next.parse::<f64>().is_ok() => {
                    i += 1;
                    next.clone()
                }
                _ => {
                    return Err(SettingsError::Usage(format!(
                        "argument {option}: expected one argument"
                    )));
                }
            }
        };
        match option {
            "--transport" => {
                cli.transport = Some(Transport::parse(&value).ok_or_else(|| {
                    SettingsError::Usage(format!(
                        "argument --transport: invalid choice: '{value}' (choose from stdio, http, sse)"
                    ))
                })?);
            }
            "--host" => cli.host = Some(value),
            _ => {
                let invalid = || {
                    SettingsError::Usage(format!("argument --port: invalid int value: '{value}'"))
                };
                let port: i64 = value.trim().parse().map_err(|_| invalid())?;
                cli.port = Some(u16::try_from(port).map_err(|_| invalid())?);
            }
        }
    }
    Ok(cli)
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Splits `TELEGRAM_ALLOWED_ROOTS` on `;`, `,` and `:` (but not a Windows
/// drive colon), dropping surrounding quotes.
fn split_roots(value: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = value.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let token = current.trim().trim_matches(['"', '\'']);
        let drive_colon = c == ':'
            && token.len() == 1
            && token.chars().all(|d| d.is_ascii_alphabetic())
            && matches!(chars.get(i + 1), Some('\\' | '/'));
        if (c == ';' || c == ',' || c == ':') && !drive_colon {
            roots.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    roots.push(current);
    roots
        .into_iter()
        .map(|r| r.trim().trim_matches(['"', '\'']).trim().to_owned())
        .filter(|r| !r.is_empty())
        .collect()
}

fn parse_timeout(raw: Option<&str>) -> Option<Duration> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Some(DEFAULT_TOOL_TIMEOUT);
    };
    match raw.trim().parse::<f64>() {
        Ok(seconds) if seconds > 0.0 => Duration::try_from_secs_f64(seconds).ok(),
        Ok(seconds) if seconds.is_nan() => Some(DEFAULT_TOOL_TIMEOUT),
        Ok(_) => None,
        Err(_) => Some(DEFAULT_TOOL_TIMEOUT),
    }
}

/// Whether `host` only accepts connections from this machine: `localhost`, or an address in
/// `127.0.0.0/8` or `::1` (brackets allowed, IPv4-mapped forms included).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<IpAddr>()
        .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// Refuses an HTTP transport that would be reachable from other machines without a bearer
/// token: binding to anything but a loopback address needs `TELEGRAM_MCP_HTTP_TOKEN`.
///
/// # Errors
/// The start-up message, saying how to fix it.
pub fn check_http_exposure(host: &str, has_token: bool) -> Result<(), String> {
    if has_token || is_loopback_host(host) {
        return Ok(());
    }
    Err(format!(
        "Refusing to serve MCP over HTTP on '{host}' without authentication: anyone who can \
         reach that address could use your Telegram account. Set TELEGRAM_MCP_HTTP_TOKEN to a \
         random secret of at least 32 characters (for example the output of \
         `openssl rand -hex 32`) and send it as 'Authorization: Bearer <token>', or bind to \
         127.0.0.1 (MCP_HOST / --host)."
    ))
}

impl Settings {
    /// Reads settings from the process arguments (without the program name)
    /// and environment.
    ///
    /// # Errors
    ///
    /// See [`SettingsError`].
    pub fn from_process() -> Result<Self, SettingsError> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::from_sources(&args, |key| std::env::var(key).ok())
    }

    /// Reads settings from explicit sources; `env` looks a variable up.
    ///
    /// # Errors
    ///
    /// See [`SettingsError`].
    pub fn from_sources(
        args: &[String],
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, SettingsError> {
        let cli = parse_cli(args)?;

        let transport = match cli.transport {
            Some(t) if t != Transport::Stdio => t,
            _ => {
                let raw = env("MCP_TRANSPORT").unwrap_or_else(|| "stdio".to_owned());
                let lowered = raw.to_lowercase();
                Transport::parse(&lowered).ok_or_else(|| {
                    SettingsError::Invalid(format!(
                        "Invalid MCP_TRANSPORT '{lowered}'. Expected one of: stdio, http, sse."
                    ))
                })?
            }
        };
        if transport == Transport::Sse {
            return Err(SettingsError::Invalid(
                "MCP transport 'sse' (legacy HTTP+SSE) is not supported by this build. Use \
                 MCP_TRANSPORT=http (Streamable HTTP on /mcp) or stdio."
                    .to_owned(),
            ));
        }

        let host = cli
            .host
            .filter(|h| !h.trim().is_empty())
            .or_else(|| env("MCP_HOST").filter(|h| !h.trim().is_empty()))
            .unwrap_or_else(|| DEFAULT_HOST.to_owned());
        let port = match cli.port {
            Some(port) => port,
            None if transport == Transport::Stdio => DEFAULT_PORT,
            None => match env("MCP_PORT") {
                None => DEFAULT_PORT,
                Some(raw) => raw.trim().parse::<u16>().map_err(|_| {
                    SettingsError::Invalid(format!(
                        "Invalid MCP_PORT '{raw}'. Expected a port number."
                    ))
                })?,
            },
        };

        let mut allowed_roots = cli.roots;
        if let Some(raw) = env("TELEGRAM_ALLOWED_ROOTS") {
            allowed_roots.extend(split_roots(&raw));
        }

        let hosts_env = env("MCP_ALLOWED_HOSTS").map(|v| split_list(&v));
        let origins_env = env("MCP_ALLOWED_ORIGINS").map(|v| split_list(&v));
        let custom_hosts = hosts_env.as_ref().is_some_and(|h| !h.is_empty());
        let allowed_hosts = match hosts_env.filter(|h| !h.is_empty()) {
            Some(hosts) => hosts,
            None => DEFAULT_ALLOWED_HOSTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        let allowed_origins = match origins_env.filter(|o| !o.is_empty()) {
            Some(origins) => origins,
            None if custom_hosts => Vec::new(),
            None => DEFAULT_ALLOWED_ORIGINS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        let reject_all_origins = allowed_origins.is_empty();

        let http_token = match transport {
            Transport::Stdio => None,
            Transport::Http | Transport::Sse => env("TELEGRAM_MCP_HTTP_TOKEN")
                .filter(|raw| !raw.is_empty())
                .map(|raw| HttpToken::new(&raw))
                .transpose()
                .map_err(SettingsError::Invalid)?,
        };
        if transport != Transport::Stdio {
            check_http_exposure(&host, http_token.is_some()).map_err(SettingsError::Invalid)?;
        }

        let log_format = match env("TELEGRAM_LOG_FORMAT").map(|v| v.trim().to_lowercase()) {
            Some(v) if v == "json" => LogFormat::Json,
            _ => LogFormat::Pretty,
        };

        Ok(Self {
            transport,
            host,
            port,
            allowed_roots,
            tool_timeout: parse_timeout(env("TELEGRAM_TOOL_TIMEOUT_SECONDS").as_deref()),
            allowed_hosts,
            allowed_origins,
            reject_all_origins,
            http_token,
            log_format,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn settings(args: &[&str], env: &[(&str, &str)]) -> Result<Settings, SettingsError> {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Settings::from_sources(&args, |k| env.get(k).cloned())
    }

    #[test]
    fn defaults() {
        let s = settings(&[], &[]).unwrap();
        assert_eq!(s.transport, Transport::Stdio);
        assert_eq!(s.host, "127.0.0.1");
        assert_eq!(s.port, 8765);
        assert_eq!(s.tool_timeout, Some(Duration::from_secs(55)));
        assert_eq!(s.allowed_hosts, ["127.0.0.1:*", "localhost:*", "[::1]:*"]);
        assert_eq!(s.http_token, None);
        assert_eq!(s.allowed_origins.len(), 3);
        assert!(!s.reject_all_origins);
        assert_eq!(s.log_format, LogFormat::Pretty);
    }

    #[test]
    fn cli_overrides_env_except_stdio() {
        let s = settings(&["--transport", "stdio"], &[("MCP_TRANSPORT", "HTTP")]).unwrap();
        assert_eq!(s.transport, Transport::Http);
        let s = settings(
            &[
                "/data",
                "--trans=http",
                "--ho",
                "0.0.0.0",
                "--port",
                "9000",
                "--unknown",
            ],
            &[
                ("MCP_PORT", "1"),
                ("MCP_HOST", "x"),
                ("TELEGRAM_MCP_HTTP_TOKEN", &"t".repeat(32)),
            ],
        )
        .unwrap();
        assert_eq!(s.transport, Transport::Http);
        assert_eq!(s.host, "0.0.0.0");
        assert_eq!(s.port, 9000);
        assert_eq!(s.allowed_roots, ["/data"]);
    }

    #[test]
    fn http_on_a_public_address_needs_a_token() {
        let token = "a".repeat(32);
        for host in ["0.0.0.0", "::", "192.168.1.5", "example.com", "[::]"] {
            let err = settings(&["--transport", "http", "--host", host], &[]).unwrap_err();
            assert_eq!(err.exit_code(), 1);
            assert!(err.to_string().contains("TELEGRAM_MCP_HTTP_TOKEN"), "{err}");
            let ok = settings(
                &["--transport", "http", "--host", host],
                &[("TELEGRAM_MCP_HTTP_TOKEN", token.as_str())],
            );
            assert!(ok.is_ok(), "{host}");
        }
        for host in [
            "127.0.0.1",
            "127.8.9.10",
            "::1",
            "[::1]",
            "LocalHost",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                settings(&[], &[("MCP_TRANSPORT", "http"), ("MCP_HOST", host)]).is_ok(),
                "{host}"
            );
        }
        // Empty values count as unset: the default loopback host, no token.
        let s = settings(
            &[],
            &[
                ("MCP_TRANSPORT", "http"),
                ("MCP_HOST", ""),
                ("TELEGRAM_MCP_HTTP_TOKEN", ""),
            ],
        )
        .unwrap();
        assert_eq!(s.host, "127.0.0.1");
        assert_eq!(s.http_token, None);
        assert!(
            settings(
                &[],
                &[
                    ("MCP_TRANSPORT", "http"),
                    ("MCP_HOST", "0.0.0.0"),
                    ("TELEGRAM_MCP_HTTP_TOKEN", "")
                ]
            )
            .is_err()
        );
        // stdio never binds, so the host does not matter.
        assert!(settings(&[], &[("MCP_HOST", "0.0.0.0")]).is_ok());
    }

    #[test]
    fn sse_is_refused_at_start_up() {
        for (args, env) in [
            (vec!["--transport", "sse"], vec![]),
            (vec![], vec![("MCP_TRANSPORT", "SSE")]),
        ] {
            let err = settings(&args, &env).unwrap_err();
            assert_eq!(err.exit_code(), 1);
            assert!(err.to_string().contains("not supported"), "{err}");
        }
    }

    #[test]
    fn invalid_values_are_reported() {
        assert_eq!(
            settings(&[], &[("MCP_TRANSPORT", "Grpc")]).unwrap_err(),
            SettingsError::Invalid(
                "Invalid MCP_TRANSPORT 'grpc'. Expected one of: stdio, http, sse.".to_owned()
            )
        );
        let err = settings(&["--port", "abc"], &[]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            err.to_string(),
            "telegram-mcp: error: argument --port: invalid int value: 'abc'"
        );
        let err = settings(&["--transport", "ws"], &[]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "telegram-mcp: error: argument --transport: invalid choice: 'ws' (choose from stdio, http, sse)"
        );
        assert!(settings(&["--host"], &[]).is_err());
        assert!(settings(&[], &[("MCP_TRANSPORT", "http"), ("MCP_PORT", "x")]).is_err());
        // MCP_PORT is not read for stdio.
        assert!(settings(&[], &[("MCP_PORT", "x")]).is_ok());
    }

    #[test]
    fn timeout_parsing() {
        assert_eq!(parse_timeout(None), Some(Duration::from_secs(55)));
        assert_eq!(parse_timeout(Some("")), Some(Duration::from_secs(55)));
        assert_eq!(parse_timeout(Some("abc")), Some(Duration::from_secs(55)));
        assert_eq!(parse_timeout(Some("0")), None);
        assert_eq!(parse_timeout(Some("-3")), None);
        assert_eq!(
            parse_timeout(Some("2.5")),
            Some(Duration::from_millis(2500))
        );
    }

    #[test]
    fn allowed_hosts_and_origins() {
        let s = settings(
            &[],
            &[("MCP_ALLOWED_HOSTS", "example.com:*, api.example.com:8443")],
        )
        .unwrap();
        assert_eq!(s.allowed_hosts, ["example.com:*", "api.example.com:8443"]);
        assert_eq!(s.allowed_origins, Vec::<String>::new());
        assert!(s.reject_all_origins);
        let s = settings(
            &[],
            &[
                ("MCP_ALLOWED_HOSTS", "example.com"),
                ("MCP_ALLOWED_ORIGINS", "https://example.com"),
            ],
        )
        .unwrap();
        assert_eq!(s.allowed_origins, ["https://example.com"]);
    }

    #[test]
    fn http_token_validation() {
        let good = "a".repeat(32);
        // Ignored on stdio: the token is only read for HTTP transports.
        let s = settings(&[], &[("TELEGRAM_MCP_HTTP_TOKEN", "short")]).unwrap();
        assert_eq!(s.http_token, None);
        let s = settings(
            &["--transport", "http"],
            &[("TELEGRAM_MCP_HTTP_TOKEN", good.as_str())],
        )
        .unwrap();
        assert!(s.http_token.unwrap().matches(good.as_bytes()));
        let message = "TELEGRAM_MCP_HTTP_TOKEN must contain at least 32 printable ASCII characters";
        for bad in [
            " ".to_owned(),
            "a".repeat(31),
            format!("{good}\n"),
            format!("{good} x"),
            format!("{good}\u{e9}"),
        ] {
            let err = settings(
                &["--transport", "http"],
                &[("TELEGRAM_MCP_HTTP_TOKEN", bad.as_str())],
            )
            .unwrap_err();
            assert_eq!(err, SettingsError::Invalid(message.to_owned()));
            assert_eq!(err.exit_code(), 1);
        }
    }

    #[test]
    fn roots_env_splitting() {
        assert_eq!(
            split_roots("/a:/b;'/c', C:\\Users\\me"),
            ["/a", "/b", "/c", "C:\\Users\\me"]
        );
    }
}
