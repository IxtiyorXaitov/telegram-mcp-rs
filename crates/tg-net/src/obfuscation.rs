//! Obfuscated2 transport header and keys (used directly and by MTProxy).
//!
//! The client sends 64 bytes before any framing. Bytes 8..56 seed two AES-256-CTR streams (one
//! per direction, the second from the reversed bytes), the codec tag sits at 56..60 and an
//! optional DC id at 60..62. The header is encrypted with the outgoing stream, but only bytes
//! 56..64 of the encrypted copy replace the original, so the server can derive the same keys
//! from the clear part. The outgoing stream keeps running from keystream offset 64 for all
//! later traffic.
//!
//! With an MTProxy secret both keys become `SHA-256(key ‖ secret)`.

use tg_crypto::AesCtr;
use tg_crypto::hash::sha256;

use crate::error::ObfuscationError;

/// Size of the obfuscated2 header.
pub const HEADER_LEN: usize = 64;

/// First words the header must not start with, because servers (or middleboxes) would mistake
/// the stream for another protocol: HTTP verbs, a TLS handshake record, the plain intermediate
/// tags and Telegram's own `PVrG` marker, as listed in the protocol documentation.
const FORBIDDEN_FIRST_WORDS: [[u8; 4]; 8] = [
    *b"HEAD",
    *b"POST",
    *b"GET ",
    *b"OPTI",
    [0x16, 0x03, 0x01, 0x02],
    [0xdd, 0xdd, 0xdd, 0xdd],
    [0xee, 0xee, 0xee, 0xee],
    *b"PVrG",
];

/// How many forbidden candidates [`Obfuscator::generate`] tolerates before giving up. A working
/// random source hits a forbidden pattern with probability below 2^-7, so reaching this limit
/// means the source is broken.
const MAX_ATTEMPTS: u32 = 64;

/// Returns `true` if `random` cannot be used as an obfuscated2 header.
#[must_use]
pub fn is_forbidden(random: &[u8; HEADER_LEN]) -> bool {
    let [b0, b1, b2, b3, b4, b5, b6, b7, ..] = *random;
    b0 == 0xef || FORBIDDEN_FIRST_WORDS.contains(&[b0, b1, b2, b3]) || [b4, b5, b6, b7] == [0; 4]
}

/// Client side of an obfuscated2 stream: the header to send and both CTR streams.
#[derive(Debug)]
pub struct Obfuscator {
    /// Header to write before anything else. It is already in its final form.
    pub header: [u8; HEADER_LEN],
    /// Client-to-server stream, already advanced past the header.
    pub encryptor: AesCtr,
    /// Server-to-client stream.
    pub decryptor: AesCtr,
}

impl Obfuscator {
    /// Builds the header from 64 caller-supplied random bytes.
    ///
    /// `tag` is the codec's [`obfuscation_tag`](crate::TransportKind::obfuscation_tag). `dc_id`
    /// is written to bytes 60..62 when given (MTProxy needs it; see [`crate::dc::header_dc_id`]),
    /// otherwise those bytes stay random (direct obfuscated connections).
    ///
    /// # Errors
    /// [`ObfuscationError::ForbiddenRandom`] if `random` matches a forbidden pattern; the caller
    /// should draw new random bytes.
    pub fn from_random(
        random: &[u8; HEADER_LEN],
        tag: [u8; 4],
        dc_id: Option<i16>,
        secret: Option<&[u8; 16]>,
    ) -> Result<Self, ObfuscationError> {
        if is_forbidden(random) {
            return Err(ObfuscationError::ForbiddenRandom);
        }
        let mut header = *random;
        let (enc_key, enc_iv, dec_key, dec_iv) = derive_keys(&header, secret);
        let mut encryptor = AesCtr::new(&enc_key, &enc_iv);
        let decryptor = AesCtr::new(&dec_key, &dec_iv);

        if let Some(dst) = header.get_mut(56..60) {
            dst.copy_from_slice(&tag);
        }
        if let (Some(dc), Some(dst)) = (dc_id, header.get_mut(60..62)) {
            dst.copy_from_slice(&dc.to_le_bytes());
        }
        let mut encrypted = header;
        encryptor
            .apply_keystream(&mut encrypted)
            .map_err(|_| ObfuscationError::KeystreamExhausted)?;
        if let (Some(dst), Some(src)) = (header.get_mut(56..), encrypted.get(56..)) {
            dst.copy_from_slice(src);
        }
        Ok(Self {
            header,
            encryptor,
            decryptor,
        })
    }

    /// Draws random headers from `fill` until one is allowed.
    ///
    /// # Errors
    /// [`ObfuscationError::RandomSourceStuck`] if `fill` keeps producing forbidden headers.
    pub fn generate(
        fill: &mut dyn FnMut(&mut [u8]),
        tag: [u8; 4],
        dc_id: Option<i16>,
        secret: Option<&[u8; 16]>,
    ) -> Result<Self, ObfuscationError> {
        let mut random = [0u8; HEADER_LEN];
        for _ in 0..MAX_ATTEMPTS {
            fill(&mut random);
            match Self::from_random(&random, tag, dc_id, secret) {
                Err(ObfuscationError::ForbiddenRandom) => {}
                other => return other,
            }
        }
        Err(ObfuscationError::RandomSourceStuck(MAX_ATTEMPTS))
    }
}

/// What a server learns from a client header (see [`accept_header`]).
#[derive(Debug)]
pub struct AcceptedHeader {
    /// Codec tag from bytes 56..60.
    pub tag: [u8; 4],
    /// Signed DC id from bytes 60..62.
    pub dc_id: i16,
    /// Server-to-client stream (the counterpart of the client's decryptor).
    pub encryptor: AesCtr,
    /// Client-to-server stream, already advanced past the header.
    pub decryptor: AesCtr,
}

/// Server side of the handshake: derives the keys from a received header and decrypts the tag
/// and DC id. Used by local test servers and anything that terminates obfuscated2.
///
/// # Errors
/// [`ObfuscationError::KeystreamExhausted`] only in theory.
pub fn accept_header(
    header: &[u8; HEADER_LEN],
    secret: Option<&[u8; 16]>,
) -> Result<AcceptedHeader, ObfuscationError> {
    let (c2s_key, c2s_iv, s2c_key, s2c_iv) = derive_keys(header, secret);
    let mut decryptor = AesCtr::new(&c2s_key, &c2s_iv);
    let encryptor = AesCtr::new(&s2c_key, &s2c_iv);
    let mut plain = *header;
    decryptor
        .apply_keystream(&mut plain)
        .map_err(|_| ObfuscationError::KeystreamExhausted)?;
    let tag = crate::util::array4(&plain, 56).unwrap_or_default();
    let dc = match plain.get(60..62) {
        Some(&[lo, hi]) => i16::from_le_bytes([lo, hi]),
        _ => 0,
    };
    Ok(AcceptedHeader {
        tag,
        dc_id: dc,
        encryptor,
        decryptor,
    })
}

/// `(enc_key, enc_iv, dec_key, dec_iv)` for the client side.
fn derive_keys(
    header: &[u8; HEADER_LEN],
    secret: Option<&[u8; 16]>,
) -> ([u8; 32], [u8; 16], [u8; 32], [u8; 16]) {
    let mut enc_key = [0u8; 32];
    let mut enc_iv = [0u8; 16];
    let mut reversed = [0u8; 48];
    for ((dst, src), rev) in enc_key
        .iter_mut()
        .chain(enc_iv.iter_mut())
        .zip(header.iter().skip(8))
        .zip(reversed.iter_mut().rev())
    {
        *dst = *src;
        *rev = *src;
    }
    let mut dec_key = [0u8; 32];
    let mut dec_iv = [0u8; 16];
    for (dst, src) in dec_key.iter_mut().chain(dec_iv.iter_mut()).zip(reversed) {
        *dst = src;
    }
    if let Some(secret) = secret {
        enc_key = sha256(&[&enc_key, secret]);
        dec_key = sha256(&[&dec_key, secret]);
    }
    (enc_key, enc_iv, dec_key, dec_iv)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::*;
    use crate::TransportKind;

    fn rand64() -> [u8; 64] {
        core::array::from_fn(|i| u8::try_from(i + 1).unwrap())
    }

    fn keystream_after_header(c: &mut AesCtr) -> String {
        let mut z = [0u8; 16];
        c.apply_keystream(&mut z).unwrap();
        hex::encode(z)
    }

    // Expected headers for the fixed random bytes 01..40.
    const PREFIX: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
                          202122232425262728292a2b2c2d2e2f303132333435363738";

    #[test]
    fn obfuscated_header_vectors() {
        let cases = [
            (TransportKind::Abridged, "32bc9585cec54e3a"),
            (TransportKind::Intermediate, "33bd9484cec54e3a"),
            (TransportKind::PaddedIntermediate, "008ea7b7cec54e3a"),
        ];
        for (kind, tail) in cases {
            let mut o =
                Obfuscator::from_random(&rand64(), kind.obfuscation_tag().unwrap(), None, None)
                    .unwrap();
            assert_eq!(hex::encode(o.header), format!("{PREFIX}{tail}"), "{kind:?}");
            assert_eq!(
                keystream_after_header(&mut o.encryptor),
                "dd004d2a9d4aeedc3c99effa6b5679fa"
            );
            assert_eq!(
                keystream_after_header(&mut o.decryptor),
                "f88d187aea16c74f41860652b91da7ae"
            );
        }
    }

    #[test]
    fn mtproxy_header_vectors() {
        let secret: [u8; 16] = core::array::from_fn(|i| u8::try_from(i).unwrap());
        let cases = [
            (2, "800e374acb902755"),
            (-2, "800e374a376f2755"),
            (10002, "800e374adbb72755"),
            (-10004, "800e374a25482755"),
        ];
        for (dc, tail) in cases {
            let mut o =
                Obfuscator::from_random(&rand64(), [0xdd; 4], Some(dc), Some(&secret)).unwrap();
            assert_eq!(hex::encode(o.header), format!("{PREFIX}{tail}"), "dc {dc}");
            assert_eq!(
                keystream_after_header(&mut o.encryptor),
                "f4f2e1af44ff9576653bda4dace2b284"
            );
            assert_eq!(
                keystream_after_header(&mut o.decryptor),
                "6140686bf7c9ae77de7c68f3ade94e16"
            );
        }
    }

    #[test]
    fn mtproxy_second_vector() {
        let r: [u8; 64] = core::array::from_fn(|i| u8::try_from((i * 37 + 11) & 0xff).unwrap());
        let secret: [u8; 16] = core::array::from_fn(|i| u8::try_from(100 + i).unwrap());
        let o = Obfuscator::from_random(&r, [0xdd; 4], Some(4), Some(&secret)).unwrap();
        assert_eq!(
            hex::encode(o.header),
            "0b30557a9fc4e90e33587da2c7ec11365b80a5caef14395e83a8cdf2173c6186\
             abd0f51a3f6489aed3f81d42678cb1d6fb20456a8fb4d9fe2baa3559fb88115d"
        );
    }

    #[test]
    fn spec_vector_first_frame() {
        // m2_test_vectors.txt [obf2-abridged]: first frame after the header.
        let mut o = Obfuscator::from_random(&rand64(), [0xef; 4], None, None).unwrap();
        let mut frame = hex::decode("04000102030405060708090a0b0c0d0e0f").unwrap();
        o.encryptor.apply_keystream(&mut frame).unwrap();
        assert_eq!(hex::encode(frame), "d9004c289e4eebda3b91e6f0605a74f42c");

        // [mtproxy-dd secret=00..0f dc=2]
        let secret: [u8; 16] = core::array::from_fn(|i| u8::try_from(i).unwrap());
        let mut o = Obfuscator::from_random(&rand64(), [0xdd; 4], Some(2), Some(&secret)).unwrap();
        let mut frame = hex::decode("13000000000102030405060708090a0b0c0d0e0faabbcc").unwrap();
        o.encryptor.apply_keystream(&mut frame).unwrap();
        assert_eq!(
            hex::encode(frame),
            "e7f2e1af44fe9775613edc4aa4ebb88f7aa810042abffd"
        );
    }

    #[test]
    fn forbidden_patterns() {
        let base = rand64();
        let mut r = base;
        r[0] = 0xef;
        assert!(is_forbidden(&r));
        for word in FORBIDDEN_FIRST_WORDS {
            let mut r = base;
            r[..4].copy_from_slice(&word);
            assert!(is_forbidden(&r), "{word:02x?}");
            assert_eq!(
                Obfuscator::from_random(&r, [0xef; 4], None, None).unwrap_err(),
                ObfuscationError::ForbiddenRandom
            );
        }
        let mut r = base;
        r[4..8].fill(0);
        assert!(is_forbidden(&r));
        assert!(!is_forbidden(&base));
    }

    #[test]
    fn generate_skips_forbidden_candidates() {
        // First candidate starts with 0xef (the abridged tag), the second is usable.
        let mut calls = 0;
        let mut fill = |buf: &mut [u8]| {
            calls += 1;
            for (i, b) in buf.iter_mut().enumerate() {
                *b = u8::try_from(i + 1).unwrap();
            }
            if calls == 1 {
                buf[0] = 0xef;
            }
        };
        let o = Obfuscator::generate(&mut fill, [0xef; 4], None, None).unwrap();
        assert_eq!(hex::encode(o.header), format!("{PREFIX}32bc9585cec54e3a"));

        let mut zeros = |buf: &mut [u8]| buf.fill(0);
        assert_eq!(
            Obfuscator::generate(&mut zeros, [0xef; 4], None, None).unwrap_err(),
            ObfuscationError::RandomSourceStuck(MAX_ATTEMPTS)
        );
    }

    #[test]
    fn server_side_mirrors_client() {
        let secret = [7u8; 16];
        for secret in [None, Some(&secret)] {
            let mut client =
                Obfuscator::from_random(&rand64(), [0xdd; 4], Some(-10003), secret).unwrap();
            let mut server = accept_header(&client.header, secret).unwrap();
            assert_eq!(server.tag, [0xdd; 4]);
            assert_eq!(server.dc_id, -10003);

            let mut up = b"client to server".to_vec();
            client.encryptor.apply_keystream(&mut up).unwrap();
            server.decryptor.apply_keystream(&mut up).unwrap();
            assert_eq!(up, b"client to server");

            let mut down = b"server to client".to_vec();
            server.encryptor.apply_keystream(&mut down).unwrap();
            client.decryptor.apply_keystream(&mut down).unwrap();
            assert_eq!(down, b"server to client");
        }
    }

    proptest::proptest! {
        #[test]
        fn random_headers_roundtrip(r in proptest::array::uniform32(0u8..), s in proptest::array::uniform32(0u8..), dc in proptest::num::i16::ANY) {
            let mut random = [0u8; 64];
            random[..32].copy_from_slice(&r);
            random[32..].copy_from_slice(&s);
            match Obfuscator::from_random(&random, [0xee; 4], Some(dc), None) {
                Ok(client) => {
                    proptest::prop_assert!(!is_forbidden(&random));
                    proptest::prop_assert_eq!(&client.header[..56], &random[..56]);
                    let server = accept_header(&client.header, None).unwrap();
                    proptest::prop_assert_eq!(server.tag, [0xee; 4]);
                    proptest::prop_assert_eq!(server.dc_id, dc);
                }
                Err(e) => {
                    proptest::prop_assert_eq!(e, ObfuscationError::ForbiddenRandom);
                    proptest::prop_assert!(is_forbidden(&random));
                }
            }
        }
    }
}
