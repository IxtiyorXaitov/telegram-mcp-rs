//! Error types.
//!
//! The sans-IO layers report [`TransportError`], [`ObfuscationError`], [`SecretError`] and
//! [`FakeTlsError`]. The async layer wraps all of them (plus I/O, timeouts and proxy failures) in
//! [`NetError`].

use std::io;

use thiserror::Error;

/// Framing errors produced by the transport codecs.
///
/// Any of these means the byte stream can no longer be trusted, so the connection should be
/// dropped and re-established.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The length announced by a frame header is invalid for this codec.
    #[error("bad frame length {0}")]
    BadLength(i64),
    /// The announced frame is larger than the configured limit.
    #[error("frame of {len} bytes exceeds the limit of {max} bytes")]
    FrameTooLarge {
        /// Announced payload length.
        len: u64,
        /// Configured maximum payload length.
        max: usize,
    },
    /// Full transport: the sequence number does not match the expected receive counter.
    #[error("bad seq (expected {expected}, got {got})")]
    BadSeq {
        /// Expected sequence number.
        expected: u32,
        /// Sequence number found in the frame.
        got: u32,
    },
    /// Full transport: the CRC32 trailer does not match.
    #[error("bad crc (expected {expected}, got {got})")]
    BadCrc {
        /// CRC computed over the received bytes.
        expected: u32,
        /// CRC found in the frame trailer.
        got: u32,
    },
    /// Abridged transport: the first header byte has the high bit set (quick acks are never
    /// requested, so this cannot be a valid frame).
    #[error("unexpected abridged header byte {0:#04x}")]
    BadHeader(u8),
    /// Outgoing payloads must be a multiple of four bytes long.
    #[error("payload length {0} is not a multiple of 4")]
    UnalignedPayload(usize),
}

/// Errors from the obfuscated2 header logic.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ObfuscationError {
    /// The random input matches one of the patterns the protocol forbids.
    #[error("random header bytes match a forbidden pattern")]
    ForbiddenRandom,
    /// The random source kept producing forbidden headers.
    #[error("random source produced {0} forbidden headers in a row")]
    RandomSourceStuck(u32),
    /// The AES-CTR keystream ran out (only theoretically reachable).
    #[error("AES-CTR keystream exhausted")]
    KeystreamExhausted,
}

/// MTProxy secret parsing errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SecretError {
    /// The secret string is empty.
    #[error("MTProxy secret is empty")]
    Empty,
    /// The secret is neither valid hex nor valid base64.
    #[error("MTProxy secret is neither hex nor base64")]
    Encoding,
    /// The decoded secret has a length or prefix that no known secret format uses.
    #[error("MTProxy secret has an unsupported format ({len} bytes, first byte {first:#04x})")]
    Format {
        /// Decoded length in bytes.
        len: usize,
        /// First decoded byte (0 when empty).
        first: u8,
    },
    /// The fake-TLS domain is missing, too long or contains unexpected bytes.
    #[error("MTProxy fake-TLS secret carries an invalid domain")]
    Domain,
}

/// Fake-TLS handshake and record layer errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum FakeTlsError {
    /// The domain cannot be put into a client hello.
    #[error("invalid fake-TLS domain")]
    Domain,
    /// The server response does not have the expected server hello layout.
    #[error("unexpected bytes in the fake-TLS server hello")]
    BadServerHello,
    /// The server random does not carry a valid HMAC, so the server does not know the secret.
    #[error("fake-TLS server hello HMAC mismatch")]
    HmacMismatch,
    /// A record that is not TLS application data arrived after the handshake.
    #[error("unexpected TLS record header {0:02x?}")]
    BadRecord([u8; 3]),
    /// The random source could not produce a usable key share.
    #[error("random source failed to produce a key share")]
    KeyShare,
}

/// Proxy handshake errors.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProxyError {
    /// I/O failure while talking to the proxy.
    #[error("proxy I/O error: {0}")]
    Io(#[from] io::Error),
    /// The proxy answered with bytes that do not follow the protocol.
    #[error("malformed proxy reply: {0}")]
    BadReply(&'static str),
    /// SOCKS5: none of the offered authentication methods was accepted.
    #[error("SOCKS5 proxy accepted none of the offered authentication methods")]
    NoAcceptableAuth,
    /// The proxy requires authentication but no credentials were configured.
    #[error("proxy requires authentication")]
    AuthRequired,
    /// The proxy rejected the configured credentials.
    #[error("proxy rejected the credentials")]
    AuthFailed,
    /// Username, password or host name cannot be encoded (too long, empty or containing bytes
    /// the protocol cannot carry).
    #[error("{0} cannot be sent to the proxy")]
    InvalidField(&'static str),
    /// The proxy protocol cannot express this target (e.g. IPv6 over SOCKS4).
    #[error("target address is not supported by this proxy type")]
    UnsupportedTarget,
    /// SOCKS5 CONNECT failed with the given reply code.
    #[error("SOCKS5 connect failed: {}", socks5_reply_text(*.0))]
    Socks5(u8),
    /// SOCKS4 CONNECT failed with the given reply code.
    #[error("SOCKS4 connect failed with code {0:#04x}")]
    Socks4(u8),
    /// HTTP CONNECT failed with the given status code.
    #[error("HTTP proxy CONNECT failed with status {0}")]
    Http(u16),
}

/// Human readable text for SOCKS5 reply codes (RFC 1928 section 6).
#[must_use]
pub fn socks5_reply_text(code: u8) -> &'static str {
    match code {
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown error",
    }
}

/// Errors from the async connection layer.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetError {
    /// Socket I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// A network operation did not finish in time.
    #[error("timed out while {0}")]
    Timeout(&'static str),
    /// Host name resolution produced no usable address.
    #[error("could not resolve {0}")]
    Resolve(String),
    /// The peer closed the connection.
    #[error("connection closed by peer")]
    Closed,
    /// The MTProxy server closed the connection right after receiving the header, which is
    /// how proxies reject a codec or secret they do not accept.
    #[error("proxy closed the connection after sending initial payload")]
    ProxyClosed,
    /// Framing error.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// Obfuscation error.
    #[error(transparent)]
    Obfuscation(#[from] ObfuscationError),
    /// Fake-TLS error.
    #[error(transparent)]
    FakeTls(#[from] FakeTlsError),
    /// Proxy handshake error.
    #[error(transparent)]
    Proxy(#[from] ProxyError),
    /// The requested combination of transport options cannot work.
    #[error("invalid connection setup: {0}")]
    InvalidSetup(&'static str),
}
