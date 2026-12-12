//! 2FA password check (`/api/srp`):
//! `passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow`.
//!
//! ```text
//! PH1 = SH(SH(password, salt1), salt2)          SH(d, s) = SHA256(s ‖ d ‖ s)
//! x   = SH(PBKDF2-HMAC-SHA512(PH1, salt1, 100000, 64), salt2)
//! k   = H(p ‖ g);  v = g^x;  A = g^a;  u = H(A ‖ B)
//! t   = (B - k*v) mod p   (spec formula; |B - k*v| would be wrong when B < k*v)
//! S   = t^(a + u*x) mod p, exponent reduced mod (p - 1) (Fermat: 0 < t < p, p prime)
//! M1  = H(H(p) ^ H(g) ‖ H(salt1) ‖ H(salt2) ‖ A ‖ B ‖ H(S))
//! ```
//!
//! PBKDF2 takes ~50-100 ms: async callers should run this on a blocking thread.

use crypto_bigint::{NonZero, U256, U2048, U4096};
use sha2::Sha512;
use zeroize::{Zeroize, Zeroizing};

use crate::CryptoError;
use crate::bigint::{monty_params, pow_mod, u2048_from_be, u2048_to_be};
use crate::dh::{DhParams, SafePrimeCache, in_safe_range};
use crate::hash::sha256;
use crate::util::xor_arrays;

/// PBKDF2 iteration count fixed by the algorithm name.
pub const PBKDF2_ITERATIONS: u32 = 100_000;

/// Inputs of the SRP computation (from `account.password` plus the user's password and fresh
/// randomness).
#[derive(Clone, Copy)]
pub struct SrpInput<'a> {
    /// UTF-8 password bytes.
    pub password: &'a [u8],
    /// `current_algo.salt1`.
    pub salt1: &'a [u8],
    /// `current_algo.salt2`.
    pub salt2: &'a [u8],
    /// `current_algo.g`.
    pub g: i32,
    /// `current_algo.p` (big-endian).
    pub p: &'a [u8],
    /// `account.password.srp_B` (big-endian).
    pub srp_b: &'a [u8],
    /// Secret exponent `a`: 256 fresh random bytes (big-endian; shorter values are left-padded).
    pub random_a: &'a [u8],
}

impl core::fmt::Debug for SrpInput<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SrpInput")
            .field("g", &self.g)
            .field("password", &"***")
            .field("random_a", &"***")
            .finish_non_exhaustive()
    }
}

/// Output for `inputCheckPasswordSRP { srp_id, A, M1 }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrpAnswer {
    /// `A = g^a mod p` as 256 big-endian bytes.
    pub g_a: [u8; 256],
    /// `M1` proof.
    pub m1: [u8; 32],
}

/// `x` (PH2) as 32 bytes.
#[must_use]
pub fn password_hash(password: &[u8], salt1: &[u8], salt2: &[u8]) -> Zeroizing<[u8; 32]> {
    let sh = |data: &[u8], salt: &[u8]| Zeroizing::new(sha256(&[salt, data, salt]));
    let ph1 = sh(&*sh(password, salt1), salt2);
    let mut derived = Zeroizing::new([0u8; 64]);
    pbkdf2::pbkdf2_hmac::<Sha512>(&*ph1, salt1, PBKDF2_ITERATIONS, &mut *derived);
    sh(&*derived, salt2)
}

/// `is_good_mod_exp_first`: `v <= p`, and both `v` and `p - v` have at least 1984 bits.
fn is_good_mod_exp_first(v: &U2048, p: &U2048) -> bool {
    const MIN_BITS: u32 = 2048 - 64;
    v <= p && p.wrapping_sub(v).bit_width() >= MIN_BITS && v.bit_width() >= MIN_BITS
}

fn pad256(bytes: &[u8], err: CryptoError) -> Result<[u8; 256], CryptoError> {
    u2048_from_be(bytes).map(|v| u2048_to_be(&v)).ok_or(err)
}

/// Full check: validates `p`/`g` (2048-bit safe prime, residue condition), `srp_B`
/// (`2^1984 < B < p - 2^1984`), `A`, `u` and `t`, then computes `A` and `M1`.
///
/// # Errors
/// Parameter errors from [`DhParams::validate`], [`CryptoError::SrpBadB`],
/// [`CryptoError::SrpBadT`], or [`CryptoError::SrpBadA`] (retry with new `random_a`).
pub fn compute_check(
    input: &SrpInput<'_>,
    cache: &mut SafePrimeCache,
) -> Result<SrpAnswer, CryptoError> {
    let params = DhParams::validate(input.g, input.p, cache)?;
    let b = u2048_from_be(input.srp_b).ok_or(CryptoError::SrpBadB)?;
    if !in_safe_range(&b, params.p()) {
        return Err(CryptoError::SrpBadB);
    }
    compute_inner(input, true)
}

/// The pure computation without any parameter validation (needed to replay test vectors that
/// use toy primes). Never use it on server data.
///
/// # Errors
/// [`CryptoError::InvalidLength`] for inputs over 2048 bits or an even/too small `p`,
/// [`CryptoError::BadG`] for `g <= 0`.
pub fn compute_unchecked(input: &SrpInput<'_>) -> Result<SrpAnswer, CryptoError> {
    compute_inner(input, false)
}

#[allow(clippy::similar_names, clippy::many_single_char_names)] // SRP notation (p, g, a, b, k, v, u, x, t, s)
fn compute_inner(input: &SrpInput<'_>, strict: bool) -> Result<SrpAnswer, CryptoError> {
    let bad_len = |what, len| CryptoError::InvalidLength { what, len };
    let p_for_hash = pad256(input.p, bad_len("p", input.p.len()))?;
    let p = U2048::from_be_slice(&p_for_hash);
    let params = monty_params(&p).ok_or(bad_len("p (even)", input.p.len()))?;
    let p_nz: NonZero<U2048> = NonZero::new(p)
        .into_option()
        .ok_or(bad_len("p", input.p.len()))?;
    let p_minus_1: NonZero<U4096> = NonZero::new(p.wrapping_sub(&U2048::ONE).resize())
        .into_option()
        .ok_or(bad_len("p", input.p.len()))?;
    let g_u32 = u32::try_from(input.g)
        .ok()
        .filter(|&g| g > 0)
        .ok_or(CryptoError::BadG(input.g))?;
    let g = U2048::from_u32(g_u32);
    let g_for_hash = u2048_to_be(&g);
    let b_for_hash = pad256(input.srp_b, CryptoError::SrpBadB)?;
    let b = U2048::from_be_slice(&b_for_hash);
    let a_bytes = Zeroizing::new(pad256(
        input.random_a,
        bad_len("random_a", input.random_a.len()),
    )?);
    let mut a = U2048::from_be_slice(&*a_bytes);

    let x_bytes = password_hash(input.password, input.salt1, input.salt2);
    let mut x = U256::from_be_slice(&*x_bytes).resize::<{ U2048::LIMBS }>();
    let k = U256::from_be_slice(&sha256(&[&p_for_hash, &g_for_hash]))
        .resize::<{ U2048::LIMBS }>()
        .rem(&p_nz);
    let mut v = pow_mod(&g, &x, &params);
    let mut kv = k.mul_mod(&v, &p_nz);
    v.zeroize();

    let g_a = pow_mod(&g, &a, &params);
    let g_a_bytes = u2048_to_be(&g_a);
    if strict && !is_good_mod_exp_first(&g_a, &p) {
        a.zeroize();
        x.zeroize();
        return Err(CryptoError::SrpBadA);
    }
    let u = U256::from_be_slice(&sha256(&[&g_a_bytes, &b_for_hash]));
    if strict && bool::from(u.is_zero()) {
        a.zeroize();
        x.zeroize();
        return Err(CryptoError::SrpBadA);
    }
    let mut t = b.rem(&p_nz).sub_mod(&kv, &p_nz);
    kv.zeroize();
    if strict && !is_good_mod_exp_first(&t, &p) {
        a.zeroize();
        x.zeroize();
        return Err(CryptoError::SrpBadT);
    }

    // a + u*x is at most ~2049 bits: compute in 4096 bits, then reduce mod (p - 1).
    let mut ux = u
        .resize::<{ U4096::LIMBS }>()
        .wrapping_mul(&x.resize::<{ U4096::LIMBS }>());
    let mut exp_wide = a.resize::<{ U4096::LIMBS }>().wrapping_add(&ux);
    let mut exp = exp_wide.rem(&p_minus_1).resize::<{ U2048::LIMBS }>();
    let mut s = pow_mod(&t, &exp, &params);
    let s_bytes = Zeroizing::new(u2048_to_be(&s));
    let k_hash = Zeroizing::new(sha256(&[&*s_bytes]));
    for secret in [&mut a, &mut x, &mut t, &mut exp, &mut s] {
        secret.zeroize();
    }
    ux.zeroize();
    exp_wide.zeroize();

    let hp_xor_hg = xor_arrays(&sha256(&[&p_for_hash]), &sha256(&[&g_for_hash]));
    let m1 = sha256(&[
        &hp_xor_hg,
        &sha256(&[input.salt1]),
        &sha256(&[input.salt2]),
        &g_a_bytes,
        &b_for_hash,
        &*k_hash,
    ]);
    Ok(SrpAnswer { g_a: g_a_bytes, m1 })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::dh::known_dh_prime;
    use crate::test_util::unhex;

    #[test]
    fn srp_vector_1() {
        let mut p = [0u8; 256];
        p[255] = 47;
        let input = SrpInput {
            password: &[7],
            salt1: &[1],
            salt2: &[2],
            g: 3,
            p: &p,
            srp_b: &[5],
            random_a: &[6],
        };
        let out = compute_unchecked(&input).unwrap();
        assert_eq!(
            hex::encode(out.m1),
            "9d83c46700b874e807c455e711241ede9eea62583b3847d7b77b7a32132036ce"
        );
        let mut expected_a = [0u8; 256];
        expected_a[255] = 0x18;
        assert_eq!(out.g_a, expected_a);
        // A toy prime is rejected by the checked path.
        assert!(compute_check(&input, &mut SafePrimeCache::new()).is_err());
    }

    const SALT1: &str =
        "5f483c38bd0986e7cdc95ae138ef4f49b951c1f81c713fecdef3af692cec4b4716ac9b770a195ebe";
    const SALT2: &str = "b616fc6bbedf511119c5ed34629527f1";
    const SRP_B: &str = "93f70ebd50f6426aca2568769599f91f24d01284cc51a449e62dcc1527dfe50126b2aa44238e4fb2331419ed4aebf1a0ae15e03abd18bfc52ca6baec564c13b5a1d2e357799897757bb736fdc2ceb1b56aacf19ab3548d6d922a522f0b51f40124c3bc9936aff3e1dcfbea39ac9ad2addc6af0ad30783278bbb84cab0ed8464b0ffeb2b0c93a39a5d97dba0105672ca5475373d8d23e54a6ac9bed9519e8bef4f00719f5ad56151be5537648df2f8e3e7265cb57fb94a054ce2a82b8cc664ad060e0d6c6df1879345440eb977fa0f2d36f31a253d8917732f133d40033a34b6152969b600d59cdabfea2ab2393ad659e56d66e13605b1f61e48e3cd65c0f58ac";
    const RANDOM_A: &str = "bf31574f34fce1e53891c59b7f62468a0ca682da8585df8de0a18873359755fbb1818878a9ee919bb1e94d20c5f0607e02a33176199bf3220256c9ea1a69f395a515d20539d88cda750a5252fb864f573f2b032f3b467d08b34fd9c89d1c5d06278e113e51d4e893c1c027455af4653f096607a4156d94fb8e1dc7cee5bfe32850982f941ae4414e83bf22df56270b43b7ccc44c26d40886464da8e344a8540795b8f69b8f508552a723cd6931e1d69204e8e9dc056f0a2a10a0d7951e355f3edef5a5e18a9091295a51eb9db10b8b0d30489c8d29bc0cd86e97781f5e30c5b6bfe7caf4aae81b282e653ac48aa1a8fde789722bc04f4320cd9f86849fe05ca4";
    const EXPECTED_A: &str = "0fa12bc655b1187a28296a69ae565d682782e0ceb05a089c0c41c1dce983dc7f4a53434ea78e065d9e1cb60e427b4468a4780609feba2f55654ee2efe0aeb72edafde2652e26ed5b4d4baad9d2a381806af63416bf6263df45a43d85be5401bc223ebfac09421caddd7e260bd6b86542133c048d6cd54b38d8e2ccdf6b550e875b1353a4acfe3292ffb56a0f58b2a39027c9bfdd91fd4c531d23c77d6e8f7d583eaeea316dedded69935296ce7ea34e9be6ef2fbd829eac4c9bd646dc1563e47f77b91431ca002cf79fc149d968272835c15ca1c6b2c5e03712a2e1b5d52f5e4faa1c16cb177fafd96a6aa5b4b3f4c649915644b63855cfb38561ff17fedfb8a";
    const EXPECTED_M1: &str = "4d7af412c5a2e7b15467376bd118b853604e687b31f51c4980c4d7c1876613e3";

    #[test]
    fn srp_vector_2_checked_and_unchecked() {
        let (salt1, salt2, srp_b, random_a) =
            (unhex(SALT1), unhex(SALT2), unhex(SRP_B), unhex(RANDOM_A));
        let p = known_dh_prime();
        let input = SrpInput {
            password: b"234567",
            salt1: &salt1,
            salt2: &salt2,
            g: 3,
            p: &p,
            srp_b: &srp_b,
            random_a: &random_a,
        };
        let checked = compute_check(&input, &mut SafePrimeCache::new()).unwrap();
        assert_eq!(hex::encode(checked.g_a), EXPECTED_A);
        assert_eq!(hex::encode(checked.m1), EXPECTED_M1);
        assert_eq!(compute_unchecked(&input).unwrap(), checked);
    }

    #[test]
    fn rejects_bad_b() {
        let (salt1, salt2, random_a) = (unhex(SALT1), unhex(SALT2), unhex(RANDOM_A));
        let p = known_dh_prime();
        let mut p_plus = p;
        p_plus[255] = p_plus[255].wrapping_add(1);
        let bad_bs: [&[u8]; 5] = [&[], &[0], &[1], &p, &[0xff; 256]];
        for srp_b in bad_bs.iter().copied().chain([&p_plus[..], &[1; 257][..]]) {
            let input = SrpInput {
                password: b"x",
                salt1: &salt1,
                salt2: &salt2,
                g: 3,
                p: &p,
                srp_b,
                random_a: &random_a,
            };
            assert_eq!(
                compute_check(&input, &mut SafePrimeCache::new()),
                Err(CryptoError::SrpBadB),
                "{}",
                hex::encode(&srp_b[..srp_b.len().min(4)])
            );
        }
    }

    #[test]
    fn rejects_bad_params_and_a() {
        let (salt1, salt2, srp_b) = (unhex(SALT1), unhex(SALT2), unhex(SRP_B));
        let p = known_dh_prime();
        let base = SrpInput {
            password: b"x",
            salt1: &salt1,
            salt2: &salt2,
            g: 3,
            p: &p,
            srp_b: &srp_b,
            random_a: &[0x77; 256],
        };
        let mut cache = SafePrimeCache::new();
        assert!(compute_check(&base, &mut cache).is_ok());
        assert!(compute_check(&SrpInput { g: 5, ..base }, &mut cache).is_err());
        assert!(compute_check(&SrpInput { g: 0, ..base }, &mut cache).is_err());
        assert!(compute_check(&SrpInput { p: &p[1..], ..base }, &mut cache).is_err());
        // a = 1 gives A = 3: too small.
        assert_eq!(
            compute_check(
                &SrpInput {
                    random_a: &[1],
                    ..base
                },
                &mut cache
            ),
            Err(CryptoError::SrpBadA)
        );
        assert!(compute_unchecked(&SrpInput { g: -3, ..base }).is_err());
        assert!(compute_unchecked(&SrpInput { p: &[4], ..base }).is_err());
        assert!(
            compute_unchecked(&SrpInput {
                random_a: &[1; 257],
                ..base
            })
            .is_err()
        );
        assert!(!format!("{base:?}").contains("120"));
    }
}
