//! Diffie-Hellman parameter validation and key computation for the auth-key handshake (also used
//! by SRP for `p`/`g`).
//!
//! Checks (`/mtproto/security_guidelines`): `p` is a 2048-bit safe prime (known-prime fast path,
//! otherwise Baillie-PSW on `p` and `(p-1)/2` via `crypto-primes`), `g ∈ 2..=7` with the residue
//! condition that makes `g` generate the subgroup of order `(p-1)/2` (applied even to the known
//! prime, where `g = 5` is invalid), and `2^1984 < g_a, g_b < p - 2^1984`.

use crypto_bigint::U2048;
use crypto_primes::{Flavor, is_prime};
use zeroize::{Zeroize, Zeroizing};

use crate::CryptoError;
use crate::auth_key::AuthKey;
use crate::bigint::{monty_params, pow_mod, u2048_from_be, u2048_to_be};
use crate::util::strip_leading_zeros;

/// The 2048-bit safe prime Telegram uses for DH and SRP.
const KNOWN_PRIME: U2048 = U2048::from_be_hex(concat!(
    "c71caeb9c6b1c9048e6c522f70f13f73980d40238e3e21c14934d037563d930f",
    "48198a0aa7c14058229493d22530f4dbfa336f6e0ac925139543aed44cce7c37",
    "20fd51f69458705ac68cd4fe6b6b13abdc9746512969328454f18faf8c595f64",
    "2477fe96bb2a941d5bcd1d4ac8cc49880708fa9b378e3c4f3a9060bee67cf9a4",
    "a4a695811051907e162753b56b0f6b410dba74d8a84b2a14b3144e0ef1284754",
    "fd17ed950d5965b4b9dd46582db1178d169c6bc465b0d6ff9ca3928fef5b9ae4",
    "e418fc15e83ebea0f87fa9ff5eed70050ded2849f47bf959d956850ce929851f",
    "0d8115f635b105ee2e4e15d04b2454bf6f4fadf034b10403119cd8e3b92fcc5b",
));

/// `2^(2048-64)`, the safety margin for `g_a`, `g_b` and SRP values.
const RANGE_MARGIN: U2048 = U2048::ONE.wrapping_shl(2048 - 64);

/// Maximum number of distinct accepted primes remembered by [`SafePrimeCache`].
const CACHE_CAPACITY: usize = 16;

/// The known 2048-bit DH/SRP prime as 256 big-endian bytes.
#[must_use]
pub fn known_dh_prime() -> [u8; 256] {
    u2048_to_be(&KNOWN_PRIME)
}

/// Remembers primes that already passed the (slow, ~100s of ms) safe-prime test.
///
/// Owned by the caller (no global state); share one per process or account. Bounded: once full,
/// new primes are still checked but not remembered.
#[derive(Debug, Default, Clone)]
pub struct SafePrimeCache {
    accepted: Vec<U2048>,
}

impl SafePrimeCache {
    /// Empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn is_safe_prime(&mut self, p: &U2048) -> bool {
        if *p == KNOWN_PRIME || self.accepted.contains(p) {
            return true;
        }
        let ok = is_prime(Flavor::Safe, p);
        if ok && self.accepted.len() < CACHE_CAPACITY {
            self.accepted.push(*p);
        }
        ok
    }
}

/// `value mod m` for a small `m` over big-endian bytes.
fn small_mod(bytes: &[u8], m: u32) -> u32 {
    bytes.iter().fold(0u32, |acc, &b| {
        // acc < m <= 24, so acc * 256 + b < 2^16: no overflow.
        acc.wrapping_mul(256)
            .wrapping_add(u32::from(b))
            .checked_rem(m)
            .unwrap_or(0)
    })
}

/// Residue condition for `g` so that it generates the subgroup of order `(p-1)/2`.
///
/// # Errors
/// [`CryptoError::BadG`] if `g ∉ 2..=7`.
fn g_residue_ok(p_be: &[u8], g: i32) -> Result<bool, CryptoError> {
    Ok(match g {
        2 => small_mod(p_be, 8) == 7,
        3 => small_mod(p_be, 3) == 2,
        4 => true,
        5 => matches!(small_mod(p_be, 5), 1 | 4),
        6 => matches!(small_mod(p_be, 24), 19 | 23),
        7 => matches!(small_mod(p_be, 7), 3 | 5 | 6),
        _ => return Err(CryptoError::BadG(g)),
    })
}

/// Checks that `p` is a safe prime and `g` generates the subgroup of order `(p-1)/2`, **without**
/// the 2048-bit size requirement, so small textbook cases can be tested. Production code must use [`DhParams::validate`].
///
/// # Errors
/// [`CryptoError::BadG`] if `g ∉ 2..=7`; [`CryptoError::InvalidLength`] if `p` exceeds 2048 bits.
pub fn check_p_prime_and_subgroup(p: &[u8], g: i32) -> Result<bool, CryptoError> {
    let residue = g_residue_ok(p, g)?;
    let p_int = u2048_from_be(p).ok_or(CryptoError::InvalidLength {
        what: "p",
        len: p.len(),
    })?;
    Ok(residue && is_prime(Flavor::Safe, &p_int))
}

/// `2^1984 < x < p - 2^1984` (implies `1 < x < p - 1`).
pub(crate) fn in_safe_range(x: &U2048, p: &U2048) -> bool {
    if *p <= RANGE_MARGIN {
        return false;
    }
    let hi = p.wrapping_sub(&RANGE_MARGIN);
    RANGE_MARGIN < *x && *x < hi
}

/// Validated DH group parameters (`g`, 2048-bit safe prime `p`).
#[derive(Clone, PartialEq, Eq)]
pub struct DhParams {
    p: U2048,
    g: i32,
}

impl core::fmt::Debug for DhParams {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DhParams")
            .field("g", &self.g)
            .field("known_prime", &(self.p == KNOWN_PRIME))
            .finish()
    }
}

/// Result of the client side of the DH exchange.
#[derive(Debug)]
pub struct DhOutcome {
    /// `g^b mod p`, minimal big-endian bytes (as sent in `client_DH_inner_data`).
    pub g_b: Vec<u8>,
    /// `g_a^b mod p` as a 256-byte auth key.
    pub auth_key: AuthKey,
}

impl DhParams {
    /// Validates server-supplied `g` and `dh_prime`.
    ///
    /// # Errors
    /// [`CryptoError::BadDhPrime`] (size, not a safe prime), [`CryptoError::BadG`] (`g ∉ 2..=7`)
    /// or [`CryptoError::BadGForPrime`] (residue condition).
    pub fn validate(
        g: i32,
        dh_prime: &[u8],
        cache: &mut SafePrimeCache,
    ) -> Result<Self, CryptoError> {
        // 2^2047 < p < 2^2048: exactly 256 bytes with the top bit set.
        if dh_prime.len() != 256 || dh_prime.first().is_none_or(|b| b & 0x80 == 0) {
            return Err(CryptoError::BadDhPrime("p must be exactly 2048 bits"));
        }
        if !g_residue_ok(dh_prime, g)? {
            return Err(CryptoError::BadGForPrime(g));
        }
        let p = u2048_from_be(dh_prime).ok_or(CryptoError::BadDhPrime("p"))?;
        if !cache.is_safe_prime(&p) {
            return Err(CryptoError::BadDhPrime("p is not a safe prime"));
        }
        Ok(Self { p, g })
    }

    /// The generator.
    #[must_use]
    pub const fn g(&self) -> i32 {
        self.g
    }

    /// The prime as 256 big-endian bytes.
    #[must_use]
    pub fn prime(&self) -> [u8; 256] {
        u2048_to_be(&self.p)
    }

    pub(crate) const fn p(&self) -> &U2048 {
        &self.p
    }

    /// Checks the server's `g_a` (or any peer value) against `2^1984 < g_a < p - 2^1984`.
    ///
    /// # Errors
    /// [`CryptoError::GaOutOfRange`].
    pub fn check_g_a(&self, g_a: &[u8]) -> Result<(), CryptoError> {
        let v = u2048_from_be(g_a).ok_or(CryptoError::GaOutOfRange)?;
        if in_safe_range(&v, &self.p) {
            Ok(())
        } else {
            Err(CryptoError::GaOutOfRange)
        }
    }

    /// Computes `g_b = g^b mod p` and `auth_key = g_a^b mod p` (constant time in `b`).
    ///
    /// `b` is 256 caller-supplied random bytes (big-endian).
    ///
    /// # Errors
    /// [`CryptoError::GaOutOfRange`] (abort the handshake) or [`CryptoError::GbOutOfRange`]
    /// (retry with a fresh `b`).
    pub fn compute(&self, g_a: &[u8], b: &[u8; 256]) -> Result<DhOutcome, CryptoError> {
        self.check_g_a(g_a)?;
        let g_a = u2048_from_be(g_a).ok_or(CryptoError::GaOutOfRange)?;
        let params = monty_params(&self.p).ok_or(CryptoError::BadDhPrime("p is even"))?;
        let mut b = u2048_from_be(b).ok_or(CryptoError::GbOutOfRange)?;
        let g = U2048::from_u32(self.g.unsigned_abs());
        let g_b = pow_mod(&g, &b, &params);
        if !in_safe_range(&g_b, &self.p) {
            b.zeroize();
            return Err(CryptoError::GbOutOfRange);
        }
        let mut shared = pow_mod(&g_a, &b, &params);
        b.zeroize();
        let key_bytes = Zeroizing::new(u2048_to_be(&shared));
        shared.zeroize();
        let g_b_bytes = u2048_to_be(&g_b);
        Ok(DhOutcome {
            g_b: strip_leading_zeros(&g_b_bytes).to_vec(),
            auth_key: AuthKey::from_bytes(*key_bytes),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::*;
    use crate::test_util::unhex;

    fn be(v: u32) -> Vec<u8> {
        strip_leading_zeros(&v.to_be_bytes()).to_vec()
    }

    #[test]
    fn known_prime_matches_spec_and_residues() {
        let p = known_dh_prime();
        assert_eq!(hex::encode(&p[..16]), "c71caeb9c6b1c9048e6c522f70f13f73");
        assert_eq!(small_mod(&p, 8), 3);
        assert_eq!(small_mod(&p, 3), 2);
        assert_eq!(small_mod(&p, 5), 3);
        assert_eq!(small_mod(&p, 7), 6);
        assert_eq!(small_mod(&p, 24), 11);
        let mut cache = SafePrimeCache::new();
        for g in [3, 4, 7] {
            assert_eq!(DhParams::validate(g, &p, &mut cache).unwrap().g(), g);
        }
        for g in [2, 5, 6] {
            assert_eq!(
                DhParams::validate(g, &p, &mut cache),
                Err(CryptoError::BadGForPrime(g))
            );
        }
        for g in [-1, 0, 1, 8, 1000] {
            assert_eq!(
                DhParams::validate(g, &p, &mut cache),
                Err(CryptoError::BadG(g))
            );
        }
    }

    #[test]
    fn known_prime_is_really_a_safe_prime() {
        assert!(is_prime(Flavor::Safe, &KNOWN_PRIME));
        assert!(check_p_prime_and_subgroup(&known_dh_prime(), 3).unwrap());
    }

    #[test]
    fn subgroup_tables() {
        for (p, g) in [
            (23, 2),
            (47, 3),
            (11, 4),
            (11, 5),
            (179, 5),
            (383, 6),
            (479, 7),
            (383, 7),
            (503, 7),
        ] {
            assert!(check_p_prime_and_subgroup(&be(p), g).unwrap(), "({p}, {g})");
        }
        for (p, g) in [(11, 2), (13, 3), (13, 5), (13, 6), (13, 7)] {
            assert!(
                !check_p_prime_and_subgroup(&be(p), g).unwrap(),
                "({p}, {g})"
            );
        }
        for (p, g) in [(4, 0), (13, 0)] {
            assert_eq!(
                check_p_prime_and_subgroup(&be(p), g),
                Err(CryptoError::BadG(g))
            );
        }
    }

    #[test]
    fn rejects_bad_primes() {
        let mut cache = SafePrimeCache::new();
        let p = known_dh_prime();
        // 2047-bit value and wrong lengths.
        let mut short = p;
        short[0] = 0x7f;
        assert!(matches!(
            DhParams::validate(3, &short, &mut cache),
            Err(CryptoError::BadDhPrime(_))
        ));
        assert!(matches!(
            DhParams::validate(3, &p[1..], &mut cache),
            Err(CryptoError::BadDhPrime(_))
        ));
        // 2048 bits, residue condition for g = 3 holds, but p - 6 is not a safe prime.
        let composite = U2048::from_be_slice(&p).wrapping_sub(&U2048::from_u8(6));
        let comp_bytes = u2048_to_be(&composite);
        assert_eq!(small_mod(&comp_bytes, 3), 2);
        assert!(matches!(
            DhParams::validate(3, &comp_bytes, &mut cache),
            Err(CryptoError::BadDhPrime(_))
        ));
        assert_eq!(cache.accepted.len(), 0);
    }

    #[test]
    fn unknown_safe_prime_goes_through_cache() {
        // RFC 3526 group 14 (2048-bit MODP) is a safe prime; p mod 8 == 7 so g = 2 is valid.
        let p = unhex(concat!(
            "ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74",
            "020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f1437",
            "4fe1356d6d51c245e485b576625e7ec6f44c42e9a637ed6b0bff5cb6f406b7ed",
            "ee386bfb5a899fa5ae9f24117c4b1fe649286651ece45b3dc2007cb8a163bf05",
            "98da48361c55d39a69163fa8fd24cf5f83655d23dca3ad961c62f356208552bb",
            "9ed529077096966d670c354e4abc9804f1746c08ca18217c32905e462e36ce3b",
            "e39e772c180e86039b2783a2ec07a28fb5c55df06f4c52c9de2bcbf695581718",
            "3995497cea956ae515d2261898fa051015728e5a8aacaa68ffffffffffffffff",
        ));
        let mut cache = SafePrimeCache::new();
        assert!(DhParams::validate(2, &p, &mut cache).is_ok());
        assert_eq!(cache.accepted.len(), 1);
        assert!(DhParams::validate(2, &p, &mut cache).is_ok());
        assert_eq!(cache.accepted.len(), 1);
    }

    #[test]
    fn g_a_and_g_b_ranges() {
        let mut cache = SafePrimeCache::new();
        let params = DhParams::validate(3, &known_dh_prime(), &mut cache).unwrap();
        let p = *params.p();
        let bad = [
            U2048::ONE,
            U2048::ZERO,
            p.wrapping_sub(&U2048::ONE),
            p,
            RANGE_MARGIN,
            p.wrapping_sub(&RANGE_MARGIN),
            U2048::MAX,
        ];
        for v in bad {
            assert_eq!(
                params.check_g_a(&u2048_to_be(&v)),
                Err(CryptoError::GaOutOfRange)
            );
            assert_eq!(
                params.compute(&u2048_to_be(&v), &[1; 256]).unwrap_err(),
                CryptoError::GaOutOfRange
            );
        }
        let ok = RANGE_MARGIN.wrapping_add(&U2048::ONE);
        assert!(params.check_g_a(&u2048_to_be(&ok)).is_ok());
        assert!(params.check_g_a(&[0xff; 257]).is_err());
        // b = 1 gives g_b = 3, far below the margin: caller must retry.
        let mut b = [0u8; 256];
        b[255] = 1;
        assert_eq!(
            params.compute(&u2048_to_be(&ok), &b).unwrap_err(),
            CryptoError::GbOutOfRange
        );
    }

    #[test]
    fn dh_agreement_both_sides() {
        let mut cache = SafePrimeCache::new();
        let params = DhParams::validate(3, &known_dh_prime(), &mut cache).unwrap();
        let a = [0x5a; 256];
        let b = [0xa5; 256];
        // Server side: g_a = g^a.
        let g_a = crate::bigint::modpow(&[3], &a, &known_dh_prime()).unwrap();
        let client = params.compute(&g_a, &b).unwrap();
        let server_key = crate::bigint::modpow(&client.g_b, &a, &known_dh_prime()).unwrap();
        assert_eq!(client.auth_key.as_bytes(), &server_key);
    }
}
