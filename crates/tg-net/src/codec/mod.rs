//! Sans-IO transport framings: full, abridged, intermediate and padded intermediate.
//!
//! [`FrameEncoder`] appends wire bytes for one payload to a buffer. [`FrameDecoder`] looks at a
//! receive buffer and either reports a complete frame, asks for more bytes (`Ok(None)`), or fails
//! with a [`TransportError`]. Decoders never panic, never allocate for incomplete input, and
//! refuse frames larger than the configured limit before buffering them.
//!
//! A frame whose payload is exactly a 4-byte integer is how the server reports transport level
//! errors (`-404` unknown auth key, `-429` transport flood, `-444` invalid DC). Those are
//! returned as [`Frame::Status`] instead of a payload.

mod abridged;
mod full;
mod intermediate;

use core::ops::Range;

use bytes::{Buf, Bytes, BytesMut};

use crate::error::TransportError;
use crate::util::le_i32;

/// Default upper bound for a single incoming payload (16 MiB).
pub const DEFAULT_MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Well-known transport status codes.
pub mod status {
    /// The auth key is unknown to the server (`-404`). The key must be discarded.
    pub const AUTH_KEY_NOT_FOUND: i32 = -404;
    /// Too many connections or requests from this IP (`-429`).
    pub const TRANSPORT_FLOOD: i32 = -429;
    /// The DC id in the obfuscated header is invalid (`-444`).
    pub const INVALID_DC: i32 = -444;
}

/// MTProto TCP framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportKind {
    /// `len ‖ seq ‖ payload ‖ crc32`. Cannot be obfuscated.
    Full,
    /// One byte (or `7f` + 3 bytes) of length in 4-byte words, then the payload.
    Abridged,
    /// 4-byte little-endian length, then the payload.
    Intermediate,
    /// Intermediate with 0..=15 random padding bytes after each payload (required by `dd` and
    /// `ee` MTProxy secrets).
    PaddedIntermediate,
}

impl TransportKind {
    /// Bytes sent once before the first frame when the stream is not obfuscated.
    #[must_use]
    pub const fn init_tag(self) -> &'static [u8] {
        match self {
            Self::Full => &[],
            Self::Abridged => &[0xef],
            Self::Intermediate => &[0xee; 4],
            Self::PaddedIntermediate => &[0xdd; 4],
        }
    }

    /// Protocol tag stored in bytes 56..60 of the obfuscated2 header, or `None` for the full
    /// transport, which cannot be obfuscated.
    #[must_use]
    pub const fn obfuscation_tag(self) -> Option<[u8; 4]> {
        match self {
            Self::Full => None,
            Self::Abridged => Some([0xef; 4]),
            Self::Intermediate => Some([0xee; 4]),
            Self::PaddedIntermediate => Some([0xdd; 4]),
        }
    }

    /// Maps an obfuscation tag back to its codec.
    #[must_use]
    pub fn from_obfuscation_tag(tag: [u8; 4]) -> Option<Self> {
        match tag {
            [0xef, 0xef, 0xef, 0xef] => Some(Self::Abridged),
            [0xee, 0xee, 0xee, 0xee] => Some(Self::Intermediate),
            [0xdd, 0xdd, 0xdd, 0xdd] => Some(Self::PaddedIntermediate),
            _ => None,
        }
    }
}

/// One decoded unit from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A payload (an MTProto envelope).
    Payload(Bytes),
    /// A transport status code, usually negative (see [`status`]).
    Status(i32),
}

/// Result of [`FrameDecoder::decode`] over a borrowed buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    /// A complete payload frame.
    Payload {
        /// Bytes to drop from the front of the buffer.
        consumed: usize,
        /// Location of the payload inside the buffer.
        range: Range<usize>,
    },
    /// A transport status code.
    Status {
        /// Bytes to drop from the front of the buffer.
        consumed: usize,
        /// The status code.
        code: i32,
    },
}

/// Outgoing half of a codec.
#[derive(Debug, Clone)]
pub struct FrameEncoder {
    kind: TransportKind,
    tag_pending: bool,
    send_seq: u32,
}

impl FrameEncoder {
    /// Creates an encoder. With `obfuscated == true` the init tag is not emitted, because the
    /// obfuscated2 header carries the protocol tag instead.
    #[must_use]
    pub fn new(kind: TransportKind, obfuscated: bool) -> Self {
        Self {
            kind,
            tag_pending: !obfuscated && !kind.init_tag().is_empty(),
            send_seq: 0,
        }
    }

    /// The codec this encoder writes.
    #[must_use]
    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    /// Appends the wire form of `payload` (plus the init tag before the first frame) to `out`.
    ///
    /// `fill_random` is only called by the padded intermediate codec, to choose and fill the
    /// padding.
    ///
    /// # Errors
    /// [`TransportError::UnalignedPayload`] if `payload.len()` is not a multiple of 4, and
    /// [`TransportError::FrameTooLarge`] if the payload cannot be described by the length field.
    pub fn encode(
        &mut self,
        payload: &[u8],
        out: &mut BytesMut,
        fill_random: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), TransportError> {
        if !payload.len().is_multiple_of(4) {
            return Err(TransportError::UnalignedPayload(payload.len()));
        }
        // Validate before writing anything so a failed call leaves `out` untouched.
        match self.kind {
            TransportKind::Full => full::check_len(payload.len())?,
            TransportKind::Abridged => abridged::check_len(payload.len())?,
            TransportKind::Intermediate | TransportKind::PaddedIntermediate => {
                intermediate::check_len(payload.len())?;
            }
        }
        if self.tag_pending {
            out.extend_from_slice(self.kind.init_tag());
            self.tag_pending = false;
        }
        match self.kind {
            TransportKind::Full => {
                full::encode(self.send_seq, payload, out);
                self.send_seq = self.send_seq.wrapping_add(1);
            }
            TransportKind::Abridged => abridged::encode(payload, out),
            TransportKind::Intermediate => intermediate::encode(payload, &[], out),
            TransportKind::PaddedIntermediate => {
                let mut pad = [0u8; 16];
                let mut len_byte = [0u8; 1];
                fill_random(&mut len_byte);
                let pad_len = usize::from(len_byte[0] & 0x0f);
                let pad = pad.get_mut(..pad_len).unwrap_or_default();
                fill_random(pad);
                intermediate::encode(payload, pad, out);
            }
        }
        Ok(())
    }

    /// Forgets that the init tag was sent and resets the full transport counter. Use after
    /// reconnecting with the same encoder.
    pub fn reset(&mut self, obfuscated: bool) {
        *self = Self::new(self.kind, obfuscated);
    }
}

/// Incoming half of a codec.
#[derive(Debug, Clone)]
pub struct FrameDecoder {
    kind: TransportKind,
    recv_seq: u32,
    max_len: usize,
}

impl FrameDecoder {
    /// Creates a decoder that rejects payloads longer than `max_len` bytes.
    #[must_use]
    pub fn new(kind: TransportKind, max_len: usize) -> Self {
        Self {
            kind,
            recv_seq: 0,
            max_len,
        }
    }

    /// The codec this decoder reads.
    #[must_use]
    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    /// Looks for one complete frame at the start of `buf`.
    ///
    /// Returns `Ok(None)` when more bytes are needed. Internal state (the full transport receive
    /// counter) only advances when a frame is returned, so the caller must then drop
    /// `consumed` bytes before calling again.
    ///
    /// Padded intermediate payloads come back with the random padding already removed, using the
    /// MTProto envelope layout to find the real length (see [`padded_payload_len`]).
    ///
    /// # Errors
    /// Any [`TransportError`]; the stream is unusable afterwards.
    pub fn decode(&mut self, buf: &[u8]) -> Result<Option<Decoded>, TransportError> {
        match self.kind {
            TransportKind::Full => full::decode(&mut self.recv_seq, self.max_len, buf),
            TransportKind::Abridged => abridged::decode(self.max_len, buf),
            TransportKind::Intermediate => intermediate::decode(self.max_len, false, buf),
            TransportKind::PaddedIntermediate => intermediate::decode(self.max_len, true, buf),
        }
    }

    /// Like [`decode`](Self::decode), but consumes the frame from `buf` and returns the payload
    /// without copying it.
    ///
    /// # Errors
    /// Any [`TransportError`]; the stream is unusable afterwards.
    pub fn decode_buf(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>, TransportError> {
        let decoded = self.decode(buf)?;
        Ok(decoded.and_then(|d| match d {
            Decoded::Status { consumed, code } => {
                if consumed > buf.len() {
                    return None;
                }
                buf.advance(consumed);
                Some(Frame::Status(code))
            }
            Decoded::Payload { consumed, range } => {
                if consumed > buf.len() || range.end > consumed || range.start > range.end {
                    return None;
                }
                let mut frame = buf.split_to(consumed);
                frame.truncate(range.end);
                frame.advance(range.start);
                Some(Frame::Payload(frame.freeze()))
            }
        }))
    }

    /// Interprets bytes left over when the peer closed the connection.
    ///
    /// Some servers close right after writing a bare 4-byte error code without a complete frame
    /// around it. For the full and intermediate codecs a leftover buffer that starts with a
    /// negative 32-bit integer is reported as that status code.
    #[must_use]
    pub fn decode_eof(&self, buf: &[u8]) -> Option<i32> {
        match self.kind {
            TransportKind::Abridged => None,
            _ => le_i32(buf, 0).filter(|c| *c < 0),
        }
    }

    /// Resets the full transport receive counter.
    pub fn reset(&mut self) {
        self.recv_seq = 0;
    }
}

/// Length of the MTProto envelope inside a padded intermediate frame, i.e. the frame length
/// without the random padding.
///
/// Plain (unencrypted) messages carry their body length at offset 16, so their length is exactly
/// `20 + msg_len`. Encrypted messages are `auth_key_id(8) ‖ msg_key(16) ‖ ciphertext`, where the
/// ciphertext is a multiple of 16 bytes and the padding is shorter than 16 bytes, so the length
/// rounds down to `24 + 16k`. Anything that does not look like either is returned unchanged and
/// left for the MTProto layer to reject. The function is idempotent.
#[must_use]
pub fn padded_payload_len(frame: &[u8]) -> usize {
    let n = frame.len();
    match frame.get(..8) {
        Some(key_id) if key_id == [0u8; 8] => crate::util::le_u32(frame, 16)
            .map(crate::util::usize_from)
            .and_then(|msg_len| msg_len.checked_add(20))
            .filter(|len| *len <= n)
            .unwrap_or(n),
        Some(_) => match n.checked_sub(24) {
            Some(cipher) => cipher
                .checked_div(16)
                .and_then(|blocks| blocks.checked_mul(16))
                .and_then(|c| c.checked_add(24))
                .unwrap_or(n),
            None => n,
        },
        None => n,
    }
}

#[cfg(test)]
mod tests;
