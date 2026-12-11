//! Message state for an established auth key.
//!
//! [`Session`] owns everything between "here is a request body" and "here is an encrypted
//! packet": message ids, sequence numbers, salts, containers, gzip, acks, pings, resends and the
//! handling of every MTProto service message. It never touches the network or the clock; the
//! driver feeds it packets and timestamps and drains [`Session::poll_transmit`] and
//! [`Session::poll_event`].

mod core;
mod msgid;
mod wire;

use std::time::Instant;

pub use self::core::Session;
pub use wire::WireError;

/// Identifies a request for its whole life, across resends (its `msg_id` changes on resend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReqId(pub(crate) u64);

impl ReqId {
    /// Raw value, for logging.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// How to send a request.
#[derive(Debug, Clone, Copy)]
pub struct EnqueueOpts {
    /// Content-related messages need an acknowledgement and get odd sequence numbers. True for
    /// every RPC function.
    pub content_related: bool,
    /// Wrap the request in `invokeAfterMsg` so the server runs it after this one.
    pub after: Option<ReqId>,
    /// Allow gzip compression of large bodies.
    pub gzip: bool,
}

impl Default for EnqueueOpts {
    fn default() -> Self {
        Self {
            content_related: true,
            after: None,
            gzip: true,
        }
    }
}

/// A point in time, given to the session by its driver.
#[derive(Debug, Clone, Copy)]
pub struct Now {
    /// Monotonic time for timers.
    pub instant: Instant,
    /// Wall clock as nanoseconds since the Unix epoch, for message ids.
    pub unix_nanos: i64,
}

/// Source of randomness (session ids, ping ids, padding).
pub trait Entropy {
    /// Fills `buf` with random bytes.
    fn fill(&mut self, buf: &mut [u8]);
}

impl<F: FnMut(&mut [u8])> Entropy for F {
    fn fill(&mut self, buf: &mut [u8]) {
        self(buf);
    }
}

/// A server salt and its validity window (server time, seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FutureSalt {
    /// Start of validity.
    pub valid_since: i32,
    /// End of validity.
    pub valid_until: i32,
    /// The salt.
    pub salt: i64,
}

/// Why a request failed without an RPC answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvocationError {
    /// The server answered with `rpc_error`. Classify with `tl_api::errors::classify`.
    #[error("rpc error {code}: {message}")]
    Rpc {
        /// Error code (may be negative).
        code: i32,
        /// Error message, such as `FLOOD_WAIT_17`.
        message: String,
        /// Constructor id of the request that failed (for error messages).
        caused_by: Option<u32>,
    },
    /// The server rejected the message with `bad_msg_notification`.
    #[error("bad message notification {code}")]
    BadMessage {
        /// Notification code.
        code: i32,
    },
    /// The request alone does not fit in a packet.
    #[error("request payload is too big ({len} bytes)")]
    TooBig {
        /// Body length.
        len: usize,
    },
    /// The response body could not be decoded (malformed `rpc_result` or gzip).
    #[error("malformed response: {0}")]
    Malformed(WireError),
    /// The session was shut down before an answer arrived.
    #[error("request dropped")]
    Dropped,
}

/// A transport-level error code (sent by the server as a 4-byte frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportStatus {
    /// -404: the auth key is unknown to the server. The key must be discarded.
    AuthKeyNotFound,
    /// -429: too many connections or requests.
    Flood,
    /// -444: invalid DC id in the obfuscation header.
    InvalidDc,
    /// Any other code.
    Other(i32),
}

impl TransportStatus {
    /// Maps a raw code (positive or negative) to a status.
    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code.wrapping_abs() {
            404 => Self::AuthKeyNotFound,
            429 => Self::Flood,
            444 => Self::InvalidDc,
            _ => Self::Other(code),
        }
    }
}

/// Why the driver should drop the connection and reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReconnectReason {
    /// The previous ping was not answered by the time the next one was due.
    PingTimeout,
    /// Too many consecutive packets failed validation.
    TooManyInvalid,
}

/// Something the driver must act on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A request finished. `Ok` holds the raw (decompressed) result body.
    Response {
        /// The request.
        id: ReqId,
        /// Result body or failure.
        result: Result<Vec<u8>, InvocationError>,
    },
    /// An `Updates` object pushed by the server.
    Updates(Vec<u8>),
    /// The server created a new session; updates may have been missed before `first_msg_id`.
    NewSession {
        /// First message id the new session covers.
        first_msg_id: i64,
    },
    /// The salt in use changed (worth persisting).
    SaltChanged(i64),
    /// The clock offset changed (worth persisting).
    TimeOffsetChanged(i32),
    /// The server sent a transport error code.
    Transport(TransportStatus),
    /// The connection should be re-established.
    Reconnect(ReconnectReason),
    /// `destroy_auth_key` succeeded; the key is gone.
    AuthKeyDestroyed,
}

/// Tunables. The defaults follow the protocol documentation.
#[derive(Debug, Clone)]
pub struct Config {
    /// Interval between keepalive pings.
    pub ping_interval: std::time::Duration,
    /// `disconnect_delay` of `ping_delay_disconnect`, seconds.
    pub ping_disconnect_delay: i32,
    /// Flush acks on their own when this many are pending.
    pub ack_threshold: usize,
    /// Flush acks on their own this long after the oldest one was queued.
    pub ack_delay: std::time::Duration,
    /// Request future salts instead of waiting for `bad_server_salt`.
    pub prefetch_salts: bool,
    /// Largest decompressed `gzip_packed` accepted.
    pub max_gzip: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ping_interval: std::time::Duration::from_secs(60),
            ping_disconnect_delay: 75,
            ack_threshold: 16,
            ack_delay: std::time::Duration::from_secs(5),
            prefetch_salts: true,
            max_gzip: 16 * 1024 * 1024,
        }
    }
}

#[cfg(test)]
mod tests;
