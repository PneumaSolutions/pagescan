//! The handle of a scan started with [`crate::start_scan`]: its own cancel
//! flag, and a way to wait for the end.
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

struct Shared {
    /// This scan's stop flag. Nothing else sets it, so a cancel through the
    /// handle can only ever reach this scan.
    cancel: Arc<AtomicBool>,
    done: Mutex<bool>,
    ended: Condvar,
    /// The scan's inactivity clock, when it has one that a caller of the
    /// blocking `scan` must touch after its own handlers run (macOS).
    #[cfg(target_os = "macos")]
    activity: Mutex<Option<crate::common::activity::Activity>>,
}

/// A scan started with [`crate::start_scan`]. Cheap to clone, and may be used
/// from any thread. Dropping every handle does not stop the scan: it runs to
/// its end and delivers [`crate::ScanEvent::Done`] as usual.
#[derive(Clone)]
pub struct ScanHandle(Arc<Shared>);

impl std::fmt::Debug for ScanHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanHandle")
            .field("done", &self.is_done())
            .finish()
    }
}

/// Held by the scan itself; marks the handle done when dropped, however the
/// scan ends, so a waiter is never left hanging.
pub(crate) struct Finisher(Arc<Shared>);

impl ScanHandle {
    pub(crate) fn new() -> (Self, Finisher) {
        let shared = Arc::new(Shared {
            cancel: Arc::new(AtomicBool::new(false)),
            done: Mutex::new(false),
            ended: Condvar::new(),
            #[cfg(target_os = "macos")]
            activity: Mutex::new(None),
        });
        (Self(shared.clone()), Finisher(shared))
    }

    /// Stop this scan. Does not block, and does nothing once the scan has
    /// ended. The scan then ends with an error of kind
    /// [`crate::ErrorKind::Cancelled`]; the pages finished so far were
    /// already delivered.
    pub fn cancel(&self) {
        self.0.cancel.store(true, Ordering::Release);
    }

    /// Whether the scan has ended and its [`crate::ScanEvent::Done`] has been
    /// handled.
    pub fn is_done(&self) -> bool {
        *self.0.done.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Block until the scan has ended and its `Done` callback has returned.
    ///
    /// Do not call it from the event callback itself (it would wait for
    /// itself). On macOS the scan is driven by the main thread's run loop, so
    /// a caller on the main thread must not wait for it either: this call
    /// runs the run loop while it waits, which keeps the scan going but also
    /// blocks the app's own event handling. A GUI app waits on a worker
    /// thread, or just uses the `Done` event.
    pub fn wait(&self) {
        #[cfg(target_os = "macos")]
        if crate::ica::on_main_thread() {
            crate::ica::pump_until(|| self.is_done());
            return;
        }
        let mut done = self.0.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.0.ended.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Like [`wait`](Self::wait), but for at most `timeout`. Returns whether
    /// the scan has ended.
    pub fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        #[cfg(target_os = "macos")]
        if crate::ica::on_main_thread() {
            crate::ica::pump_until(|| self.is_done() || std::time::Instant::now() >= deadline);
            return self.is_done();
        }
        let mut done = self.0.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            done = self
                .0
                .ended
                .wait_timeout(done, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *done
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_activity(&self, activity: crate::common::activity::Activity) {
        *self.0.activity.lock().unwrap_or_else(|e| e.into_inner()) = Some(activity);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn touch_activity(&self) {
        if let Some(activity) = &*self.0.activity.lock().unwrap_or_else(|e| e.into_inner()) {
            activity.touch();
        }
    }

    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        self.0.cancel.clone()
    }
}

impl Drop for Finisher {
    fn drop(&mut self) {
        *self.0.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_sets_only_this_handles_flag() {
        let (one, _a) = ScanHandle::new();
        let (two, _b) = ScanHandle::new();
        one.cancel();
        assert!(one.flag().load(Ordering::Acquire));
        assert!(!two.flag().load(Ordering::Acquire));
    }

    #[test]
    fn wait_timeout_gives_up_and_reports_whether_it_ended() {
        let (handle, finisher) = ScanHandle::new();
        assert!(!handle.wait_timeout(std::time::Duration::from_millis(20)));
        drop(finisher);
        assert!(handle.wait_timeout(std::time::Duration::from_secs(5)));
    }

    #[test]
    fn wait_returns_when_the_finisher_goes_even_by_unwinding() {
        let (handle, finisher) = ScanHandle::new();
        let waiter = {
            let handle = handle.clone();
            std::thread::spawn(move || handle.wait())
        };
        let _ = std::thread::spawn(move || {
            let _held = finisher;
            panic!("the scan thread died");
        })
        .join();
        waiter.join().unwrap();
        assert!(handle.is_done());
    }
}
