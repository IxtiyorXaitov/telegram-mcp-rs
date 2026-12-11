//! Full transport: `len:u32 ‖ seq:u32 ‖ payload ‖ crc32:u32`, all little-endian.
//!
//! `len` counts the whole frame (payload + 12). `seq` is a per-direction counter starting at 0.
//! The CRC32 (IEEE) covers everything before it.

use bytes::{BufMut, BytesMut};

use super::Decoded;
use crate::error::TransportError;
use crate::util::{le_i32, le_u32, usize_from};

/// Header (len + seq) plus trailer (crc).
const OVERHEAD: usize = 12;

pub(super) fn check_len(payload_len: usize) -> Result<(), TransportError> {
    let max = usize_from(i32::MAX.unsigned_abs()).saturating_sub(OVERHEAD);
    if payload_len > max {
        return Err(TransportError::FrameTooLarge {
            len: payload_len as u64,
            max,
        });
    }
    Ok(())
}

pub(super) fn encode(seq: u32, payload: &[u8], out: &mut BytesMut) {
    // `check_len` guarantees this fits.
    let len = u32::try_from(payload.len().saturating_add(OVERHEAD)).unwrap_or(u32::MAX);
    let start = out.len();
    out.reserve(payload.len().saturating_add(OVERHEAD));
    out.put_u32_le(len);
    out.put_u32_le(seq);
    out.extend_from_slice(payload);
    let crc = crc32fast::hash(out.get(start..).unwrap_or_default());
    out.put_u32_le(crc);
}

pub(super) fn decode(
    recv_seq: &mut u32,
    max_len: usize,
    buf: &[u8],
) -> Result<Option<Decoded>, TransportError> {
    let Some(len) = le_i32(buf, 0) else {
        return Ok(None);
    };
    if len < 0 {
        // Servers have been seen sending the code as len, as seq and as a 4-byte body.
        let Some(seq) = le_i32(buf, 4) else {
            return Ok(None);
        };
        if seq >= 0 {
            return Ok(Some(Decoded::Status {
                consumed: 4,
                code: len,
            }));
        }
        let Some(body) = le_i32(buf, 8) else {
            return Ok(None);
        };
        let code = if body < 0 { body } else { len };
        return Ok(Some(Decoded::Status { consumed: 12, code }));
    }
    let len = usize_from(len.unsigned_abs());
    let Some(payload_len) = len.checked_sub(OVERHEAD) else {
        return Err(TransportError::BadLength(
            i64::try_from(len).unwrap_or(i64::MAX),
        ));
    };
    if payload_len > max_len {
        return Err(TransportError::FrameTooLarge {
            len: payload_len as u64,
            max: max_len,
        });
    }
    if buf.len() < len {
        return Ok(None);
    }
    let seq = le_u32(buf, 4).unwrap_or_default();
    if seq != *recv_seq {
        return Err(TransportError::BadSeq {
            expected: *recv_seq,
            got: seq,
        });
    }
    let crc_at = len.saturating_sub(4);
    let got = le_u32(buf, crc_at).unwrap_or_default();
    let expected = crc32fast::hash(buf.get(..crc_at).unwrap_or_default());
    if got != expected {
        return Err(TransportError::BadCrc { expected, got });
    }
    *recv_seq = recv_seq.wrapping_add(1);
    Ok(Some(Decoded::Payload {
        consumed: len,
        range: 8..crc_at,
    }))
}
