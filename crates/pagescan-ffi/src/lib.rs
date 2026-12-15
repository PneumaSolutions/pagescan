//! C API for `pagescan`: a shared library and a generated header
//! (`include/pagescan.h`, made by cbindgen).
//!
//! # Conventions
//!
//! * **Handles are opaque.** Whatever a function hands out through an out
//!   pointer or returns is owned by the caller and released with the matching
//!   `_free` function. Freeing NULL does nothing. Strings and buffers that
//!   are returned *borrowed* say so and live as long as the handle they came
//!   from.
//! * **Errors.** Fallible functions return a [`PagescanStatus`]. After one
//!   returns anything but `PAGESCAN_STATUS_OK`, [`pagescan_last_error`] gives
//!   a message for the calling thread. A scan stopped on purpose returns
//!   `PAGESCAN_STATUS_CANCELLED`, which is not a failure. Out pointers are set to NULL first.
//! * **Panics never cross the boundary.** Every `extern "C"` function runs
//!   inside `catch_unwind`; a panic becomes `PAGESCAN_STATUS_PANIC` (or a
//!   NULL/zero return) and a last-error message. This needs the default
//!   `panic = "unwind"`; do not build the library with `panic = "abort"`.
//! * **Callbacks** get the caller's `user_data` pointer back untouched. They
//!   run on the thread that called [`pagescan_scan`]. They must not unwind
//!   (C++ exceptions, `longjmp`) out of the callback, and must not call
//!   [`pagescan_scan`] or [`pagescan_list_scanners`]. They may call
//!   [`pagescan_cancel`] or return nonzero to stop the scan.
//! * **Event-driven scans.** [`pagescan_start_scan`] does not block and
//!   reports events to a callback, on a thread of the library's (Windows,
//!   Linux) or on the main thread from its run loop (macOS). The handle
//!   cancels that scan only. See [`PagescanEventCallback`] for the rules.
//! * **Threads.** Blocking calls ([`pagescan_list_scanners`],
//!   [`pagescan_scan`]) block the calling thread, so never make them from a
//!   UI thread. On Windows and Linux, use a worker thread. On macOS,
//!   [`pagescan_scan`] must start on the main thread (ImageCaptureCore
//!   delivers its callbacks there), and only [`pagescan_list_scanners`] may
//!   run on a worker thread. One scan runs at a time on every platform; a
//!   second [`pagescan_scan`] fails at once. [`pagescan_cancel`] and
//!   [`pagescan_last_error`] are safe from any thread (the error message is
//!   per thread). A handle may be used from any thread, but not from two at
//!   once unless both only read it; freeing, or changing options, needs
//!   exclusive access. Nothing may use a handle after, or while, it is freed.
#![allow(clippy::missing_safety_doc)]

use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use image::DynamicImage;
use pagescan_core as core;

/// Result of a call.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagescanStatus {
    /// Success.
    Ok = 0,
    /// A scanner or driver error, or a failure to encode or allocate. The
    /// last-error message says what happened.
    Error = 1,
    /// Linux: the SANE library is not installed, so no scanner can be used.
    SaneMissing = 2,
    /// A NULL pointer, an out-of-range value, or text that is not UTF-8.
    InvalidArgument = 3,
    /// A bug inside the library panicked; the call was abandoned.
    Panic = 4,
    /// A scan was stopped on purpose, by [`pagescan_cancel`] or a callback
    /// that returned nonzero. Not a failure: do not show it as an error. The
    /// result holds the pages finished before the stop.
    Cancelled = 5,
    /// A feeder scan was refused because the scanner reports its feeder empty
    /// (only some network scanners can say so, on Windows). Load paper and try
    /// again.
    FeederEmpty = 6,
    /// A feeder scan was refused because the scanner reports a paper jam.
    FeederJam = 7,
    /// No scanner has this ID: it is off, asleep, not found yet, or its ID
    /// changed. List scanners again and pick it under its new ID.
    NotFound = 8,
}

/// What a progress callback is reporting.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagescanProgressKind {
    /// `value` is the percent (0 to 100) of the current page transferred.
    Percent = 0,
    /// A page finished; `value` is its 1-based position.
    PageDone = 1,
    /// Data is arriving for a page of unknown size; `value` is 0.
    Receiving = 2,
    /// A kind added in a later version; `value` is 0. Ignore it.
    Unknown = 3,
}

/// Source kinds: [`pagescan_options_set_source`] and
/// [`pagescan_devices_source_kind`].
pub const PAGESCAN_SOURCE_AUTO: i32 = 0;
pub const PAGESCAN_SOURCE_FLATBED: i32 = 1;
pub const PAGESCAN_SOURCE_FEEDER: i32 = 2;
/// A source ID given as text (see [`pagescan_devices_source_id`]).
pub const PAGESCAN_SOURCE_ID: i32 = 3;
/// What [`pagescan_devices_source_kind`] reports for a source kind added in a
/// later version. Not accepted by [`pagescan_options_set_source`].
pub const PAGESCAN_SOURCE_UNKNOWN: i32 = 4;
/// A document camera's one source, as [`pagescan_list_cameras`] lists them.
/// Scan from it with `PAGESCAN_SOURCE_AUTO`.
pub const PAGESCAN_SOURCE_CAMERA: i32 = 5;
/// Color modes: [`pagescan_options_set_color`].
pub const PAGESCAN_COLOR_COLOR: i32 = 0;
pub const PAGESCAN_COLOR_GRAY: i32 = 1;

/// Longest accepted timeout, in milliseconds (one day).
const MAXIMUM_TIMEOUT_MS: u64 = 86_400_000;

/// Called for each progress event while a scan runs. Return 0 to go on, or
/// nonzero to cancel the scan.
pub type PagescanProgressCallback = Option<
    unsafe extern "C" fn(kind: PagescanProgressKind, value: i32, user_data: *mut c_void) -> i32,
>;

/// Called for each finished page, in order. `page` is borrowed: it is valid
/// only until the callback returns, and must not be freed. Copy what is
/// needed, or keep the page with [`pagescan_page_clone`]. Return 0 to go on,
/// or nonzero to cancel the scan.
pub type PagescanPageCallback = Option<
    unsafe extern "C" fn(number: usize, page: *const PagescanPage, user_data: *mut c_void) -> i32,
>;

// ---------------------------------------------------------------------------
// Errors and panics

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

/// A C string from text, dropping any interior NUL.
fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

fn set_error(message: &str) {
    // `try_with`: during thread exit the slot may already be gone.
    let _ = LAST_ERROR.try_with(|slot| *slot.borrow_mut() = c_string(message));
}

fn fail(status: PagescanStatus, message: &str) -> PagescanStatus {
    set_error(message);
    status
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown cause".to_owned());
    format!("Internal error (a panic in pagescan): {detail}")
}

/// Run `body`; a panic becomes `on_panic` and a last-error message.
fn guard<T>(on_panic: T, body: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            set_error(&panic_message(payload.as_ref()));
            // The payload is dropped here, outside any further unwinding.
            drop(payload);
            on_panic
        }
    }
}

fn guard_status(body: impl FnOnce() -> PagescanStatus) -> PagescanStatus {
    guard(PagescanStatus::Panic, body)
}

fn status_of(error: &core::ScanError) -> PagescanStatus {
    match error.kind {
        core::ErrorKind::SaneMissing => PagescanStatus::SaneMissing,
        core::ErrorKind::Cancelled => PagescanStatus::Cancelled,
        core::ErrorKind::FeederEmpty => PagescanStatus::FeederEmpty,
        core::ErrorKind::FeederJam => PagescanStatus::FeederJam,
        core::ErrorKind::NotFound => PagescanStatus::NotFound,
        _ => PagescanStatus::Error,
    }
}

fn scan_failure(error: &core::ScanError) -> PagescanStatus {
    fail(status_of(error), &error.message)
}

fn progress_parts(event: core::Progress) -> (PagescanProgressKind, i32) {
    match event {
        core::Progress::Percent(p) => (PagescanProgressKind::Percent, p),
        core::Progress::PageDone(n) => (
            PagescanProgressKind::PageDone,
            i32::try_from(n).unwrap_or(i32::MAX),
        ),
        core::Progress::Receiving => (PagescanProgressKind::Receiving, 0),
        _ => (PagescanProgressKind::Unknown, 0),
    }
}

/// Borrow a NUL-terminated UTF-8 string from the caller.
///
/// # Safety
/// `text` is NULL or points to a NUL-terminated string that stays valid
/// for the call.
unsafe fn read_text<'a>(text: *const c_char, what: &str) -> Result<&'a str, PagescanStatus> {
    if text.is_null() {
        return Err(fail(
            PagescanStatus::InvalidArgument,
            &format!("{what} is NULL."),
        ));
    }
    // SAFETY: non-NULL and NUL-terminated, by this function's contract.
    unsafe { CStr::from_ptr(text) }.to_str().map_err(|_| {
        fail(
            PagescanStatus::InvalidArgument,
            &format!("{what} is not valid UTF-8."),
        )
    })
}

/// The message for the last failed call on this thread, or "" if there has
/// been none. Borrowed: valid until the next failing call on this thread.
/// Never NULL.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_last_error() -> *const c_char {
    guard(c"".as_ptr(), || {
        LAST_ERROR
            .try_with(|slot| slot.borrow().as_ptr())
            .unwrap_or(c"".as_ptr())
    })
}

/// The library version as text, such as "0.1.0". Static; never NULL. The
/// header has the version it was made for in `PAGESCAN_VERSION_STRING`.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// The library version as a number, `(major << 16) | (minor << 8) | patch`,
/// the same encoding as the header's `PAGESCAN_VERSION_NUMBER`. A program can
/// compare the two at start-up to catch a stale library: until 1.0, the
/// major and minor numbers must match.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_version_number() -> u32 {
    const fn number() -> u32 {
        // `u32::from_str_radix` is not const everywhere we build; parse by hand.
        const fn parse(text: &str) -> u32 {
            let bytes = text.as_bytes();
            let mut value = 0u32;
            let mut i = 0;
            while i < bytes.len() {
                value = value * 10 + (bytes[i] - b'0') as u32;
                i += 1;
            }
            value
        }
        (parse(env!("CARGO_PKG_VERSION_MAJOR")) << 16)
            | (parse(env!("CARGO_PKG_VERSION_MINOR")) << 8)
            | parse(env!("CARGO_PKG_VERSION_PATCH"))
    }
    number()
}

// ---------------------------------------------------------------------------
// Devices

struct SourceInfo {
    id: CString,
    kind: i32,
    duplex: bool,
}

struct DeviceInfo {
    id: CString,
    name: CString,
    error: Option<CString>,
    sources: Vec<SourceInfo>,
}

/// The scanners found by [`pagescan_list_scanners`]. Opaque.
pub struct PagescanDevices {
    devices: Vec<DeviceInfo>,
}

fn device(devices: *const PagescanDevices, index: usize) -> Option<&'static DeviceInfo> {
    // SAFETY: the caller passes a live handle or NULL (the API contract), and
    // the data lives until the handle is freed, which the caller must not do
    // while it still uses what it borrowed.
    unsafe { devices.as_ref() }?.devices.get(index)
}

/// Find scanners and their sources. Blocks, possibly for many seconds, so
/// never call it from a UI thread: use a worker thread. That works on every
/// platform; on macOS the work is handed to the main thread, which must be
/// running its run loop (if it never is, the call fails after 20 seconds).
/// On `PAGESCAN_STATUS_OK`, `*out` is a handle to
/// free with [`pagescan_devices_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_list_scanners(out: *mut *mut PagescanDevices) -> PagescanStatus {
    guard_status(|| {
        if out.is_null() {
            return fail(PagescanStatus::InvalidArgument, "out is NULL.");
        }
        // SAFETY: `out` is non-NULL and writable, by contract.
        unsafe { *out = ptr::null_mut() };
        match core::list_scanners() {
            Ok(found) => {
                // SAFETY: as above.
                unsafe { *out = into_handle(found) };
                PagescanStatus::Ok
            }
            Err(e) => scan_failure(&e),
        }
    })
}

/// Find document cameras: any camera Windows lists for video, such as
/// Freedom Scientific's PEARL through its bridge ("PEARL Proxy"). Each has
/// one source, of kind `PAGESCAN_SOURCE_CAMERA`; scanning from it takes one
/// picture, once the camera's picture has settled, and keeps the camera
/// running for a minute for the next page (see [`pagescan_close_cameras`]).
/// Windows only for now: elsewhere the list is empty. Blocks, so call it from
/// a worker thread. On `PAGESCAN_STATUS_OK`, `*out` is a handle to free with
/// [`pagescan_devices_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_list_cameras(out: *mut *mut PagescanDevices) -> PagescanStatus {
    guard_status(|| {
        if out.is_null() {
            return fail(PagescanStatus::InvalidArgument, "out is NULL.");
        }
        // SAFETY: `out` is non-NULL and writable, by contract.
        unsafe { *out = ptr::null_mut() };
        match core::list_cameras() {
            Ok(found) => {
                // SAFETY: as above.
                unsafe { *out = into_handle(found) };
                PagescanStatus::Ok
            }
            Err(e) => scan_failure(&e),
        }
    })
}

/// Stop a camera kept running since the last scan from it, so its light goes
/// off and other programs can use it. Does not wait.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_close_cameras() {
    guard((), core::close_cameras);
}

fn into_handle(found: Vec<core::Device>) -> *mut PagescanDevices {
    let devices = found
        .into_iter()
        .map(|d| DeviceInfo {
            id: c_string(&d.id),
            name: c_string(&d.name),
            error: d.error.as_deref().map(c_string),
            sources: d
                .sources
                .into_iter()
                .map(|s| SourceInfo {
                    id: c_string(&s.id),
                    kind: match s.kind {
                        core::SourceKind::Flatbed => PAGESCAN_SOURCE_FLATBED,
                        core::SourceKind::Feeder => PAGESCAN_SOURCE_FEEDER,
                        core::SourceKind::Camera => PAGESCAN_SOURCE_CAMERA,
                        _ => PAGESCAN_SOURCE_UNKNOWN,
                    },
                    duplex: s.duplex,
                })
                .collect(),
        })
        .collect();
    Box::into_raw(Box::new(PagescanDevices { devices }))
}

/// Release a device list and every string borrowed from it. NULL is fine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_free(devices: *mut PagescanDevices) {
    guard((), || {
        if !devices.is_null() {
            // SAFETY: made by Box::into_raw in pagescan_list_scanners and, by
            // contract, not freed before.
            drop(unsafe { Box::from_raw(devices) });
        }
    });
}

/// How many scanners the list holds (0 for NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_count(devices: *const PagescanDevices) -> usize {
    guard(0, || {
        // SAFETY: a live handle or NULL, by contract.
        unsafe { devices.as_ref() }.map_or(0, |d| d.devices.len())
    })
}

/// The scanner's ID, to pass to [`pagescan_options_new`]. Borrowed from the
/// list. NULL if `index` is out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_id(
    devices: *const PagescanDevices,
    index: usize,
) -> *const c_char {
    guard(ptr::null(), || {
        device(devices, index).map_or(ptr::null(), |d| d.id.as_ptr())
    })
}

/// The scanner's display name. Borrowed from the list. NULL if out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_name(
    devices: *const PagescanDevices,
    index: usize,
) -> *const c_char {
    guard(ptr::null(), || {
        device(devices, index).map_or(ptr::null(), |d| d.name.as_ptr())
    })
}

/// Why this scanner's sources could not be read, or NULL if they could (or
/// `index` is out of range). Borrowed from the list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_error(
    devices: *const PagescanDevices,
    index: usize,
) -> *const c_char {
    guard(ptr::null(), || {
        device(devices, index)
            .and_then(|d| d.error.as_ref())
            .map_or(ptr::null(), |e| e.as_ptr())
    })
}

/// How many sources the scanner has (0 if out of range).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_source_count(
    devices: *const PagescanDevices,
    index: usize,
) -> usize {
    guard(0, || device(devices, index).map_or(0, |d| d.sources.len()))
}

fn source(
    devices: *const PagescanDevices,
    index: usize,
    source: usize,
) -> Option<&'static SourceInfo> {
    device(devices, index)?.sources.get(source)
}

/// A source's ID, to pass to [`pagescan_options_set_source`] with
/// `PAGESCAN_SOURCE_ID`. Borrowed from the list. NULL if out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_source_id(
    devices: *const PagescanDevices,
    index: usize,
    source_index: usize,
) -> *const c_char {
    guard(ptr::null(), || {
        source(devices, index, source_index).map_or(ptr::null(), |s| s.id.as_ptr())
    })
}

/// A source's kind: `PAGESCAN_SOURCE_FLATBED`, `PAGESCAN_SOURCE_FEEDER`,
/// `PAGESCAN_SOURCE_CAMERA`, or `PAGESCAN_SOURCE_UNKNOWN` for a kind this
/// version does not know (-1 if out of range).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_source_kind(
    devices: *const PagescanDevices,
    index: usize,
    source_index: usize,
) -> i32 {
    guard(-1, || {
        source(devices, index, source_index).map_or(-1, |s| s.kind)
    })
}

/// Whether a source can scan both sides (false if out of range).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_devices_source_duplex(
    devices: *const PagescanDevices,
    index: usize,
    source_index: usize,
) -> bool {
    guard(false, || {
        source(devices, index, source_index).is_some_and(|s| s.duplex)
    })
}

// ---------------------------------------------------------------------------
// Options

/// Scan settings. Opaque.
pub struct PagescanOptions {
    options: core::ScanOptions,
}

/// Make scan options for a scanner ID (from [`pagescan_devices_id`]) with the
/// defaults: automatic source, 300 DPI, color, one side, a 900 s inactivity
/// timeout. `*out` is freed with [`pagescan_options_free`]. The ID is copied.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_new(
    device_id: *const c_char,
    out: *mut *mut PagescanOptions,
) -> PagescanStatus {
    guard_status(|| {
        if out.is_null() {
            return fail(PagescanStatus::InvalidArgument, "out is NULL.");
        }
        // SAFETY: non-NULL and writable, by contract.
        unsafe { *out = ptr::null_mut() };
        // SAFETY: NUL-terminated or NULL, by contract.
        let id = match unsafe { read_text(device_id, "device_id") } {
            Ok(id) => id,
            Err(status) => return status,
        };
        let options = Box::new(PagescanOptions {
            options: core::ScanOptions::new(id),
        });
        // SAFETY: as above.
        unsafe { *out = Box::into_raw(options) };
        PagescanStatus::Ok
    })
}

/// Release options. NULL is fine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_free(options: *mut PagescanOptions) {
    guard((), || {
        if !options.is_null() {
            // SAFETY: made by Box::into_raw in pagescan_options_new and, by
            // contract, not freed before.
            drop(unsafe { Box::from_raw(options) });
        }
    });
}

fn options_mut<'a>(
    options: *mut PagescanOptions,
) -> Result<&'a mut core::ScanOptions, PagescanStatus> {
    // SAFETY: a live handle or NULL, with exclusive access, by contract.
    unsafe { options.as_mut() }
        .map(|o| &mut o.options)
        .ok_or_else(|| fail(PagescanStatus::InvalidArgument, "options is NULL."))
}

/// Choose the paper source: `PAGESCAN_SOURCE_AUTO`, `_FLATBED`, `_FEEDER`, or
/// `PAGESCAN_SOURCE_ID` with `id` a source ID (copied). `id` is ignored for
/// the other kinds and may be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_source(
    options: *mut PagescanOptions,
    kind: i32,
    id: *const c_char,
) -> PagescanStatus {
    guard_status(|| {
        let options = match options_mut(options) {
            Ok(o) => o,
            Err(status) => return status,
        };
        options.source = match kind {
            PAGESCAN_SOURCE_AUTO => core::SourceChoice::Auto,
            PAGESCAN_SOURCE_FLATBED => core::SourceChoice::Flatbed,
            PAGESCAN_SOURCE_FEEDER => core::SourceChoice::Feeder,
            PAGESCAN_SOURCE_ID => {
                // SAFETY: NUL-terminated or NULL, by contract.
                match unsafe { read_text(id, "id") } {
                    Ok(id) => core::SourceChoice::Id(id.to_owned()),
                    Err(status) => return status,
                }
            }
            _ => return fail(PagescanStatus::InvalidArgument, "Unknown source kind."),
        };
        PagescanStatus::Ok
    })
}

/// Set the resolution. The range (50 to 1200) is checked when scanning.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_dpi(
    options: *mut PagescanOptions,
    dpi: u32,
) -> PagescanStatus {
    guard_status(|| match options_mut(options) {
        Ok(o) => {
            o.dpi = dpi;
            PagescanStatus::Ok
        }
        Err(status) => status,
    })
}

/// Set the color mode: `PAGESCAN_COLOR_COLOR` or `PAGESCAN_COLOR_GRAY`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_color(
    options: *mut PagescanOptions,
    color: i32,
) -> PagescanStatus {
    guard_status(|| {
        let options = match options_mut(options) {
            Ok(o) => o,
            Err(status) => return status,
        };
        options.color = match color {
            PAGESCAN_COLOR_COLOR => core::ColorMode::Color,
            PAGESCAN_COLOR_GRAY => core::ColorMode::Gray,
            _ => return fail(PagescanStatus::InvalidArgument, "Unknown color mode."),
        };
        PagescanStatus::Ok
    })
}

/// Scan both sides (feeder only).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_duplex(
    options: *mut PagescanOptions,
    duplex: bool,
) -> PagescanStatus {
    guard_status(|| match options_mut(options) {
        Ok(o) => {
            o.duplex = duplex;
            PagescanStatus::Ok
        }
        Err(status) => status,
    })
}

/// Set the inactivity timeout, in milliseconds: 1 to 86 400 000. The scan
/// gives up when the driver has delivered nothing for this long.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_timeout_ms(
    options: *mut PagescanOptions,
    milliseconds: u64,
) -> PagescanStatus {
    guard_status(|| {
        let options = match options_mut(options) {
            Ok(o) => o,
            Err(status) => return status,
        };
        if milliseconds == 0 || milliseconds > MAXIMUM_TIMEOUT_MS {
            return fail(
                PagescanStatus::InvalidArgument,
                "The timeout must be from 1 to 86400000 milliseconds.",
            );
        }
        options.timeout = Duration::from_millis(milliseconds);
        PagescanStatus::Ok
    })
}

/// macOS GUI apps that scan from the main thread: dispatch the app's pending
/// events while the scan waits. Ignored elsewhere.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_options_set_app_events(
    options: *mut PagescanOptions,
    app_events: bool,
) -> PagescanStatus {
    guard_status(|| match options_mut(options) {
        Ok(o) => {
            o.app_events = app_events;
            PagescanStatus::Ok
        }
        Err(status) => status,
    })
}

// ---------------------------------------------------------------------------
// Pages

/// One scanned page, decoded. Opaque.
pub struct PagescanPage {
    image: DynamicImage,
    /// True for a page the library owns (one passed to a callback, or held by
    /// a result). Freeing such a page is refused, not honored.
    borrowed: bool,
}

fn page<'a>(page: *const PagescanPage) -> Option<&'a PagescanPage> {
    // SAFETY: a live handle or NULL, by contract.
    unsafe { page.as_ref() }
}

/// A page's width in pixels (0 for NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_width(page_handle: *const PagescanPage) -> u32 {
    guard(0, || page(page_handle).map_or(0, |p| p.image.width()))
}

/// A page's height in pixels (0 for NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_height(page_handle: *const PagescanPage) -> u32 {
    guard(0, || page(page_handle).map_or(0, |p| p.image.height()))
}

/// Bytes per pixel: 3 for 8-bit color (R, G, B), 1 for 8-bit gray (0 for NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_channels(page_handle: *const PagescanPage) -> u32 {
    guard(0, || {
        page(page_handle).map_or(0, |p| match p.image {
            DynamicImage::ImageLuma8(_) => 1,
            _ => 3,
        })
    })
}

/// The raw pixels, row by row with no padding: `width * height * channels`
/// bytes, whose count is stored in `*length`. Borrowed from the page; valid
/// until the page is freed. NULL (and `*length` 0) for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_pixels(
    page_handle: *const PagescanPage,
    length: *mut usize,
) -> *const u8 {
    guard(ptr::null(), || {
        let Some(p) = page(page_handle) else {
            if !length.is_null() {
                // SAFETY: writable when non-NULL, by contract.
                unsafe { *length = 0 };
            }
            return ptr::null();
        };
        let bytes = p.image.as_bytes();
        if !length.is_null() {
            // SAFETY: as above.
            unsafe { *length = bytes.len() };
        }
        bytes.as_ptr()
    })
}

/// Copy a page so it can outlive its callback or result. Free the copy with
/// [`pagescan_page_free`]. Returns NULL for NULL or when out of memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_clone(
    page_handle: *const PagescanPage,
) -> *mut PagescanPage {
    guard(ptr::null_mut(), || {
        page(page_handle).map_or(ptr::null_mut(), |p| {
            Box::into_raw(Box::new(PagescanPage {
                image: p.image.clone(),
                borrowed: false,
            }))
        })
    })
}

/// Free a page made by [`pagescan_page_clone`]. NULL is fine. A page that
/// came from a callback or a result belongs to the library: freeing it does
/// nothing, and sets the last error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_free(page_handle: *mut PagescanPage) {
    guard((), || {
        // SAFETY: a live handle or NULL, by contract.
        let Some(p) = (unsafe { page_handle.as_ref() }) else {
            return;
        };
        if p.borrowed {
            set_error(
                "A page from a callback or a result is owned by the library and was not freed.",
            );
            return;
        }
        // SAFETY: not borrowed, so made by Box::into_raw in
        // pagescan_page_clone and, by contract, not freed before.
        drop(unsafe { Box::from_raw(page_handle) });
    });
}

/// Bytes in front of an encoded buffer, holding its length, so that
/// [`pagescan_buffer_free`] needs no length from the caller to get right.
/// Also the alignment of the allocation.
const BUFFER_HEADER: usize = 16;

fn buffer_layout(length: usize) -> Option<std::alloc::Layout> {
    std::alloc::Layout::from_size_align(BUFFER_HEADER.checked_add(length)?, BUFFER_HEADER).ok()
}

/// Hand an encoded buffer to the caller.
///
/// # Safety
/// `buffer` and `length` are writable.
unsafe fn give_buffer(bytes: &[u8], buffer: *mut *mut u8, length: *mut usize) -> bool {
    let Some(layout) = buffer_layout(bytes.len()) else {
        return false;
    };
    // SAFETY: the layout's size is at least BUFFER_HEADER, so it is not zero.
    let base = unsafe { std::alloc::alloc(layout) };
    if base.is_null() {
        return false;
    }
    // SAFETY: `base` is 16-aligned with room for the header (a usize) and
    // `bytes.len()` more bytes, and the buffer and length are writable.
    unsafe {
        base.cast::<usize>().write(bytes.len());
        let data = base.add(BUFFER_HEADER);
        ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        *length = bytes.len();
        *buffer = data;
    }
    true
}

fn encode(
    page_handle: *const PagescanPage,
    buffer: *mut *mut u8,
    length: *mut usize,
    encoder: impl FnOnce(&DynamicImage) -> Result<Vec<u8>, String>,
) -> PagescanStatus {
    if buffer.is_null() || length.is_null() {
        if !buffer.is_null() {
            // SAFETY: non-NULL and writable, by contract. Cleared so a caller
            // that ignores the status never frees or uses a stale pointer.
            unsafe { *buffer = ptr::null_mut() };
        }
        return fail(PagescanStatus::InvalidArgument, "buffer or length is NULL.");
    }
    // SAFETY: both writable, checked non-NULL above.
    unsafe {
        *buffer = ptr::null_mut();
        *length = 0;
    }
    let Some(p) = page(page_handle) else {
        return fail(PagescanStatus::InvalidArgument, "page is NULL.");
    };
    match encoder(&p.image) {
        Ok(bytes) => {
            // SAFETY: both writable, checked above.
            if unsafe { give_buffer(&bytes, buffer, length) } {
                PagescanStatus::Ok
            } else {
                fail(PagescanStatus::Error, "Out of memory.")
            }
        }
        Err(message) => fail(PagescanStatus::Error, &message),
    }
}

/// Encode a page as a PNG file. On success `*buffer` and `*length` describe
/// a buffer to release with [`pagescan_buffer_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_encode_png(
    page_handle: *const PagescanPage,
    buffer: *mut *mut u8,
    length: *mut usize,
) -> PagescanStatus {
    guard_status(|| {
        encode(page_handle, buffer, length, |image| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut bytes, image::ImageFormat::Png)
                .map(|()| bytes.into_inner())
                .map_err(|e| e.to_string())
        })
    })
}

/// Encode a page as a JPEG file tagged with `dpi`. See
/// [`pagescan_page_encode_png`] for the buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_page_encode_jpeg(
    page_handle: *const PagescanPage,
    dpi: u32,
    buffer: *mut *mut u8,
    length: *mut usize,
) -> PagescanStatus {
    guard_status(|| {
        encode(page_handle, buffer, length, |image| {
            core::output::jpeg(image, dpi).map_err(|e| e.to_string())
        })
    })
}

/// Release a buffer from an encode function. NULL is fine. Pass only a
/// pointer an encode function gave, once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_buffer_free(buffer: *mut u8) {
    guard((), || {
        if buffer.is_null() {
            return;
        }
        // SAFETY: by contract, `buffer` came from give_buffer, so the header
        // sits just before it and holds the length the layout was made from.
        unsafe {
            let base = buffer.sub(BUFFER_HEADER);
            let length = base.cast::<usize>().read();
            if let Some(layout) = buffer_layout(length) {
                std::alloc::dealloc(base, layout);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Scanning

/// What a scan produced. Opaque.
pub struct PagescanResult {
    pages: Vec<PagescanPage>,
    delivered: usize,
}

/// Release a scan result and the pages in it. NULL is fine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_result_free(result: *mut PagescanResult) {
    guard((), || {
        if !result.is_null() {
            // SAFETY: made by Box::into_raw in pagescan_scan and, by
            // contract, not freed before.
            drop(unsafe { Box::from_raw(result) });
        }
    });
}

/// How many pages the result keeps (0 for NULL). Zero when a page callback
/// took them all.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_result_page_count(result: *const PagescanResult) -> usize {
    guard(0, || {
        // SAFETY: a live handle or NULL, by contract.
        unsafe { result.as_ref() }.map_or(0, |r| r.pages.len())
    })
}

/// How many pages were handed to the page callback (0 for NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_result_delivered(result: *const PagescanResult) -> usize {
    guard(0, || {
        // SAFETY: as above.
        unsafe { result.as_ref() }.map_or(0, |r| r.delivered)
    })
}

/// A kept page. Borrowed from the result: do not free it; it is valid until
/// the result is freed. NULL if out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_result_page(
    result: *const PagescanResult,
    index: usize,
) -> *const PagescanPage {
    guard(ptr::null(), || {
        // SAFETY: as above.
        unsafe { result.as_ref() }
            .and_then(|r| r.pages.get(index))
            .map_or(ptr::null(), ptr::from_ref)
    })
}

/// Scan pages. Blocks until the scan ends, so never call it from a UI thread.
/// A GUI app should use [`pagescan_start_scan`] instead, which does not block.
///
/// Windows and Linux: call it from a worker thread. macOS: it must START on
/// the main thread (a call from another thread is refused), with
/// `pagescan_options_set_app_events(options, true)` in a GUI app so the app's
/// own events keep being handled while the scan waits. One scan runs at a
/// time: a second call fails at once with `PAGESCAN_STATUS_ERROR`.
///
/// `on_progress` and `on_page` may be NULL. Both run on this thread, with
/// `user_data`, while the scan runs. With `on_page`, pages are handed over
/// and not kept; without it they are kept in the result.
///
/// `options` is read once at the start and may be freed after the call
/// returns. `out_result` may be NULL only if `on_page` is given. When the
/// scan ran, `*out_result` is set even if the status is an error, and holds
/// the pages finished before it (for example, before a feeder jam). Free it
/// with [`pagescan_result_free`]. A cancelled scan ends with
/// `PAGESCAN_STATUS_CANCELLED`; the result holds the pages finished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_scan(
    options: *const PagescanOptions,
    on_progress: PagescanProgressCallback,
    on_page: PagescanPageCallback,
    user_data: *mut c_void,
    out_result: *mut *mut PagescanResult,
) -> PagescanStatus {
    guard_status(|| {
        if !out_result.is_null() {
            // SAFETY: writable when non-NULL, by contract.
            unsafe { *out_result = ptr::null_mut() };
        } else if on_page.is_none() {
            return fail(
                PagescanStatus::InvalidArgument,
                "out_result may be NULL only when on_page is given.",
            );
        }
        // SAFETY: a live handle or NULL, by contract.
        let Some(options) = (unsafe { options.as_ref() }) else {
            return fail(PagescanStatus::InvalidArgument, "options is NULL.");
        };
        let options = options.options.clone();

        let progress = |event: core::Progress| {
            let Some(callback) = on_progress else { return };
            let (kind, value) = progress_parts(event);
            // SAFETY: the caller's function pointer, called on this thread
            // with the caller's own pointer, as documented.
            if unsafe { callback(kind, value, user_data) } != 0 {
                core::cancel();
            }
        };
        let outcome = match on_page {
            Some(callback) => core::scan_with_pages(&options, progress, |number, image| {
                let page = PagescanPage {
                    image,
                    borrowed: true,
                };
                // SAFETY: as above; `page` outlives the call.
                if unsafe { callback(number, &raw const page, user_data) } != 0 {
                    core::cancel();
                }
            }),
            None => core::scan(&options, progress),
        };

        let status = outcome
            .error
            .as_ref()
            .map_or(PagescanStatus::Ok, scan_failure);
        if !out_result.is_null() {
            let pages = outcome
                .pages
                .into_iter()
                .map(|image| PagescanPage {
                    image,
                    borrowed: true,
                })
                .collect();
            let result = Box::new(PagescanResult {
                pages,
                delivered: outcome.delivered,
            });
            // SAFETY: writable, checked above.
            unsafe { *out_result = Box::into_raw(result) };
        }
        status
    })
}

// ---------------------------------------------------------------------------
// Event-driven scans

/// What an event reports. See [`PagescanEventCallback`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagescanEventKind {
    /// Progress: [`pagescan_event_progress_kind`] and
    /// [`pagescan_event_progress_value`].
    Progress = 0,
    /// A finished page: [`pagescan_event_page_number`] and
    /// [`pagescan_event_page`].
    Page = 1,
    /// The scan ended; the last event, delivered once:
    /// [`pagescan_event_status`], [`pagescan_event_message`] and
    /// [`pagescan_event_delivered`].
    Done = 2,
    /// A kind added in a later version. Ignore it.
    Unknown = 3,
}

/// A scan started with [`pagescan_start_scan`]. Opaque. Free it with
/// [`pagescan_scan_free`]; freeing it does not stop the scan.
pub struct PagescanScan {
    handle: core::ScanHandle,
}

/// One event of a scan. Opaque, and valid only inside the callback it was
/// passed to: copy what is needed.
pub struct PagescanEvent {
    scan: PagescanScan,
    body: EventBody,
}

enum EventBody {
    Progress(core::Progress),
    Page {
        number: usize,
        page: PagescanPage,
    },
    Done {
        status: PagescanStatus,
        message: CString,
        delivered: usize,
    },
    Unknown,
}

/// Called for each event of a scan started with [`pagescan_start_scan`].
///
/// Where it runs: Windows and Linux, on a thread the library starts for the
/// scan; macOS, on the main thread, from its run loop (which must be
/// running). Never assume it is the thread that called
/// [`pagescan_start_scan`], and note it may run before that call returns. The
/// events of one scan arrive one at a time, in order, and the last is always
/// `PAGESCAN_EVENT_KIND_DONE`, delivered exactly once. Return quickly. It must not
/// unwind (C++ exceptions, `longjmp`), and must not call
/// [`pagescan_scan_wait`] or [`pagescan_scan_free`] on its own scan. It may
/// call [`pagescan_scan_cancel`] (on [`pagescan_event_scan`]), and, once it has
/// seen `PAGESCAN_EVENT_KIND_DONE`, start the next scan.
pub type PagescanEventCallback =
    Option<unsafe extern "C" fn(event: *const PagescanEvent, user_data: *mut c_void)>;

/// A `user_data` pointer, which the caller promises is usable from the
/// callback's thread.
struct SendPointer(*mut c_void);
// SAFETY: the C contract says `user_data` may be used from the callback's
// thread, and until the Done callback returns.
unsafe impl Send for SendPointer {}

fn event<'a>(event: *const PagescanEvent) -> Option<&'a PagescanEvent> {
    // SAFETY: a pointer the callback was given, or NULL, by contract.
    unsafe { event.as_ref() }
}

/// Start a scan and return at once; the scan's events go to `on_event`.
///
/// `on_event` is required, and so is `out_scan`. `options` is read once and
/// may be freed after the call returns. On `PAGESCAN_STATUS_OK`, `*out_scan`
/// is a handle to free with [`pagescan_scan_free`]. The pages arrive as
/// `PAGESCAN_EVENT_KIND_PAGE` events and are not kept. `user_data` must stay valid
/// until the `PAGESCAN_EVENT_KIND_DONE` callback has returned.
///
/// If this returns anything but `PAGESCAN_STATUS_OK`, no scan was started, no
/// callback was or will be made, and `*out_scan` is NULL, so `user_data` can be
/// freed at once. That covers a bad argument, a bad DPI, and a scan already
/// running (only one scan runs at a time, on every platform). Failures that
/// come later (an unknown device, a scanner that does not answer) arrive in
/// the `PAGESCAN_EVENT_KIND_DONE` event. On macOS, a scan refused because a
/// scanner search is running, or because the main run loop never ran it, also
/// arrives as a Done event with an error status, since it is only known then.
///
/// Threads: unlike [`pagescan_scan`], this does not block, so it may be called
/// from a UI thread, and on macOS from any thread (the scan itself runs from
/// the main thread's run loop, which an AppKit app already runs).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_start_scan(
    options: *const PagescanOptions,
    on_event: PagescanEventCallback,
    user_data: *mut c_void,
    out_scan: *mut *mut PagescanScan,
) -> PagescanStatus {
    guard_status(|| {
        if out_scan.is_null() {
            return fail(PagescanStatus::InvalidArgument, "out_scan is NULL.");
        }
        // SAFETY: writable, checked above.
        unsafe { *out_scan = ptr::null_mut() };
        let Some(callback) = on_event else {
            return fail(PagescanStatus::InvalidArgument, "on_event is NULL.");
        };
        // SAFETY: a live handle or NULL, by contract.
        let Some(options) = (unsafe { options.as_ref() }) else {
            return fail(PagescanStatus::InvalidArgument, "options is NULL.");
        };
        let user_data = SendPointer(user_data);
        // Every platform delivers events from another thread or a later turn
        // of the run loop, so the first one can come before `*out_scan` is
        // written. It waits, so a Done handler that frees the memory
        // `out_scan` points into cannot race that write.
        let out_scan_written = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = out_scan_written.clone();
        let mut gate_open = false;
        let started = core::start_scan(&options.options, move |handle, event| {
            if !gate_open {
                let (written, changed) = &*gate;
                let mut written = written.lock().unwrap_or_else(|e| e.into_inner());
                while !*written {
                    written = changed.wait(written).unwrap_or_else(|e| e.into_inner());
                }
                gate_open = true;
            }
            let user_data = &user_data;
            let body = match event {
                core::ScanEvent::Progress(p) => EventBody::Progress(p),
                core::ScanEvent::Page { number, image } => EventBody::Page {
                    number,
                    page: PagescanPage {
                        image,
                        borrowed: true,
                    },
                },
                core::ScanEvent::Done(outcome) => {
                    let (status, message) = match &outcome.error {
                        None => (PagescanStatus::Ok, String::new()),
                        Some(e) => (status_of(e), e.message.clone()),
                    };
                    EventBody::Done {
                        status,
                        message: c_string(&message),
                        delivered: outcome.delivered,
                    }
                }
                _ => EventBody::Unknown,
            };
            let event = PagescanEvent {
                scan: PagescanScan {
                    handle: handle.clone(),
                },
                body,
            };
            // The guard catches a panic in the library's own code here; it can
            // do nothing about an unwind out of the C callback, which must
            // never happen (no C++ exceptions, no longjmp).
            guard((), || {
                // SAFETY: the caller's function pointer, called with the
                // caller's own pointer, as documented.
                unsafe { callback(&raw const event, user_data.0) };
            });
        });
        let status = match started {
            Ok(handle) => {
                // SAFETY: writable, checked above.
                unsafe { *out_scan = Box::into_raw(Box::new(PagescanScan { handle })) };
                PagescanStatus::Ok
            }
            Err(e) => scan_failure(&e),
        };
        let (written, changed) = &*out_scan_written;
        *written.lock().unwrap_or_else(|e| e.into_inner()) = true;
        changed.notify_all();
        status
    })
}

fn scan_of<'a>(scan: *const PagescanScan) -> Option<&'a PagescanScan> {
    // SAFETY: a live handle or NULL, by contract.
    unsafe { scan.as_ref() }
}

/// Stop a scan. Does not block; safe from any thread, including the scan's
/// own callback; does nothing once the scan has ended. The scan ends with a
/// `PAGESCAN_EVENT_KIND_DONE` event whose status is `PAGESCAN_STATUS_CANCELLED`.
/// It reaches only this scan.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_scan_cancel(scan: *const PagescanScan) {
    guard((), || {
        if let Some(scan) = scan_of(scan) {
            scan.handle.cancel();
        }
    });
}

/// Whether the scan has ended and its `PAGESCAN_EVENT_KIND_DONE` callback has
/// returned. False for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_scan_is_done(scan: *const PagescanScan) -> bool {
    guard(false, || scan_of(scan).is_some_and(|s| s.handle.is_done()))
}

/// Block until the scan has ended and its `PAGESCAN_EVENT_KIND_DONE` callback has
/// returned. Never call it from the scan's own callback. On macOS it runs the
/// main run loop while it waits when called on the main thread (otherwise the
/// scan could never finish), which blocks the app's own event handling: a GUI
/// app waits on a worker thread, or uses the Done event instead.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_scan_wait(scan: *const PagescanScan) {
    guard((), || {
        if let Some(scan) = scan_of(scan) {
            scan.handle.wait();
        }
    });
}

/// Release a scan handle. NULL is fine. This does not stop the scan: it runs
/// to its end and calls back as usual, so keep `user_data` valid until the
/// Done event, or cancel first. Never free a handle from its own callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_scan_free(scan: *mut PagescanScan) {
    guard((), || {
        if !scan.is_null() {
            // SAFETY: made by `pagescan_start_scan` with Box::into_raw, freed once.
            drop(unsafe { Box::from_raw(scan) });
        }
    });
}

/// What kind of event this is. `PAGESCAN_EVENT_KIND_UNKNOWN` for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_kind(event: *const PagescanEvent) -> PagescanEventKind {
    guard(PagescanEventKind::Unknown, || {
        match event_of(event).map(|e| &e.body) {
            Some(EventBody::Progress(_)) => PagescanEventKind::Progress,
            Some(EventBody::Page { .. }) => PagescanEventKind::Page,
            Some(EventBody::Done { .. }) => PagescanEventKind::Done,
            _ => PagescanEventKind::Unknown,
        }
    })
}

fn event_of<'a>(e: *const PagescanEvent) -> Option<&'a PagescanEvent> {
    event(e)
}

/// The scan this event belongs to, for [`pagescan_scan_cancel`] from inside
/// the callback. Borrowed: valid only during the callback, and not to be
/// freed. NULL for NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_scan(event: *const PagescanEvent) -> *const PagescanScan {
    guard(ptr::null(), || {
        event_of(event).map_or(ptr::null(), |e| ptr::from_ref(&e.scan))
    })
}

/// For a progress event: what it reports (`PAGESCAN_PROGRESS_KIND_...`).
/// Other events give `PAGESCAN_PROGRESS_KIND_UNKNOWN`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_progress_kind(
    event: *const PagescanEvent,
) -> PagescanProgressKind {
    guard(PagescanProgressKind::Unknown, || {
        match event_of(event).map(|e| &e.body) {
            Some(EventBody::Progress(p)) => progress_parts(*p).0,
            _ => PagescanProgressKind::Unknown,
        }
    })
}

/// For a progress event: its value (see [`PagescanProgressKind`]). 0 otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_progress_value(event: *const PagescanEvent) -> i32 {
    guard(0, || match event_of(event).map(|e| &e.body) {
        Some(EventBody::Progress(p)) => progress_parts(*p).1,
        _ => 0,
    })
}

/// For a page event: the page's 1-based position. 0 otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_page_number(event: *const PagescanEvent) -> usize {
    guard(0, || match event_of(event).map(|e| &e.body) {
        Some(EventBody::Page { number, .. }) => *number,
        _ => 0,
    })
}

/// For a page event: the page. Borrowed: valid only during the callback, and
/// not to be freed; keep it with [`pagescan_page_clone`]. NULL otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_page(event: *const PagescanEvent) -> *const PagescanPage {
    guard(ptr::null(), || match event_of(event).map(|e| &e.body) {
        Some(EventBody::Page { page, .. }) => ptr::from_ref(page),
        _ => ptr::null(),
    })
}

/// For a done event: how the scan ended. `PAGESCAN_STATUS_OK` for one that
/// completed, `PAGESCAN_STATUS_CANCELLED` for one that was stopped (not a
/// failure), otherwise the error. `PAGESCAN_STATUS_INVALID_ARGUMENT` for any
/// other event.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_status(event: *const PagescanEvent) -> PagescanStatus {
    guard(PagescanStatus::Panic, || {
        match event_of(event).map(|e| &e.body) {
            Some(EventBody::Done { status, .. }) => *status,
            _ => PagescanStatus::InvalidArgument,
        }
    })
}

/// For a done event: the error message, or "" when the scan completed.
/// Borrowed: valid only during the callback. Never NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_message(event: *const PagescanEvent) -> *const c_char {
    guard(c"".as_ptr(), || match event_of(event).map(|e| &e.body) {
        Some(EventBody::Done { message, .. }) => message.as_ptr(),
        _ => c"".as_ptr(),
    })
}

/// For a done event: how many pages the scan delivered, which is also how many
/// a cancelled or failed scan produced. 0 otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pagescan_event_delivered(event: *const PagescanEvent) -> usize {
    guard(0, || match event_of(event).map(|e| &e.body) {
        Some(EventBody::Done { delivered, .. }) => *delivered,
        _ => 0,
    })
}

/// Ask a running scan to stop. The pages finished so far are kept. Does not
/// block; safe from any thread, including a callback.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_cancel() {
    guard((), core::cancel);
}

/// How many threads are still stuck in a scanner driver that a call gave up
/// on. A program about to exit should not wait for them.
#[unsafe(no_mangle)]
pub extern "C" fn pagescan_stuck_driver_threads() -> usize {
    guard(0, core::stuck_driver_threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last_error() -> String {
        // SAFETY: pagescan_last_error returns a valid NUL-terminated string.
        unsafe { CStr::from_ptr(pagescan_last_error()) }
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn null_arguments_are_refused_not_dereferenced() {
        // SAFETY: the point of the test is that NULL is handled.
        unsafe {
            assert_eq!(
                pagescan_list_scanners(ptr::null_mut()),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_new(ptr::null(), ptr::null_mut()),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_dpi(ptr::null_mut(), 300),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_scan(ptr::null(), None, None, ptr::null_mut(), ptr::null_mut()),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(pagescan_devices_count(ptr::null()), 0);
            assert!(pagescan_devices_id(ptr::null(), 0).is_null());
            assert_eq!(pagescan_page_width(ptr::null()), 0);
            pagescan_devices_free(ptr::null_mut());
            pagescan_options_free(ptr::null_mut());
            pagescan_page_free(ptr::null_mut());
            pagescan_result_free(ptr::null_mut());
            pagescan_buffer_free(ptr::null_mut());
        }
        assert!(last_error().contains("NULL"));
    }

    #[test]
    fn options_validate_their_input() {
        let mut options = ptr::null_mut();
        // SAFETY: valid pointers throughout.
        unsafe {
            assert_eq!(
                pagescan_options_new(c"test:0".as_ptr(), &mut options),
                PagescanStatus::Ok
            );
            assert_eq!(
                pagescan_options_set_color(options, 7),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_source(options, 99, ptr::null()),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_source(options, PAGESCAN_SOURCE_ID, ptr::null()),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_timeout_ms(options, 0),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_timeout_ms(options, u64::MAX),
                PagescanStatus::InvalidArgument
            );
            assert_eq!(
                pagescan_options_set_source(options, PAGESCAN_SOURCE_ID, c"x".as_ptr()),
                PagescanStatus::Ok
            );
            let bad = [0xffu8, 0];
            assert_eq!(
                pagescan_options_new(bad.as_ptr().cast(), &mut options),
                PagescanStatus::InvalidArgument
            );
            assert!(options.is_null());
        }
    }

    #[test]
    fn out_of_range_dpi_is_an_error_with_a_message() {
        let mut options = ptr::null_mut();
        let mut result = ptr::null_mut();
        // SAFETY: valid pointers throughout.
        unsafe {
            pagescan_options_new(c"nothing".as_ptr(), &mut options);
            pagescan_options_set_dpi(options, 10);
            let status = pagescan_scan(options, None, None, ptr::null_mut(), &mut result);
            assert_eq!(status, PagescanStatus::Error);
            assert!(!result.is_null());
            assert_eq!(pagescan_result_page_count(result), 0);
            pagescan_result_free(result);
            pagescan_options_free(options);
        }
        assert!(last_error().contains("DPI"));
    }

    #[test]
    fn a_panic_becomes_a_status_not_an_unwind() {
        let status = guard_status(|| panic!("boom"));
        assert_eq!(status, PagescanStatus::Panic);
        assert!(last_error().contains("boom"));
        assert_eq!(guard(5, || -> i32 { panic!("again") }), 5);
    }

    #[test]
    fn pages_from_the_library_refuse_to_be_freed_and_clones_can_be() {
        let page = PagescanPage {
            image: DynamicImage::new_luma8(4, 3),
            borrowed: true,
        };
        let page_ptr = &raw const page;
        let (mut length, mut buffer, mut buffer_length) = (0usize, ptr::null_mut(), 0usize);
        // SAFETY: `page` is live; the clone is a separate allocation.
        unsafe {
            assert_eq!(pagescan_page_width(page_ptr), 4);
            assert_eq!(pagescan_page_channels(page_ptr), 1);
            assert!(!pagescan_page_pixels(page_ptr, &mut length).is_null());
            assert_eq!(length, 12);
            pagescan_page_free(page_ptr.cast_mut());
            assert!(last_error().contains("owned by the library"));
            let copy = pagescan_page_clone(page_ptr);
            assert_eq!(
                pagescan_page_encode_png(copy, &mut buffer, &mut buffer_length),
                PagescanStatus::Ok
            );
            assert!(buffer_length > 8);
            assert_eq!(std::slice::from_raw_parts(buffer, 4), b"\x89PNG");
            pagescan_buffer_free(buffer);
            pagescan_page_free(copy);
        }
    }

    /// The callback reads the handle `pagescan_start_scan` stored, as a C
    /// host whose `user_data` holds `out_scan` would.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn out_scan_is_written_before_the_first_event() {
        struct Host {
            scan: *mut PagescanScan,
            saw_handle: std::sync::atomic::AtomicBool,
        }
        unsafe extern "C" fn on_event(_: *const PagescanEvent, user_data: *mut c_void) {
            // SAFETY: the test's `Host`, alive until Done has returned.
            let host = unsafe { &*user_data.cast::<Host>() };
            if !host.scan.is_null() {
                host.saw_handle
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let mut host = Host {
            scan: ptr::null_mut(),
            saw_handle: std::sync::atomic::AtomicBool::new(false),
        };
        let device = CString::new("no such scanner").expect("no NUL");
        let mut options = ptr::null_mut();
        // SAFETY: valid pointers throughout; `host` outlives the scan, which
        // is waited for before it goes.
        unsafe {
            assert_eq!(
                pagescan_options_new(device.as_ptr(), &mut options),
                PagescanStatus::Ok
            );
            let host_ptr = &raw mut host;
            let status = pagescan_start_scan(
                options,
                Some(on_event),
                host_ptr.cast(),
                &raw mut (*host_ptr).scan,
            );
            pagescan_options_free(options);
            assert_eq!(status, PagescanStatus::Ok);
            pagescan_scan_wait(host.scan);
            pagescan_scan_free(host.scan);
        }
        assert!(host.saw_handle.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn version_and_last_error_are_never_null() {
        assert!(!pagescan_version().is_null());
        assert!(!pagescan_last_error().is_null());
    }
}
