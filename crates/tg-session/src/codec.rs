//! Hand-written, versioned binary encoding of stored records.
//!
//! Every record starts with one version byte followed by fixed fields in little-endian order.
//! Strings and byte blobs carry a `u16` length prefix, optional values a one-byte presence
//! flag. A decoder must consume the record exactly; trailing bytes are an error. When a record
//! layout changes, the version byte is bumped and the decoder keeps reading old versions.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tg_crypto::AuthKey;
use zeroize::Zeroizing;

use crate::error::CodecError;
use crate::model::{
    DcAuth, DcOption, FutureSalt, LoginToken, PeerEntry, SelfUser, SentFile, SentFileKey,
    SentFileKind, UpdateState,
};
use crate::peer::PeerKind;

const V1: u8 = 1;

/// Appends fields to a record buffer.
pub(crate) struct Writer {
    buf: Zeroizing<Vec<u8>>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        let mut buf = Zeroizing::new(Vec::with_capacity(64));
        buf.push(V1);
        Self { buf }
    }

    pub(crate) fn finish(self) -> Zeroizing<Vec<u8>> {
        self.buf
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub(crate) fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn raw(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }

    pub(crate) fn bytes(&mut self, v: &[u8], what: &'static str) -> Result<(), CodecError> {
        let len = u16::try_from(v.len()).map_err(|_| CodecError::TooLong(what))?;
        self.u16(len);
        self.raw(v);
        Ok(())
    }

    pub(crate) fn str(&mut self, v: &str, what: &'static str) -> Result<(), CodecError> {
        self.bytes(v.as_bytes(), what)
    }

    pub(crate) fn opt_str(
        &mut self,
        v: Option<&str>,
        what: &'static str,
    ) -> Result<(), CodecError> {
        if let Some(s) = v {
            self.u8(1);
            self.str(s, what)
        } else {
            self.u8(0);
            Ok(())
        }
    }

    pub(crate) fn addr(&mut self, addr: IpAddr) {
        match addr {
            IpAddr::V4(v4) => {
                self.u8(4);
                self.raw(&v4.octets());
            }
            IpAddr::V6(v6) => {
                self.u8(6);
                self.raw(&v6.octets());
            }
        }
    }
}

/// Reads fields from a record, never panicking on malformed input.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Starts reading a record and returns its version byte.
    pub(crate) fn new(buf: &'a [u8]) -> Result<(Self, u8), CodecError> {
        let (&version, rest) = buf.split_first().ok_or(CodecError::Truncated)?;
        Ok((Self { buf: rest }, version))
    }

    /// Starts reading a record that must be version 1.
    pub(crate) fn v1(buf: &'a [u8]) -> Result<Self, CodecError> {
        let (reader, version) = Self::new(buf)?;
        if version == V1 {
            Ok(reader)
        } else {
            Err(CodecError::UnknownVersion(version))
        }
    }

    pub(crate) fn finish(self) -> Result<(), CodecError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(CodecError::Trailing(self.buf.len()))
        }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let (head, rest) = self.buf.split_at_checked(n).ok_or(CodecError::Truncated)?;
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        self.take(N)?.try_into().map_err(|_| CodecError::Truncated)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    pub(crate) fn bool(&mut self, what: &'static str) -> Result<bool, CodecError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            tag => Err(CodecError::InvalidTag { what, tag }),
        }
    }

    pub(crate) fn u16(&mut self) -> Result<u16, CodecError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(crate) fn i32(&mut self) -> Result<i32, CodecError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, CodecError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn i64(&mut self) -> Result<i64, CodecError> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], CodecError> {
        let len = self.u16()?;
        self.take(usize::from(len))
    }

    pub(crate) fn string(&mut self) -> Result<String, CodecError> {
        let raw = self.bytes()?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| CodecError::Utf8)
    }

    pub(crate) fn opt_string(&mut self, what: &'static str) -> Result<Option<String>, CodecError> {
        if self.bool(what)? {
            Ok(Some(self.string()?))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn addr(&mut self) -> Result<IpAddr, CodecError> {
        match self.u8()? {
            4 => Ok(IpAddr::V4(Ipv4Addr::from(self.array::<4>()?))),
            6 => Ok(IpAddr::V6(Ipv6Addr::from(self.array::<16>()?))),
            tag => Err(CodecError::InvalidTag {
                what: "address",
                tag,
            }),
        }
    }
}

/// Encodes a DC record. The result holds the auth key, so it is zeroized on drop.
pub(crate) fn encode_dc(dc: &DcAuth) -> Result<Zeroizing<Vec<u8>>, CodecError> {
    let mut w = Writer::new();
    w.i32(dc.dc_id);
    w.addr(dc.addr);
    w.u16(dc.port);
    match &dc.auth_key {
        Some(key) => {
            w.u8(1);
            w.raw(key.as_bytes());
        }
        None => w.u8(0),
    }
    w.i32(dc.time_offset);
    let count = u16::try_from(dc.salts.len()).map_err(|_| CodecError::TooLong("salts"))?;
    w.u16(count);
    for salt in &dc.salts {
        w.i32(salt.valid_since);
        w.i32(salt.valid_until);
        w.i64(salt.salt);
    }
    Ok(w.finish())
}

pub(crate) fn decode_dc(buf: &[u8]) -> Result<DcAuth, CodecError> {
    let mut r = Reader::v1(buf)?;
    let dc_id = r.i32()?;
    let addr = r.addr()?;
    let port = r.u16()?;
    let auth_key = if r.bool("auth key presence")? {
        let raw = r.take(256)?;
        Some(AuthKey::from_slice(raw).map_err(|_| CodecError::Truncated)?)
    } else {
        None
    };
    let time_offset = r.i32()?;
    let count = r.u16()?;
    let mut salts = Vec::with_capacity(usize::from(count.min(64)));
    for _ in 0..count {
        salts.push(FutureSalt {
            valid_since: r.i32()?,
            valid_until: r.i32()?,
            salt: r.i64()?,
        });
    }
    r.finish()?;
    Ok(DcAuth {
        dc_id,
        addr,
        port,
        auth_key,
        time_offset,
        salts,
    })
}

pub(crate) fn encode_dc_options(options: &[DcOption]) -> Result<Zeroizing<Vec<u8>>, CodecError> {
    let mut w = Writer::new();
    let count = u16::try_from(options.len()).map_err(|_| CodecError::TooLong("dc options"))?;
    w.u16(count);
    for opt in options {
        w.i32(opt.dc_id);
        w.addr(opt.addr);
        w.u16(opt.port);
        w.u32(opt.flags);
        match &opt.secret {
            Some(secret) => {
                w.u8(1);
                w.bytes(secret, "dc option secret")?;
            }
            None => w.u8(0),
        }
    }
    Ok(w.finish())
}

pub(crate) fn decode_dc_options(buf: &[u8]) -> Result<Vec<DcOption>, CodecError> {
    let mut r = Reader::v1(buf)?;
    let count = r.u16()?;
    let mut out = Vec::with_capacity(usize::from(count.min(256)));
    for _ in 0..count {
        let dc_id = r.i32()?;
        let addr = r.addr()?;
        let port = r.u16()?;
        let flags = r.u32()?;
        let secret = if r.bool("dc option secret presence")? {
            Some(r.bytes()?.to_vec())
        } else {
            None
        };
        out.push(DcOption {
            dc_id,
            addr,
            port,
            flags,
            secret,
        });
    }
    r.finish()?;
    Ok(out)
}

pub(crate) fn encode_i32(v: i32) -> Zeroizing<Vec<u8>> {
    let mut w = Writer::new();
    w.i32(v);
    w.finish()
}

pub(crate) fn decode_i32(buf: &[u8]) -> Result<i32, CodecError> {
    let mut r = Reader::v1(buf)?;
    let v = r.i32()?;
    r.finish()?;
    Ok(v)
}

pub(crate) fn encode_i64(v: i64) -> Zeroizing<Vec<u8>> {
    let mut w = Writer::new();
    w.i64(v);
    w.finish()
}

pub(crate) fn decode_i64(buf: &[u8]) -> Result<i64, CodecError> {
    let mut r = Reader::v1(buf)?;
    let v = r.i64()?;
    r.finish()?;
    Ok(v)
}

pub(crate) fn encode_self(user: SelfUser) -> Zeroizing<Vec<u8>> {
    let mut w = Writer::new();
    w.i64(user.id);
    w.bool(user.bot);
    w.finish()
}

pub(crate) fn decode_self(buf: &[u8]) -> Result<SelfUser, CodecError> {
    let mut r = Reader::v1(buf)?;
    let id = r.i64()?;
    let bot = r.bool("bot flag")?;
    r.finish()?;
    Ok(SelfUser { id, bot })
}

pub(crate) fn encode_update_state(s: UpdateState) -> Zeroizing<Vec<u8>> {
    let mut w = Writer::new();
    w.i32(s.pts);
    w.i32(s.qts);
    w.i32(s.date);
    w.i32(s.seq);
    w.finish()
}

pub(crate) fn decode_update_state(buf: &[u8]) -> Result<UpdateState, CodecError> {
    let mut r = Reader::v1(buf)?;
    let s = UpdateState {
        pts: r.i32()?,
        qts: r.i32()?,
        date: r.i32()?,
        seq: r.i32()?,
    };
    r.finish()?;
    Ok(s)
}

pub(crate) fn encode_login_token(t: &LoginToken) -> Result<Zeroizing<Vec<u8>>, CodecError> {
    let mut w = Writer::new();
    w.i32(t.dc_id);
    w.i32(t.expires);
    w.bytes(&t.token, "login token")?;
    Ok(w.finish())
}

pub(crate) fn decode_login_token(buf: &[u8]) -> Result<LoginToken, CodecError> {
    let mut r = Reader::v1(buf)?;
    let dc_id = r.i32()?;
    let expires = r.i32()?;
    let token = Zeroizing::new(r.bytes()?.to_vec());
    r.finish()?;
    Ok(LoginToken {
        dc_id,
        expires,
        token,
    })
}

const PEER_HAS_HASH: u8 = 1;
const PEER_MIN: u8 = 1 << 1;
const PEER_KNOWN_FLAGS: u8 = PEER_HAS_HASH | PEER_MIN;

pub(crate) fn encode_peer(p: &PeerEntry) -> Result<Zeroizing<Vec<u8>>, CodecError> {
    let mut w = Writer::new();
    w.u8(p.kind.to_u8());
    w.i64(p.id);
    let mut flags = 0;
    if p.access_hash.is_some() {
        flags |= PEER_HAS_HASH;
    }
    if p.min {
        flags |= PEER_MIN;
    }
    w.u8(flags);
    if let Some(hash) = p.access_hash {
        w.i64(hash);
    }
    let count = u8::try_from(p.usernames.len()).map_err(|_| CodecError::TooLong("usernames"))?;
    w.u8(count);
    for username in &p.usernames {
        w.str(username, "username")?;
    }
    w.opt_str(p.phone.as_deref(), "phone")?;
    w.opt_str(p.name.as_deref(), "name")?;
    w.i64(p.date);
    Ok(w.finish())
}

pub(crate) fn decode_peer(buf: &[u8]) -> Result<PeerEntry, CodecError> {
    let mut r = Reader::v1(buf)?;
    let tag = r.u8()?;
    let kind = PeerKind::from_u8(tag).ok_or(CodecError::InvalidTag {
        what: "peer kind",
        tag,
    })?;
    let id = r.i64()?;
    let flags = r.u8()?;
    if flags & !PEER_KNOWN_FLAGS != 0 {
        return Err(CodecError::InvalidTag {
            what: "peer flags",
            tag: flags,
        });
    }
    let access_hash = if flags & PEER_HAS_HASH != 0 {
        Some(r.i64()?)
    } else {
        None
    };
    let count = r.u8()?;
    let mut usernames = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        usernames.push(r.string()?);
    }
    let phone = r.opt_string("phone presence")?;
    let name = r.opt_string("name presence")?;
    let date = r.i64()?;
    r.finish()?;
    Ok(PeerEntry {
        kind,
        id,
        access_hash,
        min: flags & PEER_MIN != 0,
        usernames,
        phone,
        name,
        date,
    })
}

/// Sent-file table key: md5 (16) + size (8, LE) + kind (1).
pub(crate) fn sent_file_key(key: &SentFileKey) -> [u8; 25] {
    let mut out = [0_u8; 25];
    let (md5, rest) = out.split_at_mut(16);
    md5.copy_from_slice(&key.md5);
    let (size, kind) = rest.split_at_mut(8);
    size.copy_from_slice(&key.size.to_le_bytes());
    if let Some(k) = kind.first_mut() {
        *k = match key.kind {
            SentFileKind::Document => 0,
            SentFileKind::Photo => 1,
        };
    }
    out
}

pub(crate) fn parse_sent_file_key(raw: &[u8]) -> Result<SentFileKey, CodecError> {
    let mut r = Reader { buf: raw };
    let md5 = r.array::<16>()?;
    let size = r.i64()?;
    let tag = r.u8()?;
    let kind = match tag {
        0 => SentFileKind::Document,
        1 => SentFileKind::Photo,
        tag => {
            return Err(CodecError::InvalidTag {
                what: "sent file kind",
                tag,
            });
        }
    };
    r.finish()?;
    Ok(SentFileKey { md5, size, kind })
}

pub(crate) fn encode_sent_file(f: SentFile, date: i64) -> Zeroizing<Vec<u8>> {
    let mut w = Writer::new();
    w.i64(f.id);
    w.i64(f.access_hash);
    w.i64(date);
    w.finish()
}

pub(crate) fn decode_sent_file(buf: &[u8]) -> Result<(SentFile, i64), CodecError> {
    let mut r = Reader::v1(buf)?;
    let file = SentFile {
        id: r.i64()?,
        access_hash: r.i64()?,
    };
    let date = r.i64()?;
    r.finish()?;
    Ok((file, date))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_round_trip() {
        let dc = DcAuth {
            dc_id: 4,
            addr: "2001:67c:4e8:f004::a".parse().unwrap(),
            port: 443,
            auth_key: Some(AuthKey::from_bytes([7; 256])),
            time_offset: -3,
            salts: vec![FutureSalt {
                valid_since: 1,
                valid_until: 2,
                salt: -5,
            }],
        };
        let raw = encode_dc(&dc).unwrap();
        let back = decode_dc(&raw).unwrap();
        assert_eq!(back.dc_id, 4);
        assert_eq!(back.addr, dc.addr);
        assert_eq!(back.port, 443);
        assert_eq!(back.auth_key.unwrap().as_bytes(), &[7; 256]);
        assert_eq!(back.time_offset, -3);
        assert_eq!(back.salts, dc.salts);
    }

    #[test]
    fn peer_round_trip() {
        let p = PeerEntry::user(7, -9)
            .with_username("Jane")
            .with_username("jane_alt")
            .with_phone("15551234567")
            .with_name("Jane Doe");
        let back = decode_peer(&encode_peer(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        let chat = PeerEntry::chat(5).as_min();
        assert_eq!(decode_peer(&encode_peer(&chat).unwrap()).unwrap(), chat);
    }

    #[test]
    fn truncated_and_trailing_are_errors() {
        let raw = encode_update_state(UpdateState {
            pts: 1,
            qts: 2,
            date: 3,
            seq: 4,
        });
        for cut in 0..raw.len() {
            assert!(decode_update_state(&raw[..cut]).is_err(), "cut at {cut}");
        }
        let mut longer = raw.to_vec();
        longer.push(0);
        assert_eq!(decode_update_state(&longer), Err(CodecError::Trailing(1)));
        let mut wrong_version = raw.to_vec();
        wrong_version[0] = 9;
        assert_eq!(
            decode_update_state(&wrong_version),
            Err(CodecError::UnknownVersion(9))
        );
    }

    #[test]
    fn every_prefix_of_every_record_is_rejected_without_panic() {
        let peer = encode_peer(&PeerEntry::channel(1, 2).with_username("abc")).unwrap();
        let dc = encode_dc(&DcAuth::new(2, "1.2.3.4".parse().unwrap(), 443)).unwrap();
        let options = encode_dc_options(&[DcOption {
            dc_id: 1,
            addr: "1.2.3.4".parse().unwrap(),
            port: 80,
            flags: 3,
            secret: Some(vec![1, 2]),
        }])
        .unwrap();
        for raw in [&peer, &dc, &options] {
            for cut in 0..raw.len() {
                let part = &raw[..cut];
                assert!(decode_peer(part).is_err() || cut == raw.len());
                let _ = decode_dc(part);
                let _ = decode_dc_options(part);
            }
        }
        assert!(decode_dc_options(&options).is_ok());
    }

    #[test]
    fn sent_file_key_round_trip() {
        let key = SentFileKey {
            md5: [3; 16],
            size: 1 << 20,
            kind: SentFileKind::Photo,
        };
        assert_eq!(parse_sent_file_key(&sent_file_key(&key)).unwrap(), key);
        assert!(parse_sent_file_key(&[0; 24]).is_err());
    }
}
