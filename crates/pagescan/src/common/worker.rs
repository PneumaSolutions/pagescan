//! Scans whose driver runs on a thread of its own (Windows and Linux), so a
//! driver that never returns cannot hold the caller forever.
//!
//! The caller waits for the worker with a [`Watchdog`]. Once the scan has
//! been cancelled, or has run past its timeout, the worker gets
//! [`NUDGE_AFTER`] to stop by itself; then the backend may nudge it (Linux
//! calls `sane_cancel` from the caller's thread); and after
//! [`ABANDON_AFTER`] the caller stops waiting, returns the pages it has,
//! and leaves the thread to finish, or not, on its own. Such threads are
//! counted by [`crate::stuck_driver_threads`].
use crate::common::activity::Activity;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// After a cancel or the timeout, how long the worker has to stop on its own.
pub(crate) const NUDGE_AFTER: Duration = Duration::from_secs(5);
/// After a cancel or the timeout, how long before the caller gives up on it.
pub(crate) const ABANDON_AFTER: Duration = Duration::from_secs(30);

static ABANDONED: AtomicUsize = AtomicUsize::new(0);

/// Scan threads the caller gave up on that are still running.
pub(crate) fn abandoned_threads() -> usize {
    ABANDONED.load(Ordering::Acquire)
}

/// What the caller should do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Wait,
    /// The worker has not stopped [`NUDGE_AFTER`] a cancel or the timeout.
    /// Returned once.
    Nudge,
    /// The worker has not stopped [`ABANDON_AFTER`] a cancel or the timeout.
    Abandon,
}

pub(crate) struct Watchdog {
    activity: Activity,
    stopping_since: Option<Instant>,
    nudged: bool,
}

impl Watchdog {
    pub(crate) fn new(activity: Activity) -> Self {
        Self {
            activity,
            stopping_since: None,
            nudged: false,
        }
    }

    /// The scan times out when its [`Activity`] has been quiet for the whole
    /// timeout; `cancelled` is whether this scan has been asked to stop.
    pub(crate) fn check(&mut self, now: Instant, cancelled: bool) -> Action {
        if self.stopping_since.is_none() && (cancelled || self.activity.expired(now)) {
            self.stopping_since = Some(now);
        }
        let Some(since) = self.stopping_since else {
            return Action::Wait;
        };
        let waited = now.saturating_duration_since(since);
        if waited >= ABANDON_AFTER {
            Action::Abandon
        } else if waited >= NUDGE_AFTER && !self.nudged {
            self.nudged = true;
            Action::Nudge
        } else {
            Action::Wait
        }
    }

    /// Why the scan is stopping, for the error returned when it is abandoned.
    pub(crate) fn reason(&self, cancelled: bool) -> &'static str {
        if cancelled {
            "The scan was cancelled, but the scanner driver stopped responding. Pages scanned before that are kept. You may need to restart the program before scanning again."
        } else {
            "The scan timed out: the scanner driver stopped responding. Pages scanned before that are kept. You may need to restart the program before scanning again."
        }
    }
}

/// Shared by the caller and a worker thread, so a thread the caller gave up
/// on is counted until it ends. Whichever side finishes second settles the
/// count.
#[derive(Clone, Default)]
pub(crate) struct Link(Arc<AtomicBool>);

impl Link {
    /// The caller stops waiting for the worker.
    pub(crate) fn abandon(&self) {
        if !self.0.swap(true, Ordering::AcqRel) {
            ABANDONED.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Held by the worker for as long as it runs.
    pub(crate) fn worker_guard(&self) -> WorkerGuard {
        WorkerGuard(self.0.clone())
    }
}

pub(crate) struct WorkerGuard(Arc<AtomicBool>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.0.swap(true, Ordering::AcqRel) {
            ABANDONED.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_scan_is_left_alone_until_cancelled_or_past_its_deadline() {
        let start = Instant::now();
        let mut dog = Watchdog::new(Activity::starting_at(start, Duration::from_secs(60)));
        assert_eq!(
            dog.check(start + Duration::from_secs(59), false),
            Action::Wait
        );
        assert_eq!(
            dog.check(start + Duration::from_secs(60), false),
            Action::Wait
        );
        assert_eq!(
            dog.check(start + Duration::from_secs(64), false),
            Action::Wait
        );
        assert_eq!(
            dog.check(start + Duration::from_secs(65), false),
            Action::Nudge
        );
        assert_eq!(
            dog.check(start + Duration::from_secs(66), false),
            Action::Wait,
            "nudged once"
        );
        assert_eq!(
            dog.check(start + Duration::from_secs(90), false),
            Action::Abandon
        );
    }

    #[test]
    fn a_scan_that_keeps_delivering_is_never_timed_out() {
        let start = Instant::now();
        let clock = Activity::starting_at(start, Duration::from_secs(60));
        let mut dog = Watchdog::new(clock.clone());
        // Two hours of a feeder run that never goes quiet for a minute.
        let mut now = start;
        for _ in 0..240 {
            now += Duration::from_secs(30);
            assert_eq!(dog.check(now, false), Action::Wait);
            clock.touch_at(now);
        }
        // Then it goes quiet.
        assert_eq!(
            dog.check(now + Duration::from_secs(60), false),
            Action::Wait
        );
        assert_eq!(
            dog.check(now + Duration::from_secs(60) + NUDGE_AFTER, false),
            Action::Nudge
        );
    }

    #[test]
    fn a_cancel_starts_the_grace_period() {
        let start = Instant::now();
        let mut dog = Watchdog::new(Activity::starting_at(start, Duration::from_secs(3600)));
        assert_eq!(dog.check(start, false), Action::Wait);
        let cancel = start + Duration::from_secs(10);
        assert_eq!(dog.check(cancel, true), Action::Wait);
        assert_eq!(dog.check(cancel + NUDGE_AFTER, true), Action::Nudge);
        assert_eq!(dog.check(cancel + ABANDON_AFTER, true), Action::Abandon);
        assert!(dog.reason(true).contains("cancelled"));
        assert!(dog.reason(false).contains("timed out"));
    }

    #[test]
    fn an_abandoned_thread_is_counted_until_it_ends() {
        let before = abandoned_threads();
        let link = Link::default();
        let guard = link.worker_guard();
        link.abandon();
        assert_eq!(abandoned_threads(), before + 1);
        drop(guard);
        assert_eq!(abandoned_threads(), before);
        // A worker that ended first is never counted.
        let link = Link::default();
        drop(link.worker_guard());
        link.abandon();
        assert_eq!(abandoned_threads(), before);
    }
}
