//! SOCKS5 client handshake (RFC 1928, username/password from RFC 1929).

use std::net::IpAddr;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{Credentials, TargetAddr};
use crate::error::ProxyError;

const VERSION: u8 = 0x05;
const METHOD_NONE: u8 = 0x00;
const METHOD_USER_PASS: u8 = 0x02;
const METHOD_REJECTED: u8 = 0xff;

/// Asks a SOCKS5 proxy on `stream` to connect to `target`.
///
/// No-auth is always offered; username/password is offered as well when `credentials` is set.
/// On success the whole reply (including the variable-length bound address) has been consumed,
/// so the stream is ready for tunnelled traffic.
///
/// Not cancel-safe: dropping the future mid-handshake leaves the stream in an unknown state.
///
/// # Errors
/// [`ProxyError`] describing the failed step.
pub async fn socks5_connect<S>(
    stream: &mut S,
    target: &TargetAddr,
    credentials: Option<&Credentials>,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let request = connect_request(target)?;
    let auth = credentials.map(auth_request).transpose()?;

    let greeting: &[u8] = if auth.is_some() {
        &[VERSION, 2, METHOD_NONE, METHOD_USER_PASS]
    } else {
        &[VERSION, 1, METHOD_NONE]
    };
    stream.write_all(greeting).await?;
    stream.flush().await?;

    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    let [version, method] = choice;
    if version != VERSION {
        return Err(ProxyError::BadReply(
            "SOCKS5 greeting has the wrong version",
        ));
    }
    match method {
        METHOD_NONE => {}
        METHOD_USER_PASS => {
            let Some(auth) = auth else {
                return Err(ProxyError::AuthRequired);
            };
            stream.write_all(&auth).await?;
            stream.flush().await?;
            let mut status = [0u8; 2];
            stream.read_exact(&mut status).await?;
            if status[1] != 0 {
                return Err(ProxyError::AuthFailed);
            }
        }
        METHOD_REJECTED => {
            return Err(if credentials.is_some() {
                ProxyError::NoAcceptableAuth
            } else {
                ProxyError::AuthRequired
            });
        }
        _ => return Err(ProxyError::BadReply("SOCKS5 proxy chose an unknown method")),
    }

    stream.write_all(&request).await?;
    stream.flush().await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    let [version, reply, _reserved, atyp] = head;
    if version != VERSION {
        return Err(ProxyError::BadReply("SOCKS5 reply has the wrong version"));
    }
    if reply != 0 {
        return Err(ProxyError::Socks5(reply));
    }
    // Bound address and port: read and discard.
    let addr_len = match atyp {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut n = [0u8; 1];
            stream.read_exact(&mut n).await?;
            usize::from(n[0])
        }
        _ => {
            return Err(ProxyError::BadReply(
                "SOCKS5 reply has an unknown address type",
            ));
        }
    };
    let mut rest = [0u8; 255 + 2];
    let rest = rest
        .get_mut(..addr_len.saturating_add(2))
        .ok_or(ProxyError::BadReply("SOCKS5 bound address too long"))?;
    stream.read_exact(rest).await?;
    Ok(())
}

fn connect_request(target: &TargetAddr) -> Result<Vec<u8>, ProxyError> {
    let mut req = vec![VERSION, 0x01, 0x00];
    let port = match target {
        TargetAddr::Ip(addr) => {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    req.push(0x01);
                    req.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    req.push(0x04);
                    req.extend_from_slice(&ip.octets());
                }
            }
            addr.port()
        }
        TargetAddr::Domain(host, port) => {
            let len = u8::try_from(host.len())
                .ok()
                .filter(|n| *n > 0)
                .ok_or(ProxyError::InvalidField("host name"))?;
            req.push(0x03);
            req.push(len);
            req.extend_from_slice(host.as_bytes());
            *port
        }
    };
    req.extend_from_slice(&port.to_be_bytes());
    Ok(req)
}

fn auth_request(c: &Credentials) -> Result<Vec<u8>, ProxyError> {
    let user = u8::try_from(c.username.len()).map_err(|_| ProxyError::InvalidField("username"))?;
    let pass = u8::try_from(c.password.len()).map_err(|_| ProxyError::InvalidField("password"))?;
    let mut req = Vec::with_capacity(
        c.username
            .len()
            .saturating_add(c.password.len())
            .saturating_add(3),
    );
    req.push(0x01);
    req.push(user);
    req.extend_from_slice(c.username.as_bytes());
    req.push(pass);
    req.extend_from_slice(c.password.as_bytes());
    Ok(req)
}
