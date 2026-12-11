//! MTProto cryptographic primitives (sans-IO).
//!
//! Everything here is synchronous and deterministic: randomness is always passed in by the
//! caller as byte slices, so every function can be replayed against recorded vectors
//! (`crates/tg-crypto/tests/data/m2_test_vectors.txt`). No function panics on malformed input;
//! errors are reported through [`CryptoError`].
//!
//! Modules:
//! - [`aes_ige`], [`aes_ctr`]: AES-256-IGE (Telegram IV convention) and AES-256-CTR.
//! - [`hash`]: SHA-1 / SHA-256 over multiple slices.
//! - [`auth_key`]: [`AuthKey`] (zeroized, redacted `Debug`).
//! - [`mtp2`]: MTProto 2.0 `msg_key`, key derivation, envelope encrypt/decrypt with all
//!   stateless incoming checks.
//! - [`handshake`]: nonce-derived temporary keys and other stateless handshake helpers.
//! - [`rsa`]: embedded server keys, fingerprints, `RSA_PAD`.
//! - [`factorize`]: `pq` factorization.
//! - [`dh`]: DH prime/generator validation, `g_a`/`g_b` range checks, `g_b`/auth key computation.
//! - [`srp`]: 2FA SRP check (`A`, `M1`).

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

pub mod aes_ctr;
pub mod aes_ige;
pub mod auth_key;
mod bigint;
pub mod dh;
mod error;
pub mod factorize;
pub mod handshake;
pub mod hash;
pub mod mtp2;
pub mod rsa;
pub mod srp;
mod util;

pub use aes_ctr::AesCtr;
pub use aes_ige::{ige_decrypt, ige_encrypt};
pub use auth_key::AuthKey;
pub use bigint::modpow;
pub use dh::{DhOutcome, DhParams, SafePrimeCache};
pub use error::CryptoError;
pub use factorize::factorize;
pub use mtp2::{AesKeyIv, Side, decrypt_data_v2, encrypt_data_v2};
pub use rsa::RsaPublicKey;
pub use srp::{SrpAnswer, SrpInput};

#[cfg(test)]
mod test_util {
    #![allow(clippy::unwrap_used)]

    /// `[0, 1, 2, ..., N-1]`.
    pub(crate) fn seq<const N: usize>() -> [u8; N] {
        core::array::from_fn(|i| u8::try_from(i % 256).unwrap())
    }

    /// The auth key `00 01 .. ff` used by most test vectors.
    pub(crate) fn seq_key() -> crate::AuthKey {
        crate::AuthKey::from_bytes(seq::<256>())
    }

    pub(crate) fn unhex(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }
}
