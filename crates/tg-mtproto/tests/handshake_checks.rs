//! Drives the handshake state machine against an in-process fake server built from `tg-crypto`
//! primitives: inner data variants, RSA key selection, `dh_gen_retry` / `dh_gen_fail`, and one
//! negative test per mandatory check.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::too_many_arguments,
    missing_docs
)]

use tg_crypto::dh::known_dh_prime;
use tg_crypto::handshake::{
    dh_fail_new_nonce_hash, encrypt_client_dh_inner_data, first_server_salt,
    generate_key_data_from_nonce,
};
use tg_crypto::hash::{sha1, sha256};
use tg_crypto::mtp2::AesKeyIv;
use tg_crypto::rsa::{PRODUCTION_KEY, RsaPublicKey, TEST_KEY};
use tg_crypto::{AuthKey, CryptoError, SafePrimeCache, ige_decrypt, ige_encrypt, modpow};
use tg_mtproto::handshake::{
    self, HandshakeError, MAX_DH_RETRIES, Outcome, STEP2_MIN_RANDOM_LEN, STEP2_RANDOM_LEN,
    STEP3_RANDOM_LEN, Step2, Step2Options, Step3,
};
use tl_mtproto::runtime::{Cursor, Deserializable, Serializable};
use tl_mtproto::{enums, types};

const NONCE: [u8; 16] = [0x11; 16];
const SERVER_NONCE: [u8; 16] = [0x22; 16];
const P: u64 = 1_152_574_733;
const Q: u64 = 1_583_590_529;
const NOW: i64 = 1_700_000_000;

/// A throwaway 2048-bit RSA key (e = 65537) so the fake server can open `RSA_PAD` blocks.
const RSA_N: &str = "bfa00f127ce060d5d35523c4207c095947c0f11489c73fcca982c1e0d832bacf7698fa84c2e42d3bb24610da0aedbf44de38ee01083196a5d75b65d2c631d682b8936c5c2a5becd1e86703da3bc036b62885fd2800e66f046b74a7c9746c3d38a3dff65db8962bbda08cfee6d590e57955b70fcac42c2899992281c8ab0bc1eb965d432e40ecfd70a99691017f093f0a8ee03b193ddbef4d420dbe844aad5e5d48a0257f8f09865959ea3c83a6e0ac5776f029d9b9545e286f9a6f2ddf05cbe622c6191c6772409a80a4d738cae6de29e93ced7df8c561967e32807e945e14173bebd0e31197d3a5e1a4275bbf4b58aab7c0946f320cb26d215e254a8559cea5";
const RSA_D: &str = "5a4234f73b54a0a7f6dbf275cdeb3ea80bf1285cc92ccdb343e0b01b8d1a0ffdea59d21e38822b8023cf76de8d2940df5a60ac52561ead5bbe1d71cf9ec518ca07d080c8c4b6f9cc41504c733d93a2f19812cc944c203e0871e8c7a34f303081fe465e8ff482df65793b10518024b8c1b70afbe841109fab01834c684d90c32cb8ac2d5fd5f2c3a036717bb822899388e0164cb16e9e6c52c93484f2da11b53bbc2d7afa02102d680cf1965ddd932740b43242dd84f4311bf9dd7b6f42d19ddbea43dd7706037802b097573efd53c6062c346b2dd7dc8c8d6a821750963985ad86b5fbee2202617335763ae8d36e5828abfd6750914e343bea43b26e9ea8e3c1";

fn unhex(s: &str) -> Vec<u8> {
    hex::decode(s).unwrap()
}

fn test_rsa_key() -> RsaPublicKey {
    RsaPublicKey::from_n_e(&unhex(RSA_N), 65_537).unwrap()
}

/// splitmix64, enough to give every test distinct deterministic "random" bytes.
fn random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn step3_random(seed: u64) -> [u8; STEP3_RANDOM_LEN] {
    random_bytes(seed, STEP3_RANDOM_LEN).try_into().unwrap()
}

fn res_pq(nonce: [u8; 16], pq: Vec<u8>, fingerprints: Vec<i64>) -> Vec<u8> {
    types::ResPQ {
        nonce,
        server_nonce: SERVER_NONCE,
        pq,
        server_public_key_fingerprints: fingerprints,
    }
    .to_bytes()
}

fn default_res_pq() -> Vec<u8> {
    res_pq(
        NONCE,
        (P * Q).to_be_bytes().to_vec(),
        vec![PRODUCTION_KEY.fingerprint()],
    )
}

struct ReqDhParams {
    p: Vec<u8>,
    q: Vec<u8>,
    fingerprint: i64,
    encrypted_data: Vec<u8>,
}

fn parse_req_dh_params(req: &[u8]) -> ReqDhParams {
    let mut c = Cursor::new(req);
    assert_eq!(c.u32().unwrap(), 0xd712_e4be);
    assert_eq!(c.array::<16>().unwrap(), NONCE);
    assert_eq!(c.array::<16>().unwrap(), SERVER_NONCE);
    let p = c.tl_bytes().unwrap().to_vec();
    let q = c.tl_bytes().unwrap().to_vec();
    let fingerprint = i64::from_le_bytes(c.array().unwrap());
    let encrypted_data = c.tl_bytes().unwrap().to_vec();
    c.finish().unwrap();
    ReqDhParams {
        p,
        q,
        fingerprint,
        encrypted_data,
    }
}

/// Server side of `RSA_PAD` with the private test key: returns `data_with_padding` (192 bytes).
fn rsa_pad_open(encrypted: &[u8]) -> Vec<u8> {
    let m = modpow(encrypted, &unhex(RSA_D), &unhex(RSA_N)).unwrap();
    let (temp_key_xor, aes_encrypted) = m.split_at(32);
    let digest = sha256(&[aes_encrypted]);
    let temp_key: [u8; 32] = core::array::from_fn(|i| temp_key_xor[i] ^ digest[i]);
    let mut data_with_hash = aes_encrypted.to_vec();
    ige_decrypt(&mut data_with_hash, &temp_key, &[0; 32]).unwrap();
    let mut data_with_padding = data_with_hash[..192].to_vec();
    data_with_padding.reverse();
    assert_eq!(
        sha256(&[&temp_key, &data_with_padding]),
        data_with_hash[192..]
    );
    data_with_padding
}

fn server_dh_inner(
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    g: i32,
    dh_prime: Vec<u8>,
    g_a: Vec<u8>,
    server_time: i32,
) -> Vec<u8> {
    types::ServerDHInnerData {
        nonce,
        server_nonce,
        g,
        dh_prime,
        g_a,
        server_time,
    }
    .to_bytes()
}

fn dh_params_ok(nonce: [u8; 16], server_nonce: [u8; 16], encrypted_answer: Vec<u8>) -> Vec<u8> {
    types::ServerDHParamsOk {
        nonce,
        server_nonce,
        encrypted_answer,
    }
    .to_bytes()
}

/// `IGE(hash ‖ inner ‖ padding)` with an explicit hash and padding length.
fn encrypt_answer_raw(hash: &[u8], inner: &[u8], pad: usize, key_iv: &AesKeyIv) -> Vec<u8> {
    let mut buf = hash.to_vec();
    buf.extend_from_slice(inner);
    buf.extend(std::iter::repeat_n(0x5a, pad));
    ige_encrypt(&mut buf, &key_iv.key, &key_iv.iv).unwrap();
    buf
}

fn natural_padding(inner_len: usize) -> usize {
    (16 - (20 + inner_len) % 16) % 16
}

/// Fake server state for one handshake attempt.
struct FakeServer {
    new_nonce: [u8; 32],
    key_iv: AesKeyIv,
    a: Vec<u8>,
    g_a: Vec<u8>,
    server_time: i32,
}

impl FakeServer {
    fn new(seed: u64) -> Self {
        let new_nonce: [u8; 32] = random_bytes(seed, 32).try_into().unwrap();
        let a = random_bytes(seed ^ 0xa, 256);
        let g_a = modpow(&[3], &a, &known_dh_prime()).unwrap().to_vec();
        Self {
            key_iv: generate_key_data_from_nonce(&SERVER_NONCE, &new_nonce),
            new_nonce,
            a,
            g_a,
            server_time: i32::try_from(NOW).unwrap() + 42,
        }
    }

    /// Step 2 randomness whose first 32 bytes are this server's `new_nonce`.
    fn step2_random(&self) -> Vec<u8> {
        let mut r = self.new_nonce.to_vec();
        r.extend_from_slice(&random_bytes(7, STEP2_RANDOM_LEN - 32));
        r
    }

    fn run_step2(&self, res: &[u8], options: &Step2Options<'_>) -> (Vec<u8>, Step2) {
        let (_, s1) = handshake::step1(NONCE);
        handshake::step2(s1, res, &self.step2_random(), options).unwrap()
    }

    fn step2(&self) -> Step2 {
        self.run_step2(&default_res_pq(), &Step2Options::default())
            .1
    }

    fn inner(&self) -> Vec<u8> {
        self.inner_with(3, known_dh_prime().to_vec(), self.g_a.clone())
    }

    fn inner_with(&self, g: i32, dh_prime: Vec<u8>, g_a: Vec<u8>) -> Vec<u8> {
        server_dh_inner(NONCE, SERVER_NONCE, g, dh_prime, g_a, self.server_time)
    }

    fn ok_response(&self, inner: &[u8]) -> Vec<u8> {
        let encrypted = encrypt_client_dh_inner_data(inner, &[0x5a; 15], &self.key_iv).unwrap();
        dh_params_ok(NONCE, SERVER_NONCE, encrypted)
    }

    fn step3_with(&self, response: &[u8]) -> Result<(Vec<u8>, Step3), HandshakeError> {
        handshake::step3(
            self.step2(),
            response,
            &step3_random(3),
            NOW,
            &mut SafePrimeCache::new(),
        )
    }

    fn step3(&self) -> (Vec<u8>, Step3) {
        self.step3_with(&self.ok_response(&self.inner())).unwrap()
    }

    /// Opens `set_client_DH_params` and derives the key the way the server does.
    fn accept_client_dh(&self, req: &[u8]) -> (types::ClientDHInnerData, AuthKey) {
        let mut c = Cursor::new(req);
        assert_eq!(c.u32().unwrap(), 0xf504_5f1f);
        assert_eq!(c.array::<16>().unwrap(), NONCE);
        assert_eq!(c.array::<16>().unwrap(), SERVER_NONCE);
        let mut data = c.tl_bytes().unwrap().to_vec();
        c.finish().unwrap();
        ige_decrypt(&mut data, &self.key_iv.key, &self.key_iv.iv).unwrap();
        let mut inner = Cursor::new(&data[20..]);
        let cdi = types::ClientDHInnerData::deserialize(&mut inner).unwrap();
        assert_eq!(sha1(&[&data[20..20 + inner.position()]]), data[..20]);
        assert!(data.len() - 20 - inner.position() < 16);
        assert_eq!((cdi.nonce, cdi.server_nonce), (NONCE, SERVER_NONCE));
        let key = modpow(&cdi.g_b, &self.a, &known_dh_prime()).unwrap();
        (cdi, AuthKey::from_bytes(key))
    }

    fn dh_gen_ok(&self, key: &AuthKey) -> Vec<u8> {
        types::DhGenOk {
            nonce: NONCE,
            server_nonce: SERVER_NONCE,
            new_nonce_hash1: key.calc_new_nonce_hash(&self.new_nonce, 1),
        }
        .to_bytes()
    }

    fn dh_gen_retry(&self, key: &AuthKey) -> Vec<u8> {
        types::DhGenRetry {
            nonce: NONCE,
            server_nonce: SERVER_NONCE,
            new_nonce_hash2: key.calc_new_nonce_hash(&self.new_nonce, 2),
        }
        .to_bytes()
    }

    fn dh_gen_fail(&self, key: &AuthKey) -> Vec<u8> {
        types::DhGenFail {
            nonce: NONCE,
            server_nonce: SERVER_NONCE,
            new_nonce_hash3: key.calc_new_nonce_hash(&self.new_nonce, 3),
        }
        .to_bytes()
    }
}

fn step2_err(res: &[u8], options: &Step2Options<'_>) -> HandshakeError {
    let (_, s1) = handshake::step1(NONCE);
    handshake::step2(s1, res, &FakeServer::new(1).step2_random(), options).unwrap_err()
}

// ---------------------------------------------------------------------------------------------
// Happy paths
// ---------------------------------------------------------------------------------------------

#[test]
fn full_exchange_with_fake_server() {
    let server = FakeServer::new(1);
    let (req3, s3) = server.step3();
    let (cdi, key) = server.accept_client_dh(&req3);
    assert_eq!(cdi.retry_id, 0);
    let Outcome::Done(done) = handshake::finish(s3, &server.dh_gen_ok(&key)).unwrap() else {
        panic!("expected dh_gen_ok");
    };
    assert_eq!(done.auth_key, key);
    assert_eq!(done.time_offset, 42);
    assert_eq!(
        done.first_salt,
        first_server_salt(&server.new_nonce, &SERVER_NONCE)
    );
}

#[test]
fn inner_data_variants_reach_the_server() {
    let key = test_rsa_key();
    let res = res_pq(
        NONCE,
        (P * Q).to_be_bytes().to_vec(),
        vec![key.fingerprint()],
    );
    let server = FakeServer::new(2);
    let cases = [
        (None, None),
        (Some(10_002), None),
        (None, Some(3600)),
        (Some(-4), Some(60)),
    ];
    for (dc, temp_expires_in) in cases {
        let options = Step2Options {
            dc,
            temp_expires_in,
            extra_keys: core::slice::from_ref(&key),
        };
        let (req, _) = server.run_step2(&res, &options);
        let req = parse_req_dh_params(&req);
        assert_eq!(req.fingerprint, key.fingerprint());
        assert_eq!(req.p, P.to_be_bytes()[4..]);
        assert_eq!(req.q, Q.to_be_bytes()[4..]);
        assert_eq!(req.encrypted_data.len(), 256);

        let data = rsa_pad_open(&req.encrypted_data);
        let inner = enums::PQInnerData::deserialize(&mut Cursor::new(&data)).unwrap();
        let (common, got_dc, got_expires) = match inner {
            enums::PQInnerData::PQInnerData(x) => (
                (x.pq, x.p, x.q, x.nonce, x.server_nonce, x.new_nonce),
                None,
                None,
            ),
            enums::PQInnerData::Dc(x) => (
                (x.pq, x.p, x.q, x.nonce, x.server_nonce, x.new_nonce),
                Some(x.dc),
                None,
            ),
            enums::PQInnerData::Temp(x) => (
                (x.pq, x.p, x.q, x.nonce, x.server_nonce, x.new_nonce),
                None,
                Some(x.expires_in),
            ),
            enums::PQInnerData::TempDc(x) => (
                (x.pq, x.p, x.q, x.nonce, x.server_nonce, x.new_nonce),
                Some(x.dc),
                Some(x.expires_in),
            ),
            other => panic!("unexpected inner data {other:?}"),
        };
        assert_eq!((got_dc, got_expires), (dc, temp_expires_in));
        assert_eq!(common.0, (P * Q).to_be_bytes());
        assert_eq!(common.1, req.p);
        assert_eq!(common.2, req.q);
        assert_eq!((common.3, common.4), (NONCE, SERVER_NONCE));
        assert_eq!(common.5, server.new_nonce);
    }
}

#[test]
fn rsa_key_follows_server_order() {
    let server = FakeServer::new(3);
    let pq = (P * Q).to_be_bytes().to_vec();
    let fp_of = |fps: Vec<i64>, extra: &[RsaPublicKey]| {
        let options = Step2Options {
            extra_keys: extra,
            ..Step2Options::default()
        };
        let (req, _) = server.run_step2(&res_pq(NONCE, pq.clone(), fps), &options);
        parse_req_dh_params(&req).fingerprint
    };
    let (prod, test) = (PRODUCTION_KEY.fingerprint(), TEST_KEY.fingerprint());
    // The recorded test DC advertises an unknown key first.
    assert_eq!(fp_of(vec![0x1234, test, prod], &[]), test);
    assert_eq!(fp_of(vec![prod, test], &[]), prod);
    let custom = test_rsa_key();
    assert_eq!(
        fp_of(vec![custom.fingerprint(), prod], &[custom]),
        custom.fingerprint()
    );
    // Without the extra key its fingerprint is unknown and the next one is used.
    assert_eq!(fp_of(vec![custom.fingerprint(), prod], &[]), prod);
}

#[test]
fn dh_gen_retry_uses_previous_aux_hash() {
    let server = FakeServer::new(4);
    let (req3, s3) = server.step3();
    let (_, first_key) = server.accept_client_dh(&req3);
    let Outcome::Retry(state) = handshake::finish(s3, &server.dh_gen_retry(&first_key)).unwrap()
    else {
        panic!("expected dh_gen_retry");
    };
    let expected_retry_id = i64::from_le_bytes(first_key.aux_hash());
    assert_eq!(state.retry_id(), expected_retry_id);
    assert_eq!(state.retries(), 1);
    assert!(!format!("{state:?}").contains(&expected_retry_id.to_string()));

    let (req, s3) = handshake::retry(state, &step3_random(44)).unwrap();
    let (cdi, second_key) = server.accept_client_dh(&req);
    assert_eq!(cdi.retry_id, expected_retry_id);
    assert_ne!(second_key, first_key);
    let Outcome::Done(done) = handshake::finish(s3, &server.dh_gen_ok(&second_key)).unwrap() else {
        panic!("expected dh_gen_ok");
    };
    assert_eq!(done.auth_key, second_key);
    // The time offset from the original server_DH_inner_data is kept.
    assert_eq!(done.time_offset, 42);
}

#[test]
fn dh_gen_retry_is_capped() {
    let server = FakeServer::new(5);
    let (mut req, mut s3) = server.step3();
    for round in 1..=MAX_DH_RETRIES {
        let (_, key) = server.accept_client_dh(&req);
        let Outcome::Retry(state) = handshake::finish(s3, &server.dh_gen_retry(&key)).unwrap()
        else {
            panic!("expected dh_gen_retry");
        };
        assert_eq!(state.retries(), round);
        (req, s3) = handshake::retry(state, &step3_random(u64::from(round) + 100)).unwrap();
    }
    let (_, key) = server.accept_client_dh(&req);
    assert_eq!(
        handshake::finish(s3, &server.dh_gen_retry(&key)).unwrap_err(),
        HandshakeError::TooManyRetries
    );
}

#[test]
fn dh_gen_fail_means_restart() {
    let server = FakeServer::new(6);
    let (req3, s3) = server.step3();
    let (_, key) = server.accept_client_dh(&req3);
    assert!(matches!(
        handshake::finish(s3, &server.dh_gen_fail(&key)).unwrap(),
        Outcome::Restart
    ));
}

#[test]
fn debug_output_hides_secrets() {
    let server = FakeServer::new(7);
    assert_eq!(format!("{:?}", server.step2()), "Step2 { .. }");
    let (_, s3) = server.step3();
    assert_eq!(format!("{s3:?}"), "Step3 { retries: 0, .. }");
}

// ---------------------------------------------------------------------------------------------
// Step 2 checks
// ---------------------------------------------------------------------------------------------

#[test]
fn step2_rejects_wrong_nonce() {
    let res = res_pq(
        [0x99; 16],
        (P * Q).to_be_bytes().to_vec(),
        vec![PRODUCTION_KEY.fingerprint()],
    );
    assert_eq!(
        step2_err(&res, &Step2Options::default()),
        HandshakeError::NonceMismatch("resPQ")
    );
}

#[test]
fn step2_rejects_bad_pq() {
    let fps = vec![PRODUCTION_KEY.fingerprint()];
    let opts = Step2Options::default();
    for pq in [vec![], vec![1; 9]] {
        assert!(matches!(
            step2_err(&res_pq(NONCE, pq, fps.clone()), &opts),
            HandshakeError::BadPq(_)
        ));
    }
    // A prime has no factorization.
    assert_eq!(
        step2_err(
            &res_pq(NONCE, 1_000_000_007_u64.to_be_bytes().to_vec(), fps.clone()),
            &opts
        ),
        HandshakeError::Crypto(CryptoError::FactorizationFailed)
    );
    // p == q.
    assert_eq!(
        step2_err(&res_pq(NONCE, (P * P).to_be_bytes().to_vec(), fps), &opts),
        HandshakeError::BadPq("p and q must be distinct")
    );
}

#[test]
fn step2_rejects_unknown_fingerprints() {
    let pq = (P * Q).to_be_bytes().to_vec();
    assert_eq!(
        step2_err(
            &res_pq(NONCE, pq.clone(), vec![1, 2]),
            &Step2Options::default()
        ),
        HandshakeError::UnknownFingerprints(vec![1, 2])
    );
    assert_eq!(
        step2_err(&res_pq(NONCE, pq, vec![]), &Step2Options::default()),
        HandshakeError::UnknownFingerprints(vec![])
    );
}

#[test]
fn step2_rejects_malformed_response() {
    let res = default_res_pq();
    for bad in [&res[..res.len() - 1], &[][..], &SERVER_NONCE[..]] {
        assert!(matches!(
            step2_err(bad, &Step2Options::default()),
            HandshakeError::Malformed { what: "resPQ", .. }
        ));
    }
    let mut trailing = res;
    trailing.extend_from_slice(&[0; 4]);
    assert!(matches!(
        step2_err(&trailing, &Step2Options::default()),
        HandshakeError::Malformed { .. }
    ));
}

#[test]
fn step2_rejects_bad_options_and_short_randomness() {
    let res = default_res_pq();
    for expires in [0, -1] {
        let opts = Step2Options {
            temp_expires_in: Some(expires),
            ..Step2Options::default()
        };
        assert!(matches!(
            step2_err(&res, &opts),
            HandshakeError::InvalidOptions(_)
        ));
    }
    let (_, s1) = handshake::step1(NONCE);
    assert_eq!(
        handshake::step2(
            s1,
            &res,
            &[0; STEP2_MIN_RANDOM_LEN - 1],
            &Step2Options::default()
        )
        .unwrap_err(),
        HandshakeError::NotEnoughRandom {
            what: "step 2",
            needed: STEP2_MIN_RANDOM_LEN,
            got: STEP2_MIN_RANDOM_LEN - 1,
        }
    );
}

#[test]
fn step2_reports_exhausted_rsa_randomness() {
    // With n = 2^2047 + 1 about half of all temp_keys are rejected, so with a single attempt
    // some seeds fail and some succeed.
    let mut n = [0u8; 256];
    n[0] = 0x80;
    n[255] = 1;
    let key = RsaPublicKey::from_n_e(&n, 65_537).unwrap();
    let res = res_pq(
        NONCE,
        (P * Q).to_be_bytes().to_vec(),
        vec![key.fingerprint()],
    );
    let options = Step2Options {
        extra_keys: core::slice::from_ref(&key),
        ..Step2Options::default()
    };
    let (mut ok, mut exhausted) = (0, 0);
    for seed in 0..32 {
        let (_, s1) = handshake::step1(NONCE);
        match handshake::step2(
            s1,
            &res,
            &random_bytes(seed, STEP2_MIN_RANDOM_LEN),
            &options,
        ) {
            Ok(_) => ok += 1,
            Err(HandshakeError::Crypto(CryptoError::RsaPadEntropyExhausted)) => exhausted += 1,
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }
    assert!(ok > 0 && exhausted > 0, "ok {ok}, exhausted {exhausted}");
}

// ---------------------------------------------------------------------------------------------
// Step 3 checks
// ---------------------------------------------------------------------------------------------

#[test]
fn step3_dh_params_fail() {
    let server = FakeServer::new(10);
    let fail = |nonce, hash| {
        types::ServerDHParamsFail {
            nonce,
            server_nonce: SERVER_NONCE,
            new_nonce_hash: hash,
        }
        .to_bytes()
    };
    let good_hash = dh_fail_new_nonce_hash(&server.new_nonce);
    assert_eq!(
        server.step3_with(&fail(NONCE, good_hash)).unwrap_err(),
        HandshakeError::ServerDhParamsFail
    );
    assert_eq!(
        server.step3_with(&fail(NONCE, [0; 16])).unwrap_err(),
        HandshakeError::BadDhParamsFailHash
    );
    // A hash over only the last 16 bytes of new_nonce must not be accepted.
    let short_hash: [u8; 16] = sha1(&[&server.new_nonce[16..]])[4..].try_into().unwrap();
    assert_eq!(
        server.step3_with(&fail(NONCE, short_hash)).unwrap_err(),
        HandshakeError::BadDhParamsFailHash
    );
    assert_eq!(
        server.step3_with(&fail([0; 16], good_hash)).unwrap_err(),
        HandshakeError::NonceMismatch("Server_DH_Params")
    );
}

#[test]
fn step3_rejects_wrong_outer_nonces() {
    let server = FakeServer::new(11);
    let encrypted =
        encrypt_client_dh_inner_data(&server.inner(), &[0; 15], &server.key_iv).unwrap();
    assert_eq!(
        server
            .step3_with(&dh_params_ok([0; 16], SERVER_NONCE, encrypted.clone()))
            .unwrap_err(),
        HandshakeError::NonceMismatch("Server_DH_Params")
    );
    assert_eq!(
        server
            .step3_with(&dh_params_ok(NONCE, [0; 16], encrypted))
            .unwrap_err(),
        HandshakeError::ServerNonceMismatch("Server_DH_Params")
    );
}

#[test]
fn step3_rejects_wrong_inner_nonces() {
    let server = FakeServer::new(12);
    let g_a = server.g_a.clone();
    let prime = known_dh_prime().to_vec();
    let inner = server_dh_inner([0; 16], SERVER_NONCE, 3, prime.clone(), g_a.clone(), 0);
    assert_eq!(
        server.step3_with(&server.ok_response(&inner)).unwrap_err(),
        HandshakeError::NonceMismatch("server_DH_inner_data")
    );
    let inner = server_dh_inner(NONCE, [0; 16], 3, prime, g_a, 0);
    assert_eq!(
        server.step3_with(&server.ok_response(&inner)).unwrap_err(),
        HandshakeError::ServerNonceMismatch("server_DH_inner_data")
    );
}

#[test]
fn step3_checks_encrypted_answer() {
    let server = FakeServer::new(13);
    let inner = server.inner();
    let good = encrypt_client_dh_inner_data(&inner, &[0; 15], &server.key_iv).unwrap();

    // Not a whole number of blocks.
    let resp = dh_params_ok(NONCE, SERVER_NONCE, good[..good.len() - 1].to_vec());
    assert_eq!(
        server.step3_with(&resp).unwrap_err(),
        HandshakeError::AnswerNotAligned(good.len() - 1)
    );
    // Empty answer: nothing to parse.
    let resp = dh_params_ok(NONCE, SERVER_NONCE, vec![]);
    assert!(matches!(
        server.step3_with(&resp).unwrap_err(),
        HandshakeError::Malformed {
            what: "server_DH_inner_data",
            ..
        }
    ));
    // Well-formed inner data, wrong SHA-1.
    let mut bad_hash = sha1(&[&inner]);
    bad_hash[0] ^= 1;
    let enc = encrypt_answer_raw(
        &bad_hash,
        &inner,
        natural_padding(inner.len()),
        &server.key_iv,
    );
    assert_eq!(
        server
            .step3_with(&dh_params_ok(NONCE, SERVER_NONCE, enc))
            .unwrap_err(),
        HandshakeError::Crypto(CryptoError::AnswerHashMismatch)
    );
    // Correct hash but 16 or more bytes of padding.
    let enc = encrypt_answer_raw(
        &sha1(&[&inner]),
        &inner,
        natural_padding(inner.len()) + 16,
        &server.key_iv,
    );
    assert_eq!(
        server
            .step3_with(&dh_params_ok(NONCE, SERVER_NONCE, enc))
            .unwrap_err(),
        HandshakeError::Crypto(CryptoError::AnswerBadPadding)
    );
    // Encrypted with the wrong key: garbage after decryption.
    let other = generate_key_data_from_nonce(&SERVER_NONCE, &[0x77; 32]);
    let enc = encrypt_client_dh_inner_data(&inner, &[0; 15], &other).unwrap();
    assert!(matches!(
        server
            .step3_with(&dh_params_ok(NONCE, SERVER_NONCE, enc))
            .unwrap_err(),
        HandshakeError::Malformed { .. } | HandshakeError::Crypto(_)
    ));
    // Wrong constructor inside a correctly hashed answer.
    let mut wrong_ctor = inner.clone();
    wrong_ctor[0] ^= 1;
    assert!(matches!(
        server
            .step3_with(&server.ok_response(&wrong_ctor))
            .unwrap_err(),
        HandshakeError::Malformed {
            what: "server_DH_inner_data",
            ..
        }
    ));
}

#[test]
fn step3_validates_generator() {
    let server = FakeServer::new(14);
    let prime = known_dh_prime().to_vec();
    // The known prime is 3 mod 8, 3 mod 5 and 11 mod 24: g = 2, 5, 6 do not generate the
    // prime-order subgroup.
    for g in [2, 5, 6] {
        let inner = server.inner_with(g, prime.clone(), server.g_a.clone());
        assert_eq!(
            server.step3_with(&server.ok_response(&inner)).unwrap_err(),
            HandshakeError::Crypto(CryptoError::BadGForPrime(g))
        );
    }
    for g in [-1, 0, 1, 8] {
        let inner = server.inner_with(g, prime.clone(), server.g_a.clone());
        assert_eq!(
            server.step3_with(&server.ok_response(&inner)).unwrap_err(),
            HandshakeError::Crypto(CryptoError::BadG(g))
        );
    }
    // g = 4 and 7 are valid for the known prime (g_a was computed for g = 3, which does not
    // matter to the client).
    for g in [4, 7] {
        let inner = server.inner_with(g, prime.clone(), server.g_a.clone());
        assert!(server.step3_with(&server.ok_response(&inner)).is_ok());
    }
}

#[test]
fn step3_validates_prime() {
    let server = FakeServer::new(15);
    let prime = known_dh_prime();
    let mut short = prime;
    short[0] &= 0x7f;
    let mut composite = prime;
    // p - 6 keeps p mod 3 == 2 (valid residue for g = 3) but is not a safe prime.
    composite[255] -= 6;
    for bad in [short.to_vec(), prime[1..].to_vec(), composite.to_vec()] {
        let inner = server.inner_with(3, bad, server.g_a.clone());
        assert!(matches!(
            server.step3_with(&server.ok_response(&inner)).unwrap_err(),
            HandshakeError::Crypto(CryptoError::BadDhPrime(_))
        ));
    }
}

#[test]
fn step3_validates_g_a() {
    let server = FakeServer::new(16);
    let prime = known_dh_prime();
    let mut p_minus_1 = prime;
    p_minus_1[255] -= 1;
    let mut margin = [0u8; 256];
    margin[7] = 1; // 2^1984
    let mut below_margin = [0xffu8; 256];
    below_margin[..8].fill(0);
    let bad: [&[u8]; 7] = [
        &[1],
        &[],
        &p_minus_1,
        &prime,
        &margin,
        &below_margin,
        &[0xff; 257],
    ];
    for g_a in bad {
        let inner = server.inner_with(3, prime.to_vec(), g_a.to_vec());
        assert_eq!(
            server.step3_with(&server.ok_response(&inner)).unwrap_err(),
            HandshakeError::Crypto(CryptoError::GaOutOfRange),
            "g_a = {}",
            hex::encode(g_a)
        );
    }
}

#[test]
fn step3_time_offset() {
    let mut server = FakeServer::new(17);
    server.server_time = i32::try_from(NOW).unwrap() - 3600;
    let (req, s3) = server.step3();
    let (_, key) = server.accept_client_dh(&req);
    let Outcome::Done(done) = handshake::finish(s3, &server.dh_gen_ok(&key)).unwrap() else {
        panic!("expected dh_gen_ok");
    };
    assert_eq!(done.time_offset, -3600);

    // An absurd local clock saturates instead of overflowing.
    let resp = server.ok_response(&server.inner());
    let (req, s3) = handshake::step3(
        server.step2(),
        &resp,
        &step3_random(3),
        i64::MIN,
        &mut SafePrimeCache::new(),
    )
    .unwrap();
    let (_, key) = server.accept_client_dh(&req);
    let Outcome::Done(done) = handshake::finish(s3, &server.dh_gen_ok(&key)).unwrap() else {
        panic!("expected dh_gen_ok");
    };
    assert_eq!(done.time_offset, i32::MAX);
}

#[test]
fn step3_rejects_malformed_response() {
    let server = FakeServer::new(18);
    let good = server.ok_response(&server.inner());
    for bad in [&good[..10], &[][..], &default_res_pq()[..]] {
        assert!(matches!(
            server.step3_with(bad).unwrap_err(),
            HandshakeError::Malformed {
                what: "Server_DH_Params",
                ..
            }
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// Final step checks
// ---------------------------------------------------------------------------------------------

#[test]
fn finish_rejects_wrong_hashes() {
    let server = FakeServer::new(20);
    let wrong_key = AuthKey::from_bytes([9; 256]);

    let (_, s3) = server.step3();
    assert_eq!(
        handshake::finish(s3, &server.dh_gen_ok(&wrong_key)).unwrap_err(),
        HandshakeError::BadNewNonceHash { number: 1 }
    );
    let (_, s3) = server.step3();
    assert_eq!(
        handshake::finish(s3, &server.dh_gen_retry(&wrong_key)).unwrap_err(),
        HandshakeError::BadNewNonceHash { number: 2 }
    );
    let (_, s3) = server.step3();
    assert_eq!(
        handshake::finish(s3, &server.dh_gen_fail(&wrong_key)).unwrap_err(),
        HandshakeError::BadNewNonceHash { number: 3 }
    );

    // The right key but the hash of another variant.
    let (req, s3) = server.step3();
    let (_, key) = server.accept_client_dh(&req);
    let swapped = types::DhGenOk {
        nonce: NONCE,
        server_nonce: SERVER_NONCE,
        new_nonce_hash1: key.calc_new_nonce_hash(&server.new_nonce, 2),
    }
    .to_bytes();
    assert_eq!(
        handshake::finish(s3, &swapped).unwrap_err(),
        HandshakeError::BadNewNonceHash { number: 1 }
    );
}

#[test]
fn finish_rejects_wrong_nonces() {
    let server = FakeServer::new(21);
    let (req, s3) = server.step3();
    let (_, key) = server.accept_client_dh(&req);
    let hash = key.calc_new_nonce_hash(&server.new_nonce, 1);
    let resp = types::DhGenOk {
        nonce: [0; 16],
        server_nonce: SERVER_NONCE,
        new_nonce_hash1: hash,
    }
    .to_bytes();
    assert_eq!(
        handshake::finish(s3, &resp).unwrap_err(),
        HandshakeError::NonceMismatch("Set_client_DH_params_answer")
    );

    let (_, s3) = server.step3();
    let resp = types::DhGenOk {
        nonce: NONCE,
        server_nonce: [0; 16],
        new_nonce_hash1: hash,
    }
    .to_bytes();
    assert_eq!(
        handshake::finish(s3, &resp).unwrap_err(),
        HandshakeError::ServerNonceMismatch("Set_client_DH_params_answer")
    );
}

#[test]
fn finish_rejects_malformed_response() {
    let server = FakeServer::new(22);
    let (req, _) = server.step3();
    let (_, key) = server.accept_client_dh(&req);
    let good = server.dh_gen_ok(&key);
    for bad in [&good[..good.len() - 1], &[][..], &default_res_pq()[..]] {
        let (_, s3) = server.step3();
        assert!(matches!(
            handshake::finish(s3, bad).unwrap_err(),
            HandshakeError::Malformed {
                what: "Set_client_DH_params_answer",
                ..
            }
        ));
    }
}
