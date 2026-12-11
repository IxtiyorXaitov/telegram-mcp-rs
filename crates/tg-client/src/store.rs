//! [`Store`](crate::Store) and [`UpdateHost`] over the redb session store (`tg-session`).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use tg_crypto::AuthKey;
use tg_net::DcEnvironment;
use tg_session::{PeerEntry, PeerKind};
use tg_updates::UpdateState;
use tl_api::enums;

use crate::client::{DcAuth, Store};
use crate::updates::UpdateHost;

/// The session store as seen by the client. Cheap to clone.
#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<tg_session::Store>,
    env: DcEnvironment,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("env", &self.env)
            .finish_non_exhaustive()
    }
}

impl SessionStore {
    /// Wraps an open store. `env` picks the bootstrap address recorded for new DCs.
    #[must_use]
    pub fn new(store: Arc<tg_session::Store>, env: DcEnvironment) -> Self {
        Self { inner: store, env }
    }

    /// The underlying store (peer lookups, string session export).
    #[must_use]
    pub fn session(&self) -> &Arc<tg_session::Store> {
        &self.inner
    }

    /// Caches the users and chats of an answer so later requests can address them.
    pub fn absorb_peers(&self, users: &[enums::User], chats: &[enums::Chat]) {
        let entries = users
            .iter()
            .filter_map(user_entry)
            .chain(chats.iter().filter_map(chat_entry));
        self.inner.put_peers(entries);
    }

    fn address(&self, dc_id: i32) -> (IpAddr, u16) {
        if let Some(o) = self
            .inner
            .dc_options()
            .into_iter()
            .find(|o| o.dc_id == dc_id)
        {
            return (o.addr, o.port);
        }
        u8::try_from(dc_id)
            .ok()
            .and_then(|dc| tg_net::dc::bootstrap_addr(dc, self.env, false))
            .map_or((IpAddr::V4(Ipv4Addr::UNSPECIFIED), 443), |a| {
                (a.ip(), a.port())
            })
    }
}

/// Display name of a user: "first last", either part alone, or `None` when both are empty.
fn display_name(first: Option<&str>, last: Option<&str>) -> Option<String> {
    match (
        first.filter(|s| !s.is_empty()),
        last.filter(|s| !s.is_empty()),
    ) {
        (Some(f), Some(l)) => Some(format!("{f} {l}")),
        (Some(n), None) | (None, Some(n)) => Some(n.to_owned()),
        (None, None) => None,
    }
}

fn usernames(primary: Option<&str>, extra: Option<&Vec<enums::Username>>) -> Vec<String> {
    let mut out: Vec<String> = primary.map(str::to_lowercase).into_iter().collect();
    for u in extra.into_iter().flatten() {
        let enums::Username::Username(u) = u else {
            continue;
        };
        let name = u.username.to_lowercase();
        if u.active && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Peer cache entry for a user, if it carries an access hash.
#[must_use]
pub fn user_entry(user: &enums::User) -> Option<PeerEntry> {
    let enums::User::User(u) = user else {
        return None;
    };
    let hash = u.access_hash?;
    let mut e = PeerEntry::user(u.id, hash);
    e.min = u.min;
    e.usernames = usernames(u.username.as_deref(), u.usernames.as_ref());
    e.phone = u.phone.clone().filter(|p| !p.is_empty());
    e.name = display_name(u.first_name.as_deref(), u.last_name.as_deref());
    Some(e)
}

/// Peer cache entry for a chat or channel.
#[must_use]
pub fn chat_entry(chat: &enums::Chat) -> Option<PeerEntry> {
    match chat {
        enums::Chat::Chat(c) => Some(PeerEntry::chat(c.id).with_name(&c.title)),
        enums::Chat::Forbidden(c) => Some(PeerEntry::chat(c.id).with_name(&c.title)),
        enums::Chat::Channel(c) => {
            let mut e = PeerEntry::channel(c.id, c.access_hash?).with_name(&c.title);
            e.min = c.min;
            e.usernames = usernames(c.username.as_deref(), c.usernames.as_ref());
            Some(e)
        }
        enums::Chat::ChannelForbidden(c) => {
            Some(PeerEntry::channel(c.id, c.access_hash).with_name(&c.title))
        }
        _ => None,
    }
}

fn now_unix() -> i32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i32::try_from(d.as_secs()).ok())
        .unwrap_or(i32::MAX)
}

fn salt_of(salts: &[tg_session::FutureSalt]) -> i64 {
    let now = now_unix();
    salts
        .iter()
        .find(|s| s.valid_since <= now && now < s.valid_until)
        .or_else(|| salts.last())
        .map_or(0, |s| s.salt)
}

fn one_salt(salt: i64) -> Vec<tg_session::FutureSalt> {
    vec![tg_session::FutureSalt {
        valid_since: 0,
        valid_until: i32::MAX,
        salt,
    }]
}

impl Store for SessionStore {
    fn home_dc(&self) -> Option<i32> {
        self.inner.home_dc()
    }

    fn auth(&self, dc_id: i32) -> Option<DcAuth> {
        let dc = self.inner.dc(dc_id)?;
        let key = dc.auth_key.as_ref()?;
        Some(DcAuth {
            auth_key: *key.as_bytes(),
            time_offset: dc.time_offset,
            salt: salt_of(&dc.salts),
        })
    }

    async fn save_auth(&self, dc_id: i32, auth: DcAuth) {
        let key = AuthKey::from_bytes(auth.auth_key);
        let res = match self
            .inner
            .update_dc(dc_id, |dc| {
                dc.auth_key = Some(key.clone());
                dc.time_offset = auth.time_offset;
                dc.salts = one_salt(auth.salt);
            })
            .await
        {
            Ok(true) => Ok(()),
            Ok(false) => {
                let (addr, port) = self.address(dc_id);
                let mut dc = tg_session::DcAuth::new(dc_id, addr, port);
                dc.auth_key = Some(key);
                dc.time_offset = auth.time_offset;
                dc.salts = one_salt(auth.salt);
                self.inner.put_dc(dc).await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            tracing::error!(error = %e, dc_id, "could not save the auth key");
        }
    }

    async fn save_home_dc(&self, dc_id: i32) {
        if self.inner.dc(dc_id).is_none() {
            let (addr, port) = self.address(dc_id);
            if let Err(e) = self
                .inner
                .put_dc(tg_session::DcAuth::new(dc_id, addr, port))
                .await
            {
                tracing::error!(error = %e, dc_id, "could not save the DC");
            }
        }
        if let Err(e) = self.inner.set_home_dc(dc_id).await {
            tracing::error!(error = %e, dc_id, "could not save the home DC");
        }
    }

    fn absorb(&self, users: &[enums::User], chats: &[enums::Chat]) {
        self.absorb_peers(users, chats);
    }

    async fn drop_auth(&self, dc_id: i32) {
        let res = self.inner.update_dc(dc_id, |dc| dc.auth_key = None).await;
        if let Err(e) = res {
            tracing::error!(error = %e, dc_id, "could not drop the auth key");
        }
    }
}

impl UpdateHost for SessionStore {
    fn load_state(&self) -> Option<(UpdateState, Vec<(i64, i32)>)> {
        let s = self.inner.update_state()?;
        Some((
            UpdateState {
                pts: s.pts,
                qts: s.qts,
                date: s.date,
                seq: s.seq,
            },
            self.inner.channel_states(),
        ))
    }

    async fn save_state(&self, state: UpdateState, channels: Vec<(i64, i32)>) {
        let state = tg_session::UpdateState {
            pts: state.pts,
            qts: state.qts,
            date: state.date,
            seq: state.seq,
        };
        let mut channels = channels;
        channels.sort_unstable();
        // Channels the message box gave up on (left, banned) are forgotten here too.
        let gone: Vec<i64> = self
            .inner
            .channel_states()
            .into_iter()
            .filter(|(id, _)| channels.binary_search_by_key(id, |c| c.0).is_err())
            .map(|(id, _)| id)
            .collect();
        for id in gone {
            if let Err(e) = self.inner.remove_channel_pts(id).await {
                tracing::warn!(error = %e, "could not forget a channel");
            }
        }
        if let Err(e) = self.inner.save_update_states(Some(state), &channels).await {
            tracing::warn!(error = %e, "could not save the update state");
        }
    }

    fn channel_hash(&self, channel_id: i64) -> Option<i64> {
        self.inner
            .peer(PeerKind::Channel, channel_id)
            .filter(|p| !p.min)
            .and_then(|p| p.access_hash)
    }

    fn absorb(&self, users: &[enums::User], chats: &[enums::Chat]) {
        self.absorb_peers(users, chats);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn keys_and_state_round_trip() {
        let store = SessionStore::new(Arc::new(tg_session::Store::memory()), DcEnvironment::Test);
        assert!(store.auth(2).is_none());
        store
            .save_auth(
                2,
                DcAuth {
                    auth_key: [7; 256],
                    time_offset: -3,
                    salt: 99,
                },
            )
            .await;
        store.save_home_dc(2).await;
        let a = store.auth(2).unwrap();
        assert_eq!((a.auth_key[0], a.time_offset, a.salt), (7, -3, 99));
        assert_eq!(Store::home_dc(&store), Some(2));
        let dc = store.session().dc(2).unwrap();
        assert_eq!(dc.addr.to_string(), "149.154.167.40");

        store
            .save_auth(
                2,
                DcAuth {
                    auth_key: [8; 256],
                    time_offset: 1,
                    salt: 5,
                },
            )
            .await;
        assert_eq!(store.auth(2).unwrap().salt, 5);
        store.drop_auth(2).await;
        assert!(store.auth(2).is_none());

        assert!(store.load_state().is_none());
        store
            .save_state(
                UpdateState {
                    pts: 4,
                    qts: 1,
                    date: 2,
                    seq: 3,
                },
                vec![(10, 20)],
            )
            .await;
        let (s, ch) = store.load_state().unwrap();
        assert_eq!((s.pts, s.qts, s.date, s.seq), (4, 1, 2, 3));
        assert_eq!(ch, [(10, 20)]);
        store
            .save_state(
                UpdateState {
                    pts: 5,
                    qts: 1,
                    date: 2,
                    seq: 3,
                },
                vec![(11, 1)],
            )
            .await;
        assert_eq!(store.load_state().unwrap().1, [(11, 1)]);
    }

    #[test]
    fn answers_feed_the_peer_cache() {
        use tl_api::Entities as _;
        let store = SessionStore::new(Arc::new(tg_session::Store::memory()), DcEnvironment::Test);
        let answer = enums::messages::Chats::Chats(Box::new(tl_api::types::messages::Chats {
            chats: vec![enums::Chat::Forbidden(Box::new(
                tl_api::types::ChatForbidden {
                    id: 42,
                    title: "Old group".into(),
                },
            ))],
        }));
        assert_eq!(answer.chats().len(), 1);
        Store::absorb(&store, answer.users(), answer.chats());
        let peer = store.session().peer(PeerKind::Chat, 42).unwrap();
        assert_eq!(peer.name.as_deref(), Some("Old group"));
    }

    #[test]
    fn display_names_join_first_and_last() {
        assert_eq!(display_name(Some("A"), Some("B")).as_deref(), Some("A B"));
        assert_eq!(display_name(Some(""), Some("B")).as_deref(), Some("B"));
        assert_eq!(display_name(None, None), None);
    }
}
