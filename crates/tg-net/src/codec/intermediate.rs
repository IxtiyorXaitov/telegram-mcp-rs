//! Intermediate transport (`len:u32 ‖ payload`) and its padded variant
//! (`len:u32 ‖ payload ‖ padding`, where `len` includes the 0..=15 padding bytes).

use bytes::{BufMut, BytesMut};

use super::{Decoded, padded_payload_len};
use crate::error::TransportError;
use crate::util::{le_i32, le_u32, usize_from};

/// Largest payload that keeps the length field a positive `i32` even with padding.
const MAX_PAYLOAD: usize = 0x7fff_fff0;

/// Frames shorter than the smallest MTProto envelope (20 bytes, a plain message with an empty
/// body) that still hold four bytes are status codes in the padded codec.
const MIN_ENVELOPE: usize = 20;

pub(super) fn check_len(payload_len: usize) -> Result<(), TransportError> {
    if payload_len > MAX_PAYLOAD {
        return Err(TransportError::FrameTooLarge {
            len: payload_len as u64,
            max: MAX_PAYLOAD,
        });
    }
    Ok(())
}

pub(super) fn encode(payload: &[u8], padding: &[u8], out: &mut BytesMut) {
    let total = payload.len().saturating_add(padding.len());
    // `check_len` keeps this well inside `u32`.
    let len = u32::try_from(total).unwrap_or(u32::MAX);
    out.reserve(total.saturating_add(4));
    out.put_u32_le(len);
    out.extend_from_slice(payload);
    out.extend_from_slice(padding);
}

pub(super) fn decode(
    max_len: usize,
    padded: bool,
    buf: &[u8],
) -> Result<Option<Decoded>, TransportError> {
    let Some(raw) = le_u32(buf, 0) else {
        return Ok(None);
    };
    if raw & 0x8000_0000 != 0 {
        // Negative length, or a quick ack, which is never requested.
        return Err(TransportError::BadLength(i64::from(raw.cast_signed())));
    }
    let len = usize_from(raw);
    let limit = if padded {
        max_len.saturating_add(15)
    } else {
        max_len
    };
    if len > limit {
        return Err(TransportError::FrameTooLarge {
            len: u64::from(raw),
            max: max_len,
        });
    }
    let Some(end) = len.checked_add(4) else {
        return Err(TransportError::BadLength(i64::from(raw)));
    };
    if buf.len() < end {
        return Ok(None);
    }
    let is_status = if padded {
        (4..MIN_ENVELOPE).contains(&len)
    } else {
        len == 4
    };
    if is_status {
        let code = le_i32(buf, 4).unwrap_or_default();
        return Ok(Some(Decoded::Status {
            consumed: end,
            code,
        }));
    }
    let payload_len = if padded {
        padded_payload_len(buf.get(4..end).unwrap_or_default())
    } else {
        len
    };
    Ok(Some(Decoded::Payload {
        consumed: end,
        range: 4..payload_len.saturating_add(4),
    }))
}
