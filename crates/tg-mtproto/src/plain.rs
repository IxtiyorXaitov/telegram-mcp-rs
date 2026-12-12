//! Plain (unencrypted) MTProto messages.
//!
//! Only the auth-key handshake uses them. Layout (`/mtproto/description#unencrypted-message`):
//!
//! ```text
//! auth_key_id:long = 0 | msg_id:long | message_data_length:int | message_data
//! ```
//!
//! Incoming checks: at least 20 bytes, `auth_key_id == 0`,
//! `msg_id > 0` with `msg_id % 4 == 1`, a non-negative length that fits in the payload. The server
//! `msg_id` is deliberately not compared with the local clock: before the handshake completes we
//! do not know the time offset yet. Bytes after `message_data` are ignored (padded transports
//! may append them).

use core::time::Duration;

use thiserror::Error;

/// Size of the plain header (`auth_key_id`, `msg_id`, `message_data_length`).
pub const HEADER_LEN: usize = 20;

/// Errors while packing or unpacking a plain message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PlainError {
    /// The transport delivered a 4-byte negative status instead of a message (`-404`: auth key
    /// unknown, `-429`: flood, `-444`: bad DC).
    #[error("transport error status {0}")]
    TransportStatus(i32),
    /// Payload shorter than the 20-byte header.
    #[error("plain message too short: {len} bytes")]
    TooShort {
        /// Payload length.
        len: usize,
    },
    /// `auth_key_id` is not zero, so this is not a plain message.
    #[error("plain message has non-zero auth_key_id {0:#x}")]
    NonZeroAuthKeyId(i64),
    /// Server `msg_id` is not positive or not `1 mod 4`.
    #[error("invalid server msg_id {0}")]
    BadMsgId(i64),
    /// `message_data_length` is negative.
    #[error("negative message length {0}")]
    NegativeLength(i32),
    /// `message_data_length` runs past the end of the payload.
    #[error("message length {len} exceeds the {available} bytes available")]
    TooLong {
        /// Declared length.
        len: usize,
        /// Bytes after the header.
        available: usize,
    },
    /// Outgoing `msg_id` must be non-negative and divisible by 4.
    #[error("outgoing msg_id {0} is not a non-negative multiple of 4")]
    BadOutgoingMsgId(i64),
    /// Outgoing body does not fit the 32-bit length field.
    #[error("message body of {0} bytes is too large")]
    BodyTooLarge(usize),
}

/// A parsed incoming plain message, borrowing the body from the payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlainMessage<'a> {
    /// Server message id (positive, `1 mod 4`).
    pub msg_id: i64,
    /// `message_data`, exactly `message_data_length` bytes.
    pub body: &'a [u8],
}

/// Appends a plain message carrying `body` to `buf`.
///
/// # Errors
/// [`PlainError::BadOutgoingMsgId`] unless `msg_id` is a non-negative multiple of 4 (zero is
/// accepted by the server), [`PlainError::BodyTooLarge`] if the body
/// length does not fit in an `int`. Nothing is written on error.
pub fn pack_into(buf: &mut Vec<u8>, msg_id: i64, body: &[u8]) -> Result<(), PlainError> {
    if msg_id < 0 || msg_id & 3 != 0 {
        return Err(PlainError::BadOutgoingMsgId(msg_id));
    }
    let len = i32::try_from(body.len()).map_err(|_| PlainError::BodyTooLarge(body.len()))?;
    buf.reserve(HEADER_LEN.saturating_add(body.len()));
    buf.extend_from_slice(&0_i64.to_le_bytes());
    buf.extend_from_slice(&msg_id.to_le_bytes());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(body);
    Ok(())
}

/// Builds a plain message carrying `body`.
///
/// # Errors
/// See [`pack_into`].
pub fn pack(msg_id: i64, body: &[u8]) -> Result<Vec<u8>, PlainError> {
    let mut buf = Vec::with_capacity(HEADER_LEN.saturating_add(body.len()));
    pack_into(&mut buf, msg_id, body)?;
    Ok(buf)
}

/// Parses an incoming plain message.
///
/// # Errors
/// Every check listed in the module docs maps to its own [`PlainError`] variant. A 4-byte
/// payload holding a negative `int` is reported as [`PlainError::TransportStatus`].
pub fn unpack(payload: &[u8]) -> Result<PlainMessage<'_>, PlainError> {
    if let Ok(status) = <[u8; 4]>::try_from(payload) {
        let code = i32::from_le_bytes(status);
        if code < 0 {
            return Err(PlainError::TransportStatus(code));
        }
    }
    let too_short = PlainError::TooShort { len: payload.len() };
    let (auth_key_id, rest) = payload.split_first_chunk::<8>().ok_or(too_short)?;
    let (msg_id, rest) = rest.split_first_chunk::<8>().ok_or(too_short)?;
    let (len, rest) = rest.split_first_chunk::<4>().ok_or(too_short)?;

    let auth_key_id = i64::from_le_bytes(*auth_key_id);
    if auth_key_id != 0 {
        return Err(PlainError::NonZeroAuthKeyId(auth_key_id));
    }
    let msg_id = i64::from_le_bytes(*msg_id);
    if msg_id <= 0 || msg_id & 3 != 1 {
        return Err(PlainError::BadMsgId(msg_id));
    }
    let len = i32::from_le_bytes(*len);
    let len = usize::try_from(len).map_err(|_| PlainError::NegativeLength(len))?;
    let body = rest.get(..len).ok_or(PlainError::TooLong {
        len,
        available: rest.len(),
    })?;
    Ok(PlainMessage { msg_id, body })
}

/// Generates client `msg_id`s for plain messages from caller-supplied time.
///
/// `msg_id = (unix_secs << 32) | (nanos << 2)`: divisible by 4 and strictly increasing even if
/// the clock stalls or goes backwards (the previous id plus 4 is used then).
#[derive(Debug, Clone, Default)]
pub struct MsgIdGenerator {
    last: i64,
}

impl MsgIdGenerator {
    /// A generator that has not issued any id yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: 0 }
    }

    /// The next id for the given time since the Unix epoch (already corrected by any known
    /// server time offset). Seconds past `i32::MAX` are clamped so the id stays positive.
    pub fn next(&mut self, since_epoch: Duration) -> i64 {
        let secs = i64::try_from(since_epoch.as_secs())
            .unwrap_or(i64::MAX)
            .min(i64::from(i32::MAX));
        // subsec_nanos < 10^9 < 2^30, so `nanos << 2` stays below 2^32.
        let nanos = i64::from(since_epoch.subsec_nanos());
        let candidate = secs.wrapping_shl(32) | nanos.wrapping_shl(2);
        let id = if candidate > self.last {
            candidate
        } else {
            self.last.checked_add(4).unwrap_or(self.last)
        };
        self.last = id;
        id
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn message(auth_key_id: i64, msg_id: i64, len: i32, body: &[u8]) -> Vec<u8> {
        let mut v = auth_key_id.to_le_bytes().to_vec();
        v.extend_from_slice(&msg_id.to_le_bytes());
        v.extend_from_slice(&len.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn pack_layout() {
        let out = pack(0x5e0b_8000_0000_0004, &[1, 2, 3, 4]).unwrap();
        assert_eq!(out.len(), HEADER_LEN + 4);
        assert_eq!(&out[..8], &[0; 8]);
        assert_eq!(&out[8..16], &0x5e0b_8000_0000_0004_i64.to_le_bytes());
        assert_eq!(&out[16..20], &4_i32.to_le_bytes());
        assert_eq!(&out[20..], &[1, 2, 3, 4]);
        // msg_id = 0 is allowed.
        assert_eq!(pack(0, &[]).unwrap(), vec![0; 20]);
    }

    #[test]
    fn pack_rejects_bad_msg_id() {
        for id in [-4, 1, 2, 3, 5, 6] {
            assert_eq!(pack(id, &[]), Err(PlainError::BadOutgoingMsgId(id)));
        }
        let mut buf = vec![9];
        assert!(pack_into(&mut buf, 3, &[1]).is_err());
        assert_eq!(buf, vec![9]);
    }

    #[test]
    fn unpack_ok_and_trailing_bytes() {
        let msg = message(0, 0x6000_0000_0000_0001, 4, &[7, 7, 7, 7, 0xaa, 0xbb]);
        let parsed = unpack(&msg).unwrap();
        assert_eq!(parsed.msg_id, 0x6000_0000_0000_0001);
        assert_eq!(parsed.body, &[7, 7, 7, 7]);
        let empty = message(0, 5, 0, &[]);
        assert_eq!(unpack(&empty).unwrap().body, &[] as &[u8]);
    }

    #[test]
    fn unpack_roundtrip_with_server_id() {
        // A client id becomes valid for unpack once it has the server parity bit.
        let mut msg = pack(8, b"body").unwrap();
        msg[8] |= 1;
        assert_eq!(unpack(&msg).unwrap().body, b"body");
    }

    #[test]
    fn unpack_checks() {
        assert_eq!(
            unpack(&(-404_i32).to_le_bytes()),
            Err(PlainError::TransportStatus(-404))
        );
        assert_eq!(
            unpack(&(-429_i32).to_le_bytes()),
            Err(PlainError::TransportStatus(-429))
        );
        assert_eq!(
            unpack(&4_i32.to_le_bytes()),
            Err(PlainError::TooShort { len: 4 })
        );
        assert_eq!(unpack(&[]), Err(PlainError::TooShort { len: 0 }));
        assert_eq!(unpack(&[0; 19]), Err(PlainError::TooShort { len: 19 }));
        assert_eq!(
            unpack(&message(1, 5, 0, &[])),
            Err(PlainError::NonZeroAuthKeyId(1))
        );
        for id in [0, -3, 4, 6, 7, i64::MIN + 1] {
            assert_eq!(
                unpack(&message(0, id, 0, &[])),
                Err(PlainError::BadMsgId(id))
            );
        }
        assert_eq!(
            unpack(&message(0, 5, -1, &[])),
            Err(PlainError::NegativeLength(-1))
        );
        assert_eq!(
            unpack(&message(0, 5, 5, &[1, 2, 3, 4])),
            Err(PlainError::TooLong {
                len: 5,
                available: 4
            })
        );
        assert_eq!(
            unpack(&message(0, 5, i32::MAX, &[])),
            Err(PlainError::TooLong {
                len: usize::try_from(i32::MAX).unwrap(),
                available: 0
            })
        );
    }

    #[test]
    fn msg_ids_from_time() {
        let mut ids = MsgIdGenerator::new();
        let t = Duration::new(1_693_436_740, 123_456_789);
        let id = ids.next(t);
        assert_eq!(id >> 32, 1_693_436_740);
        assert_eq!(id & 0xffff_ffff, 123_456_789 << 2);
        assert_eq!(id & 3, 0);
        // Same time and a clock going backwards still produce increasing ids.
        let id2 = ids.next(t);
        assert_eq!(id2, id + 4);
        let id3 = ids.next(Duration::from_secs(1));
        assert_eq!(id3, id2 + 4);
        let id4 = ids.next(t + Duration::from_secs(1));
        assert_eq!(id4 >> 32, 1_693_436_741);
        assert!(pack(id4, &[]).is_ok());
    }

    #[test]
    fn msg_id_clamps_far_future() {
        let mut ids = MsgIdGenerator::new();
        let id = ids.next(Duration::new(u64::MAX, 999_999_999));
        assert!(id > 0);
        assert_eq!(id >> 32, i64::from(i32::MAX));
        assert_eq!(id & 3, 0);
        // The generator saturates instead of overflowing.
        let mut ids = MsgIdGenerator { last: i64::MAX - 3 };
        assert_eq!(ids.next(Duration::ZERO), i64::MAX - 3);
    }
}
