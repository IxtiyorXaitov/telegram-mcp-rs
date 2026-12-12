//! Reactive circuit breaker per (operation, account).
//!
//! Telegram publishes no limits to calibrate against, so this breaker reacts to Telegram
//! already throttling us: after repeated flood waits on one operation for one account, the
//! pair is suspended for a cooldown and then allowed a single trial call.
//! The key includes the operation so a broken warm-up on one account does not stop anything
//! else.

use foldhash::fast::RandomState;
use hashbrown::{HashMap, HashSet};

use super::clock::{Clock, SystemClock};
use super::error::RateLimited;
use super::gate::TRANSIENT_FLOOD_WAIT_MAX_SEC;

/// Flood waits on one (operation, account) after which the breaker opens.
pub const DEFAULT_FLOOD_THRESHOLD: u32 = 3;

/// Seconds an open breaker stays open before granting a trial call.
pub const DEFAULT_COOLDOWN_SECONDS: f64 = 300.0;

/// Breaker state of one pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    /// Calls flow.
    Closed,
    /// Calls are refused until the cooldown ends.
    Open,
    /// One trial call was granted; the next report decides.
    HalfOpen,
}

type Key = (String, String);

fn key(operation: &str, phone: &str) -> Key {
    (operation.to_owned(), phone.to_owned())
}

/// Tracks repeated flood waits per (operation, account) and suspends the pair.
/// Not internally synchronised: callers share it behind a
/// lock, and the check/record cycle never awaits in between.
pub struct FloodCircuitBreaker {
    threshold: u32,
    cooldown_seconds: f64,
    clock: Box<dyn Clock>,
    states: HashMap<Key, BreakerState, RandomState>,
    fails: HashMap<Key, u32, RandomState>,
    open_until: HashMap<Key, f64, RandomState>,
    // Pairs whose half-open trial was granted but has not reported back. Without it, a second
    // caller arriving while the trial awaits Telegram would sail through.
    probe_in_flight: HashSet<Key, RandomState>,
}

impl std::fmt::Debug for FloodCircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FloodCircuitBreaker")
            .field("threshold", &self.threshold)
            .field("cooldown_seconds", &self.cooldown_seconds)
            .field("tracked", &self.states.len())
            .finish_non_exhaustive()
    }
}

impl Default for FloodCircuitBreaker {
    fn default() -> Self {
        Self::new(
            DEFAULT_FLOOD_THRESHOLD,
            DEFAULT_COOLDOWN_SECONDS,
            Box::new(SystemClock::new()),
        )
    }
}

/// Accepts the account only when it names one: unattributed calls are never charged.
fn attributed(phone: Option<&str>) -> Option<&str> {
    phone.filter(|p| !p.is_empty())
}

impl FloodCircuitBreaker {
    /// A breaker with the given threshold (at least 1) and cooldown (at least 0.1 s: a zero
    /// cooldown would expire instantly and make the breaker a no-op).
    #[must_use]
    pub fn new(threshold: u32, cooldown_seconds: f64, clock: Box<dyn Clock>) -> Self {
        let cooldown = if cooldown_seconds.is_nan() {
            0.1
        } else {
            cooldown_seconds.max(0.1)
        };
        Self {
            threshold: threshold.max(1),
            cooldown_seconds: cooldown,
            clock,
            states: HashMap::default(),
            fails: HashMap::default(),
            open_until: HashMap::default(),
            probe_in_flight: HashSet::default(),
        }
    }

    /// The current state of a pair (`Closed` when never seen).
    #[must_use]
    pub fn state(&self, operation: &str, phone: &str) -> BreakerState {
        self.states
            .get(&key(operation, phone))
            .copied()
            .unwrap_or(BreakerState::Closed)
    }

    fn cooldown_remaining(&self, k: &Key, now: f64) -> Option<f64> {
        let open_until = *self.open_until.get(k)?;
        (now < open_until).then_some(open_until - now)
    }

    /// Refuses the call if the operation is suspended for this account.
    ///
    /// An open breaker whose cooldown ended turns half-open and grants this caller the trial;
    /// while that trial is in flight, other callers are refused with a short hint.
    ///
    /// # Errors
    /// [`RateLimited`] of kind `Suspended` with the seconds left.
    pub fn check(&mut self, operation: &str, phone: Option<&str>) -> Result<(), RateLimited> {
        let Some(phone) = attributed(phone) else {
            return Ok(());
        };
        let k = key(operation, phone);
        let state = match self.states.get(&k) {
            None | Some(BreakerState::Closed) => return Ok(()),
            Some(s) => *s,
        };
        let now = self.clock.now();
        if state == BreakerState::Open {
            if let Some(remaining) = self.cooldown_remaining(&k, now) {
                return Err(RateLimited::suspended(operation, phone, remaining));
            }
            self.states.insert(k.clone(), BreakerState::HalfOpen);
            self.probe_in_flight.insert(k);
            return Ok(());
        }
        if self.probe_in_flight.contains(&k) {
            // The probe usually answers within seconds; the flat cooldown would idle an
            // caller out of a suspension that is already lifting.
            return Err(RateLimited::suspended(
                operation,
                phone,
                self.cooldown_seconds.min(2.0),
            ));
        }
        Ok(())
    }

    /// Counts a flood wait against the pair.
    ///
    /// An explicit wait above [`TRANSIENT_FLOOD_WAIT_MAX_SEC`] trips the breaker at once and
    /// holds it open for at least that long. A flooded trial reopens with a fresh cooldown.
    /// Reports landing while a cooldown runs do not extend it, unless a long server wait asks
    /// for more.
    pub fn record_flood(
        &mut self,
        operation: &str,
        phone: Option<&str>,
        retry_after_sec: Option<f64>,
    ) {
        let Some(phone) = attributed(phone) else {
            return;
        };
        let k = key(operation, phone);
        let state = self.states.get(&k).copied().unwrap_or(BreakerState::Closed);
        let now = self.clock.now();
        let wait_sec = retry_after_sec.filter(|w| w.is_finite() && *w > 0.0);
        let long_wait = wait_sec.is_some_and(|w| w > TRANSIENT_FLOOD_WAIT_MAX_SEC);
        let cooldown = match wait_sec {
            Some(w) if long_wait => self.cooldown_seconds.max(w),
            _ => self.cooldown_seconds,
        };

        if state == BreakerState::HalfOpen {
            self.states.insert(k.clone(), BreakerState::Open);
            self.open_until.insert(k, now + cooldown);
            tracing::warn!("Telegram breaker reopened after a flooded trial call");
            return;
        }
        let fails = self.fails.get(&k).copied().unwrap_or(0) + 1;
        self.fails.insert(k.clone(), fails);
        // Materialise the state even below the threshold so record_success finds the pair
        // and clears the counter.
        self.states.insert(k.clone(), state);
        if !long_wait && fails < self.threshold {
            return;
        }
        if state != BreakerState::Open {
            tracing::warn!("Telegram breaker opened; suspending the operation for this account");
        }
        self.states.insert(k.clone(), BreakerState::Open);
        let running = self.cooldown_remaining(&k, now);
        if running.is_none_or(|r| long_wait && cooldown > r) {
            self.open_until.insert(k, now + cooldown);
        }
    }

    /// Clears accumulated floods after a call went through, lifting any running suspension
    /// (a successful trial is the freshest evidence) and releasing the trial slot.
    pub fn record_success(&mut self, operation: &str, phone: Option<&str>) {
        let Some(phone) = attributed(phone) else {
            return;
        };
        let k = key(operation, phone);
        self.probe_in_flight.remove(&k);
        let Some(state) = self.states.get(&k).copied() else {
            return;
        };
        self.open_until.remove(&k);
        self.fails.remove(&k);
        self.states.insert(k, BreakerState::Closed);
        if state != BreakerState::Closed {
            tracing::info!("Telegram breaker closed; the operation resumed");
        }
    }

    /// Drops state for everything, or for the pairs matching `operation` and/or `phone`.
    pub fn reset(&mut self, operation: Option<&str>, phone: Option<&str>) {
        if operation.is_none() && phone.is_none() {
            self.states.clear();
            self.fails.clear();
            self.open_until.clear();
            self.probe_in_flight.clear();
            return;
        }
        let matching: Vec<Key> = self
            .states
            .keys()
            .filter(|(op, ph)| operation.is_none_or(|o| o == op) && phone.is_none_or(|p| p == ph))
            .cloned()
            .collect();
        for k in matching {
            self.states.remove(&k);
            self.fails.remove(&k);
            self.open_until.remove(&k);
            self.probe_in_flight.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::clock::ManualClock;
    use super::*;

    const OP: &str = "telegram_warm_dialog_cache";
    const PHONE: Option<&str> = Some("+1234567890");

    fn breaker_with(threshold: u32, cooldown: f64) -> (FloodCircuitBreaker, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1000.0));
        (
            FloodCircuitBreaker::new(threshold, cooldown, Box::new(clock.clone())),
            clock,
        )
    }

    fn breaker() -> (FloodCircuitBreaker, Arc<ManualClock>) {
        breaker_with(3, 300.0)
    }

    fn trip(b: &mut FloodCircuitBreaker) {
        for _ in 0..3 {
            b.record_flood(OP, PHONE, None);
        }
    }

    #[test]
    fn suspension_is_a_rate_limit() {
        let e = RateLimited::suspended(OP, "+1", 42.0);
        assert_eq!(e.key, "+1");
        assert_eq!(e.category, OP);
        assert_eq!(e.retry_after_sec, 42.0);
    }

    #[test]
    fn below_threshold_stays_closed() {
        let (mut b, _) = breaker();
        for _ in 0..2 {
            b.record_flood(OP, PHONE, None);
            b.check(OP, PHONE).unwrap();
        }
        assert_eq!(b.state(OP, "+1234567890"), BreakerState::Closed);
    }

    #[test]
    fn opens_after_threshold() {
        let (mut b, _) = breaker();
        trip(&mut b);
        let e = b.check(OP, PHONE).unwrap_err();
        assert!(e.is_suspension());
        assert_eq!(e.key, "+1234567890");
        assert!(e.retry_after_sec > 0.0);
        assert_eq!(b.state(OP, "+1234567890"), BreakerState::Open);
    }

    #[test]
    fn cooldown_allows_exactly_one_trial() {
        let (mut b, clock) = breaker();
        trip(&mut b);
        clock.advance(301.0);
        b.check(OP, PHONE).unwrap();
        assert_eq!(b.state(OP, "+1234567890"), BreakerState::HalfOpen);
        let busy = b.check(OP, PHONE).unwrap_err();
        assert!(busy.retry_after_sec < 10.0);
        b.record_success(OP, PHONE);
        b.check(OP, PHONE).unwrap();
        b.check(OP, PHONE).unwrap();
    }

    #[test]
    fn flooded_trial_reopens_and_later_trial_runs() {
        let (mut b, clock) = breaker();
        trip(&mut b);
        clock.advance(301.0);
        b.check(OP, PHONE).unwrap();
        b.record_flood(OP, PHONE, None);
        assert!(b.check(OP, PHONE).is_err());
        clock.advance(301.0);
        b.check(OP, PHONE).unwrap();
        b.record_success(OP, PHONE);
        b.check(OP, PHONE).unwrap();
    }

    #[test]
    fn suspension_is_scoped() {
        let (mut b, _) = breaker();
        trip(&mut b);
        assert!(b.check(OP, PHONE).is_err());
        b.check(OP, Some("+9999999999")).unwrap();
        b.check("telegram_stream_messages", PHONE).unwrap();
    }

    #[test]
    fn success_clears_accumulated_floods() {
        let (mut b, _) = breaker();
        b.record_flood(OP, PHONE, None);
        b.record_flood(OP, PHONE, None);
        b.record_success(OP, PHONE);
        b.record_flood(OP, PHONE, None);
        b.record_flood(OP, PHONE, None);
        b.check(OP, PHONE).unwrap();
        // Unknown pairs are a no-op.
        b.record_success("never_seen", PHONE);
    }

    #[test]
    fn unattributed_calls_are_never_suspended() {
        let (mut b, _) = breaker();
        for _ in 0..5 {
            b.record_flood(OP, None, None);
            b.record_flood(OP, Some(""), None);
        }
        b.check(OP, None).unwrap();
        b.check(OP, Some("")).unwrap();
        b.record_success(OP, None);
    }

    #[test]
    fn non_positive_cooldown_is_clamped() {
        let (mut b, _) = breaker_with(1, 0.0);
        b.record_flood(OP, PHONE, None);
        assert!(b.check(OP, PHONE).is_err());
        let (mut b, _) = breaker_with(0, f64::NAN);
        b.record_flood(OP, PHONE, None);
        assert!(b.check(OP, PHONE).is_err());
    }

    #[test]
    fn reset_clears_state() {
        let (mut b, _) = breaker();
        trip(&mut b);
        b.record_flood("other", PHONE, None);
        b.reset(Some(OP), PHONE);
        b.check(OP, PHONE).unwrap();
        trip(&mut b);
        b.reset(None, PHONE);
        b.check(OP, PHONE).unwrap();
        trip(&mut b);
        b.reset(Some(OP), None);
        b.check(OP, PHONE).unwrap();
        trip(&mut b);
        b.reset(None, None);
        b.check(OP, PHONE).unwrap();
        assert!(format!("{b:?}").contains("FloodCircuitBreaker"));
        let _ = FloodCircuitBreaker::default();
    }

    #[test]
    fn late_flood_report_does_not_extend_a_running_cooldown() {
        let (mut b, clock) = breaker_with(1, 300.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(295.0);
        b.record_flood(OP, PHONE, None);
        let e = b.check(OP, PHONE).unwrap_err();
        assert!((e.retry_after_sec - 5.0).abs() < 1e-9);
    }

    #[test]
    fn flood_after_an_expired_deadline_starts_a_fresh_cooldown() {
        let (mut b, clock) = breaker_with(1, 300.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(295.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(105.0);
        b.record_flood(OP, PHONE, None);
        let e = b.check(OP, PHONE).unwrap_err();
        assert!((e.retry_after_sec - 300.0).abs() < 1e-9);
    }

    #[test]
    fn stale_report_during_a_trial_cannot_overrule_its_success() {
        let (mut b, clock) = breaker_with(1, 300.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(301.0);
        b.check(OP, PHONE).unwrap();
        clock.advance(1.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(3.0);
        b.record_success(OP, PHONE);
        b.check(OP, PHONE).unwrap();
    }

    #[test]
    fn long_flood_wait_trips_immediately_for_server_duration() {
        let (mut b, clock) = breaker();
        b.record_flood("subscribe_public_channel", PHONE, Some(30.0));
        b.check("subscribe_public_channel", PHONE).unwrap();

        b.record_flood(OP, PHONE, Some(4120.0));
        let e = b.check(OP, PHONE).unwrap_err();
        assert!((e.retry_after_sec - 4120.0).abs() < 1e-9);
        clock.advance(4119.0);
        let e = b.check(OP, PHONE).unwrap_err();
        assert!((e.retry_after_sec - 1.0).abs() < 1e-9);
        clock.advance(2.0);
        b.check(OP, PHONE).unwrap();
        b.record_success(OP, PHONE);
        b.check(OP, PHONE).unwrap();
    }

    #[test]
    fn long_wait_extends_a_shorter_running_cooldown() {
        let (mut b, clock) = breaker_with(1, 300.0);
        b.record_flood(OP, PHONE, None);
        clock.advance(10.0);
        b.record_flood(OP, PHONE, Some(1000.0));
        let e = b.check(OP, PHONE).unwrap_err();
        assert!((e.retry_after_sec - 1000.0).abs() < 1e-9);
        // Non-finite or non-positive waits count as unknown, not as long waits.
        let (mut b, _) = breaker();
        b.record_flood(OP, PHONE, Some(f64::INFINITY));
        b.record_flood(OP, PHONE, Some(-5.0));
        b.check(OP, PHONE).unwrap();
    }
}
