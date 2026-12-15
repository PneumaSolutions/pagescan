//! macOS backend: ImageCaptureCore (`ICDeviceBrowser` + `ICScannerDevice`).
//!
//! ImageCaptureCore is asynchronous and delivers delegate callbacks on the
//! main thread, with no way to ask for another thread or queue.
//!
//! [`crate::start_scan`] is driven by exactly that: the scan is a state
//! machine (browse, open the session, select the unit, scan, close), advanced
//! by the delegate's answers and a 50 ms poll on the main dispatch queue, both
//! served by the app's own run loop. It never runs a run loop itself, so an
//! app's windows and Stop button work with no help (no `app_events`, modal
//! window or autorelease special cases), and it may be called from any thread.
//!
//! The blocking [`crate::scan`] is `start_scan` plus a wait, and must be
//! called from the main thread, where the wait runs the main run loop. That
//! does not dispatch an application's window events, so with
//! [`crate::ScanOptions::app_events`] pending AppKit events are dispatched too
//! while waiting. Listing scanners still pumps the run loop in the same way,
//! and so keeps those special cases.
//!
//! Flow: browse for scanners (USB, shared, Bonjour/eSCL network), open a
//! session, select the functional unit (flatbed or feeder), configure it,
//! scan to PNG files in a private temp folder, decode them, then close the
//! session and delete the folder.
use crate::{
    ColorMode, Device, MAXIMUM_PAGES, Progress, ScanError, ScanEvent, ScanHandle, ScanOptions,
    ScanOutcome, Source, SourceChoice, SourceKind,
    common::{
        activity::Activity,
        delivery::{OnPage, Pages},
        main_hop,
    },
    decode, output,
};
use image::DynamicImage;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
};
use objc2_foundation::{
    NSArray, NSDate, NSDefaultRunLoopMode, NSError, NSIndexSet, NSNotFound, NSNumber, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSString, NSUInteger, NSURL,
};
use objc2_image_capture_core::{
    ICDevice, ICDeviceBrowser, ICDeviceBrowserDelegate, ICDeviceDelegate, ICDeviceLocationTypeMask,
    ICDeviceTypeMask, ICScannerBitDepth, ICScannerDevice, ICScannerDeviceDelegate,
    ICScannerFunctionalUnit, ICScannerFunctionalUnitDocumentFeeder, ICScannerFunctionalUnitFlatbed,
    ICScannerFunctionalUnitType, ICScannerMeasurementUnit, ICScannerPixelDataType,
    ICScannerTransferMode,
};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The cancel flag of the scan in progress, if any. Each scan has a flag of
/// its own (the same design as the Windows backend), so [`cancel`] reaches
/// only the current scan. Scanner searches never have one, and a flag left
/// set by an earlier scan cannot abort anything, because a new scan starts
/// with a fresh flag.
static CURRENT: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Holds a scan's cancel flag as the current one until dropped.
struct ScanFlag(Arc<AtomicBool>);

impl ScanFlag {
    /// Make `flag`, the scan's own, the one [`cancel`] reaches.
    fn adopt(flag: Arc<AtomicBool>) -> Self {
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(flag.clone());
        Self(flag)
    }

    #[cfg(test)]
    fn begin() -> Self {
        Self::adopt(Arc::new(AtomicBool::new(false)))
    }
}

impl Drop for ScanFlag {
    fn drop(&mut self) {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        // Only clear our own entry, never a newer scan's.
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &self.0)) {
            *current = None;
        }
    }
}

use crate::common::CANCELLED_MESSAGE;

/// Set while a scan or a scanner search is using ImageCaptureCore. The main
/// run loop also services work posted from other threads, so without this a
/// search posted from a worker thread could start in the middle of a scan.
static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy;
impl Busy {
    fn start() -> Result<Self, ScanError> {
        if BUSY.swap(true, Ordering::AcqRel) {
            return Err(ScanError::new(
                "Another scan or scanner search is already running.",
            ));
        }
        Ok(Self)
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

/// How long the main thread has to begin a search posted from another thread.
const MAIN_THREAD_START: Duration = Duration::from_secs(20);

unsafe extern "C" {
    /// libdispatch's main queue (`dispatch_get_main_queue()` is this, address taken).
    static _dispatch_main_q: std::ffi::c_void;
    fn dispatch_async_f(
        queue: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
        work: extern "C" fn(*mut std::ffi::c_void),
    );
}

extern "C" fn run_posted_job(context: *mut std::ffi::c_void) {
    // SAFETY: `context` is the `Box<Job>` leaked by `post_to_main_thread`,
    // and libdispatch calls this exactly once per block.
    let job = unsafe { Box::from_raw(context.cast::<main_hop::Job>()) };
    // A panic must not unwind out of this C callback, which would abort the process. Caught, the job's result never
    // arrives and the waiting caller gets an error instead.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
        crate::debug("listing scanners on the main thread panicked");
    }
}

/// Queue `job` on the main dispatch queue, which the main run loop (the one
/// this backend pumps, or an app's own) services.
fn post_to_main_thread(job: main_hop::Job) {
    let context = Box::into_raw(Box::new(job)).cast::<std::ffi::c_void>();
    // SAFETY: the main queue lives for the whole process; the context is
    // freed by `run_posted_job`.
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, context, run_posted_job) };
}
/// Set for the length of a scan whose options ask for app events.
static APP_EVENTS: AtomicBool = AtomicBool::new(false);

/// Stops the scan in progress, including while it is still connecting. Does
/// nothing when no scan is running, and never affects a scanner search.
pub fn cancel() {
    if let Some(flag) = &*CURRENT.lock().unwrap_or_else(|e| e.into_inner()) {
        flag.store(true, Ordering::Release);
    }
}

/// How long to keep browsing after local devices are listed, so Bonjour
/// (network) scanners have time to appear.
const NETWORK_GRACE: Duration = Duration::from_secs(3);
/// Longest time to browse for devices.
const BROWSE_LIMIT: Duration = Duration::from_secs(10);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const SELECT_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Time allowed for the scanner to stop after a cancel request.
const CANCEL_GRACE: Duration = Duration::from_secs(15);

/// Everything the delegate has heard. Only touched on the main thread.
#[derive(Default)]
struct Events {
    devices: Vec<Retained<ICScannerDevice>>,
    enumerated_local: bool,
    session_opened: Option<Result<(), String>>,
    session_closed: bool,
    /// Why the scanner closed the session, if it said.
    closed_error: Option<String>,
    /// The scanner went away, so there's nothing left to tell to stop.
    removed: bool,
    ready: bool,
    selected: Vec<(ICScannerFunctionalUnitType, Option<String>)>,
    pages: Vec<PathBuf>,
    completed: Option<Option<String>>,
    device_error: Option<String>,
    /// The current scan's cancel flag. Unset for a scanner search, which
    /// therefore can never be cancelled.
    cancel: Option<Arc<AtomicBool>>,
}

fn describe(error: &NSError) -> String {
    let text = error.localizedDescription().to_string();
    if text.is_empty() {
        format!("Scanner error {} ({}).", error.code(), error.domain())
    } else {
        text
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Delegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PagescanScannerDelegate"]
    #[ivars = RefCell<Events>]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl ICDeviceBrowserDelegate for Delegate {
        #[unsafe(method(deviceBrowser:didAddDevice:moreComing:))]
        fn did_add_device(&self, _browser: &ICDeviceBrowser, device: &ICDevice, _more: bool) {
            if let Some(scanner) = device.downcast_ref::<ICScannerDevice>() {
                self.ivars().borrow_mut().devices.push(scanner.retain());
            }
        }

        #[unsafe(method(deviceBrowser:didRemoveDevice:moreGoing:))]
        fn did_remove_device(&self, _browser: &ICDeviceBrowser, device: &ICDevice, _more: bool) {
            self.ivars().borrow_mut().devices.retain(|known| {
                let known: &ICDevice = known;
                !std::ptr::eq(known, device)
            });
        }

        #[unsafe(method(deviceBrowserDidEnumerateLocalDevices:))]
        fn did_enumerate_local(&self, _browser: &ICDeviceBrowser) {
            self.ivars().borrow_mut().enumerated_local = true;
        }
    }

    unsafe impl ICDeviceDelegate for Delegate {
        #[unsafe(method(device:didCloseSessionWithError:))]
        fn did_close_session(&self, _device: &ICDevice, error: Option<&NSError>) {
            let mut events = self.ivars().borrow_mut();
            events.session_closed = true;
            events.closed_error = error.map(describe);
        }

        #[unsafe(method(didRemoveDevice:))]
        fn device_removed(&self, _device: &ICDevice) {
            let mut events = self.ivars().borrow_mut();
            events.removed = true;
            events.device_error = Some("The scanner was disconnected.".into());
        }

        #[unsafe(method(device:didOpenSessionWithError:))]
        fn did_open_session(&self, _device: &ICDevice, error: Option<&NSError>) {
            self.ivars().borrow_mut().session_opened = Some(match error {
                None => Ok(()),
                Some(e) => Err(describe(e)),
            });
        }

        #[unsafe(method(deviceDidBecomeReady:))]
        fn did_become_ready(&self, _device: &ICDevice) {
            self.ivars().borrow_mut().ready = true;
        }

        #[unsafe(method(device:didEncounterError:))]
        fn did_encounter_error(&self, _device: &ICDevice, error: Option<&NSError>) {
            if let Some(e) = error {
                self.ivars().borrow_mut().device_error = Some(describe(e));
            }
        }
    }

    unsafe impl ICScannerDeviceDelegate for Delegate {
        #[unsafe(method(scannerDevice:didSelectFunctionalUnit:error:))]
        fn did_select_unit(
            &self,
            _scanner: &ICScannerDevice,
            unit: Option<&ICScannerFunctionalUnit>,
            error: Option<&NSError>,
        ) {
            // Declared non-null, but after a scan was cancelled while connecting, ImageCaptureCore
            // calls this with no unit; reading its type would message nil and panic.
            let Some(unit) = unit else {
                if let Some(error) = error {
                    let unknown = ICScannerFunctionalUnitType(NSUInteger::MAX);
                    self.ivars().borrow_mut().selected.push((unknown, Some(describe(error))));
                }
                return;
            };
            let kind = unsafe { unit.r#type() };
            self.ivars().borrow_mut().selected.push((kind, error.map(describe)));
        }

        #[unsafe(method(scannerDevice:didScanToURL:))]
        fn did_scan_to_url(&self, _scanner: &ICScannerDevice, url: &NSURL) {
            if let Some(path) = url.path() {
                self.ivars().borrow_mut().pages.push(PathBuf::from(path.to_string()));
            }
        }

        #[unsafe(method(scannerDevice:didCompleteScanWithError:))]
        fn did_complete_scan(&self, _scanner: &ICScannerDevice, error: Option<&NSError>) {
            self.ivars().borrow_mut().completed = Some(error.map(describe));
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RefCell::new(Events::default()));
        unsafe { msg_send![super(this), init] }
    }

    fn events(&self) -> std::cell::RefMut<'_, Events> {
        self.ivars().borrow_mut()
    }

    /// Run the main run loop until `done` is true or `timeout` passes.
    fn pump(&self, timeout: Duration, done: impl FnMut(&Events) -> bool) -> bool {
        self.pump_with(timeout, false, done)
    }

    /// Like [`pump`](Self::pump), but also returns false at once if the
    /// current scan is cancelled. Check [`cancelled`](Self::cancelled) to
    /// tell that from a timeout.
    fn pump_unless_cancelled(&self, timeout: Duration, done: impl FnMut(&Events) -> bool) -> bool {
        self.pump_with(timeout, true, done)
    }

    fn cancelled(&self) -> bool {
        self.ivars()
            .borrow()
            .cancel
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Acquire))
    }

    fn pump_with(
        &self,
        timeout: Duration,
        stop_on_cancel: bool,
        mut done: impl FnMut(&Events) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done(&self.ivars().borrow()) {
                return true;
            }
            if stop_on_cancel && self.cancelled() {
                return false;
            }
            if Instant::now() >= deadline {
                return false;
            }
            run_briefly();
        }
    }
}

/// Run the current (main) run loop for up to 50 ms, dispatching the app's
/// own events first when the scan asked for that.
fn run_briefly() {
    // Drained each pass, as an app's own event loop does: otherwise a long feeder scan keeps every autoreleased
    // event and string until it returns, and a command line program without a pool of its own keeps them for good.
    let ran = objc2::rc::autoreleasepool(|_| {
        if APP_EVENTS.load(Ordering::Acquire) {
            dispatch_app_events();
        }
        let limit = NSDate::dateWithTimeIntervalSinceNow(0.05);
        NSRunLoop::currentRunLoop().runMode_beforeDate(unsafe { NSDefaultRunLoopMode }, &limit)
    });
    if !ran {
        // No input sources yet; avoid spinning.
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe extern "C" {
    fn dlsym(
        handle: *mut std::ffi::c_void,
        symbol: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
}

/// `RTLD_DEFAULT` on macOS: look the symbol up in everything loaded.
const RTLD_DEFAULT: *mut std::ffi::c_void = -2isize as *mut std::ffi::c_void;

/// The application the program made, if it is an AppKit app: AppKit's `NSApp`, looked up at run time so this
/// library doesn't link AppKit. `sharedApplication` would make an application in a program that has none.
fn running_app() -> Option<Retained<AnyObject>> {
    // SAFETY: dlsym with a NUL-terminated name; the result is null or the address of AppKit's `NSApp` variable.
    let symbol = unsafe { dlsym(RTLD_DEFAULT, c"NSApp".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: `NSApp` is an `NSApplication *`, nil until the program makes its application.
    unsafe { Retained::retain(*symbol.cast::<*mut AnyObject>()) }
}

/// Hand pending AppKit events (key presses, clicks) to the application, as
/// its own event loop would, when the process is an AppKit app. While a window
/// is modal, only events for it go through, as in AppKit's own modal loop.
fn dispatch_app_events() {
    let Some(app) = running_app() else {
        return;
    };
    // SAFETY: on the main thread (checked by every caller's MainThreadMarker).
    let modal: Option<Retained<AnyObject>> = unsafe { msg_send![&app, modalWindow] };
    let past = NSDate::distantPast();
    // A bound, so a flood of events cannot keep the scan from being serviced.
    for _ in 0..64 {
        // SAFETY: NSEventMaskAny, a date, a run loop mode and a BOOL, as
        // -[NSApplication nextEventMatchingMask:untilDate:inMode:dequeue:]
        // takes them; the event is retained for the call that sends it.
        let event: Option<Retained<AnyObject>> = unsafe {
            msg_send![
                &app,
                nextEventMatchingMask: usize::MAX,
                untilDate: &*past,
                inMode: NSDefaultRunLoopMode,
                dequeue: Bool::YES
            ]
        };
        let Some(event) = event else { break };
        if let Some(modal) = &modal
            && !reaches_modal(&event, modal)
        {
            // Dropped, as a click outside a modal window is.
            continue;
        }
        // SAFETY: an event the application itself just dequeued.
        let () = unsafe { msg_send![&app, sendEvent: &*event] };
    }
}

/// Whether `event` may go through while `modal` is the modal window: it has no window, or it is for the modal
/// window, one of its sheets, or a window that works while another is modal (a panel).
fn reaches_modal(event: &AnyObject, modal: &AnyObject) -> bool {
    // SAFETY: `event` is an NSEvent and `modal` an NSWindow, on the main thread.
    let window: Option<Retained<AnyObject>> = unsafe { msg_send![event, window] };
    let Some(window) = window else { return true };
    if std::ptr::eq(&*window, modal) {
        return true;
    }
    let parent: Option<Retained<AnyObject>> = unsafe { msg_send![&window, sheetParent] };
    if parent.is_some_and(|parent| std::ptr::eq(&*parent, modal)) {
        return true;
    }
    unsafe { msg_send![&window, worksWhenModal] }
}

/// Clears [`APP_EVENTS`] when the scan ends, however it ends.
struct AppEvents;
impl AppEvents {
    fn start(enabled: bool) -> Self {
        APP_EVENTS.store(enabled, Ordering::Release);
        Self
    }
}
impl Drop for AppEvents {
    fn drop(&mut self) {
        APP_EVENTS.store(false, Ordering::Release);
    }
}

fn main_thread() -> Result<MainThreadMarker, ScanError> {
    MainThreadMarker::new()
        .ok_or_else(|| ScanError::new("On macOS, the blocking scan must be called from the main thread. (start_scan, and listing scanners, work from any thread.)"))
}

/// A stable ID for a device: persistent ID, else UUID, else name.
fn device_id(device: &ICScannerDevice) -> String {
    unsafe {
        device
            .persistentIDString()
            .or_else(|| device.UUIDString())
            .or_else(|| device.name())
    }
    .map(|s| s.to_string())
    .unwrap_or_default()
}

fn device_name(device: &ICScannerDevice) -> String {
    unsafe { device.name() }
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Scanner".into())
}

thread_local! {
    /// The one device browser, started on first use and never stopped. Stopping a browser and starting another in
    /// the same process gives the same scanner a new device object, and a network scanner then keeps disappearing
    /// and reappearing, and never answers a session request: listing and then scanning failed every time.
    static BROWSER: RefCell<Option<Retained<ICDeviceBrowser>>> = const { RefCell::new(None) };
}

/// Start browsing for scanners and wait for local devices plus a grace
/// period for network devices. Stop early once `want` is found.
fn browse(delegate: &Delegate, want: Option<&str>) -> Retained<ICDeviceBrowser> {
    let browser = browse_start(delegate);
    let started = Instant::now();
    let mut local_done_at: Option<Instant> = None;
    delegate.pump_unless_cancelled(BROWSE_LIMIT, |events| {
        if let Some(id) = want
            && events.devices.iter().any(|d| device_id(d) == id)
        {
            return true;
        }
        if events.enumerated_local && local_done_at.is_none() {
            local_done_at = Some(Instant::now());
        }
        // Some systems never send the "local devices enumerated" callback.
        let since = local_done_at.unwrap_or(started + NETWORK_GRACE);
        Instant::now() >= since + NETWORK_GRACE
    });
    browser
}

/// Point the (one) device browser at `delegate`, starting it on first use.
/// Devices it already knows are copied into the delegate; the rest arrive as
/// delegate calls.
fn browse_start(delegate: &Delegate) -> Retained<ICDeviceBrowser> {
    let existing = BROWSER.with_borrow(Clone::clone);
    if let Some(browser) = existing {
        unsafe { browser.setDelegate(Some(ProtocolObject::from_ref(delegate))) };
        // A browser announces each device once, to the delegate it had then, so the ones it knows are read from it.
        let known: Vec<Retained<ICScannerDevice>> = unsafe { browser.devices() }
            .map(|devices| devices.to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|device| device.downcast::<ICScannerDevice>().ok())
            .collect();
        let mut events = delegate.events();
        events.devices = known;
        events.enumerated_local = true;
        drop(events);
        browser
    } else {
        let browser = unsafe { ICDeviceBrowser::new() };
        let mask = ICDeviceTypeMask::Scanner.0
            | ICDeviceLocationTypeMask::Local.0
            | ICDeviceLocationTypeMask::Shared.0
            | ICDeviceLocationTypeMask::Bonjour.0
            | ICDeviceLocationTypeMask::Bluetooth.0
            | ICDeviceLocationTypeMask::Remote.0;
        unsafe {
            browser.setDelegate(Some(ProtocolObject::from_ref(delegate)));
            browser.setBrowsedDeviceTypeMask(ICDeviceTypeMask(mask));
            browser.start();
        }
        BROWSER.with_borrow_mut(|slot| *slot = Some(browser.clone()));
        browser
    }
}

/// Clears the unretained delegate pointers that the browser and scanners
/// hold, and stops browsing, when dropped. Declared after the `Delegate`, so
/// it runs first even if a step panics (for example, a library caller's
/// progress closure), and ImageCaptureCore can never call a freed delegate.
struct Detach<'a> {
    browser: &'a ICDeviceBrowser,
    scanners: &'a [Retained<ICScannerDevice>],
}

impl Drop for Detach<'_> {
    fn drop(&mut self) {
        unsafe {
            for scanner in self.scanners {
                scanner.setDelegate(None);
            }
            // Left running for the next call; see BROWSER.
            self.browser.setDelegate(None);
        }
    }
}

fn open_session(delegate: &Delegate, scanner: &ICScannerDevice) -> Result<(), String> {
    {
        let mut events = delegate.events();
        events.session_opened = None;
        events.session_closed = false;
        events.closed_error = None;
        events.removed = false;
        events.ready = false;
        events.selected.clear();
        events.device_error = None;
    }
    unsafe { scanner.setDelegate(Some(ProtocolObject::from_ref(delegate))) };
    // The device object lives as long as the process (see BROWSER), so a session an earlier call couldn't close is
    // still open, and a new request would fail.
    if unsafe { scanner.hasOpenSession() } {
        unsafe { scanner.requestCloseSession() };
        delegate.pump(CLOSE_TIMEOUT, |e| e.session_closed);
        delegate.events().session_closed = false;
    }
    unsafe { scanner.requestOpenSession() };
    if !delegate.pump_unless_cancelled(SESSION_TIMEOUT, |e| e.session_opened.is_some()) {
        if delegate.cancelled() {
            // The request goes on after a cancel, and an answer nobody waits for leaves the session open, which
            // makes every later request fail. Wait for it, so close_session can close it.
            delegate.pump(SESSION_TIMEOUT, |e| e.session_opened.is_some());
            return Err(CANCELLED_MESSAGE.into());
        }
        return Err("The scanner did not respond. Check that it is on and connected.".into());
    }
    delegate.events().session_opened.take().unwrap_or(Ok(()))?;
    // The scanner reports ready and selects its default unit shortly after.
    delegate.pump_unless_cancelled(SELECT_TIMEOUT, |e| e.ready || !e.selected.is_empty());
    if delegate.cancelled() {
        return Err(CANCELLED_MESSAGE.into());
    }
    Ok(())
}

fn close_session(delegate: &Delegate, scanner: &ICScannerDevice) {
    if unsafe { scanner.hasOpenSession() } {
        delegate.events().session_closed = false;
        unsafe { scanner.requestCloseSession() };
        delegate.pump(CLOSE_TIMEOUT, |e| e.session_closed);
    }
    unsafe { scanner.setDelegate(None) };
}

fn selected_unit(scanner: &ICScannerDevice) -> Option<Retained<ICScannerFunctionalUnit>> {
    // Declared non-null in the headers, but can be nil before the scanner is
    // ready; read it as optional.
    unsafe { msg_send![scanner, selectedFunctionalUnit] }
}

fn select_unit(
    delegate: &Delegate,
    scanner: &ICScannerDevice,
    kind: ICScannerFunctionalUnitType,
) -> Result<Retained<ICScannerFunctionalUnit>, String> {
    if let Some(unit) = selected_unit(scanner)
        && unsafe { unit.r#type() } == kind
    {
        return Ok(unit);
    }
    delegate.events().selected.clear();
    unsafe { scanner.requestSelectFunctionalUnit(kind) };
    let found = delegate.pump_unless_cancelled(SELECT_TIMEOUT, |e| {
        e.selected
            .iter()
            .any(|(k, err)| *k == kind || err.is_some())
    });
    if let Some((_, Some(err))) = delegate.events().selected.iter().find(|(_, e)| e.is_some()) {
        return Err(err.clone());
    }
    if delegate.cancelled() && !found {
        return Err(CANCELLED_MESSAGE.into());
    }
    match selected_unit(scanner) {
        Some(unit) if found && unsafe { unit.r#type() } == kind => Ok(unit),
        _ => Err("The scanner did not switch to the requested source.".into()),
    }
}

fn available_units(scanner: &ICScannerDevice) -> Vec<ICScannerFunctionalUnitType> {
    // Declared non-null, but nil after a scan was cancelled while connecting.
    let types: Option<Retained<NSArray<NSNumber>>> =
        unsafe { msg_send![scanner, availableFunctionalUnitTypes] };
    let mut kinds: Vec<_> = types
        .map(|types| types.to_vec())
        .unwrap_or_default()
        .iter()
        .map(|n| ICScannerFunctionalUnitType(n.unsignedIntegerValue()))
        .filter(|k| {
            *k == ICScannerFunctionalUnitType::Flatbed
                || *k == ICScannerFunctionalUnitType::DocumentFeeder
        })
        .collect();
    if kinds.is_empty()
        && let Some(unit) = selected_unit(scanner)
    {
        kinds.push(unsafe { unit.r#type() });
    }
    kinds
}

fn sources_of(delegate: &Delegate, scanner: &ICScannerDevice) -> Result<Vec<Source>, String> {
    let mut sources = vec![];
    for kind in available_units(scanner) {
        if kind == ICScannerFunctionalUnitType::Flatbed {
            sources.push(Source {
                id: "flatbed".into(),
                kind: SourceKind::Flatbed,
                duplex: false,
            });
        } else if kind == ICScannerFunctionalUnitType::DocumentFeeder {
            // Duplex support is only visible once the feeder is selected.
            let duplex = select_unit(delegate, scanner, kind)
                .ok()
                .and_then(|unit| {
                    unit.downcast::<ICScannerFunctionalUnitDocumentFeeder>()
                        .ok()
                })
                .is_some_and(|feeder| unsafe { feeder.supportsDuplexScanning() });
            sources.push(Source {
                id: "feeder".into(),
                kind: SourceKind::Feeder,
                duplex,
            });
        }
    }
    Ok(sources)
}

/// List scanners. Any thread may call this: from the main thread it runs
/// right away; from another thread the work is posted to the main thread,
/// which must be running its run loop (any AppKit app is). A main thread that
/// is blocked waiting for this call is not deadlocked: the call fails after
/// [`MAIN_THREAD_START`] with an error.
pub fn devices() -> Result<Vec<Device>, ScanError> {
    if MainThreadMarker::new().is_some() {
        return devices_on_main_thread(false);
    }
    // The app's own event loop is waiting on this listing, so its windows are kept answering meanwhile, a
    // "looking for scanners" window's Cancel button among them.
    main_hop::run_via(post_to_main_thread, MAIN_THREAD_START, || {
        devices_on_main_thread(true)
    })?
}

fn devices_on_main_thread(app_events: bool) -> Result<Vec<Device>, ScanError> {
    let mtm = main_thread()?;
    let _busy = Busy::start()?;
    // Only once this listing holds Busy, so one refused while a scan runs can't switch that scan's events off.
    let _events = AppEvents::start(app_events);
    let delegate = Delegate::new(mtm);
    let browser = browse(&delegate, None);
    let scanners = delegate.events().devices.clone();
    let _detach = Detach {
        browser: &browser,
        scanners: &scanners,
    };
    let mut result = vec![];
    for scanner in scanners.iter().take(100) {
        let sources =
            open_session(&delegate, scanner).and_then(|()| sources_of(&delegate, scanner));
        close_session(&delegate, scanner);
        let (sources, error) = match sources {
            Ok(sources) => (sources, None),
            Err(e) => (vec![], Some(e)),
        };
        result.push(Device {
            id: device_id(scanner),
            name: device_name(scanner),
            sources,
            error,
            driver: crate::Driver::ImageCapture,
        });
    }
    Ok(result)
}

/// The values in an index set, for error messages (at most 64).
fn index_values(set: &NSIndexSet) -> Vec<usize> {
    let mut values = vec![];
    let mut index = set.firstIndex();
    while index != NSNotFound as usize && values.len() < 64 {
        values.push(index);
        index = set.indexGreaterThanIndex(index);
    }
    values
}

fn configure(
    options: &ScanOptions,
    unit: &ICScannerFunctionalUnit,
    feeder: bool,
) -> Result<(), String> {
    unsafe {
        if unit
            .supportedMeasurementUnits()
            .containsIndex(ICScannerMeasurementUnit::Inches.0)
        {
            unit.setMeasurementUnit(ICScannerMeasurementUnit::Inches);
        }
        let dpi = options.dpi as usize;
        let supported = unit.supportedResolutions();
        if !supported.containsIndex(dpi) {
            let list: Vec<String> = index_values(&supported)
                .iter()
                .map(usize::to_string)
                .collect();
            return Err(if list.is_empty() {
                format!("This scanner source does not support {dpi} DPI.")
            } else {
                format!(
                    "This scanner source does not support {dpi} DPI. Supported: {}.",
                    list.join(", ")
                )
            });
        }
        unit.setResolution(dpi);
        if unit.resolution() != dpi {
            return Err(format!("The scanner did not accept {dpi} DPI."));
        }
        // Best effort: pages are converted to the requested mode afterwards.
        unit.setPixelDataType(match options.color {
            ColorMode::Color => ICScannerPixelDataType::RGB,
            ColorMode::Gray => ICScannerPixelDataType::Gray,
        });
        if unit
            .supportedBitDepths()
            .containsIndex(ICScannerBitDepth::Depth8Bits.0)
        {
            unit.setBitDepth(ICScannerBitDepth::Depth8Bits);
        }
        // Scan the whole bed, or the feeder's document size.
        let size = if feeder {
            unit.downcast_ref::<ICScannerFunctionalUnitDocumentFeeder>()
                .map(|f| f.documentSize())
        } else {
            unit.downcast_ref::<ICScannerFunctionalUnitFlatbed>()
                .map(|_| unit.physicalSize())
        };
        if let Some(size) = size
            && size.width > 0.0
            && size.height > 0.0
        {
            unit.setScanArea(NSRect::new(NSPoint::new(0.0, 0.0), size));
        }
        if let Some(feeder_unit) = unit.downcast_ref::<ICScannerFunctionalUnitDocumentFeeder>() {
            if options.duplex && !feeder_unit.supportsDuplexScanning() {
                return Err("The selected source does not support two-sided scanning.".into());
            }
            if feeder_unit.supportsDuplexScanning() {
                feeder_unit.setDuplexScanningEnabled(options.duplex);
            }
        } else if options.duplex {
            return Err("The selected source does not support two-sided scanning.".into());
        }
    }
    Ok(())
}

/// A new folder for the scanner to write pages into: random name, mode 0700
/// (only this user can list or read the pages), deleted when dropped, even
/// if a later step fails or panics.
fn temp_folder() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    // tempfile does not restrict directory permissions by default.
    tempfile::Builder::new()
        .prefix("pagescan-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// Decode a page file the scanner reported. Only regular files directly
/// inside our temp folder are read, so a bogus URL from the driver cannot
/// make us read (or later delete) anything else.
fn decode_page(folder: &Path, path: &Path) -> Result<DynamicImage, String> {
    let unreadable = || "The scanner reported a page file that could not be read.".to_string();
    let folder = folder.canonicalize().map_err(|_| unreadable())?;
    let file = path.canonicalize().map_err(|_| unreadable())?;
    if file.parent() != Some(folder.as_path())
        || !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
    {
        return Err(unreadable());
    }
    let bytes = decode::read_file(&file).map_err(|e| e.to_string())?;
    decode::page(&bytes, None)
}

/// Pick the functional unit for the requested source.
fn wanted_unit(
    choice: &SourceChoice,
    available: &[ICScannerFunctionalUnitType],
) -> Result<ICScannerFunctionalUnitType, String> {
    let flatbed = ICScannerFunctionalUnitType::Flatbed;
    let feeder = ICScannerFunctionalUnitType::DocumentFeeder;
    let want = match choice {
        SourceChoice::Auto => {
            if available.contains(&flatbed) || available.is_empty() {
                flatbed
            } else {
                feeder
            }
        }
        SourceChoice::Flatbed => flatbed,
        SourceChoice::Feeder => feeder,
        SourceChoice::Id(id) if id.eq_ignore_ascii_case("flatbed") => flatbed,
        SourceChoice::Id(id) if id.eq_ignore_ascii_case("feeder") => feeder,
        SourceChoice::Id(_) => {
            return Err("Unknown source. On macOS use flatbed or feeder.".into());
        }
    };
    if !available.is_empty() && !available.contains(&want) {
        return Err("The scanner does not have the requested source.".into());
    }
    Ok(want)
}

// ---------------------------------------------------------------------------
// The scan: a state machine driven by the main run loop.
//
// ImageCaptureCore answers on the main thread's run loop. A scan therefore
// never waits for it: each wait the old blocking code had (browse, open the
// session, select the unit, scan, close) is a state with a deadline, and a
// poll every 50 ms (a libdispatch timer on the main queue) looks at what the
// delegate has heard and moves on. The app's own run loop runs it, so its
// windows and Stop button work with no help from this library.

type Sink = Box<dyn FnMut(&ScanHandle, ScanEvent) + Send>;

enum State {
    /// Waiting for the device browser to list the scanner.
    Browsing {
        started: Instant,
        local_done_at: Option<Instant>,
    },
    /// A session an earlier call left open is being closed.
    ClosingStale {
        deadline: Instant,
    },
    /// Waiting for the session to open. `cancelled`: the scan was stopped
    /// meanwhile, so the answer is awaited only to be able to close it.
    Opening {
        deadline: Instant,
        cancelled: bool,
    },
    /// Session open; waiting for the scanner to report ready.
    Ready {
        deadline: Instant,
    },
    Selecting {
        deadline: Instant,
        kind: ICScannerFunctionalUnitType,
    },
    Scanning,
    /// The scanner was told to stop; the scan then ends with `message`.
    Stopping {
        deadline: Instant,
        message: String,
    },
    Closing {
        deadline: Instant,
    },
    Done,
}

struct Scan {
    handle: ScanHandle,
    options: ScanOptions,
    sink: Sink,
    sink_broken: bool,
    activity: Activity,
    delegate: Retained<Delegate>,
    browser: Option<Retained<ICDeviceBrowser>>,
    scanner: Option<Retained<ICScannerDevice>>,
    unit: Option<Retained<ICScannerFunctionalUnit>>,
    folder: Option<tempfile::TempDir>,
    state: State,
    /// Why the scan failed, the first reason only.
    error: Option<String>,
    /// A reason the scan is being stopped (cancel, timeout, page limit).
    stop: Option<(String, Instant)>,
    delivered: usize,
    last_percent: i32,
    seen_files: usize,
    decode_failed: bool,
    // Released, in this order, when the scan ends.
    flag: Option<ScanFlag>,
    busy: Option<Busy>,
    slot: Option<crate::common::busy::ScanSlot>,
    finisher: Option<crate::common::handle::Finisher>,
}

impl Scan {
    /// Deliver an event. A callback that panics ends the scan, and gets no
    /// more events.
    fn emit(&mut self, event: ScanEvent) {
        if self.sink_broken {
            return;
        }
        let (sink, handle) = (&mut self.sink, &self.handle);
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(handle, event))).is_err() {
            self.sink_broken = true;
            if let Some(flag) = &self.flag {
                flag.0.store(true, Ordering::Release);
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.delegate.cancelled()
    }

    /// Record why the scan failed (the first reason wins) and start closing.
    fn fail(&mut self, message: impl Into<String>) {
        if self.error.is_none() {
            self.error = Some(message.into());
        }
        self.begin_close();
    }

    fn begin_close(&mut self) {
        let open = self
            .scanner
            .as_ref()
            .is_some_and(|s| unsafe { s.hasOpenSession() });
        if let (true, Some(scanner)) = (open, self.scanner.clone()) {
            self.delegate.events().session_closed = false;
            unsafe { scanner.requestCloseSession() };
            self.state = State::Closing {
                deadline: Instant::now() + CLOSE_TIMEOUT,
            };
        } else {
            self.finish();
        }
    }

    /// Ask the scanner to stop, then end with `message` once it says so.
    fn stop_then_fail(&mut self, message: String) {
        if let Some(scanner) = &self.scanner {
            unsafe { scanner.cancelScan() };
        }
        self.state = State::Stopping {
            deadline: Instant::now() + CANCEL_GRACE,
            message,
        };
    }

    /// One page file's worth of decoding and delivery.
    fn deliver(&mut self, file: &Path) -> Result<(), String> {
        let folder = self
            .folder
            .as_ref()
            .map(|f| f.path().to_path_buf())
            .ok_or("The scan folder is gone.")?;
        let page = decode_page(&folder, file).map(|p| output::normalize(p, self.options.color))?;
        decode::check_total_within(&[], &page, crate::MAXIMUM_SCAN_BYTES)?;
        self.delivered += 1;
        let number = self.delivered;
        self.activity.touch();
        self.emit(ScanEvent::Progress(Progress::PageDone(number)));
        self.emit(ScanEvent::Page {
            number,
            image: page,
        });
        self.activity.touch();
        Ok(())
    }

    /// Everything the scan has ended with: detach from ImageCaptureCore,
    /// deliver pages that arrived late, delete the files, and say `Done`.
    fn finish(&mut self) {
        if matches!(self.state, State::Done) {
            return;
        }
        self.state = State::Done;
        self.detach();
        // Pages that arrived after the last check, in order, even after an
        // error, unless a page already failed to decode.
        if !self.decode_failed {
            let files = self.delegate.events().pages.clone();
            for file in files.iter().take(MAXIMUM_PAGES).skip(self.delivered) {
                if let Err(e) = self.deliver(file) {
                    self.error.get_or_insert(e);
                    break;
                }
            }
        }
        if let Some(folder) = self.folder.take()
            && let Err(e) = folder.close()
        {
            crate::debug(&format!("could not delete the temporary folder: {e}"));
        }
        if self.error.is_none() && self.delivered == 0 {
            self.error = Some("The scanner returned no pages.".into());
        }
        let outcome = ScanOutcome {
            pages: vec![],
            delivered: self.delivered,
            error: self.error.take().map(|message| {
                let kind = if message == crate::NOT_FOUND {
                    crate::ErrorKind::NotFound
                } else {
                    crate::ErrorKind::Other
                };
                ScanError::new(message).with_kind(kind)
            }),
        };
        // The next scan may start from the Done handler.
        self.flag = None;
        self.busy = None;
        self.slot = None;
        self.emit(ScanEvent::Done(crate::mark_cancelled(outcome)));
        self.finisher = None;
    }

    /// Clear the unretained delegate pointers ImageCaptureCore holds.
    fn detach(&mut self) {
        unsafe {
            if let Some(scanner) = &self.scanner {
                scanner.setDelegate(None);
            }
            if let Some(browser) = &self.browser {
                // Left running for the next call; see BROWSER.
                browser.setDelegate(None);
            }
        }
    }

    /// Look at what the delegate has heard and move on. Returns true once the
    /// scan is over.
    fn advance(&mut self) -> bool {
        // Several states may follow one another in one poll.
        for _ in 0..8 {
            let before = std::mem::discriminant(&self.state);
            self.step();
            if matches!(self.state, State::Done) {
                return true;
            }
            if std::mem::discriminant(&self.state) == before {
                break;
            }
        }
        false
    }

    fn step(&mut self) {
        let now = Instant::now();
        if self.sink_broken && self.error.is_none() && !matches!(self.state, State::Done) {
            // The caller's callback panicked: end the scan.
            match self.state {
                State::Scanning => {
                    self.error = Some("The scan stopped because of an internal error.".into());
                    self.stop_then_fail("The scan stopped because of an internal error.".into());
                }
                State::Stopping { .. } | State::Closing { .. } => {}
                _ => self.fail("The scan stopped because of an internal error."),
            }
            return;
        }
        match &self.state {
            State::Browsing {
                started,
                local_done_at,
            } => {
                let (started, mut local_done_at) = (*started, *local_done_at);
                let (found, enumerated) = {
                    let events = self.delegate.events();
                    (
                        events
                            .devices
                            .iter()
                            .any(|d| device_id(d) == self.options.device),
                        events.enumerated_local,
                    )
                };
                if enumerated && local_done_at.is_none() {
                    local_done_at = Some(now);
                }
                // Some systems never send the "local devices enumerated" callback.
                let since = local_done_at.unwrap_or(started + NETWORK_GRACE);
                let finished = found
                    || self.cancelled()
                    || now >= since + NETWORK_GRACE
                    || now >= started + BROWSE_LIMIT;
                if !finished {
                    self.state = State::Browsing {
                        started,
                        local_done_at,
                    };
                    return;
                }
                if self.cancelled() {
                    return self.fail(CANCELLED_MESSAGE);
                }
                let scanner = self
                    .delegate
                    .events()
                    .devices
                    .iter()
                    .find(|d| device_id(d) == self.options.device)
                    .cloned();
                let Some(scanner) = scanner else {
                    return self.fail(crate::NOT_FOUND);
                };
                self.open(scanner);
            }
            State::ClosingStale { deadline } => {
                if self.delegate.events().session_closed || now >= *deadline {
                    self.delegate.events().session_closed = false;
                    self.request_open();
                }
            }
            State::Opening {
                deadline,
                cancelled,
            } => {
                let (deadline, was_cancelled) = (*deadline, *cancelled);
                let answer = self.delegate.events().session_opened.take();
                if let Some(answer) = answer {
                    return match answer {
                        Err(e) => self.fail(e),
                        Ok(()) if was_cancelled || self.cancelled() => self.fail(CANCELLED_MESSAGE),
                        Ok(()) => {
                            self.state = State::Ready {
                                deadline: now + SELECT_TIMEOUT,
                            };
                        }
                    };
                }
                if now >= deadline {
                    return self.fail(if was_cancelled {
                        CANCELLED_MESSAGE.to_string()
                    } else {
                        "The scanner did not respond. Check that it is on and connected."
                            .to_string()
                    });
                }
                if self.cancelled() && !was_cancelled {
                    // The request goes on after a cancel, and an answer nobody
                    // waits for leaves the session open, which makes every
                    // later request fail. Wait for it, so it can be closed.
                    self.state = State::Opening {
                        deadline: now + SESSION_TIMEOUT,
                        cancelled: true,
                    };
                }
            }
            State::Ready { deadline } => {
                let deadline = *deadline;
                let ready = {
                    let events = self.delegate.events();
                    events.ready || !events.selected.is_empty()
                };
                if self.cancelled() {
                    return self.fail(CANCELLED_MESSAGE);
                }
                if ready || now >= deadline {
                    self.choose_unit(now);
                }
            }
            State::Selecting { deadline, kind } => {
                let (deadline, kind) = (*deadline, *kind);
                let (found, failure) = {
                    let events = self.delegate.events();
                    (
                        events
                            .selected
                            .iter()
                            .any(|(k, err)| *k == kind || err.is_some()),
                        events.selected.iter().find_map(|(_, e)| e.clone()),
                    )
                };
                if let Some(error) = failure {
                    return self.fail(error);
                }
                if self.cancelled() && !found {
                    return self.fail(CANCELLED_MESSAGE);
                }
                if !found && now < deadline {
                    return;
                }
                let unit = self.scanner.as_ref().and_then(|s| selected_unit(s));
                match unit {
                    Some(unit) if found && unsafe { unit.r#type() } == kind => {
                        self.start_scanning(unit, kind);
                    }
                    _ => self.fail("The scanner did not switch to the requested source."),
                }
            }
            State::Scanning => self.step_scanning(now),
            State::Stopping { deadline, message } => {
                if self.delegate.events().completed.is_some() || now >= *deadline {
                    let message = message.clone();
                    self.fail(message);
                }
            }
            State::Closing { deadline } => {
                if self.delegate.events().session_closed || now >= *deadline {
                    self.finish();
                }
            }
            State::Done => {}
        }
    }

    /// Browser found: take the scanner, close a stale session, open one.
    fn open(&mut self, scanner: Retained<ICScannerDevice>) {
        {
            let mut events = self.delegate.events();
            events.session_opened = None;
            events.session_closed = false;
            events.closed_error = None;
            events.removed = false;
            events.ready = false;
            events.selected.clear();
            events.device_error = None;
        }
        unsafe { scanner.setDelegate(Some(ProtocolObject::from_ref(&*self.delegate))) };
        self.scanner = Some(scanner.clone());
        // The device object lives as long as the process (see BROWSER), so a
        // session an earlier call couldn't close is still open, and a new
        // request would fail.
        if unsafe { scanner.hasOpenSession() } {
            unsafe { scanner.requestCloseSession() };
            self.state = State::ClosingStale {
                deadline: Instant::now() + CLOSE_TIMEOUT,
            };
        } else {
            self.request_open();
        }
    }

    fn request_open(&mut self) {
        if let Some(scanner) = self.scanner.clone() {
            unsafe { scanner.requestOpenSession() };
        }
        self.state = State::Opening {
            deadline: Instant::now() + SESSION_TIMEOUT,
            cancelled: false,
        };
    }

    fn choose_unit(&mut self, now: Instant) {
        let Some(scanner) = self.scanner.clone() else {
            return self.fail(crate::NOT_FOUND);
        };
        let kind = match wanted_unit(&self.options.source, &available_units(&scanner)) {
            Ok(kind) => kind,
            Err(e) => return self.fail(e),
        };
        if let Some(unit) = selected_unit(&scanner)
            && unsafe { unit.r#type() } == kind
        {
            return self.start_scanning(unit, kind);
        }
        self.delegate.events().selected.clear();
        unsafe { scanner.requestSelectFunctionalUnit(kind) };
        self.state = State::Selecting {
            deadline: now + SELECT_TIMEOUT,
            kind,
        };
    }

    fn start_scanning(
        &mut self,
        unit: Retained<ICScannerFunctionalUnit>,
        kind: ICScannerFunctionalUnitType,
    ) {
        let Some(scanner) = self.scanner.clone() else {
            return self.fail(crate::NOT_FOUND);
        };
        if let Err(e) = configure(
            &self.options,
            &unit,
            kind == ICScannerFunctionalUnitType::DocumentFeeder,
        ) {
            return self.fail(e);
        }
        let folder = match temp_folder() {
            Ok(folder) => folder,
            Err(e) => return self.fail(format!("Could not create a temporary folder: {e}")),
        };
        unsafe {
            scanner.setTransferMode(ICScannerTransferMode::FileBased);
            let path = NSString::from_str(&folder.path().to_string_lossy());
            scanner.setDownloadsDirectory(&NSURL::fileURLWithPath_isDirectory(&path, true));
            scanner.setDocumentName(&NSString::from_str("page"));
            scanner.setDocumentUTI(&NSString::from_str("public.png"));
        }
        self.folder = Some(folder);
        {
            let mut events = self.delegate.events();
            events.pages.clear();
            events.completed = None;
            events.device_error = None;
        }
        self.unit = Some(unit);
        self.last_percent = -1;
        self.seen_files = 0;
        self.activity.touch();
        self.state = State::Scanning;
        unsafe { scanner.requestScan() };
    }

    /// One poll of a running scan: progress, new pages, the end, the stops.
    fn step_scanning(&mut self, now: Instant) {
        let (Some(scanner), Some(unit)) = (self.scanner.clone(), self.unit.clone()) else {
            return self.fail(crate::NOT_FOUND);
        };
        let percent = unsafe { unit.scanProgressPercentDone() }.clamp(0.0, 100.0) as i32;
        if percent != self.last_percent {
            self.last_percent = percent;
            self.emit(ScanEvent::Progress(Progress::Percent(percent)));
            // After the caller's callback, whose time isn't the scanner's.
            self.activity.touch();
        }
        let (files, completed, ended, gone) = {
            let events = self.delegate.events();
            // A scanner that closes the session mid-scan, as a network
            // scanner that drops off may, sends nothing else, so the scan
            // would otherwise wait out the whole timeout.
            let closed = events.session_closed.then(|| {
                events
                    .closed_error
                    .clone()
                    .unwrap_or_else(|| "The scanner ended the scan.".into())
            });
            (
                events.pages.clone(),
                events.completed.clone(),
                events.device_error.clone().or(closed),
                events.removed || events.session_closed,
            )
        };
        let pages = files.len();
        if pages != self.seen_files {
            self.seen_files = pages;
            self.activity.touch();
        }
        while self.delivered < pages.min(MAXIMUM_PAGES) {
            let file = files[self.delivered].clone();
            if let Err(e) = self.deliver(&file) {
                // A bad page ends the scan, but the scanner must be told to
                // stop too, or a feeder keeps pulling paper through a closed
                // session.
                self.decode_failed = true;
                self.error.get_or_insert_with(|| e.clone());
                return self.stop_then_fail(e);
            }
        }
        if let Some(completed) = completed {
            return match (self.stop.take(), completed) {
                (Some((reason, _)), _) => self.fail(reason),
                (None, Some(error)) => self.fail(error),
                (None, None) => self.begin_close(),
            };
        }
        if let Some(error) = ended {
            // A cancel or timeout already under way is why the scan ended,
            // whatever the driver says next.
            if let Some((reason, _)) = self.stop.take() {
                return self.fail(reason);
            }
            // A scanner still there is told to stop, or a feeder keeps pulling
            // paper into a folder about to go.
            if !gone {
                return self.stop_then_fail(error);
            }
            return self.fail(error);
        }
        match &self.stop {
            None => {
                let reason = if self.cancelled() {
                    Some(CANCELLED_MESSAGE)
                } else if self.activity.expired(now) {
                    Some("The scan timed out.")
                } else if pages >= MAXIMUM_PAGES {
                    Some("The scan reached the page limit.")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    unsafe { scanner.cancelScan() };
                    self.stop = Some((reason.to_string(), now));
                }
            }
            Some((reason, since)) if since.elapsed() > CANCEL_GRACE => {
                let reason = reason.clone();
                self.stop = None;
                self.fail(reason);
            }
            Some(_) => {}
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        // However the scan is dropped (a panic in the poll, say), the
        // delegate must not stay known to ImageCaptureCore.
        self.detach();
    }
}

unsafe extern "C" {
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
        work: extern "C" fn(*mut std::ffi::c_void),
    );
}

/// How often the main run loop looks at a running scan.
const POLL: Duration = Duration::from_millis(50);

type Shared = std::rc::Rc<RefCell<Scan>>;

fn schedule_poll(scan: Shared) {
    let context = Box::into_raw(Box::new(scan)).cast::<std::ffi::c_void>();
    let delta = i64::try_from(POLL.as_nanos()).unwrap_or(50_000_000);
    // SAFETY: the main queue lives for the whole process; the context is
    // freed by `poll`, which libdispatch calls exactly once.
    unsafe {
        dispatch_after_f(
            dispatch_time(0, delta),
            &raw const _dispatch_main_q,
            context,
            poll,
        )
    };
}

extern "C" fn poll(context: *mut std::ffi::c_void) {
    // SAFETY: the `Box<Shared>` leaked by `schedule_poll`.
    let scan = *unsafe { Box::from_raw(context.cast::<Shared>()) };
    // A panic must not unwind out of this C callback, which would abort the
    // process. The scan is then dropped: its delegate is detached, and its
    // handle is marked done.
    let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Already borrowed means a callback re-entered the run loop (it
        // must not); try again at the next poll.
        match scan.try_borrow_mut() {
            Ok(mut scan) => scan.advance(),
            Err(_) => false,
        }
    }))
    .unwrap_or(true);
    if !finished {
        schedule_poll(scan);
    }
}

/// Begin a scan on the main thread, from any thread. The events are
/// delivered from the main run loop.
/// How long the main thread has to begin a scan that was started: a program
/// that is not running its main run loop never will.
const SCAN_START_WITHIN: Duration = Duration::from_secs(20);

/// What the posted job needs; taken by whoever gets there first, the main
/// thread's job or the watchdog that gives up on it.
struct Pending {
    options: ScanOptions,
    sink: Sink,
    slot: crate::common::busy::ScanSlot,
    finisher: crate::common::handle::Finisher,
    flag: Arc<AtomicBool>,
}

pub(crate) fn start(
    options: ScanOptions,
    sink: Sink,
    slot: crate::common::busy::ScanSlot,
) -> ScanHandle {
    let (handle, finisher) = ScanHandle::new();
    let pending = Arc::new(Mutex::new(Some(Pending {
        flag: handle.flag(),
        options,
        sink,
        slot,
        finisher,
    })));
    let for_main = (pending.clone(), handle.clone());
    post_to_main_thread(Box::new(move || {
        let (pending, handle) = for_main;
        // Already given up on: the watchdog ended the scan.
        let Some(pending) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        begin(mtm, handle, pending);
    }));
    // If the main thread never runs the job (no run loop, or one that is
    // blocked), end the scan with an error rather than leave it, and a caller
    // waiting for it, hanging for good.
    let watched = handle.clone();
    let _ = std::thread::Builder::new()
        .name("pagescan-start-watch".into())
        .spawn(move || {
            let until = Instant::now() + SCAN_START_WITHIN;
            while Instant::now() < until {
                if pending.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let Some(mut pending) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                return;
            };
            let outcome = ScanOutcome {
                error: Some(ScanError::new(
                    "The scan could not start because the program's main run loop is not running. On macOS scanning is driven by the main thread's run loop: keep it running (an AppKit app does), or use the blocking scan() on the main thread.",
                )),
                ..ScanOutcome::default()
            };
            // The next scan may start from the Done handler.
            drop(pending.slot);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (pending.sink)(&watched, ScanEvent::Done(outcome))
            }));
            drop(pending.finisher);
        });
    handle
}

/// On the main thread: set the scan up and hand it to the run loop's poll.
fn begin(mtm: MainThreadMarker, handle: ScanHandle, pending: Pending) {
    let Pending {
        options,
        sink,
        slot,
        finisher,
        flag,
    } = pending;
    let activity = Activity::new(options.timeout);
    // For the blocking scan(), which touches the clock when the caller's
    // handler returns.
    handle.set_activity(activity.clone());
    let delegate = Delegate::new(mtm);
    let mut scan = Scan {
        handle,
        options,
        sink,
        sink_broken: false,
        activity,
        delegate,
        browser: None,
        scanner: None,
        unit: None,
        folder: None,
        state: State::Done,
        error: None,
        stop: None,
        delivered: 0,
        last_percent: -1,
        seen_files: 0,
        decode_failed: false,
        flag: None,
        busy: None,
        slot: Some(slot),
        finisher: Some(finisher),
    };
    // Refused while a scanner search runs: they share ImageCaptureCore.
    match Busy::start() {
        Ok(busy) => scan.busy = Some(busy),
        Err(e) => {
            scan.error = Some(e.message);
            scan.state = State::Browsing {
                started: Instant::now(),
                local_done_at: None,
            };
            scan.finish();
            return;
        }
    }
    scan.flag = Some(ScanFlag::adopt(flag));
    scan.delegate.events().cancel = scan.flag.as_ref().map(|f| f.0.clone());
    scan.browser = Some(browse_start(&scan.delegate));
    scan.state = State::Browsing {
        started: Instant::now(),
        local_done_at: None,
    };
    let shared: Shared = std::rc::Rc::new(RefCell::new(scan));
    // A first look now, so a refusal or a cancel does not wait a poll.
    let finished = shared.borrow_mut().advance();
    if !finished {
        schedule_poll(shared);
    }
}

pub(crate) fn on_main_thread() -> bool {
    MainThreadMarker::new().is_some()
}

/// Run the main run loop until `done` says so. For a caller on the main
/// thread that must wait ([`ScanHandle::wait`], the blocking [`scan`]).
pub(crate) fn pump_until(mut done: impl FnMut() -> bool) {
    while !done() {
        run_briefly();
    }
}

/// The blocking scan: [`start`], with the events handed to the caller's
/// closures on the calling thread while it runs the main run loop. Must be
/// called from the main thread (a program with a run loop of its own uses
/// `start_scan` instead, from any thread).
pub fn scan(
    options: &ScanOptions,
    mut progress: impl FnMut(Progress),
    on_page: Option<OnPage<'_>>,
) -> ScanOutcome {
    let fail = |message: String| ScanOutcome {
        pages: vec![],
        delivered: 0,
        error: Some(ScanError::new(message)),
    };
    if let Err(e) = main_thread() {
        return fail(e.message);
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = match crate::start_scan(options, move |_, event| {
        let _ = sender.send(event);
    }) {
        Ok(handle) => handle,
        Err(e) => return fail(e.message),
    };
    // While the caller waits, an app that asked for it keeps its own events
    // flowing (it has no run loop of its own to do so: this call is in it).
    let _app_events = AppEvents::start(options.app_events);
    let mut pages = Pages::new(on_page);
    let mut too_big = None;
    let mut ended = None;
    while ended.is_none() {
        while let Ok(event) = receiver.try_recv() {
            match event {
                ScanEvent::Progress(event) => {
                    progress(event);
                    // The caller's time is not the scanner's: restart the
                    // inactivity clock once their handler has returned.
                    handle.touch_activity();
                }
                ScanEvent::Page { image, .. } if too_big.is_none() => {
                    if let Err(e) = pages.accept(image, |_| {}) {
                        too_big = Some(e);
                        handle.cancel();
                    }
                    handle.touch_activity();
                }
                ScanEvent::Done(outcome) => ended = Some(outcome),
                _ => {}
            }
        }
        if ended.is_none() {
            run_briefly();
        }
    }
    let mut outcome = ended.unwrap_or_default();
    if let Some(message) = too_big {
        outcome.error = Some(ScanError::new(message));
    }
    outcome.delivered = pages.delivered();
    outcome.pages = pages.into_kept();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests of the flag share the process-wide current flag.
    static FLAG_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn dispatching_app_events_does_not_make_a_program_an_app() {
        dispatch_app_events();
        assert!(
            running_app().is_none(),
            "the test program has no NSApplication, and none was made"
        );
    }

    #[test]
    fn a_panicking_listing_on_the_main_thread_is_an_error_not_an_abort() {
        // Runs the job as libdispatch would, through the same C callback.
        let post = |job: main_hop::Job| {
            let context = Box::into_raw(Box::new(job)).cast::<std::ffi::c_void>();
            run_posted_job(context);
        };
        let result: Result<(), ScanError> =
            main_hop::run_via(post, Duration::from_secs(1), || panic!("listing bug"));
        assert!(result.is_err());
    }

    #[test]
    fn cancel_reaches_only_the_current_scan() {
        let _serial = FLAG_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let old = ScanFlag::begin();
        let new = ScanFlag::begin();
        assert!(!new.0.load(Ordering::Acquire));
        cancel();
        assert!(new.0.load(Ordering::Acquire));
        assert!(!old.0.load(Ordering::Acquire));
    }

    #[test]
    fn a_stale_cancel_does_not_reach_the_next_scan() {
        let _serial = FLAG_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        {
            let first = ScanFlag::begin();
            cancel();
            assert!(first.0.load(Ordering::Acquire));
        }
        // With no scan running, cancel does nothing at all.
        cancel();
        let second = ScanFlag::begin();
        assert!(!second.0.load(Ordering::Acquire));
    }

    #[test]
    fn finishing_an_old_scan_does_not_unregister_a_newer_one() {
        let _serial = FLAG_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let old = ScanFlag::begin();
        let new = ScanFlag::begin();
        drop(old);
        cancel();
        assert!(new.0.load(Ordering::Acquire));
    }

    #[test]
    fn a_search_has_no_cancel_flag() {
        // Searches never call `ScanFlag::begin`, so `Events` starts without
        // a flag and `pump_unless_cancelled` has nothing to check.
        assert!(Events::default().cancel.is_none());
    }

    #[test]
    fn source_choice_maps_to_functional_units() {
        let flatbed = ICScannerFunctionalUnitType::Flatbed;
        let feeder = ICScannerFunctionalUnitType::DocumentFeeder;
        assert_eq!(
            wanted_unit(&SourceChoice::Auto, &[feeder, flatbed]),
            Ok(flatbed)
        );
        assert_eq!(wanted_unit(&SourceChoice::Auto, &[feeder]), Ok(feeder));
        assert_eq!(
            wanted_unit(&SourceChoice::Id("Feeder".into()), &[flatbed, feeder]),
            Ok(feeder)
        );
        assert!(wanted_unit(&SourceChoice::Feeder, &[flatbed]).is_err());
        assert!(wanted_unit(&SourceChoice::Id("0000\\Root".into()), &[flatbed]).is_err());
    }

    #[test]
    fn temp_folder_is_private_and_pages_must_be_inside_it() {
        use std::os::unix::fs::PermissionsExt;
        let folder = temp_folder().unwrap();
        let mode = std::fs::metadata(folder.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::new_rgb8(3, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let inside = folder.path().join("page.png");
        std::fs::write(&inside, png.get_ref()).unwrap();
        assert_eq!(decode_page(folder.path(), &inside).unwrap().width(), 3);
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("page.png");
        std::fs::write(&outside, png.get_ref()).unwrap();
        assert!(decode_page(folder.path(), &outside).is_err());
        let link = folder.path().join("link.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(decode_page(folder.path(), &link).is_err());
        let path = folder.path().to_path_buf();
        folder.close().unwrap();
        assert!(!path.exists());
    }
}
