//! HTTP CONNECT client handshake.

use std::fmt::Write as _;
use std::net::IpAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{Credentials, TargetAddr};
use crate::error::ProxyError;

/// Upper bound for the proxy's response head.
const MAX_RESPONSE_HEAD: usize = 16 * 1024;

/// Sends `CONNECT target` to an HTTP proxy on `stream` and waits for a 2xx answer.
///
/// Returns any bytes the proxy sent after the response head; they already belong to the tunnel.
/// A `407` answer maps to [`ProxyError::AuthRequired`] (no credentials configured) or
/// [`ProxyError::AuthFailed`].
///
/// Not cancel-safe: dropping the future mid-handshake leaves the stream in an unknown state.
///
/// # Errors
/// [`ProxyError`] describing the failed step.
pub async fn http_connect<S>(
    stream: &mut S,
    target: &TargetAddr,
    credentials: Option<&Credentials>,
) -> Result<Vec<u8>, ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let authority = match target {
        TargetAddr::Ip(addr) => match addr.ip() {
            IpAddr::V4(ip) => format!("{ip}:{}", addr.port()),
            IpAddr::V6(ip) => format!("[{ip}]:{}", addr.port()),
        },
        TargetAddr::Domain(host, port) => {
            if host.is_empty() || host.bytes().any(|b| !b.is_ascii_graphic()) {
                return Err(ProxyError::InvalidField("host name"));
            }
            format!("{host}:{port}")
        }
    };
    let mut req = String::with_capacity(128);
    let _ = write!(req, "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(c) = credentials {
        if c.username.contains(['\r', '\n']) || c.password.contains(['\r', '\n']) {
            return Err(ProxyError::InvalidField("credentials"));
        }
        let token = STANDARD.encode(format!("{}:{}", c.username, c.password));
        let _ = write!(req, "Proxy-Authorization: Basic {token}\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(512);
    let head_end = loop {
        if let Some(pos) = find_head_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_RESPONSE_HEAD {
            return Err(ProxyError::BadReply("HTTP proxy response head too large"));
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(ProxyError::Io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    };

    let code = parse_status(buf.get(..head_end).unwrap_or_default())?;
    match code {
        200..=299 => Ok(buf.get(head_end..).unwrap_or_default().to_vec()),
        407 if credentials.is_none() => Err(ProxyError::AuthRequired),
        407 => Err(ProxyError::AuthFailed),
        _ => Err(ProxyError::Http(code)),
    }
}

/// Index just past the blank line that ends the response head.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .and_then(|p| p.checked_add(4))
}

/// Status code from `HTTP/1.x NNN reason`.
fn parse_status(head: &[u8]) -> Result<u16, ProxyError> {
    let bad = ProxyError::BadReply("HTTP proxy sent a malformed status line");
    let line = head.split(|b| *b == b'\n').next().unwrap_or_default();
    let line =
        std::str::from_utf8(line).map_err(|_| ProxyError::BadReply("non-UTF-8 status line"))?;
    let mut parts = line.trim_end().splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(bad);
    }
    let code = parts.next().unwrap_or_default();
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad);
    }
    code.parse().map_err(|_| bad)
}
