//! Update ordering: pts/qts/seq tracking, gap detection and difference handling.
//!
//! [`MessageBox`] tracks pts/qts/seq per entry and fetches differences on gaps. Deadlines are
//! reset for every entry that received updates, and updates of the entry being diffed are passed
//! through instead of dropped. It is pure logic: time comes in as `Instant`s and requests go out
//! as values for the caller to send.

mod adapt;
mod pts;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use tl_api::{enums, functions, types};

pub use adapt::{Combined, Item, adapt, affected};
pub use pts::{Entry, PtsInfo};

/// Wait before a pts gap turns into a difference request.
pub const POSSIBLE_GAP_TIMEOUT: Duration = Duration::from_millis(500);
/// Idle time after which an entry is checked with a difference request.
pub const NO_UPDATES_TIMEOUT: Duration = Duration::from_mins(15);
/// `getChannelDifference` limit for bots.
pub const BOT_CHANNEL_DIFF_LIMIT: i32 = 100_000;
/// `getChannelDifference` limit for users.
pub const USER_CHANNEL_DIFF_LIMIT: i32 = 100;

/// Updates could not be applied in order; a difference must be fetched first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("update gap")]
pub struct Gap;

/// Account-wide update state, as stored with the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdateState {
    /// Common pts.
    pub pts: i32,
    /// Secret chats and bot qts.
    pub qts: i32,
    /// Date of the last applied update.
    pub date: i32,
    /// Last applied seq.
    pub seq: i32,
}

/// Updates ready for dispatch, with the users and chats they mention.
#[derive(Debug, Default, Clone)]
pub struct Batch {
    /// Updates in order.
    pub updates: Vec<Item>,
    /// Users mentioned.
    pub users: Vec<enums::User>,
    /// Chats mentioned.
    pub chats: Vec<enums::Chat>,
}

/// Why a channel difference ended without data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelDiffEnd {
    /// Try again later from the same pts.
    TemporaryServerIssues,
    /// We can no longer see the channel; forget it.
    Banned,
}

#[derive(Debug, Clone, Copy)]
struct State {
    pts: i32,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct PossibleGap {
    deadline: Instant,
    updates: Vec<Item>,
}

/// Tracks pts/qts/seq for the account and every channel.
#[derive(Debug, Clone)]
pub struct MessageBox {
    map: HashMap<Entry, State>,
    date: i32,
    seq: i32,
    possible_gaps: HashMap<Entry, PossibleGap>,
    getting_diff_for: HashSet<Entry>,
    /// Entry whose difference is being applied right now; its updates are authoritative.
    applying_diff_for: Option<Entry>,
}

impl Default for MessageBox {
    fn default() -> Self {
        Self::new()
    }
}

fn later(now: Instant, d: Duration) -> Instant {
    now.checked_add(d).unwrap_or(now)
}

/// Sort key used before applying: `pts - pts_count`.
fn sort_key(item: &Item) -> i32 {
    PtsInfo::of(item).map_or(0, |p| p.pts.saturating_sub(p.count))
}

impl MessageBox {
    /// An empty box (nothing known yet).
    #[must_use]
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            date: 1,
            seq: 0,
            possible_gaps: HashMap::new(),
            getting_diff_for: HashSet::new(),
            applying_diff_for: None,
        }
    }

    /// Restores saved state.
    pub fn load(&mut self, state: UpdateState, channels: &[(i64, i32)], now: Instant) {
        let deadline = later(now, NO_UPDATES_TIMEOUT);
        self.map.clear();
        self.possible_gaps.clear();
        self.getting_diff_for.clear();
        if state.pts != 0 {
            self.map.insert(
                Entry::Account,
                State {
                    pts: state.pts,
                    deadline,
                },
            );
        }
        if state.qts != 0 {
            self.map.insert(
                Entry::Secret,
                State {
                    pts: state.qts,
                    deadline,
                },
            );
        }
        for &(id, pts) in channels {
            self.map.insert(Entry::Channel(id), State { pts, deadline });
        }
        self.date = state.date;
        self.seq = state.seq;
    }

    /// State to persist: account state and channel pts.
    #[must_use]
    pub fn session_state(&self) -> (UpdateState, Vec<(i64, i32)>) {
        let pts = |e: Entry| self.map.get(&e).map_or(0, |s| s.pts);
        let mut channels: Vec<(i64, i32)> = self
            .map
            .iter()
            .filter_map(|(e, s)| match e {
                Entry::Channel(id) => Some((*id, s.pts)),
                _ => None,
            })
            .collect();
        channels.sort_unstable();
        (
            UpdateState {
                pts: pts(Entry::Account),
                qts: pts(Entry::Secret),
                date: self.date,
                seq: self.seq,
            },
            channels,
        )
    }

    /// Whether the account state is unknown (fetch it with `updates.getState`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.map.contains_key(&Entry::Account)
    }

    /// Sets the account state (from `updates.getState` or a difference).
    pub fn set_state(&mut self, state: &types::updates::State, reset: bool, now: Instant) {
        let deadline = later(now, NO_UPDATES_TIMEOUT);
        for (entry, value) in [(Entry::Account, state.pts), (Entry::Secret, state.qts)] {
            if value != 0 || !reset {
                self.map
                    .entry(entry)
                    .and_modify(|s| s.pts = value)
                    .or_insert(State {
                        pts: value,
                        deadline,
                    });
            } else {
                self.map.remove(&entry);
            }
        }
        self.date = state.date;
        self.seq = state.seq;
    }

    /// Records a channel's pts if it is not known yet (from dialogs).
    pub fn try_set_channel_state(&mut self, channel_id: i64, pts: i32, now: Instant) {
        self.map.entry(Entry::Channel(channel_id)).or_insert(State {
            pts,
            deadline: later(now, NO_UPDATES_TIMEOUT),
        });
    }

    /// Channel ids being tracked.
    pub fn channels(&self) -> impl Iterator<Item = i64> + '_ {
        self.map.keys().filter_map(|e| match e {
            Entry::Channel(id) => Some(*id),
            _ => None,
        })
    }

    /// Marks an entry for a difference. No-op for unknown entries.
    pub fn try_begin_get_diff(&mut self, entry: Entry) {
        if self.map.contains_key(&entry) {
            self.getting_diff_for.insert(entry);
            self.possible_gaps.remove(&entry);
        }
    }

    fn end_get_diff(&mut self, entry: Entry, now: Instant) {
        self.getting_diff_for.remove(&entry);
        self.reset_deadline(entry, later(now, NO_UPDATES_TIMEOUT));
        self.possible_gaps.remove(&entry);
    }

    fn reset_deadline(&mut self, entry: Entry, deadline: Instant) {
        if let Some(s) = self.map.get_mut(&entry) {
            s.deadline = deadline;
        }
    }

    /// When the caller should next call [`Self::check_deadlines`]. Entries whose deadline
    /// passed are marked for a difference.
    pub fn check_deadlines(&mut self, now: Instant) -> Instant {
        if !self.getting_diff_for.is_empty() {
            return now;
        }
        let mut deadline = later(now, NO_UPDATES_TIMEOUT);
        if let Some(gap) = self.possible_gaps.values().map(|g| g.deadline).min() {
            deadline = deadline.min(gap);
        } else if let Some(entry) = self.map.values().map(|s| s.deadline).min() {
            deadline = deadline.min(entry);
        }
        if now >= deadline {
            let gaps: Vec<Entry> = self
                .possible_gaps
                .iter()
                .filter(|(_, g)| g.deadline <= now)
                .map(|(e, _)| *e)
                .collect();
            let idle: Vec<Entry> = self
                .map
                .iter()
                .filter(|(_, s)| s.deadline <= now)
                .map(|(e, _)| *e)
                .collect();
            for e in gaps.into_iter().chain(idle) {
                self.getting_diff_for.insert(e);
                self.possible_gaps.remove(&e);
            }
        }
        deadline
    }

    /// Applies one `Updates` container.
    ///
    /// # Errors
    /// [`Gap`] when updates are missing; the affected entry is marked for a difference.
    pub fn process_updates(&mut self, combined: Combined, now: Instant) -> Result<Batch, Gap> {
        let Combined {
            updates,
            users,
            chats,
            date,
            seq_start,
            seq,
            self_outgoing,
        } = combined;
        let Some(date) = date else {
            self.try_begin_get_diff(Entry::Account);
            return Err(Gap);
        };
        if seq_start != 0 {
            let expected = self.seq.saturating_add(1);
            if expected > seq_start {
                return Ok(Batch {
                    updates: Vec::new(),
                    users,
                    chats,
                });
            }
            if expected < seq_start {
                self.try_begin_get_diff(Entry::Account);
                return Err(Gap);
            }
        }

        let mut updates = updates;
        updates.sort_by_key(sort_key);
        let mut touched = HashSet::new();
        let mut result: Vec<Item> = Vec::with_capacity(updates.len());
        for u in updates {
            if let Some(u) = self.apply_pts_info(u, Some(&mut touched), now) {
                result.push(u);
            }
        }
        let deadline = later(now, NO_UPDATES_TIMEOUT);
        for e in touched {
            self.reset_deadline(e, deadline);
        }

        // Answers to our own requests are tracked but not handed out. Updates they release from
        // a possible gap came from the server, so those are.
        let applied_any = !result.is_empty();
        if self_outgoing {
            result.clear();
        }
        if !self.possible_gaps.is_empty() {
            let entries: Vec<Entry> = self.possible_gaps.keys().copied().collect();
            for entry in entries {
                let Some(mut gap) = self.possible_gaps.remove(&entry) else {
                    continue;
                };
                let mut pending = std::mem::take(&mut gap.updates);
                pending.sort_by_key(sort_key);
                self.possible_gaps.insert(entry, gap);
                for u in pending {
                    if let Some(u) = self.apply_pts_info(u, None, now) {
                        result.push(u);
                    }
                }
            }
            self.possible_gaps.retain(|_, g| !g.updates.is_empty());
        }

        if (applied_any || !result.is_empty()) && self.possible_gaps.is_empty() {
            if date != 0 {
                self.date = date;
            }
            if seq != 0 {
                self.seq = seq;
            }
        }
        Ok(Batch {
            updates: result,
            users,
            chats,
        })
    }

    fn apply_pts_info(
        &mut self,
        item: Item,
        touched: Option<&mut HashSet<Entry>>,
        now: Instant,
    ) -> Option<Item> {
        if let Item::Update(enums::Update::ChannelTooLong(u)) = &item {
            self.try_begin_get_diff(Entry::Channel(u.channel_id));
            return None;
        }
        let Some(info) = PtsInfo::of(&item) else {
            return Some(item);
        };
        if let Some(t) = touched {
            t.insert(info.entry);
        }
        if self.applying_diff_for == Some(info.entry) {
            // Part of the difference being applied: already ordered by the server.
            return Some(item);
        }
        if self.getting_diff_for.contains(&info.entry) {
            return None;
        }
        if let Some(local) = self.map.get(&info.entry) {
            let next = local.pts.saturating_add(info.count);
            if next > info.pts {
                return None;
            }
            if next < info.pts {
                self.possible_gaps
                    .entry(info.entry)
                    .or_insert_with(|| PossibleGap {
                        deadline: later(now, POSSIBLE_GAP_TIMEOUT),
                        updates: Vec::new(),
                    })
                    .updates
                    .push(item);
                return None;
            }
        }
        if let Some(s) = self.map.get_mut(&info.entry) {
            s.pts = info.pts;
        } else {
            let first = if info.count == 0 {
                info.pts.saturating_sub(1)
            } else {
                info.pts
            };
            self.map.insert(
                info.entry,
                State {
                    pts: first.max(1),
                    deadline: later(now, NO_UPDATES_TIMEOUT),
                },
            );
        }
        Some(item)
    }

    // ---------------------------------------------------------------------------------------
    // Account difference
    // ---------------------------------------------------------------------------------------

    /// The `updates.getDifference` request to send, if the account needs one.
    #[must_use]
    pub fn get_difference(&self) -> Option<functions::updates::GetDifference> {
        let wanted = self.getting_diff_for.contains(&Entry::Account)
            || self.getting_diff_for.contains(&Entry::Secret);
        let account = self.map.get(&Entry::Account)?;
        wanted.then(|| functions::updates::GetDifference {
            pts: account.pts,
            pts_limit: None,
            pts_total_limit: None,
            date: self.date,
            qts: self.map.get(&Entry::Secret).map_or(0, |s| s.pts),
            qts_limit: None,
        })
    }

    /// Applies an `updates.Difference`. Returns the updates it contained.
    pub fn apply_difference(&mut self, diff: enums::updates::Difference, now: Instant) -> Batch {
        let (batch, finished) = match diff {
            enums::updates::Difference::Empty(d) => {
                self.date = d.date;
                self.seq = d.seq;
                (Batch::default(), true)
            }
            enums::updates::Difference::Difference(d) => {
                let d = *d;
                let state = state_of(&d.state);
                let state = state.as_ref();
                (
                    self.apply_difference_type(
                        state,
                        d.new_messages,
                        d.new_encrypted_messages,
                        d.other_updates,
                        d.users,
                        d.chats,
                        now,
                    ),
                    true,
                )
            }
            enums::updates::Difference::Slice(d) => {
                let d = *d;
                let state = state_of(&d.intermediate_state);
                let state = state.as_ref();
                (
                    self.apply_difference_type(
                        state,
                        d.new_messages,
                        d.new_encrypted_messages,
                        d.other_updates,
                        d.users,
                        d.chats,
                        now,
                    ),
                    false,
                )
            }
            enums::updates::Difference::TooLong(d) => {
                if let Some(s) = self.map.get_mut(&Entry::Account) {
                    s.pts = d.pts;
                }
                (Batch::default(), true)
            }
            _ => (Batch::default(), true),
        };
        if finished {
            self.end_difference(now);
        }
        batch
    }

    /// Ends the account difference without data (after an error); it is retried at the next
    /// gap or timeout.
    pub fn end_difference(&mut self, now: Instant) {
        for e in [Entry::Account, Entry::Secret] {
            if self.getting_diff_for.contains(&e) {
                self.end_get_diff(e, now);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_difference_type(
        &mut self,
        state: Option<&types::updates::State>,
        new_messages: Vec<enums::Message>,
        new_encrypted: Vec<enums::EncryptedMessage>,
        other_updates: Vec<enums::Update>,
        users: Vec<enums::User>,
        chats: Vec<enums::Chat>,
        now: Instant,
    ) -> Batch {
        if let Some(state) = state {
            self.set_state(state, false, now);
        }
        let combined = Combined {
            updates: other_updates.into_iter().map(Item::Update).collect(),
            users: Vec::new(),
            chats: Vec::new(),
            date: Some(0),
            seq_start: 0,
            seq: 0,
            self_outgoing: false,
        };
        self.applying_diff_for = Some(Entry::Account);
        let mut updates = self
            .process_updates(combined, now)
            .map_or_default(|b| b.updates);
        self.applying_diff_for = None;
        updates.extend(new_messages.into_iter().map(|message| {
            Item::Update(enums::Update::NewMessage(Box::new(
                types::UpdateNewMessage {
                    message,
                    pts: 0,
                    pts_count: 0,
                },
            )))
        }));
        updates.extend(new_encrypted.into_iter().map(|message| {
            Item::Update(enums::Update::NewEncryptedMessage(Box::new(
                types::UpdateNewEncryptedMessage { message, qts: 0 },
            )))
        }));
        Batch {
            updates,
            users,
            chats,
        }
    }

    // ---------------------------------------------------------------------------------------
    // Channel difference
    // ---------------------------------------------------------------------------------------

    /// The next `updates.getChannelDifference` to send. `access_hash` looks up channels; an
    /// unknown channel is forgotten (its next update seeds it again).
    pub fn get_channel_difference(
        &mut self,
        access_hash: impl Fn(i64) -> Option<i64>,
        self_bot: bool,
        now: Instant,
    ) -> Option<(i64, functions::updates::GetChannelDifference)> {
        loop {
            let id = self.getting_diff_for.iter().find_map(|e| match e {
                Entry::Channel(id) => Some(*id),
                _ => None,
            })?;
            let entry = Entry::Channel(id);
            let Some(state) = self.map.get(&entry).copied() else {
                self.getting_diff_for.remove(&entry);
                continue;
            };
            let Some(hash) = access_hash(id) else {
                self.end_get_diff(entry, now);
                self.map.remove(&entry);
                continue;
            };
            return Some((
                id,
                functions::updates::GetChannelDifference {
                    force: false,
                    channel: enums::InputChannel::InputChannel(Box::new(types::InputChannel {
                        channel_id: id,
                        access_hash: hash,
                    })),
                    filter: enums::ChannelMessagesFilter::Empty,
                    pts: state.pts,
                    limit: if self_bot {
                        BOT_CHANNEL_DIFF_LIMIT
                    } else {
                        USER_CHANNEL_DIFF_LIMIT
                    },
                },
            ));
        }
    }

    /// Applies an `updates.ChannelDifference` for `channel_id`.
    pub fn apply_channel_difference(
        &mut self,
        channel_id: i64,
        diff: enums::updates::ChannelDifference,
        now: Instant,
    ) -> Batch {
        let entry = Entry::Channel(channel_id);
        self.possible_gaps.remove(&entry);
        match diff {
            enums::updates::ChannelDifference::Empty(d) => {
                self.end_get_diff(entry, now);
                if let Some(s) = self.map.get_mut(&entry) {
                    s.pts = d.pts;
                }
                Batch::default()
            }
            enums::updates::ChannelDifference::TooLong(d) => {
                let d = *d;
                if let enums::Dialog::Dialog(dialog) = &d.dialog
                    && let Some(pts) = dialog.pts
                    && let Some(s) = self.map.get_mut(&entry)
                {
                    s.pts = pts;
                }
                let timeout = d
                    .timeout
                    .and_then(|t| u64::try_from(t).ok())
                    .map(Duration::from_secs);
                // The server sends only the latest messages here; handing out a partial history
                // would be misleading, so nothing is returned and the difference ends.
                self.getting_diff_for.remove(&entry);
                self.reset_deadline(entry, later(now, timeout.unwrap_or(NO_UPDATES_TIMEOUT)));
                Batch {
                    updates: Vec::new(),
                    users: d.users,
                    chats: d.chats,
                }
            }
            enums::updates::ChannelDifference::ChannelDifference(d) => {
                let d = *d;
                if d.r#final {
                    self.getting_diff_for.remove(&entry);
                }
                if let Some(s) = self.map.get_mut(&entry) {
                    s.pts = d.pts;
                }
                let combined = Combined {
                    updates: d.other_updates.into_iter().map(Item::Update).collect(),
                    users: Vec::new(),
                    chats: Vec::new(),
                    date: Some(0),
                    seq_start: 0,
                    seq: 0,
                    self_outgoing: false,
                };
                self.applying_diff_for = Some(entry);
                let mut updates = self
                    .process_updates(combined, now)
                    .map_or_default(|b| b.updates);
                self.applying_diff_for = None;
                updates.extend(d.new_messages.into_iter().map(|message| {
                    Item::Update(enums::Update::NewChannelMessage(Box::new(
                        types::UpdateNewChannelMessage {
                            message,
                            pts: 0,
                            pts_count: 0,
                        },
                    )))
                }));
                self.reset_deadline(entry, later(now, NO_UPDATES_TIMEOUT));
                Batch {
                    updates,
                    users: d.users,
                    chats: d.chats,
                }
            }
            _ => {
                self.end_get_diff(entry, now);
                Batch::default()
            }
        }
    }

    /// Ends a channel difference that failed.
    pub fn end_channel_difference(&mut self, channel_id: i64, why: ChannelDiffEnd, now: Instant) {
        let entry = Entry::Channel(channel_id);
        self.possible_gaps.remove(&entry);
        self.end_get_diff(entry, now);
        if why == ChannelDiffEnd::Banned {
            self.map.remove(&entry);
        }
    }
}

fn state_of(s: &enums::updates::State) -> Option<types::updates::State> {
    match s {
        enums::updates::State::State(s) => Some((**s).clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
