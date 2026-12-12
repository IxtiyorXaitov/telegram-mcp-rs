//! Plain data types held by the session store.

use std::fmt;
use std::net::IpAddr;

use tg_crypto::AuthKey;
use zeroize::Zeroizing;

use crate::peer::{InputPeerRef, PeerKind, marked_id};

/// A future server salt (`future_salt`), valid for the given time window.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FutureSalt {
    /// Unix time from which the salt is valid.
    pub valid_since: i32,
    /// Unix time until which the salt is valid.
    pub valid_until: i32,
    /// The salt itself.
    pub salt: i64,
}

impl fmt::Debug for FutureSalt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FutureSalt")
            .field("valid_since", &self.valid_since)
            .field("valid_until", &self.valid_until)
            .field("salt", &"***")
            .finish()
    }
}

/// Connection and authorization state for one data center.
#[derive(Clone)]
pub struct DcAuth {
    /// Data center id.
    pub dc_id: i32,
    /// Address used to reach the DC.
    pub addr: IpAddr,
    /// Port used to reach the DC.
    pub port: u16,
    /// Permanent authorization key, if one has been negotiated.
    pub auth_key: Option<AuthKey>,
    /// Difference between server time and local time, in seconds.
    pub time_offset: i32,
    /// Known server salts, oldest first.
    pub salts: Vec<FutureSalt>,
}

impl DcAuth {
    /// A DC entry with no key, no time offset and no salts.
    #[must_use]
    pub fn new(dc_id: i32, addr: IpAddr, port: u16) -> Self {
        Self {
            dc_id,
            addr,
            port,
            auth_key: None,
            time_offset: 0,
            salts: Vec::new(),
        }
    }

    /// Builder-style setter for the auth key.
    #[must_use]
    pub fn with_auth_key(mut self, key: AuthKey) -> Self {
        self.auth_key = Some(key);
        self
    }
}

impl fmt::Debug for DcAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DcAuth")
            .field("dc_id", &self.dc_id)
            .field("addr", &self.addr)
            .field("port", &self.port)
            .field("auth_key", &self.auth_key.as_ref().map(|_| "***"))
            .field("time_offset", &self.time_offset)
            .field("salts", &self.salts.len())
            .finish()
    }
}

/// One entry of the DC list from `help.getConfig` (`dcOption`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DcOption {
    /// Data center id.
    pub dc_id: i32,
    /// Address.
    pub addr: IpAddr,
    /// Port.
    pub port: u16,
    /// Raw `dcOption.flags` (ipv6, `media_only`, `tcpo_only`, cdn, static, `this_port_only`).
    pub flags: u32,
    /// Obfuscation secret for `tcpo_only` options.
    pub secret: Option<Vec<u8>>,
}

/// The logged-in account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfUser {
    /// User id.
    pub id: i64,
    /// Whether the account is a bot. `.session` files do not store this, so imported sessions
    /// start with `false` until the client refreshes it with `users.getUsers`.
    pub bot: bool,
}

/// Account-wide update state (`updates.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UpdateState {
    /// Common message box pts.
    pub pts: i32,
    /// Secret chat qts.
    pub qts: i32,
    /// Date of the last update.
    pub date: i32,
    /// Updates sequence number.
    pub seq: i32,
}

/// A pending QR login token (`auth.loginToken`).
#[derive(Clone, PartialEq, Eq)]
pub struct LoginToken {
    /// DC that issued the token.
    pub dc_id: i32,
    /// Unix time when the token expires.
    pub expires: i32,
    /// Token bytes.
    pub token: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for LoginToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginToken")
            .field("dc_id", &self.dc_id)
            .field("expires", &self.expires)
            .field("token", &"***")
            .finish()
    }
}

/// A cached peer with the data needed to address it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerEntry {
    /// Peer kind.
    pub kind: PeerKind,
    /// Bare id.
    pub id: i64,
    /// Access hash. Always `None` for basic chats.
    pub access_hash: Option<i64>,
    /// Whether the hash came from a `min` constructor (only good for profile photos).
    pub min: bool,
    /// Lowercased usernames, primary first.
    pub usernames: Vec<String>,
    /// Phone number, digits only.
    pub phone: Option<String>,
    /// Display name.
    pub name: Option<String>,
    /// Unix time when the entry was last written. Set by the store on every write.
    pub date: i64,
}

impl PeerEntry {
    fn bare(kind: PeerKind, id: i64, access_hash: Option<i64>) -> Self {
        Self {
            kind,
            id,
            access_hash,
            min: false,
            usernames: Vec::new(),
            phone: None,
            name: None,
            date: 0,
        }
    }

    /// A user with an access hash.
    #[must_use]
    pub fn user(id: i64, access_hash: i64) -> Self {
        Self::bare(PeerKind::User, id, Some(access_hash))
    }

    /// A basic chat.
    #[must_use]
    pub fn chat(id: i64) -> Self {
        Self::bare(PeerKind::Chat, id, None)
    }

    /// A channel with an access hash.
    #[must_use]
    pub fn channel(id: i64, access_hash: i64) -> Self {
        Self::bare(PeerKind::Channel, id, Some(access_hash))
    }

    /// Adds a username (lowercased).
    #[must_use]
    pub fn with_username(mut self, username: &str) -> Self {
        self.usernames.push(username.to_lowercase());
        self
    }

    /// Sets the phone number.
    #[must_use]
    pub fn with_phone(mut self, phone: &str) -> Self {
        self.phone = Some(phone.to_owned());
        self
    }

    /// Sets the display name.
    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Some(name.to_owned());
        self
    }

    /// Marks the entry as coming from a `min` constructor.
    #[must_use]
    pub fn as_min(mut self) -> Self {
        self.min = true;
        self
    }

    /// The marked id (Bot API style).
    #[must_use]
    pub fn marked_id(&self) -> i64 {
        marked_id(self.kind, self.id)
    }

    /// The input peer for this entry, or `None` if the entry cannot be addressed with a plain
    /// access hash (it is `min`, or a user or channel without a hash).
    #[must_use]
    pub fn input_peer(&self) -> Option<InputPeerRef> {
        if self.min {
            return None;
        }
        match self.kind {
            PeerKind::Chat => Some(InputPeerRef::Chat { chat_id: self.id }),
            PeerKind::User => self.access_hash.map(|access_hash| InputPeerRef::User {
                user_id: self.id,
                access_hash,
            }),
            PeerKind::Channel => self.access_hash.map(|access_hash| InputPeerRef::Channel {
                channel_id: self.id,
                access_hash,
            }),
        }
    }
}

/// What a cached uploaded file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SentFileKind {
    /// `InputDocument` (type 0 in `.session` files).
    Document,
    /// `InputPhoto` (type 1 in `.session` files).
    Photo,
}

impl SentFileKind {
    /// The numeric value used in `.session` files.
    #[must_use]
    pub fn to_legacy(self) -> i64 {
        match self {
            Self::Document => 0,
            Self::Photo => 1,
        }
    }

    /// Parses the numeric value used in `.session` files.
    #[must_use]
    pub fn from_legacy(v: i64) -> Option<Self> {
        match v {
            0 => Some(Self::Document),
            1 => Some(Self::Photo),
            _ => None,
        }
    }
}

/// Key of the sent-file cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SentFileKey {
    /// MD5 of the file contents.
    pub md5: [u8; 16],
    /// File size in bytes.
    pub size: i64,
    /// Media kind.
    pub kind: SentFileKind,
}

/// A previously uploaded file that can be sent again without uploading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentFile {
    /// Photo or document id.
    pub id: i64,
    /// Access hash.
    pub access_hash: i64,
}

/// A full session snapshot, used for imports.
#[derive(Debug, Clone, Default)]
pub struct SessionData {
    /// Home DC id.
    pub home_dc: Option<i32>,
    /// Per-DC auth state.
    pub dcs: Vec<DcAuth>,
    /// Logged-in account.
    pub self_user: Option<SelfUser>,
    /// Account update state.
    pub update_state: Option<UpdateState>,
    /// Per-channel pts, keyed by bare channel id.
    pub channel_pts: Vec<(i64, i32)>,
    /// Takeout session id.
    pub takeout_id: Option<i64>,
    /// Peer cache.
    pub peers: Vec<PeerEntry>,
    /// Sent-file cache.
    pub sent_files: Vec<(SentFileKey, SentFile)>,
}
