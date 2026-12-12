//! Time and jitter sources for the flood gate.
//!
//! The gate and the breaker never read the system clock or a global RNG directly: both are
//! injected, so tests drive them with a manual clock and a fixed jitter.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// A monotonic clock in seconds. Only differences between readings matter.
pub trait Clock: Send + Sync {
    /// Current time in seconds.
    fn now(&self) -> f64;
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now(&self) -> f64 {
        (**self).now()
    }
}

/// Source of the random spread added to every deferral.
pub trait Jitter: Send {
    /// A uniformly distributed value in `[low, high]`.
    fn uniform(&mut self, low: f64, high: f64) -> f64;
}

/// The process monotonic clock, counted from construction.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// Starts counting now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }
}

/// A clock that only moves when told to. Shared through `Arc` between a gate and a breaker.
#[derive(Debug, Default)]
pub struct ManualClock {
    bits: AtomicU64,
}

impl ManualClock {
    /// A clock reading `start` seconds.
    #[must_use]
    pub fn new(start: f64) -> Self {
        Self {
            bits: AtomicU64::new(start.to_bits()),
        }
    }

    /// Sets the reading.
    pub fn set(&self, now: f64) {
        self.bits.store(now.to_bits(), Ordering::SeqCst);
    }

    /// Moves the reading forward by `seconds`.
    pub fn advance(&self, seconds: f64) {
        self.set(self.now() + seconds);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::SeqCst))
    }
}

/// Jitter that always returns the lower bound (no spread).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoJitter;

impl Jitter for NoJitter {
    fn uniform(&mut self, low: f64, _high: f64) -> f64 {
        low
    }
}

/// A small `SplitMix64` generator. The jitter only spreads retries apart, so statistical
/// quality is not a concern; it is seeded from the std hasher's per-process random keys.
#[derive(Debug, Clone)]
pub struct SplitMixJitter {
    state: u64,
}

impl SplitMixJitter {
    /// A generator with a fixed seed.
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    /// A generator seeded per process.
    #[must_use]
    pub fn from_entropy() -> Self {
        Self::with_seed(RandomState::new().hash_one(Instant::now()))
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A float in `[0, 1)`.
    #[allow(clippy::cast_precision_loss)]
    fn next_unit(&mut self) -> f64 {
        // 53 random bits, exactly representable.
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

impl Default for SplitMixJitter {
    fn default() -> Self {
        Self::from_entropy()
    }
}

impl Jitter for SplitMixJitter {
    fn uniform(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.next_unit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_moves_only_when_told() {
        let clock = ManualClock::new(1000.0);
        assert!((clock.now() - 1000.0).abs() < f64::EPSILON);
        clock.advance(2.5);
        assert!((clock.now() - 1002.5).abs() < f64::EPSILON);
        let shared = Arc::new(ManualClock::new(5.0));
        assert!((Clock::now(&shared) - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn system_clock_is_monotonic() {
        let clock = SystemClock::default();
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a && a >= 0.0);
    }

    #[test]
    fn splitmix_stays_in_range() {
        let mut j = SplitMixJitter::with_seed(7);
        for _ in 0..1000 {
            let v = j.uniform(1.0, 3.0);
            assert!((1.0..=3.0).contains(&v));
        }
        let mut e = SplitMixJitter::default();
        assert!((0.0..=1.0).contains(&e.uniform(0.0, 1.0)));
        assert!((NoJitter.uniform(2.0, 9.0) - 2.0).abs() < f64::EPSILON);
    }
}
