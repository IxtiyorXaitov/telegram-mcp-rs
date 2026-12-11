//! Abridged transport: payload length in 4-byte words as one byte (`< 0x7f`) or as `7f` followed
//! by a 24-bit little-endian word count, then the payload.

use bytes::{BufMut, BytesMut};

use super::Decoded;
use crate::error::TransportError;
use crate::util::{array4, le_i32};

/// Largest payload a 24-bit word count can describe.
const MAX_PAYLOAD: usize = 0x00ff_ffff * 4;

pub(super) fn check_len(payload_len: usize) -> Result<(), TransportError> {
    if payload_len > MAX_PAYLOAD {
        return Err(TransportError::FrameTooLarge {
            len: payload_len as u64,
            max: MAX_PAYLOAD,
        });
    }
    Ok(())
}

pub(super) fn encode(payload: &[u8], out: &mut BytesMut) {
    let words = payload.len() / 4;
    out.reserve(payload.len().saturating_add(4));
    match u8::try_from(words) {
        Ok(w) if w < 0x7f => out.put_u8(w),
        _ => {
            // `check_len` keeps `words` within 24 bits.
            let w = u32::try_from(words).unwrap_or(0x00ff_ffff);
            out.put_u32_le((w << 8) | 0x7f);
        }
    }
    out.extend_from_slice(payload);
}

pub(super) fn decode(max_len: usize, buf: &[u8]) -> Result<Option<Decoded>, TransportError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    if first >= 0x80 {
        return Err(TransportError::BadHeader(first));
    }
    let (header_len, words) = if first < 0x7f {
        (1usize, usize::from(first))
    } else {
        let Some(h) = array4(buf, 0) else {
            return Ok(None);
        };
        let w = u32::from_le_bytes(h) >> 8;
        (4usize, crate::util::usize_from(w))
    };
    let Some(len) = words.checked_mul(4) else {
        return Err(TransportError::BadLength(i64::MAX));
    };
    if len > max_len {
        return Err(TransportError::FrameTooLarge {
            len: len as u64,
            max: max_len,
        });
    }
    let Some(end) = header_len.checked_add(len) else {
        return Err(TransportError::BadLength(i64::MAX));
    };
    if buf.len() < end {
        return Ok(None);
    }
    if len == 4 {
        let code = le_i32(buf, header_len).unwrap_or_default();
        return Ok(Some(Decoded::Status {
            consumed: end,
            code,
        }));
    }
    Ok(Some(Decoded::Payload {
        consumed: end,
        range: header_len..end,
    }))
}
