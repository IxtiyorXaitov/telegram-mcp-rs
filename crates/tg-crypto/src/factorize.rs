//! `pq` factorization for `resPQ` (Pollard-Brent on `u64` with `u128` multiplication).
//!
//! `pq < 2^63` by spec, so no big integers are needed. The algorithm is deterministic
//! (`y0 = 2`, `c = 1, 2, ...`) so tests are reproducible; a deterministic Miller-Rabin pre-check
//! rejects prime inputs instead of looping on them, and the work is bounded.

use core::num::NonZeroU64;

use crate::CryptoError;

/// Upper bound for Brent's cycle length `r` before trying the next `c`.
const MAX_R: u64 = 1 << 26;
/// Number of polynomial constants tried before giving up.
const MAX_C: u64 = 32;
/// Batch size for the gcd accumulation.
const BATCH: u64 = 128;

fn mul_mod(a: u64, b: u64, n: NonZeroU64) -> u64 {
    let r = u128::from(a)
        .wrapping_mul(u128::from(b))
        .checked_rem(u128::from(n.get()))
        .unwrap_or(0);
    // r < n <= u64::MAX, so the conversion always succeeds.
    u64::try_from(r).unwrap_or(0)
}

fn pow_mod(mut base: u64, mut exp: u64, n: NonZeroU64) -> u64 {
    let mut acc = u64::from(n.get() != 1);
    base = mul_mod(base, 1, n);
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mul_mod(acc, base, n);
        }
        base = mul_mod(base, base, n);
        exp >>= 1;
    }
    acc
}

/// Deterministic Miller-Rabin, exact for every `u64`.
fn is_prime(n: u64) -> bool {
    const BASES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];
    if n < 2 {
        return false;
    }
    for p in BASES {
        if n == p {
            return true;
        }
        if n.is_multiple_of(p) {
            return false;
        }
    }
    let Some(nz) = NonZeroU64::new(n) else {
        return false;
    };
    let n_minus_1 = n.wrapping_sub(1);
    let s = n_minus_1.trailing_zeros();
    let d = n_minus_1 >> s;
    'bases: for a in BASES {
        let mut x = pow_mod(a, d, nz);
        if x == 1 || x == n_minus_1 {
            continue;
        }
        for _ in 1..s {
            x = mul_mod(x, x, nz);
            if x == n_minus_1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while let Some(t) = a.checked_rem(b) {
        a = b;
        b = t;
    }
    a
}

/// One Brent run with constant `c`; returns a non-trivial factor or `None`.
#[allow(clippy::many_single_char_names)] // textbook notation of the algorithm
fn brent(n: NonZeroU64, c: u64) -> Option<u64> {
    let nv = n.get();
    let f = |y: u64| -> u64 {
        // y < n < 2^64, so y^2 + c < 2^128: no wrap-around actually happens.
        let r = u128::from(y)
            .wrapping_mul(u128::from(y))
            .wrapping_add(u128::from(c))
            .checked_rem(u128::from(nv))
            .unwrap_or(0);
        u64::try_from(r).unwrap_or(0)
    };
    let (mut y, mut g, mut r, mut q) = (2u64.checked_rem(nv).unwrap_or(0), 1u64, 1u64, 1u64);
    let (mut x, mut ys) = (0u64, 0u64);
    while g == 1 {
        x = y;
        for _ in 0..r {
            y = f(y);
        }
        let mut k = 0u64;
        while k < r && g == 1 {
            ys = y;
            for _ in 0..BATCH.min(r.saturating_sub(k)) {
                y = f(y);
                q = mul_mod(q, x.abs_diff(y), n);
            }
            g = gcd(q, nv);
            k = k.saturating_add(BATCH);
        }
        r = r.saturating_mul(2);
        if r > MAX_R {
            return None;
        }
    }
    if g == nv {
        // Backtrack one step at a time from the last checkpoint.
        for _ in 0..=r {
            ys = f(ys);
            g = gcd(x.abs_diff(ys), nv);
            if g > 1 {
                break;
            }
        }
    }
    (g > 1 && g < nv).then_some(g)
}

/// Splits `pq` into `(p, q)` with `1 < p <= q` and `p * q == pq`.
///
/// # Errors
/// [`CryptoError::FactorizationFailed`] if `pq < 4`, `pq` is prime, or no factor was found
/// within the work bound (never happens for valid server values).
pub fn factorize(pq: u64) -> Result<(u64, u64), CryptoError> {
    let n = NonZeroU64::new(pq).ok_or(CryptoError::FactorizationFailed)?;
    if pq < 4 || is_prime(pq) {
        return Err(CryptoError::FactorizationFailed);
    }
    let factor = if pq.is_multiple_of(2) {
        Some(2)
    } else {
        (1..=MAX_C).find_map(|c| brent(n, c))
    };
    let p = factor.ok_or(CryptoError::FactorizationFailed)?;
    let q = pq.checked_div(p).ok_or(CryptoError::FactorizationFailed)?;
    let (p, q) = if p <= q { (p, q) } else { (q, p) };
    if p.checked_mul(q) != Some(pq) || p <= 1 {
        return Err(CryptoError::FactorizationFailed);
    }
    Ok((p, q))
}

/// Decodes `resPQ.pq` (big-endian, at most 8 bytes) and factorizes it.
///
/// # Errors
/// [`CryptoError::InvalidLength`] if `pq` is empty or longer than 8 bytes; otherwise see
/// [`factorize`].
pub fn factorize_pq_bytes(pq: &[u8]) -> Result<(u64, u64), CryptoError> {
    if pq.is_empty() || pq.len() > 8 {
        return Err(CryptoError::InvalidLength {
            what: "pq",
            len: pq.len(),
        });
    }
    let value = pq.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
    factorize(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn reference_v2_vectors() {
        assert_eq!(
            factorize(1_470_626_929_934_143_021).unwrap(),
            (1_206_429_347, 1_218_991_343)
        );
        assert_eq!(
            factorize(2_363_612_107_535_801_713).unwrap(),
            (1_518_968_219, 1_556_064_227)
        );
        assert_eq!(
            factorize(2_000_000_000_000_000_006).unwrap(),
            (2, 1_000_000_000_000_000_003)
        );
    }

    #[test]
    fn handshake_pq() {
        assert_eq!(
            factorize_pq_bytes(&hex::decode("19546f942a11278d").unwrap()).unwrap(),
            (1_152_574_733, 1_583_590_529)
        );
    }

    #[test]
    fn rejects_bad_input() {
        for v in [0, 1, 2, 3, 5, 1_000_000_007, 18_446_744_073_709_551_557] {
            assert_eq!(factorize(v), Err(CryptoError::FactorizationFailed), "{v}");
        }
        assert!(factorize_pq_bytes(&[]).is_err());
        assert!(factorize_pq_bytes(&[1; 9]).is_err());
        assert_eq!(factorize(4).unwrap(), (2, 2));
        assert_eq!(factorize(15).unwrap(), (3, 5));
    }

    #[test]
    fn miller_rabin_small() {
        let primes: Vec<u64> = (0..200).filter(|&n| is_prime(n)).collect();
        assert_eq!(primes.len(), 46);
        assert!(!is_prime(3_215_031_751)); // strong pseudoprime to bases 2, 3, 5, 7
    }

    fn prime_below(mut n: u64) -> u64 {
        while !is_prime(n) {
            n -= 1;
        }
        n
    }

    proptest! {
        #[test]
        fn random_semiprimes(a in (1u64 << 20)..(1u64 << 31), b in (1u64 << 20)..(1u64 << 31)) {
            let (p, q) = (prime_below(a), prime_below(b));
            let (p, q) = if p <= q { (p, q) } else { (q, p) };
            prop_assert_eq!(factorize(p * q).unwrap(), (p, q));
        }
    }
}
