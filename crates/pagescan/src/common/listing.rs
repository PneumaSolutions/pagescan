//! Listing scanners without letting one driver block the others.
//!
//! Each device's sources are read on its own thread, and the caller waits
//! at most a fixed time for all of them. A device whose driver does not
//! answer in time is reported with no sources and an `error`. Its thread is
//! abandoned: it owns everything it uses (only an owned device ID goes in,
//! only plain data comes out), so it can stay blocked in the driver without
//! touching anything the caller frees, and it cannot keep the process alive
//! (see [`running_threads`]).
//!
//! The same physical scanner can show up twice on Windows: once through
//! Windows' eSCL class driver and once through the vendor's own WIA driver.
//! [`remove_duplicates`] keeps one of them.
use crate::{Device, Source};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// How long `list` waits for one device's sources.
pub const SOURCE_TIMEOUT: Duration = Duration::from_secs(8);

/// Message for a device whose driver did not answer within the deadline.
pub const NO_RESPONSE: &str =
    "The scanner driver did not respond. Turn the scanner off and on, or try again.";

/// Worker threads that have not finished yet.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Number of worker threads still running, typically because a driver call
/// never returned. They hold no locks or resources shared with the caller,
/// but a process that wants to exit while one is running should exit
/// without waiting for them (the CLI does).
pub fn running_threads() -> usize {
    RUNNING.load(Ordering::Acquire)
}

/// Decrements [`RUNNING`] when the worker ends, even by panic.
struct Running;
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Run `work` on a new detached thread, sending its result to `sender`.
/// Returns false if the thread could not be started.
fn spawn<T: Send + 'static>(
    name: &str,
    sender: mpsc::Sender<T>,
    work: impl FnOnce() -> T + Send + 'static,
) -> bool {
    RUNNING.fetch_add(1, Ordering::AcqRel);
    let started = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _running = Running;
            // The receiver is gone if the caller stopped waiting.
            let _ = sender.send(work());
        });
    if started.is_err() {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
    started.is_ok()
}

/// Run `work` on its own thread and wait at most `timeout` for it.
/// `None` means it did not finish in time (or could not start); the thread
/// is then left to finish, or not, on its own.
pub fn call_with_timeout<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = mpsc::channel();
    if !spawn("pagescan-call", sender, work) {
        return None;
    }
    receiver.recv_timeout(timeout).ok()
}

/// A scanner found by enumeration, before its sources are read.
#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    /// Plug and Play container ID (one per physical device), if known.
    pub container: Option<String>,
    /// True when Windows' eSCL class driver serves this device.
    pub escl: bool,
}

/// A device with its sources (or why it has none).
#[derive(Clone, Debug)]
pub struct Listed {
    pub device: Device,
    pub container: Option<String>,
    pub escl: bool,
    /// False when the driver did not answer in time.
    pub answered: bool,
}

/// Read every candidate's sources in parallel, each on its own thread with
/// its own call to `query`, waiting at most `timeout` in total. Order is kept.
pub fn read_sources<F>(candidates: Vec<Candidate>, timeout: Duration, query: F) -> Vec<Listed>
where
    F: Fn(&str) -> Result<Vec<Source>, String> + Send + Sync + 'static,
{
    let deadline = Instant::now() + timeout;
    let query = Arc::new(query);
    let (sender, receiver) = mpsc::channel();
    let mut results: Vec<Option<Result<Vec<Source>, String>>> = vec![None; candidates.len()];
    let mut waiting = 0;
    for (index, candidate) in candidates.iter().enumerate() {
        let query = query.clone();
        let id = candidate.id.clone();
        let sender = sender.clone();
        if spawn("pagescan-sources", sender, move || (index, query(&id))) {
            waiting += 1;
        } else {
            results[index] = Some(Err("Could not start a thread to read the sources.".into()));
        }
    }
    drop(sender);
    while waiting > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(left) {
            Ok((index, result)) => {
                results[index] = Some(result);
                waiting -= 1;
            }
            Err(_) => break,
        }
    }
    candidates
        .into_iter()
        .zip(results)
        .map(|(candidate, result)| {
            let answered = result.is_some();
            let (sources, error) = match result {
                Some(Ok(sources)) => (sources, None),
                Some(Err(e)) => (vec![], Some(e)),
                None => (vec![], Some(NO_RESPONSE.to_string())),
            };
            Listed {
                device: Device {
                    id: candidate.id,
                    name: candidate.name,
                    sources,
                    error,
                    driver: crate::Driver::native(),
                },
                container: candidate.container,
                escl: candidate.escl,
                answered,
            }
        })
        .collect()
}

fn same_name(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// True when `a` and `b` are the same physical scanner seen through two
/// drivers. Deliberately narrow: at least one of them must be an eSCL device,
/// and either both have the same container ID, or (when a container ID is
/// missing) one is eSCL, the other is not, and their names are identical.
fn same_scanner(a: &Listed, b: &Listed) -> bool {
    if !(a.escl || b.escl) {
        return false;
    }
    match (&a.container, &b.container) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => a.escl != b.escl && same_name(&a.device.name, &b.device.name),
    }
}

/// Which of two duplicates to keep: higher wins.
fn rank(listed: &Listed) -> (bool, bool, bool, bool) {
    let escl_id = listed
        .device
        .id
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("SWD\\Escl\\"));
    (
        // Answered with sources, then answered at all,
        listed.answered && !listed.device.sources.is_empty(),
        listed.answered,
        // then eSCL (proven to scan), preferably under its eSCL device ID.
        listed.escl,
        escl_id,
    )
}

/// Keep one entry per physical scanner (see `same_scanner`). Returns the
/// devices to list, in their original order, and `(dropped, kept)` IDs.
pub fn remove_duplicates(listed: Vec<Listed>) -> (Vec<Device>, Vec<(String, String)>) {
    let mut kept: Vec<Listed> = Vec::with_capacity(listed.len());
    let mut dropped = Vec::new();
    for entry in listed {
        match kept.iter_mut().find(|k| same_scanner(k, &entry)) {
            Some(existing) if rank(&entry) > rank(existing) => {
                let old = std::mem::replace(existing, entry);
                dropped.push((old.device.id, existing.device.id.clone()));
            }
            Some(existing) => dropped.push((entry.device.id, existing.device.id.clone())),
            None => kept.push(entry),
        }
    }
    (kept.into_iter().map(|l| l.device).collect(), dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceKind;

    fn flatbed() -> Vec<Source> {
        vec![Source {
            id: "flatbed".into(),
            kind: SourceKind::Flatbed,
            duplex: false,
        }]
    }

    fn candidate(id: &str, name: &str, container: Option<&str>, escl: bool) -> Candidate {
        Candidate {
            id: id.into(),
            name: name.into(),
            container: container.map(Into::into),
            escl,
        }
    }

    fn listed(id: &str, name: &str, container: Option<&str>, escl: bool, ok: bool) -> Listed {
        Listed {
            device: Device {
                id: id.into(),
                name: name.into(),
                sources: if ok { flatbed() } else { vec![] },
                error: if ok { None } else { Some(NO_RESPONSE.into()) },
                driver: crate::Driver::native(),
            },
            container: container.map(Into::into),
            escl,
            answered: ok,
        }
    }

    const ESCL: &str = "SWD\\Escl\\3ebf34d4-7062-4fdc-9f58-9c98295ca96e";
    const VENDOR: &str = "{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0001";
    const BOX: &str = "{3ebf34d4-7062-4fdc-9f58-9c98295ca96e}";

    #[test]
    fn a_hung_device_does_not_block_the_others() {
        let candidates = vec![
            candidate("fast", "Fast", None, false),
            candidate("hung", "Hung", None, false),
            candidate("broken", "Broken", None, false),
        ];
        let started = Instant::now();
        let result = read_sources(candidates, Duration::from_millis(500), |id| match id {
            // Blocks forever, like a driver that never returns.
            "hung" => loop {
                std::thread::park();
            },
            "broken" => Err("The scanner is unavailable.".into()),
            _ => Ok(flatbed()),
        });
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        let ids: Vec<_> = result.iter().map(|l| l.device.id.as_str()).collect();
        assert_eq!(ids, ["fast", "hung", "broken"]);
        assert!(result[0].answered && result[0].device.error.is_none());
        assert_eq!(result[0].device.sources.len(), 1);
        assert!(!result[1].answered);
        assert!(result[1].device.sources.is_empty());
        assert_eq!(result[1].device.error.as_deref(), Some(NO_RESPONSE));
        assert!(result[2].answered);
        assert_eq!(
            result[2].device.error.as_deref(),
            Some("The scanner is unavailable.")
        );
        // The hung worker is still counted as running, so the CLI knows to
        // exit without waiting for it.
        assert!(running_threads() >= 1);
    }

    #[test]
    fn a_slow_device_that_answers_in_time_is_kept() {
        let candidates = vec![candidate("slow", "Slow", None, false)];
        let result = read_sources(candidates, Duration::from_secs(5), |_| {
            std::thread::sleep(Duration::from_millis(200));
            Ok(flatbed())
        });
        assert!(result[0].answered);
        assert_eq!(result[0].device.sources.len(), 1);
    }

    #[test]
    fn call_with_timeout_gives_up_on_a_hung_call() {
        assert_eq!(call_with_timeout(Duration::from_secs(5), || 7), Some(7));
        let started = Instant::now();
        let hung: Option<()> = call_with_timeout(Duration::from_millis(200), || {
            loop {
                std::thread::park();
            }
        });
        assert!(hung.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn hung_vendor_device_is_dropped_in_favor_of_escl() {
        // The HP 3301 case: same container, vendor driver hung.
        let (devices, dropped) = remove_duplicates(vec![
            listed(
                ESCL,
                "HP Color LaserJet Pro MFP 3301 [0B5F1B]",
                Some(BOX),
                true,
                true,
            ),
            listed(
                VENDOR,
                "HPI0B5F1B (HP Color LaserJet Pro MFP 3301)",
                Some(BOX),
                false,
                false,
            ),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, ESCL);
        assert_eq!(dropped, vec![(VENDOR.to_string(), ESCL.to_string())]);
    }

    #[test]
    fn device_that_answered_wins_even_if_listed_second() {
        let (devices, _) = remove_duplicates(vec![
            listed(ESCL, "HP", Some(BOX), true, false),
            listed(VENDOR, "HPI", Some(BOX), false, true),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, VENDOR);
        // Both answered: eSCL wins, wherever it is in the list.
        let (devices, _) = remove_duplicates(vec![
            listed(VENDOR, "HPI", Some(BOX), false, true),
            listed(ESCL, "HP", Some(BOX), true, true),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, ESCL);
    }

    #[test]
    fn same_escl_scanner_under_two_ids_prefers_the_escl_id() {
        let driver_key = "{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0000";
        let (devices, _) = remove_duplicates(vec![
            listed(driver_key, "HP", Some(BOX), true, true),
            listed(ESCL, "HP", Some(BOX), true, true),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, ESCL);
    }

    #[test]
    fn name_match_is_used_only_without_container_ids() {
        let (devices, _) = remove_duplicates(vec![
            listed(ESCL, "Scanner X", None, true, true),
            listed(VENDOR, "scanner x ", None, false, false),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, ESCL);
    }

    #[test]
    fn different_scanners_are_never_merged() {
        let other = Some("{11111111-2222-3333-4444-555555555555}");
        let cases = vec![
            // Different containers, even with the same name.
            vec![
                listed(ESCL, "HP", Some(BOX), true, true),
                listed(VENDOR, "HP", other, false, true),
            ],
            // Two identical vendor (non-eSCL) scanners: no eSCL involved.
            vec![
                listed("{A}\\0001", "Canon LiDE", Some(BOX), false, true),
                listed("{A}\\0002", "Canon LiDE", Some(BOX), false, true),
            ],
            // Two eSCL scanners with the same name but unknown containers.
            vec![
                listed("SWD\\Escl\\1", "HP 3301", None, true, true),
                listed("SWD\\Escl\\2", "HP 3301", None, true, true),
            ],
            // No container, different names.
            vec![
                listed(
                    ESCL,
                    "HP Color LaserJet Pro MFP 3301 [0B5F1B]",
                    None,
                    true,
                    true,
                ),
                listed(
                    VENDOR,
                    "HPI0B5F1B (HP Color LaserJet Pro MFP 3301)",
                    None,
                    false,
                    true,
                ),
            ],
            // Empty names never match.
            vec![
                listed(ESCL, "", None, true, true),
                listed(VENDOR, "", None, false, true),
            ],
        ];
        for case in cases {
            let (devices, dropped) = remove_duplicates(case);
            assert_eq!(devices.len(), 2, "{devices:?}");
            assert!(dropped.is_empty());
        }
    }
}
