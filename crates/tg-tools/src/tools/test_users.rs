//! Hand-built TL objects for unit tests.

use tl_api::runtime::Deserializable as _;
use tl_api::{enums, types};

fn tl_string(out: &mut Vec<u8>, s: &str) {
    let start = out.len();
    out.push(u8::try_from(s.len()).unwrap());
    out.extend_from_slice(s.as_bytes());
    while !(out.len() - start).is_multiple_of(4) {
        out.push(0);
    }
}

/// A user as Telegram sends it.
#[derive(Default)]
pub(crate) struct UserSpec<'a> {
    pub(crate) id: i64,
    pub(crate) first_name: &'a str,
    pub(crate) last_name: Option<&'a str>,
    pub(crate) username: Option<&'a str>,
    pub(crate) access_hash: Option<i64>,
    pub(crate) bot: bool,
    pub(crate) contact: bool,
    pub(crate) is_self: bool,
}

impl UserSpec<'_> {
    /// The decoded `user` object.
    pub(crate) fn build(&self) -> types::User {
        let mut flags: u32 = 1 << 1;
        if self.access_hash.is_some() {
            flags |= 1;
        }
        if self.last_name.is_some() {
            flags |= 1 << 2;
        }
        if self.username.is_some() {
            flags |= 1 << 3;
        }
        if self.is_self {
            flags |= 1 << 10;
        }
        if self.contact {
            flags |= 1 << 11;
        }
        if self.bot {
            flags |= 1 << 14;
        }
        let mut b = 0xb1b8_cc83_u32.to_le_bytes().to_vec();
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&self.id.to_le_bytes());
        if let Some(h) = self.access_hash {
            b.extend_from_slice(&h.to_le_bytes());
        }
        tl_string(&mut b, self.first_name);
        if let Some(l) = self.last_name {
            tl_string(&mut b, l);
        }
        if let Some(u) = self.username {
            tl_string(&mut b, u);
        }
        if self.bot {
            // bot_info_version
            b.extend_from_slice(&1i32.to_le_bytes());
        }
        match enums::User::from_bytes(&b).unwrap() {
            enums::User::User(u) => *u,
            other => panic!("not a user: {other:?}"),
        }
    }
}

/// A plain user with a first name and an optional username.
pub(crate) fn user(id: i64, first_name: &str, username: Option<&str>) -> types::User {
    UserSpec {
        id,
        first_name,
        username,
        access_hash: Some(id * 7),
        ..UserSpec::default()
    }
    .build()
}

/// A basic group.
pub(crate) fn basic_chat(id: i64, title: &str) -> enums::Chat {
    let mut b = 0x41cb_f256_u32.to_le_bytes().to_vec();
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&id.to_le_bytes());
    tl_string(&mut b, title);
    // photo: chatPhotoEmpty, participants_count, date, version
    b.extend_from_slice(&0x37c1_011c_u32.to_le_bytes());
    b.extend_from_slice(&3i32.to_le_bytes());
    b.extend_from_slice(&0i32.to_le_bytes());
    b.extend_from_slice(&1i32.to_le_bytes());
    enums::Chat::from_bytes(&b).unwrap()
}

/// A channel (`megagroup` for a supergroup) with an optional username.
pub(crate) fn channel(
    id: i64,
    title: &str,
    username: Option<&str>,
    megagroup: bool,
) -> enums::Chat {
    let mut flags: u32 = 1 << 13;
    if megagroup {
        flags |= 1 << 8;
    } else {
        flags |= 1 << 5;
    }
    if username.is_some() {
        flags |= 1 << 6;
    }
    let mut b = 0x7ad1_5240_u32.to_le_bytes().to_vec();
    b.extend_from_slice(&flags.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&(id * 3).to_le_bytes());
    tl_string(&mut b, title);
    if let Some(u) = username {
        tl_string(&mut b, u);
    }
    b.extend_from_slice(&0x37c1_011c_u32.to_le_bytes());
    b.extend_from_slice(&0i32.to_le_bytes());
    enums::Chat::from_bytes(&b).unwrap()
}
