//! Fixed-width big-integer glue over `crypto-bigint` (`U2048` for every modulus used by MTProto).
//!
//! Decision: stack-allocated `Uint`/`FixedMontyForm` instead of `BoxedUint`: every modulus is at
//! most 2048 bits, no allocation is needed, and `FixedMontyForm::pow` is constant time in the
//! exponent (all 2048 bits are processed).

use crypto_bigint::modular::{FixedMontyForm, FixedMontyParams};
use crypto_bigint::{Odd, U2048};
use zeroize::Zeroize;

use crate::CryptoError;
use crate::util::strip_leading_zeros;

/// Byte length of a 2048-bit integer.
pub(crate) const BYTES_2048: usize = 256;

/// Parses a big-endian integer of at most 256 significant bytes (leading zeros are ignored).
pub(crate) fn u2048_from_be(bytes: &[u8]) -> Option<U2048> {
    let stripped = strip_leading_zeros(bytes);
    if stripped.len() > BYTES_2048 {
        return None;
    }
    let mut buf = [0u8; BYTES_2048];
    for (d, s) in buf.iter_mut().rev().zip(stripped.iter().rev()) {
        *d = *s;
    }
    // `buf` has exactly the byte width of `U2048`, so this cannot panic.
    let out = U2048::from_be_slice(&buf);
    buf.zeroize();
    Some(out)
}

/// Encodes as exactly 256 big-endian bytes.
pub(crate) fn u2048_to_be(x: &U2048) -> [u8; BYTES_2048] {
    let mut enc = x.to_be_bytes();
    let mut out = [0u8; BYTES_2048];
    for (o, i) in out.iter_mut().zip(enc.as_ref()) {
        *o = *i;
    }
    enc.zeroize();
    out
}

/// Montgomery parameters for an odd modulus (the modulus itself is public, so the vartime
/// precomputation is fine).
pub(crate) fn monty_params(modulus: &U2048) -> Option<FixedMontyParams<{ U2048::LIMBS }>> {
    let odd: Option<Odd<U2048>> = Odd::new(*modulus).into_option();
    odd.map(FixedMontyParams::new_vartime)
}

/// `base^exp mod m` in constant time with respect to `exp` (all 2048 exponent bits processed).
pub(crate) fn pow_mod(
    base: &U2048,
    exp: &U2048,
    params: &FixedMontyParams<{ U2048::LIMBS }>,
) -> U2048 {
    let mut b = FixedMontyForm::new(base, params);
    let r = b.pow(exp).retrieve();
    b.zeroize();
    r
}

/// Constant-time (in `exp`) modular exponentiation over big-endian byte strings of at most
/// 256 significant bytes. Returns the result as 256 big-endian bytes.
///
/// # Errors
/// [`CryptoError::InvalidLength`] if an input exceeds 2048 bits or the modulus is even
/// (Montgomery form requires an odd modulus; every MTProto modulus is odd).
pub fn modpow(base: &[u8], exp: &[u8], modulus: &[u8]) -> Result<[u8; 256], CryptoError> {
    let too_long = |what, len| CryptoError::InvalidLength { what, len };
    let b = u2048_from_be(base).ok_or(too_long("base", base.len()))?;
    let mut e = u2048_from_be(exp).ok_or(too_long("exponent", exp.len()))?;
    let m = u2048_from_be(modulus).ok_or(too_long("modulus", modulus.len()))?;
    let params = monty_params(&m).ok_or(too_long("modulus (even)", modulus.len()))?;
    let r = pow_mod(&b, &e, &params);
    e.zeroize();
    Ok(u2048_to_be(&r))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::*;

    #[test]
    fn small_modpow() {
        let r = modpow(&[3], &[200], &[0x01, 0x01]).unwrap(); // 3^200 mod 257
        assert_eq!(r[..254], [0; 254]);
        let mut acc: u32 = 1;
        for _ in 0..200 {
            acc = acc * 3 % 257;
        }
        assert_eq!(u32::from(r[254]) * 256 + u32::from(r[255]), acc);
    }

    #[test]
    fn modpow_rejects_bad_inputs() {
        assert!(modpow(&[2], &[3], &[4]).is_err());
        assert!(modpow(&[1; 257], &[3], &[5]).is_err());
        assert!(modpow(&[2], &[3], &[0]).is_err());
        // Leading zeros beyond 256 bytes are fine.
        let mut padded = vec![0u8; 300];
        padded.push(7);
        assert_eq!(modpow(&padded, &[1], &[11]).unwrap()[255], 7);
    }

    #[test]
    fn be_roundtrip() {
        let mut v = [0u8; 256];
        v[0] = 0x80;
        v[255] = 1;
        assert_eq!(u2048_to_be(&u2048_from_be(&v).unwrap()), v);
        assert_eq!(u2048_from_be(&[]).unwrap(), U2048::ZERO);
    }
}
