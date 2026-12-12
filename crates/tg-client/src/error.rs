//! Errors returned by client calls.

use tg_mtproto::session::InvocationError;
use tg_mtsender::{Closed, InvokeError};
use tl_api::errors::classify;
use tl_api::runtime::DeserializeError;

/// An error answered by Telegram, classified with [`tl_api::errors::classify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    /// Error code (400, 420, -503, ...).
    pub code: i32,
    /// Raw message (`FLOOD_WAIT_17`).
    pub message: String,
    /// Error class name (`FloodWaitError`, or a base class such as `BadRequestError`).
    pub class_name: &'static str,
    /// Number captured from the message (seconds, DC id, ...).
    pub value: Option<u32>,
    /// Constructor id of the request that failed.
    pub caused_by: Option<u32>,
}

impl RpcError {
    /// Classifies a raw error.
    #[must_use]
    pub fn new(code: i32, message: String, caused_by: Option<u32>) -> Self {
        let c = classify(code, &message);
        Self {
            code,
            message,
            class_name: c.class_name,
            value: c.value,
            caused_by,
        }
    }

    /// Whether this is the given error class (`"FloodWaitError"`).
    #[must_use]
    pub fn is(&self, class_name: &str) -> bool {
        self.class_name == class_name
    }

    /// Seconds to wait for the flood-wait family of errors.
    #[must_use]
    pub fn flood_wait_secs(&self) -> Option<u32> {
        matches!(
            self.class_name,
            "FloodWaitError"
                | "FloodPremiumWaitError"
                | "SlowModeWaitError"
                | "FloodTestPhoneWaitError"
        )
        .then_some(self.value.unwrap_or(0))
    }

    /// Target DC of `*_MIGRATE_X` errors.
    #[must_use]
    pub fn migrate_dc(&self) -> Option<i32> {
        matches!(
            self.class_name,
            "PhoneMigrateError"
                | "NetworkMigrateError"
                | "UserMigrateError"
                | "FileMigrateError"
                | "StatsMigrateError"
        )
        .then(|| self.value.and_then(|v| i32::try_from(v).ok()))
        .flatten()
    }

    /// Internal server trouble that is worth retrying after a short pause.
    #[must_use]
    pub fn is_server_error(&self) -> bool {
        matches!(self.code.unsigned_abs(), 500 | 503)
            || matches!(
                self.class_name,
                "RpcCallFailError"
                    | "RpcMcgetFailError"
                    | "InterdcCallErrorError"
                    | "InterdcCallRichErrorError"
                    | "ServerError"
                    | "TimedOutError"
                    | "TimeoutError"
            )
    }

    /// Error text with the failing request appended (`... (caused by help.getConfig)`).
    #[must_use]
    pub fn display(&self, caused_by: &str) -> String {
        classify(self.code, &self.message).display(self.code, &self.message, caused_by)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// Failure of a client call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Telegram answered with an error.
    #[error("{0}")]
    Rpc(RpcError),
    /// The server rejected the message itself.
    #[error("bad message notification {code}")]
    BadMessage {
        /// Notification code.
        code: i32,
    },
    /// The request does not fit in one packet.
    #[error("request payload is too big ({len} bytes)")]
    TooBig {
        /// Serialized length.
        len: usize,
    },
    /// The response could not be decoded.
    #[error("could not decode response: {0}")]
    Decode(String),
    /// Connecting or creating the auth key failed.
    #[error("could not connect: {0}")]
    Connect(String),
    /// The connection is closed for good.
    #[error("connection closed: {0}")]
    Closed(Closed),
    /// The request was dropped before it was answered.
    #[error("request dropped")]
    Dropped,
    /// Every attempt failed and `raise_last_call_error` is off.
    #[error("Request was unsuccessful {attempts} time(s)")]
    Unsuccessful {
        /// Attempts made.
        attempts: u32,
    },
}

impl Error {
    /// The RPC error, if this is one.
    #[must_use]
    pub const fn rpc(&self) -> Option<&RpcError> {
        match self {
            Self::Rpc(e) => Some(e),
            _ => None,
        }
    }

    /// Whether the call failed because the client was disconnected on purpose (shutdown), as
    /// opposed to a network or server failure.
    #[must_use]
    pub const fn is_disconnected(&self) -> bool {
        matches!(self, Self::Closed(Closed::Disconnected) | Self::Dropped)
    }
}

impl From<InvokeError> for Error {
    fn from(e: InvokeError) -> Self {
        match e {
            InvokeError::Invocation(i) => i.into(),
            InvokeError::Closed(c) => Self::Closed(c),
            _ => Self::Dropped,
        }
    }
}

impl From<InvocationError> for Error {
    fn from(e: InvocationError) -> Self {
        match e {
            InvocationError::Rpc {
                code,
                message,
                caused_by,
            } => Self::Rpc(RpcError::new(code, message, caused_by)),
            InvocationError::BadMessage { code } => Self::BadMessage { code },
            InvocationError::TooBig { len } => Self::TooBig { len },
            InvocationError::Malformed(w) => Self::Decode(w.to_string()),
            _ => Self::Dropped,
        }
    }
}

impl From<DeserializeError> for Error {
    fn from(e: DeserializeError) -> Self {
        Self::Decode(e.to_string())
    }
}
