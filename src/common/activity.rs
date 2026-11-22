//! The scan timeout clock. [`ScanOptions::timeout`](crate::ScanOptions::timeout)
//! is an inactivity timeout: a scan has timed out when the driver has not
//! delivered anything (a read of page data, a progress event, a page) for the
//! whole timeout. Time the caller spends inside its page callback does not
//! count, because the clock is touched again when the callback returns, and
//! a driver kept waiting for the caller (back-pressure) touches it too.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Cheap to clone; every clone shares one clock.
#[derive(Clone, Debug)]
pub(crate) struct Activity(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    base: Instant,
    timeout: Duration,
    /// Nanoseconds from `base` to the last sign of life.
    last: AtomicU64,
}

impl Activity {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self::starting_at(Instant::now(), timeout)
    }

    pub(crate) fn starting_at(now: Instant, timeout: Duration) -> Self {
        Self(Arc::new(Inner {
            base: now,
            timeout,
            last: AtomicU64::new(0),
        }))
    }

    /// The driver, or the caller's hand-over, just made progress.
    pub(crate) fn touch(&self) {
        self.touch_at(Instant::now());
    }

    pub(crate) fn touch_at(&self, now: Instant) {
        let since = u64::try_from(now.saturating_duration_since(self.0.base).as_nanos())
            .unwrap_or(u64::MAX);
        self.0.last.fetch_max(since, Ordering::AcqRel);
    }

    /// When the scan times out if nothing happens before then. A huge
    /// timeout cannot overflow.
    pub(crate) fn deadline(&self) -> Instant {
        let last = self.0.base + Duration::from_nanos(self.0.last.load(Ordering::Acquire));
        last.checked_add(self.0.timeout)
            .or_else(|| last.checked_add(Duration::from_secs(365 * 86_400)))
            .unwrap_or(last)
    }

    pub(crate) fn expired(&self, now: Instant) -> bool {
        now >= self.deadline()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deadline_moves_forward_with_every_sign_of_life() {
        let start = Instant::now();
        let clock = Activity::starting_at(start, Duration::from_secs(60));
        assert!(!clock.expired(start + Duration::from_secs(59)));
        assert!(clock.expired(start + Duration::from_secs(60)));
        // A run far longer than the timeout is fine while it keeps going.
        let mut now = start;
        for _ in 0..100 {
            now += Duration::from_secs(50);
            assert!(!clock.expired(now), "silent for only 50 s");
            clock.touch_at(now);
        }
        assert!(now - start > Duration::from_secs(60 * 80));
        assert!(clock.expired(now + Duration::from_secs(60)));
    }

    #[test]
    fn an_old_touch_never_moves_the_deadline_back() {
        let start = Instant::now();
        let clock = Activity::starting_at(start, Duration::from_secs(10));
        clock.touch_at(start + Duration::from_secs(8));
        clock.touch_at(start + Duration::from_secs(3));
        assert_eq!(clock.deadline(), start + Duration::from_secs(18));
    }

    #[test]
    fn clones_share_one_clock_and_a_huge_timeout_does_not_overflow() {
        let start = Instant::now();
        let clock = Activity::starting_at(start, Duration::MAX);
        let other = clock.clone();
        other.touch_at(start + Duration::from_secs(5));
        assert!(clock.deadline() > start + Duration::from_secs(5));
        assert!(!clock.expired(start + Duration::from_secs(1000)));
    }
}
