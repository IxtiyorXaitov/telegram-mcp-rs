//! In-memory tables: the source of truth for reads, plus the set of keys that still have to be
//! written to disk.

use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};

use hashbrown::{HashMap, HashSet};
use zeroize::Zeroizing;

use crate::codec;
use crate::model::{
    DcAuth, DcOption, LoginToken, PeerEntry, SelfUser, SentFile, SentFileKey, UpdateState,
};
use crate::peer::PeerKind;
use crate::store::disk::TableId;

/// A map with approximate LRU eviction.
///
/// Reads only need `&self`: each slot keeps the tick of its last use in an atomic, so lookups
/// under a shared lock still refresh recency. When the map grows past its capacity, the
/// least recently used entries are evicted in one batch (about 1/64 of the capacity, so the
/// O(n) selection is amortised over many inserts).
pub(crate) struct LruMap<K, V> {
    map: HashMap<K, Slot<V>>,
    clock: AtomicU64,
    capacity: usize,
}

struct Slot<V> {
    value: V,
    tick: AtomicU64,
}

impl<K: Copy + Eq + Hash, V> LruMap<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            clock: AtomicU64::new(0),
            capacity: capacity.max(1),
        }
    }

    fn next_tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Looks up and marks as recently used.
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        let slot = self.map.get(key)?;
        slot.tick.store(self.next_tick(), Ordering::Relaxed);
        Some(&slot.value)
    }

    /// Marks as recently used.
    pub(crate) fn touch(&self, key: &K) {
        if let Some(slot) = self.map.get(key) {
            slot.tick.store(self.next_tick(), Ordering::Relaxed);
        }
    }

    /// Looks up without changing recency.
    pub(crate) fn peek(&self, key: &K) -> Option<&V> {
        self.map.get(key).map(|s| &s.value)
    }

    pub(crate) fn peek_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key).map(|s| &mut s.value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        let tick = AtomicU64::new(self.next_tick());
        self.map.insert(key, Slot { value, tick });
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        self.map.remove(key).map(|s| s.value)
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.map.iter().map(|(k, s)| (k, &s.value))
    }

    /// Evicts least recently used entries if the map is over capacity. Keys for which `keep`
    /// returns `true` are never evicted.
    pub(crate) fn evict_over_capacity(&mut self, keep: impl Fn(&K) -> bool) -> Vec<(K, V)> {
        if self.map.len() <= self.capacity {
            return Vec::new();
        }
        let slack = if self.capacity >= 64 {
            self.capacity / 64
        } else {
            0
        };
        let target = self.capacity.saturating_sub(slack);
        let excess = self.map.len().saturating_sub(target);
        let mut ticks: Vec<(u64, K)> = self
            .map
            .iter()
            .filter(|(k, _)| !keep(k))
            .map(|(k, s)| (s.tick.load(Ordering::Relaxed), *k))
            .collect();
        if excess < ticks.len() {
            ticks.select_nth_unstable_by_key(excess, |t| t.0);
            ticks.truncate(excess);
        }
        ticks
            .into_iter()
            .filter_map(|(_, k)| self.map.remove(&k).map(|s| (k, s.value)))
            .collect()
    }
}

/// Fields of the `session` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SessionField {
    HomeDc,
    SelfUser,
    UpdateState,
    DcOptions,
    TakeoutId,
    LoginToken,
}

impl SessionField {
    pub(crate) const ALL: [Self; 6] = [
        Self::HomeDc,
        Self::SelfUser,
        Self::UpdateState,
        Self::DcOptions,
        Self::TakeoutId,
        Self::LoginToken,
    ];

    pub(crate) fn key(self) -> &'static [u8] {
        match self {
            Self::HomeDc => b"home_dc",
            Self::SelfUser => b"self_user",
            Self::UpdateState => b"update_state",
            Self::DcOptions => b"dc_options",
            Self::TakeoutId => b"takeout_id",
            Self::LoginToken => b"login_token",
        }
    }

    pub(crate) fn from_key(key: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.key() == key)
    }

    pub(crate) fn sealed(self) -> bool {
        matches!(self, Self::LoginToken)
    }
}

/// Keys changed in memory since the last commit.
#[derive(Default)]
pub(crate) struct DirtyKeys {
    pub(crate) session: HashSet<SessionField>,
    pub(crate) dcs: HashSet<i32>,
    pub(crate) channels: HashSet<i64>,
    pub(crate) peers: HashSet<i64>,
    pub(crate) files: HashSet<SentFileKey>,
}

impl DirtyKeys {
    pub(crate) fn cache_len(&self) -> usize {
        self.peers.len().saturating_add(self.files.len())
    }

    fn merge(&mut self, other: Self) {
        self.session.extend(other.session);
        self.dcs.extend(other.dcs);
        self.channels.extend(other.channels);
        self.peers.extend(other.peers);
        self.files.extend(other.files);
    }
}

/// Dirty tracking; disabled for the memory-only store.
pub(crate) struct Dirty {
    enabled: bool,
    pub(crate) keys: DirtyKeys,
}

impl Dirty {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            keys: DirtyKeys::default(),
        }
    }

    pub(crate) fn session(&mut self, field: SessionField) {
        if self.enabled {
            self.keys.session.insert(field);
        }
    }

    pub(crate) fn dc(&mut self, dc_id: i32) {
        if self.enabled {
            self.keys.dcs.insert(dc_id);
        }
    }

    pub(crate) fn channel(&mut self, id: i64) {
        if self.enabled {
            self.keys.channels.insert(id);
        }
    }

    pub(crate) fn peer(&mut self, marked: i64) {
        if self.enabled {
            self.keys.peers.insert(marked);
        }
    }

    pub(crate) fn file(&mut self, key: SentFileKey) {
        if self.enabled {
            self.keys.files.insert(key);
        }
    }

    pub(crate) fn restore(&mut self, keys: DirtyKeys) {
        if self.enabled {
            self.keys.merge(keys);
        }
    }
}

/// The peer cache with username and phone indexes.
pub(crate) struct PeerTable {
    entries: LruMap<i64, PeerEntry>,
    by_username: HashMap<String, i64>,
    by_phone: HashMap<String, i64>,
}

impl PeerTable {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: LruMap::new(capacity),
            by_username: HashMap::new(),
            by_phone: HashMap::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&self, marked: i64) -> Option<&PeerEntry> {
        self.entries.get(&marked)
    }

    pub(crate) fn by_username(&self, username: &str) -> Option<&PeerEntry> {
        let id = self.by_username.get(username)?;
        self.entries.get(id)
    }

    pub(crate) fn by_phone(&self, phone: &str) -> Option<&PeerEntry> {
        let id = self.by_phone.get(phone)?;
        self.entries.get(id)
    }

    /// Exact display-name match among addressable entries; the lowest marked id wins (the first
    /// row in rowid order of a `.session` file).
    pub(crate) fn by_name(&self, name: &str) -> Option<&PeerEntry> {
        let (id, _) = self
            .entries
            .iter()
            .filter(|(_, e)| e.name.as_deref() == Some(name) && e.input_peer().is_some())
            .min_by_key(|(id, _)| **id)?;
        self.entries.get(id)
    }

    fn unindex(&mut self, marked: i64) {
        let Some(old) = self.entries.peek(&marked) else {
            return;
        };
        let usernames = old.usernames.clone();
        let phone = old.phone.clone();
        for username in usernames {
            if self.by_username.get(&username) == Some(&marked) {
                self.by_username.remove(&username);
            }
        }
        if let Some(phone) = phone
            && self.by_phone.get(&phone) == Some(&marked)
        {
            self.by_phone.remove(&phone);
        }
    }

    /// Inserts or replaces an entry without enforcing the capacity.
    ///
    /// Rules: a `min` entry never replaces a full one; an entry without an access hash keeps the
    /// hash already known; a username or phone moves to the newest writer and is removed from
    /// the entry that had it before.
    pub(crate) fn upsert(&mut self, mut entry: PeerEntry, dirty: &mut Dirty) {
        let marked = entry.marked_id();
        if let Some(existing) = self.entries.peek(&marked) {
            if entry.min && !existing.min {
                self.entries.touch(&marked);
                return;
            }
            if entry.access_hash.is_none() && entry.kind != PeerKind::Chat {
                entry.access_hash = existing.access_hash;
                entry.min = existing.min;
            }
        }
        self.unindex(marked);
        for username in &entry.usernames {
            if let Some(prev) = self.by_username.insert(username.clone(), marked)
                && prev != marked
                && let Some(prev_entry) = self.entries.peek_mut(&prev)
            {
                prev_entry.usernames.retain(|u| u != username);
                dirty.peer(prev);
            }
        }
        if let Some(phone) = &entry.phone
            && let Some(prev) = self.by_phone.insert(phone.clone(), marked)
            && prev != marked
            && let Some(prev_entry) = self.entries.peek_mut(&prev)
        {
            prev_entry.phone = None;
            dirty.peer(prev);
        }
        self.entries.insert(marked, entry);
        dirty.peer(marked);
    }

    pub(crate) fn remove(&mut self, marked: i64, dirty: &mut Dirty) -> bool {
        self.unindex(marked);
        let removed = self.entries.remove(&marked).is_some();
        if removed {
            dirty.peer(marked);
        }
        removed
    }

    /// Evicts least recently used entries over capacity; `protect` is never evicted.
    pub(crate) fn enforce_capacity(&mut self, protect: Option<i64>, dirty: &mut Dirty) -> usize {
        let evicted = self.entries.evict_over_capacity(|id| Some(*id) == protect);
        for (marked, entry) in &evicted {
            for username in &entry.usernames {
                if self.by_username.get(username) == Some(marked) {
                    self.by_username.remove(username);
                }
            }
            if let Some(phone) = &entry.phone
                && self.by_phone.get(phone) == Some(marked)
            {
                self.by_phone.remove(phone);
            }
            dirty.peer(*marked);
        }
        evicted.len()
    }

    pub(crate) fn peek(&self, marked: i64) -> Option<&PeerEntry> {
        self.entries.peek(&marked)
    }

    pub(crate) fn marked_ids(&self) -> Vec<i64> {
        self.entries.iter().map(|(k, _)| *k).collect()
    }
}

/// Everything the store keeps in memory.
pub(crate) struct Tables {
    pub(crate) home_dc: Option<i32>,
    pub(crate) dcs: HashMap<i32, DcAuth>,
    pub(crate) dc_options: Vec<DcOption>,
    pub(crate) self_user: Option<SelfUser>,
    pub(crate) update_state: Option<UpdateState>,
    pub(crate) channels: HashMap<i64, i32>,
    pub(crate) takeout_id: Option<i64>,
    pub(crate) login_token: Option<LoginToken>,
    pub(crate) peers: PeerTable,
    pub(crate) files: LruMap<SentFileKey, (SentFile, i64)>,
    pub(crate) dirty: Dirty,
}

/// One record to write (`Some`) or delete (`None`).
pub(crate) struct Put {
    pub(crate) table: TableId,
    pub(crate) key: Vec<u8>,
    pub(crate) value: Option<Zeroizing<Vec<u8>>>,
    pub(crate) sealed: bool,
}

/// Records taken from memory for one commit, plus the keys to mark dirty again if it fails.
pub(crate) struct Taken {
    pub(crate) puts: Vec<Put>,
    pub(crate) keys: DirtyKeys,
}

impl Tables {
    pub(crate) fn new(peer_capacity: usize, file_capacity: usize, persistent: bool) -> Self {
        Self {
            home_dc: None,
            dcs: HashMap::new(),
            dc_options: Vec::new(),
            self_user: None,
            update_state: None,
            channels: HashMap::new(),
            takeout_id: None,
            login_token: None,
            peers: PeerTable::new(peer_capacity),
            files: LruMap::new(file_capacity),
            dirty: Dirty::new(persistent),
        }
    }

    pub(crate) fn self_marked_id(&self) -> Option<i64> {
        self.self_user.map(|u| u.id)
    }

    pub(crate) fn upsert_peer(&mut self, entry: PeerEntry) {
        let protect = self.self_marked_id();
        self.peers.upsert(entry, &mut self.dirty);
        self.peers.enforce_capacity(protect, &mut self.dirty);
    }

    /// Adds a peer read from disk; capacity is enforced once loading is done.
    pub(crate) fn upsert_peer_loaded(&mut self, entry: PeerEntry) {
        self.peers.upsert(entry, &mut self.dirty);
    }

    /// Turns on dirty tracking and trims both caches to capacity, so entries dropped here are
    /// also deleted from disk by the next commit.
    pub(crate) fn finish_load(&mut self) -> usize {
        self.dirty = Dirty::new(true);
        let protect = self.self_marked_id();
        let mut evicted = self.peers.enforce_capacity(protect, &mut self.dirty);
        for (key, _) in self.files.evict_over_capacity(|_| false) {
            self.dirty.file(key);
            evicted = evicted.saturating_add(1);
        }
        evicted
    }

    pub(crate) fn put_file(&mut self, key: SentFileKey, file: SentFile, date: i64) {
        self.files.insert(key, (file, date));
        self.dirty.file(key);
        for (evicted, _) in self.files.evict_over_capacity(|_| false) {
            self.dirty.file(evicted);
        }
    }

    /// Encodes every dirty record from the current memory state and clears the dirty set.
    pub(crate) fn take(&mut self) -> Taken {
        let keys = std::mem::take(&mut self.dirty.keys);
        let mut puts = Vec::new();
        let mut push = |table,
                        key: Vec<u8>,
                        value: Option<Result<Zeroizing<Vec<u8>>, _>>,
                        sealed| {
            let value = match value {
                None => None,
                Some(Ok(v)) => Some(v),
                Some(Err(e)) => {
                    tracing::warn!(table = ?table, error = %e, "skipping a record that cannot be encoded");
                    return;
                }
            };
            puts.push(Put {
                table,
                key,
                value,
                sealed,
            });
        };
        for &field in &keys.session {
            let value = match field {
                SessionField::HomeDc => self.home_dc.map(|v| Ok(codec::encode_i32(v))),
                SessionField::SelfUser => self.self_user.map(|v| Ok(codec::encode_self(v))),
                SessionField::UpdateState => {
                    self.update_state.map(|v| Ok(codec::encode_update_state(v)))
                }
                SessionField::DcOptions => Some(codec::encode_dc_options(&self.dc_options)),
                SessionField::TakeoutId => self.takeout_id.map(|v| Ok(codec::encode_i64(v))),
                SessionField::LoginToken => {
                    self.login_token.as_ref().map(codec::encode_login_token)
                }
            };
            push(
                TableId::Session,
                field.key().to_vec(),
                value,
                field.sealed(),
            );
        }
        for &dc_id in &keys.dcs {
            let value = self.dcs.get(&dc_id).map(codec::encode_dc);
            push(TableId::Auth, dc_id.to_le_bytes().to_vec(), value, true);
        }
        for &id in &keys.channels {
            let value = self
                .channels
                .get(&id)
                .map(|&pts| Ok(codec::encode_i32(pts)));
            push(TableId::Channels, id.to_le_bytes().to_vec(), value, false);
        }
        for &marked in &keys.peers {
            let value = self.peers.peek(marked).map(codec::encode_peer);
            push(TableId::Peers, marked.to_le_bytes().to_vec(), value, false);
        }
        for key in &keys.files {
            let value = self
                .files
                .peek(key)
                .map(|&(file, date)| Ok(codec::encode_sent_file(file, date)));
            push(
                TableId::Files,
                codec::sent_file_key(key).to_vec(),
                value,
                false,
            );
        }
        Taken { puts, keys }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recently_used() {
        let mut map = LruMap::new(3);
        map.insert(1, "a");
        map.insert(2, "b");
        map.insert(3, "c");
        assert!(map.get(&1).is_some());
        map.insert(4, "d");
        let evicted = map.evict_over_capacity(|_| false);
        assert_eq!(evicted, vec![(2, "b")]);
        assert_eq!(map.len(), 3);
        // Protected keys survive even when they are the oldest.
        map.insert(5, "e");
        let evicted = map.evict_over_capacity(|k| *k == 3);
        assert_eq!(evicted, vec![(1, "a")]);
    }

    #[test]
    fn large_capacity_evicts_in_batches() {
        let mut map = LruMap::new(640);
        for i in 0..641 {
            map.insert(i, ());
        }
        let evicted = map.evict_over_capacity(|_| false);
        // Down to capacity minus 1/64 of it in one go: the oldest eleven.
        assert_eq!(evicted.len(), 11);
        assert!(evicted.iter().all(|(k, ())| *k < 11));
    }

    #[test]
    fn usernames_and_phones_move_to_the_newest_owner() {
        let mut table = PeerTable::new(10);
        let mut dirty = Dirty::new(true);
        table.upsert(PeerEntry::channel(1, 1).with_username("shared"), &mut dirty);
        table.upsert(
            PeerEntry::user(2, 2)
                .with_username("shared")
                .with_phone("123"),
            &mut dirty,
        );
        assert_eq!(table.by_username("shared").unwrap().id, 2);
        assert_eq!(
            table.peek(-1_000_000_000_001).unwrap().usernames,
            Vec::<String>::new()
        );
        table.upsert(PeerEntry::user(3, 3).with_phone("123"), &mut dirty);
        assert_eq!(table.by_phone("123").unwrap().id, 3);
        assert_eq!(table.peek(2).unwrap().phone, None);
        // Re-writing an entry without the username drops the index entry.
        table.upsert(PeerEntry::user(2, 2), &mut dirty);
        assert!(table.by_username("shared").is_none());
    }

    #[test]
    fn min_never_overwrites_full_entry() {
        let mut table = PeerTable::new(10);
        let mut dirty = Dirty::new(true);
        table.upsert(PeerEntry::user(7, 70), &mut dirty);
        table.upsert(PeerEntry::user(7, 99).as_min(), &mut dirty);
        assert_eq!(table.peek(7).unwrap().access_hash, Some(70));
        assert!(!table.peek(7).unwrap().min);
        // A min entry on its own is stored but not addressable.
        table.upsert(PeerEntry::user(8, 80).as_min(), &mut dirty);
        assert!(table.peek(8).unwrap().input_peer().is_none());
        // A full entry replaces a min one.
        table.upsert(PeerEntry::user(8, 81), &mut dirty);
        assert_eq!(table.peek(8).unwrap().access_hash, Some(81));
        // An entry without a hash keeps the known one.
        let mut no_hash = PeerEntry::user(7, 0);
        no_hash.access_hash = None;
        table.upsert(no_hash.with_name("Seven"), &mut dirty);
        assert_eq!(table.peek(7).unwrap().access_hash, Some(70));
        assert_eq!(table.peek(7).unwrap().name.as_deref(), Some("Seven"));
    }
}
