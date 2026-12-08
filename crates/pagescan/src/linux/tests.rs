//! End-to-end tests against SANE's `test` backend. They only run when
//! `PAGESCAN_SANE_TEST=1`, because they need SANE installed with the test
//! backend enabled; CI sets `SANE_CONFIG_DIR` to a folder whose `dll.conf`
//! lists `test`. The test backend's feeder holds 10 sheets.
use super::*;
use crate::SourceChoice;

fn enabled() -> bool {
    std::env::var_os("PAGESCAN_SANE_TEST").is_some()
}

/// One test at a time: [`cancel`] reaches the scan started last, as in an app, which scans one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn options(source: SourceChoice) -> ScanOptions {
    let mut options = ScanOptions::new("test:0");
    options.source = source;
    options.dpi = 75;
    options.color = ColorMode::Gray;
    options
}

#[test]
fn test_backend_is_listed_with_flatbed_and_feeder() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let devices = devices().unwrap();
    let device = devices
        .iter()
        .find(|d| d.id == "test:0")
        .expect("test:0 listed");
    assert!(device.error.is_none(), "{:?}", device.error);
    let kinds: Vec<SourceKind> = device.sources.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [SourceKind::Flatbed, SourceKind::Feeder]);
}

#[test]
fn flatbed_gives_one_full_bed_page_at_the_requested_dpi() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let outcome = crate::scan(&options(SourceChoice::Flatbed), |_| {});
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.pages.len(), 1);
    let page = &outcome.pages[0];
    assert!(matches!(page, DynamicImage::ImageLuma8(_)));
    // The full 200 mm bed at 75 DPI, not the backend's 80 mm default.
    assert!(
        (585..=595).contains(&page.width()),
        "width {}",
        page.width()
    );
}

#[test]
fn feeder_delivers_every_sheet_in_order_then_stops_when_empty() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let mut delivered = vec![];
    let mut done = vec![];
    let outcome = crate::scan_with_pages(
        &options(SourceChoice::Feeder),
        |event| {
            if let Progress::PageDone(n) = event {
                done.push(n);
            }
        },
        |n, page| {
            assert!(matches!(page, DynamicImage::ImageLuma8(_)));
            delivered.push(n);
        },
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    // Streamed: handed over, not kept.
    assert!(outcome.pages.is_empty());
    assert_eq!(outcome.delivered, 10);
    assert_eq!(delivered, (1..=10).collect::<Vec<_>>());
    assert_eq!(done, delivered);
}

#[test]
fn color_pages_come_back_as_rgb() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let mut options = options(SourceChoice::Auto);
    options.color = ColorMode::Color;
    let outcome = crate::scan(&options, |_| {});
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(matches!(outcome.pages[0], DynamicImage::ImageRgb8(_)));
}

#[test]
fn cancel_keeps_the_pages_already_scanned() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let outcome = crate::scan_with_pages(
        &options(SourceChoice::Feeder),
        |_| {},
        |n, _| {
            if n == 2 {
                cancel();
            }
        },
    );
    // The page after the cancel may already be read, and is kept; none after it is.
    assert!(
        (2..=3).contains(&outcome.page_count()),
        "{}",
        outcome.page_count()
    );
    assert!(outcome.error.unwrap().message.contains("cancelled"));
}

#[test]
fn an_unknown_device_is_an_error_not_a_hang() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let mut options = options(SourceChoice::Auto);
    options.device = "test:99".into();
    let outcome = crate::scan(&options, |_| {});
    assert!(outcome.pages.is_empty());
    assert_eq!(outcome.error.unwrap().kind, crate::ErrorKind::NotFound);
}

#[test]
fn duplex_on_a_one_sided_feeder_is_refused() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let mut options = options(SourceChoice::Feeder);
    options.duplex = true;
    let outcome = crate::scan(&options, |_| {});
    assert!(outcome.error.unwrap().message.contains("both sides"));
}

#[test]
fn numeric_options_must_be_numbers_of_a_size_the_buffer_holds() {
    let info = |kind, size| OptionInfo {
        kind,
        size,
        ..OptionInfo::default()
    };
    assert_eq!(info(ffi::TYPE_INT, 4).word_count(), Some(1));
    assert_eq!(info(ffi::TYPE_FIXED, 8).word_count(), Some(2));
    assert_eq!(info(ffi::TYPE_STRING, 4).word_count(), None);
    assert_eq!(info(ffi::TYPE_INT, 0).word_count(), None);
    assert_eq!(info(ffi::TYPE_INT, -4).word_count(), None);
    assert_eq!(info(ffi::TYPE_INT, 6).word_count(), None);
    assert_eq!(info(ffi::TYPE_INT, 4 * 1025).word_count(), None);
}

#[test]
fn a_scan_waits_only_so_long_for_one_stuck_in_sane() {
    // Something else holds the lock (as a scan thread stuck in a backend
    // would hold SANE's): the next operation gives up with an error instead
    // of hanging.
    static LOCK: Mutex<()> = Mutex::new(());
    let wait = Duration::from_millis(300);
    let held = LOCK.lock().unwrap();
    let started = Instant::now();
    let Err(error) = lock_within(&LOCK, wait) else {
        panic!("taken while held")
    };
    assert!(started.elapsed() >= wait);
    assert!(error.message.contains("earlier scan"), "{}", error.message);
    drop(held);
    assert!(lock_within(&LOCK, wait).is_ok());
}

fn modes(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn brother_gray_is_true_gray_never_the_dithered_mode() {
    // Brother brscan backends, in the order they list them.
    let brother = modes(&[
        "Black & White",
        "Gray[Error Diffusion]",
        "True Gray",
        "24bit Color",
        "24bit Color[Fast]",
    ]);
    assert_eq!(
        mode_candidates(&brother, ColorMode::Gray),
        modes(&["True Gray"])
    );
    assert_eq!(
        mode_candidates(&brother, ColorMode::Color)[0],
        "24bit Color"
    );
    // Only dithered modes: nothing is chosen, and the page is converted.
    let only_dithered = modes(&["Black & White", "Gray[Error Diffusion]"]);
    assert!(mode_candidates(&only_dithered, ColorMode::Gray).is_empty());
}

#[test]
fn ordinary_backends_still_get_their_usual_modes() {
    let epson = modes(&["Lineart", "Gray", "Color"]);
    assert_eq!(mode_candidates(&epson, ColorMode::Gray), modes(&["Gray"]));
    assert_eq!(mode_candidates(&epson, ColorMode::Color), modes(&["Color"]));
    let odd = modes(&["Lineart", "Grayscale (8 bit)", "Colour (24 bit)"]);
    assert_eq!(
        mode_candidates(&odd, ColorMode::Gray),
        modes(&["Grayscale (8 bit)"])
    );
}

#[test]
fn a_cancel_nudge_that_blocks_does_not_hold_the_caller() {
    let (release, gate) = mpsc::channel::<()>();
    let started = Instant::now();
    nudge_in_background(move || {
        let _ = gate.recv();
    });
    assert!(started.elapsed() < Duration::from_millis(500));
    drop(release);
}

#[test]
fn a_long_run_that_keeps_delivering_is_not_cut_off_by_the_timeout() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    // 10 sheets, each handled for 400 ms: the run lasts about 4 s, far past
    // the 1.5 s timeout, but the driver is never silent for that long.
    let mut options = options(SourceChoice::Feeder);
    options.timeout = Duration::from_millis(1500);
    let outcome = crate::scan_with_pages(
        &options,
        |_| {},
        |_, _| {
            std::thread::sleep(Duration::from_millis(400));
        },
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.delivered, 10);
}

#[test]
fn a_cancel_reaches_the_scan_in_progress_however_early_and_never_the_next() {
    let _serial = serial();
    let first = ScanFlag::begin();
    cancel();
    assert!(
        first.0.load(Ordering::Acquire),
        "a cancel before the scan holds SANE is kept"
    );
    drop(first);
    cancel();
    let second = ScanFlag::begin();
    assert!(
        !second.0.load(Ordering::Acquire),
        "a cancel between scans reaches neither"
    );
}

/// Collects a scan's events from the scan's own thread.
fn run_events(
    options: &ScanOptions,
    mut during: impl FnMut(usize, &crate::ScanHandle) + Send + 'static,
) -> (Vec<usize>, Vec<crate::Progress>, ScanOutcome) {
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel();
    let handle = crate::start_scan(options, move |handle, event| {
        if let crate::ScanEvent::Page { number, .. } = &event {
            during(*number, handle);
        }
        let _ = sender.send(event);
    })
    .unwrap();
    handle.wait();
    assert!(handle.is_done());
    let (mut pages, mut progress, mut done) = (vec![], vec![], None);
    for event in receiver.try_iter() {
        match event {
            crate::ScanEvent::Page { number, .. } => pages.push(number),
            crate::ScanEvent::Progress(p) => progress.push(p),
            crate::ScanEvent::Done(outcome) => {
                assert!(done.is_none(), "Done came twice");
                done = Some(outcome);
            }
        }
    }
    (pages, progress, done.expect("Done was delivered"))
}

#[test]
fn start_scan_delivers_progress_pages_in_order_and_one_done() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let (pages, progress, done) = run_events(&options(SourceChoice::Feeder), |_, _| {});
    assert_eq!(pages, (1..=10).collect::<Vec<_>>());
    assert!(
        progress
            .iter()
            .any(|p| matches!(p, crate::Progress::PageDone(_)))
    );
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!((done.delivered, done.pages.len()), (10, 0));
}

#[test]
fn a_handle_cancel_ends_with_cancelled_and_the_pages_so_far() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let (pages, _, done) = run_events(&options(SourceChoice::Feeder), |number, handle| {
        if number == 3 {
            handle.cancel();
        }
    });
    let error = done.error.expect("cancelled");
    assert_eq!(error.kind, crate::ErrorKind::Cancelled);
    assert!(done.delivered >= 3 && done.delivered < 10);
    assert_eq!(pages.len(), done.delivered);
}

#[test]
fn a_second_scan_is_refused_and_a_cancel_reaches_only_its_own_handle() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let (first_page, seen) = std::sync::mpsc::channel();
    let first = crate::start_scan(&options(SourceChoice::Feeder), move |_, event| {
        if matches!(event, crate::ScanEvent::Page { .. }) {
            let _ = first_page.send(());
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .unwrap();
    seen.recv_timeout(Duration::from_secs(10)).unwrap();
    let refused = crate::start_scan(&options(SourceChoice::Flatbed), |_, _| {}).unwrap_err();
    assert!(refused.message.contains("already running"), "{refused}");
    // The refused scan has no handle, and the first is untouched by it.
    assert!(!first.is_done());
    first.cancel();
    first.wait();
    // A cancel on the finished handle does nothing to the next scan.
    let stale = first.clone();
    let (pages, _, done) = run_events(&options(SourceChoice::Flatbed), move |_, _| stale.cancel());
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!(pages, [1]);
}

#[test]
fn a_panicking_callback_ends_the_scan_and_still_finishes_the_handle() {
    if !enabled() {
        return;
    }
    let _serial = serial();
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = crate::start_scan(
        &options(SourceChoice::Feeder),
        move |_, event| match event {
            crate::ScanEvent::Page { .. } => panic!("a callback bug"),
            crate::ScanEvent::Done(outcome) => {
                let _ = sender.send(outcome);
            }
            _ => {}
        },
    )
    .unwrap();
    handle.wait();
    // Done still arrives, and counts the page the callback panicked on.
    let outcome = receiver.try_recv().expect("Done");
    assert_eq!(outcome.delivered, 1);
    assert!(outcome.error.is_some());
    // The slot was released: another scan can start.
    let (_, _, done) = run_events(&options(SourceChoice::Flatbed), |_, _| {});
    assert!(done.error.is_none(), "{:?}", done.error);
}
