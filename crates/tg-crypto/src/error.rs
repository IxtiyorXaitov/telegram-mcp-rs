//! Error type shared by every primitive in this crate.

use thiserror::Error;

/// Errors produced by `tg-crypto`.
///
/// Variants are deliberately coarse and never carry secret material, so they can be logged.
/// Callers (handshake / envelope layers) map them to "drop the message", "abort the handshake"
/// or "retry with fresh randomness" as documented on each variant.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CryptoError {
    /// Input of a block mode is not a multiple of the 16-byte AES block size.
    #[error("input length {len} is not a multiple of 16")]
    NotBlockAligned {
        /// Offending length.
        len: usize,
    },
    /// A fixed-size or bounded input had the wrong length.
    #[error("invalid length for {what}: {len}")]
    InvalidLength {
        /// Which input was wrong.
        what: &'static str,
        /// Offending length.
        len: usize,
    },
    /// MTProto 2.0 padding outside `12..=1024` bytes or not aligning the payload to 16 bytes.
    #[error("invalid MTProto 2.0 padding length {len}")]
    BadPadding {
        /// Offending padding length.
        len: usize,
    },
    /// Encrypted packet is too short or not aligned (security check, drop the packet).
    #[error("encrypted packet has invalid length {len}")]
    BadPacketLength {
        /// Offending length.
        len: usize,
    },
    /// `auth_key_id` of an incoming packet does not match our key (security check).
    #[error("auth_key_id mismatch")]
    AuthKeyIdMismatch,
    /// Recomputed `msg_key` differs from the received one (security check, drop silently).
    #[error("msg_key mismatch")]
    MsgKeyMismatch,
    /// `msg_len` inside a decrypted message is inconsistent (alignment, bounds or padding size).
    #[error("invalid inner message length")]
    BadMessageLength,
    /// `RSA_PAD` input longer than 144 bytes.
    #[error("RSA_PAD data too long: {len} > 144")]
    RsaDataTooLong {
        /// Offending length.
        len: usize,
    },
    /// Not enough randomness was supplied to `RSA_PAD` (every `temp_key` attempt produced a value >= n).
    #[error("RSA_PAD ran out of supplied randomness")]
    RsaPadEntropyExhausted,
    /// Raw RSA input is not smaller than the modulus.
    #[error("RSA input is not smaller than the modulus")]
    RsaInputTooLarge,
    /// An RSA public key could not be parsed or is unusable.
    #[error("invalid RSA public key: {0}")]
    InvalidRsaKey(&'static str),
    /// `pq` could not be split into two non-trivial factors.
    #[error("failed to factorize pq")]
    FactorizationFailed,
    /// DH / SRP prime rejected (size, primality or safe-prime test).
    #[error("bad DH prime: {0}")]
    BadDhPrime(&'static str),
    /// Generator outside `2..=7`.
    #[error("bad g: {0}")]
    BadG(i32),
    /// Generator does not generate the subgroup of order `(p-1)/2` for this prime.
    #[error("g = {0} does not satisfy the residue condition for this prime")]
    BadGForPrime(i32),
    /// Server `g_a` outside `(2^1984, p - 2^1984)`: abort the handshake.
    #[error("g_a out of range")]
    GaOutOfRange,
    /// Our `g_b` outside `(2^1984, p - 2^1984)`: retry with a fresh `b`.
    #[error("g_b out of range, retry with a new b")]
    GbOutOfRange,
    /// Decrypted `server_DH_inner_data` failed its SHA-1 check.
    #[error("server DH answer hash mismatch")]
    AnswerHashMismatch,
    /// Decrypted `server_DH_inner_data` has 16 or more bytes of padding, or is shorter than declared.
    #[error("server DH answer has invalid padding")]
    AnswerBadPadding,
    /// SRP: server `srp_B` is outside the accepted range.
    #[error("SRP: bad srp_B")]
    SrpBadB,
    /// SRP: `A = g^a mod p` or `u` failed its check; retry with fresh randomness.
    #[error("SRP: bad random a, retry with new randomness")]
    SrpBadA,
    /// SRP: `t = (B - k*v) mod p` failed `is_good_mod_exp_first`.
    #[error("SRP: bad (B - k*v) mod p")]
    SrpBadT,
    /// A stream cipher ran past the end of its keystream (cannot happen with a 128-bit counter).
    #[error("stream cipher keystream exhausted")]
    KeystreamExhausted,
}
