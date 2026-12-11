//! Per-key sliding-window limiter with an optional sustained tier.
//!
//! The burst window caps short spikes; the optional, wider sustained window caps the volume
//! a stream of individually legal bursts accumulates. A deferred reservation records nothing
//! in either window.

use std::collections::VecDeque;

use foldhash::fast::RandomState;
use hashbrown::HashMap;

use super::clock::Jitter;
use super::error::FloodgateError;

type Windows = HashMap<String, VecDeque<f64>, RandomState>;

/// Limits of one bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitSpec {
    /// Calls allowed per burst window (values below 1 act as 1).
    pub max_calls: usize,
    /// Burst window length in seconds.
    pub window_sec: f64,
    /// Upper bound of the uniform jitter added to a deferral. `None` means 5% of the window.
    pub jitter_sec: Option<f64>,
    /// Calls allowed per sustained window. Must be given together with
    /// `sustained_window_sec`.
    pub sustained_max_calls: Option<usize>,
    /// Sustained window length in seconds (at least `window_sec`).
    pub sustained_window_sec: Option<f64>,
}

impl RateLimitSpec {
    /// A burst-only spec with the derived default jitter.
    #[must_use]
    pub const fn new(max_calls: usize, window_sec: f64) -> Self {
        Self {
            max_calls,
            window_sec,
            jitter_sec: None,
            sustained_max_calls: None,
            sustained_window_sec: None,
        }
    }

    /// The same spec with an explicit jitter (`0.0` disables it).
    #[must_use]
    pub const fn with_jitter(mut self, jitter_sec: f64) -> Self {
        self.jitter_sec = Some(jitter_sec);
        self
    }

    /// The same spec with a sustained tier.
    #[must_use]
    pub const fn with_sustained(mut self, max_calls: usize, window_sec: f64) -> Self {
        self.sustained_max_calls = Some(max_calls);
        self.sustained_window_sec = Some(window_sec);
        self
    }

    /// The jitter actually used: the explicit value, or 5% of the window.
    #[must_use]
    pub fn effective_jitter(&self) -> f64 {
        self.jitter_sec.unwrap_or(self.window_sec * 0.05)
    }
}

#[derive(Debug, Clone)]
struct Sustained {
    max_calls: usize,
    window_sec: f64,
    calls: Windows,
}

/// Sliding-window limiter keyed by account.
///
/// Time is passed in by the caller (seconds on a monotonic clock), as is the jitter source,
/// so the limiter itself is deterministic.
#[derive(Debug, Clone)]
pub struct ResolveRateLimiter {
    max_calls: usize,
    window_sec: f64,
    jitter_sec: f64,
    calls: Windows,
    sustained: Option<Sustained>,
}

/// Drops entries at or before `now - window` and returns the window.
fn prune<'a>(
    store: &'a mut Windows,
    key: &str,
    now: f64,
    window_sec: f64,
) -> &'a mut VecDeque<f64> {
    let window = store.entry_ref(key).or_default();
    let cutoff = now - window_sec;
    while window.front().is_some_and(|&ts| ts <= cutoff) {
        window.pop_front();
    }
    window
}

/// Seconds until `slots` more calls fit into a window of `max_calls`.
fn retry_after(
    window: &VecDeque<f64>,
    slots: usize,
    max_calls: usize,
    window_sec: f64,
    now: f64,
) -> f64 {
    // At least one call has to expire; the reservation fits once the
    // `calls_to_expire`-th oldest entry has left the window.
    let calls_to_expire = window.len() + slots - max_calls;
    let oldest_needed = window.get(calls_to_expire - 1).copied().unwrap_or(now);
    oldest_needed + window_sec - now
}

impl ResolveRateLimiter {
    /// Builds a limiter from a spec. The spec's jitter is resolved with
    /// [`RateLimitSpec::effective_jitter`].
    ///
    /// # Errors
    /// [`FloodgateError`] for a non-positive or non-finite window, an incomplete sustained
    /// pair, or a sustained window that is not finite or narrower than the burst window.
    pub fn new(spec: &RateLimitSpec) -> Result<Self, FloodgateError> {
        Self::with_jitter(
            spec.max_calls,
            spec.window_sec,
            spec.effective_jitter(),
            spec.sustained_max_calls,
            spec.sustained_window_sec,
        )
    }

    /// Builds a limiter from explicit parameters.
    ///
    /// # Errors
    /// See [`ResolveRateLimiter::new`].
    pub fn with_jitter(
        max_calls: usize,
        window_sec: f64,
        jitter_sec: f64,
        sustained_max_calls: Option<usize>,
        sustained_window_sec: Option<f64>,
    ) -> Result<Self, FloodgateError> {
        if !(window_sec.is_finite() && window_sec > 0.0) {
            return Err(FloodgateError::InvalidWindow);
        }
        let sustained = match (sustained_max_calls, sustained_window_sec) {
            (None, None) => None,
            (Some(max), Some(window)) => {
                if !window.is_finite() {
                    return Err(FloodgateError::SustainedWindowNotFinite);
                }
                if window < window_sec {
                    return Err(FloodgateError::SustainedWindowTooNarrow);
                }
                Some(Sustained {
                    max_calls: max.max(1),
                    window_sec: window,
                    calls: Windows::default(),
                })
            }
            _ => return Err(FloodgateError::SustainedPairIncomplete),
        };
        Ok(Self {
            max_calls: max_calls.max(1),
            window_sec,
            jitter_sec: jitter_sec.max(0.0),
            calls: Windows::default(),
            sustained,
        })
    }

    /// Reserves one call. See [`ResolveRateLimiter::try_acquire_many`].
    ///
    /// # Errors
    /// Never for one slot; the signature matches `try_acquire_many`.
    pub fn try_acquire(
        &mut self,
        key: &str,
        now: f64,
        jitter: &mut dyn Jitter,
    ) -> Result<f64, FloodgateError> {
        self.try_acquire_many(key, 1, now, jitter)
    }

    /// Atomically reserves `slots` calls for `key` at time `now`.
    ///
    /// Returns `0.0` when the calls are admitted (and records them in every window), or the
    /// seconds to wait plus jitter. A deferral consumes nothing. When both windows are full,
    /// the longer of the two waits is returned.
    ///
    /// # Errors
    /// [`FloodgateError`] when `slots` is zero or larger than either window's capacity.
    pub fn try_acquire_many(
        &mut self,
        key: &str,
        slots: usize,
        now: f64,
        jitter: &mut dyn Jitter,
    ) -> Result<f64, FloodgateError> {
        if slots < 1 {
            return Err(FloodgateError::SlotsBelowOne);
        }
        if slots > self.max_calls {
            return Err(FloodgateError::SlotsAboveMax);
        }
        if let Some(s) = &self.sustained
            && slots > s.max_calls
        {
            return Err(FloodgateError::SlotsAboveSustainedMax);
        }

        let burst_window = self.window_sec;
        let max_calls = self.max_calls;
        let window = prune(&mut self.calls, key, now, burst_window);
        let burst_full = window.len() + slots > max_calls;
        let burst_retry =
            burst_full.then(|| retry_after(window, slots, max_calls, burst_window, now));

        let mut sustained_retry = None;
        if let Some(s) = &mut self.sustained {
            let sw = prune(&mut s.calls, key, now, s.window_sec);
            if sw.len() + slots > s.max_calls {
                sustained_retry = Some(retry_after(sw, slots, s.max_calls, s.window_sec, now));
            }
        }

        let deferral = match (burst_retry, sustained_retry) {
            (Some(b), Some(s)) => Some(b.max(s)),
            (Some(b), None) => Some(b),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        };
        if let Some(mut retry) = deferral {
            if self.jitter_sec != 0.0 {
                retry += jitter.uniform(0.0, self.jitter_sec);
            }
            return Ok(retry.max(0.0));
        }

        let window = self.calls.entry_ref(key).or_default();
        window.extend(std::iter::repeat_n(now, slots));
        if let Some(s) = &mut self.sustained {
            s.calls
                .entry_ref(key)
                .or_default()
                .extend(std::iter::repeat_n(now, slots));
        }
        Ok(0.0)
    }

    /// Burst-window calls recorded for `key` at `now` (prunes first). An unknown key records
    /// nothing. The sustained tier is not included.
    pub fn used(&mut self, key: &str, now: f64) -> usize {
        if self.calls.get(key).is_none_or(VecDeque::is_empty) {
            return 0;
        }
        prune(&mut self.calls, key, now, self.window_sec).len()
    }

    /// Drops recorded history for `key`, or for every key.
    pub fn reset(&mut self, key: Option<&str>) {
        match key {
            None => {
                self.calls.clear();
                if let Some(s) = &mut self.sustained {
                    s.calls.clear();
                }
            }
            Some(key) => {
                self.calls.remove(key);
                if let Some(s) = &mut self.sustained {
                    s.calls.remove(key);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::clock::NoJitter;
    use super::*;

    struct MaxJitter;
    impl Jitter for MaxJitter {
        fn uniform(&mut self, _low: f64, high: f64) -> f64 {
            high
        }
    }

    fn limiter(max_calls: usize, window: f64) -> ResolveRateLimiter {
        ResolveRateLimiter::with_jitter(max_calls, window, 0.0, None, None).unwrap()
    }

    fn tiered(burst: usize, sustained: usize) -> ResolveRateLimiter {
        ResolveRateLimiter::with_jitter(burst, 60.0, 0.0, Some(sustained), Some(3600.0)).unwrap()
    }

    fn acq(l: &mut ResolveRateLimiter, key: &str, now: f64) -> f64 {
        l.try_acquire(key, now, &mut NoJitter).unwrap()
    }

    #[test]
    fn allows_up_to_max_then_defers() {
        let mut l = limiter(3, 60.0);
        for _ in 0..3 {
            assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        }
        assert_eq!(acq(&mut l, "+1", 1000.0), 60.0);
    }

    #[test]
    fn window_slides_and_frees_slots() {
        let mut l = limiter(2, 60.0);
        assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        assert_eq!(acq(&mut l, "+1", 1030.0), 0.0);
        assert!(acq(&mut l, "+1", 1030.0) > 0.0);
        assert_eq!(acq(&mut l, "+1", 1061.0), 0.0);
    }

    #[test]
    fn multi_slot_retry_waits_for_all_slots() {
        let mut l = limiter(3, 300.0);
        assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        assert_eq!(acq(&mut l, "+1", 1100.0), 0.0);
        assert_eq!(acq(&mut l, "+1", 1200.0), 0.0);
        assert_eq!(
            l.try_acquire_many("+1", 2, 1250.0, &mut NoJitter).unwrap(),
            150.0
        );
        assert_eq!(
            l.try_acquire_many("+1", 2, 1400.0, &mut NoJitter).unwrap(),
            0.0
        );
    }

    #[test]
    fn limit_is_per_account() {
        let mut l = limiter(1, 60.0);
        assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        assert!(acq(&mut l, "+1", 1000.0) > 0.0);
        assert_eq!(acq(&mut l, "+2", 1000.0), 0.0);
    }

    #[test]
    fn jitter_added_to_retry() {
        let mut l = ResolveRateLimiter::with_jitter(1, 60.0, 5.0, None, None).unwrap();
        assert_eq!(l.try_acquire("+1", 1000.0, &mut MaxJitter).unwrap(), 0.0);
        assert_eq!(l.try_acquire("+1", 1000.0, &mut MaxJitter).unwrap(), 65.0);
    }

    #[test]
    fn reset_clears_history() {
        let mut l = limiter(1, 60.0);
        assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        assert!(acq(&mut l, "+1", 1000.0) > 0.0);
        l.reset(Some("+1"));
        assert_eq!(acq(&mut l, "+1", 1000.0), 0.0);
        acq(&mut l, "+2", 1000.0);
        l.reset(None);
        assert_eq!(acq(&mut l, "+2", 1000.0), 0.0);
    }

    #[test]
    fn sustained_tier_caps_accumulated_volume() {
        let mut l = tiered(20, 60);
        let mut allowed = 0;
        let mut now = 0.0;
        for _ in 0..180 {
            for _ in 0..20 {
                if acq(&mut l, "+1", now) == 0.0 {
                    allowed += 1;
                }
            }
            now += 60.0;
        }
        assert!(allowed <= 180);
    }

    #[test]
    fn without_sustained_tier_volume_is_uncapped() {
        let mut l = limiter(20, 60.0);
        let mut allowed = 0;
        let mut now = 0.0;
        for _ in 0..180 {
            for _ in 0..20 {
                if acq(&mut l, "+1", now) == 0.0 {
                    allowed += 1;
                }
            }
            now += 60.0;
        }
        assert_eq!(allowed, 3600);
    }

    #[test]
    fn sustained_window_slides() {
        let mut l = tiered(60, 60);
        for _ in 0..60 {
            assert_eq!(acq(&mut l, "+1", 0.0), 0.0);
        }
        assert!(acq(&mut l, "+1", 60.0) > 0.0);
        assert_eq!(acq(&mut l, "+1", 3600.0), 0.0);
    }

    #[test]
    fn both_windows_full_returns_the_longer_wait() {
        let mut l = tiered(1, 1);
        assert_eq!(acq(&mut l, "+1", 0.0), 0.0);
        assert_eq!(acq(&mut l, "+1", 0.0), 3600.0);
    }

    #[test]
    fn sustained_tier_is_per_account_and_resets() {
        let mut l = tiered(20, 1);
        assert_eq!(acq(&mut l, "+1", 0.0), 0.0);
        assert!(acq(&mut l, "+1", 0.0) > 0.0);
        assert_eq!(acq(&mut l, "+2", 0.0), 0.0);
        l.reset(Some("+1"));
        assert_eq!(acq(&mut l, "+1", 0.0), 0.0);
        l.reset(None);
        assert_eq!(acq(&mut l, "+2", 0.0), 0.0);
    }

    #[test]
    fn construction_errors() {
        assert_eq!(
            ResolveRateLimiter::with_jitter(20, 60.0, 5.0, Some(60), None).unwrap_err(),
            FloodgateError::SustainedPairIncomplete
        );
        assert_eq!(
            ResolveRateLimiter::with_jitter(20, 60.0, 5.0, None, Some(3600.0)).unwrap_err(),
            FloodgateError::SustainedPairIncomplete
        );
        assert_eq!(
            ResolveRateLimiter::with_jitter(20, 60.0, 5.0, Some(60), Some(30.0)).unwrap_err(),
            FloodgateError::SustainedWindowTooNarrow
        );
        assert_eq!(
            ResolveRateLimiter::with_jitter(20, 60.0, 5.0, Some(60), Some(f64::INFINITY))
                .unwrap_err(),
            FloodgateError::SustainedWindowNotFinite
        );
        assert_eq!(
            ResolveRateLimiter::with_jitter(1, 0.0, 0.0, None, None).unwrap_err(),
            FloodgateError::InvalidWindow
        );
        assert_eq!(
            ResolveRateLimiter::with_jitter(1, f64::NAN, 0.0, None, None).unwrap_err(),
            FloodgateError::InvalidWindow
        );
    }

    #[test]
    fn slot_errors() {
        let mut l = tiered(20, 5);
        assert_eq!(
            l.try_acquire_many("+1", 6, 0.0, &mut NoJitter).unwrap_err(),
            FloodgateError::SlotsAboveSustainedMax
        );
        assert_eq!(
            l.try_acquire_many("+1", 21, 0.0, &mut NoJitter)
                .unwrap_err(),
            FloodgateError::SlotsAboveMax
        );
        assert_eq!(
            l.try_acquire_many("+1", 0, 0.0, &mut NoJitter).unwrap_err(),
            FloodgateError::SlotsBelowOne
        );
    }

    #[test]
    fn used_prunes_and_ignores_unknown_keys() {
        let mut l = limiter(5, 60.0);
        assert_eq!(l.used("+1", 0.0), 0);
        acq(&mut l, "+1", 0.0);
        acq(&mut l, "+1", 30.0);
        assert_eq!(l.used("+1", 30.0), 2);
        assert_eq!(l.used("+1", 60.0), 1);
        assert_eq!(l.used("+1", 90.0), 0);
    }

    #[test]
    fn spec_helpers() {
        let spec = RateLimitSpec::new(3, 300.0).with_sustained(12, 3600.0);
        assert_eq!(spec.effective_jitter(), 15.0);
        assert_eq!(spec.with_jitter(0.0).effective_jitter(), 0.0);
        let mut l = ResolveRateLimiter::new(&spec.with_jitter(0.0)).unwrap();
        assert_eq!(acq(&mut l, "+1", 0.0), 0.0);
    }
}
