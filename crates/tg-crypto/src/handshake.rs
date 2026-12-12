//! Stateless helpers for the auth-key handshake (`/mtproto/auth_key`): temporary AES key/IV
//! from nonces, `server_DH_inner_data` answer decryption/verification,
//! `client_DH_inner_data` encryption, nonce hashes and the first server salt.
//!
//! Nonces are opaque raw bytes (`int128` → `[u8; 16]`, `int256` → `[u8; 32]`) and are never
//! converted to integers.

use subtle::ConstantTimeEq;

use crate::CryptoError;
use crate::aes_ige::{ige_decrypt, ige_encrypt};
use crate::hash::sha1;
use crate::mtp2::AesKeyIv;
use crate::util::{collect_array, sub, xor_arrays};

/// Temporary AES key/IV used to encrypt `server_DH_inner_data` / `client_DH_inner_data`:
///
/// ```text
/// h1 = SHA1(new_nonce ‖ server_nonce); h2 = SHA1(server_nonce ‖ new_nonce); h3 = SHA1(new_nonce ‖ new_nonce)
/// key = h1 ‖ h2[0..12];  iv = h2[12..20] ‖ h3 ‖ new_nonce[0..4]
/// ```
#[must_use]
pub fn generate_key_data_from_nonce(server_nonce: &[u8; 16], new_nonce: &[u8; 32]) -> AesKeyIv {
    let h1 = sha1(&[new_nonce, server_nonce]);
    let h2 = sha1(&[server_nonce, new_nonce]);
    let h3 = sha1(&[new_nonce, new_nonce]);
    AesKeyIv {
        key: collect_array(h1.iter().chain(sub(&h2, 0, 12))),
        iv: collect_array(sub(&h2, 12, 8).chain(h3.iter()).chain(sub(new_nonce, 0, 4))),
    }
}

/// Decrypts `server_DH_params_ok.encrypted_answer`, returning
/// `SHA1(answer)[20] ‖ answer ‖ padding`. Parse `server_DH_inner_data` from offset 20, then call
/// [`verify_server_dh_answer`] with the parsed length before trusting any field.
///
/// # Errors
/// [`CryptoError::NotBlockAligned`] if the length is not a multiple of 16.
pub fn decrypt_server_dh_answer(
    encrypted_answer: &[u8],
    key_iv: &AesKeyIv,
) -> Result<Vec<u8>, CryptoError> {
    let mut buf = encrypted_answer.to_vec();
    ige_decrypt(&mut buf, &key_iv.key, &key_iv.iv)?;
    Ok(buf)
}

/// Verifies a decrypted answer: `answer_with_hash[0..20] == SHA1(answer_with_hash[20..20+inner_len])`
/// and the trailing padding is shorter than 16 bytes. Returns the inner answer bytes.
///
/// # Errors
/// [`CryptoError::AnswerBadPadding`] or [`CryptoError::AnswerHashMismatch`].
pub fn verify_server_dh_answer(
    answer_with_hash: &[u8],
    inner_len: usize,
) -> Result<&[u8], CryptoError> {
    let end = inner_len
        .checked_add(20)
        .ok_or(CryptoError::AnswerBadPadding)?;
    let (hash, rest) = answer_with_hash
        .split_first_chunk::<20>()
        .ok_or(CryptoError::AnswerBadPadding)?;
    let inner = rest.get(..inner_len).ok_or(CryptoError::AnswerBadPadding)?;
    let padding = answer_with_hash
        .len()
        .checked_sub(end)
        .ok_or(CryptoError::AnswerBadPadding)?;
    if padding >= 16 {
        return Err(CryptoError::AnswerBadPadding);
    }
    if !bool::from(sha1(&[inner]).ct_eq(hash)) {
        return Err(CryptoError::AnswerHashMismatch);
    }
    Ok(inner)
}

/// Builds `set_client_DH_params.encrypted_data`:
/// `IGE(SHA1(cdi) ‖ cdi ‖ random[pad])` with `pad = (16 - (20 + len) % 16) % 16`.
/// `random_padding` must hold at least 15 bytes; only the needed prefix is used.
///
/// # Errors
/// [`CryptoError::InvalidLength`] if `random_padding` is too short.
pub fn encrypt_client_dh_inner_data(
    client_dh_inner_data: &[u8],
    random_padding: &[u8],
    key_iv: &AesKeyIv,
) -> Result<Vec<u8>, CryptoError> {
    let len = client_dh_inner_data
        .len()
        .checked_add(20)
        .ok_or(CryptoError::InvalidLength {
            what: "client_DH_inner_data",
            len: client_dh_inner_data.len(),
        })?;
    let padded = len
        .checked_next_multiple_of(16)
        .ok_or(CryptoError::InvalidLength {
            what: "client_DH_inner_data",
            len,
        })?;
    let pad_len = padded.saturating_sub(len);
    let pad = random_padding
        .get(..pad_len)
        .ok_or(CryptoError::InvalidLength {
            what: "random_padding",
            len: random_padding.len(),
        })?;
    let mut buf = Vec::with_capacity(padded);
    buf.extend_from_slice(&sha1(&[client_dh_inner_data]));
    buf.extend_from_slice(client_dh_inner_data);
    buf.extend_from_slice(pad);
    ige_encrypt(&mut buf, &key_iv.key, &key_iv.iv)?;
    Ok(buf)
}

/// Expected `server_DH_params_fail.new_nonce_hash`: `SHA1(new_nonce)[4..20]` (all 32 bytes hashed).
#[must_use]
pub fn dh_fail_new_nonce_hash(new_nonce: &[u8; 32]) -> [u8; 16] {
    collect_array(sha1(&[new_nonce]).iter().skip(4))
}

/// First server salt after the handshake: `i64_le(new_nonce[0..8] XOR server_nonce[0..8])`.
#[must_use]
pub fn first_server_salt(new_nonce: &[u8; 32], server_nonce: &[u8; 16]) -> i64 {
    let a: [u8; 8] = collect_array(new_nonce.iter());
    let b: [u8; 8] = collect_array(server_nonce.iter());
    i64::from_le_bytes(xor_arrays(&a, &b))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::test_util::seq;

    #[test]
    fn key_from_nonce_vector() {
        let kv = generate_key_data_from_nonce(&seq::<16>(), &seq::<32>());
        assert_eq!(
            hex::encode(kv.key),
            "0758f1533b615d24f6e8a94a6fcbee0a55eaab2217d7295ca9213d1a2d7d16a6"
        );
        assert_eq!(
            hex::encode(kv.iv),
            "5a84108e9805656ce864070e166e6218f6783e8511471a5ab7802cf200010203"
        );
    }

    #[test]
    fn key_from_little_endian_nonces() {
        // Nonces given as little-endian integers.
        let mut server_nonce = [0u8; 16];
        server_nonce[..8].copy_from_slice(&123_456_789_u64.to_le_bytes());
        let mut new_nonce = [0u8; 32];
        new_nonce[..8].copy_from_slice(&1_234_567_u64.to_le_bytes());
        let kv = generate_key_data_from_nonce(&server_nonce, &new_nonce);
        assert_eq!(
            hex::encode(kv.key),
            "345c11141f0a9f0fe4026bcf5a3b6b41ab96cac1c29557d087450e01a001a990"
        );
        assert_eq!(
            hex::encode(kv.iv),
            "d40823854f5e0ef2518c58a4ef76e3476cd91004f32ff8cbbbdca87587d61200"
        );
    }

    #[test]
    fn dh_fail_hash_vector() {
        assert_eq!(
            hex::encode(dh_fail_new_nonce_hash(&seq::<32>())),
            "ea5322c4d9986d06680a781392f9a642"
        );
    }

    #[test]
    fn answer_roundtrip_and_checks() {
        let kv = generate_key_data_from_nonce(&[7; 16], &[9; 32]);
        let inner = b"server_DH_inner_data....".to_vec(); // 24 bytes
        // Reuse the client-side builder to produce a well-formed answer.
        let enc = encrypt_client_dh_inner_data(&inner, &[0xee; 15], &kv).unwrap();
        assert_eq!(enc.len(), 48);
        let dec = decrypt_server_dh_answer(&enc, &kv).unwrap();
        assert_eq!(
            verify_server_dh_answer(&dec, inner.len()).unwrap(),
            &inner[..]
        );
        // Declared length too large / too small (padding >= 16).
        assert_eq!(
            verify_server_dh_answer(&dec, inner.len() + 5),
            Err(CryptoError::AnswerBadPadding)
        );
        assert_eq!(
            verify_server_dh_answer(&dec, inner.len() - 20),
            Err(CryptoError::AnswerBadPadding)
        );
        // Hash mismatch.
        let mut bad = dec.clone();
        bad[25] ^= 1;
        assert_eq!(
            verify_server_dh_answer(&bad, inner.len()),
            Err(CryptoError::AnswerHashMismatch)
        );
        assert_eq!(
            verify_server_dh_answer(&[0; 10], 0),
            Err(CryptoError::AnswerBadPadding)
        );
        assert_eq!(
            decrypt_server_dh_answer(&enc[..47], &kv),
            Err(CryptoError::NotBlockAligned { len: 47 })
        );
        assert!(encrypt_client_dh_inner_data(&inner, &[0; 3], &kv).is_err());
    }

    #[test]
    fn first_salt_is_xor() {
        let mut nn = [0u8; 32];
        nn[0] = 0xff;
        let mut sn = [0u8; 16];
        sn[0] = 0x0f;
        sn[7] = 0x80;
        assert_eq!(
            first_server_salt(&nn, &sn),
            i64::from_le_bytes([0xf0, 0, 0, 0, 0, 0, 0, 0x80])
        );
    }
}
