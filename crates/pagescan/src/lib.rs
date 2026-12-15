//! Scan pages from flatbed and document-feeder scanners on Windows, macOS and Linux.
//!
//! The library has three parts:
//!
//! * [`list_scanners`] finds scanners and their sources (flatbed, feeder).
//! * [`scan`] captures one or more pages and returns them as decoded images.
//! * [`output::save`] writes pages to a folder as PNG, JPEG or a single PDF.
//!
//! Backends: Windows uses WIA 2.0 with a WIA 1.0 fallback (`src/windows`),
//! and with the `twain` feature (off by default, untested on hardware) also
//! TWAIN data sources, listed by [`list_twain_scanners`].
//! macOS uses ImageCaptureCore (`src/macos`). Linux uses SANE (`src/linux`), loaded at run time, so there is
//! no build-time dependency on it; when it is not installed, calls fail with
//! [`ErrorKind::SaneMissing`]. On macOS, call [`scan`] from the main thread: it pumps the main
//! run loop while waiting for the scanner. [`list_scanners`] may be called
//! from any thread: off the main thread it posts the work to the main thread
//! (which must be running its run loop, as any AppKit app does) and waits; if
//! the main thread never takes it, for example because it is blocked waiting
//! for the caller, the call fails after 20 seconds instead of deadlocking.
//! On other platforms they return an error, but the image, PDF and output
//! helpers (`src/common`) work everywhere.
//!
//! Threads: [`start_scan`] never blocks and is the way to scan from a GUI app
//! on every platform: it reports events to a callback, from a thread of the
//! library's (Windows, Linux) or from the main run loop (macOS). Never call
//! the blocking [`scan`] or [`list_scanners`] from a UI thread. On Windows and
//! Linux, use a worker thread for them. On macOS, [`scan`] must start on the
//! main thread, as above. One scan runs at a time: a second [`scan`]
//! while one runs returns an error at once (Windows and Linux; macOS also
//! refuses a scan during a scanner search).
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

mod common;
#[cfg(target_os = "macos")]
#[path = "macos/mod.rs"]
mod ica;
#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod sane;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod wia;

pub use common::handle::ScanHandle;
pub use common::{decode, output, pdf, resolution};

pub use image::DynamicImage;

/// Largest byte stream accepted from a driver for one page.
pub const MAXIMUM_PAGE_BYTES: u64 = 1_000_000_000;
/// Largest decoded page, in pixels (about 1200 DPI on a legal-size page).
pub const MAXIMUM_PAGE_PIXELS: u64 = 250_000_000;
/// Largest number of pages accepted in one scan.
pub const MAXIMUM_PAGES: usize = 500;
/// Largest total size of the decoded pages of one scan, in bytes. Pages are
/// held in memory until saved, so this keeps a long feeder scan (or a driver
/// that never stops sending pages) from exhausting memory. About 150 color
/// or 450 gray letter pages at 300 DPI.
pub const MAXIMUM_SCAN_BYTES: u64 = 4_000_000_000;

/// Print a diagnostic line on stderr when PAGESCAN_DEBUG is set.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) fn debug(message: &str) {
    if std::env::var_os("PAGESCAN_DEBUG").is_some() {
        eprintln!("pagescan: {message}");
    }
}

/// The message when a saved device ID no longer matches a scanner. Device IDs
/// can change (a USB bus address after a replug, a network address), so it
/// says to look again; it does not name a command, which library callers lack.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) const NOT_FOUND: &str = "The scanner was not found. Check that it is switched on and connected, then look for scanners again: its ID may have changed.";

/// A scanner.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Sources on this scanner. Empty when they could not be read.
    pub sources: Vec<Source>,
    /// Why sources could not be read, if they could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How the scanner is reached. One scanner can be listed once for each
    /// driver it has (on Windows, WIA and the maker's TWAIN driver), so an
    /// app can say which is which instead of showing two rows that look
    /// the same.
    #[serde(default = "Driver::native")]
    pub driver: Driver,
}

impl Device {
    /// A scanner as [`list_scanners`] reports one, for tests of code that uses it.
    pub fn new(id: impl Into<String>, name: impl Into<String>, sources: Vec<Source>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            sources,
            error: None,
            driver: Driver::native(),
        }
    }
}

/// The kind of driver a [`Device`] is reached through. New kinds may be
/// added.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Driver {
    /// Windows Image Acquisition (2.0, or the 1.0 fallback).
    Wia,
    /// A TWAIN data source on Windows (the `twain` feature; see
    /// [`list_twain_scanners`]).
    Twain,
    /// macOS ImageCaptureCore.
    ImageCapture,
    /// SANE.
    Sane,
}

impl Driver {
    /// The driver [`list_scanners`] uses on this platform.
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Wia
        } else if cfg!(target_os = "macos") {
            Self::ImageCapture
        } else {
            Self::Sane
        }
    }

    /// A stable, machine-readable name: `wia`, `twain`, `imagecapture` or
    /// `sane` (the Python bindings' `Device.driver`, and C's
    /// `pagescan_devices_driver`).
    pub const fn code(self) -> &'static str {
        match self {
            Self::Wia => "wia",
            Self::Twain => "twain",
            Self::ImageCapture => "imagecapture",
            Self::Sane => "sane",
        }
    }
}

/// A paper source on a scanner.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Source {
    /// Source ID; pass to [`ScanOptions::source`] as [`SourceChoice::Id`].
    /// On Windows (WIA 2.0) this is the driver's item name; for WIA 1.0
    /// devices and on macOS it is `flatbed` or `feeder`.
    pub id: String,
    pub kind: SourceKind,
    pub duplex: bool,
}

impl Source {
    /// A paper source as [`list_scanners`] reports one, for tests of code that uses it.
    pub fn new(id: impl Into<String>, kind: SourceKind, duplex: bool) -> Self {
        Self {
            id: id.into(),
            kind,
            duplex,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum SourceKind {
    Flatbed,
    Feeder,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ColorMode {
    #[default]
    Color,
    Gray,
}

/// Which source to scan from.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SourceChoice {
    /// The flatbed if the scanner has one, otherwise its first source.
    #[default]
    Auto,
    Flatbed,
    Feeder,
    /// A source ID, as listed in [`Source::id`].
    Id(String),
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ScanOptions {
    /// Device ID, as listed in [`Device::id`].
    pub device: String,
    pub source: SourceChoice,
    pub dpi: u32,
    pub color: ColorMode,
    /// Scan both sides (feeder only).
    pub duplex: bool,
    /// An inactivity timeout: give up when the driver has delivered nothing
    /// (page data, a progress event, a page) for this long. Time since the
    /// scan started does not matter, and neither does time spent in the
    /// caller's own page callback, so a long feeder run that keeps going is
    /// never cut off. On Windows and Linux this holds even when the
    /// driver stops responding: the scan returns the pages it has about 30
    /// seconds after the timeout (or after [`cancel`]) and leaves the
    /// driver's thread behind (see [`stuck_driver_threads`]). On macOS the
    /// scanner is asked to stop, and the scan returns at most 15 seconds
    /// later. Connecting to the scanner has limits of its own on macOS (30
    /// seconds to open it, 20 to switch source), whatever this is set to.
    pub timeout: Duration,
    /// macOS only, and only for the blocking [`scan`] and
    /// [`scan_with_pages`] (which run the main run loop themselves): while the
    /// scan waits for the scanner, also dispatch the app's pending AppKit
    /// events, so its windows respond and a Stop button can call [`cancel`].
    /// The app's event handlers then run during the scan, so it must keep
    /// them from starting another scan (which fails), and from closing or
    /// freeing a window whose handler started this scan, which would be gone
    /// when the scan returns to it. While a window is modal, only its events
    /// are dispatched. Ignored elsewhere, and by programs without an
    /// `NSApplication`.
    pub app_events: bool,
}

impl ScanOptions {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            source: SourceChoice::Auto,
            dpi: 300,
            color: ColorMode::Color,
            duplex: false,
            timeout: Duration::from_secs(900),
            app_events: false,
        }
    }
}

/// The result of a scan. `pages` holds every completed page, even when
/// `error` says the scan stopped early (for example, a paper jam in a feeder).
/// After [`scan_with_pages`], `pages` is empty and `delivered` counts the
/// pages handed to the callback.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ScanOutcome {
    pub pages: Vec<DynamicImage>,
    /// Pages handed to [`scan_with_pages`]'s callback instead of kept here.
    pub delivered: usize,
    pub error: Option<ScanError>,
}

impl ScanOutcome {
    /// Pages scanned, kept or delivered.
    pub fn page_count(&self) -> usize {
        self.pages.len() + self.delivered
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ScanError {
    pub message: String,
    /// The Windows HRESULT, when the error came from Windows or the driver.
    /// Always `None` on macOS and Linux.
    pub hresult: Option<u32>,
    /// What kind of failure this is, for callers that react to some kinds
    /// differently. Most errors are [`ErrorKind::Other`].
    pub kind: ErrorKind,
}

/// Kinds of [`ScanError`] a caller may want to handle on its own. New kinds
/// may be added; treat unknown ones as [`ErrorKind::Other`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// Any error without a kind of its own; the message says what happened.
    #[default]
    Other,
    /// Linux: the SANE library (`libsane.so.1`) could not be loaded, so no
    /// scanner can be used at all. This is not the same as "no scanners
    /// found", which is an empty list. The fix is to install SANE (the
    /// `libsane1` or `sane-backends` package). The library is looked for once
    /// per process, so a program has to be restarted after SANE is installed.
    SaneMissing,
    /// The scan ended because the caller stopped it ([`cancel`], or a
    /// callback asking to stop). Pages finished before that are kept. A
    /// program should not show this as a failure.
    Cancelled,
    /// A scan from the document feeder was refused because the scanner
    /// reports its feeder empty. Only some network scanners can say so (see
    /// the README), and only on Windows, so a scan that finds nothing in the
    /// feeder may still end differently elsewhere.
    FeederEmpty,
    /// A scan from the document feeder was refused because the scanner
    /// reports a paper jam in it.
    FeederJam,
    /// No scanner has the ID asked for. A scanner that is off, asleep or not
    /// yet found on the network ends this way, and so does one whose ID has
    /// changed: SANE's network backends number scanners in the order they
    /// are found, and a USB address changes after a replug. Listing scanners
    /// again and picking the same one under its new ID is the way back.
    NotFound,
}

impl ErrorKind {
    /// A stable, machine-readable code for this kind (the Python bindings'
    /// `ScanError.code`), or `None` for [`ErrorKind::Other`].
    pub fn code(self) -> Option<&'static str> {
        match self {
            Self::Other => None,
            Self::SaneMissing => Some("sane_missing"),
            Self::Cancelled => Some("cancelled"),
            Self::FeederEmpty => Some("feeder_empty"),
            Self::FeederJam => Some("feeder_jam"),
            Self::NotFound => Some("not_found"),
        }
    }
}

impl ScanError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hresult: None,
            kind: ErrorKind::Other,
        }
    }

    pub fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.kind = kind;
        self
    }
}
impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ScanError {}
impl From<std::io::Error> for ScanError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e.to_string())
    }
}

/// Progress reported during a scan.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Progress {
    /// Percent of the current page transferred (0 to 100).
    Percent(i32),
    /// A page finished; the number is its 1-based position.
    PageDone(usize),
    /// Data is arriving for a page whose size the scanner didn't give, so no
    /// percent can be reported. Sent at most once a second while it lasts.
    Receiving,
}

/// What a scan started with [`start_scan`] reports.
#[derive(Debug)]
#[non_exhaustive]
pub enum ScanEvent {
    /// Progress, as in [`scan`].
    Progress(Progress),
    /// A finished page, by value: `number` is its 1-based position and
    /// `image` is already normalized to the requested color mode. Pages come
    /// in order, and the matching [`Progress::PageDone`] comes right before
    /// the page on macOS and Linux (on Windows it can arrive a little after
    /// it, since decoding runs ahead of delivery). Nothing keeps them.
    Page { number: usize, image: DynamicImage },
    /// The scan ended. The last event of every scan, and delivered exactly
    /// once. [`ScanOutcome::error`] is `None` for a scan that completed, an
    /// error of kind [`ErrorKind::Cancelled`] for one that was stopped (see
    /// [`ScanHandle::cancel`]), and any other error for a failure.
    /// [`ScanOutcome::pages`] is empty, since every page was delivered as a
    /// [`ScanEvent::Page`]; [`ScanOutcome::delivered`] counts them, so a
    /// cancelled or failed scan still says how many pages it produced.
    Done(ScanOutcome),
}

/// Start a scan and return at once. `on_event` gets the scan's events, and
/// the scan's own [`ScanHandle`] with each, so it can stop the scan (or note
/// that it is done) without having to wait for this function to return.
///
/// Where the callback runs: on Windows and Linux, on a thread the library
/// starts for this scan, which ends after `Done`. On macOS, on the main
/// thread, from its run loop (ImageCaptureCore delivers its callbacks there,
/// and the scan is driven by them, not by a nested run loop of the
/// library's), so the app's own run loop must be running, as any AppKit app's
/// is; a scan started from another thread is begun there too. Never assume
/// the callback runs on the thread that called this. The events of one scan
/// come one at a time, in order. The callback should return quickly (on
/// Windows and Linux a slow one holds the scanner back; on macOS it holds the
/// main thread), must not call [`ScanHandle::wait`], and may call
/// [`ScanHandle::cancel`], or [`start_scan`] for the next scan once it has
/// seen `Done`. A panic in the callback ends the scan.
///
/// If the main run loop never runs the scan (it is not running, or is blocked),
/// the scan ends after 20 seconds with an error in `Done`, delivered from a
/// library thread, and the handle is done.
///
/// Only one scan runs at a time. Starting another while one runs returns an
/// error at once (the same on every platform), and cancelling through a
/// handle only ever reaches that handle's scan. Errors that come up later,
/// such as an unknown device or a scanner that does not answer, arrive in
/// `Done`, not here.
pub fn start_scan(
    options: &ScanOptions,
    on_event: impl FnMut(&ScanHandle, ScanEvent) + Send + 'static,
) -> Result<ScanHandle, ScanError> {
    check_options(options)?;
    let slot = claim_slot()?;
    start_platform(options.clone(), Box::new(on_event), slot)
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
type Slot = common::busy::ScanSlot;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
type Slot = ();

fn claim_slot() -> Result<Slot, ScanError> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        common::busy::ScanSlot::claim()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Ok(())
    }
}

fn check_options(options: &ScanOptions) -> Result<(), ScanError> {
    if !(resolution::MINIMUM_DPI..=resolution::MAXIMUM_DPI).contains(&options.dpi) {
        return Err(ScanError::new(format!(
            "DPI must be between {} and {}.",
            resolution::MINIMUM_DPI,
            resolution::MAXIMUM_DPI
        )));
    }
    Ok(())
}

type Sink = Box<dyn FnMut(&ScanHandle, ScanEvent) + Send>;

/// Windows and Linux: the blocking engine, run on a thread of its own.
#[cfg(any(windows, target_os = "linux"))]
fn start_platform(
    options: ScanOptions,
    mut sink: Sink,
    slot: Slot,
) -> Result<ScanHandle, ScanError> {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let (handle, finisher) = ScanHandle::new();
    let flag = handle.flag();
    let thread_flag = flag.clone();
    let thread_handle = handle.clone();
    std::thread::Builder::new()
        .name("pagescan-scan".into())
        .spawn(move || {
            // Marks the handle done however this thread ends.
            let _finisher = finisher;
            let sink_cell = std::cell::RefCell::new(&mut sink);
            // Pages handed to the callback, to report after a panic.
            let sent = std::cell::Cell::new(0usize);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut on_page = |number: usize, image: DynamicImage| {
                    sent.set(sent.get() + 1);
                    (sink_cell.borrow_mut())(&thread_handle, ScanEvent::Page { number, image })
                };
                run_engine(
                    &options,
                    thread_flag.clone(),
                    |progress| {
                        (sink_cell.borrow_mut())(&thread_handle, ScanEvent::Progress(progress))
                    },
                    Some(&mut on_page),
                )
            }))
            .unwrap_or_else(|_| {
                // A panic in the caller's callback (or a bug): stop the scan.
                thread_flag.store(true, std::sync::atomic::Ordering::Release);
                ScanOutcome {
                    delivered: sent.get(),
                    error: Some(ScanError::new(
                        "The scan stopped because of an internal error.",
                    )),
                    ..ScanOutcome::default()
                }
            });
            // The next scan may start from the Done handler.
            drop(slot);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                (sink_cell.borrow_mut())(&thread_handle, ScanEvent::Done(mark_cancelled(outcome)))
            }));
        })
        .map_err(|e| ScanError::new(format!("Could not start the scan thread: {e}")))?;
    Ok(handle)
}

/// macOS: driven by the main thread's run loop (see `macos`).
#[cfg(target_os = "macos")]
fn start_platform(options: ScanOptions, sink: Sink, slot: Slot) -> Result<ScanHandle, ScanError> {
    Ok(ica::start(options, sink, slot))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn start_platform(_: ScanOptions, _: Sink, _: Slot) -> Result<ScanHandle, ScanError> {
    Err(unsupported())
}

/// List scanners and their sources.
///
/// On macOS, called from a thread other than the main one, the listing runs on
/// the main thread, and the app's pending events are dispatched while it does,
/// as [`ScanOptions::app_events`] does for a scan, so the app's windows keep
/// answering. The same care applies to its handlers then.
pub fn list_scanners() -> Result<Vec<Device>, ScanError> {
    #[cfg(windows)]
    {
        wia::devices()
    }
    #[cfg(target_os = "macos")]
    {
        ica::devices()
    }
    #[cfg(target_os = "linux")]
    {
        sane::devices()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err(unsupported())
    }
}

/// List TWAIN data sources (Windows), each as a [`Device`] with one flatbed
/// source, an ID that starts with `twain:` and [`Driver::Twain`]. Pass such
/// an ID to [`scan`] or [`start_scan`] as for any other device.
///
/// **Untested on real hardware**: no TWAIN driver or scanner has been used
/// with this yet. Only with the `twain` feature, which is off by default.
///
/// It is kept apart from [`list_scanners`], so an app asks for TWAIN on
/// purpose. A scanner with both a WIA and a TWAIN driver then appears in
/// both lists, under similar names; [`Device::driver`] tells them apart.
/// TWAIN scans are one page from the flatbed, without the driver's window;
/// a feeder or two-sided scan is refused. Vendor TWAIN code runs inside this
/// process, on a thread of its own: a driver that stops responding is given
/// up on as for WIA (see [`stuck_driver_threads`]), but one that crashes
/// takes the process with it.
///
/// Returns an empty list when the 64-bit TWAIN Data Source Manager
/// (`TWAINDSM.dll`) is not installed, and on macOS and Linux.
#[cfg(feature = "twain")]
pub fn list_twain_scanners() -> Result<Vec<Device>, ScanError> {
    #[cfg(windows)]
    {
        wia::twain_devices()
    }
    #[cfg(not(windows))]
    {
        Ok(vec![])
    }
}

/// Scan pages. `progress` is called on the calling thread while the scan runs.
/// Every page is kept in the returned [`ScanOutcome`].
pub fn scan(options: &ScanOptions, progress: impl FnMut(Progress)) -> ScanOutcome {
    scan_into(options, progress, None)
}

/// Scan pages, streaming them: each page is handed to `on_page`, by value,
/// as soon as it is decoded, and is not kept. `on_page` gets the page's
/// 1-based position and the page, already normalized to the requested color
/// mode; it is called on the calling thread, in page order, after the
/// matching [`Progress::PageDone`] (on Windows a page decoded while the
/// caller was busy can be handed over right after the previous page's
/// `PageDone`, before its own). The returned [`ScanOutcome`] has no `pages`
/// (its [`ScanOutcome::delivered`] counts them) and only says how the scan
/// ended, and [`MAXIMUM_SCAN_BYTES`] counts only pages not yet handed over.
/// A long feeder run holds one page at a time on macOS, and on Linux the
/// next page at most while `on_page` has one; on Windows
/// the driver waits once two decoded pages are waiting for `on_page`, so a
/// slow `on_page` slows the scanner instead of filling memory.
///
/// On macOS a page is delivered once ImageCaptureCore has written its file;
/// a page that fails to decode ends the scan with an error, as in [`scan`].
pub fn scan_with_pages(
    options: &ScanOptions,
    progress: impl FnMut(Progress),
    mut on_page: impl FnMut(usize, DynamicImage),
) -> ScanOutcome {
    scan_into(options, progress, Some(&mut on_page))
}

fn scan_into(
    options: &ScanOptions,
    progress: impl FnMut(Progress),
    on_page: Option<common::delivery::OnPage<'_>>,
) -> ScanOutcome {
    let refused = |error| ScanOutcome {
        error: Some(error),
        ..ScanOutcome::default()
    };
    if let Err(e) = check_options(options) {
        return refused(e);
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        let _slot = match claim_slot() {
            Ok(slot) => slot,
            Err(e) => return refused(e),
        };
        mark_cancelled(run_engine(
            options,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            progress,
            on_page,
        ))
    }
    #[cfg(target_os = "macos")]
    {
        mark_cancelled(ica::scan(options, progress, on_page))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (progress, on_page);
        refused(unsupported())
    }
}

/// The blocking engine of Windows and Linux, with the scan's own stop flag.
#[cfg(any(windows, target_os = "linux"))]
fn run_engine(
    options: &ScanOptions,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    progress: impl FnMut(Progress),
    on_page: Option<common::delivery::OnPage<'_>>,
) -> ScanOutcome {
    #[cfg(windows)]
    {
        wia::scan(options, flag, progress, on_page)
    }
    #[cfg(target_os = "linux")]
    {
        sane::scan(options, flag, progress, on_page)
    }
}

/// Number of threads still blocked in a scanner driver after
/// [`list_scanners`] (Windows) or [`scan`] (Windows and Linux) gave up
/// waiting for them; always 0 on macOS. They share nothing with the caller,
/// but they may never end, so a program that is about to exit should not
/// wait for them. On Linux, while one holds SANE, a new scan or listing
/// waits about 10 seconds for it and then fails with an error saying so.
pub fn stuck_driver_threads() -> usize {
    #[cfg(windows)]
    {
        common::listing::running_threads() + common::worker::abandoned_threads()
    }
    #[cfg(target_os = "linux")]
    {
        common::worker::abandoned_threads()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

/// Give a scan that the caller stopped the kind [`ErrorKind::Cancelled`].
/// The backends all end such a scan with the same message.
fn mark_cancelled(mut outcome: ScanOutcome) -> ScanOutcome {
    if let Some(error) = &mut outcome.error
        && error.kind == ErrorKind::Other
        && error.message == common::CANCELLED_MESSAGE
    {
        error.kind = ErrorKind::Cancelled;
    }
    outcome
}

/// Ask a running [`scan`] to stop. Pages finished so far are kept, and the
/// scan ends with an error of kind [`ErrorKind::Cancelled`].
/// Safe to call from any thread. Each scan has a stop flag of its own, made
/// when [`scan`] is called, so a cancel reaches the scan most recently started
/// however early it comes, and a cancel sent between scans reaches neither. A driver that ignores it is given
/// up on, as described under [`ScanOptions::timeout`].
///
/// A cancel sent before [`scan`] has started its scan is lost. A GUI app
/// that runs [`scan`] on a worker thread can lose a Stop pressed just as the
/// scan starts: use [`start_scan`] and [`ScanHandle::cancel`] instead.
pub fn cancel() {
    #[cfg(windows)]
    wia::cancel();
    #[cfg(target_os = "macos")]
    ica::cancel();
    #[cfg(target_os = "linux")]
    sane::cancel();
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn unsupported() -> ScanError {
    ScanError::new("Scanning requires Windows, macOS or Linux.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_range_dpi_is_rejected_before_any_device_work() {
        let mut options = ScanOptions::new("x");
        options.dpi = 10;
        let outcome = scan(&options, |_| {});
        assert!(outcome.error.unwrap().message.contains("between"));
    }

    #[test]
    fn error_kind_codes_are_stable() {
        assert_eq!(ErrorKind::Other.code(), None);
        assert_eq!(ErrorKind::SaneMissing.code(), Some("sane_missing"));
        assert_eq!(ErrorKind::Cancelled.code(), Some("cancelled"));
        assert_eq!(ErrorKind::FeederEmpty.code(), Some("feeder_empty"));
        assert_eq!(ErrorKind::FeederJam.code(), Some("feeder_jam"));
        assert_eq!(ErrorKind::NotFound.code(), Some("not_found"));
        assert_eq!(ScanError::new("x").kind, ErrorKind::Other);
        assert_eq!(
            ScanError::new("x").with_kind(ErrorKind::SaneMissing).kind,
            ErrorKind::SaneMissing
        );
    }

    #[test]
    fn json_field_names_are_stable() {
        let device = Device {
            id: "d".into(),
            name: "n".into(),
            sources: vec![Source {
                id: "flatbed".into(),
                kind: SourceKind::Flatbed,
                duplex: false,
            }],
            error: None,
            driver: Driver::Wia,
        };
        assert_eq!(
            serde_json::to_string(&device).unwrap(),
            r#"{"id":"d","name":"n","sources":[{"id":"flatbed","kind":"flatbed","duplex":false}],"driver":"wia"}"#
        );
        // JSON written before `driver` existed still reads, as this
        // platform's own driver.
        let old: Device = serde_json::from_str(r#"{"id":"d","name":"n","sources":[]}"#).unwrap();
        assert_eq!(old.driver, Driver::native());
        for driver in [
            Driver::Wia,
            Driver::Twain,
            Driver::ImageCapture,
            Driver::Sane,
        ] {
            assert_eq!(
                serde_json::to_string(&driver).unwrap(),
                format!("\"{}\"", driver.code())
            );
        }
    }

    #[test]
    fn hostile_driver_strings_are_escaped_in_json() {
        let device = Device {
            id: "a\"b\\c".into(),
            name: "line\nbreak\u{0}\u{1b}[31m\u{2028}".into(),
            sources: vec![],
            error: Some("</script>\"}".into()),
            driver: Driver::native(),
        };
        let text = serde_json::to_string(&device).unwrap();
        // One line, no raw control characters, and it round-trips exactly.
        assert!(!text.chars().any(|c| c.is_control()));
        let back: Device = serde_json::from_str(&text).unwrap();
        assert_eq!(back.id, device.id);
        assert_eq!(back.name, device.name);
        assert_eq!(back.error, device.error);
    }
}
