//! MTProxy secrets.
//!
//! Secrets come in three shapes, each written as hex or as base64 (standard or URL-safe alphabet,
//! padding optional):
//!
//! * 16 bytes: a plain secret.
//! * `dd` + 16 bytes: "secure" mode, the padded intermediate codec is mandatory.
//! * `ee` + 16 bytes + domain: fake-TLS mode, traffic is disguised as TLS to `domain`.
//!
//! [`MtProxySecret::parse`] is the strict parser and also accepts base64 `dd`/`ee` secrets,
//! URL-safe base64 and uppercase prefixes. [`normalize_secret_compat`] is the lenient
//! normalisation that keeps only the first 16 decoded bytes; tests compare the two.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use zeroize::Zeroize;

use crate::codec::TransportKind;
use crate::error::SecretError;

/// Longest domain accepted in a fake-TLS secret (the DNS limit).
pub const MAX_DOMAIN_LEN: usize = 253;

/// A parsed MTProxy secret.
#[derive(Clone, PartialEq, Eq)]
pub enum MtProxySecret {
    /// 16-byte secret without a mode prefix.
    Simple([u8; 16]),
    /// `dd`-prefixed secret: padded intermediate only.
    Secure([u8; 16]),
    /// `ee`-prefixed secret: fake-TLS with the given SNI domain.
    FakeTls {
        /// The 16-byte key.
        key: [u8; 16],
        /// Domain sent in the client hello SNI extension.
        domain: String,
    },
}

impl MtProxySecret {
    /// Parses a secret given as hex or base64.
    ///
    /// # Errors
    /// [`SecretError`] if the string is not a valid encoding of a known secret format.
    pub fn parse(input: &str) -> Result<Self, SecretError> {
        let s = input.trim();
        if s.is_empty() {
            return Err(SecretError::Empty);
        }
        let first_error = match decode_any(s).ok_or(SecretError::Encoding) {
            Ok(mut bytes) => {
                let parsed = Self::from_bytes(&bytes);
                bytes.zeroize();
                match parsed {
                    Ok(secret) => return Ok(secret),
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        // A textual `dd`/`ee` prefix in front of a base64 body.
        let prefix = s.get(..2).map(str::to_ascii_lowercase);
        let body = s.get(2..).unwrap_or_default();
        let mode = match prefix.as_deref() {
            Some("dd") => 0xdd,
            Some("ee") => 0xee,
            _ => return Err(first_error),
        };
        let Some(mut decoded) = decode_base64(body) else {
            return Err(first_error);
        };
        let mut bytes = Vec::with_capacity(decoded.len().saturating_add(1));
        bytes.push(mode);
        bytes.extend_from_slice(&decoded);
        decoded.zeroize();
        let parsed = Self::from_bytes(&bytes).map_err(|_| first_error);
        bytes.zeroize();
        parsed
    }

    /// Interprets already decoded secret bytes.
    ///
    /// # Errors
    /// [`SecretError::Format`] for unknown lengths or prefixes, [`SecretError::Domain`] for a
    /// fake-TLS secret with an unusable domain.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SecretError> {
        let format_err = || SecretError::Format {
            len: bytes.len(),
            first: bytes.first().copied().unwrap_or_default(),
        };
        if let Ok(key) = <[u8; 16]>::try_from(bytes) {
            return Ok(Self::Simple(key));
        }
        let (&mode, rest) = bytes.split_first().ok_or_else(format_err)?;
        match mode {
            0xdd => <[u8; 16]>::try_from(rest)
                .map(Self::Secure)
                .map_err(|_| format_err()),
            0xee => {
                let key: [u8; 16] = rest
                    .get(..16)
                    .and_then(|k| k.try_into().ok())
                    .ok_or_else(format_err)?;
                let domain = rest.get(16..).unwrap_or_default();
                if !is_valid_domain(domain) {
                    return Err(SecretError::Domain);
                }
                let domain = String::from_utf8(domain.to_vec()).map_err(|_| SecretError::Domain)?;
                Ok(Self::FakeTls { key, domain })
            }
            _ => Err(format_err()),
        }
    }

    /// The 16-byte key used for the obfuscation and fake-TLS HMACs.
    #[must_use]
    pub fn key(&self) -> &[u8; 16] {
        match self {
            Self::Simple(k) | Self::Secure(k) | Self::FakeTls { key: k, .. } => k,
        }
    }

    /// The fake-TLS domain, if this is an `ee` secret.
    #[must_use]
    pub fn fake_tls_domain(&self) -> Option<&str> {
        match self {
            Self::FakeTls { domain, .. } => Some(domain),
            _ => None,
        }
    }

    /// Picks the codec for this secret given what the caller asked for.
    ///
    /// `dd` and `ee` secrets require padded intermediate. A plain secret works with any codec
    /// that can be obfuscated, so the request is kept unless it is the full transport, which is
    /// replaced by padded intermediate.
    #[must_use]
    pub fn transport_for(&self, requested: TransportKind) -> TransportKind {
        match (self, requested) {
            (Self::Simple(_), TransportKind::Abridged | TransportKind::Intermediate) => requested,
            _ => TransportKind::PaddedIntermediate,
        }
    }
}

impl core::fmt::Debug for MtProxySecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Simple(_) => f.write_str("Simple(***)"),
            Self::Secure(_) => f.write_str("Secure(***)"),
            Self::FakeTls { domain, .. } => f
                .debug_struct("FakeTls")
                .field("key", &"***")
                .field("domain", domain)
                .finish(),
        }
    }
}

impl Drop for MtProxySecret {
    fn drop(&mut self) {
        match self {
            Self::Simple(k) | Self::Secure(k) | Self::FakeTls { key: k, .. } => k.zeroize(),
        }
    }
}

/// Lenient secret normalisation, kept for compatibility checks.
///
/// Strips a case-sensitive textual `ee`/`dd` prefix, decodes hex (falling back to lenient
/// standard base64 that silently drops characters outside the alphabet) and keeps at most the
/// first 16 bytes. The result is only usable as a key if it is exactly 16 bytes long.
///
/// # Errors
/// [`SecretError::Encoding`] if the base64 body is not correctly padded after filtering.
pub fn normalize_secret_compat(secret: &str) -> Result<Vec<u8>, SecretError> {
    let s = match secret.get(..2) {
        Some("ee" | "dd") => secret.get(2..).unwrap_or_default(),
        _ => secret,
    };
    let mut bytes = if let Some(b) = hex_pairs(s) {
        b
    } else {
        // `b64decode(s + '=' * pad)` without validation: non-alphabet characters are
        // discarded, then the remaining data must be correctly padded.
        let filtered: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'))
            .collect();
        if filtered.len() % 4 == 1 {
            return Err(SecretError::Encoding);
        }
        let engine = GeneralPurpose::new(
            &alphabet::STANDARD,
            GeneralPurposeConfig::new()
                .with_decode_padding_mode(DecodePaddingMode::Indifferent)
                .with_decode_allow_trailing_bits(true),
        );
        engine.decode(filtered).map_err(|_| SecretError::Encoding)?
    };
    bytes.truncate(16);
    Ok(bytes)
}

/// `bytes.fromhex`: pairs of hex digits, ASCII whitespace allowed between pairs.
fn hex_pairs(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut chars = s.chars().filter(|c| !c.is_ascii_whitespace());
    loop {
        let Some(hi) = chars.next() else {
            return Some(out);
        };
        let lo = chars.next()?;
        out.push(hex_pair(hi, lo)?);
    }
}

fn hex_pair(hi: char, lo: char) -> Option<u8> {
    let hi = u8::try_from(hi.to_digit(16)?).ok()?;
    let lo = u8::try_from(lo.to_digit(16)?).ok()?;
    Some((hi << 4) | lo)
}

/// Hex if every character is a hex digit and the length is even, otherwise base64.
fn decode_any(s: &str) -> Option<Vec<u8>> {
    if s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(s.len() / 2);
        let mut it = s.chars();
        while let (Some(hi), Some(lo)) = (it.next(), it.next()) {
            out.push(hex_pair(hi, lo)?);
        }
        return Some(out);
    }
    decode_base64(s)
}

/// Standard or URL-safe base64, padding optional.
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let normalized: String = s
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let engine = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::RequireNone),
    );
    engine.decode(normalized).ok()
}

fn is_valid_domain(domain: &[u8]) -> bool {
    !domain.is_empty() && domain.len() <= MAX_DOMAIN_LEN && domain.iter().all(u8::is_ascii_graphic)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

    fn fake_tls(domain: &str) -> MtProxySecret {
        MtProxySecret::FakeTls {
            key: KEY,
            domain: domain.to_owned(),
        }
    }

    #[test]
    fn parse_hex_forms() {
        let ok = [
            (
                "000102030405060708090a0b0c0d0e0f",
                MtProxySecret::Simple(KEY),
            ),
            (
                "000102030405060708090A0B0C0D0E0F",
                MtProxySecret::Simple(KEY),
            ),
            (
                "  000102030405060708090a0b0c0d0e0f\n",
                MtProxySecret::Simple(KEY),
            ),
            (
                "dd000102030405060708090a0b0c0d0e0f",
                MtProxySecret::Secure(KEY),
            ),
            (
                "DD000102030405060708090a0b0c0d0e0f",
                MtProxySecret::Secure(KEY),
            ),
            (
                "ee000102030405060708090a0b0c0d0e0f6578616d706c652e636f6d",
                fake_tls("example.com"),
            ),
            (
                "EE000102030405060708090A0B0C0D0E0F6578616D706C652E636F6D",
                fake_tls("example.com"),
            ),
        ];
        for (s, want) in ok {
            assert_eq!(MtProxySecret::parse(s).unwrap(), want, "{s}");
        }
    }

    #[test]
    fn parse_base64_forms() {
        let ok = [
            ("AAECAwQFBgcICQoLDA0ODw", MtProxySecret::Simple(KEY)),
            ("AAECAwQFBgcICQoLDA0ODw==", MtProxySecret::Simple(KEY)),
            ("3QABAgMEBQYHCAkKCwwNDg8", MtProxySecret::Secure(KEY)),
            ("3QABAgMEBQYHCAkKCwwNDg8=", MtProxySecret::Secure(KEY)),
            (
                "7gABAgMEBQYHCAkKCwwNDg9leGFtcGxlLmNvbQ",
                fake_tls("example.com"),
            ),
            (
                "7gABAgMEBQYHCAkKCwwNDg9leGFtcGxlLmNvbQ==",
                fake_tls("example.com"),
            ),
            // Textual prefix in front of a base64 body.
            ("ddAAECAwQFBgcICQoLDA0ODw", MtProxySecret::Secure(KEY)),
        ];
        for (s, want) in ok {
            assert_eq!(MtProxySecret::parse(s).unwrap(), want, "{s}");
        }
        // URL-safe and standard alphabets decode to the same bytes.
        let key: [u8; 16] = [
            0xfb, 0xff, 0xbf, 0xfb, 0xff, 0xbf, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe,
        ];
        assert_eq!(
            MtProxySecret::parse("-_-_-_-_AAAAAAAAAAAA_g").unwrap(),
            MtProxySecret::Simple(key)
        );
        assert_eq!(
            MtProxySecret::parse("+/+/+/+/AAAAAAAAAAAA/g==").unwrap(),
            MtProxySecret::Simple(key)
        );
    }

    #[test]
    fn parse_rejects_garbage() {
        assert_eq!(MtProxySecret::parse("").unwrap_err(), SecretError::Empty);
        assert_eq!(MtProxySecret::parse("   ").unwrap_err(), SecretError::Empty);
        assert_eq!(
            MtProxySecret::parse("not a secret!").unwrap_err(),
            SecretError::Encoding
        );
        // 8 bytes: too short for a key.
        assert!(matches!(
            MtProxySecret::parse("ee0123456789abcdef").unwrap_err(),
            SecretError::Format { .. }
        ));
        // 15 and 17 bytes without a valid prefix.
        assert!(MtProxySecret::parse("000102030405060708090a0b0c0d0e").is_err());
        assert!(MtProxySecret::parse("aa000102030405060708090a0b0c0d0e0f").is_err());
        // dd with the wrong length.
        assert!(MtProxySecret::parse("dd000102030405060708090a0b0c0d0e0f00").is_err());
        // ee without a domain, or with a non-printable one.
        assert_eq!(
            MtProxySecret::parse("ee000102030405060708090a0b0c0d0e0f").unwrap_err(),
            SecretError::Domain
        );
        assert_eq!(
            MtProxySecret::parse("ee000102030405060708090a0b0c0d0e0f0a").unwrap_err(),
            SecretError::Domain
        );
        // Odd number of hex digits falls through to base64 and fails there.
        assert!(MtProxySecret::parse("000102030405060708090a0b0c0d0e0").is_err());
    }

    #[test]
    fn accessors_and_codec_choice() {
        let s = fake_tls("example.com");
        assert_eq!(s.key(), &KEY);
        assert_eq!(s.fake_tls_domain(), Some("example.com"));
        assert_eq!(
            s.transport_for(TransportKind::Abridged),
            TransportKind::PaddedIntermediate
        );
        let simple = MtProxySecret::Simple(KEY);
        assert_eq!(
            simple.transport_for(TransportKind::Abridged),
            TransportKind::Abridged
        );
        assert_eq!(
            simple.transport_for(TransportKind::Full),
            TransportKind::PaddedIntermediate
        );
        assert_eq!(
            MtProxySecret::Secure(KEY).transport_for(TransportKind::Intermediate),
            TransportKind::PaddedIntermediate
        );
        assert_eq!(format!("{simple:?}"), "Simple(***)");
        assert!(!format!("{s:?}").contains("00"));
    }

    #[test]
    fn lenient_normalize_vectors() {
        let cases = [
            (
                "000102030405060708090a0b0c0d0e0f",
                "000102030405060708090a0b0c0d0e0f",
            ),
            (
                "dd000102030405060708090a0b0c0d0e0f",
                "000102030405060708090a0b0c0d0e0f",
            ),
            (
                "ee000102030405060708090a0b0c0d0e0f6578616d706c652e636f6d",
                "000102030405060708090a0b0c0d0e0f",
            ),
            ("AAECAwQFBgcICQoLDA0ODw", "000102030405060708090a0b0c0d0e0f"),
            (
                "AAECAwQFBgcICQoLDA0ODw==",
                "000102030405060708090a0b0c0d0e0f",
            ),
            (
                "3QABAgMEBQYHCAkKCwwNDg8",
                "dd000102030405060708090a0b0c0d0e",
            ),
            (
                "7gABAgMEBQYHCAkKCwwNDg9leGFtcGxlLmNvbQ",
                "ee000102030405060708090a0b0c0d0e",
            ),
            ("ee0123456789abcdef", "0123456789abcdef"),
            (
                "DD000102030405060708090a0b0c0d0e0f",
                "dd000102030405060708090a0b0c0d0e",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(
                hex::encode(normalize_secret_compat(input).unwrap()),
                want,
                "{input}"
            );
        }
        // Wherever the lenient normalisation yields a usable 16-byte key from a well-formed
        // secret, the strict parser agrees on the key.
        for (input, want) in cases {
            if let Ok(parsed) = MtProxySecret::parse(input)
                && want.len() == 32
                && !want.starts_with("dd")
                && !want.starts_with("ee")
            {
                assert_eq!(hex::encode(parsed.key()), want, "{input}");
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(s in ".{0,80}") {
            let _ = MtProxySecret::parse(&s);
            let _ = normalize_secret_compat(&s);
        }

        #[test]
        fn hex_roundtrip(key in proptest::array::uniform16(0u8..), domain in "[a-z0-9.-]{1,40}") {
            let mut bytes = vec![0xee];
            bytes.extend_from_slice(&key);
            bytes.extend_from_slice(domain.as_bytes());
            let parsed = MtProxySecret::parse(&hex::encode(&bytes)).unwrap();
            proptest::prop_assert_eq!(parsed.key(), &key);
            proptest::prop_assert_eq!(parsed.fake_tls_domain(), Some(domain.as_str()));
        }
    }
}
