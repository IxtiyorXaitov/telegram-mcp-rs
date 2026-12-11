//! The 2048-bit MTProto authorization key.

use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::CryptoError;
use crate::hash::sha1;
use crate::util::collect_array;

/// Length of an auth key in bytes.
pub const AUTH_KEY_LEN: usize = 256;

/// MTProto authorization key: always exactly 256 bytes (`g_ab` left-padded with zeros).
///
/// `aux_hash = SHA1(key)[0..8]`, `key_id = SHA1(key)[12..20]` (the raw wire bytes of
/// `auth_key_id`). The key is wiped on drop and never printed by `Debug`.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct AuthKey {
    data: [u8; AUTH_KEY_LEN],
    aux_hash: [u8; 8],
    key_id: [u8; 8],
}

impl AuthKey {
    /// Builds a key from its 256 raw bytes.
    #[must_use]
    pub fn from_bytes(data: [u8; AUTH_KEY_LEN]) -> Self {
        let sha = sha1(&[&data]);
        Self {
            data,
            aux_hash: collect_array(sha.iter()),
            key_id: collect_array(sha.iter().skip(12)),
        }
    }

    /// Builds a key from a slice that must be exactly 256 bytes long.
    ///
    /// # Errors
    /// [`CryptoError::InvalidLength`] for any other length.
    pub fn from_slice(data: &[u8]) -> Result<Self, CryptoError> {
        let arr: [u8; AUTH_KEY_LEN] = data.try_into().map_err(|_| CryptoError::InvalidLength {
            what: "auth_key",
            len: data.len(),
        })?;
        Ok(Self::from_bytes(arr))
    }

    /// The raw 256 key bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; AUTH_KEY_LEN] {
        &self.data
    }

    /// `auth_key_id` as it appears on the wire (8 raw bytes).
    #[must_use]
    pub fn key_id(&self) -> [u8; 8] {
        self.key_id
    }

    /// `aux_hash` (first 8 bytes of SHA-1); also the `retry_id` after `dh_gen_retry` (as i64 LE).
    #[must_use]
    pub fn aux_hash(&self) -> [u8; 8] {
        self.aux_hash
    }

    /// `new_nonce_hash{number}` for `dh_gen_ok` (1), `dh_gen_retry` (2) and `dh_gen_fail` (3):
    /// `SHA1(new_nonce ‖ [number] ‖ aux_hash)[4..20]`.
    #[must_use]
    pub fn calc_new_nonce_hash(&self, new_nonce: &[u8; 32], number: u8) -> [u8; 16] {
        let sha = sha1(&[new_nonce, &[number], &self.aux_hash]);
        collect_array(sha.iter().skip(4))
    }
}

impl ConstantTimeEq for AuthKey {
    fn ct_eq(&self, other: &Self) -> subtle::Choice {
        self.data.ct_eq(&other.data)
    }
}

impl PartialEq for AuthKey {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other).into()
    }
}

impl Eq for AuthKey {}

impl core::fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        struct Hex<'a>(&'a [u8]);
        impl core::fmt::Debug for Hex<'_> {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
        }
        f.debug_struct("AuthKey")
            .field("key_id", &Hex(&self.key_id))
            .field("data", &"***")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn seq_key() -> AuthKey {
        AuthKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
    }

    fn seq_nonce() -> [u8; 32] {
        core::array::from_fn(|i| u8::try_from(i).unwrap())
    }

    #[test]
    fn aux_hash_and_key_id_vector() {
        let k = seq_key();
        assert_eq!(hex::encode(k.aux_hash()), "4916d6bdb7f78e68");
        assert_eq!(hex::encode(k.key_id()), "32d1586ea457dfc8");
    }

    #[test]
    fn new_nonce_hashes_vector() {
        let k = seq_key();
        let n = seq_nonce();
        let expect = [
            (1, 258_944_117_842_285_651_226_187_582_903_746_985_063_u128),
            (2, 324_588_944_215_647_649_895_949_797_213_421_233_055),
            (3, 100_989_356_540_453_064_705_070_297_823_778_556_733),
        ];
        for (number, value) in expect {
            // The expected values are the 16 bytes read as a big-endian integer.
            assert_eq!(k.calc_new_nonce_hash(&n, number), value.to_be_bytes());
        }
        assert_eq!(
            hex::encode(k.calc_new_nonce_hash(&n, 1)),
            "c2ced2b33e593a55d27f4a5dabee7c67"
        );
        assert_eq!(
            hex::encode(k.calc_new_nonce_hash(&n, 2)),
            "f4318e85bd2ff3be84d9fefce3dce39f"
        );
        assert_eq!(
            hex::encode(k.calc_new_nonce_hash(&n, 3)),
            "4bf9d7b37db413ee431d28517631cb3d"
        );
    }

    #[test]
    fn from_slice_length_checked() {
        assert!(AuthKey::from_slice(&[0; 255]).is_err());
        assert!(AuthKey::from_slice(&[0; 257]).is_err());
        assert_eq!(
            AuthKey::from_slice(seq_key().as_bytes()).unwrap(),
            seq_key()
        );
    }

    #[test]
    fn debug_is_redacted() {
        let s = format!("{:?}", seq_key());
        assert_eq!(s, "AuthKey { key_id: 32d1586ea457dfc8, data: \"***\", .. }");
    }
}
