//! The "newer version available" notice of the setup page.
//!
//! When the page loads it asks GitHub once for the latest release. Any failure (no network, a
//! slow answer, an unexpected reply) just means no notice. `TELEGRAM_MCP_NO_UPDATE_CHECK=1`
//! turns the check off. Only the setup page checks; the server never contacts anything but
//! Telegram.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The latest release of the project.
pub(crate) const LATEST: &str =
    "https://api.github.com/repos/IxtiyorXaitov/telegram-mcp-rs/releases/latest";
/// Turns the check off.
pub(crate) const OPT_OUT: &str = "TELEGRAM_MCP_NO_UPDATE_CHECK";
/// How long the check may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(3);

/// A release newer than this build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Update {
    /// Its version, without the leading `v`.
    pub(crate) version: String,
    /// Its release page.
    pub(crate) url: Option<String>,
    /// The command that installs it.
    pub(crate) command: &'static str,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
}

/// Whether the variable turns the check off (`1`, `true`, `yes`, `on`).
pub(crate) fn disabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The install command for this system.
pub(crate) const fn install_command() -> &'static str {
    if cfg!(windows) {
        "irm https://tgmcp.github.io/install.ps1 | iex"
    } else {
        "curl -fsSL https://tgmcp.github.io/install.sh | sh"
    }
}

/// `major.minor.patch` of a version or tag such as `v1.2.3`; `None` for anything else,
/// pre-releases included.
fn parse(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let mut next = || parts.next()?.parse::<u64>().ok();
    let v = (next()?, next()?, next()?);
    parts.next().is_none().then_some(v)
}

/// Whether `latest` is a newer release than `current`.
pub(crate) fn newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(l), Some(c)) if l > c)
}

/// Asks `url` for the latest release; `None` when it is not newer than `current` or the
/// question fails in any way.
pub(crate) async fn check(url: &str, current: &str, timeout: Duration) -> Option<Update> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout)
        .user_agent(concat!("telegram-mcp-login/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    let release: Release = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    newer(&release.tag_name, current).then(|| Update {
        version: release.tag_name.trim().trim_start_matches('v').to_owned(),
        url: release
            .html_url
            .filter(|u| u.starts_with("https://github.com/")),
        command: install_command(),
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("v0.3.2", "0.3.1"));
        assert!(newer("v0.10.0", "0.9.9"));
        assert!(newer("1.0.0", "0.99.0"));
        assert!(!newer("v0.3.1", "0.3.1"));
        assert!(!newer("v0.3.0", "0.3.1"));
        assert!(!newer("v0.4.0-rc.1", "0.3.1"));
        assert!(!newer("latest", "0.3.1"));
        assert!(!newer("v0.4", "0.3.1"));
        assert!(!newer("v0.4.0.1", "0.3.1"));
    }

    #[test]
    fn the_opt_out_takes_the_usual_true_values() {
        for on in ["1", "true", " YES ", "on"] {
            assert!(disabled(Some(on)), "{on}");
        }
        for off in ["", "0", "no", "off"] {
            assert!(!disabled(Some(off)), "{off}");
        }
        assert!(!disabled(None));
    }

    /// Serves one canned HTTP answer per connection, after `delay`, on a local port.
    async fn serve(status: &'static str, body: &'static str, delay: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(delay).await;
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/repos/x/y/releases/latest")
    }

    const RELEASE: &str = r#"{"tag_name": "v9.1.0", "html_url": "https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/tag/v9.1.0", "name": "x"}"#;

    #[tokio::test]
    async fn a_newer_release_is_reported() {
        let url = serve("200 OK", RELEASE, Duration::ZERO).await;
        let update = check(&url, "0.3.1", TIMEOUT).await.unwrap();
        assert_eq!(update.version, "9.1.0");
        assert_eq!(
            update.url.as_deref(),
            Some("https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/tag/v9.1.0")
        );
        assert_eq!(update.command, install_command());
        assert_eq!(check(&url, "9.1.0", TIMEOUT).await, None);
    }

    #[tokio::test]
    async fn any_failure_means_no_notice() {
        let url = serve("500 Internal Server Error", "{}", Duration::ZERO).await;
        assert_eq!(check(&url, "0.3.1", TIMEOUT).await, None);
        let url = serve("200 OK", "not json", Duration::ZERO).await;
        assert_eq!(check(&url, "0.3.1", TIMEOUT).await, None);
        let url = serve("200 OK", RELEASE, Duration::from_secs(5)).await;
        let started = std::time::Instant::now();
        assert_eq!(check(&url, "0.3.1", Duration::from_millis(200)).await, None);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Nothing listens there.
        assert_eq!(
            check("http://127.0.0.1:9/", "0.3.1", Duration::from_millis(200)).await,
            None
        );
    }
}
