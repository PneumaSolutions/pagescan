//! Needs a scanner with a flatbed. In one process, as a long-running app would: scan and cancel while connecting, scan,
//! scan and cancel partway, then scan again. Each later scan should work after a cancel.
#[cfg(target_os = "macos")]
fn main() {
    use std::time::{Duration, Instant};
    let devices = pagescan::list_scanners().expect("list");
    let id = devices.first().expect("a scanner").id.clone();
    let mut options = pagescan::ScanOptions::new(&id);
    options.source = pagescan::SourceChoice::Flatbed;
    options.dpi = 150;
    options.color = pagescan::ColorMode::Gray;
    for (attempt, cancel_after) in [
        (1, Some(Duration::from_millis(200))),
        (2, None),
        (3, Some(Duration::from_millis(1500))),
        (4, None),
    ] {
        let canceller = cancel_after.map(|after| {
            std::thread::spawn(move || {
                std::thread::sleep(after);
                pagescan::cancel();
            })
        });
        let started = Instant::now();
        let outcome = pagescan::scan(&options, |_| {});
        if let Some(handle) = canceller {
            handle.join().unwrap();
        }
        println!(
            "scan {attempt} (cancel after {cancel_after:?}): {} page(s), error {:?}, in {:.1?}",
            outcome.pages.len(),
            outcome.error.map(|e| e.message),
            started.elapsed()
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
