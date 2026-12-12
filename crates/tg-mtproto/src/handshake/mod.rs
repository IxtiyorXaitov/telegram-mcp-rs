//! Auth key creation (`/mtproto/auth_key`) as a sans-IO state machine.
//!
//! The caller owns the connection, the clock and the random number generator:
//!
//! 1. [`step1`] with 16 random bytes, send the returned `req_pq_multi`.
//! 2. [`step2`] with the `resPQ` body, send `req_DH_params`.
//! 3. [`step3`] with the `Server_DH_Params` body and the current Unix time, send
//!    `set_client_DH_params`.
//! 4. [`finish`] with the `Set_client_DH_params_answer` body:
//!    - [`Outcome::Done`]: the key is ready;
//!    - [`Outcome::Retry`]: call [`retry`] with fresh randomness, send the new
//!      `set_client_DH_params` and go back to [`finish`];
//!    - [`Outcome::Restart`]: the server answered `dh_gen_fail`, start over from [`step1`].
//!
//! Requests and responses are bare TL bodies; wrap them in [`crate::plain`] messages.
//!
//! Every check from the spec is applied, including the answer SHA-1,
//! the safe-prime and generator checks on the server's DH group, `g_a`/`g_b` ranges, a real
//! `retry_id` after `dh_gen_retry`, a 256-byte auth key and the XOR-derived first salt. Any
//! [`HandshakeError`] aborts the attempt.

mod error;

use core::fmt;

use tg_crypto::factorize::factorize_pq_bytes;
use tg_crypto::handshake::{
    decrypt_server_dh_answer, dh_fail_new_nonce_hash, encrypt_client_dh_inner_data,
    first_server_salt, generate_key_data_from_nonce, verify_server_dh_answer,
};
use tg_crypto::mtp2::AesKeyIv;
use tg_crypto::rsa::{BUILTIN_KEYS, RsaPublicKey, rsa_pad_encrypt};
use tg_crypto::{AuthKey, DhOutcome, DhParams, SafePrimeCache};
use tl_mtproto::runtime::{Cursor, Deserializable, DeserializeError, Serializable};
use tl_mtproto::{enums, functions, types};
use zeroize::{Zeroize, Zeroizing};

pub use error::HandshakeError;

/// Length of `new_nonce`, taken from the front of the step 2 randomness.
const NEW_NONCE_LEN: usize = 32;
/// `RSA_PAD` pads the inner data to 192 bytes before the first `temp_key`.
const RSA_PAD_LEN: usize = 192;
/// Length of one `RSA_PAD` `temp_key`.
const RSA_TEMP_KEY_LEN: usize = 32;
/// Length of the DH exponent `b`.
const DH_B_LEN: usize = 256;

/// Smallest step 2 randomness: `new_nonce`, the `RSA_PAD` padding and one `temp_key`.
pub const STEP2_MIN_RANDOM_LEN: usize = NEW_NONCE_LEN + RSA_PAD_LEN + RSA_TEMP_KEY_LEN;

/// Recommended step 2 randomness: room for 16 `temp_key` attempts. A single attempt is rejected
/// with probability `1 - n / 2^2048` (about 22% for the test DC key), so 16 attempts all failing
/// is practically impossible.
pub const STEP2_RANDOM_LEN: usize = NEW_NONCE_LEN + RSA_PAD_LEN + 16 * RSA_TEMP_KEY_LEN;

/// Step 3 (and [`retry`]) randomness: the 256-byte exponent `b`, then up to 15 bytes of padding
/// for the encrypted `client_DH_inner_data` (16 are reserved).
pub const STEP3_RANDOM_LEN: usize = DH_B_LEN + 16;

/// How many `dh_gen_retry` answers are accepted before giving up.
pub const MAX_DH_RETRIES: u8 = 5;

/// Offset added to the DC id in `p_q_inner_data_dc` for test DCs.
const TEST_DC_OFFSET: i32 = 10_000;

/// The `dc` value for `p_q_inner_data_dc`: the DC id, plus 10000 for test DCs, negated for
/// media-only DCs.
#[must_use]
pub fn inner_data_dc_id(dc_id: i32, test: bool, media_only: bool) -> i32 {
    let id = if test {
        dc_id.saturating_add(TEST_DC_OFFSET)
    } else {
        dc_id
    };
    if media_only { id.saturating_neg() } else { id }
}

/// What to put into `p_q_inner_data` and which RSA keys to accept.
#[derive(Debug, Clone, Copy, Default)]
pub struct Step2Options<'a> {
    /// The `dc` field (see [`inner_data_dc_id`]). `None` selects the constructors without a DC,
    /// which the server still accepts; new code should always set it.
    pub dc: Option<i32>,
    /// `Some(seconds)` requests a temporary key (`p_q_inner_data_temp[_dc]`) that expires after
    /// that many seconds. Must be positive.
    pub temp_expires_in: Option<i32>,
    /// Keys to consider in addition to the built-in ones (for example CDN keys received from
    /// `help.getCdnConfig`). They take precedence over a built-in key with the same fingerprint.
    pub extra_keys: &'a [RsaPublicKey],
}

/// State after [`step1`]: the nonce we sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step1 {
    nonce: [u8; 16],
}

/// State after [`step2`]: nonces of this attempt.
pub struct Step2 {
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for Step2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step2").finish_non_exhaustive()
    }
}

/// Everything needed to (re)send `set_client_DH_params` after the server's DH answer passed
/// every check.
struct DhContext {
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: Zeroizing<[u8; 32]>,
    key_iv: AesKeyIv,
    params: DhParams,
    g_a: Vec<u8>,
    time_offset: i32,
    retries: u8,
}

/// State after [`step3`] or [`retry`]: the candidate auth key waiting for the server's verdict.
pub struct Step3 {
    ctx: DhContext,
    auth_key: AuthKey,
}

impl fmt::Debug for Step3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step3")
            .field("retries", &self.ctx.retries)
            .finish_non_exhaustive()
    }
}

/// State after `dh_gen_retry`: pass it to [`retry`].
pub struct RetryState {
    ctx: DhContext,
    retry_id: i64,
}

impl RetryState {
    /// The `retry_id` the next `client_DH_inner_data` will carry: the `aux_hash` of the key the
    /// server rejected, read as a little-endian `long`.
    #[must_use]
    pub const fn retry_id(&self) -> i64 {
        self.retry_id
    }

    /// How many `dh_gen_retry` answers were received so far in this attempt.
    #[must_use]
    pub const fn retries(&self) -> u8 {
        self.ctx.retries
    }
}

impl fmt::Debug for RetryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetryState")
            .field("retries", &self.ctx.retries)
            .finish_non_exhaustive()
    }
}

/// A freshly created auth key.
pub struct Finished {
    /// The 256-byte auth key.
    pub auth_key: AuthKey,
    /// `server_time - local_time` in seconds at the moment of step 3.
    pub time_offset: i32,
    /// First server salt: `new_nonce[0..8] XOR server_nonce[0..8]` as a little-endian `long`.
    pub first_salt: i64,
}

impl fmt::Debug for Finished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Finished")
            .field("auth_key", &self.auth_key)
            .field("time_offset", &self.time_offset)
            .field("first_salt", &"***")
            .finish()
    }
}

/// The server's verdict on `set_client_DH_params`.
#[derive(Debug)]
pub enum Outcome {
    /// `dh_gen_ok`: the key is ready.
    Done(Finished),
    /// `dh_gen_retry`: send a new `set_client_DH_params` via [`retry`].
    Retry(RetryState),
    /// `dh_gen_fail`: start a new handshake from [`step1`].
    Restart,
}

/// Starts a handshake: builds `req_pq_multi` for a random `nonce`.
#[must_use]
pub fn step1(nonce: [u8; 16]) -> (Vec<u8>, Step1) {
    (functions::ReqPqMulti { nonce }.to_bytes(), Step1 { nonce })
}

/// Handles `resPQ` and builds `req_DH_params`.
///
/// `random` is laid out as `new_nonce` (32 bytes), then the `RSA_PAD` padding
/// (192 bytes, only the part not covered by the inner data is used), then one 32-byte `temp_key`
/// per encryption attempt. Supply [`STEP2_RANDOM_LEN`] bytes; at least [`STEP2_MIN_RANDOM_LEN`]
/// are required.
///
/// # Errors
/// [`HandshakeError::NotEnoughRandom`], [`HandshakeError::InvalidOptions`], decoding errors,
/// [`HandshakeError::NonceMismatch`], [`HandshakeError::BadPq`] or a factorization failure,
/// [`HandshakeError::UnknownFingerprints`], and
/// [`CryptoError::RsaPadEntropyExhausted`](tg_crypto::CryptoError::RsaPadEntropyExhausted) if
/// every supplied `temp_key` was rejected (call again with fresh randomness).
pub fn step2(
    state: Step1,
    response: &[u8],
    random: &[u8],
    options: &Step2Options<'_>,
) -> Result<(Vec<u8>, Step2), HandshakeError> {
    let (new_nonce, rsa_random) = random
        .split_first_chunk::<NEW_NONCE_LEN>()
        .filter(|(_, rest)| rest.len() >= RSA_PAD_LEN + RSA_TEMP_KEY_LEN)
        .ok_or(HandshakeError::NotEnoughRandom {
            what: "step 2",
            needed: STEP2_MIN_RANDOM_LEN,
            got: random.len(),
        })?;
    if options.temp_expires_in.is_some_and(|e| e <= 0) {
        return Err(HandshakeError::InvalidOptions(
            "temporary key lifetime must be positive",
        ));
    }
    let new_nonce = Zeroizing::new(*new_nonce);

    let res = types::ResPQ::from_bytes(response).map_err(malformed("resPQ"))?;
    if res.nonce != state.nonce {
        return Err(HandshakeError::NonceMismatch("resPQ"));
    }
    if res.pq.is_empty() || res.pq.len() > 8 {
        return Err(HandshakeError::BadPq("pq must be 1 to 8 bytes long"));
    }
    let (p, q) = factorize_pq_bytes(&res.pq)?;
    if p == q {
        return Err(HandshakeError::BadPq("p and q must be distinct"));
    }
    let key =
        select_key(&res.server_public_key_fingerprints, options.extra_keys).ok_or_else(|| {
            HandshakeError::UnknownFingerprints(res.server_public_key_fingerprints.clone())
        })?;

    let p = min_be_bytes(p);
    let q = min_be_bytes(q);
    let inner = pq_inner_data(&res, &p, &q, &new_nonce, options);
    let encrypted = rsa_pad_encrypt(&inner, key, rsa_random)?;

    let request = functions::ReqDHParams {
        nonce: state.nonce,
        server_nonce: res.server_nonce,
        p,
        q,
        public_key_fingerprint: key.fingerprint(),
        encrypted_data: encrypted.to_vec(),
    }
    .to_bytes();
    Ok((
        request,
        Step2 {
            nonce: state.nonce,
            server_nonce: res.server_nonce,
            new_nonce,
        },
    ))
}

/// Handles `Server_DH_Params`, validates the server's DH group and builds
/// `set_client_DH_params`.
///
/// `random` holds the exponent `b` (256 bytes, big-endian) followed by the padding source (see
/// [`STEP3_RANDOM_LEN`]). `unix_time` is the local time in seconds; the difference to the server
/// time ends up in [`Finished::time_offset`]. `primes` remembers DH primes that already passed the
/// (slow) safe-prime test; the well-known Telegram prime never needs it.
///
/// # Errors
/// Decoding errors, nonce mismatches, [`HandshakeError::ServerDhParamsFail`] /
/// [`HandshakeError::BadDhParamsFailHash`] for `server_DH_params_fail`,
/// [`HandshakeError::AnswerNotAligned`], and [`HandshakeError::Crypto`] for the answer hash and
/// padding, the prime and generator checks and the `g_a`/`g_b` ranges. A `g_b` out of range
/// (probability about 2^-64) also aborts the attempt.
pub fn step3(
    state: Step2,
    response: &[u8],
    random: &[u8; STEP3_RANDOM_LEN],
    unix_time: i64,
    primes: &mut SafePrimeCache,
) -> Result<(Vec<u8>, Step3), HandshakeError> {
    const WHAT: &str = "Server_DH_Params";
    let Step2 {
        nonce,
        server_nonce,
        new_nonce,
    } = state;

    let ok = match enums::ServerDHParams::from_bytes(response).map_err(malformed(WHAT))? {
        enums::ServerDHParams::Ok(ok) => ok,
        enums::ServerDHParams::Fail(fail) => {
            check_nonces(WHAT, (nonce, server_nonce), (fail.nonce, fail.server_nonce))?;
            if fail.new_nonce_hash != dh_fail_new_nonce_hash(&new_nonce) {
                return Err(HandshakeError::BadDhParamsFailHash);
            }
            return Err(HandshakeError::ServerDhParamsFail);
        }
        other => {
            return Err(HandshakeError::UnexpectedConstructor {
                what: WHAT,
                id: other.constructor_id(),
            });
        }
    };
    check_nonces(WHAT, (nonce, server_nonce), (ok.nonce, ok.server_nonce))?;
    if !ok.encrypted_answer.len().is_multiple_of(16) {
        return Err(HandshakeError::AnswerNotAligned(ok.encrypted_answer.len()));
    }

    let key_iv = generate_key_data_from_nonce(&server_nonce, &new_nonce);
    let answer = Zeroizing::new(decrypt_server_dh_answer(&ok.encrypted_answer, &key_iv)?);
    let inner = parse_server_dh_inner_data(&answer)?;
    check_nonces(
        "server_DH_inner_data",
        (nonce, server_nonce),
        (inner.nonce, inner.server_nonce),
    )?;

    let time_offset = clamp_to_i32(i64::from(inner.server_time).saturating_sub(unix_time));
    let params = DhParams::validate(inner.g, &inner.dh_prime, primes)?;
    params.check_g_a(&inner.g_a)?;

    let ctx = DhContext {
        nonce,
        server_nonce,
        new_nonce,
        key_iv,
        params,
        g_a: inner.g_a,
        time_offset,
        retries: 0,
    };
    client_dh(ctx, 0, random)
}

/// Builds a new `set_client_DH_params` after `dh_gen_retry`, with a fresh `b` from `random` (same
/// layout as in [`step3`]) and `retry_id` set to the previous key's `aux_hash`. The DH group, nonces
/// and time offset of the attempt are kept.
///
/// # Errors
/// [`HandshakeError::Crypto`] if the new `g_b` is out of range.
pub fn retry(
    state: RetryState,
    random: &[u8; STEP3_RANDOM_LEN],
) -> Result<(Vec<u8>, Step3), HandshakeError> {
    client_dh(state.ctx, state.retry_id, random)
}

/// Handles `Set_client_DH_params_answer`.
///
/// # Errors
/// Decoding errors, nonce mismatches, [`HandshakeError::BadNewNonceHash`] if the hash for the
/// received variant does not match our key, and [`HandshakeError::TooManyRetries`] once the server
/// has asked for more than [`MAX_DH_RETRIES`] retries.
pub fn finish(state: Step3, response: &[u8]) -> Result<Outcome, HandshakeError> {
    const WHAT: &str = "Set_client_DH_params_answer";
    #[derive(Clone, Copy)]
    enum Verdict {
        Ok,
        Retry,
        Fail,
    }

    let answer = enums::SetClientDHParamsAnswer::from_bytes(response).map_err(malformed(WHAT))?;
    let (verdict, number, got_nonces, hash) = match &answer {
        enums::SetClientDHParamsAnswer::DhGenOk(x) => {
            (Verdict::Ok, 1, (x.nonce, x.server_nonce), x.new_nonce_hash1)
        }
        enums::SetClientDHParamsAnswer::DhGenRetry(x) => (
            Verdict::Retry,
            2,
            (x.nonce, x.server_nonce),
            x.new_nonce_hash2,
        ),
        enums::SetClientDHParamsAnswer::DhGenFail(x) => (
            Verdict::Fail,
            3,
            (x.nonce, x.server_nonce),
            x.new_nonce_hash3,
        ),
        other => {
            return Err(HandshakeError::UnexpectedConstructor {
                what: WHAT,
                id: other.constructor_id(),
            });
        }
    };
    let Step3 { ctx, auth_key } = state;
    check_nonces(WHAT, (ctx.nonce, ctx.server_nonce), got_nonces)?;
    if auth_key.calc_new_nonce_hash(&ctx.new_nonce, number) != hash {
        return Err(HandshakeError::BadNewNonceHash { number });
    }

    match verdict {
        Verdict::Ok => Ok(Outcome::Done(Finished {
            first_salt: first_server_salt(&ctx.new_nonce, &ctx.server_nonce),
            time_offset: ctx.time_offset,
            auth_key,
        })),
        Verdict::Retry => {
            if ctx.retries >= MAX_DH_RETRIES {
                return Err(HandshakeError::TooManyRetries);
            }
            let retries = ctx.retries.saturating_add(1);
            Ok(Outcome::Retry(RetryState {
                retry_id: i64::from_le_bytes(auth_key.aux_hash()),
                ctx: DhContext { retries, ..ctx },
            }))
        }
        Verdict::Fail => Ok(Outcome::Restart),
    }
}

/// Computes `g_b` and the candidate key, then encrypts `client_DH_inner_data`.
fn client_dh(
    ctx: DhContext,
    retry_id: i64,
    random: &[u8; STEP3_RANDOM_LEN],
) -> Result<(Vec<u8>, Step3), HandshakeError> {
    let (b, padding) =
        random
            .split_first_chunk::<DH_B_LEN>()
            .ok_or(HandshakeError::NotEnoughRandom {
                what: "step 3",
                needed: STEP3_RANDOM_LEN,
                got: random.len(),
            })?;
    let DhOutcome { g_b, auth_key } = ctx.params.compute(&ctx.g_a, b)?;
    let inner = Zeroizing::new(
        types::ClientDHInnerData {
            nonce: ctx.nonce,
            server_nonce: ctx.server_nonce,
            retry_id,
            g_b,
        }
        .to_bytes(),
    );
    let encrypted_data = encrypt_client_dh_inner_data(&inner, padding, &ctx.key_iv)?;
    let request = functions::SetClientDHParams {
        nonce: ctx.nonce,
        server_nonce: ctx.server_nonce,
        encrypted_data,
    }
    .to_bytes();
    Ok((request, Step3 { ctx, auth_key }))
}

/// Parses `server_DH_inner_data` from a decrypted answer and checks its SHA-1 and padding before
/// any field is used.
fn parse_server_dh_inner_data(answer: &[u8]) -> Result<types::ServerDHInnerData, HandshakeError> {
    let body = answer.get(20..).unwrap_or_default();
    let mut cursor = Cursor::new(body);
    let inner = types::ServerDHInnerData::deserialize(&mut cursor)
        .map_err(malformed("server_DH_inner_data"))?;
    verify_server_dh_answer(answer, cursor.position())?;
    Ok(inner)
}

/// Serializes the requested `P_Q_inner_data` variant into a buffer wiped on drop.
fn pq_inner_data(
    res: &types::ResPQ,
    p: &[u8],
    q: &[u8],
    new_nonce: &[u8; 32],
    options: &Step2Options<'_>,
) -> Zeroizing<Vec<u8>> {
    let pq = res.pq.clone();
    let (p, q) = (p.to_vec(), q.to_vec());
    let (nonce, server_nonce, new_nonce) = (res.nonce, res.server_nonce, *new_nonce);
    let mut value = match (options.dc, options.temp_expires_in) {
        (None, None) => enums::PQInnerData::from(types::PQInnerData {
            pq,
            p,
            q,
            nonce,
            server_nonce,
            new_nonce,
        }),
        (Some(dc), None) => enums::PQInnerData::from(types::PQInnerDataDc {
            pq,
            p,
            q,
            nonce,
            server_nonce,
            new_nonce,
            dc,
        }),
        (None, Some(expires_in)) => enums::PQInnerData::from(types::PQInnerDataTemp {
            pq,
            p,
            q,
            nonce,
            server_nonce,
            new_nonce,
            expires_in,
        }),
        (Some(dc), Some(expires_in)) => enums::PQInnerData::from(types::PQInnerDataTempDc {
            pq,
            p,
            q,
            nonce,
            server_nonce,
            new_nonce,
            dc,
            expires_in,
        }),
    };
    let bytes = Zeroizing::new(value.to_bytes());
    wipe_new_nonce(&mut value);
    bytes
}

/// Clears the `new_nonce` copy held by a `P_Q_inner_data` value.
fn wipe_new_nonce(value: &mut enums::PQInnerData) {
    match value {
        enums::PQInnerData::PQInnerData(x) => x.new_nonce.zeroize(),
        enums::PQInnerData::Dc(x) => x.new_nonce.zeroize(),
        enums::PQInnerData::Temp(x) => x.new_nonce.zeroize(),
        enums::PQInnerData::TempDc(x) => x.new_nonce.zeroize(),
        _ => {}
    }
}

/// The first server fingerprint (in the server's order) for which we have a key.
fn select_key<'k>(server: &[i64], extra: &'k [RsaPublicKey]) -> Option<&'k RsaPublicKey> {
    server.iter().find_map(|fp| {
        extra
            .iter()
            .chain(BUILTIN_KEYS.iter())
            .find(|k| k.fingerprint() == *fp)
    })
}

fn check_nonces(
    what: &'static str,
    expected: ([u8; 16], [u8; 16]),
    got: ([u8; 16], [u8; 16]),
) -> Result<(), HandshakeError> {
    if got.0 != expected.0 {
        return Err(HandshakeError::NonceMismatch(what));
    }
    if got.1 != expected.1 {
        return Err(HandshakeError::ServerNonceMismatch(what));
    }
    Ok(())
}

fn malformed(what: &'static str) -> impl FnOnce(DeserializeError) -> HandshakeError {
    move |source| HandshakeError::Malformed { what, source }
}

/// Minimal big-endian encoding (at least one byte).
fn min_be_bytes(v: u64) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    let skip = bytes.iter().take_while(|&&b| b == 0).count().min(7);
    bytes.iter().skip(skip).copied().collect()
}

fn clamp_to_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_ids() {
        assert_eq!(inner_data_dc_id(2, false, false), 2);
        assert_eq!(inner_data_dc_id(2, true, false), 10_002);
        assert_eq!(inner_data_dc_id(4, false, true), -4);
        assert_eq!(inner_data_dc_id(2, true, true), -10_002);
        assert_eq!(inner_data_dc_id(i32::MAX, true, true), -i32::MAX);
    }

    #[test]
    fn helpers() {
        assert_eq!(min_be_bytes(0), vec![0]);
        assert_eq!(min_be_bytes(0x0102), vec![1, 2]);
        assert_eq!(min_be_bytes(1_152_574_733), vec![0x44, 0xb2, 0xe5, 0x0d]);
        assert_eq!(clamp_to_i32(i64::MAX), i32::MAX);
        assert_eq!(clamp_to_i32(i64::MIN), i32::MIN);
        assert_eq!(clamp_to_i32(-5), -5);
    }
}
