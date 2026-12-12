//! `TELEGRAM_PROXY_*` environment configuration.
//!
//! Variables: `TYPE` (`socks5`, `socks4`, `http`, `mtproxy`; trimmed, case-insensitive), `HOST`,
//! `PORT`, `USERNAME`, `PASSWORD`, `RDNS` (default true) and `SECRET` (mtproxy). Each is read as
//! `TELEGRAM_PROXY_<NAME>_<LABEL>` first (label uppercased) and then as `TELEGRAM_PROXY_<NAME>`.
//! Empty values count as unset.
//!
//! The MTProxy secret is parsed here too, so a malformed secret is
//! reported at startup instead of on the first connection attempt.

use thiserror::Error;

use crate::error::SecretError;
use crate::mtproxy::MtProxySecret;
use crate::proxy::{Credentials, Proxy};

/// Invalid proxy configuration.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EnvProxyError {
    /// Unknown `TELEGRAM_PROXY_TYPE`.
    #[error("Invalid TELEGRAM_PROXY_TYPE '{0}'. Expected one of: http, mtproxy, socks4, socks5.")]
    InvalidType(String),
    /// Host or port missing.
    #[error(
        "TELEGRAM_PROXY_HOST and TELEGRAM_PROXY_PORT are required when TELEGRAM_PROXY_TYPE is set."
    )]
    MissingHostPort,
    /// Port is not an integer.
    #[error("TELEGRAM_PROXY_PORT must be an integer, got '{0}'.")]
    InvalidPort(String),
    /// Port is an integer outside 1..=65535.
    #[error("TELEGRAM_PROXY_PORT must be between 1 and 65535, got '{0}'.")]
    PortOutOfRange(String),
    /// `TELEGRAM_PROXY_SECRET` missing for mtproxy.
    #[error("TELEGRAM_PROXY_SECRET is required for mtproxy.")]
    MissingSecret,
    /// `TELEGRAM_PROXY_SECRET` could not be parsed.
    #[error("Invalid TELEGRAM_PROXY_SECRET: {0}")]
    InvalidSecret(SecretError),
}

/// Reads the proxy for `label` from the process environment. `Ok(None)` when no proxy type is
/// configured.
///
/// # Errors
/// [`EnvProxyError`] for malformed configuration, so a broken proxy setup fails fast instead of
/// silently connecting directly.
pub fn proxy_from_env(label: &str) -> Result<Option<Proxy>, EnvProxyError> {
    proxy_from_lookup(label, |name| std::env::var(name).ok())
}

/// Like [`proxy_from_env`], reading variables through `get`.
///
/// # Errors
/// See [`proxy_from_env`].
pub fn proxy_from_lookup(
    label: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<Proxy>, EnvProxyError> {
    let var = |name: &str| -> Option<String> {
        if !label.is_empty() {
            let suffixed = format!("TELEGRAM_PROXY_{name}_{}", label.to_uppercase());
            if let Some(v) = get(&suffixed).filter(|v| !v.is_empty()) {
                return Some(v);
            }
        }
        get(&format!("TELEGRAM_PROXY_{name}")).filter(|v| !v.is_empty())
    };

    let Some(kind) = var("TYPE") else {
        return Ok(None);
    };
    let kind = kind.trim().to_lowercase();
    if !matches!(kind.as_str(), "socks5" | "socks4" | "http" | "mtproxy") {
        return Err(EnvProxyError::InvalidType(kind));
    }
    let (Some(host), Some(port_raw)) = (var("HOST"), var("PORT")) else {
        return Err(EnvProxyError::MissingHostPort);
    };
    let port = parse_port(&port_raw)?;
    let host = host.trim().to_owned();

    if kind == "mtproxy" {
        let secret = var("SECRET").ok_or(EnvProxyError::MissingSecret)?;
        let secret = MtProxySecret::parse(&secret).map_err(EnvProxyError::InvalidSecret)?;
        return Ok(Some(Proxy::MtProxy { host, port, secret }));
    }

    let rdns = var("RDNS").is_none_or(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    let username = var("USERNAME");
    let password = var("PASSWORD");
    let credentials = match (&username, password) {
        (Some(username), Some(password)) => Some(Credentials {
            username: username.clone(),
            password,
        }),
        _ => None,
    };
    Ok(Some(match kind.as_str() {
        "socks4" => Proxy::Socks4 {
            host,
            port,
            user_id: username,
            rdns,
        },
        "socks5" => Proxy::Socks5 {
            host,
            port,
            credentials,
            rdns,
        },
        _ => Proxy::Http {
            host,
            port,
            credentials,
        },
    }))
}

/// Parses a base-10 port (surrounding whitespace, an optional sign and single underscores between
/// digits are accepted), then range-checks it.
fn parse_port(raw: &str) -> Result<u16, EnvProxyError> {
    let invalid = || EnvProxyError::InvalidPort(raw.to_owned());
    let s = raw.trim();
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'+') => (false, s.get(1..).unwrap_or_default()),
        Some(b'-') => (true, s.get(1..).unwrap_or_default()),
        _ => (false, s),
    };
    let bytes = digits.as_bytes();
    let well_formed = !bytes.is_empty()
        && bytes.first().is_some_and(u8::is_ascii_digit)
        && bytes.last().is_some_and(u8::is_ascii_digit)
        && bytes.iter().all(|b| b.is_ascii_digit() || *b == b'_')
        && !digits.contains("__");
    if !well_formed {
        return Err(invalid());
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    let out_of_range = || EnvProxyError::PortOutOfRange(raw.trim().to_owned());
    if negative {
        return Err(out_of_range());
    }
    match cleaned.parse::<u32>() {
        Ok(p) => u16::try_from(p)
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(out_of_range),
        Err(_) => Err(out_of_range()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::collections::HashMap;

    use super::*;

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn no_proxy() {
        assert_eq!(proxy_from_lookup("main", lookup(&[])).unwrap(), None);
        assert_eq!(
            proxy_from_lookup("main", lookup(&[("TELEGRAM_PROXY_TYPE", "")])).unwrap(),
            None
        );
    }

    #[test]
    fn socks5_with_defaults_and_credentials() {
        let p = proxy_from_lookup(
            "main",
            lookup(&[
                ("TELEGRAM_PROXY_TYPE", "  SOCKS5 "),
                ("TELEGRAM_PROXY_HOST", "127.0.0.1"),
                ("TELEGRAM_PROXY_PORT", "1080"),
                ("TELEGRAM_PROXY_USERNAME", "u"),
                ("TELEGRAM_PROXY_PASSWORD", "p"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            p,
            Proxy::Socks5 {
                host: "127.0.0.1".into(),
                port: 1080,
                credentials: Some(Credentials {
                    username: "u".into(),
                    password: "p".into()
                }),
                rdns: true,
            }
        );
    }

    #[test]
    fn label_override_and_rdns() {
        let vars = [
            ("TELEGRAM_PROXY_TYPE", "http"),
            ("TELEGRAM_PROXY_HOST", "global"),
            ("TELEGRAM_PROXY_PORT", "8080"),
            ("TELEGRAM_PROXY_TYPE_WORK", "socks4"),
            ("TELEGRAM_PROXY_HOST_WORK", "work-proxy"),
            ("TELEGRAM_PROXY_USERNAME_WORK", "alice"),
            ("TELEGRAM_PROXY_RDNS", "off"),
        ];
        let p = proxy_from_lookup("work", lookup(&vars)).unwrap().unwrap();
        assert_eq!(
            p,
            Proxy::Socks4 {
                host: "work-proxy".into(),
                port: 8080,
                user_id: Some("alice".into()),
                rdns: false,
            }
        );
        let p = proxy_from_lookup("other", lookup(&vars)).unwrap().unwrap();
        assert_eq!(
            p,
            Proxy::Http {
                host: "global".into(),
                port: 8080,
                credentials: None,
            }
        );
    }

    #[test]
    fn mtproxy() {
        let p = proxy_from_lookup(
            "",
            lookup(&[
                ("TELEGRAM_PROXY_TYPE", "mtproxy"),
                ("TELEGRAM_PROXY_HOST", "proxy.example"),
                ("TELEGRAM_PROXY_PORT", "443"),
                (
                    "TELEGRAM_PROXY_SECRET",
                    "dd000102030405060708090a0b0c0d0e0f",
                ),
            ]),
        )
        .unwrap()
        .unwrap();
        let Proxy::MtProxy { host, port, secret } = p else {
            panic!("expected mtproxy");
        };
        assert_eq!((host.as_str(), port), ("proxy.example", 443));
        assert!(matches!(secret, MtProxySecret::Secure(_)));
    }

    #[test]
    fn validation_error_messages() {
        let base = [("TELEGRAM_PROXY_HOST", "h"), ("TELEGRAM_PROXY_PORT", "1")];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v: Vec<(&str, &str)> = base.to_vec();
            v.extend_from_slice(extra);
            proxy_from_lookup("x", lookup(&v)).unwrap_err().to_string()
        };
        assert_eq!(
            with(&[("TELEGRAM_PROXY_TYPE", "Tor")]),
            "Invalid TELEGRAM_PROXY_TYPE 'tor'. Expected one of: http, mtproxy, socks4, socks5."
        );
        assert_eq!(
            with(&[("TELEGRAM_PROXY_TYPE", "mtproxy")]),
            "TELEGRAM_PROXY_SECRET is required for mtproxy."
        );
        assert_eq!(
            proxy_from_lookup("x", lookup(&[("TELEGRAM_PROXY_TYPE", "http")]))
                .unwrap_err()
                .to_string(),
            "TELEGRAM_PROXY_HOST and TELEGRAM_PROXY_PORT are required when TELEGRAM_PROXY_TYPE is set."
        );
        assert_eq!(
            proxy_from_lookup(
                "x",
                lookup(&[
                    ("TELEGRAM_PROXY_TYPE", "http"),
                    ("TELEGRAM_PROXY_HOST", "h"),
                    ("TELEGRAM_PROXY_PORT", "80a"),
                ])
            )
            .unwrap_err()
            .to_string(),
            "TELEGRAM_PROXY_PORT must be an integer, got '80a'."
        );
        assert!(matches!(
            proxy_from_lookup(
                "x",
                lookup(&[
                    ("TELEGRAM_PROXY_TYPE", "mtproxy"),
                    ("TELEGRAM_PROXY_HOST", "h"),
                    ("TELEGRAM_PROXY_PORT", "1"),
                    ("TELEGRAM_PROXY_SECRET", "ee0123456789abcdef"),
                ])
            ),
            Err(EnvProxyError::InvalidSecret(_))
        ));
    }

    #[test]
    fn port_parsing() {
        assert_eq!(parse_port(" 1080 ").unwrap(), 1080);
        assert_eq!(parse_port("+443").unwrap(), 443);
        assert_eq!(parse_port("1_080").unwrap(), 1080);
        assert!(matches!(
            parse_port("1__080"),
            Err(EnvProxyError::InvalidPort(_))
        ));
        assert!(matches!(
            parse_port("_1080"),
            Err(EnvProxyError::InvalidPort(_))
        ));
        assert!(matches!(parse_port(""), Err(EnvProxyError::InvalidPort(_))));
        assert!(matches!(
            parse_port("0x50"),
            Err(EnvProxyError::InvalidPort(_))
        ));
        assert!(matches!(
            parse_port("70000"),
            Err(EnvProxyError::PortOutOfRange(_))
        ));
        assert!(matches!(
            parse_port("0"),
            Err(EnvProxyError::PortOutOfRange(_))
        ));
        assert!(matches!(
            parse_port("-1"),
            Err(EnvProxyError::PortOutOfRange(_))
        ));
        assert!(matches!(
            parse_port("99999999999999999999"),
            Err(EnvProxyError::PortOutOfRange(_))
        ));
    }
}
