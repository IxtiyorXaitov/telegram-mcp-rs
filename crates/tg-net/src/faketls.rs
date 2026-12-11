//! Fake-TLS wrapping for `ee` MTProxy secrets (sans-IO).
//!
//! The client opens with a client hello that looks like a browser's TLS 1.3 hello for the
//! secret's domain. Its 32-byte `random` field is `HMAC-SHA256(key, hello with random zeroed)`
//! with the current unix time mixed into the last four bytes with XOR, which proves knowledge of the key
//! to the proxy. The proxy answers with server hello, change cipher spec and one application data
//! record; the server hello random must equal `HMAC-SHA256(key, client_random ‖ response with
//! that random zeroed)`. After that every byte in both directions travels inside TLS application
//! data records (`17 03 03 len`), and the first client record is preceded by a change cipher spec
//! record. The obfuscated2 stream runs inside the records.

use bytes::{Buf, BufMut, BytesMut};
use crypto_bigint::modular::{FixedMontyForm, FixedMontyParams};
use crypto_bigint::{Odd, U256};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::FakeTlsError;
use crate::util::be_u16;

/// Largest payload in one TLS record.
pub const MAX_RECORD_PAYLOAD: usize = 16 * 1024;

/// Size the client hello record is padded to, matching what browsers send.
pub const HELLO_TARGET_LEN: usize = 517;

/// Offset of the 32-byte random field in both hello records (5 bytes of record header, 4 bytes
/// of handshake header, 2 bytes of version).
pub const RANDOM_OFFSET: usize = 11;

const RANDOM_END: usize = RANDOM_OFFSET + 32;

/// change cipher spec record.
const CHANGE_CIPHER_SPEC: [u8; 6] = [0x14, 0x03, 0x03, 0x00, 0x01, 0x01];

/// Header prefix of an application data record.
const APP_DATA: [u8; 3] = [0x17, 0x03, 0x03];

/// Header prefix of a server hello record.
const SERVER_HANDSHAKE: [u8; 3] = [0x16, 0x03, 0x03];

/// Header prefix of the client hello record.
const CLIENT_HANDSHAKE: [u8; 3] = [0x16, 0x03, 0x01];

type HmacSha256 = Hmac<Sha256>;

/// A ready-to-send client hello.
#[derive(Debug, Clone)]
pub struct ClientHello {
    /// The full record, header included.
    pub bytes: Vec<u8>,
    /// The random field as sent (HMAC with the timestamp mixed in). Needed to verify the reply.
    pub client_random: [u8; 32],
}

/// Builds the client hello for `domain`, signed with `key`.
///
/// All randomness (session id, GREASE values, key share, extension order) comes from `fill`.
///
/// # Errors
/// [`FakeTlsError::Domain`] for an empty or oversized domain, [`FakeTlsError::KeyShare`] if
/// `fill` cannot produce a usable key share.
pub fn build_client_hello(
    key: &[u8; 16],
    domain: &str,
    unix_time: u32,
    fill: &mut dyn FnMut(&mut [u8]),
) -> Result<ClientHello, FakeTlsError> {
    if domain.is_empty() || domain.len() > crate::mtproxy::MAX_DOMAIN_LEN {
        return Err(FakeTlsError::Domain);
    }
    let grease = grease_values(fill);
    let mut w = Writer::default();

    w.put(&CLIENT_HANDSHAKE);
    w.open_u16();
    w.put(&[0x01]);
    let handshake_len_at = w.buf.len();
    w.put(&[0, 0, 0]);
    w.put(&[0x03, 0x03]);
    w.zeros(32); // random, filled in at the end
    w.put(&[0x20]);
    w.random(32, fill); // legacy session id
    w.put(&[0x00, 0x20]);
    w.put(&grease[0]);
    w.put(&[
        0x13, 0x01, 0x13, 0x02, 0x13, 0x03, 0xc0, 0x2b, 0xc0, 0x2f, 0xc0, 0x2c, 0xc0, 0x30, 0xcc,
        0xa9, 0xcc, 0xa8, 0xc0, 0x13, 0xc0, 0x14, 0x00, 0x9c, 0x00, 0x9d, 0x00, 0x2f, 0x00, 0x35,
    ]);
    w.put(&[0x01, 0x00]); // compression: null only

    w.open_u16(); // extensions
    w.put(&grease[2]);
    w.put(&[0x00, 0x00]);

    let key_share = x25519_like_public_key(fill)?;
    let mut extensions = middle_extensions(domain, &grease, &key_share)?;
    shuffle(&mut extensions, fill);
    for ext in &extensions {
        w.put(ext);
    }

    w.put(&grease[3]);
    w.put(&[0x00, 0x01, 0x00]);

    // Padding extension (type 0x15) up to the usual browser size.
    let current = w.buf.len();
    if let Some(pad) = HELLO_TARGET_LEN
        .checked_sub(current)
        .and_then(|n| n.checked_sub(4))
    {
        w.put(&[0x00, 0x15]);
        w.open_u16();
        w.zeros(pad);
        w.close_u16()?;
    }
    w.close_u16()?; // extensions
    w.close_u16()?; // record

    let mut bytes = w.buf;
    let handshake_len = bytes
        .len()
        .checked_sub(handshake_len_at.saturating_add(3))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(FakeTlsError::Domain)?;
    if let Some(dst) = bytes.get_mut(handshake_len_at..handshake_len_at.saturating_add(3)) {
        let [_, a, b, c] = handshake_len.to_be_bytes();
        dst.copy_from_slice(&[a, b, c]);
    }

    let mut client_random = hmac(key, &[&bytes]);
    let time = unix_time.to_le_bytes();
    for (r, t) in client_random.iter_mut().skip(28).zip(time) {
        *r ^= t;
    }
    if let Some(dst) = bytes.get_mut(RANDOM_OFFSET..RANDOM_END) {
        dst.copy_from_slice(&client_random);
    }
    Ok(ClientHello {
        bytes,
        client_random,
    })
}

/// Extensions whose order browsers randomize.
fn middle_extensions(
    domain: &str,
    grease: &[[u8; 2]; 7],
    key_share: &[u8; 32],
) -> Result<Vec<Vec<u8>>, FakeTlsError> {
    let mut sni = Writer::default();
    sni.put(&[0x00, 0x00]);
    sni.open_u16();
    sni.open_u16();
    sni.put(&[0x00]);
    sni.open_u16();
    sni.put(domain.as_bytes());
    sni.close_u16()?;
    sni.close_u16()?;
    sni.close_u16()?;

    let mut groups = vec![0x00, 0x0a, 0x00, 0x0a, 0x00, 0x08];
    groups.extend_from_slice(&grease[4]);
    groups.extend_from_slice(&[0x00, 0x1d, 0x00, 0x17, 0x00, 0x18]);

    let mut share = vec![0x00, 0x33, 0x00, 0x2b, 0x00, 0x29];
    share.extend_from_slice(&grease[4]);
    share.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x1d, 0x00, 0x20]);
    share.extend_from_slice(key_share);

    let mut versions = vec![0x00, 0x2b, 0x00, 0x07, 0x06];
    versions.extend_from_slice(&grease[6]);
    versions.extend_from_slice(&[0x03, 0x04, 0x03, 0x03]);

    Ok(vec![
        sni.buf,
        vec![0x00, 0x17, 0x00, 0x00],       // extended master secret
        vec![0xff, 0x01, 0x00, 0x01, 0x00], // renegotiation info
        groups,
        vec![0x00, 0x0b, 0x00, 0x02, 0x01, 0x00], // ec point formats
        vec![0x00, 0x23, 0x00, 0x00],             // session ticket
        // ALPN: h2, http/1.1
        vec![
            0x00, 0x10, 0x00, 0x0e, 0x00, 0x0c, 0x02, 0x68, 0x32, 0x08, 0x68, 0x74, 0x74, 0x70,
            0x2f, 0x31, 0x2e, 0x31,
        ],
        vec![0x00, 0x05, 0x00, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00], // status request
        // signature algorithms
        vec![
            0x00, 0x0d, 0x00, 0x12, 0x00, 0x10, 0x04, 0x03, 0x08, 0x04, 0x04, 0x01, 0x05, 0x03,
            0x08, 0x05, 0x05, 0x01, 0x08, 0x06, 0x06, 0x01,
        ],
        vec![0x00, 0x12, 0x00, 0x00], // signed certificate timestamps
        share,
        vec![0x00, 0x2d, 0x00, 0x02, 0x01, 0x01], // psk key exchange modes
        versions,
        vec![0x00, 0x1b, 0x00, 0x03, 0x02, 0x00, 0x02], // compress certificate (brotli)
        vec![0x44, 0x69, 0x00, 0x05, 0x00, 0x03, 0x02, 0x68, 0x32], // application settings
    ])
}

/// Seven GREASE values (`?a?a`), with neighbouring pairs made distinct.
fn grease_values(fill: &mut dyn FnMut(&mut [u8])) -> [[u8; 2]; 7] {
    let mut seed = [0u8; 7];
    fill(&mut seed);
    let mut g = seed.map(|b| (b & 0xf0) | 0x0a);
    for [a, b] in g.as_chunks_mut::<2>().0 {
        if a == b {
            *b ^= 0x10;
        }
    }
    g.map(|b| [b, b])
}

/// Fisher-Yates shuffle driven by `fill`.
fn shuffle<T>(items: &mut [T], fill: &mut dyn FnMut(&mut [u8])) {
    for i in (1..items.len()).rev() {
        let mut r = [0u8; 4];
        fill(&mut r);
        let bound = i.saturating_add(1);
        let j = usize::try_from(u32::from_le_bytes(r))
            .unwrap_or(0)
            .checked_rem(bound)
            .unwrap_or(0);
        items.swap(i, j);
    }
}

/// A random point on Curve25519, as a browser's X25519 key share would be.
///
/// Draws random x coordinates until `x^3 + 486662 x^2 + x` is a square mod `2^255 - 19` (so the
/// point exists), then doubles it three times to land in the prime-order subgroup.
fn x25519_like_public_key(fill: &mut dyn FnMut(&mut [u8])) -> Result<[u8; 32], FakeTlsError> {
    const P_HEX: &str = "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffed";
    let p = U256::from_be_hex(P_HEX);
    let half =
        U256::from_be_hex("3ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff6");
    let p_minus_2 =
        U256::from_be_hex("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeb");
    let odd: Option<Odd<U256>> = Odd::new(p).into_option();
    let params = FixedMontyParams::new_vartime(odd.ok_or(FakeTlsError::KeyShare)?);
    let one = FixedMontyForm::one(&params);
    let a = FixedMontyForm::new(&U256::from_u32(486_662), &params);
    let four = FixedMontyForm::new(&U256::from_u32(4), &params);

    // y^2 = x (x^2 + A x + 1)
    let y2 = |x: &FixedMontyForm<{ U256::LIMBS }>| x.mul(&x.square().add(&a.mul(x)).add(&one));

    'draw: for _ in 0..64 {
        let mut k = [0u8; 32];
        fill(&mut k);
        if let Some(top) = k.last_mut() {
            *top &= 0x7f;
        }
        let x = U256::from_le_slice(&k);
        if x >= p {
            continue;
        }
        let mut x = FixedMontyForm::new(&x, &params);
        if y2(&x).pow(&half).retrieve() != U256::ONE {
            continue;
        }
        for _ in 0..3 {
            // x(2P) = (x^2 - 1)^2 / (4 y^2)
            let denom = four.mul(&y2(&x));
            if denom.retrieve() == U256::ZERO {
                continue 'draw;
            }
            x = x.square().sub(&one).square().mul(&denom.pow(&p_minus_2));
        }
        let out: [u8; 32] = x
            .retrieve()
            .to_le_bytes()
            .as_ref()
            .try_into()
            .map_err(|_| FakeTlsError::KeyShare)?;
        return Ok(out);
    }
    Err(FakeTlsError::KeyShare)
}

/// Total length of the server's handshake response (server hello record, change cipher spec record
/// and one application data record) once enough of it is buffered, `Ok(None)` before that.
///
/// # Errors
/// [`FakeTlsError::Badserver hello`] as soon as the visible bytes do not match the expected
/// layout.
pub fn server_hello_len(buf: &[u8]) -> Result<Option<usize>, FakeTlsError> {
    let bad = FakeTlsError::BadServerHello;
    if !prefix_matches(buf, &SERVER_HANDSHAKE) {
        return Err(bad);
    }
    let Some(hello_len) = be_u16(buf, 3) else {
        return Ok(None);
    };
    let hello_len = usize::from(hello_len);
    if hello_len < RANDOM_END - 5 {
        return Err(bad);
    }
    // All lengths are 16-bit, so these sums cannot overflow.
    let ccs_at = hello_len.saturating_add(5);
    let tail = buf.get(ccs_at..).unwrap_or_default();
    if !prefix_matches(tail, &CHANGE_CIPHER_SPEC) {
        return Err(bad);
    }
    if !prefix_matches(
        tail.get(CHANGE_CIPHER_SPEC.len()..).unwrap_or_default(),
        &APP_DATA,
    ) {
        return Err(bad);
    }
    let Some(data_len) = be_u16(tail, CHANGE_CIPHER_SPEC.len().saturating_add(3)) else {
        return Ok(None);
    };
    let total = ccs_at
        .saturating_add(CHANGE_CIPHER_SPEC.len())
        .saturating_add(5)
        .saturating_add(usize::from(data_len));
    Ok((buf.len() >= total).then_some(total))
}

/// Checks the server hello HMAC. `response` must be exactly the bytes measured by
/// [`server_hello_len`].
///
/// # Errors
/// [`FakeTlsError::Badserver hello`] for a truncated response, [`FakeTlsError::HmacMismatch`] if
/// the proxy does not know the key.
pub fn verify_server_hello(
    key: &[u8; 16],
    client_random: &[u8; 32],
    response: &[u8],
) -> Result<(), FakeTlsError> {
    let received = response
        .get(RANDOM_OFFSET..RANDOM_END)
        .ok_or(FakeTlsError::BadServerHello)?;
    let mut zeroed = response.to_vec();
    if let Some(r) = zeroed.get_mut(RANDOM_OFFSET..RANDOM_END) {
        r.fill(0);
    }
    let expected = hmac(key, &[client_random, &zeroed]);
    if bool::from(expected.ct_eq(received)) {
        Ok(())
    } else {
        Err(FakeTlsError::HmacMismatch)
    }
}

/// Wraps outgoing bytes in application data records.
#[derive(Debug, Clone)]
pub struct RecordWriter {
    ccs_pending: bool,
}

impl Default for RecordWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordWriter {
    /// A writer that still has to send the client's change cipher spec record.
    #[must_use]
    pub fn new() -> Self {
        Self { ccs_pending: true }
    }

    /// A writer for the server side, whose change cipher spec record is part of the handshake
    /// response.
    #[must_use]
    pub fn server() -> Self {
        Self { ccs_pending: false }
    }

    /// Appends `data` to `out` as one or more records.
    pub fn wrap(&mut self, data: &[u8], out: &mut BytesMut) {
        if data.is_empty() {
            return;
        }
        let records = data.len().div_ceil(MAX_RECORD_PAYLOAD);
        out.reserve(
            data.len()
                .saturating_add(records.saturating_mul(5))
                .saturating_add(CHANGE_CIPHER_SPEC.len()),
        );
        if self.ccs_pending {
            out.extend_from_slice(&CHANGE_CIPHER_SPEC);
            self.ccs_pending = false;
        }
        for chunk in data.chunks(MAX_RECORD_PAYLOAD) {
            out.extend_from_slice(&APP_DATA);
            // Chunks are at most 16 KiB.
            out.put_u16(u16::try_from(chunk.len()).unwrap_or(u16::MAX));
            out.extend_from_slice(chunk);
        }
    }
}

/// Incrementally strips application data record headers from incoming bytes.
#[derive(Debug, Clone, Default)]
pub struct RecordReader {
    remaining: usize,
}

impl RecordReader {
    /// A reader positioned at a record boundary.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Moves record payload bytes from `input` to the end of `out`. Payload is released as soon
    /// as it arrives; incomplete record headers stay in `input` for the next call.
    ///
    /// # Errors
    /// [`FakeTlsError::BadRecord`] when a record other than application data shows up.
    pub fn unwrap(&mut self, input: &mut BytesMut, out: &mut BytesMut) -> Result<(), FakeTlsError> {
        loop {
            if self.remaining == 0 {
                let Some(header) = input.get(..5) else {
                    return Ok(());
                };
                let kind = [
                    header.first().copied().unwrap_or_default(),
                    header.get(1).copied().unwrap_or_default(),
                    header.get(2).copied().unwrap_or_default(),
                ];
                if kind != APP_DATA {
                    return Err(FakeTlsError::BadRecord(kind));
                }
                self.remaining = usize::from(be_u16(header, 3).unwrap_or_default());
                input.advance(5);
                continue;
            }
            let take = self.remaining.min(input.len());
            if take == 0 {
                return Ok(());
            }
            out.extend_from_slice(input.get(..take).unwrap_or_default());
            input.advance(take);
            self.remaining = self.remaining.saturating_sub(take);
        }
    }
}

/// Length of a client hello record at the start of `buf`, if fully buffered. Server side.
///
/// # Errors
/// [`FakeTlsError::BadRecord`] if `buf` does not start with a TLS handshake record.
pub fn client_hello_len(buf: &[u8]) -> Result<Option<usize>, FakeTlsError> {
    if !prefix_matches(buf, &CLIENT_HANDSHAKE) {
        let mut kind = [0u8; 3];
        for (d, s) in kind.iter_mut().zip(buf) {
            *d = *s;
        }
        return Err(FakeTlsError::BadRecord(kind));
    }
    let Some(len) = be_u16(buf, 3) else {
        return Ok(None);
    };
    let total = 5 + usize::from(len);
    Ok((buf.len() >= total).then_some(total))
}

/// Server side check of a client hello: returns the client random and the timestamp embedded in
/// it, or an error if the HMAC does not match `key`.
///
/// # Errors
/// [`FakeTlsError::BadRecord`] for a truncated hello, [`FakeTlsError::HmacMismatch`] for a
/// wrong key.
pub fn verify_client_hello(key: &[u8; 16], hello: &[u8]) -> Result<([u8; 32], u32), FakeTlsError> {
    let received: [u8; 32] = hello
        .get(RANDOM_OFFSET..RANDOM_END)
        .and_then(|r| r.try_into().ok())
        .ok_or(FakeTlsError::BadRecord([0; 3]))?;
    let mut zeroed = hello.to_vec();
    if let Some(r) = zeroed.get_mut(RANDOM_OFFSET..RANDOM_END) {
        r.fill(0);
    }
    let expected = hmac(key, &[&zeroed]);
    let (exp_head, exp_tail) = expected.split_at(28);
    let (got_head, got_tail) = received.split_at(28);
    if !bool::from(exp_head.ct_eq(got_head)) {
        return Err(FakeTlsError::HmacMismatch);
    }
    let mut time = [0u8; 4];
    for ((t, e), g) in time.iter_mut().zip(exp_tail).zip(got_tail) {
        *t = e ^ g;
    }
    Ok((received, u32::from_le_bytes(time)))
}

/// Server side: builds a signed handshake response for `client_random`, with `app_data_len`
/// random bytes in the trailing application data record.
///
/// # Errors
/// [`FakeTlsError::Badserver hello`] if `app_data_len` does not fit in a record.
pub fn build_server_hello(
    key: &[u8; 16],
    client_random: &[u8; 32],
    app_data_len: usize,
    fill: &mut dyn FnMut(&mut [u8]),
) -> Result<Vec<u8>, FakeTlsError> {
    let mut w = Writer::default();
    w.put(&SERVER_HANDSHAKE);
    w.open_u16();
    w.put(&[0x02, 0x00]);
    w.open_u16();
    w.put(&[0x03, 0x03]);
    w.zeros(32);
    w.put(&[0x20]);
    w.random(32, fill);
    w.put(&[0x13, 0x01, 0x00]);
    w.open_u16();
    w.put(&[0x00, 0x33, 0x00, 0x24, 0x00, 0x1d, 0x00, 0x20]);
    w.random(32, fill);
    w.put(&[0x00, 0x2b, 0x00, 0x02, 0x03, 0x04]);
    w.close_u16()?;
    w.close_u16()?;
    w.close_u16()?;
    w.put(&CHANGE_CIPHER_SPEC);
    w.put(&APP_DATA);
    w.open_u16();
    w.random(app_data_len, fill);
    w.close_u16().map_err(|_| FakeTlsError::BadServerHello)?;

    let mut out = w.buf;
    let random = hmac(key, &[client_random, &out]);
    if let Some(r) = out.get_mut(RANDOM_OFFSET..RANDOM_END) {
        r.copy_from_slice(&random);
    }
    Ok(out)
}

fn hmac(key: &[u8; 16], parts: &[&[u8]]) -> [u8; 32] {
    // HMAC accepts keys of any length, so construction cannot fail.
    let Ok(mut mac) = <HmacSha256 as KeyInit>::new_from_slice(key) else {
        return [0; 32];
    };
    for p in parts {
        mac.update(p);
    }
    mac.finalize().into_bytes().into()
}

fn prefix_matches(buf: &[u8], prefix: &[u8]) -> bool {
    buf.iter().zip(prefix).all(|(a, b)| a == b)
}

/// Byte builder with nested 16-bit big-endian length prefixes.
#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
    open: Vec<usize>,
}

impl Writer {
    fn put(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn zeros(&mut self, n: usize) {
        self.buf.resize(self.buf.len().saturating_add(n), 0);
    }

    fn random(&mut self, n: usize, fill: &mut dyn FnMut(&mut [u8])) {
        let start = self.buf.len();
        self.zeros(n);
        if let Some(dst) = self.buf.get_mut(start..) {
            fill(dst);
        }
    }

    fn open_u16(&mut self) {
        self.open.push(self.buf.len());
        self.buf.extend_from_slice(&[0, 0]);
    }

    fn close_u16(&mut self) -> Result<(), FakeTlsError> {
        let at = self.open.pop().ok_or(FakeTlsError::Domain)?;
        let len = self
            .buf
            .len()
            .checked_sub(at.saturating_add(2))
            .and_then(|n| u16::try_from(n).ok())
            .ok_or(FakeTlsError::Domain)?;
        if let Some(dst) = self.buf.get_mut(at..at.saturating_add(2)) {
            dst.copy_from_slice(&len.to_be_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::*;

    /// Deterministic byte source for repeatable hellos.
    fn counter_fill() -> impl FnMut(&mut [u8]) {
        let mut state: u32 = 0x1234_5678;
        move |buf: &mut [u8]| {
            for b in buf {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                *b = state.to_be_bytes()[1];
            }
        }
    }

    const KEY: [u8; 16] = [0x11; 16];

    #[test]
    fn client_hello_layout() {
        let hello =
            build_client_hello(&KEY, "example.com", 1_700_000_000, &mut counter_fill()).unwrap();
        let b = &hello.bytes;
        assert_eq!(b.len(), HELLO_TARGET_LEN);
        assert_eq!(&b[..3], &CLIENT_HANDSHAKE);
        assert_eq!(usize::from(u16::from_be_bytes([b[3], b[4]])), b.len() - 5);
        assert_eq!(b[5], 0x01);
        let hs_len = u32::from_be_bytes([0, b[6], b[7], b[8]]) as usize;
        assert_eq!(hs_len, b.len() - 9);
        assert_eq!(&b[9..11], &[0x03, 0x03]);
        assert_eq!(&b[RANDOM_OFFSET..RANDOM_END], &hello.client_random);
        assert_eq!(b[43], 0x20);
        // SNI carries the domain.
        let needle = b"example.com";
        assert!(b.windows(needle.len()).any(|w| w == needle));
        assert_eq!(client_hello_len(b).unwrap(), Some(b.len()));

        // A server holding the key recovers the timestamp; a wrong key fails.
        let (random, time) = verify_client_hello(&KEY, b).unwrap();
        assert_eq!(random, hello.client_random);
        assert_eq!(time, 1_700_000_000);
        assert_eq!(
            verify_client_hello(&[0x22; 16], b).unwrap_err(),
            FakeTlsError::HmacMismatch
        );
    }

    #[test]
    fn hello_is_deterministic_for_fixed_inputs() {
        let a = build_client_hello(&KEY, "example.com", 5, &mut counter_fill()).unwrap();
        let b = build_client_hello(&KEY, "example.com", 5, &mut counter_fill()).unwrap();
        assert_eq!(a.bytes, b.bytes);
        let c = build_client_hello(&KEY, "example.com", 6, &mut counter_fill()).unwrap();
        assert_eq!(a.client_random[..28], c.client_random[..28]);
        assert_ne!(a.client_random[28..], c.client_random[28..]);
    }

    #[test]
    fn long_domain_skips_padding() {
        let domain = "a".repeat(253);
        let hello = build_client_hello(&KEY, &domain, 0, &mut counter_fill()).unwrap();
        assert!(hello.bytes.len() > HELLO_TARGET_LEN);
        assert!(verify_client_hello(&KEY, &hello.bytes).is_ok());
        assert_eq!(
            build_client_hello(&KEY, "", 0, &mut counter_fill()).unwrap_err(),
            FakeTlsError::Domain
        );
        assert_eq!(
            build_client_hello(&KEY, &"a".repeat(254), 0, &mut counter_fill()).unwrap_err(),
            FakeTlsError::Domain
        );
    }

    #[test]
    fn key_share_is_on_the_curve() {
        let mut fill = counter_fill();
        for _ in 0..8 {
            let key = x25519_like_public_key(&mut fill).unwrap();
            assert_eq!(key[31] & 0x80, 0);
            assert_ne!(key, [0; 32]);
        }
        let mut zeros = |b: &mut [u8]| b.fill(0);
        assert_eq!(
            x25519_like_public_key(&mut zeros).unwrap_err(),
            FakeTlsError::KeyShare
        );
    }

    #[test]
    fn grease_pairs_differ() {
        let mut same = |b: &mut [u8]| b.fill(0x3c);
        let g = grease_values(&mut same);
        assert_eq!(g[0], [0x3a, 0x3a]);
        assert_eq!(g[1], [0x2a, 0x2a]);
        assert_eq!(g[6], [0x3a, 0x3a]);
    }

    #[test]
    fn server_hello_roundtrip() {
        let hello = build_client_hello(&KEY, "example.com", 0, &mut counter_fill()).unwrap();
        let response =
            build_server_hello(&KEY, &hello.client_random, 100, &mut counter_fill()).unwrap();
        // Byte-by-byte arrival.
        for n in 0..response.len() {
            assert_eq!(server_hello_len(&response[..n]).unwrap(), None, "{n}");
        }
        assert_eq!(server_hello_len(&response).unwrap(), Some(response.len()));
        let mut longer = response.clone();
        longer.extend_from_slice(&[0x17, 0x03, 0x03]);
        assert_eq!(server_hello_len(&longer).unwrap(), Some(response.len()));

        verify_server_hello(&KEY, &hello.client_random, &response).unwrap();
        assert_eq!(
            verify_server_hello(&[0; 16], &hello.client_random, &response).unwrap_err(),
            FakeTlsError::HmacMismatch
        );
        let mut tampered = response.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_eq!(
            verify_server_hello(&KEY, &hello.client_random, &tampered).unwrap_err(),
            FakeTlsError::HmacMismatch
        );
        assert_eq!(
            verify_server_hello(&KEY, &hello.client_random, &response[..20]).unwrap_err(),
            FakeTlsError::BadServerHello
        );
    }

    #[test]
    fn server_hello_rejects_garbage() {
        assert_eq!(
            server_hello_len(b"HTTP/1.1 400").unwrap_err(),
            FakeTlsError::BadServerHello
        );
        // Hello too short to hold a random.
        assert_eq!(
            server_hello_len(&[0x16, 0x03, 0x03, 0x00, 0x10]).unwrap_err(),
            FakeTlsError::BadServerHello
        );
        let mut r = vec![0x16, 0x03, 0x03, 0x00, 0x26];
        r.extend_from_slice(&[0; 0x26]);
        r.extend_from_slice(&[0x15, 0x03, 0x03]);
        assert_eq!(
            server_hello_len(&r).unwrap_err(),
            FakeTlsError::BadServerHello
        );
        assert_eq!(server_hello_len(&[]).unwrap(), None);
    }

    #[test]
    fn records_roundtrip_split_anywhere() {
        let data: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let mut w = RecordWriter::new();
        let mut wire = BytesMut::new();
        w.wrap(&data[..10], &mut wire);
        w.wrap(&[], &mut wire);
        w.wrap(&data[10..], &mut wire);
        assert_eq!(&wire[..6], &CHANGE_CIPHER_SPEC);
        // Exactly one CCS and records no larger than the limit.
        let mut pos = 6;
        let mut count = 0;
        while pos < wire.len() {
            assert_eq!(&wire[pos..pos + 3], &APP_DATA);
            let len = usize::from(u16::from_be_bytes([wire[pos + 3], wire[pos + 4]]));
            assert!(len <= MAX_RECORD_PAYLOAD);
            pos += 5 + len;
            count += 1;
        }
        assert_eq!(pos, wire.len());
        assert_eq!(count, 1 + 39_990usize.div_ceil(MAX_RECORD_PAYLOAD));

        let body = wire.split_off(6);
        for step in [1usize, 3, 5, 4096, 70_000] {
            let mut r = RecordReader::new();
            let mut input = BytesMut::new();
            let mut out = BytesMut::new();
            for chunk in body.chunks(step) {
                input.extend_from_slice(chunk);
                r.unwrap(&mut input, &mut out).unwrap();
            }
            assert!(input.is_empty());
            assert_eq!(&out[..], &data[..], "step {step}");
        }
    }

    #[test]
    fn reader_rejects_other_records() {
        let mut r = RecordReader::new();
        let mut input = BytesMut::from(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28][..]);
        let mut out = BytesMut::new();
        assert_eq!(
            r.unwrap(&mut input, &mut out).unwrap_err(),
            FakeTlsError::BadRecord([0x15, 0x03, 0x03])
        );
    }

    proptest::proptest! {
        #[test]
        fn parsers_never_panic(data in proptest::collection::vec(0u8.., 0..600)) {
            let _ = server_hello_len(&data);
            let _ = verify_server_hello(&KEY, &[0; 32], &data);
            let _ = client_hello_len(&data);
            let _ = verify_client_hello(&KEY, &data);
            let mut input = BytesMut::from(&data[..]);
            let mut out = BytesMut::new();
            let _ = RecordReader::new().unwrap(&mut input, &mut out);
        }
    }
}
