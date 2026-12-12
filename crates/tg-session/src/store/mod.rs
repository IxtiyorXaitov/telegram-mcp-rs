//! The memory-first session store.
//!
//! All reads are served from in-memory tables. A persistent store saves them to one redb
//! file per account through a single writer task (see the `writer` module for the commit
//! rules). A memory-only store ([`Store::memory`]) has the same API and no disk at all.
//!
//! Write classes:
//! - **critical** (DC auth, home DC, DC list, self user, update state, channel pts, takeout id,
//!   login token): `async` methods that return once the change is durable on disk;
//! - **cache** (peers, sent files): plain methods that update memory and return immediately;
//!   the writer group-commits them shortly after.

mod disk;
mod state;
mod writer;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

pub use disk::SCHEMA_VERSION;

use crate::crypto::KeyProvider;
use crate::error::StoreError;
use crate::model::{
    DcAuth, DcOption, LoginToken, PeerEntry, SelfUser, SentFile, SentFileKey, SessionData,
    UpdateState,
};
use crate::peer::{
    InputPeerRef, ParsedUsername, PeerKind, get_peer_id, inexact_candidates, parse_phone,
    parse_username, resolve_invite_link,
};
use crate::string_session::StringSession;
use disk::{Migration, OpenParams, now_unix};
use state::{SessionField, Tables};
use writer::{Op, Timing, Writer};

/// Default bound of the peer cache.
pub const DEFAULT_PEER_CAPACITY: usize = 200_000;
/// Default bound of the sent-file cache.
pub const DEFAULT_SENT_FILE_CAPACITY: usize = 10_000;

/// Options for [`Store::open`].
#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// Store file path, usually from [`account_store_path`].
    pub path: PathBuf,
    /// Account label, passed to the key provider.
    pub account: String,
    /// Source of the at-rest encryption key.
    pub key: Arc<dyn KeyProvider>,
    /// Peer cache bound; least recently used entries are evicted beyond it.
    pub peer_capacity: usize,
    /// Sent-file cache bound.
    pub sent_file_capacity: usize,
    /// Capacity of the writer queue.
    pub queue_capacity: usize,
    /// Delay between the first dirty cache write and its group commit.
    pub group_commit_delay: Duration,
    /// Number of dirty cache records that triggers a group commit right away.
    pub group_commit_max: usize,
    /// How soon a non-durable group commit is followed by a durable one.
    pub durable_flush_interval: Duration,
}

impl StoreConfig {
    /// Default settings for the given file and key source.
    pub fn new(path: impl Into<PathBuf>, key: impl KeyProvider + 'static) -> Self {
        Self {
            path: path.into(),
            account: String::new(),
            key: Arc::new(key),
            peer_capacity: DEFAULT_PEER_CAPACITY,
            sent_file_capacity: DEFAULT_SENT_FILE_CAPACITY,
            queue_capacity: 256,
            group_commit_delay: Duration::from_millis(50),
            group_commit_max: 1000,
            durable_flush_interval: Duration::from_secs(1),
        }
    }

    /// Default settings for `<data_dir>/<label>.redb`.
    ///
    /// # Errors
    /// [`StoreError::InvalidLabel`] if the label cannot be used as a file name.
    pub fn for_account(
        data_dir: &Path,
        label: &str,
        key: impl KeyProvider + 'static,
    ) -> Result<Self, StoreError> {
        let mut config = Self::new(account_store_path(data_dir, label)?, key);
        label.clone_into(&mut config.account);
        Ok(config)
    }
}

/// `<data_dir>/<label>.redb`, after checking that the label is a plain file name
/// (ASCII letters, digits, `_`, `-`, `.`; not starting with `.`; at most 128 characters).
///
/// # Errors
/// [`StoreError::InvalidLabel`] otherwise.
pub fn account_store_path(data_dir: &Path, label: &str) -> Result<PathBuf, StoreError> {
    let valid = !label.is_empty()
        && label.len() <= 128
        && !label.starts_with('.')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if !valid {
        return Err(StoreError::InvalidLabel(label.to_owned()));
    }
    Ok(data_dir.join(format!("{label}.redb")))
}

/// A lookup key for [`Store::resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerKey<'a> {
    /// An integer as given by a user: a negative id is an exact marked id; a non-negative id is
    /// bare and may be a user, chat or channel (channel wins, then chat, then user).
    Id(i64),
    /// An exact peer.
    Peer(PeerKind, i64),
    /// A phone number, username, `t.me` link, invite link or display name.
    Text(&'a str),
}

pub(crate) struct Shared {
    pub(crate) state: RwLock<Tables>,
    pub(crate) nudged: AtomicBool,
}

struct WriterHandle {
    tx: mpsc::Sender<Op>,
    join: Mutex<Option<JoinHandle<()>>>,
    path: PathBuf,
}

/// Session state for one account. Cheap to clone; clones share the same state.
#[derive(Clone)]
pub struct Store {
    shared: Arc<Shared>,
    writer: Option<Arc<WriterHandle>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// A memory-only store with default capacities. Nothing is ever written to disk.
    #[must_use]
    pub fn memory() -> Self {
        Self::memory_with_capacity(DEFAULT_PEER_CAPACITY, DEFAULT_SENT_FILE_CAPACITY)
    }

    /// A memory-only store with the given cache bounds.
    #[must_use]
    pub fn memory_with_capacity(peer_capacity: usize, sent_file_capacity: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: RwLock::new(Tables::new(peer_capacity, sent_file_capacity, false)),
                nudged: AtomicBool::new(false),
            }),
            writer: None,
        }
    }

    /// Opens (or creates) a persistent store and starts its writer task.
    ///
    /// Runs the integrity check, migrates older files forward (after saving a
    /// `.bak-<version>` copy), verifies the encryption key and loads everything into memory.
    /// Must be called inside a Tokio runtime.
    ///
    /// Cancel safety: cancelling before completion may leave a newly created, empty store file
    /// behind; nothing else is changed.
    ///
    /// # Errors
    /// [`StoreError`]: the file is locked by another process, corrupt, newer than this build,
    /// the key is missing or wrong, or a secret record fails authentication.
    pub async fn open(config: StoreConfig) -> Result<Self, StoreError> {
        Self::open_with(config, disk::MIGRATIONS, SCHEMA_VERSION).await
    }

    pub(crate) async fn open_with(
        config: StoreConfig,
        migrations: &'static [Migration],
        target: u32,
    ) -> Result<Self, StoreError> {
        let params = OpenParams {
            path: config.path.clone(),
            account: config.account.clone(),
            key: Arc::clone(&config.key),
            peer_capacity: config.peer_capacity,
            file_capacity: config.sent_file_capacity,
        };
        let opened =
            tokio::task::spawn_blocking(move || disk::open_blocking(&params, migrations, target))
                .await
                .map_err(|e| StoreError::Task(e.to_string()))??;
        let disk::Opened {
            db,
            cipher,
            mut state,
        } = opened;
        let evicted = state.finish_load();
        let shared = Arc::new(Shared {
            state: RwLock::new(state),
            nudged: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel(config.queue_capacity.max(1));
        let timing = Timing {
            group_delay: config.group_commit_delay,
            group_max: config.group_commit_max.max(1),
            durable_interval: config.durable_flush_interval,
        };
        let writer = Writer::new(
            rx,
            Arc::clone(&shared),
            db,
            cipher,
            config.path.clone(),
            timing,
        );
        let join = tokio::spawn(writer.run());
        let store = Self {
            shared,
            writer: Some(Arc::new(WriterHandle {
                tx,
                join: Mutex::new(Some(join)),
                path: config.path,
            })),
        };
        if evicted > 0 {
            store.nudge();
        }
        Ok(store)
    }

    /// The store file, or `None` for a memory-only store.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.writer.as_ref().map(|w| w.path.as_path())
    }

    /// Whether the store writes to disk.
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        self.writer.is_some()
    }

    fn nudge(&self) {
        let Some(writer) = &self.writer else {
            return;
        };
        if !self.shared.nudged.swap(true, Ordering::AcqRel)
            && writer.tx.try_send(Op::Nudge).is_err()
        {
            // The queue is full, so the writer will wake up anyway and see the dirty records.
            self.shared.nudged.store(false, Ordering::Release);
        }
    }

    /// Waits until every change made so far is durable.
    async fn persist(&self) -> Result<(), StoreError> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let (reply, done) = oneshot::channel();
        writer
            .tx
            .send(Op::Commit(reply))
            .await
            .map_err(|_| StoreError::Closed)?;
        done.await.map_err(|_| StoreError::Closed)?
    }

    fn mutate<R>(&self, f: impl FnOnce(&mut Tables) -> R) -> R {
        f(&mut self.shared.state.write())
    }

    // ----- reads -----

    /// Home DC id.
    #[must_use]
    pub fn home_dc(&self) -> Option<i32> {
        self.shared.state.read().home_dc
    }

    /// Auth state for one DC.
    #[must_use]
    pub fn dc(&self, dc_id: i32) -> Option<DcAuth> {
        self.shared.state.read().dcs.get(&dc_id).cloned()
    }

    /// Auth state for the home DC.
    #[must_use]
    pub fn home_dc_auth(&self) -> Option<DcAuth> {
        let st = self.shared.state.read();
        st.home_dc.and_then(|id| st.dcs.get(&id).cloned())
    }

    /// Auth state for every known DC, ordered by id.
    #[must_use]
    pub fn dcs(&self) -> Vec<DcAuth> {
        let mut out: Vec<DcAuth> = self.shared.state.read().dcs.values().cloned().collect();
        out.sort_by_key(|d| d.dc_id);
        out
    }

    /// The DC list from the last `help.getConfig`.
    #[must_use]
    pub fn dc_options(&self) -> Vec<DcOption> {
        self.shared.state.read().dc_options.clone()
    }

    /// The logged-in account.
    #[must_use]
    pub fn self_user(&self) -> Option<SelfUser> {
        self.shared.state.read().self_user
    }

    /// Account update state.
    #[must_use]
    pub fn update_state(&self) -> Option<UpdateState> {
        self.shared.state.read().update_state
    }

    /// pts of one channel.
    #[must_use]
    pub fn channel_pts(&self, channel_id: i64) -> Option<i32> {
        self.shared.state.read().channels.get(&channel_id).copied()
    }

    /// pts of every channel, ordered by channel id.
    #[must_use]
    pub fn channel_states(&self) -> Vec<(i64, i32)> {
        let mut out: Vec<(i64, i32)> = self
            .shared
            .state
            .read()
            .channels
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        out.sort_unstable();
        out
    }

    /// Takeout session id.
    #[must_use]
    pub fn takeout_id(&self) -> Option<i64> {
        self.shared.state.read().takeout_id
    }

    /// Pending QR login token.
    #[must_use]
    pub fn login_token(&self) -> Option<LoginToken> {
        self.shared.state.read().login_token.clone()
    }

    /// A cached peer by kind and bare id.
    #[must_use]
    pub fn peer(&self, kind: PeerKind, id: i64) -> Option<PeerEntry> {
        self.peer_by_marked_id(get_peer_id(kind, id, true))
    }

    /// A cached peer by marked id.
    #[must_use]
    pub fn peer_by_marked_id(&self, marked: i64) -> Option<PeerEntry> {
        self.shared.state.read().peers.get(marked).cloned()
    }

    /// A cached peer by username (case-insensitive, without `@`).
    #[must_use]
    pub fn peer_by_username(&self, username: &str) -> Option<PeerEntry> {
        let username = username.trim_start_matches('@').to_lowercase();
        self.shared
            .state
            .read()
            .peers
            .by_username(&username)
            .cloned()
    }

    /// A cached peer by phone number (any formatting accepted by [`parse_phone`]).
    #[must_use]
    pub fn peer_by_phone(&self, phone: &str) -> Option<PeerEntry> {
        let phone = parse_phone(phone)?;
        self.shared.state.read().peers.by_phone(&phone).cloned()
    }

    /// The input peer for a cached peer, if it can be addressed.
    #[must_use]
    pub fn input_peer(&self, kind: PeerKind, id: i64) -> Option<InputPeerRef> {
        self.shared
            .state
            .read()
            .peers
            .get(get_peer_id(kind, id, true))
            .and_then(PeerEntry::input_peer)
    }

    /// Resolves a key against the cache: ids (exact or inexact), then for text a phone number,
    /// a username or `t.me` link, an invite link, and finally an exact display name.
    #[must_use]
    pub fn resolve(&self, key: PeerKey<'_>) -> Option<InputPeerRef> {
        let st = self.shared.state.read();
        let by_id = |marked: i64| st.peers.get(marked).and_then(PeerEntry::input_peer);
        let inexact = |bare: i64| inexact_candidates(bare).into_iter().find_map(by_id);
        match key {
            PeerKey::Peer(kind, id) => by_id(get_peer_id(kind, id, true)),
            PeerKey::Id(id) if id < 0 => by_id(id),
            PeerKey::Id(id) => inexact(id),
            PeerKey::Text(text) => {
                let found = if let Some(phone) = parse_phone(text) {
                    st.peers.by_phone(&phone).and_then(PeerEntry::input_peer)
                } else {
                    match parse_username(text) {
                        ParsedUsername::Username(username) => st
                            .peers
                            .by_username(&username)
                            .and_then(PeerEntry::input_peer),
                        ParsedUsername::Invite(_) | ParsedUsername::Invalid => {
                            resolve_invite_link(text)
                                .filter(|&(_, chat, _)| chat != 0)
                                .and_then(|(_, chat, _)| inexact(i64::from(chat)))
                        }
                    }
                };
                found.or_else(|| st.peers.by_name(text).and_then(PeerEntry::input_peer))
            }
        }
    }

    /// Number of cached peers.
    #[must_use]
    pub fn peer_count(&self) -> usize {
        self.shared.state.read().peers.len()
    }

    /// A cached uploaded file.
    #[must_use]
    pub fn sent_file(&self, key: &SentFileKey) -> Option<SentFile> {
        self.shared.state.read().files.get(key).map(|&(f, _)| f)
    }

    /// The home DC as a session string, or `None` without a home DC auth key.
    #[must_use]
    pub fn to_string_session(&self) -> Option<Zeroizing<String>> {
        let dc = self.home_dc_auth()?;
        let session = StringSession {
            dc_id: u8::try_from(dc.dc_id).ok()?,
            addr: dc.addr,
            port: dc.port,
            auth_key: Some(dc.auth_key?),
        };
        Some(session.encode())
    }

    // ----- critical writes -----

    /// Sets the home DC.
    ///
    /// Cancel safety: the change is applied in memory before the first await; if the future is
    /// dropped, it is still written by the next commit, only the wait is lost.
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_home_dc(&self, dc_id: i32) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.home_dc = Some(dc_id);
            st.dirty.session(SessionField::HomeDc);
        });
        self.persist().await
    }

    /// Stores (or replaces) the auth state of a DC.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn put_dc(&self, dc: DcAuth) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.dirty.dc(dc.dc_id);
            st.dcs.insert(dc.dc_id, dc);
        });
        self.persist().await
    }

    /// Changes a stored DC in place (salts, time offset, auth key, address). Returns `false`
    /// without writing if the DC is unknown.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn update_dc(
        &self,
        dc_id: i32,
        f: impl FnOnce(&mut DcAuth),
    ) -> Result<bool, StoreError> {
        let found = self.mutate(|st| {
            let Some(dc) = st.dcs.get_mut(&dc_id) else {
                return false;
            };
            f(dc);
            dc.dc_id = dc_id;
            st.dirty.dc(dc_id);
            true
        });
        if found {
            self.persist().await?;
        }
        Ok(found)
    }

    /// Forgets a DC and its auth key.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn remove_dc(&self, dc_id: i32) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.dcs.remove(&dc_id);
            st.dirty.dc(dc_id);
        });
        self.persist().await
    }

    /// Stores the DC list from `help.getConfig`.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_dc_options(&self, options: Vec<DcOption>) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.dc_options = options;
            st.dirty.session(SessionField::DcOptions);
        });
        self.persist().await
    }

    /// Sets or clears the logged-in account.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_self_user(&self, user: Option<SelfUser>) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.self_user = user;
            st.dirty.session(SessionField::SelfUser);
        });
        self.persist().await
    }

    /// Stores the account update state. Call it after the updates are applied.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_update_state(&self, state: UpdateState) -> Result<(), StoreError> {
        self.save_update_states(Some(state), &[]).await
    }

    /// Stores the pts of one channel.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_channel_pts(&self, channel_id: i64, pts: i32) -> Result<(), StoreError> {
        self.save_update_states(None, &[(channel_id, pts)]).await
    }

    /// Stores the account state and any number of channel pts in one durable commit.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn save_update_states(
        &self,
        state: Option<UpdateState>,
        channels: &[(i64, i32)],
    ) -> Result<(), StoreError> {
        self.mutate(|st| {
            if let Some(state) = state {
                st.update_state = Some(state);
                st.dirty.session(SessionField::UpdateState);
            }
            for &(id, pts) in channels {
                st.channels.insert(id, pts);
                st.dirty.channel(id);
            }
        });
        self.persist().await
    }

    /// Forgets the pts of a channel (left, banned, or deleted).
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn remove_channel_pts(&self, channel_id: i64) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.channels.remove(&channel_id);
            st.dirty.channel(channel_id);
        });
        self.persist().await
    }

    /// Sets or clears the takeout session id.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_takeout_id(&self, id: Option<i64>) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.takeout_id = id;
            st.dirty.session(SessionField::TakeoutId);
        });
        self.persist().await
    }

    /// Sets or clears the pending QR login token.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn set_login_token(&self, token: Option<LoginToken>) -> Result<(), StoreError> {
        self.mutate(|st| {
            st.login_token = token;
            st.dirty.session(SessionField::LoginToken);
        });
        self.persist().await
    }

    /// Drops everything tied to the logged-in account: auth keys and salts of every DC, self
    /// user, update state, channel pts, takeout id, login token and both caches. DC addresses,
    /// the home DC and the DC list are kept.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn clear_auth(&self) -> Result<(), StoreError> {
        self.mutate(|st| {
            let dc_ids: Vec<i32> = st.dcs.keys().copied().collect();
            for dc_id in dc_ids {
                if let Some(dc) = st.dcs.get_mut(&dc_id) {
                    dc.auth_key = None;
                    dc.salts.clear();
                }
                st.dirty.dc(dc_id);
            }
            st.self_user = None;
            st.update_state = None;
            st.takeout_id = None;
            st.login_token = None;
            for field in [
                SessionField::SelfUser,
                SessionField::UpdateState,
                SessionField::TakeoutId,
                SessionField::LoginToken,
            ] {
                st.dirty.session(field);
            }
            let channels: Vec<i64> = st.channels.drain().map(|(k, _)| k).collect();
            for id in channels {
                st.dirty.channel(id);
            }
            let peers: Vec<i64> = st.peers.marked_ids();
            for marked in peers {
                st.peers.remove(marked, &mut st.dirty);
            }
            let files: Vec<SentFileKey> = st.files.iter().map(|(k, _)| *k).collect();
            for key in files {
                st.files.remove(&key);
                st.dirty.file(key);
            }
        });
        self.persist().await
    }

    /// Imports a session (from a session string or a `.session` file) and waits
    /// until it is durable. Existing values are overwritten field by field; peers are merged.
    ///
    /// Cancel safety: as for [`Self::set_home_dc`].
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn import(&self, data: SessionData) -> Result<(), StoreError> {
        self.mutate(|st| {
            if let Some(home) = data.home_dc {
                st.home_dc = Some(home);
                st.dirty.session(SessionField::HomeDc);
            }
            for dc in data.dcs {
                st.dirty.dc(dc.dc_id);
                st.dcs.insert(dc.dc_id, dc);
            }
            if let Some(user) = data.self_user {
                st.self_user = Some(user);
                st.dirty.session(SessionField::SelfUser);
            }
            if let Some(state) = data.update_state {
                st.update_state = Some(state);
                st.dirty.session(SessionField::UpdateState);
            }
            for (id, pts) in data.channel_pts {
                st.channels.insert(id, pts);
                st.dirty.channel(id);
            }
            if data.takeout_id.is_some() {
                st.takeout_id = data.takeout_id;
                st.dirty.session(SessionField::TakeoutId);
            }
            let mut peers = data.peers;
            peers.sort_by_key(|p| (p.date, p.marked_id()));
            for peer in peers {
                st.upsert_peer(peer);
            }
            let now = now_unix();
            for (key, file) in data.sent_files {
                st.put_file(key, file, now);
            }
        });
        self.persist().await
    }

    // ----- cache writes -----

    /// Caches a peer. Returns immediately; the entry reaches disk with the next group commit.
    pub fn put_peer(&self, entry: PeerEntry) {
        self.put_peers(std::iter::once(entry));
    }

    /// Caches several peers under one lock.
    pub fn put_peers(&self, entries: impl IntoIterator<Item = PeerEntry>) {
        let now = now_unix();
        self.mutate(|st| {
            for mut entry in entries {
                entry.date = now;
                st.upsert_peer(entry);
            }
        });
        self.nudge();
    }

    /// Removes a peer from the cache.
    pub fn remove_peer(&self, kind: PeerKind, id: i64) {
        let marked = get_peer_id(kind, id, true);
        let removed = self.mutate(|st| st.peers.remove(marked, &mut st.dirty));
        if removed {
            self.nudge();
        }
    }

    /// Caches an uploaded file for reuse.
    pub fn put_sent_file(&self, key: SentFileKey, file: SentFile) {
        let now = now_unix();
        self.mutate(|st| st.put_file(key, file, now));
        self.nudge();
    }

    // ----- lifecycle -----

    /// Makes every change so far durable, including pending cache writes.
    ///
    /// Cancel safety: cancelling only stops the wait; the commit still happens.
    ///
    /// # Errors
    /// [`StoreError`] if the commit fails or the store is closed.
    pub async fn flush(&self) -> Result<(), StoreError> {
        self.persist().await
    }

    /// Flushes everything durably, stops the writer and closes the file. Later critical
    /// writes fail with [`StoreError::Closed`]; calling it again is a no-op.
    ///
    /// Cancel safety: once the shutdown request is queued it completes even if the future is
    /// dropped.
    ///
    /// # Errors
    /// [`StoreError`] if the final commit fails.
    pub async fn shutdown(&self) -> Result<(), StoreError> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let (reply, done) = oneshot::channel();
        let result = if writer.tx.send(Op::Shutdown(reply)).await.is_ok() {
            done.await.unwrap_or(Err(StoreError::Closed))
        } else {
            Ok(())
        };
        let join = writer.join.lock().take();
        if let Some(join) = join {
            join.await.map_err(|e| StoreError::Task(e.to_string()))?;
        }
        result
    }

    /// Stops the writer without writing anything, the way a crash would.
    #[cfg(test)]
    pub(crate) async fn halt(&self) {
        let Some(writer) = &self.writer else {
            return;
        };
        let _ = writer.tx.send(Op::Halt).await;
        let join = writer.join.lock().take();
        if let Some(join) = join {
            let _ = join.await;
        }
    }
}
