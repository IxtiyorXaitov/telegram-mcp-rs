//! SOCKS4 and SOCKS 4a client handshake.

use std::net::{IpAddr, Ipv4Addr};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::TargetAddr;
use crate::error::ProxyError;

const GRANTED: u8 = 0x5a;

/// Asks a SOCKS4 proxy on `stream` to connect to `target`.
///
/// IPv4 targets use plain SOCKS4. Host name targets use the SOCKS 4a extension (the proxy
/// resolves the name). IPv6 targets cannot be expressed and are rejected.
///
/// Not cancel-safe: dropping the future mid-handshake leaves the stream in an unknown state.
///
/// # Errors
/// [`ProxyError`] describing the failed step.
pub async fn socks4_connect<S>(
    stream: &mut S,
    target: &TargetAddr,
    user_id: Option<&str>,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let user_id = user_id.unwrap_or_default();
    if user_id.as_bytes().contains(&0) {
        return Err(ProxyError::InvalidField("username"));
    }
    let (port, ip, domain) = match target {
        TargetAddr::Ip(addr) => match addr.ip() {
            IpAddr::V4(ip) => (addr.port(), ip, None),
            IpAddr::V6(_) => return Err(ProxyError::UnsupportedTarget),
        },
        TargetAddr::Domain(host, port) => {
            if host.is_empty() || host.as_bytes().contains(&0) {
                return Err(ProxyError::InvalidField("host name"));
            }
            // 0.0.0.x with x != 0 tells the proxy to read a host name after the user id.
            (*port, Ipv4Addr::new(0, 0, 0, 1), Some(host.as_str()))
        }
    };

    let mut req = Vec::with_capacity(
        9usize
            .saturating_add(user_id.len())
            .saturating_add(domain.map_or(0, |d| d.len().saturating_add(1))),
    );
    req.extend_from_slice(&[0x04, 0x01]);
    req.extend_from_slice(&port.to_be_bytes());
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(user_id.as_bytes());
    req.push(0);
    if let Some(domain) = domain {
        req.extend_from_slice(domain.as_bytes());
        req.push(0);
    }
    stream.write_all(&req).await?;
    stream.flush().await?;

    let mut reply = [0u8; 8];
    stream.read_exact(&mut reply).await?;
    let [version, code, ..] = reply;
    // The reply version is 0 by the spec; some servers echo 4.
    if version != 0x00 && version != 0x04 {
        return Err(ProxyError::BadReply("SOCKS4 reply has the wrong version"));
    }
    if code != GRANTED {
        return Err(ProxyError::Socks4(code));
    }
    Ok(())
}
