//! Errors of the flood gate.

use std::fmt;

use crate::strconv::format_fixed;

/// Invalid limiter, gate or reservation parameters.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FloodgateError {
    /// The burst window is zero, negative or not finite.
    #[error(
        "window_sec must be finite and > 0: a non-positive window prunes every entry \
         instantly, a NaN one never defers — either way the limiter silently disables"
    )]
    InvalidWindow,
    /// Only one of the two sustained-tier fields was given.
    #[error("sustained_max_calls and sustained_window_sec must be set together")]
    SustainedPairIncomplete,
    /// The sustained window is not finite.
    #[error("sustained_window_sec must be finite")]
    SustainedWindowNotFinite,
    /// The sustained window is narrower than the burst window.
    #[error(
        "sustained_window_sec must be >= window_sec: the sustained window cannot be \
         narrower than the burst window"
    )]
    SustainedWindowTooNarrow,
    /// A reservation asked for zero slots.
    #[error("slots must be at least 1")]
    SlotsBelowOne,
    /// A reservation asked for more slots than the burst window holds.
    #[error("slots cannot exceed max_calls")]
    SlotsAboveMax,
    /// A reservation asked for more slots than the sustained window holds.
    #[error("slots cannot exceed sustained_max_calls")]
    SlotsAboveSustainedMax,
    /// `flood_backoff_cap` below 1.
    #[error(
        "flood_backoff_cap must be >= 1.0: a smaller cap silently disables the backoff \
         instead of tightening it"
    )]
    InvalidBackoffCap,
    /// `flood_decay_sec` below 1.
    #[error("flood_decay_sec must be >= 1.0")]
    InvalidDecay,
    /// A per-peer spec has a degenerate window.
    #[error("peer spec '{key}': window_sec must be finite and > 0")]
    InvalidPeerWindow {
        /// The `<category>:<kind>` key of the spec.
        key: String,
    },
}

/// Which mechanism refused a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitKind {
    /// A category window of the gate.
    Gate,
    /// A per-peer bucket of the gate (category `send_peer`).
    Peer {
        /// The peer key, for example `user:42`.
        peer: String,
    },
    /// The circuit breaker suspended the operation (the category is the operation name).
    Suspended {
        /// The suspended operation.
        operation: String,
    },
}

/// An operation deferred before any Telegram call was made.
///
/// One type covers the gate deferral, the per-peer deferral and the breaker suspension, so
/// every handler of a rate-limit deferral handles all three.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimited {
    /// The account the call was charged to.
    pub key: String,
    /// Category, `send_peer` for a peer bucket, or the operation for a suspension.
    pub category: String,
    /// Seconds until a retry can succeed.
    pub retry_after_sec: f64,
    /// Which mechanism refused the call.
    pub kind: RateLimitKind,
}

impl RateLimited {
    /// A category deferral.
    #[must_use]
    pub fn gate(key: &str, category: &str, retry_after_sec: f64) -> Self {
        Self {
            key: key.to_owned(),
            category: category.to_owned(),
            retry_after_sec,
            kind: RateLimitKind::Gate,
        }
    }

    /// A per-peer deferral.
    #[must_use]
    pub fn peer(key: &str, peer: &str, retry_after_sec: f64) -> Self {
        Self {
            key: key.to_owned(),
            category: "send_peer".to_owned(),
            retry_after_sec,
            kind: RateLimitKind::Peer {
                peer: peer.to_owned(),
            },
        }
    }

    /// A breaker suspension of `operation` for `key`.
    #[must_use]
    pub fn suspended(operation: &str, key: &str, retry_after_sec: f64) -> Self {
        Self {
            key: key.to_owned(),
            category: operation.to_owned(),
            retry_after_sec,
            kind: RateLimitKind::Suspended {
                operation: operation.to_owned(),
            },
        }
    }

    /// True for a breaker suspension.
    #[must_use]
    pub fn is_suspension(&self) -> bool {
        matches!(self.kind, RateLimitKind::Suspended { .. })
    }
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Telegram {} rate-limited for {}; retry in {}s",
            self.category,
            self.key,
            format_fixed(self.retry_after_sec, 1)
        )
    }
}

impl std::error::Error for RateLimited {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_match_reference() {
        let e = RateLimited::gate("+7", "history", 12.25);
        assert_eq!(
            e.to_string(),
            "Telegram history rate-limited for +7; retry in 12.2s"
        );
        assert!(!e.is_suspension());
        let p = RateLimited::peer("+7", "user:42", 3.5);
        assert_eq!(p.category, "send_peer");
        assert_eq!(
            p.kind,
            RateLimitKind::Peer {
                peer: "user:42".into()
            }
        );
        let s = RateLimited::suspended("op", "+1", 42.0);
        assert!(s.is_suspension());
        assert_eq!(s.category, "op");
        assert_eq!(
            s.to_string(),
            "Telegram op rate-limited for +1; retry in 42.0s"
        );
        assert_eq!(
            FloodgateError::InvalidPeerWindow {
                key: "send:user".into()
            }
            .to_string(),
            "peer spec 'send:user': window_sec must be finite and > 0"
        );
    }
}
