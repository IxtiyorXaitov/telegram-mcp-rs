//! AES-256-IGE with Telegram's IV convention.
//!
//! Decision: hand-written over `aes::Aes256` instead of the `ige` crate. The spec
//! (`m2_crypto_auth_transport.md` §1) recommends it, it is ~30 lines, it avoids one dependency and
//! the IV half-ordering is pinned by the known-answer tests below.
//!
//! The 32-byte IV is split as `y_prev = iv[0..16]` ("previous ciphertext") and
//! `x_prev = iv[16..32]` ("previous plaintext"):
//!
//! ```text
//! encrypt: y = AES_enc(x ^ y_prev) ^ x_prev; x_prev = x; y_prev = y
//! decrypt: x = AES_dec(y ^ x_prev) ^ y_prev; y_prev = y; x_prev = x
//! ```

use aes::Aes256;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};

use crate::CryptoError;
use crate::util::{collect_array, xor_arrays};

fn split_iv(iv: &[u8; 32]) -> ([u8; 16], [u8; 16]) {
    (collect_array(iv.iter()), collect_array(iv.iter().skip(16)))
}

fn blocks(buf: &mut [u8]) -> Result<&mut [[u8; 16]], CryptoError> {
    let len = buf.len();
    let (blocks, rest) = buf.as_chunks_mut::<16>();
    if rest.is_empty() {
        Ok(blocks)
    } else {
        Err(CryptoError::NotBlockAligned { len })
    }
}

/// Encrypts `buf` in place with AES-256-IGE.
///
/// # Errors
/// [`CryptoError::NotBlockAligned`] if `buf.len()` is not a multiple of 16 (no silent padding;
/// callers pad explicitly with random bytes). `buf` is untouched in that case.
pub fn ige_encrypt(buf: &mut [u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<(), CryptoError> {
    let blocks = blocks(buf)?;
    let cipher = Aes256::new(&(*key).into());
    let (mut y_prev, mut x_prev) = split_iv(iv);
    for block in blocks {
        let x = *block;
        let mut t = xor_arrays(&x, &y_prev);
        cipher.encrypt_block((&mut t).into());
        let y = xor_arrays(&t, &x_prev);
        *block = y;
        x_prev = x;
        y_prev = y;
    }
    Ok(())
}

/// Decrypts `buf` in place with AES-256-IGE.
///
/// # Errors
/// [`CryptoError::NotBlockAligned`] if `buf.len()` is not a multiple of 16.
pub fn ige_decrypt(buf: &mut [u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<(), CryptoError> {
    let blocks = blocks(buf)?;
    let cipher = Aes256::new(&(*key).into());
    let (mut y_prev, mut x_prev) = split_iv(iv);
    for block in blocks {
        let y = *block;
        let mut t = xor_arrays(&y, &x_prev);
        cipher.decrypt_block((&mut t).into());
        let x = xor_arrays(&t, &y_prev);
        *block = x;
        y_prev = y;
        x_prev = x;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::*;
    use proptest::prelude::*;

    fn seq32() -> [u8; 32] {
        core::array::from_fn(|i| u8::try_from(i).unwrap())
    }

    #[test]
    fn reference_v2_ige_encrypt_vector() {
        let mut buf = seq32();
        ige_encrypt(&mut buf, &seq32(), &seq32()).unwrap();
        assert_eq!(
            hex::encode(buf),
            "e28112a53e5c89c7b1ea8071c133699fd4e86b26c4bac9fc5af1ab8ce27a44a4"
        );
    }

    #[test]
    fn reference_v2_ige_decrypt_vector() {
        let mut buf = seq32();
        ige_decrypt(&mut buf, &seq32(), &seq32()).unwrap();
        assert_eq!(
            hex::encode(buf),
            "e5777afacd7b2c16f7ac40cae61ef603fee6098fb8a8860ab9ee672cd7e5bacc"
        );
    }

    #[test]
    fn fips197_aes256_single_block() {
        // FIPS-197 C.3. With a zero IV the first IGE block equals a raw AES block.
        let key: [u8; 32] = seq32();
        let mut buf: [u8; 16] = hex::decode("00112233445566778899aabbccddeeff")
            .unwrap()
            .try_into()
            .unwrap();
        ige_encrypt(&mut buf, &key, &[0; 32]).unwrap();
        assert_eq!(hex::encode(buf), "8ea2b7ca516745bfeafc49904b496089");
    }

    #[test]
    fn rejects_unaligned_input() {
        let mut buf = [0u8; 17];
        assert_eq!(
            ige_encrypt(&mut buf, &[0; 32], &[0; 32]),
            Err(CryptoError::NotBlockAligned { len: 17 })
        );
        assert_eq!(
            ige_decrypt(&mut buf[..15], &[0; 32], &[0; 32]),
            Err(CryptoError::NotBlockAligned { len: 15 })
        );
        let mut empty: [u8; 0] = [];
        assert!(ige_encrypt(&mut empty, &[0; 32], &[0; 32]).is_ok());
    }

    proptest! {
        #[test]
        fn roundtrip(key in any::<[u8; 32]>(), iv in any::<[u8; 32]>(),
                     data in proptest::collection::vec(any::<u8>(), 0..32usize)
                         .prop_flat_map(|v| proptest::collection::vec(any::<u8>(), v.len() * 16))) {
            let mut buf = data.clone();
            ige_encrypt(&mut buf, &key, &iv).unwrap();
            if !data.is_empty() {
                prop_assert_ne!(&buf, &data);
            }
            ige_decrypt(&mut buf, &key, &iv).unwrap();
            prop_assert_eq!(buf, data);
        }
    }
}
