//! Session string codec.
//!
//! Format:
//!
//! ```text
//! string  = '1' || urlsafe_base64(payload)            (padded with '=')
//! payload = u8 dc_id || ip (4 or 16 bytes) || u16 BE port || 256-byte auth key
//! ```
//!
//! A 263-byte payload carries an IPv4 address, a 275-byte payload an IPv6 address. Encoding
//! always produces the canonical padded URL-safe form. Decoding is lenient: surrounding
//! whitespace, missing padding and the standard base64 alphabet are all tolerated, and the
//! address family is chosen from the decoded length rather than the encoded length.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use tg_crypto::AuthKey;
use zeroize::{Zeroize, Zeroizing};

use crate::error::StringSessionError;
use crate::peer::decode_lenient_base64;

/// The only supported version prefix.
pub(crate) const VERSION: char = '1';

const KEY_LEN: usize = 256;
const IPV4_PAYLOAD: usize = 1 + 4 + 2 + KEY_LEN;
const IPV6_PAYLOAD: usize = 1 + 16 + 2 + KEY_LEN;

/// The contents of a session string: one DC address and its auth key.
///
/// The takeout id, update state and entity cache are not part of the format.
#[derive(Clone, Debug)]
pub struct StringSession {
    /// Data center id.
    pub dc_id: u8,
    /// Server address.
    pub addr: IpAddr,
    /// Server port.
    pub port: u16,
    /// Authorization key; `None` if the string carried an all-zero key (not logged in).
    pub auth_key: Option<AuthKey>,
}

impl StringSession {
    /// Decodes a session string.
    ///
    /// # Errors
    /// [`StringSessionError`] if the string is empty, has a wrong version prefix, is not
    /// base64, or decodes to a payload of the wrong length.
    pub fn decode(input: &str) -> Result<Self, StringSessionError> {
        let trimmed = input.trim();
        let mut chars = trimmed.chars();
        match chars.next() {
            None => return Err(StringSessionError::Empty),
            Some(VERSION) => {}
            Some(_) => return Err(StringSessionError::BadVersion),
        }
        let raw = Zeroizing::new(
            decode_lenient_base64(chars.as_str()).ok_or(StringSessionError::Base64)?,
        );
        Self::from_payload(&raw)
    }

    fn from_payload(raw: &[u8]) -> Result<Self, StringSessionError> {
        let ip_len = match raw.len() {
            IPV4_PAYLOAD => 4,
            IPV6_PAYLOAD => 16,
            other => return Err(StringSessionError::BadLength(other)),
        };
        let bad = || StringSessionError::BadLength(raw.len());
        let (&dc_id, rest) = raw.split_first().ok_or_else(bad)?;
        let (ip, rest) = rest.split_at_checked(ip_len).ok_or_else(bad)?;
        let (port_bytes, key_bytes) = rest.split_at_checked(2).ok_or_else(bad)?;
        let addr = if let Ok(v4) = <[u8; 4]>::try_from(ip) {
            IpAddr::V4(Ipv4Addr::from(v4))
        } else {
            let v6 = <[u8; 16]>::try_from(ip).map_err(|_| bad())?;
            IpAddr::V6(Ipv6Addr::from(v6))
        };
        let port = u16::from_be_bytes(port_bytes.try_into().map_err(|_| bad())?);
        let auth_key = if key_bytes.iter().any(|&b| b != 0) {
            Some(AuthKey::from_slice(key_bytes).map_err(|_| bad())?)
        } else {
            None
        };
        Ok(Self {
            dc_id,
            addr,
            port,
            auth_key,
        })
    }

    /// Encodes the session as a version `1` string.
    ///
    /// Returns an empty string when there is no auth key.
    #[must_use]
    pub fn encode(&self) -> Zeroizing<String> {
        let Some(key) = &self.auth_key else {
            return Zeroizing::new(String::new());
        };
        let mut payload = Vec::with_capacity(IPV6_PAYLOAD);
        payload.push(self.dc_id);
        match self.addr {
            IpAddr::V4(v4) => payload.extend_from_slice(&v4.octets()),
            IpAddr::V6(v6) => payload.extend_from_slice(&v6.octets()),
        }
        payload.extend_from_slice(&self.port.to_be_bytes());
        payload.extend_from_slice(key.as_bytes());
        let mut out = String::with_capacity(400);
        out.push(VERSION);
        URL_SAFE.encode_string(&payload, &mut out);
        payload.zeroize();
        Zeroizing::new(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counting_key() -> AuthKey {
        let mut key = [0_u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::try_from(i).unwrap();
        }
        AuthKey::from_bytes(key)
    }

    const SPEC_V4: &str = "1ApWapzMBuwABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj9AQUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVpbXF1eX2BhYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ent8fX5_gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp-goaKjpKWmp6ipqqusra6vsLGys7S1tre4ubq7vL2-v8DBwsPExcbHyMnKy8zNzs_Q0dLT1NXW19jZ2tvc3d7f4OHi4-Tl5ufo6err7O3u7_Dx8vP09fb3-Pn6-_z9_v8=";
    const SPEC_V6: &str = "1AiABBnwE6PACAAAAAAAAAAoBuwABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj9AQUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVpbXF1eX2BhYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ent8fX5_gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp-goaKjpKWmp6ipqqusra6vsLGys7S1tre4ubq7vL2-v8DBwsPExcbHyMnKy8zNzs_Q0dLT1NXW19jZ2tvc3d7f4OHi4-Tl5ufo6err7O3u7_Dx8vP09fb3-Pn6-_z9_v8=";

    #[test]
    fn spec_vectors() {
        let v4 = StringSession {
            dc_id: 2,
            addr: "149.154.167.51".parse().unwrap(),
            port: 443,
            auth_key: Some(counting_key()),
        };
        assert_eq!(v4.encode().as_str(), SPEC_V4);
        assert_eq!(SPEC_V4.len(), 353);
        let v6 = StringSession {
            addr: "2001:67c:4e8:f002::a".parse().unwrap(),
            ..v4.clone()
        };
        assert_eq!(v6.encode().as_str(), SPEC_V6);
        assert_eq!(SPEC_V6.len(), 369);

        let decoded = StringSession::decode(SPEC_V4).unwrap();
        assert_eq!(decoded.dc_id, 2);
        assert_eq!(decoded.port, 443);
        assert_eq!(decoded.addr, v4.addr);
        let key = decoded.auth_key.unwrap();
        assert_eq!(key.as_bytes(), counting_key().as_bytes());
        assert_eq!(u64::from_le_bytes(key.key_id()), 0xc8df_57a4_6e58_d132);
    }

    #[test]
    fn lenient_input() {
        let unpadded = SPEC_V4.trim_end_matches('=');
        let standard: String = SPEC_V4
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '/',
                c => c,
            })
            .collect();
        let spaced = format!("  {SPEC_V4}\n");
        for input in [unpadded, standard.as_str(), spaced.as_str()] {
            let s = StringSession::decode(input).unwrap();
            assert_eq!(s.encode().as_str(), SPEC_V4);
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(
            StringSession::decode("").unwrap_err(),
            StringSessionError::Empty
        );
        assert_eq!(
            StringSession::decode(&SPEC_V4.replacen('1', "2", 1)).unwrap_err(),
            StringSessionError::BadVersion
        );
        assert_eq!(
            StringSession::decode("1AAAA").unwrap_err(),
            StringSessionError::BadLength(3)
        );
        assert!(StringSession::decode("1A").is_err());
    }

    #[test]
    fn no_key_encodes_empty() {
        let s = StringSession {
            dc_id: 2,
            addr: "149.154.167.51".parse().unwrap(),
            port: 443,
            auth_key: None,
        };
        assert_eq!(s.encode().as_str(), "");
    }
}
