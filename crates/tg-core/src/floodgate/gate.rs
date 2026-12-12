//! Proactive rate limiting per account, category and peer.
//!
//! Telegram publishes no quotas; the category values are guardrails calibrated against
//! observed production behaviour: history is a high-volume read path, admin and
//! channel-lifecycle calls are sparse writes.

use std::collections::VecDeque;

use foldhash::fast::RandomState;
use hashbrown::HashMap;
use indexmap::IndexMap;

use super::clock::{Clock, Jitter, SplitMixJitter, SystemClock};
use super::error::FloodgateError;
use super::limiter::{RateLimitSpec, ResolveRateLimiter};

/// Flood waits up to this many seconds are Telegram's normal pacing and do not escalate the
/// backoff or trip the breaker on their own.
pub const TRANSIENT_FLOOD_WAIT_MAX_SEC: f64 = 60.0;

/// Calls one dialog sweep (initial pass plus resumptions) may make per minute.
pub const DIALOG_SWEEP_MAX_CALLS: usize = 12;

/// Safety budget for the paginated requests inside one logical dialogs operation.
pub const DIALOG_PAGE_MAX_CALLS: usize = 1000;

/// Fallback bucket for unknown categories: 1000 calls per minute.
pub const DEFAULT_SPEC: RateLimitSpec = RateLimitSpec::new(1000, 60.0);
/// `messages.getDialogs` warm-up: one per minute.
pub const DIALOGS_SPEC: RateLimitSpec = RateLimitSpec::new(1, 60.0);
/// A resumable dialog sweep.
pub const DIALOG_SWEEP_SPEC: RateLimitSpec = RateLimitSpec::new(DIALOG_SWEEP_MAX_CALLS, 60.0);
/// Pages inside one dialogs operation.
pub const DIALOG_PAGE_SPEC: RateLimitSpec = RateLimitSpec::new(DIALOG_PAGE_MAX_CALLS, 60.0);
/// `messages.getHistory`: 30 per ~30 s observed, kept 20% below.
pub const HISTORY_SPEC: RateLimitSpec = RateLimitSpec::new(24, 30.0);
/// Admin actions.
pub const ADMIN_ACTION_SPEC: RateLimitSpec = RateLimitSpec::new(10, 60.0);
/// Sends and other message writes.
pub const SEND_SPEC: RateLimitSpec = RateLimitSpec::new(30, 60.0);
/// Channel create/join/leave/delete: 3 per 5 minutes and 12 per hour.
pub const CHANNEL_LIFECYCLE_SPEC: RateLimitSpec =
    RateLimitSpec::new(3, 300.0).with_sustained(12, 3600.0);
/// Sends into one private chat: about one per second, with a 0.15 s jitter.
pub const SEND_PEER_USER_SPEC: RateLimitSpec = RateLimitSpec::new(1, 1.1).with_jitter(0.15);
/// Sends into one channel.
pub const SEND_PEER_CHANNEL_SPEC: RateLimitSpec = RateLimitSpec::new(16, 60.0);
/// Sends into one basic group.
pub const SEND_PEER_CHAT_SPEC: RateLimitSpec = RateLimitSpec::new(16, 60.0);

/// Internal operation tags and their categories.
const OPERATION_CATEGORIES: &[(&str, &str)] = &[
    ("telegram_warm_dialog_cache", "dialogs"),
    ("telegram_stream_dialogs", "dialog_sweep"),
    ("telegram_resolve_entity", "resolve"),
    ("telegram_resolve_input_entity", "resolve"),
    ("telegram_stream_messages", "history"),
    ("telegram_edit_admin", "admin_action"),
    ("telegram_edit_permissions", "admin_action"),
    ("telegram_kick_participant", "admin_action"),
    ("telegram_edit_folder", "admin_action"),
    ("telegram_send_message", "send"),
    ("telegram_publish_files", "send"),
    ("telegram_edit_message", "send"),
    ("telegram_forward_messages", "send"),
    ("telegram_pin_message", "send"),
    ("telegram_send_reaction", "reaction"),
    ("telegram_create_channel", "channel_lifecycle"),
    ("telegram_update_channel_username", "channel_lifecycle"),
    ("telegram_join_channel", "channel_lifecycle"),
    ("telegram_import_chat_invite", "channel_lifecycle"),
    ("telegram_delete_channel", "channel_lifecycle"),
    ("telegram_delete_chat", "channel_lifecycle"),
];

/// Construction parameters of a [`RateLimitGate`].
#[derive(Debug, Clone, PartialEq)]
pub struct GateConfig {
    /// Category specs that replace or extend the built-in ones.
    pub category_limits: Vec<(String, RateLimitSpec)>,
    /// Per-peer specs keyed `<category>:<kind>` that replace or extend the built-in ones.
    pub peer_limits: Vec<(String, RateLimitSpec)>,
    /// Upper bound on live per-peer buckets; the least recently used one is evicted.
    pub peer_max_buckets: usize,
    /// Scale deferrals up after reported flood waits.
    pub flood_backoff: bool,
    /// Largest backoff multiplier (at least 1).
    pub flood_backoff_cap: f64,
    /// How long a reported flood keeps counting, in seconds (at least 1).
    pub flood_decay_sec: f64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            category_limits: Vec::new(),
            peer_limits: Vec::new(),
            peer_max_buckets: 4096,
            flood_backoff: false,
            flood_backoff_cap: 8.0,
            flood_decay_sec: 3600.0,
        }
    }
}

/// Live state of one category bucket for one account.
#[derive(Debug, Clone, PartialEq)]
pub struct CategorySnapshot {
    /// Calls per burst window.
    pub max_calls: usize,
    /// Burst window in seconds.
    pub window_sec: f64,
    /// Effective jitter in seconds.
    pub jitter_sec: f64,
    /// Calls in the burst window now.
    pub used: usize,
    /// Calls per sustained window, if the tier exists.
    pub sustained_max_calls: Option<usize>,
    /// Sustained window in seconds, if the tier exists.
    pub sustained_window_sec: Option<f64>,
}

/// Live state of one per-peer bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerSnapshot {
    /// Calls per window.
    pub max_calls: usize,
    /// Window in seconds.
    pub window_sec: f64,
    /// Effective jitter in seconds (applied before the flood multiplier).
    pub jitter_sec: f64,
    /// Calls in the window now.
    pub used: usize,
}

/// Gate state for one account, for health and debugging output.
#[derive(Debug, Clone, PartialEq)]
pub struct GateSnapshot {
    /// Whether the adaptive backoff is on.
    pub flood_backoff: bool,
    /// Current deferral multiplier.
    pub flood_multiplier: f64,
    /// Reported floods still inside the decay window.
    pub flood_events_in_window: usize,
    /// Category buckets in registration order.
    pub categories: Vec<(String, CategorySnapshot)>,
    /// Per-peer buckets of this account, keyed `<category>:<peer>`, least recent first.
    pub peer_buckets: Vec<(String, PeerSnapshot)>,
}

type PeerKey = (String, String, String);

/// Registry of independent sliding-window buckets keyed by account and category, plus
/// per-peer buckets and an adaptive flood backoff.
pub struct RateLimitGate {
    clock: Box<dyn Clock>,
    jitter: Box<dyn Jitter>,
    specs: IndexMap<String, RateLimitSpec, RandomState>,
    limiters: HashMap<String, ResolveRateLimiter, RandomState>,
    peer_specs: HashMap<String, RateLimitSpec, RandomState>,
    peer_max_buckets: usize,
    peer_buckets: IndexMap<PeerKey, ResolveRateLimiter, RandomState>,
    flood_backoff: bool,
    flood_backoff_cap: f64,
    flood_decay_sec: f64,
    flood_events: HashMap<String, VecDeque<f64>, RandomState>,
}

impl std::fmt::Debug for RateLimitGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitGate")
            .field("categories", &self.specs.keys().collect::<Vec<_>>())
            .field("peer_buckets", &self.peer_buckets.len())
            .field("flood_backoff", &self.flood_backoff)
            .finish_non_exhaustive()
    }
}

fn with_effective_jitter(spec: RateLimitSpec) -> RateLimitSpec {
    spec.with_jitter(spec.effective_jitter())
}

impl RateLimitGate {
    /// A gate on the system clock with random jitter.
    ///
    /// # Errors
    /// See [`RateLimitGate::with_sources`].
    pub fn new(config: GateConfig) -> Result<Self, FloodgateError> {
        Self::with_sources(
            config,
            Box::new(SystemClock::new()),
            Box::new(SplitMixJitter::from_entropy()),
        )
    }

    /// A gate with an injected clock and jitter source (one clock for the gate and every
    /// bucket, so deferrals are computed on a single timeline).
    ///
    /// # Errors
    /// [`FloodgateError`] for a backoff cap below 1, a decay below 1 second, or any invalid
    /// category or peer spec.
    pub fn with_sources(
        config: GateConfig,
        clock: Box<dyn Clock>,
        jitter: Box<dyn Jitter>,
    ) -> Result<Self, FloodgateError> {
        if config.flood_backoff_cap.is_nan() || config.flood_backoff_cap < 1.0 {
            return Err(FloodgateError::InvalidBackoffCap);
        }
        if config.flood_decay_sec.is_nan() || config.flood_decay_sec < 1.0 {
            return Err(FloodgateError::InvalidDecay);
        }
        let mut specs: IndexMap<String, RateLimitSpec, RandomState> = IndexMap::default();
        for (name, spec) in [
            ("dialogs", DIALOGS_SPEC),
            ("dialog_sweep", DIALOG_SWEEP_SPEC),
            ("dialogs_page", DIALOG_PAGE_SPEC),
            ("history", HISTORY_SPEC),
            ("admin_action", ADMIN_ACTION_SPEC),
            ("send", SEND_SPEC),
            ("channel_lifecycle", CHANNEL_LIFECYCLE_SPEC),
            ("default", DEFAULT_SPEC),
        ] {
            specs.insert(name.to_owned(), spec);
        }
        for (name, spec) in config.category_limits {
            specs.insert(name, spec);
        }
        let mut limiters = HashMap::default();
        for (name, spec) in &mut specs {
            *spec = with_effective_jitter(*spec);
            limiters.insert(name.clone(), ResolveRateLimiter::new(spec)?);
        }

        let mut peer_specs: HashMap<String, RateLimitSpec, RandomState> = HashMap::default();
        for (key, spec) in [
            ("send:user", SEND_PEER_USER_SPEC),
            ("send:channel", SEND_PEER_CHANNEL_SPEC),
            ("send:chat", SEND_PEER_CHAT_SPEC),
        ] {
            peer_specs.insert(key.to_owned(), spec);
        }
        for (key, spec) in config.peer_limits {
            peer_specs.insert(key, spec);
        }
        for (key, spec) in &mut peer_specs {
            *spec = with_effective_jitter(*spec);
            // Fail here like category specs do: a degenerate window found at request time
            // would have to fail inside try_acquire.
            if !(spec.window_sec.is_finite() && spec.window_sec > 0.0) {
                return Err(FloodgateError::InvalidPeerWindow { key: key.clone() });
            }
        }

        Ok(Self {
            clock,
            jitter,
            specs,
            limiters,
            peer_specs,
            peer_max_buckets: config.peer_max_buckets.max(1),
            peer_buckets: IndexMap::default(),
            flood_backoff: config.flood_backoff,
            flood_backoff_cap: config.flood_backoff_cap,
            flood_decay_sec: config.flood_decay_sec,
            flood_events: HashMap::default(),
        })
    }

    /// Category of an internal operation tag, including the decorated forms
    /// (`<caller>_warm_dialog_cache`, `<caller>_stream_dialogs`).
    #[must_use]
    pub fn category_for(operation: &str) -> &'static str {
        if let Some(&(_, category)) = OPERATION_CATEGORIES.iter().find(|(op, _)| *op == operation) {
            return category;
        }
        if operation.ends_with("_stream_dialogs") {
            return "dialog_sweep";
        }
        if operation.ends_with("_warm_dialog_cache") {
            return "dialogs";
        }
        "default"
    }

    /// Records a server-side flood wait for `key` and returns the current multiplier.
    ///
    /// Waits up to [`TRANSIENT_FLOOD_WAIT_MAX_SEC`] are pacing and do not escalate;
    /// `None` (unknown severity) counts. Without `flood_backoff` this always returns 1.
    pub fn note_flood(&mut self, key: &str, seconds: Option<f64>) -> f64 {
        if !self.flood_backoff {
            return 1.0;
        }
        let now = self.clock.now();
        if seconds.is_none_or(|s| s > TRANSIENT_FLOOD_WAIT_MAX_SEC) {
            self.flood_events.entry_ref(key).or_default().push_back(now);
        }
        self.flood_multiplier(key, now)
    }

    fn flood_multiplier(&mut self, key: &str, now: f64) -> f64 {
        if !self.flood_backoff {
            return 1.0;
        }
        let Some(events) = self.flood_events.get_mut(key) else {
            return 1.0;
        };
        if events.is_empty() {
            return 1.0;
        }
        let cutoff = now - self.flood_decay_sec;
        while events.front().is_some_and(|&ts| ts <= cutoff) {
            events.pop_front();
        }
        if events.is_empty() {
            // Decay drained the history: drop the key so dead accounts do not linger.
            self.flood_events.remove(key);
            return 1.0;
        }
        // Clamp the exponent first; the cap collapses anything above it anyway.
        let exponent = i32::try_from(events.len().min(60)).unwrap_or(60);
        2f64.powi(exponent).min(self.flood_backoff_cap)
    }

    /// Reserves `slots` calls of `category` for `key`, optionally also in the bucket of
    /// `peer` (for example `user:42`).
    ///
    /// Returns `0.0` when admitted or the seconds to wait, scaled by the flood multiplier.
    /// `resolve` and `reaction` are never limited here. A refusal by the peer bucket leaves
    /// the category bucket untouched. Unknown categories use `default`.
    ///
    /// # Errors
    /// [`FloodgateError`] when `slots` is zero or exceeds a bucket's capacity.
    pub fn try_acquire(
        &mut self,
        key: &str,
        category: &str,
        slots: usize,
        peer: Option<&str>,
    ) -> Result<f64, FloodgateError> {
        if matches!(category, "resolve" | "reaction") {
            return Ok(0.0);
        }
        let now = self.clock.now();
        let multiplier = self.flood_multiplier(key, now);
        if let Some(peer) = peer {
            let peer_retry = self.try_acquire_peer(key, category, peer, slots, now)?;
            if peer_retry > 0.0 {
                return Ok(peer_retry * multiplier);
            }
        }
        let name = if self.limiters.contains_key(category) {
            category
        } else {
            "default"
        };
        let Some(limiter) = self.limiters.get_mut(name) else {
            return Ok(0.0);
        };
        Ok(limiter.try_acquire_many(key, slots, now, self.jitter.as_mut())? * multiplier)
    }

    fn peer_spec_for(&self, category: &str, peer: &str) -> Option<RateLimitSpec> {
        let kind = peer.split_once(':').map_or("", |(kind, _)| kind);
        self.peer_specs.get(&format!("{category}:{kind}")).copied()
    }

    fn try_acquire_peer(
        &mut self,
        key: &str,
        category: &str,
        peer: &str,
        slots: usize,
        now: f64,
    ) -> Result<f64, FloodgateError> {
        let Some(spec) = self.peer_spec_for(category, peer) else {
            return Ok(0.0);
        };
        let bucket_key = (key.to_owned(), category.to_owned(), peer.to_owned());
        if let Some(index) = self.peer_buckets.get_index_of(&bucket_key) {
            let last = self.peer_buckets.len() - 1;
            self.peer_buckets.move_index(index, last);
        } else {
            self.peer_buckets
                .insert(bucket_key.clone(), ResolveRateLimiter::new(&spec)?);
            while self.peer_buckets.len() > self.peer_max_buckets {
                self.peer_buckets.shift_remove_index(0);
            }
        }
        match self.peer_buckets.get_mut(&bucket_key) {
            Some(limiter) => limiter.try_acquire_many(key, slots, now, self.jitter.as_mut()),
            None => Ok(0.0),
        }
    }

    /// Seconds until `category` admits one call for `key`, reserving it when that is zero.
    /// To wait for a slot, the caller sleeps (in slices of at most
    /// [`RateLimitGate::ACQUIRE_SLEEP_CAP_SEC`]) and asks again.
    ///
    /// # Errors
    /// Never for one slot; see [`RateLimitGate::try_acquire`].
    pub fn next_wait(&mut self, key: &str, category: &str) -> Result<f64, FloodgateError> {
        Ok(self
            .try_acquire(key, category, 1, None)?
            .min(Self::ACQUIRE_SLEEP_CAP_SEC))
    }

    /// Longest single sleep between two admission checks.
    pub const ACQUIRE_SLEEP_CAP_SEC: f64 = 30.0;

    /// Drops recorded history.
    ///
    /// Without a category, every category bucket and the flood backoff are cleared (for
    /// `key`, or for everyone). With a category, only that bucket is cleared; `send_peer`
    /// means `send`, and no-op or unknown categories clear nothing. Per-peer buckets matching
    /// the scope are dropped either way.
    pub fn reset(&mut self, key: Option<&str>, category: Option<&str>) {
        let category = match category {
            None => {
                for limiter in self.limiters.values_mut() {
                    limiter.reset(key);
                }
                match key {
                    None => self.flood_events.clear(),
                    Some(k) => {
                        self.flood_events.remove(k);
                    }
                }
                None
            }
            Some(c) => {
                let c = if c == "send_peer" { "send" } else { c };
                if let Some(limiter) = self.limiters.get_mut(c) {
                    limiter.reset(key);
                }
                Some(c)
            }
        };
        if key.is_none() && category.is_none() {
            self.peer_buckets.clear();
            return;
        }
        self.peer_buckets.retain(|(k, c, _), _| {
            !(key.is_none_or(|key| key == k) && category.is_none_or(|cat| cat == c))
        });
    }

    /// Current state for one account.
    pub fn snapshot(&mut self, key: &str) -> GateSnapshot {
        let now = self.clock.now();
        let mut categories = Vec::with_capacity(self.specs.len());
        for (name, spec) in &self.specs {
            let used = self
                .limiters
                .get_mut(name)
                .map_or(0, |limiter| limiter.used(key, now));
            categories.push((
                name.clone(),
                CategorySnapshot {
                    max_calls: spec.max_calls,
                    window_sec: spec.window_sec,
                    jitter_sec: spec.effective_jitter(),
                    used,
                    sustained_max_calls: spec.sustained_max_calls,
                    sustained_window_sec: spec.sustained_window_sec,
                },
            ));
        }
        let mut peer_buckets = Vec::new();
        let keys: Vec<PeerKey> = self
            .peer_buckets
            .keys()
            .filter(|(k, _, _)| k == key)
            .cloned()
            .collect();
        for (bucket_key, category, peer) in keys {
            let Some(spec) = self.peer_spec_for(&category, &peer) else {
                continue;
            };
            let used = self
                .peer_buckets
                .get_mut(&(bucket_key, category.clone(), peer.clone()))
                .map_or(0, |limiter| limiter.used(key, now));
            peer_buckets.push((
                format!("{category}:{peer}"),
                PeerSnapshot {
                    max_calls: spec.max_calls,
                    window_sec: spec.window_sec,
                    jitter_sec: spec.effective_jitter(),
                    used,
                },
            ));
        }
        let flood_multiplier = self.flood_multiplier(key, now);
        GateSnapshot {
            flood_backoff: self.flood_backoff,
            flood_multiplier,
            flood_events_in_window: self.flood_events.get(key).map_or(0, VecDeque::len),
            categories,
            peer_buckets,
        }
    }

    /// Effective specs of every category, in registration order.
    pub fn category_specs(&self) -> impl Iterator<Item = (&str, &RateLimitSpec)> {
        self.specs.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Effective per-peer specs (unordered).
    pub fn peer_specs(&self) -> impl Iterator<Item = (&str, &RateLimitSpec)> {
        self.peer_specs.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::clock::{ManualClock, NoJitter};
    use super::*;

    struct MaxJitter;
    impl Jitter for MaxJitter {
        fn uniform(&mut self, _low: f64, high: f64) -> f64 {
            high
        }
    }

    fn gate_with(config: GateConfig) -> (RateLimitGate, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1000.0));
        let gate = RateLimitGate::with_sources(config, Box::new(clock.clone()), Box::new(NoJitter))
            .unwrap();
        (gate, clock)
    }

    fn gate() -> (RateLimitGate, Arc<ManualClock>) {
        gate_with(GateConfig::default())
    }

    fn acq(g: &mut RateLimitGate, key: &str, category: &str) -> f64 {
        g.try_acquire(key, category, 1, None).unwrap()
    }

    fn acq_peer(g: &mut RateLimitGate, key: &str, category: &str, peer: &str) -> f64 {
        g.try_acquire(key, category, 1, Some(peer)).unwrap()
    }

    fn limits(list: &[(&str, RateLimitSpec)]) -> Vec<(String, RateLimitSpec)> {
        list.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
    }

    fn flooded() -> (RateLimitGate, Arc<ManualClock>) {
        gate_with(GateConfig {
            category_limits: limits(&[("send", RateLimitSpec::new(1, 60.0))]),
            flood_backoff: true,
            ..GateConfig::default()
        })
    }

    #[test]
    fn dialogs_gate_is_per_key_and_conservative() {
        let (mut g, _) = gate();
        assert_eq!(acq(&mut g, "+1", "dialogs"), 0.0);
        assert_eq!(acq(&mut g, "+2", "dialogs"), 0.0);
        assert_eq!(acq(&mut g, "+1", "dialogs"), 60.0);
    }

    #[test]
    fn categories_have_independent_buckets() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("history", RateLimitSpec::new(1, 60.0))]),
            ..GateConfig::default()
        });
        assert_eq!(acq(&mut g, "+1", "dialogs"), 0.0);
        assert_eq!(acq(&mut g, "+1", "history"), 0.0);
        // Explicit category overrides take the derived 5% jitter, NoJitter yields 0.
        assert_eq!(acq(&mut g, "+1", "history"), 60.0);
    }

    #[test]
    fn resolve_and_reaction_are_never_limited() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("default", RateLimitSpec::new(1, 60.0))]),
            ..GateConfig::default()
        });
        for (operation, expected) in [
            ("telegram_resolve_entity", "resolve"),
            ("telegram_resolve_input_entity", "resolve"),
            ("telegram_send_reaction", "reaction"),
        ] {
            let category = RateLimitGate::category_for(operation);
            assert_eq!(category, expected);
            assert_eq!(acq(&mut g, "+1", category), 0.0);
            assert_eq!(acq(&mut g, "+1", category), 0.0);
        }
    }

    #[test]
    fn operation_categories() {
        for op in [
            "resolve_channel_warm_dialog_cache",
            "fetch_channel_meta_warm_dialog_cache",
            "leave_channels:123_warm_dialog_cache",
            "telegram_warm_dialog_cache",
        ] {
            assert_eq!(RateLimitGate::category_for(op), "dialogs");
        }
        for op in ["telegram_stream_dialogs", "resume_stream_dialogs"] {
            assert_eq!(RateLimitGate::category_for(op), "dialog_sweep");
        }
        assert_eq!(
            RateLimitGate::category_for("telegram_stream_messages"),
            "history"
        );
        assert_eq!(
            RateLimitGate::category_for("telegram_edit_admin"),
            "admin_action"
        );
        assert_eq!(RateLimitGate::category_for("telegram_send_message"), "send");
        assert_eq!(
            RateLimitGate::category_for("telegram_publish_files"),
            "send"
        );
        assert_eq!(
            RateLimitGate::category_for("telegram_create_channel"),
            "channel_lifecycle"
        );
        assert_eq!(
            RateLimitGate::category_for("telegram_delete_chat"),
            "channel_lifecycle"
        );
        assert_eq!(RateLimitGate::category_for("something_else"), "default");
    }

    #[test]
    fn unknown_category_uses_default_bucket() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("default", RateLimitSpec::new(1, 60.0))]),
            ..GateConfig::default()
        });
        assert_eq!(acq(&mut g, "+1", "no_such_category"), 0.0);
        assert_eq!(acq(&mut g, "+1", "default"), 60.0);
    }

    #[test]
    fn history_uses_empirical_window() {
        let (mut g, clock) = gate();
        for _ in 0..24 {
            assert_eq!(acq(&mut g, "+1", "history"), 0.0);
        }
        assert_eq!(acq(&mut g, "+1", "history"), 30.0);
        clock.advance(30.0);
        assert_eq!(acq(&mut g, "+1", "history"), 0.0);
    }

    #[test]
    fn compound_slot_reservation_is_atomic() {
        let (mut g, _) = gate();
        assert_eq!(
            g.try_acquire("+1", "channel_lifecycle", 2, None).unwrap(),
            0.0
        );
        assert_eq!(
            g.try_acquire("+1", "channel_lifecycle", 2, None).unwrap(),
            300.0
        );
        assert_eq!(acq(&mut g, "+1", "channel_lifecycle"), 0.0);
        assert_eq!(
            g.try_acquire("+1", "channel_lifecycle", 4, None)
                .unwrap_err(),
            FloodgateError::SlotsAboveMax
        );
    }

    #[test]
    fn peer_user_bucket_allows_one_per_1_1_seconds() {
        let (mut g, clock) = gate();
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+1", "send", "user:42") > 0.0);
        clock.advance(1.1);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
    }

    #[test]
    fn peer_refusal_does_not_burn_the_category_slot() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("send", RateLimitSpec::new(2, 60.0))]),
            ..GateConfig::default()
        });
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+1", "send", "user:42") > 0.0);
        assert_eq!(acq(&mut g, "+1", "send"), 0.0);
        assert!(acq_peer(&mut g, "+1", "send", "user:43") > 0.0);
    }

    #[test]
    fn peer_channel_and_chat_buckets() {
        let (mut g, _) = gate();
        for _ in 0..16 {
            assert_eq!(acq_peer(&mut g, "+1", "send", "channel:-100123"), 0.0);
        }
        assert!(acq_peer(&mut g, "+1", "send", "channel:-100123") > 0.0);
        assert_eq!(acq_peer(&mut g, "+1", "send", "chat:7"), 0.0);
    }

    #[test]
    fn peer_buckets_are_per_key_and_unknown_kinds_unlimited() {
        let (mut g, _) = gate();
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+1", "send", "user:42") > 0.0);
        assert_eq!(acq_peer(&mut g, "+2", "send", "user:42"), 0.0);
        let (mut g, _) = gate();
        for _ in 0..20 {
            assert_eq!(acq_peer(&mut g, "+1", "send", "id:999"), 0.0);
            assert_eq!(acq_peer(&mut g, "+1", "history", "user:1"), 0.0);
        }
        assert_eq!(acq_peer(&mut g, "+3", "send", "nocolon"), 0.0);
    }

    #[test]
    fn peer_limits_are_configurable() {
        let (mut g, _) = gate_with(GateConfig {
            peer_limits: limits(&[("send:user", RateLimitSpec::new(5, 60.0))]),
            ..GateConfig::default()
        });
        for _ in 0..5 {
            assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        }
        assert!(acq_peer(&mut g, "+1", "send", "user:42") > 0.0);
    }

    #[test]
    fn peer_buckets_are_bounded_by_lru_eviction() {
        let (mut g, _) = gate_with(GateConfig {
            peer_max_buckets: 2,
            ..GateConfig::default()
        });
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:1"), 0.0);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:2"), 0.0);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:3"), 0.0);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:1"), 0.0);
        assert!(acq_peer(&mut g, "+1", "send", "user:3") > 0.0);
    }

    #[test]
    fn lru_touch_keeps_recent_bucket() {
        let (mut g, _) = gate_with(GateConfig {
            peer_max_buckets: 2,
            ..GateConfig::default()
        });
        acq_peer(&mut g, "+1", "send", "user:1");
        acq_peer(&mut g, "+1", "send", "user:2");
        // Touch user:1 so user:2 becomes the eviction candidate.
        assert!(acq_peer(&mut g, "+1", "send", "user:1") > 0.0);
        acq_peer(&mut g, "+1", "send", "user:3");
        assert!(acq_peer(&mut g, "+1", "send", "user:1") > 0.0);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:2"), 0.0);
    }

    #[test]
    fn reset_clears_peer_buckets_for_one_key() {
        let (mut g, _) = gate();
        acq_peer(&mut g, "+1", "send", "user:42");
        acq_peer(&mut g, "+2", "send", "user:42");
        g.reset(Some("+1"), None);
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+2", "send", "user:42") > 0.0);
        g.reset(None, None);
        assert_eq!(acq_peer(&mut g, "+2", "send", "user:42"), 0.0);
    }

    #[test]
    fn next_wait_caps_sleep_and_reserves() {
        let (mut g, clock) = gate();
        assert_eq!(g.next_wait("+1", "dialogs").unwrap(), 0.0);
        assert_eq!(g.next_wait("+1", "dialogs").unwrap(), 30.0);
        clock.advance(60.0);
        assert_eq!(g.next_wait("+1", "dialogs").unwrap(), 0.0);
        assert_eq!(acq(&mut g, "+1", "dialogs"), 60.0);
    }

    #[test]
    fn flood_backoff_doubles_defers() {
        let (mut g, _) = flooded();
        assert_eq!(acq(&mut g, "+1", "send"), 0.0);
        assert_eq!(g.note_flood("+1", Some(90.0)), 2.0);
        assert_eq!(acq(&mut g, "+1", "send"), 120.0);
    }

    #[test]
    fn transient_pacing_floods_do_not_escalate() {
        let (mut g, _) = flooded();
        acq(&mut g, "+1", "send");
        g.note_flood("+1", Some(30.0));
        assert_eq!(acq(&mut g, "+1", "send"), 60.0);
        assert_eq!(g.note_flood("+1", None), 2.0);
    }

    #[test]
    fn flood_backoff_is_opt_in() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("send", RateLimitSpec::new(1, 60.0))]),
            ..GateConfig::default()
        });
        acq(&mut g, "+1", "send");
        assert_eq!(g.note_flood("+1", Some(90.0)), 1.0);
        assert_eq!(acq(&mut g, "+1", "send"), 60.0);
    }

    #[test]
    fn flood_backoff_escalates_and_caps() {
        let (mut g, _) = gate_with(GateConfig {
            flood_backoff: true,
            ..GateConfig::default()
        });
        assert_eq!(g.note_flood("+1", Some(90.0)), 2.0);
        assert_eq!(g.note_flood("+1", Some(90.0)), 4.0);
        assert_eq!(g.note_flood("+1", Some(90.0)), 8.0);
        assert_eq!(g.note_flood("+1", Some(90.0)), 8.0);
    }

    #[test]
    fn config_validation() {
        let make = |config: GateConfig| {
            RateLimitGate::with_sources(config, Box::new(ManualClock::new(0.0)), Box::new(NoJitter))
                .map(|_| ())
        };
        assert_eq!(
            make(GateConfig {
                flood_backoff_cap: 0.5,
                ..GateConfig::default()
            }),
            Err(FloodgateError::InvalidBackoffCap)
        );
        assert_eq!(
            make(GateConfig {
                flood_decay_sec: 0.0,
                ..GateConfig::default()
            }),
            Err(FloodgateError::InvalidDecay)
        );
        assert_eq!(
            make(GateConfig {
                peer_limits: limits(&[("send:user", RateLimitSpec::new(1, 0.0))]),
                ..GateConfig::default()
            }),
            Err(FloodgateError::InvalidPeerWindow {
                key: "send:user".into()
            })
        );
        assert_eq!(
            make(GateConfig {
                category_limits: limits(&[("send", RateLimitSpec::new(1, -1.0))]),
                ..GateConfig::default()
            }),
            Err(FloodgateError::InvalidWindow)
        );
        assert!(RateLimitGate::new(GateConfig::default()).is_ok());
    }

    #[test]
    fn flood_backoff_survives_a_flood_storm() {
        let (mut g, _) = flooded();
        let mut multiplier = 1.0;
        for _ in 0..1100 {
            multiplier = g.note_flood("+1", None);
        }
        assert_eq!(multiplier, 8.0);
        acq(&mut g, "+1", "send");
        assert_eq!(acq(&mut g, "+1", "send"), 480.0);
    }

    #[test]
    fn category_scoped_reset_keeps_flood_events() {
        let (mut g, _) = flooded();
        g.note_flood("+1", Some(90.0));
        g.reset(None, Some("send"));
        assert_eq!(g.snapshot("+1").flood_multiplier, 2.0);
        g.reset(None, None);
        assert_eq!(g.snapshot("+1").flood_multiplier, 1.0);
    }

    #[test]
    fn flood_backoff_scales_peer_defers() {
        let (mut g, _) = gate_with(GateConfig {
            category_limits: limits(&[("send", RateLimitSpec::new(1, 60.0))]),
            peer_limits: limits(&[("send:user", RateLimitSpec::new(1, 1.1))]),
            flood_backoff: true,
            ..GateConfig::default()
        });
        acq_peer(&mut g, "+1", "send", "user:42");
        g.note_flood("+1", Some(90.0));
        let wait = acq_peer(&mut g, "+1", "send", "user:42");
        assert!((wait - 2.2).abs() < 1e-9);
    }

    #[test]
    fn flood_backoff_is_per_key_and_decays() {
        let (mut g, clock) = flooded();
        acq(&mut g, "+1", "send");
        acq(&mut g, "+2", "send");
        g.note_flood("+1", Some(90.0));
        assert_eq!(acq(&mut g, "+1", "send"), 120.0);
        assert_eq!(acq(&mut g, "+2", "send"), 60.0);
        // A fresh window still admits: backoff lengthens defers only.
        assert_eq!(acq(&mut g, "+1", "dialogs"), 0.0);
        clock.advance(3600.0);
        let snap = g.snapshot("+1");
        assert_eq!(snap.flood_multiplier, 1.0);
        assert_eq!(snap.flood_events_in_window, 0);
    }

    #[test]
    fn reset_clears_flood_events_for_one_key() {
        let (mut g, _) = flooded();
        g.note_flood("+1", Some(90.0));
        g.note_flood("+2", Some(90.0));
        g.reset(Some("+1"), None);
        assert_eq!(g.snapshot("+1").flood_multiplier, 1.0);
        assert_eq!(g.snapshot("+2").flood_multiplier, 2.0);
        assert_eq!(g.snapshot("+2").flood_events_in_window, 1);
        g.reset(None, None);
        assert_eq!(g.snapshot("+2").flood_multiplier, 1.0);
    }

    #[test]
    fn reset_scopes_peer_buckets_to_the_category() {
        let (mut g, _) = gate_with(GateConfig {
            peer_limits: limits(&[("history:user", RateLimitSpec::new(1, 60.0))]),
            ..GateConfig::default()
        });
        acq_peer(&mut g, "+1", "send", "user:42");
        acq_peer(&mut g, "+1", "history", "user:42");
        g.reset(Some("+1"), Some("send"));
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+1", "history", "user:42") > 0.0);
    }

    #[test]
    fn snapshot_reports_category_and_peer_usage() {
        let (mut g, _) = gate();
        acq(&mut g, "+1", "history");
        acq_peer(&mut g, "+1", "send", "user:42");
        let snap = g.snapshot("+1");
        assert!(!snap.flood_backoff);
        assert_eq!(snap.flood_multiplier, 1.0);
        let names: Vec<&str> = snap.categories.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "dialogs",
                "dialog_sweep",
                "dialogs_page",
                "history",
                "admin_action",
                "send",
                "channel_lifecycle",
                "default"
            ]
        );
        let history = &snap.categories[3].1;
        assert_eq!(
            *history,
            CategorySnapshot {
                max_calls: 24,
                window_sec: 30.0,
                jitter_sec: 1.5,
                used: 1,
                sustained_max_calls: None,
                sustained_window_sec: None,
            }
        );
        assert_eq!(snap.categories[5].1.used, 1);
        assert_eq!(
            snap.peer_buckets,
            vec![(
                "send:user:42".to_owned(),
                PeerSnapshot {
                    max_calls: 1,
                    window_sec: 1.1,
                    jitter_sec: 0.15,
                    used: 1
                }
            )]
        );
        let other = g.snapshot("+2");
        assert_eq!(other.categories[3].1.used, 0);
        assert_eq!(other.peer_buckets, Vec::new());
    }

    #[test]
    fn every_category_ships_default_jitter() {
        let (g, _) = gate();
        let specs: Vec<RateLimitSpec> = g
            .category_specs()
            .map(|(_, s)| *s)
            .chain(g.peer_specs().map(|(_, s)| *s))
            .collect();
        assert!(specs.len() >= 11);
        for spec in specs {
            assert!(spec.effective_jitter() > 0.0, "{spec:?}");
        }
        assert_eq!(SEND_PEER_USER_SPEC.jitter_sec, Some(0.15));
    }

    #[test]
    fn category_jitter_applies_and_is_configurable() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let mut g = RateLimitGate::with_sources(
            GateConfig::default(),
            Box::new(clock.clone()),
            Box::new(MaxJitter),
        )
        .unwrap();
        acq(&mut g, "+1", "dialogs");
        assert_eq!(acq(&mut g, "+1", "dialogs"), 60.0 + 3.0);

        let mut g = RateLimitGate::with_sources(
            GateConfig {
                category_limits: limits(&[(
                    "dialogs",
                    RateLimitSpec::new(1, 60.0).with_jitter(0.0),
                )]),
                ..GateConfig::default()
            },
            Box::new(clock),
            Box::new(MaxJitter),
        )
        .unwrap();
        acq(&mut g, "+1", "dialogs");
        assert_eq!(acq(&mut g, "+1", "dialogs"), 60.0);
    }

    #[test]
    fn reset_scopes_peer_buckets_even_without_a_key() {
        let (mut g, _) = gate();
        acq_peer(&mut g, "+1", "send", "user:42");
        g.reset(None, Some("history"));
        assert!(
            g.snapshot("+1")
                .peer_buckets
                .iter()
                .any(|(k, _)| k == "send:user:42")
        );
        assert!(acq_peer(&mut g, "+1", "send", "user:42") > 0.0);
        g.reset(None, Some("send"));
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
    }

    #[test]
    fn reset_tolerates_noop_and_unknown_categories() {
        let (mut g, _) = gate();
        g.reset(Some("+1"), Some("resolve"));
        g.reset(Some("+1"), Some("reaction"));
        g.reset(Some("+1"), Some("send_peer"));
        g.reset(None, Some("resolve"));
        g.reset(Some("+1"), Some("not_a_category"));
    }

    #[test]
    fn reset_maps_send_peer_onto_send() {
        let (mut g, _) = gate();
        acq_peer(&mut g, "+1", "send", "user:42");
        acq_peer(&mut g, "+2", "send", "user:42");
        g.reset(Some("+1"), Some("send_peer"));
        assert_eq!(acq_peer(&mut g, "+1", "send", "user:42"), 0.0);
        assert!(acq_peer(&mut g, "+2", "send", "user:42") > 0.0);
    }

    #[test]
    fn sustained_tier_caps_channel_lifecycle_hourly_volume() {
        let (mut g, clock) = gate();
        for _ in 0..4 {
            for _ in 0..3 {
                assert_eq!(acq(&mut g, "+1", "channel_lifecycle"), 0.0);
            }
            clock.advance(301.0);
        }
        assert!(acq(&mut g, "+1", "channel_lifecycle") > 2300.0);
        let snap = g.snapshot("+1");
        let lifecycle = &snap.categories[6].1;
        assert_eq!(lifecycle.sustained_max_calls, Some(12));
        assert_eq!(lifecycle.sustained_window_sec, Some(3600.0));
        assert!(format!("{g:?}").contains("RateLimitGate"));
    }
}
