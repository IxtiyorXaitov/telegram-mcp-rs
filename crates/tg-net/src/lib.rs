//! Transports and proxies (TCP framings, obfuscation, SOCKS, HTTP, MTProxy).
//!
//! Layering, bottom to top:
//!
//! 1. TCP, optionally through a SOCKS4/4a, SOCKS5 or HTTP CONNECT proxy ([`proxy`],
//!    [`Connector`]), or straight to an MTProxy.
//! 2. Optional fake-TLS record layer for `ee` MTProxy secrets ([`faketls`]).
//! 3. Optional obfuscated2 AES-CTR layer ([`obfuscation`]), keyed with the MTProxy secret when
//!    there is one ([`mtproxy`]).
//! 4. A framing codec ([`codec`]): full, abridged, intermediate or padded intermediate.
//!
//! Everything except [`proxy`], [`connection`] and [`connector`] is sans-IO: randomness and time
//! are parameters and the parsers work on byte buffers. The async parts use tokio.
//!
//! [`dc`] holds the bootstrap data center table, [`env_proxy`] the `TELEGRAM_PROXY_*`
//! configuration.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

pub mod codec;
pub mod connection;
pub mod connector;
pub mod dc;
pub mod env_proxy;
pub mod error;
pub mod faketls;
pub mod mtproxy;
pub mod obfuscation;
pub mod proxy;
mod util;

pub use codec::{Frame, FrameDecoder, FrameEncoder, TransportKind};
pub use connection::{
    Connection, ConnectionReader, ConnectionWriter, FakeTlsSetup, ObfuscationSetup, StreamSetup,
};
pub use connector::{ConnectOptions, Connector, open_tunnel};
pub use dc::{DcEndpoint, DcEnvironment};
pub use env_proxy::{EnvProxyError, proxy_from_env};
pub use error::{
    FakeTlsError, NetError, ObfuscationError, ProxyError, SecretError, TransportError,
};
pub use mtproxy::MtProxySecret;
pub use obfuscation::Obfuscator;
pub use proxy::{Credentials, Proxy, TargetAddr};
