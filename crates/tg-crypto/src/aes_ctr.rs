//! AES-256-CTR (128-bit big-endian whole-block counter) for obfuscated transports and CDN.

use aes::Aes256;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};

use crate::CryptoError;

/// One direction of an AES-256-CTR stream. The keystream is continuous across calls, so keep one
/// instance per direction for the lifetime of the connection.
pub struct AesCtr(Ctr128BE<Aes256>);

impl AesCtr {
    /// Creates a stream with the given key and initial 16-byte counter block.
    #[must_use]
    pub fn new(key: &[u8; 32], iv: &[u8; 16]) -> Self {
        Self(Ctr128BE::<Aes256>::new(&(*key).into(), &(*iv).into()))
    }

    /// XORs the next `buf.len()` keystream bytes into `buf` (encrypts and decrypts alike).
    ///
    /// # Errors
    /// [`CryptoError::KeystreamExhausted`] after 2^128 blocks (unreachable in practice).
    pub fn apply_keystream(&mut self, buf: &mut [u8]) -> Result<(), CryptoError> {
        self.0
            .try_apply_keystream(buf)
            .map_err(|_| CryptoError::KeystreamExhausted)
    }
}

impl core::fmt::Debug for AesCtr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AesCtr(***)")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn nist_sp800_38a_f5_5_ctr_aes256() {
        let key: [u8; 32] =
            hex::decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
                .unwrap()
                .try_into()
                .unwrap();
        let iv: [u8; 16] = hex::decode("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")
            .unwrap()
            .try_into()
            .unwrap();
        let mut buf =
            hex::decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51")
                .unwrap();
        let mut c = AesCtr::new(&key, &iv);
        // Split across calls to check keystream continuity.
        c.apply_keystream(&mut buf[..5]).unwrap();
        c.apply_keystream(&mut buf[5..]).unwrap();
        assert_eq!(
            hex::encode(&buf),
            "601ec313775789a5b7a7f504bbf3d228f443e3ca4d62b59aca84e990cacaf5c5"
        );
    }

    #[test]
    fn roundtrip_and_debug_redacted() {
        let mut enc = AesCtr::new(&[1; 32], &[2; 16]);
        let mut dec = AesCtr::new(&[1; 32], &[2; 16]);
        let mut buf = b"obfuscated transport".to_vec();
        enc.apply_keystream(&mut buf).unwrap();
        assert_ne!(buf, b"obfuscated transport");
        dec.apply_keystream(&mut buf).unwrap();
        assert_eq!(buf, b"obfuscated transport");
        assert_eq!(format!("{enc:?}"), "AesCtr(***)");
    }
}
