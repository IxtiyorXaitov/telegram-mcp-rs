//! RSA for the auth-key handshake: embedded server keys, fingerprints, raw RSA and `RSA_PAD`
//! (`/mtproto/auth_key` §4.1). Legacy (SHA1 ‖ data ‖ random) padding is intentionally absent.

use crypto_bigint::modular::FixedMontyForm;
use crypto_bigint::{U64, U2048};
use zeroize::{Zeroize, Zeroizing};

use crate::CryptoError;
use crate::aes_ige::ige_encrypt;
use crate::bigint::{monty_params, u2048_from_be, u2048_to_be};
use crate::hash::{sha1, sha256};
use crate::util::{collect_array, strip_leading_zeros, tl_write_bytes, xor_arrays};

/// Maximum length of the data passed to `RSA_PAD`.
pub const RSA_PAD_MAX_DATA: usize = 144;
/// Length of `data_with_padding`.
const PADDED_LEN: usize = 192;

/// An RSA public key with its Telegram fingerprint.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RsaPublicKey {
    n: U2048,
    e: u32,
    fingerprint: i64,
}

impl core::fmt::Debug for RsaPublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RsaPublicKey")
            .field("fingerprint", &format_args!("{:016x}", self.fingerprint))
            .field("e", &self.e)
            .finish_non_exhaustive()
    }
}

/// Fingerprint: `i64_le(SHA1(tl_bytes(n) ‖ tl_bytes(e))[12..20])`, `n`/`e` minimal big-endian.
///
/// # Errors
/// [`CryptoError::InvalidRsaKey`] if `n` is longer than the TL bytes limit.
pub fn compute_fingerprint(n_be: &[u8], e: u32) -> Result<i64, CryptoError> {
    let mut buf = Vec::with_capacity(272);
    tl_write_bytes(&mut buf, strip_leading_zeros(n_be))
        .ok_or(CryptoError::InvalidRsaKey("modulus too long"))?;
    tl_write_bytes(&mut buf, strip_leading_zeros(&e.to_be_bytes()))
        .ok_or(CryptoError::InvalidRsaKey("exponent"))?;
    let digest = sha1(&[&buf]);
    Ok(i64::from_le_bytes(collect_array(digest.iter().skip(12))))
}

impl RsaPublicKey {
    /// Compile-time constructor for the embedded keys (fingerprints are asserted by tests).
    const fn from_be_hex(n_hex: &str, e: u32, fingerprint: i64) -> Self {
        Self {
            n: U2048::from_be_hex(n_hex),
            e,
            fingerprint,
        }
    }

    /// Builds a key from its big-endian modulus and public exponent (e.g. CDN keys received at
    /// runtime) and computes its fingerprint.
    ///
    /// # Errors
    /// [`CryptoError::InvalidRsaKey`] unless `n` is an odd 2048-bit number and `e > 1`.
    pub fn from_n_e(n_be: &[u8], e: u32) -> Result<Self, CryptoError> {
        let stripped = strip_leading_zeros(n_be);
        if stripped.len() != 256 || stripped.first().is_none_or(|b| b & 0x80 == 0) {
            return Err(CryptoError::InvalidRsaKey("modulus must be 2048 bits"));
        }
        let n = u2048_from_be(stripped).ok_or(CryptoError::InvalidRsaKey("modulus"))?;
        if monty_params(&n).is_none() {
            return Err(CryptoError::InvalidRsaKey("modulus must be odd"));
        }
        if e < 3 {
            return Err(CryptoError::InvalidRsaKey("exponent"));
        }
        Ok(Self {
            n,
            e,
            fingerprint: compute_fingerprint(stripped, e)?,
        })
    }

    /// Parses a PKCS#1 `RSAPublicKey` DER structure (`SEQUENCE { INTEGER n, INTEGER e }`), the
    /// body of a `-----BEGIN RSA PUBLIC KEY-----` PEM block.
    ///
    /// # Errors
    /// [`CryptoError::InvalidRsaKey`] on malformed DER or an unusable key.
    pub fn from_pkcs1_der(der: &[u8]) -> Result<Self, CryptoError> {
        let (seq, rest) = der_tlv(der, 0x30)?;
        if !rest.is_empty() {
            return Err(CryptoError::InvalidRsaKey("trailing data"));
        }
        let (n, seq) = der_tlv(seq, 0x02)?;
        let (e, seq) = der_tlv(seq, 0x02)?;
        if !seq.is_empty() {
            return Err(CryptoError::InvalidRsaKey("trailing data in sequence"));
        }
        let e = strip_leading_zeros(e);
        if e.len() > 4 {
            return Err(CryptoError::InvalidRsaKey("exponent too large"));
        }
        let e = e.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
        Self::from_n_e(n, e)
    }

    /// The Telegram fingerprint of this key.
    #[must_use]
    pub const fn fingerprint(&self) -> i64 {
        self.fingerprint
    }

    /// Public exponent.
    #[must_use]
    pub const fn exponent(&self) -> u32 {
        self.e
    }

    /// Modulus as 256 big-endian bytes.
    #[must_use]
    pub fn modulus(&self) -> [u8; 256] {
        u2048_to_be(&self.n)
    }

    /// Textbook RSA: `block^e mod n` as exactly 256 big-endian bytes.
    ///
    /// # Errors
    /// [`CryptoError::RsaInputTooLarge`] if `block >= n`.
    pub fn encrypt_raw(&self, block: &[u8; 256]) -> Result<[u8; 256], CryptoError> {
        let mut m = u2048_from_be(block).ok_or(CryptoError::RsaInputTooLarge)?;
        if m >= self.n {
            m.zeroize();
            return Err(CryptoError::RsaInputTooLarge);
        }
        let params = monty_params(&self.n).ok_or(CryptoError::InvalidRsaKey("modulus"))?;
        let mut base = FixedMontyForm::new(&m, &params);
        // `e` is public, so the variable-time exponentiation is fine.
        let c = base.pow_vartime(&U64::from_u32(self.e)).retrieve();
        base.zeroize();
        m.zeroize();
        Ok(u2048_to_be(&c))
    }
}

/// Reads one DER TLV with the expected tag; returns `(content, rest)`.
fn der_tlv(input: &[u8], tag: u8) -> Result<(&[u8], &[u8]), CryptoError> {
    let bad = CryptoError::InvalidRsaKey("malformed DER");
    let (&t, rest) = input.split_first().ok_or(bad.clone())?;
    if t != tag {
        return Err(bad);
    }
    let (&first, mut rest) = rest.split_first().ok_or(bad.clone())?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 2 {
            return Err(bad);
        }
        let (len_bytes, after) = rest.split_at_checked(count).ok_or(bad.clone())?;
        rest = after;
        len_bytes
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b))
    };
    rest.split_at_checked(len).ok_or(bad)
}

/// One `RSA_PAD` attempt with a given `temp_key`.
///
/// `random_padding` must hold at least `192 - data.len()` bytes (only that prefix is used).
/// Returns `Ok(None)` when `key_aes_encrypted >= n`: the caller must retry with a fresh
/// `temp_key` (probability ≈ 1 - n/2^2048 per attempt, ~22% for the test-DC key).
///
/// # Errors
/// [`CryptoError::RsaDataTooLong`] or [`CryptoError::InvalidLength`] for short padding.
pub fn rsa_pad_attempt(
    data: &[u8],
    key: &RsaPublicKey,
    random_padding: &[u8],
    temp_key: &[u8; 32],
) -> Result<Option<[u8; 256]>, CryptoError> {
    if data.len() > RSA_PAD_MAX_DATA {
        return Err(CryptoError::RsaDataTooLong { len: data.len() });
    }
    let pad_len = PADDED_LEN.saturating_sub(data.len());
    let padding = random_padding
        .get(..pad_len)
        .ok_or(CryptoError::InvalidLength {
            what: "RSA_PAD random padding",
            len: random_padding.len(),
        })?;
    // data_with_padding (192) contains new_nonce: keep every intermediate in zeroizing buffers.
    let with_padding: Zeroizing<[u8; PADDED_LEN]> =
        Zeroizing::new(collect_array(data.iter().chain(padding)));
    let hash = sha256(&[temp_key, &*with_padding]);
    let mut with_hash: Zeroizing<[u8; 224]> =
        Zeroizing::new(collect_array(with_padding.iter().rev().chain(hash.iter())));
    ige_encrypt(&mut *with_hash, temp_key, &[0; 32])?;
    let temp_key_xor = xor_arrays(temp_key, &sha256(&[&*with_hash]));
    let key_aes_encrypted: Zeroizing<[u8; 256]> =
        Zeroizing::new(collect_array(temp_key_xor.iter().chain(with_hash.iter())));
    match key.encrypt_raw(&key_aes_encrypted) {
        Ok(c) => Ok(Some(c)),
        Err(CryptoError::RsaInputTooLarge) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `RSA_PAD` with caller-supplied randomness, laid out as follows:
/// `random[0 .. 192-len(data)]` is the padding and attempt `k` uses
/// `temp_key = random[192+32k .. 224+32k]`. Supply e.g. `192 + 32 * 16` bytes so that running
/// out of attempts is practically impossible.
///
/// # Errors
/// [`CryptoError::RsaPadEntropyExhausted`] if every supplied `temp_key` failed, plus the errors
/// of [`rsa_pad_attempt`].
pub fn rsa_pad_encrypt(
    data: &[u8],
    key: &RsaPublicKey,
    random: &[u8],
) -> Result<[u8; 256], CryptoError> {
    let temp_keys = random.get(PADDED_LEN..).unwrap_or(&[]);
    let (chunks, _) = temp_keys.as_chunks::<32>();
    for temp_key in chunks {
        if let Some(out) = rsa_pad_attempt(data, key, random, temp_key)? {
            return Ok(out);
        }
    }
    if data.len() > RSA_PAD_MAX_DATA {
        return Err(CryptoError::RsaDataTooLong { len: data.len() });
    }
    Err(CryptoError::RsaPadEntropyExhausted)
}

/// The embedded server keys, in priority order.
pub static BUILTIN_KEYS: [RsaPublicKey; 10] = [
    PRODUCTION_KEY,
    TEST_KEY,
    ANDROID_NEW_1_KEY,
    ANDROID_NEW_2_KEY,
    ANDROID_NEW_3_KEY,
    ANDROID_NEW_4_KEY,
    ANDROID_OLD_1_KEY,
    ANDROID_OLD_2_KEY,
    ANDROID_OLD_3_KEY,
    ANDROID_OLD_4_KEY,
];

/// Picks the key for the first fingerprint in `server_fingerprints` (server order) that we know.
#[must_use]
pub fn find_key(server_fingerprints: &[i64]) -> Option<&'static RsaPublicKey> {
    server_fingerprints
        .iter()
        .find_map(|fp| BUILTIN_KEYS.iter().find(|k| k.fingerprint == *fp))
}

/// Production key (my.telegram.org). Fingerprint `d09d1d85de64fd85`.
pub const PRODUCTION_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "e8bb3305c0b52c6cf2afdf7637313489e63e05268e5badb601af417786472e5f",
        "93b85438968e20e6729a301c0afc121bf7151f834436f7fda680847a66bf64ac",
        "cec78ee21c0b316f0edafe2f41908da7bd1f4a5107638eeb67040ace472a14f9",
        "0d9f7c2b7def99688ba3073adb5750bb02964902a359fe745d8170e36876d4fd",
        "8a5d41b2a76cbff9a13267eb9580b2d06d10357448d20d9da2191cb5d8c93982",
        "961cdfdeda629e37f1fb09a0722027696032fe61ed663db7a37f6f263d370f69",
        "db53a0dc0a1748bdaaff6209d5645485e6e001d1953255757e4b8e42813347b1",
        "1da6ab500fd0ace7e6dfa3736199ccaf9397ed0745a427dcfa6cd67bcb1acff3",
    ),
    65537,
    -3_414_540_481_677_951_611,
);

/// Test-DC key (my.telegram.org). Fingerprint `b25898df208d2603`.
pub const TEST_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "c8c11d635691fac091dd9489aedced2932aa8a0bcefef05fa800892d9b52ed03",
        "200865c9e97211cb2ee6c7ae96d3fb0e15aeffd66019b44a08a240cfdd2868a8",
        "5e1f54d6fa5deaa041f6941ddf302690d61dc476385c2fa655142353cb4e4b59",
        "f6e5b6584db76fe8b1370263246c010c93d011014113ebdf987d093f9d37c2be",
        "48352d69a1683f8f6e6c2167983c761e3ab169fde5daaa12123fa1beab621e4d",
        "a5935e9c198f82f35eae583a99386d8110ea6bd1abb0f568759f62694419ea5f",
        "69847c43462abef858b4cb5edc84e7b9226cd7bd7e183aa974a712c079dde85b",
        "9dc063b8a5c08e8f859c0ee5dcd824c7807f20153361a7f63cfd2a433a1be7f5",
    ),
    65537,
    -5_595_554_452_916_591_101,
);

/// Android "new" key #1. Fingerprint `0bc35f3509f7b7a5`.
pub const ANDROID_NEW_1_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "aeec36c8ffc109cb099624685b97815415657bd76d8c9c3e398103d7ad16c9bb",
        "a6f525ed0412d7ae2c2de2b44e77d72cbf4b7438709a4e646a05c43427c7f184",
        "debf72947519680e651500890c6832796dd11f772c25ff8f576755afe055b0a3",
        "752c696eb7d8da0d8be1faf38c9bdd97ce0a77d3916230c4032167100edd0f9e",
        "7a3a9b602d04367b689536af0d64b613ccba7962939d3b57682beb6dae5b6081",
        "30b2e52aca78ba023cf6ce806b1dc49c72cf928a7199d22e3d7ac84e47bc9427",
        "d0236945d10dbd15177bab413fbf0edfda09f014c7a7da088dde9759702ca760",
        "af2b8e4e97cc055c617bd74c3d97008635b98dc4d621b4891da9fb0473047927",
    ),
    65537,
    847_625_836_280_919_973,
);

/// Android "new" key #2. Fingerprint `15ae5fa8b5529542`.
pub const ANDROID_NEW_2_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "bdf2c77d81f6afd47bd30f29ac76e55adfe70e487e5e48297e5a9055c9c07d2b",
        "93b4ed3994d3eca5098bf18d978d54f8b7c713eb10247607e69af9ef44f38e28",
        "f8b439f257a11572945cc0406fe3f37bb92b79112db69eedf2dc71584a661638",
        "ea5becb9e23585074b80d57d9f5710dd30d2da940e0ada2f1b878397dc1a72b5",
        "ce2531b6f7dd158e09c828d03450ca0ff8a174deacebcaa22dde84ef66ad370f",
        "259d18af806638012da0ca4a70baa83d9c158f3552bc9158e69bf332a45809e1",
        "c36905a5caa12348dd57941a482131be7b2355a5f4635374f3bd3ddf5ff925bf",
        "4809ee27c1e67d9120c5fe08a9de458b1b4a3c5d0a428437f2beca81f4e2d5ff",
    ),
    65537,
    1_562_291_298_945_373_506,
);

/// Android "new" key #3. Fingerprint `aeae98e13cd7f94f`.
pub const ANDROID_NEW_3_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "b3f762b739be98f343eb1921cf0148cfa27ff7af02b6471213fed9daa0098976",
        "e667750324f1abcea4c31e43b7d11f1579133f2b3d9fe27474e462058884e5e1",
        "b123be9cbbc6a443b2925c08520e7325e6f1a6d50e117eb61ea49d2534c8bb4d",
        "2ae4153fabe832b9edf4c5755fdd8b19940b81d1d96cf433d19e6a22968a85dc",
        "80f0312f596bd2530c1cfb28b5fe019ac9bc25cd9c2a5d8a0f3a1c0c79bcca52",
        "4d315b5e21b5c26b46babe3d75d06d1cd33329ec782a0f22891ed1db42a1d6c0",
        "dea431428bc4d7aabdcf3e0eb6fda4e23eb7733e7727e9a1915580796c55188d",
        "2596d2665ad1182ba7abf15aaa5a8b779ea996317a20ae044b820bff35b6e8a1",
    ),
    65537,
    -5_859_577_972_006_586_033,
);

/// Android "new" key #4. Fingerprint `5a181b2235057d98`.
pub const ANDROID_NEW_4_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "be6a71558ee577ff03023cfa17aab4e6c86383cff8a7ad38edb9fafe6f323f2d",
        "5106cbc8cafb83b869cffd1ccf121cd743d509e589e68765c96601e813dc5b9d",
        "fc4be415c7a6526132d0035ca33d6d6075d4f535122a1cdfe017041f1088d141",
        "9f65c8e5490ee613e16dbf662698c0f54870f0475fa893fc41eb55b08ff1ac21",
        "1bc045ded31be27d12c96d8d3cfc6a7ae8aa50bf2ee0f30ed507cc2581e3dec5",
        "6de94f5dc0a7abee0be990b893f2887bd2c6310a1e0a9e3e38bd34fded254150",
        "8dc102a9c9b4c95effd9dd2dfe96c29be647d6c69d66ca500843cfaed6e44019",
        "6f1dbe0e2e22163c61ca48c79116fa77216726749a976a1c4b0944b5121e8c01",
    ),
    65537,
    6_491_968_696_586_960_280,
);

/// Android "old" key #1. Fingerprint `c3b42b026ce86b21`.
pub const ANDROID_OLD_1_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "c150023e2f70db7985ded064759cfecf0af328e69a41daf4d6f01b538135a6f9",
        "1f8f8b2a0ec9ba9720ce352efcf6c5680ffc424bd634864902de0b4bd6d49f4e",
        "580230e3ae97d95c8b19442b3c0a10d8f5633fecedd6926a7f6dab0ddb7d457f",
        "9ea81b8465fcd6fffeed114011df91c059caedaf97625f6c96ecc74725556934",
        "ef781d866b34f011fce4d835a090196e9a5f0e4449af7eb697ddb9076494ca5f",
        "81104a305b6dd27665722c46b60e5df680fb16b210607ef217652e60236c255f",
        "6a28315f4083a96791d7214bf64c1df4fd0db1944fb26a2a57031b32eee64ad1",
        "5a8ba68885cde74a5bfc920f6abf59ba5c75506373e7130f9042da922179251f",
    ),
    65537,
    -4_344_800_451_088_585_951,
);

/// Android "old" key #2. Fingerprint `9a996a1db11c729b`.
pub const ANDROID_OLD_2_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "c6aeda78b02a251db4b6441031f467fa871faed32526c436524b1fb3b5dca28e",
        "fb8c089dd1b46d92c895993d87108254951c5f001a0f055f3063dcd14d431a30",
        "0eb9e29517e359a1c9537e5e87ab1b116faecf5d17546ebc21db234d9d336a69",
        "3efcb2b6fbcca1e7d1a0be414dca408a11609b9c4269a920b09fed1f9a1597be",
        "02761430f09e4bc48fcafbe289054c99dba51b6b5eb7d9c3a2ab4e490545b467",
        "6bd620e93804bcac93bf94f73f92c729ca899477ff17625ef14a934d51dc11d5",
        "f8650a3364586b3a52fcff2fedec8a8406cac4e751705a472e55707e3c8cd559",
        "4342b119c6c3293532d85dbe9271ed54a2fd18b4dc79c04a30951107d5639397",
    ),
    65537,
    -7_306_692_244_673_891_685,
);

/// Android "old" key #3. Fingerprint `b05b2a6f70cdea78`.
pub const ANDROID_OLD_3_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "b1066749655935f0a5936f517034c943bea7f3365a8931ae52c8bcb14856f004",
        "b83d26cf2839be0f22607470d67481771c1ce5ec31de16b20bbaa4ecd2f7d2ec",
        "f6b6356f27501c226984263edc046b89fb6d3981546b01d7bd34fedcfcc1058e",
        "2d494bda732ff813e50e1c6ae249890b225f82b22b1e55fcb063dc3c0e18e91c",
        "28d0c4aa627dec8353eee6038a95a4fd1ca984eb09f94aeb7a2220635a8ceb45",
        "0ea7e61d915cdb4eecedaa083aa3801daf071855ec1fb38516cb6c2996d2d60c",
        "0ecbcfa57e4cf1fb0ed39b2f37e94ab4202ecf595e167b3ca62669a6da520859",
        "fb6d6c6203dfdfc79c75ec3ee97da8774b2da903e3435f2cd294670a75a526c1",
    ),
    65537,
    -5_738_946_642_031_285_640,
);

/// Android "old" key #4. Fingerprint `71e025b6c76033e3`.
pub const ANDROID_OLD_4_KEY: RsaPublicKey = RsaPublicKey::from_be_hex(
    concat!(
        "c2a8c55b4a62e2b78a19b91cf692bcdc4ba7c23fe4d06f194e2a0c30f6d9996f",
        "7d1a2bcc89bc1ac4333d44359a6c433252d1a8402d9970378b5912b75bc8cc3f",
        "a76710a025bcb9032df0b87d7607cc53b928712a174ea2a80a8176623588119d",
        "42ffce40205c6d72160860d8d80b22a8b8651907cf388effbef29cd7cf2b4eb8",
        "a872052da1351cfe7fec214ce48304ea472bd66329d60115b3420d08f6894b04",
        "10b6ab9450249967617670c932f7cbdb5d6fbcce1e492c595f483109999b2661",
        "fcdeec31b196429b7834c7211a93c6789d9ee601c18c39e521fda9d7264e61e5",
        "18add6f0712d2d5228204b851e13c4f322e5c5431c3b7f31089668486aadc59f",
    ),
    65537,
    8_205_599_988_028_290_019,
);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::test_util::unhex;
    use base64::Engine;

    /// PKCS#1 bodies of the PEM files the keys were taken from, with the spec fingerprints.
    const PEMS: [(&str, i64, &str); 10] = [
        (
            "PRODUCTION",
            -3_414_540_481_677_951_611,
            "MIIBCgKCAQEA6LszBcC1LGzyr992NzE0ieY+BSaOW622Aa9Bd4ZHLl+TuFQ4lo4g5nKaMBwK/BIb9xUfg0Q29/2mgIR6Zr9krM7HjuIcCzFvDtr+L0GQjae9H0pRB2OO62cECs5HKhT5DZ98K33vmWiLowc621dQuwKWSQKjWf50XYFw42h21P2KXUGyp2y/+aEyZ+uVgLLQbRA1dEjSDZ2iGRy12Mk5gpYc397aYp438fsJoHIgJ2lgMv5h7WY9t6N/byY9Nw9p21Og3AoXSL2q/2IJ1WRUhebgAdGVMlV1fkuOQoEzR7EdpqtQD9Cs5+bfo3Nhmcyvk5ftB0WkJ9z6bNZ7yxrP8wIDAQAB",
        ),
        (
            "TEST",
            -5_595_554_452_916_591_101,
            "MIIBCgKCAQEAyMEdY1aR+sCR3ZSJrtztKTKqigvO/vBfqACJLZtS7QMgCGXJ6XIRyy7mx66W0/sOFa7/1mAZtEoIokDP3ShoqF4fVNb6XeqgQfaUHd8wJpDWHcR2OFwvplUUI1PLTktZ9uW2WE23b+ixNwJjJGwBDJPQEQFBE+vfmH0JP503wr5INS1poWg/j25sIWeYPHYeOrFp/eXaqhISP6G+q2IeTaWTXpwZj4LzXq5YOpk4bYEQ6mvRq7D1aHWfYmlEGepfaYR8Q0YqvvhYtMte3ITnuSJs171+GDqpdKcSwHnd6FudwGO4pcCOj4WcDuXc2CTHgH8gFTNhp/Y8/SpDOhvn9QIDAQAB",
        ),
        (
            "ANDROID_NEW_1",
            847_625_836_280_919_973,
            "MIIBCgKCAQEAruw2yP/BCcsJliRoW5eBVBVle9dtjJw+OYED160Wybum9SXtBBLXriwt4rROd9csv0t0OHCaTmRqBcQ0J8fxhN6/cpR1GWgOZRUAiQxoMnlt0R93LCX/j1dnVa/gVbCjdSxpbrfY2g2L4frzjJvdl84Kd9ORYjDEAyFnEA7dD556OptgLQQ2e2iVNq8NZLYTzLp5YpOdO1doK+ttrltggTCy5SrKeLoCPPbOgGsdxJxyz5KKcZnSLj16yE5HvJQn0CNpRdENvRUXe6tBP78O39oJ8BTHp9oIjd6XWXAsp2CvK45Ol8wFXGF710w9lwCGNbmNxNYhtIkdqfsEcwR5JwIDAQAB",
        ),
        (
            "ANDROID_NEW_2",
            1_562_291_298_945_373_506,
            "MIIBCgKCAQEAvfLHfYH2r9R70w8prHblWt/nDkh+XkgpflqQVcnAfSuTtO05lNPspQmL8Y2XjVT4t8cT6xAkdgfmmvnvRPOOKPi0OfJXoRVylFzAQG/j83u5K3kRLbae7fLccVhKZhY46lvsueI1hQdLgNV9n1cQ3TDS2pQOCtovG4eDl9wacrXOJTG2990VjgnIKNA0UMoP+KF03qzryqIt3oTvZq03DyWdGK+AZjgBLaDKSnC6qD2cFY81UryRWOab8zKkWAnhw2kFpcqhI0jdV5QaSCExvnsjVaX0Y1N0870931/5Jb9ICe4nweZ9kSDF/gip3kWLG0o8XQpChDfyvsqB9OLV/wIDAQAB",
        ),
        (
            "ANDROID_NEW_3",
            -5_859_577_972_006_586_033,
            "MIIBCgKCAQEAs/ditzm+mPND6xkhzwFIz6J/968CtkcSE/7Z2qAJiXbmZ3UDJPGrzqTDHkO30R8VeRM/Kz2f4nR05GIFiITl4bEjvpy7xqRDspJcCFIOcyXm8abVDhF+th6knSU0yLtNKuQVP6voMrnt9MV1X92LGZQLgdHZbPQz0Z5qIpaKhdyA8DEvWWvSUwwc+yi1/gGaybwlzZwqXYoPOhwMebzKUk0xW14htcJrRrq+PXXQbRzTMynseCoPIoke0dtCodbA3qQxQovE16q9zz4Otv2k4j63cz53J+mhkVWAeWxVGI0lltJmWtEYK6er8VqqWot3nqmWMXogrgRLggv/NbbooQIDAQAB",
        ),
        (
            "ANDROID_NEW_4",
            6_491_968_696_586_960_280,
            "MIIBCgKCAQEAvmpxVY7ld/8DAjz6F6q05shjg8/4p6047bn6/m8yPy1RBsvIyvuDuGnP/RzPEhzXQ9UJ5Ynmh2XJZgHoE9xbnfxL5BXHplJhMtADXKM9bWB11PU1Eioc3+AXBB8QiNFBn2XI5UkO5hPhbb9mJpjA9Uhw8EdfqJP8QetVsI/xrCEbwEXe0xvifRLJbY08/Gp66KpQvy7g8w7VB8wlgePexW3pT13Ap6vuC+mQuJPyiHvSxjEKHgqePji9NP3tJUFQjcECqcm0yV7/2d0t/pbCm+ZH1sadZspQCEPPrtbkQBlvHb4OLiIWPGHKSMeRFvp3IWcmdJqXahxLCUS1Eh6MAQIDAQAB",
        ),
        (
            "ANDROID_OLD_1",
            -4_344_800_451_088_585_951,
            "MIIBCgKCAQEAwVACPi9w23mF3tBkdZz+zwrzKOaaQdr01vAbU4E1pvkfj4sqDsm6lyDONS789sVoD/xCS9Y0hkkC3gtL1tSfTlgCMOOul9lcixlEKzwKENj1Yz/s7daSan9tqw3bfUV/nqgbhGX81v/+7RFAEd+RwFnK7a+XYl9sluzHRyVVaTTveB2GazTwEfzk2DWgkBluml8OREmvfraX3bkHZJTKX4EQSjBbbdJ2ZXIsRrYOXfaA+xayEGB+8hdlLmAjbCVfaigxX0CDqWeR1yFL9kwd9P0NsZRPsmoqVwMbMu7mStFai6aIhc3nSlv8kg9qv1m6XHVQY3PnEw+QQtqSIXklHwIDAQAB",
        ),
        (
            "ANDROID_OLD_2",
            -7_306_692_244_673_891_685,
            "MIIBCgKCAQEAxq7aeLAqJR20tkQQMfRn+ocfrtMlJsQ2Uksfs7Xcoo77jAid0bRtksiVmT2HEIJUlRxfABoPBV8wY9zRTUMaMA654pUX41mhyVN+XoerGxFvrs9dF1RuvCHbI02dM2ppPvyytvvMoefRoL5BTcpAihFgm5xCaakgsJ/tH5oVl74CdhQw8J5LxI/K++KJBUyZ26Uba1632cOiq05JBUW0Z2vWIOk4BLysk7+U9z+SxynKiZR3/xdiXvFKk01R3BHV+GUKM2RYazpS/P8v7eyKhAbKxOdRcFpHLlVwfjyM1VlDQrEZxsMpNTLYXb6Sce1Uov0YtNx5wEowlREH1WOTlwIDAQAB",
        ),
        (
            "ANDROID_OLD_3",
            -5_738_946_642_031_285_640,
            "MIIBCgKCAQEAsQZnSWVZNfClk29RcDTJQ76n8zZaiTGuUsi8sUhW8AS4PSbPKDm+DyJgdHDWdIF3HBzl7DHeFrILuqTs0vfS7Pa2NW8nUBwiaYQmPtwEa4n7bTmBVGsB1700/tz8wQWOLUlL2nMv+BPlDhxq4kmJCyJfgrIrHlX8sGPcPA4Y6Rwo0MSqYn3sg1Pu5gOKlaT9HKmE6wn5Sut6IiBjWozrRQ6n5h2RXNtO7O2qCDqjgB2vBxhV7B+zhRbLbCmW0tYMDsvPpX5M8fsO05svN+lKtCAuz1leFns8piZpptpSCFn7bWxiA9/fx5x17D7pfah3Sy2pA+NDXyzSlGcKdaUmwQIDAQAB",
        ),
        (
            "ANDROID_OLD_4",
            8_205_599_988_028_290_019,
            "MIIBCgKCAQEAwqjFW0pi4reKGbkc9pK83Eunwj/k0G8ZTioMMPbZmW99GivMibwaxDM9RDWabEMyUtGoQC2ZcDeLWRK3W8jMP6dnEKAlvLkDLfC4fXYHzFO5KHEqF06iqAqBdmI1iBGdQv/OQCBcbXIWCGDY2AsiqLhlGQfPOI7/vvKc188rTriocgUtoTUc/n/sIUzkgwTqRyvWYynWARWzQg0I9olLBBC2q5RQJJlnYXZwyTL3y9tdb7zOHkksWV9IMQmZmyZh/N7sMbGWQpt4NMchGpPGeJ2e5gHBjDnlIf2p1yZOYeUYrdbwcS0tUiggS4UeE8TzIuXFQxw7fzEIlmhIaq3FnwIDAQAB",
        ),
    ];

    #[test]
    fn builtin_fingerprints_match_spec_and_pems() {
        for (i, (name, fp, b64)) in PEMS.iter().enumerate() {
            let der = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            let parsed = RsaPublicKey::from_pkcs1_der(&der).unwrap();
            let builtin = BUILTIN_KEYS[i];
            assert_eq!(parsed.fingerprint(), *fp, "{name}");
            assert_eq!(builtin.fingerprint(), *fp, "{name}");
            assert_eq!(
                compute_fingerprint(&builtin.modulus(), builtin.exponent()).unwrap(),
                *fp,
                "{name}"
            );
            assert_eq!(parsed, builtin, "{name}");
            assert_eq!(builtin.exponent(), 65537);
        }
        assert_eq!(PRODUCTION_KEY.fingerprint(), -3_414_540_481_677_951_611);
        assert_eq!(
            TEST_KEY.fingerprint().cast_unsigned(),
            0xb258_98df_208d_2603
        );
    }

    #[test]
    fn find_key_uses_server_order() {
        let fps = [0x1234, TEST_KEY.fingerprint(), PRODUCTION_KEY.fingerprint()];
        assert_eq!(find_key(&fps), Some(&TEST_KEY));
        assert_eq!(find_key(&[0x1234]), None);
        // Fingerprints advertised by the test DC in the recorded handshake.
        let advertised = [
            0xb258_98df_208d_2603_u64.cast_signed(),
            0x9692_106d_a14b_9f02_u64.cast_signed(),
            0xc3b4_2b02_6ce8_6b21_u64.cast_signed(),
        ];
        assert_eq!(find_key(&advertised), Some(&TEST_KEY));
    }

    #[test]
    fn rsa_pad_vector() {
        // n of the vector is the test-DC key.
        let data = unhex(
            "955ff5a9081a8e635f5743de9b00000004453dc27100000004622f1fcb000000f7a81627bbf511fa4afef71e94a0937474586c1add9198dda81a5df8393871c8293623c5fb968894af1be7dfe9c7be813f9307789242fd0cb0c16a5cb39a8d3e",
        );
        let random = unhex(
            "12270000635593b03fee033d0672f9afddf9124de9e77df6251806cba93482e4c9e6e06e7d44e4c4baae821aff91af44789689faaee9bdfc7b2df8c08709afe57396c4638ceaa0dc30114f82447e81d3b53edc423b32660c43a5b8ad057b64500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000007dada0920c4973913229e0f881aec7b9db0c392d34f52fb0995ea493ecb4c09daaf68fe9554ec7a59c03e4035952b220b47a8d06aad71134110d8c44948901f8",
        );
        let out = rsa_pad_encrypt(&data, &TEST_KEY, &random).unwrap();
        assert_eq!(
            hex::encode(out),
            "c6d211349fc10cda6983276250b09f4be9b39f533b5d314b732b51a6dd72234dab4224209992c894e0e4c9f30249f1dbbd1630a27b98f2f92a53c00baabbd46f380bd35f417e5ec2edb43f7644b5c81af011d736eb369265e848b553ae5e6350dd5695efc72bde0e35f3c3fc827b91eb97cf1efdbff12269b9c33f81645adebc89ed167edc19d285237a754bf629aa358ed08498863b2aec8b7139001627bbe8bdef239474a5a43e664d278f39e72d694a206d7b838fd40868a71c4bfbffa38b7679faa502b7795cbe5ae1bd05ca7eb01ff5b05107265fd39bd5b4e19d392b735a3b0b5b21473062981bff86ff9084a7b594775e3127c05fd454e19f794a4ab4"
        );
    }

    #[test]
    fn rsa_pad_errors() {
        let random = vec![0x42; 192 + 32];
        assert_eq!(
            rsa_pad_encrypt(&[0; 145], &TEST_KEY, &random),
            Err(CryptoError::RsaDataTooLong { len: 145 })
        );
        assert_eq!(
            rsa_pad_encrypt(&[0; 96], &TEST_KEY, &random[..192]),
            Err(CryptoError::RsaPadEntropyExhausted)
        );
        assert!(rsa_pad_attempt(&[0; 96], &TEST_KEY, &[0; 95], &[0; 32]).is_err());
        // A temp_key making key_aes_encrypted >= n is reported as a retry, not an error.
        let mut saw_retry = false;
        let mut saw_ok = false;
        for i in 0..64u8 {
            match rsa_pad_attempt(&[1; 96], &TEST_KEY, &[0; 96], &[i; 32]).unwrap() {
                None => saw_retry = true,
                Some(_) => saw_ok = true,
            }
        }
        assert!(saw_retry && saw_ok);
    }

    #[test]
    fn raw_rsa_bounds() {
        assert!(TEST_KEY.encrypt_raw(&TEST_KEY.modulus()).is_err());
        assert!(TEST_KEY.encrypt_raw(&[0xff; 256]).is_err());
        let mut one = [0u8; 256];
        one[255] = 1;
        assert_eq!(TEST_KEY.encrypt_raw(&one).unwrap(), one);
    }

    #[test]
    fn der_rejects_garbage() {
        for der in [
            &[][..],
            &[0x30],
            &[0x30, 0x03, 0x02, 0x01],
            &[0x31, 0x00],
            &[0x30, 0x84, 0, 0, 0, 1, 0],
        ] {
            assert!(RsaPublicKey::from_pkcs1_der(der).is_err(), "{der:?}");
        }
        // Valid DER, but a tiny modulus.
        assert!(
            RsaPublicKey::from_pkcs1_der(&[0x30, 0x06, 0x02, 0x01, 0x0f, 0x02, 0x01, 0x03])
                .is_err()
        );
        assert!(RsaPublicKey::from_n_e(&TEST_KEY.modulus(), 1).is_err());
        let mut even = TEST_KEY.modulus();
        even[255] &= 0xfe;
        assert!(RsaPublicKey::from_n_e(&even, 65537).is_err());
        assert!(format!("{TEST_KEY:?}").contains("b25898df208d2603"));
    }
}
