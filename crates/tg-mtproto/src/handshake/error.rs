//! Handshake error type.

use tg_crypto::CryptoError;
use thiserror::Error;
use tl_mtproto::runtime::DeserializeError;

/// Why a handshake attempt was abandoned.
///
/// Every variant aborts the current attempt; nothing derived from the offending server data is
/// sent. The usual policy is to start again from
/// [`step1`](super::step1) with fresh randomness a few times before giving up. Variants never
/// carry secret material, so they can be logged.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum HandshakeError {
    /// The caller supplied fewer random bytes than the step needs.
    #[error("not enough randomness for {what}: need at least {needed} bytes, got {got}")]
    NotEnoughRandom {
        /// Which input was short.
        what: &'static str,
        /// Minimum length.
        needed: usize,
        /// Supplied length.
        got: usize,
    },
    /// The [`Step2Options`](super::Step2Options) are unusable.
    #[error("invalid handshake options: {0}")]
    InvalidOptions(&'static str),
    /// A server response could not be decoded.
    #[error("malformed {what}: {source}")]
    Malformed {
        /// TL type being decoded.
        what: &'static str,
        /// Decoder error.
        #[source]
        source: DeserializeError,
    },
    /// A response decoded to a constructor this step does not handle.
    #[error("unexpected constructor {id:#010x} for {what}")]
    UnexpectedConstructor {
        /// TL type being decoded.
        what: &'static str,
        /// Constructor id.
        id: u32,
    },
    /// The server did not echo our `nonce`.
    #[error("nonce mismatch in {0}")]
    NonceMismatch(&'static str),
    /// The server did not echo the `server_nonce` from `resPQ`.
    #[error("server_nonce mismatch in {0}")]
    ServerNonceMismatch(&'static str),
    /// `resPQ.pq` is not a usable product of two distinct factors.
    #[error("invalid pq: {0}")]
    BadPq(&'static str),
    /// None of the fingerprints offered in `resPQ` belongs to a known RSA key.
    #[error("no known RSA key for server fingerprints {0:x?}")]
    UnknownFingerprints(Vec<i64>),
    /// `server_DH_params_fail` with a correct `new_nonce_hash`: the server refused this attempt.
    #[error("server refused to provide DH params")]
    ServerDhParamsFail,
    /// `server_DH_params_fail` whose `new_nonce_hash` does not match our `new_nonce`.
    #[error("server_DH_params_fail with a mismatching new_nonce_hash")]
    BadDhParamsFailHash,
    /// `server_DH_params_ok.encrypted_answer` is not a whole number of AES blocks.
    #[error("encrypted answer length {0} is not a multiple of 16")]
    AnswerNotAligned(usize),
    /// `new_nonce_hash1/2/3` in `dh_gen_ok/retry/fail` does not match the key we computed.
    #[error("new_nonce_hash{number} mismatch")]
    BadNewNonceHash {
        /// 1 for `dh_gen_ok`, 2 for `dh_gen_retry`, 3 for `dh_gen_fail`.
        number: u8,
    },
    /// The server kept answering `dh_gen_retry` past [`MAX_DH_RETRIES`](super::MAX_DH_RETRIES).
    #[error("too many dh_gen_retry answers")]
    TooManyRetries,
    /// A cryptographic check or primitive failed: answer hash or padding, DH prime or generator
    /// validation, `g_a`/`g_b` range, factorization, `RSA_PAD`.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}
