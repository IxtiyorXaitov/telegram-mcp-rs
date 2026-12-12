//! Constructor ids and minimal readers/writers for the service messages the session handles.
//!
//! Request and response bodies are opaque bytes at this layer; only the envelope and the MTProto
//! service constructors are parsed here.

use thiserror::Error;

pub(crate) const MSG_CONTAINER: u32 = 0x73f1_f8dc;
pub(crate) const RPC_RESULT: u32 = 0xf35c_6d01;
pub(crate) const RPC_ERROR: u32 = 0x2144_ca19;
pub(crate) const GZIP_PACKED: u32 = 0x3072_cfa1;
pub(crate) const MSGS_ACK: u32 = 0x62d6_b459;
pub(crate) const BAD_MSG_NOTIFICATION: u32 = 0xa7ef_f811;
pub(crate) const BAD_SERVER_SALT: u32 = 0xedab_447b;
pub(crate) const MSGS_STATE_REQ: u32 = 0xda69_fb52;
pub(crate) const MSGS_STATE_INFO: u32 = 0x04de_b57d;
pub(crate) const MSGS_ALL_INFO: u32 = 0x8cc0_d131;
pub(crate) const MSG_DETAILED_INFO: u32 = 0x276d_3ec6;
pub(crate) const MSG_NEW_DETAILED_INFO: u32 = 0x809d_b6df;
pub(crate) const MSG_RESEND_REQ: u32 = 0x7d86_1a08;
pub(crate) const NEW_SESSION_CREATED: u32 = 0x9ec2_0908;
pub(crate) const FUTURE_SALTS: u32 = 0xae50_0895;
pub(crate) const PONG: u32 = 0x3477_73c5;
pub(crate) const PING_DELAY_DISCONNECT: u32 = 0xf342_7b8c;
pub(crate) const GET_FUTURE_SALTS: u32 = 0xb921_bd04;
pub(crate) const DESTROY_SESSION: u32 = 0xe751_2126;
pub(crate) const DESTROY_SESSION_OK: u32 = 0xe220_45fc;
pub(crate) const DESTROY_SESSION_NONE: u32 = 0x62d3_50c9;
pub(crate) const DESTROY_AUTH_KEY_OK: u32 = 0xf660_e1d4;
pub(crate) const DESTROY_AUTH_KEY_NONE: u32 = 0x0a9f_2259;
pub(crate) const DESTROY_AUTH_KEY_FAIL: u32 = 0xea10_9b13;
pub(crate) const DESTROY_AUTH_KEY: u32 = 0xd143_5160;
pub(crate) const RPC_ANSWER_UNKNOWN: u32 = 0x5e2a_d36e;
pub(crate) const RPC_ANSWER_DROPPED_RUNNING: u32 = 0xcd78_e586;
pub(crate) const RPC_ANSWER_DROPPED: u32 = 0xa43a_d8b7;
pub(crate) const HTTP_WAIT: u32 = 0x9299_359f;
pub(crate) const MSG_COPY: u32 = 0xe060_46b2;
pub(crate) const VECTOR: u32 = 0x1cb5_c415;
pub(crate) const INVOKE_AFTER_MSG: u32 = 0xcb9f_372d;
pub(crate) const AUTH_LOG_OUT: u32 = 0x3e72_ba19;
pub(crate) const AUTH_LOGGED_OUT: u32 = 0xc3a2_835f;

/// Constructors of the `Updates` type: pushed by the server outside any `rpc_result`.
pub(crate) const UPDATES_FAMILY: [u32; 7] = [
    0xe317_af7e, // updatesTooLong
    0x313b_c7f8, // updateShortMessage
    0x4d6d_eea5, // updateShortChatMessage
    0x78d4_dec1, // updateShort
    0x725b_04c3, // updatesCombined
    0x74ae_4240, // updates
    0x9015_e101, // updateShortSentMessage
];

/// Malformed service data from the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("malformed {what}")]
pub struct WireError {
    pub(crate) what: &'static str,
}

const fn bad(what: &'static str) -> WireError {
    WireError { what }
}

/// Bounds-checked little-endian reader.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(buf: &'a [u8], what: &'static str) -> Self {
        Self { buf, what }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let (head, rest) = self.buf.split_at_checked(n).ok_or(bad(self.what))?;
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(crate) fn u32(&mut self) -> Result<u32, WireError> {
        self.array().map(u32::from_le_bytes)
    }

    pub(crate) fn i32(&mut self) -> Result<i32, WireError> {
        self.array().map(i32::from_le_bytes)
    }

    pub(crate) fn i64(&mut self) -> Result<i64, WireError> {
        self.array().map(i64::from_le_bytes)
    }

    pub(crate) fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.buf)
    }

    /// TL `bytes`/`string`.
    pub(crate) fn tl_bytes(&mut self) -> Result<&'a [u8], WireError> {
        let first = *self.take(1)?.first().ok_or(bad(self.what))?;
        let (len, header) = if first == 254 {
            let b = self.take(3)?;
            let len = b
                .iter()
                .rev()
                .fold(0usize, |acc, &x| (acc << 8) | usize::from(x));
            (len, 4usize)
        } else {
            (usize::from(first), 1usize)
        };
        let data = self.take(len)?;
        let pad = header.wrapping_add(len).wrapping_neg() & 3;
        self.take(pad)?;
        Ok(data)
    }

    /// Boxed `Vector<long>`, capped at `max` elements.
    pub(crate) fn long_vector(&mut self, max: usize) -> Result<Vec<i64>, WireError> {
        if self.u32()? != VECTOR {
            return Err(bad(self.what));
        }
        let n = usize::try_from(self.i32()?).map_err(|_| bad(self.what))?;
        if n > max || n.saturating_mul(8) > self.buf.len() {
            return Err(bad(self.what));
        }
        (0..n).map(|_| self.i64()).collect()
    }
}

pub(crate) fn peek_u32(buf: &[u8]) -> Option<u32> {
    let b: [u8; 4] = buf.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

pub(crate) fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_tl_bytes(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    let header = if len <= 253 {
        out.push(u8::try_from(len).unwrap_or(0));
        1usize
    } else {
        out.push(254);
        out.extend_from_slice(&u32::try_from(len).unwrap_or(0).to_le_bytes()[..3]);
        4usize
    };
    out.extend_from_slice(data);
    let pad = header.wrapping_add(len).wrapping_neg() & 3;
    out.extend(std::iter::repeat_n(0u8, pad));
}

/// `ctor msg_ids:Vector<long>`.
pub(crate) fn long_vector_message(ctor: u32, ids: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ids.len().saturating_mul(8).saturating_add(12));
    put_u32(&mut out, ctor);
    put_u32(&mut out, VECTOR);
    put_i32(&mut out, i32::try_from(ids.len()).unwrap_or(i32::MAX));
    for id in ids {
        put_i64(&mut out, *id);
    }
    out
}

/// One inner message of a `msg_container`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InnerMessage<'a> {
    pub(crate) msg_id: i64,
    pub(crate) seq_no: i32,
    pub(crate) body: &'a [u8],
}

/// Parses `msg_container` contents (after the constructor id).
pub(crate) fn parse_container(buf: &[u8]) -> Result<Vec<InnerMessage<'_>>, WireError> {
    let mut r = Reader::new(buf, "msg_container");
    let n = usize::try_from(r.i32()?).map_err(|_| bad("msg_container"))?;
    if n > 1024 {
        return Err(bad("msg_container"));
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let msg_id = r.i64()?;
        let seq_no = r.i32()?;
        let len = usize::try_from(r.i32()?).map_err(|_| bad("msg_container"))?;
        if len % 4 != 0 {
            return Err(bad("msg_container"));
        }
        let body = r.take(len)?;
        out.push(InnerMessage {
            msg_id,
            seq_no,
            body,
        });
    }
    Ok(out)
}

/// Decompresses `gzip_packed` data, refusing to produce more than `limit` bytes.
pub(crate) fn gunzip(data: &[u8], limit: usize) -> Result<Vec<u8>, WireError> {
    use std::io::Read as _;
    let mut out = Vec::new();
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    flate2::read::GzDecoder::new(data)
        .take(cap)
        .read_to_end(&mut out)
        .map_err(|_| bad("gzip_packed"))?;
    if out.len() > limit {
        return Err(bad("gzip_packed (too large)"));
    }
    Ok(out)
}

/// `gzip_packed` wrapping of `data` if that is smaller.
pub(crate) fn gzip_if_smaller(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).ok()?;
    let packed = enc.finish().ok()?;
    let mut out = Vec::with_capacity(packed.len().saturating_add(8));
    put_u32(&mut out, GZIP_PACKED);
    put_tl_bytes(&mut out, &packed);
    (out.len() < data.len()).then_some(out)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
)]
mod tests {
    use super::*;

    #[test]
    fn tl_bytes_roundtrip() {
        for len in [0usize, 1, 3, 4, 253, 254, 255, 1000] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut buf = Vec::new();
            put_tl_bytes(&mut buf, &data);
            assert_eq!(buf.len() % 4, 0);
            let mut r = Reader::new(&buf, "t");
            assert_eq!(r.tl_bytes().unwrap(), &data[..]);
            assert_eq!(r.rest(), &[] as &[u8]);
        }
    }

    #[test]
    fn gzip_roundtrip_and_limit() {
        let data = vec![7u8; 4096];
        let packed = gzip_if_smaller(&data).unwrap();
        let mut r = Reader::new(&packed, "t");
        assert_eq!(r.u32().unwrap(), GZIP_PACKED);
        let inner = r.tl_bytes().unwrap();
        assert_eq!(gunzip(inner, 4096).unwrap(), data);
        assert!(gunzip(inner, 4095).is_err());
        assert!(gzip_if_smaller(&[1, 2, 3, 4]).is_none());
    }

    #[test]
    fn container_rejects_truncation() {
        let mut buf = Vec::new();
        put_i32(&mut buf, 1);
        put_i64(&mut buf, 5);
        put_i32(&mut buf, 1);
        put_i32(&mut buf, 8);
        buf.extend_from_slice(&[0; 4]);
        assert!(parse_container(&buf).is_err());
        buf.extend_from_slice(&[0; 4]);
        assert_eq!(parse_container(&buf).unwrap().len(), 1);
    }
}
