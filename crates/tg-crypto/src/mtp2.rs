//! MTProto 2.0 message encryption (`msg_key`, AES key/IV derivation, envelope encrypt/decrypt).
//!
//! Envelope: `auth_key_id[8] ‖ msg_key[16] ‖ AES-IGE(plaintext ‖ padding)` where
//! `msg_key = SHA256(auth_key[88+x .. 120+x] ‖ plaintext ‖ padding)[8..24]`, `x = 0` for messages
//! sent by the client and `x = 8` for messages sent by the server.
//!
//! The decrypt path performs every stateless check of the security guidelines (length/alignment,
//! `auth_key_id`, constant-time `msg_key`, `msg_len` bounds, padding `12..=1024`). The stateful
//! checks (`session_id`, `msg_id` parity/window/duplicates) belong to the session layer.

use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::CryptoError;
use crate::aes_ige::{ige_decrypt, ige_encrypt};
use crate::auth_key::AuthKey;
use crate::hash::sha256;
use crate::util::{collect_array, slice, sub};

/// Minimum MTProto 2.0 padding.
pub const MIN_PADDING: usize = 12;
/// Maximum MTProto 2.0 padding.
pub const MAX_PADDING: usize = 1024;
/// `auth_key_id ‖ msg_key`.
pub const ENVELOPE_HEADER_LEN: usize = 24;
/// `salt ‖ session_id ‖ msg_id ‖ seq_no ‖ msg_len` at the start of every plaintext.
pub const INNER_HEADER_LEN: usize = 32;
/// Smallest valid encrypted packet: header + 32-byte inner header + 12 padding, rounded to 16.
pub const MIN_PACKET_LEN: usize = ENVELOPE_HEADER_LEN + 48;

/// Who sent a message; selects `x` in the key derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Client → server (`x = 0`).
    Client,
    /// Server → client (`x = 8`).
    Server,
}

impl Side {
    const fn x(self) -> usize {
        match self {
            Self::Client => 0,
            Self::Server => 8,
        }
    }
}

/// A 32-byte AES-256 key and 32-byte IGE IV; wiped on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct AesKeyIv {
    /// AES-256 key.
    pub key: [u8; 32],
    /// IGE IV (Telegram convention, see [`crate::aes_ige`]).
    pub iv: [u8; 32],
}

impl core::fmt::Debug for AesKeyIv {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AesKeyIv(***)")
    }
}

/// MTProto 2.0 `aes_key`/`aes_iv` derivation from `msg_key`.
///
/// ```text
/// a = SHA256(msg_key ‖ auth_key[x .. x+36]);  b = SHA256(auth_key[40+x .. 76+x] ‖ msg_key)
/// key = a[0..8] ‖ b[8..24] ‖ a[24..32];       iv = b[0..8] ‖ a[8..24] ‖ b[24..32]
/// ```
#[must_use]
pub fn calc_key(auth_key: &AuthKey, msg_key: &[u8; 16], side: Side) -> AesKeyIv {
    let x = side.x();
    let data = auth_key.as_bytes();
    // Offsets are constants (x <= 8), always inside the 256-byte key.
    let a = sha256(&[msg_key, slice(data, x, 36)]);
    let b = sha256(&[slice(data, x.saturating_add(40), 36), msg_key]);
    let out = AesKeyIv {
        key: collect_array(sub(&a, 0, 8).chain(sub(&b, 8, 16)).chain(sub(&a, 24, 8))),
        iv: collect_array(sub(&b, 0, 8).chain(sub(&a, 8, 16)).chain(sub(&b, 24, 8))),
    };
    let (mut a, mut b) = (a, b);
    a.zeroize();
    b.zeroize();
    out
}

/// `msg_key = SHA256(auth_key[88+x .. 120+x] ‖ data)[8..24]` where `data` is the whole plaintext
/// including padding. Accepts the plaintext in parts to avoid copying.
#[must_use]
pub fn calc_msg_key(auth_key: &AuthKey, data: &[&[u8]], side: Side) -> [u8; 16] {
    let prefix = slice(auth_key.as_bytes(), side.x().saturating_add(88), 32);
    let mut h = sha2::Sha256::default();
    sha2::Digest::update(&mut h, prefix);
    for d in data {
        sha2::Digest::update(&mut h, d);
    }
    let large: [u8; 32] = sha2::Digest::finalize(h).into();
    collect_array(sub(&large, 8, 16))
}

/// A padding length valid for a plaintext of `plaintext_len` bytes: the smallest value in
/// `12..=27` that aligns the total to 16 bytes.
#[must_use]
pub const fn padding_len(plaintext_len: usize) -> usize {
    let rem = plaintext_len.wrapping_add(MIN_PADDING) % 16;
    if rem == 0 {
        MIN_PADDING
    } else {
        MIN_PADDING.wrapping_add(16usize.wrapping_sub(rem))
    }
}

fn check_padding(plaintext_len: usize, padding_len: usize) -> Result<usize, CryptoError> {
    let total = plaintext_len
        .checked_add(padding_len)
        .ok_or(CryptoError::BadPadding { len: padding_len })?;
    if !(MIN_PADDING..=MAX_PADDING).contains(&padding_len) || !total.is_multiple_of(16) {
        return Err(CryptoError::BadPadding { len: padding_len });
    }
    Ok(total)
}

/// Encrypts `plaintext ‖ padding` into `out` (cleared first), producing
/// `auth_key_id ‖ msg_key ‖ ciphertext`. Reusing `out` makes the hot path allocation-free.
///
/// `padding` must be caller-supplied random bytes, `12..=1024` long, aligning the total to 16
/// (see [`padding_len`]).
///
/// # Errors
/// [`CryptoError::BadPadding`] if the padding length is invalid.
pub fn encrypt_data_v2_into(
    plaintext: &[u8],
    padding: &[u8],
    auth_key: &AuthKey,
    side: Side,
    out: &mut Vec<u8>,
) -> Result<(), CryptoError> {
    let total = check_padding(plaintext.len(), padding.len())?;
    let msg_key = calc_msg_key(auth_key, &[plaintext, padding], side);
    out.clear();
    out.reserve(total.saturating_add(ENVELOPE_HEADER_LEN));
    out.extend_from_slice(&auth_key.key_id());
    out.extend_from_slice(&msg_key);
    out.extend_from_slice(plaintext);
    out.extend_from_slice(padding);
    let key_iv = calc_key(auth_key, &msg_key, side);
    let body = out
        .get_mut(ENVELOPE_HEADER_LEN..)
        .ok_or(CryptoError::BadPacketLength { len: 0 })?;
    ige_encrypt(body, &key_iv.key, &key_iv.iv)
}

/// Allocating convenience wrapper around [`encrypt_data_v2_into`].
///
/// # Errors
/// See [`encrypt_data_v2_into`].
pub fn encrypt_data_v2(
    plaintext: &[u8],
    padding: &[u8],
    auth_key: &AuthKey,
    side: Side,
) -> Result<Vec<u8>, CryptoError> {
    let mut out = Vec::new();
    encrypt_data_v2_into(plaintext, padding, auth_key, side, &mut out)?;
    Ok(out)
}

/// Decrypts and verifies a packet in place; returns the plaintext (inner header, body and
/// padding), which is `packet[24..]`.
///
/// Checks, in order: `len >= 72` and `(len - 24) % 16 == 0`; `auth_key_id`; `msg_key`
/// (constant time, over the whole plaintext); `msg_len % 4 == 0`; `32 + msg_len <= len`;
/// padding `12..=1024`. On any error the packet must be dropped without replying.
/// `side` is the **sender** (use [`Side::Server`] on the client).
///
/// # Errors
/// [`CryptoError::BadPacketLength`], [`CryptoError::AuthKeyIdMismatch`],
/// [`CryptoError::MsgKeyMismatch`] or [`CryptoError::BadMessageLength`].
pub fn decrypt_data_v2_in_place<'a>(
    packet: &'a mut [u8],
    auth_key: &AuthKey,
    side: Side,
) -> Result<&'a [u8], CryptoError> {
    let len = packet.len();
    if len < MIN_PACKET_LEN || !(len.wrapping_sub(ENVELOPE_HEADER_LEN)).is_multiple_of(16) {
        return Err(CryptoError::BadPacketLength { len });
    }
    let (header, body) = packet
        .split_at_mut_checked(ENVELOPE_HEADER_LEN)
        .ok_or(CryptoError::BadPacketLength { len })?;
    let received_key_id: [u8; 8] = collect_array(header.iter());
    let msg_key: [u8; 16] = collect_array(header.iter().skip(8));
    if received_key_id != auth_key.key_id() {
        return Err(CryptoError::AuthKeyIdMismatch);
    }
    let key_iv = calc_key(auth_key, &msg_key, side);
    ige_decrypt(body, &key_iv.key, &key_iv.iv)?;
    let expected = calc_msg_key(auth_key, &[body], side);
    if !bool::from(expected.ct_eq(&msg_key)) {
        return Err(CryptoError::MsgKeyMismatch);
    }
    let msg_len_bytes: [u8; 4] = collect_array(sub(body, 28, 4));
    let msg_len = usize::try_from(u32::from_le_bytes(msg_len_bytes))
        .map_err(|_| CryptoError::BadMessageLength)?;
    let padding = body
        .len()
        .checked_sub(INNER_HEADER_LEN)
        .and_then(|rest| rest.checked_sub(msg_len))
        .ok_or(CryptoError::BadMessageLength)?;
    if !msg_len.is_multiple_of(4) || !(MIN_PADDING..=MAX_PADDING).contains(&padding) {
        return Err(CryptoError::BadMessageLength);
    }
    Ok(body)
}

/// Allocating convenience wrapper around [`decrypt_data_v2_in_place`].
///
/// # Errors
/// See [`decrypt_data_v2_in_place`].
pub fn decrypt_data_v2(
    packet: &[u8],
    auth_key: &AuthKey,
    side: Side,
) -> Result<Vec<u8>, CryptoError> {
    let mut buf = packet.to_vec();
    let plain = decrypt_data_v2_in_place(&mut buf, auth_key, side)?.to_vec();
    Ok(plain)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation
    )]
    use super::*;
    use crate::test_util::{seq, seq_key, unhex};
    use proptest::prelude::*;

    #[test]
    fn calc_client_key_vector() {
        let k = calc_key(&seq_key(), &seq::<16>(), Side::Client);
        assert_eq!(
            hex::encode(k.key),
            "704ed09c8b41668ae8f99d244738f71dbddc44469b6bbd4aa8573dd042bd059e"
        );
        assert_eq!(
            hex::encode(k.iv),
            "4d266000a550edabbf4c7ce40fd0043cc92230184cd317a5cc9c2482fd3b9318"
        );
    }

    #[test]
    fn calc_server_key_vector() {
        let k = calc_key(&seq_key(), &seq::<16>(), Side::Server);
        assert_eq!(
            hex::encode(k.key),
            "217725799b245806458174a1fcfbc883906807b15033fdd0ea2b4d69cf9c364e"
        );
        assert_eq!(
            hex::encode(k.iv),
            "669a6538917a4fa56ca32360a431c9160be4ad887140980dab91ce7bdc47ffbc"
        );
    }

    #[test]
    fn encrypt_client_data_vector() {
        let plaintext = b"Hello, world! This data should remain secure!";
        // The vector pads with 16 + (16 - len % 16) = 19 zero bytes.
        let out = encrypt_data_v2(plaintext, &[0; 19], &seq_key(), Side::Client).unwrap();
        assert_eq!(
            hex::encode(out),
            "32d1586ea457dfc8a81729d46db54019a2bfd7f744f9b96c4f716cfdc4477db2a2c15f6ddb85235fb9552f1d8407c6aaea00cc844c5a1bf6ac44b79b5edc2a23868b3d6073a590992c0f2975243d563ea180d218ee757c9a"
        );
    }

    const SERVER_KEY: &str = "5d2e7d65f49ec28bd029a88761ea27b8a4c79f12226525443e7d7c596ef3303530db2107e89aa997c7a0164ab694187adeff156bd6ef7118a1962347753c0e7e89a0354b8ec364f9997e71bc6923fb86e8e43491e010606a6ce845e2fa01940977ef0aa32adf5a97dbf6d428ec0434d717a2d3ad19622cc05887642113c7965ffb862a3e3ccb0ab95addda57f89245dbd76b492348f8e94bd5a7c0e0b84808523cfd1ea80b32fe9ad198bc2e103fceb7d52492ecc0273a28674bc923eee59265ab17a002df1f4aa2c59b819a5e5e1d105ec117336f5c76c6b187037d4b4270cee9cc21071d97e9bca220c6d7b01b998cf2e5cdb9a50ecda1852a36e635690c8e";
    const SERVER_PACKET: &str = "7a7183c2c10e4f4df945fa9a9abd35e7c3840b61f045304f39674c19c0e209784f50f6226a073529d675c92cbf0bfa8c99a79b3f39c72a5d9a026d431ab7407ca04ecc55187d6c45f17871524edd90cea02ed728e14d7cb18aea2a636158f09459a9437710d894c79f368c4e8164b7647ea98612aefe942c5d92121acb8db02dccceb66d0f8720ac12a06db0582bfd955be34f365118e3bab8cd080ce6b45b28eac56dcd2a29374e";
    const SERVER_PLAIN: &str = "fc826a02248b28fd60f2c4822443ad6801f0c1c2918b305e0200000058000000dcf8f1730200000001a8c1c2918b305e010000001c0000000809c29ec4fd33ad918b305e18a88ea607ee5816fc826a02248b28fd01ccc1c2918b305e0200000014000000c5737734c4fd33ad918b305e6408300000000000fce66704a3cd8ee9d0ae6fab672c60c04a3f1fd4490e51f6";

    #[test]
    fn decrypt_server_data_vector() {
        let key = AuthKey::from_slice(&unhex(SERVER_KEY)).unwrap();
        let plain = decrypt_data_v2(&unhex(SERVER_PACKET), &key, Side::Server).unwrap();
        assert_eq!(plain.len(), 144);
        assert_eq!(hex::encode(&plain), SERVER_PLAIN);
        // msg_len 88, padding 24.
        assert_eq!(u32::from_le_bytes(plain[28..32].try_into().unwrap()), 88);
    }

    #[test]
    fn derived_ping_envelope() {
        let mut inner = Vec::new();
        inner.extend_from_slice(&0x0102_0304_0506_0708_i64.to_le_bytes());
        inner.extend_from_slice(&0x1122_3344_5566_7788_i64.to_le_bytes());
        inner.extend_from_slice(&0x5e0b_8000_0000_0004_i64.to_le_bytes());
        inner.extend_from_slice(&1_i32.to_le_bytes());
        inner.extend_from_slice(&12_i32.to_le_bytes());
        inner.extend_from_slice(&0x7abe_77ec_u32.to_le_bytes());
        inner.extend_from_slice(&0x1234_i64.to_le_bytes());
        let mut full = inner.clone();
        full.extend_from_slice(&[0; 20]);
        assert_eq!(
            hex::encode(&full),
            "080706050403020188776655443322110400000000800b5e010000000c000000ec77be7a34120000000000000000000000000000000000000000000000000000"
        );
        let mk = calc_msg_key(&seq_key(), &[&full], Side::Client);
        assert_eq!(hex::encode(mk), "3420bcaaf75a1402fb596110c0dd13de");
        let out = encrypt_data_v2(&inner, &[0; 20], &seq_key(), Side::Client).unwrap();
        assert_eq!(
            hex::encode(&out),
            "32d1586ea457dfc83420bcaaf75a1402fb596110c0dd13deece4e5c52f865d3f717eb4d4768c3f6c464faacd0e343a0cd653b90b2780f8190c2046449b6a1802ccabf3bbb0aafffa2c0979f63052d7d1f12b2b068d3980e3"
        );
        // A server decrypting with x = 0 gets the inner message back.
        let plain = decrypt_data_v2(&out, &seq_key(), Side::Client).unwrap();
        assert_eq!(plain, full);
    }

    #[test]
    fn padding_len_values() {
        for len in 0..200 {
            let p = padding_len(len);
            assert!((12..=27).contains(&p));
            assert_eq!((len + p) % 16, 0);
        }
    }

    #[test]
    fn encrypt_rejects_bad_padding() {
        let k = seq_key();
        // 36 + 12 = 48 is aligned, 36 + 11 is not and too short.
        assert!(encrypt_data_v2(&[0; 36], &[0; 12], &k, Side::Client).is_ok());
        assert_eq!(
            encrypt_data_v2(&[0; 36], &[0; 11], &k, Side::Client),
            Err(CryptoError::BadPadding { len: 11 })
        );
        assert_eq!(
            encrypt_data_v2(&[0; 32], &[0; 8], &k, Side::Client),
            Err(CryptoError::BadPadding { len: 8 })
        );
        assert_eq!(
            encrypt_data_v2(&[0; 32], &[0; 13], &k, Side::Client),
            Err(CryptoError::BadPadding { len: 13 })
        );
        assert_eq!(
            encrypt_data_v2(&[0; 32], &[0; 1040], &k, Side::Client),
            Err(CryptoError::BadPadding { len: 1040 })
        );
    }

    /// Builds a server-side packet (x = 8) with an arbitrary plaintext, bypassing the padding
    /// checks so negative cases can be produced.
    fn forge(plain: &[u8], key: &AuthKey) -> Vec<u8> {
        let msg_key = calc_msg_key(key, &[plain], Side::Server);
        let kv = calc_key(key, &msg_key, Side::Server);
        let mut body = plain.to_vec();
        ige_encrypt(&mut body, &kv.key, &kv.iv).unwrap();
        let mut out = key.key_id().to_vec();
        out.extend_from_slice(&msg_key);
        out.extend_from_slice(&body);
        out
    }

    fn plain_with(msg_len: u32, body_len: usize, padding: usize) -> Vec<u8> {
        let mut p = vec![0x55; 28];
        p.extend_from_slice(&msg_len.to_le_bytes());
        p.extend(core::iter::repeat_n(0xaa, body_len + padding));
        p
    }

    #[test]
    fn decrypt_accepts_forged_valid_packet() {
        let k = seq_key();
        let pkt = forge(&plain_with(16, 16, 12 + 4), &k);
        assert!(decrypt_data_v2(&pkt, &k, Side::Server).is_ok());
    }

    #[test]
    fn decrypt_rejects_bad_lengths() {
        let k = seq_key();
        for len in [0, 4, 24, 71, 73, 87, 100] {
            assert_eq!(
                decrypt_data_v2(&vec![0; len], &k, Side::Server),
                Err(CryptoError::BadPacketLength { len })
            );
        }
    }

    #[test]
    fn decrypt_rejects_wrong_key_id() {
        let k = seq_key();
        let mut pkt = forge(&plain_with(16, 16, 16), &k);
        pkt[0] ^= 1;
        assert_eq!(
            decrypt_data_v2(&pkt, &k, Side::Server),
            Err(CryptoError::AuthKeyIdMismatch)
        );
    }

    #[test]
    fn decrypt_rejects_flipped_bits() {
        let k = seq_key();
        let pkt = forge(&plain_with(16, 16, 16), &k);
        for pos in [8, 23, 24, 40, pkt.len() - 1] {
            let mut bad = pkt.clone();
            bad[pos] ^= 0x80;
            assert_eq!(
                decrypt_data_v2(&bad, &k, Side::Server),
                Err(CryptoError::MsgKeyMismatch),
                "pos {pos}"
            );
        }
        // Wrong direction (x = 0 instead of 8) is also a msg_key mismatch.
        assert_eq!(
            decrypt_data_v2(&pkt, &k, Side::Client),
            Err(CryptoError::MsgKeyMismatch)
        );
    }

    #[test]
    fn decrypt_rejects_bad_msg_len_and_padding() {
        let k = seq_key();
        let cases = [
            plain_with(18, 16, 16),       // msg_len not a multiple of 4
            plain_with(1000, 16, 16),     // msg_len larger than the plaintext
            plain_with(u32::MAX, 16, 16), // negative msg_len
            plain_with(24, 24, 8),        // padding 8 < 12
            plain_with(0, 0, 1104),       // padding 1104 > 1024
        ];
        for plain in cases {
            assert_eq!(plain.len() % 16, 0);
            let pkt = forge(&plain, &k);
            assert_eq!(
                decrypt_data_v2(&pkt, &k, Side::Server),
                Err(CryptoError::BadMessageLength)
            );
        }
        // Padding of exactly 1024 is accepted.
        let pkt = forge(&plain_with(0, 0, 1024), &k);
        assert!(decrypt_data_v2(&pkt, &k, Side::Server).is_ok());
    }

    #[test]
    fn key_iv_debug_redacted() {
        assert_eq!(
            format!("{:?}", calc_key(&seq_key(), &[0; 16], Side::Client)),
            "AesKeyIv(***)"
        );
    }

    proptest! {
        #[test]
        fn v2_roundtrip(key in any::<[u8; 32]>().prop_map(|s| {
                            let mut k = [0u8; 256];
                            for (i, b) in k.iter_mut().enumerate() { *b = s[i % 32] ^ (i as u8); }
                            AuthKey::from_bytes(k)
                        }),
                        words in proptest::collection::vec(any::<u32>(), 0..64),
                        extra in 0usize..4,
                        pad_byte in any::<u8>()) {
            let mut plain = vec![0x11; 28];
            plain.extend_from_slice(&u32::try_from(words.len() * 4).unwrap().to_le_bytes());
            for w in &words { plain.extend_from_slice(&w.to_le_bytes()); }
            let pad = padding_len(plain.len()) + extra * 16;
            let padding = vec![pad_byte; pad];
            let mut out = Vec::new();
            encrypt_data_v2_into(&plain, &padding, &key, Side::Server, &mut out).unwrap();
            let dec = decrypt_data_v2(&out, &key, Side::Server).unwrap();
            prop_assert_eq!(&dec[..plain.len()], &plain[..]);
            prop_assert_eq!(&dec[plain.len()..], &padding[..]);
        }
    }
}
