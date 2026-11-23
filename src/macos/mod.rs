//! macOS backend: ImageCaptureCore (`ICDeviceBrowser` + `ICScannerDevice`).
//!
//! NOT YET TESTED ON SCANNER HARDWARE. It type-checks for both Apple targets,
//! but nobody has run it against a real scanner.
//!
//! ImageCaptureCore is asynchronous and delivers delegate callbacks on the
//! main thread, with no way to ask for another thread or queue, so every
//! public function here must run on the main thread. It pumps the main run
//! loop until the callback it is waiting for arrives, or until a timeout.
//! Running the run loop does not dispatch an application's window events,
//! so a GUI app scanning from its main thread would not respond (its Stop
//! button could not be pressed) until the scan ended. With
//! [`crate::ScanOptions::app_events`], pending AppKit events are dispatched
//! too while waiting, so the app stays responsive and can call
//! [`crate::cancel`].
//!
//! Flow: browse for scanners (USB, shared, Bonjour/eSCL network), open a
//! session, select the functional unit (flatbed or feeder), configure it,
//! scan to PNG files in a private temp folder, decode them, then close the
//! session and delete the folder.
use crate::{
    ColorMode, Device, MAXIMUM_PAGES, Progress, ScanError, ScanOptions, ScanOutcome, Source,
    SourceChoice, SourceKind,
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
    cell::{Cell, RefCell},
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
    fn begin() -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(flag.clone());
        Self(flag)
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

const CANCELLED_MESSAGE: &str = "The scan was cancelled.";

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
        .ok_or_else(|| ScanError::new("On macOS, scanning must be started from the main thread. (Listing scanners works from any thread.)"))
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
    let existing = BROWSER.with_borrow(Clone::clone);
    let browser = if let Some(browser) = existing {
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
    };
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

/// Ask the scanner to stop and give it [`CANCEL_GRACE`] to say it has.
fn stop_scanner(delegate: &Delegate, scanner: &ICScannerDevice) {
    unsafe { scanner.cancelScan() };
    delegate.pump(CANCEL_GRACE, |e| e.completed.is_some());
}

/// Scan into `folder`, reporting progress. Returns once the scanner reports
/// completion, or with an error.
fn run_scan(
    delegate: &Delegate,
    scanner: &ICScannerDevice,
    options: &ScanOptions,
    folder: &Path,
    activity: &Activity,
    progress: &mut impl FnMut(Progress),
    mut page_ready: impl FnMut(&Path, &mut dyn FnMut(usize)) -> Result<(), String>,
) -> Result<(), String> {
    let kind = wanted_unit(&options.source, &available_units(scanner))?;
    let unit = select_unit(delegate, scanner, kind)?;
    configure(
        options,
        &unit,
        kind == ICScannerFunctionalUnitType::DocumentFeeder,
    )?;
    unsafe {
        scanner.setTransferMode(ICScannerTransferMode::FileBased);
        let path = NSString::from_str(&folder.to_string_lossy());
        scanner.setDownloadsDirectory(&NSURL::fileURLWithPath_isDirectory(&path, true));
        scanner.setDocumentName(&NSString::from_str("page"));
        scanner.setDocumentUTI(&NSString::from_str("public.png"));
    }
    {
        let mut events = delegate.events();
        events.pages.clear();
        events.completed = None;
        events.device_error = None;
    }
    unsafe { scanner.requestScan() };
    let mut last_percent = -1;
    let mut reported_pages = 0;
    let mut seen_files = 0;
    let mut stop: Option<(String, Instant)> = None;
    loop {
        run_briefly();
        let percent = unsafe { unit.scanProgressPercentDone() }.clamp(0.0, 100.0) as i32;
        if percent != last_percent {
            last_percent = percent;
            progress(Progress::Percent(percent));
            // After the caller's callback, whose time isn't the scanner's.
            activity.touch();
        }
        let (files, completed, ended, gone) = {
            let events = delegate.events();
            // A scanner that closes the session mid-scan, as a network scanner that drops off may, sends nothing
            // else, so the scan would otherwise wait out the whole timeout.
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
        if pages != seen_files {
            seen_files = pages;
            activity.touch();
        }
        while reported_pages < pages.min(MAXIMUM_PAGES) {
            if let Err(e) = page_ready(&files[reported_pages], &mut |n| {
                progress(Progress::PageDone(n))
            }) {
                // A bad page ends the scan, but the scanner must be told to
                // stop too, or a feeder keeps pulling paper through a closed
                // session.
                stop_scanner(delegate, scanner);
                return Err(e);
            }
            reported_pages += 1;
        }
        if let Some(completed) = completed {
            return match (stop, completed) {
                (Some((reason, _)), _) => Err(reason),
                (None, Some(error)) => Err(error),
                (None, None) => Ok(()),
            };
        }
        if let Some(error) = ended {
            // A cancel or timeout already under way is why the scan ended, whatever the driver says next.
            if let Some((reason, _)) = stop {
                return Err(reason);
            }
            // A scanner still there is told to stop, or a feeder keeps pulling paper into a folder about to go.
            if !gone {
                stop_scanner(delegate, scanner);
            }
            return Err(error);
        }
        match &stop {
            None => {
                let reason = if delegate.cancelled() {
                    Some(CANCELLED_MESSAGE)
                } else if activity.expired(Instant::now()) {
                    Some("The scan timed out.")
                } else if pages >= MAXIMUM_PAGES {
                    Some("The scan reached the page limit.")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    unsafe { scanner.cancelScan() };
                    stop = Some((reason.to_string(), Instant::now()));
                }
            }
            Some((reason, since)) if since.elapsed() > CANCEL_GRACE => {
                return Err(reason.clone());
            }
            Some(_) => {}
        }
    }
}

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
    let mtm = match main_thread() {
        Ok(mtm) => mtm,
        Err(e) => return fail(e.message),
    };
    let _busy = match Busy::start() {
        Ok(busy) => busy,
        Err(e) => return fail(e.message),
    };
    // A fresh flag for this scan, so an earlier cancel cannot reach it.
    let flag = ScanFlag::begin();
    let _app_events = AppEvents::start(options.app_events);
    let activity = Activity::new(options.timeout);
    let delegate = Delegate::new(mtm);
    delegate.events().cancel = Some(flag.0.clone());
    let browser = browse(&delegate, Some(&options.device));
    let scanner = delegate
        .events()
        .devices
        .iter()
        .find(|d| device_id(d) == options.device)
        .cloned();
    let detach = Detach {
        browser: &browser,
        scanners: scanner.as_slice(),
    };
    if delegate.cancelled() {
        return fail(CANCELLED_MESSAGE.into());
    }
    let Some(scanner) = scanner.as_ref() else {
        return fail(crate::NOT_FOUND.into());
    };
    let folder = match temp_folder() {
        Ok(folder) => folder,
        Err(e) => return fail(format!("Could not create a temporary folder: {e}")),
    };
    // Each page is decoded as soon as its file arrives, so `on_page` sees it
    // while a feeder is still running.
    let mut pages = Pages::new(on_page).with_activity(activity.clone());
    let decode_failed = Cell::new(false);
    let decode_into =
        |file: &Path, pages: &mut Pages<'_>, done: &mut dyn FnMut(usize)| -> Result<(), String> {
            decode_page(folder.path(), file)
                .map(|page| output::normalize(page, options.color))
                .and_then(|page| pages.accept(page, done))
                .inspect_err(|_| decode_failed.set(true))
        };
    let result = open_session(&delegate, scanner).and_then(|()| {
        run_scan(
            &delegate,
            scanner,
            options,
            folder.path(),
            &activity,
            &mut progress,
            |file, done| decode_into(file, &mut pages, done),
        )
    });
    close_session(&delegate, scanner);
    drop(detach);
    // Decode any page that arrived after the last check, in order, even after
    // an error, unless a page already failed to decode.
    let files = delegate.events().pages.clone();
    let mut error = result.err();
    if !decode_failed.get() {
        let decoded = pages.count();
        for file in files.iter().take(MAXIMUM_PAGES).skip(decoded) {
            if let Err(e) = decode_into(file, &mut pages, &mut |n| progress(Progress::PageDone(n)))
            {
                error.get_or_insert(e);
                break;
            }
        }
    }
    // Delete the scanned files now rather than at the end of the function.
    if let Err(e) = folder.close() {
        crate::debug(&format!("could not delete the temporary folder: {e}"));
    }
    if error.is_none() && pages.count() == 0 {
        error = Some("The scanner returned no pages.".into());
    }
    let delivered = pages.delivered();
    ScanOutcome {
        pages: pages.into_kept(),
        delivered,
        error: error.map(ScanError::new),
    }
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
