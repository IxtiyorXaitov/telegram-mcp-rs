//! Proxy configuration and the SOCKS4/4a, SOCKS5 and HTTP CONNECT client handshakes.
//!
//! The handshakes are generic over any `AsyncRead + AsyncWrite` stream, so they can be tested
//! over in-memory pipes. None of them applies a timeout itself; the [`Connector`] wraps the
//! whole connection setup in one.
//!
//! [`Connector`]: crate::Connector

mod http;
mod socks4;
mod socks5;

use std::fmt;
use std::net::SocketAddr;

pub use http::http_connect;
pub use socks4::socks4_connect;
pub use socks5::socks5_connect;

use crate::mtproxy::MtProxySecret;

/// Where the proxy should connect to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TargetAddr {
    /// An IP address and port.
    Ip(SocketAddr),
    /// A host name and port, resolved by the proxy.
    Domain(String, u16),
}

impl From<SocketAddr> for TargetAddr {
    fn from(addr: SocketAddr) -> Self {
        Self::Ip(addr)
    }
}

impl fmt::Display for TargetAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(addr) => write!(f, "{addr}"),
            Self::Domain(host, port) => write!(f, "{host}:{port}"),
        }
    }
}

/// Username and password for SOCKS5 or HTTP proxies.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// User name.
    pub username: String,
    /// Password.
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

/// A configured proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proxy {
    /// SOCKS4, or SOCKS 4a when the target is a host name and `rdns` is set.
    Socks4 {
        /// Proxy host name or IP.
        host: String,
        /// Proxy port.
        port: u16,
        /// SOCKS4 user id (the configured username).
        user_id: Option<String>,
        /// Let the proxy resolve host name targets.
        rdns: bool,
    },
    /// SOCKS5 with optional username/password authentication.
    Socks5 {
        /// Proxy host name or IP.
        host: String,
        /// Proxy port.
        port: u16,
        /// Credentials, offered only when both parts are set.
        credentials: Option<Credentials>,
        /// Let the proxy resolve host name targets.
        rdns: bool,
    },
    /// HTTP CONNECT with optional Basic authentication.
    Http {
        /// Proxy host name or IP.
        host: String,
        /// Proxy port.
        port: u16,
        /// Credentials, sent only when both parts are set.
        credentials: Option<Credentials>,
    },
    /// MTProxy: the TCP connection goes to the proxy, the DC is chosen by the header.
    MtProxy {
        /// Proxy host name or IP.
        host: String,
        /// Proxy port.
        port: u16,
        /// Parsed secret.
        secret: MtProxySecret,
    },
}

impl Proxy {
    /// The proxy's own host and port.
    #[must_use]
    pub fn server(&self) -> (&str, u16) {
        match self {
            Self::Socks4 { host, port, .. }
            | Self::Socks5 { host, port, .. }
            | Self::Http { host, port, .. }
            | Self::MtProxy { host, port, .. } => (host, *port),
        }
    }
}

#[cfg(test)]
mod tests;
