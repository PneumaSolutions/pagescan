//! Run work on another thread (macOS: the main thread) from a caller that
//! may be on a thread of its own, and wait for the answer.
//!
//! ImageCaptureCore only calls back on the main thread, so listing scanners
//! must run there. A caller on a worker thread (a GUI app's "looking for
//! scanners" progress window, say) cannot be refused, so the work is posted
//! to the main thread and the caller waits.
//!
//! The wait is bounded, so it cannot deadlock: if the main thread is itself
//! blocked waiting for this caller (or is not running its run loop at all),
//! the work never starts, the caller gives up after `start_within` with an
//! error, and the late job finds itself abandoned and does nothing. Once the
//! work has started, the caller waits for it, since the main thread is then
//! really running it.
use crate::ScanError;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::Duration,
};

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const ABANDONED: u8 = 2;

pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// Post `work` with `post` (which must arrange for the job to run on the
/// target thread) and return its result. `start_within` is how long the
/// target thread has to begin it.
pub(crate) fn run_via<T: Send + 'static>(
    post: impl FnOnce(Job),
    start_within: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ScanError> {
    let state = Arc::new(AtomicU8::new(QUEUED));
    let (sender, receiver) = mpsc::channel();
    let job_state = state.clone();
    post(Box::new(move || {
        if job_state
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = sender.send(work());
        }
    }));
    match receiver.recv_timeout(start_within) {
        Ok(result) => Ok(result),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if state
                .compare_exchange(QUEUED, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Err(ScanError::new(
                    "The main thread did not respond, so scanners could not be listed. The program must keep its main thread running its event loop (or call list_scanners from the main thread).",
                ));
            }
            // It started just now; the main thread is running it.
            receiver.recv().map_err(|_| stopped())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(stopped()),
    }
}

fn stopped() -> ScanError {
    ScanError::new("Listing scanners on the main thread stopped unexpectedly.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn work_runs_on_the_target_thread_and_the_caller_gets_the_result() {
        let caller = std::thread::current().id();
        let post = |job: Job| {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                job();
            });
        };
        let ran_on = run_via(post, Duration::from_secs(5), || std::thread::current().id()).unwrap();
        assert_ne!(ran_on, caller);
    }

    #[test]
    fn a_target_that_never_runs_it_is_an_error_not_a_deadlock() {
        // A main thread that is blocked waiting for this caller never takes
        // the job; the caller gives up, and the job, if it ever runs, skips
        // the work.
        let ran = Arc::new(AtomicBool::new(false));
        let late: Arc<std::sync::Mutex<Option<Job>>> = Arc::default();
        let slot = late.clone();
        let flag = ran.clone();
        let started = std::time::Instant::now();
        let result = run_via(
            move |job| *slot.lock().unwrap() = Some(job),
            Duration::from_millis(200),
            move || flag.store(true, Ordering::SeqCst),
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(result.unwrap_err().message.contains("main thread"));
        let job = late.lock().unwrap().take().unwrap();
        job();
        assert!(!ran.load(Ordering::SeqCst), "abandoned work must not run");
    }

    #[test]
    fn work_that_has_started_is_waited_for_past_the_start_window() {
        let post = |job: Job| {
            std::thread::spawn(job);
        };
        let result = run_via(post, Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_millis(400));
            7
        });
        assert_eq!(result.unwrap(), 7);
    }

    #[test]
    fn a_job_dropped_without_running_is_an_error() {
        let result = run_via(drop, Duration::from_secs(5), || 1);
        assert!(result.is_err());
    }
}
