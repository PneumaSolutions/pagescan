//! End-to-end tests against SANE's `test` backend. They only run when
//! `PAGESCAN_SANE_TEST=1`, because they need SANE installed with the test
//! backend enabled; CI sets `SANE_CONFIG_DIR` to a folder whose `dll.conf`
//! lists `test`. The test backend's feeder holds 10 sheets.
use super::*;
use crate::SourceChoice;

fn enabled() -> bool {
    std::env::var_os("PAGESCAN_SANE_TEST").is_some()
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
    let outcome = crate::scan_with_pages(
        &options(SourceChoice::Feeder),
        |_| {},
        |n, _| {
            if n == 2 {
                cancel();
            }
        },
    );
    assert_eq!(outcome.page_count(), 2);
    assert!(outcome.error.unwrap().message.contains("cancelled"));
}

#[test]
fn an_unknown_device_is_an_error_not_a_hang() {
    if !enabled() {
        return;
    }
    let mut options = options(SourceChoice::Auto);
    options.device = "test:99".into();
    let outcome = crate::scan(&options, |_| {});
    assert!(outcome.pages.is_empty());
    assert!(outcome.error.is_some());
}

#[test]
fn duplex_on_a_one_sided_feeder_is_refused() {
    if !enabled() {
        return;
    }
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
