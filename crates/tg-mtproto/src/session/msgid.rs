//! Client message ids and sequence numbers.

/// Generates strictly increasing client message ids.
///
/// `msg_id ≈ server_unixtime * 2^32`, divisible by 4. The server rejects ids more than 300 s in
/// the past or 30 s in the future, so the local clock is corrected by `time_offset`.
#[derive(Debug, Clone)]
pub(crate) struct MsgIds {
    /// Seconds to add to the local clock to get server time.
    pub(crate) time_offset: i32,
    last: i64,
}

impl MsgIds {
    pub(crate) const fn new(time_offset: i32) -> Self {
        Self {
            time_offset,
            last: 0,
        }
    }

    /// Server time (seconds) as estimated from the local clock.
    pub(crate) fn server_secs(&self, unix_nanos: i64) -> i64 {
        unix_nanos
            .div_euclid(1_000_000_000)
            .saturating_add(i64::from(self.time_offset))
    }

    pub(crate) fn next(&mut self, unix_nanos: i64) -> i64 {
        let secs = self.server_secs(unix_nanos);
        let nanos = unix_nanos.rem_euclid(1_000_000_000);
        // nanos * 2^32 / 1e9 < 2^32 fits comfortably in i64.
        let frac = nanos.saturating_mul(1 << 32) / 1_000_000_000;
        let id = (secs.wrapping_shl(32) | frac) & !3;
        let id = id.max(self.last.saturating_add(4));
        self.last = id;
        id
    }

    /// Corrects the clock from the id of a message the server just sent.
    ///
    /// The last id is kept, so ids stay monotonic within the session. Returns
    /// whether the offset moved backwards by more than a few seconds, in which case the caller
    /// should start a new session.
    pub(crate) fn correct(&mut self, server_msg_id: i64, unix_nanos: i64) -> bool {
        let server_secs = server_msg_id >> 32;
        let local = unix_nanos.div_euclid(1_000_000_000);
        let new = i32::try_from(server_secs.saturating_sub(local)).unwrap_or(self.time_offset);
        let backwards = new < self.time_offset.saturating_sub(2);
        self.time_offset = new;
        if backwards {
            self.last = 0;
        }
        backwards
    }

    pub(crate) fn reset(&mut self) {
        self.last = 0;
    }
}

/// Sequence numbers within a session.
#[derive(Debug, Clone, Default)]
pub(crate) struct SeqNo {
    counter: i32,
}

impl SeqNo {
    pub(crate) fn next(&mut self, content_related: bool) -> i32 {
        let base = self.counter.wrapping_mul(2);
        if content_related {
            self.counter = self.counter.wrapping_add(1);
            base.wrapping_add(1)
        } else {
            base
        }
    }

    pub(crate) fn reset(&mut self) {
        self.counter = 0;
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects, clippy::many_single_char_names)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_monotonic_and_aligned() {
        let mut g = MsgIds::new(0);
        let t = 1_700_000_000_123_456_789i64;
        let a = g.next(t);
        let b = g.next(t);
        let c = g.next(t - 10_000_000_000);
        assert_eq!(a % 4, 0);
        assert!(b > a && c > b);
        assert_eq!(a >> 32, 1_700_000_000);
        assert_ne!(a & 0xffff_ffff, 0);
    }

    #[test]
    fn offset_correction() {
        let mut g = MsgIds::new(0);
        let now = 1_700_000_000_000_000_000i64;
        let server = (1_700_000_100i64 << 32) | 1;
        assert!(!g.correct(server, now));
        assert_eq!(g.time_offset, 100);
        assert_eq!(g.next(now) >> 32, 1_700_000_100);
        let earlier = (1_699_999_990i64 << 32) | 1;
        assert!(g.correct(earlier, now));
        assert_eq!(g.time_offset, -10);
    }

    #[test]
    fn seqno() {
        let mut s = SeqNo::default();
        assert_eq!(s.next(true), 1);
        assert_eq!(s.next(false), 2);
        assert_eq!(s.next(true), 3);
        assert_eq!(s.next(true), 5);
        assert_eq!(s.next(false), 6);
    }
}
