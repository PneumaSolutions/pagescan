//! Linux backend: SANE, loaded at run time (see `ffi.rs` for the safety
//! rules). Works with any SANE backend, including sane-airscan for network
//! (eSCL/WSD) scanners and the `test` backend used in CI.
//!
//! SANE is not reentrant, so every operation holds [`OPERATION`] while it
//! uses SANE, which is started once and never stopped (see [`Session`]).
//! Listing runs on a thread of its own (see [`devices`]). A scan
//! runs on a thread of its own, which hands pages to the calling thread one
//! at a time (it waits while the caller is still busy with the last one), so
//! a backend blocked in `sane_start` or `sane_read` cannot hold the caller
//! past the timeout or a cancel (see `common::worker`).
mod ffi;
mod frame;
mod sources;

use crate::{
    ColorMode, Device, MAXIMUM_PAGES, Progress, ScanError, ScanOptions, ScanOutcome, Source,
    SourceKind,
    common::{
        activity::Activity,
        delivery::{OnPage, Pages},
        listing::{NO_RESPONSE, SOURCE_TIMEOUT},
        worker::{self, Action, Link, Watchdog},
    },
    output, resolution,
};
use ffi::{Api, SANE_Handle, SANE_Int, SANE_Option_Descriptor, SANE_Parameters, SANE_Word};
use image::DynamicImage;
use std::{
    ffi::{CString, c_void},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

static OPERATION: Mutex<()> = Mutex::new(());
/// The running scan's own stop flag, so [`cancel`] reaches that scan however early it comes, even before it holds
/// the SANE lock, and never the scan after it.
static CURRENT: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
/// The open device of the running scan, so a scan that does not stop by
/// itself can be nudged from the calling thread. Held while calling
/// `sane_cancel` and while closing, so it is never used after `sane_close`.
static ACTIVE: Mutex<Option<usize>> = Mutex::new(None);

/// Most options and list entries read from one device.
const MAXIMUM_OPTIONS: SANE_Int = 1000;
const MAXIMUM_LIST: usize = 256;
const MAXIMUM_DEVICES: usize = 256;
/// How long an operation waits for an earlier one to leave SANE, which may
/// be stuck in a backend that stopped responding.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Only sets a flag: the scan thread sees it between reads (every 256 KB at
/// most) and calls `sane_cancel` itself, since many backends are not written
/// for calls from another thread. A scan that has not stopped a few seconds
/// later is nudged with `sane_cancel` from the calling thread
/// ([`cancel_from_outside`]).
pub fn cancel() {
    if let Some(flag) = &*CURRENT.lock().unwrap_or_else(|e| e.into_inner()) {
        flag.store(true, Ordering::Release);
    }
}

/// A fresh stop flag made the current one for the length of a scan.
struct ScanFlag(Arc<AtomicBool>);

impl ScanFlag {
    /// Make `flag`, the scan's own, the one [`cancel`] reaches.
    #[cfg(test)]
    fn begin() -> Self {
        Self::adopt(Arc::new(AtomicBool::new(false)))
    }

    fn adopt(flag: Arc<AtomicBool>) -> Self {
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(flag.clone());
        Self(flag)
    }
}

impl Drop for ScanFlag {
    fn drop(&mut self) {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if current
            .as_ref()
            .is_some_and(|flag| Arc::ptr_eq(flag, &self.0))
        {
            *current = None;
        }
    }
}

/// `sane_cancel` on the running scan's device, from a thread other than the
/// scan's: the fallback for a backend blocked in `sane_read`.
fn cancel_from_outside() {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(handle), Ok(api)) = (*active, ffi::api()) {
        crate::debug("the scan did not stop; calling sane_cancel from outside it");
        // SAFETY: the handle is open (ACTIVE is cleared before sane_close,
        // under this lock), and sane_cancel may be called asynchronously.
        unsafe { (api.cancel)(handle as SANE_Handle) };
    }
}

/// Take the SANE lock, waiting at most [`LOCK_WAIT`] for an earlier
/// operation, which may be stuck in a backend that stopped responding.
fn lock_operation() -> Result<std::sync::MutexGuard<'static, ()>, ScanError> {
    lock_within(&OPERATION, LOCK_WAIT)
}

fn lock_within(
    lock: &'static Mutex<()>,
    wait: Duration,
) -> Result<std::sync::MutexGuard<'static, ()>, ScanError> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(TryLockError::WouldBlock) if started.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(ScanError::new(
                    "An earlier scan or scanner search is still waiting for the scanner driver. Try again in a moment; if this keeps happening, restart the program.",
                ));
            }
        }
    }
}

/// Whether `sane_init` has succeeded. Read and written only while holding
/// [`OPERATION`].
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// One operation's hold on SANE: the operation lock, with SANE started.
///
/// SANE is started once, by the first operation, and never stopped: there is
/// no `sane_exit`. It unloads the backends libsane loaded, and with them
/// libraries they brought in, such as curl, Kerberos and NSS. Some of those
/// leave cleanup behind on the thread that used them, which runs when that
/// thread ends, after their code is gone, so listing scanners crashed with a
/// segmentation fault on most desktops (issue #18). Keeping the backends
/// loaded instead is no answer: a backend started again without being loaded
/// again finds its old state and can crash in `sane_init`. Front ends such as
/// GNOME's Document Scanner likewise start SANE once and list again with
/// `sane_get_devices`, which most backends answer by looking again.
struct Session<'a> {
    api: &'a Api,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl<'a> Session<'a> {
    fn start(api: &'a Api) -> Result<Self, ScanError> {
        let guard = lock_operation()?;
        if !INITIALIZED.load(Ordering::Acquire) {
            let mut version: SANE_Int = 0;
            // SAFETY: no authorization callback; SANE stores nothing of ours.
            let status = unsafe { (api.init)(&mut version, None) };
            if status != ffi::STATUS_GOOD {
                return Err(ScanError::new(format!(
                    "SANE could not start: {}",
                    ffi::explain(status)
                )));
            }
            crate::debug(&format!("SANE version code {version:#x}"));
            INITIALIZED.store(true, Ordering::Release);
        }
        Ok(Self { api, _guard: guard })
    }
}

/// An open device; closed on drop.
struct Handle<'a> {
    api: &'a Api,
    raw: SANE_Handle,
}

impl<'a> Handle<'a> {
    fn open(session: &'a Session<'_>, name: &str) -> Result<Self, ScanError> {
        let api = session.api;
        let name = CString::new(name).map_err(|_| ScanError::new("Invalid device ID."))?;
        let mut raw: SANE_Handle = std::ptr::null_mut();
        // SAFETY: `name` is a valid C string and `raw` a valid out pointer.
        let status = unsafe { (api.open)(name.as_ptr(), &mut raw) };
        if status != ffi::STATUS_GOOD || raw.is_null() {
            return Err(if status == ffi::STATUS_INVAL {
                ScanError::new(crate::NOT_FOUND).with_kind(crate::ErrorKind::NotFound)
            } else {
                ScanError::new(ffi::explain(status))
            });
        }
        Ok(Self { api, raw })
    }

    fn descriptor(&self, index: SANE_Int) -> Option<&SANE_Option_Descriptor> {
        // SAFETY: the returned descriptor stays valid until the handle is
        // closed or options are reloaded; callers copy what they need out
        // before setting another option.
        unsafe { (self.api.get_option_descriptor)(self.raw, index).as_ref() }
    }

    fn option_count(&self) -> SANE_Int {
        let mut count: SANE_Word = 0;
        // SAFETY: option 0 is always the SANE_Int option count.
        let status = unsafe {
            (self.api.control_option)(
                self.raw,
                0,
                ffi::ACTION_GET_VALUE,
                (&raw mut count).cast::<c_void>(),
                std::ptr::null_mut(),
            )
        };
        if status == ffi::STATUS_GOOD {
            count.clamp(0, MAXIMUM_OPTIONS)
        } else {
            0
        }
    }

    /// Find an active option by its well-known name.
    fn find(&self, name: &str) -> Option<(SANE_Int, OptionInfo)> {
        (1..self.option_count()).find_map(|index| {
            let d = self.descriptor(index)?;
            // SAFETY: descriptor strings are valid C strings while `d` is.
            if unsafe { ffi::is_named(d.name, name) } && d.cap & ffi::CAP_INACTIVE == 0 {
                Some((index, OptionInfo::read(d)))
            } else {
                None
            }
        })
    }

    fn set_string(&self, name: &str, value: &str) -> Result<(), ScanError> {
        let Some((index, info)) = self.find(name) else {
            return Err(ScanError::new(format!(
                "The scanner has no \"{name}\" setting."
            )));
        };
        let size = usize::try_from(info.size)
            .unwrap_or(0)
            .clamp(value.len() + 1, 65536);
        let mut buffer = vec![0u8; size];
        buffer[..value.len()].copy_from_slice(value.as_bytes());
        self.control(index, buffer.as_mut_ptr().cast(), &info)
    }

    fn set_word(&self, name: &str, value: SANE_Word) -> Result<(), ScanError> {
        let Some((index, info)) = self.find(name) else {
            return Err(ScanError::new(format!(
                "The scanner has no \"{name}\" setting."
            )));
        };
        let Some(words) = info.word_count() else {
            return Err(ScanError::new(format!(
                "The scanner's \"{name}\" setting is not a number."
            )));
        };
        // Multi-word options take a whole array; every word is set to `value`.
        let mut buffer = vec![value; words];
        self.control(index, buffer.as_mut_ptr().cast(), &info)
    }

    fn get_word(&self, name: &str) -> Option<SANE_Word> {
        let (index, info) = self.find(name)?;
        let words = info.word_count()?;
        let mut buffer = vec![0 as SANE_Word; words];
        // SAFETY: the buffer is `size` bytes, as the descriptor asks.
        let status = unsafe {
            (self.api.control_option)(
                self.raw,
                index,
                ffi::ACTION_GET_VALUE,
                buffer.as_mut_ptr().cast(),
                std::ptr::null_mut(),
            )
        };
        (status == ffi::STATUS_GOOD).then(|| buffer[0])
    }

    fn control(
        &self,
        index: SANE_Int,
        value: *mut c_void,
        info: &OptionInfo,
    ) -> Result<(), ScanError> {
        if info.cap & ffi::CAP_SOFT_SELECT == 0 {
            return Err(ScanError::new(
                "The scanner does not allow this setting to be changed.",
            ));
        }
        let mut flags: SANE_Int = 0;
        // SAFETY: `value` points to a buffer of at least the descriptor's
        // `size` bytes, of the option's type.
        let status = unsafe {
            (self.api.control_option)(self.raw, index, ffi::ACTION_SET_VALUE, value, &mut flags)
        };
        if status == ffi::STATUS_GOOD {
            Ok(())
        } else {
            Err(ScanError::new(ffi::explain(status)))
        }
    }

    fn parameters(&self) -> Result<SANE_Parameters, ScanError> {
        let mut p = SANE_Parameters::default();
        // SAFETY: `p` is a valid out pointer.
        let status = unsafe { (self.api.get_parameters)(self.raw, &mut p) };
        if status == ffi::STATUS_GOOD {
            Ok(p)
        } else {
            Err(ScanError::new(ffi::explain(status)))
        }
    }
}

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if *active == Some(self.raw as usize) {
            *active = None;
        }
        // SAFETY: the handle is open and no longer reachable from `cancel`.
        unsafe {
            (self.api.cancel)(self.raw);
            (self.api.close)(self.raw);
        }
    }
}

/// What is needed from an option descriptor, copied out of SANE's memory.
#[derive(Clone, Debug, Default)]
struct OptionInfo {
    kind: i32,
    size: SANE_Int,
    cap: SANE_Int,
    strings: Vec<String>,
    words: Vec<SANE_Word>,
    range: Option<(SANE_Word, SANE_Word, SANE_Word)>,
}

impl OptionInfo {
    fn read(d: &SANE_Option_Descriptor) -> Self {
        let mut info = Self {
            kind: d.kind,
            size: d.size,
            cap: d.cap,
            ..Self::default()
        };
        // SAFETY: the union member read is the one `constraint_type` names,
        // and its pointer is valid while the descriptor is.
        unsafe {
            match d.constraint_type {
                ffi::CONSTRAINT_STRING_LIST => {
                    info.strings = ffi::text_list(d.constraint.string_list, MAXIMUM_LIST);
                }
                ffi::CONSTRAINT_WORD_LIST => {
                    info.words = ffi::word_list(d.constraint.word_list, MAXIMUM_LIST);
                }
                ffi::CONSTRAINT_RANGE => {
                    if let Some(r) = d.constraint.range.as_ref() {
                        info.range = Some((r.min, r.max, r.quant));
                    }
                }
                _ => {}
            }
        }
        info
    }

    /// Words in a numeric option's value, or `None` for an option that is
    /// not a number or claims a size the buffer cannot hold, so a value is
    /// never read or written past the buffer.
    fn word_count(&self) -> Option<usize> {
        const WORD: usize = std::mem::size_of::<SANE_Word>();
        let size = usize::try_from(self.size).ok()?;
        (matches!(self.kind, ffi::TYPE_INT | ffi::TYPE_FIXED)
            && size >= WORD
            && size % WORD == 0
            && size / WORD <= 1024)
            .then_some(size / WORD)
    }

    /// Resolution choices as whole DPI.
    fn dpi_choices(&self) -> (bool, Vec<i32>) {
        let unfix = |w: SANE_Word| {
            if self.kind == ffi::TYPE_FIXED {
                (f64::from(w) / ffi::FIXED_SCALE).round() as i32
            } else {
                w
            }
        };
        if let Some((min, max, quant)) = self.range {
            let step = if quant <= 0 { 1 } else { unfix(quant).max(1) };
            (true, vec![unfix(min), 0, unfix(max), step])
        } else {
            let values: Vec<i32> = self.words.iter().map(|w| unfix(*w)).collect();
            let mut list = vec![values.len() as i32, 0];
            list.extend(values);
            (false, list)
        }
    }

    fn encode(&self, value: f64) -> SANE_Word {
        if self.kind == ffi::TYPE_FIXED {
            (value * ffi::FIXED_SCALE).round() as SANE_Word
        } else {
            value.round() as SANE_Word
        }
    }
}

/// The source names a device offers, from its "source" option.
fn source_names(handle: &Handle) -> Vec<String> {
    handle
        .find("source")
        .filter(|(_, info)| info.kind == ffi::TYPE_STRING)
        .map(|(_, info)| info.strings)
        .unwrap_or_default()
}

/// The value of an "adf-mode" option that makes the feeder scan both sides. Epson's backends (epson2, epsonds) offer
/// duplex this way, with one feeder source, rather than as a source of its own. Not tried on such a scanner yet.
fn duplex_mode(handle: &Handle) -> Option<String> {
    handle
        .find("adf-mode")
        .filter(|(_, info)| info.kind == ffi::TYPE_STRING)
        .and_then(|(_, info)| {
            info.strings
                .into_iter()
                .find(|value| value.eq_ignore_ascii_case("duplex"))
        })
}

fn device_sources(session: &Session, name: &str) -> Result<Vec<Source>, ScanError> {
    let handle = Handle::open(session, name)?;
    let mut sources = sources::sources(&source_names(&handle));
    if duplex_mode(&handle).is_some() {
        for source in sources.iter_mut().filter(|s| s.kind == SourceKind::Feeder) {
            source.duplex = true;
        }
    }
    Ok(sources)
}

/// What the listing thread tells the caller.
enum Listed {
    Found(Vec<(String, String)>),
    Sources(Result<Vec<Source>, ScanError>),
    Failed(ScanError),
}

/// How long a listing waits for SANE's own list of devices, which includes waiting for an earlier operation to
/// leave SANE; as on Windows.
const DEVICE_LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// SANE can do one thing at a time, so scanners are asked one after another, on a thread the caller can give up on:
/// a driver that doesn't answer within [`SOURCE_TIMEOUT`] is listed with an error, and so are the scanners after
/// it, which SANE can no longer be asked about.
pub fn devices() -> Result<Vec<Device>, ScanError> {
    ffi::api()?;
    let (sender, receiver) = mpsc::channel();
    let link = Link::default();
    let guard = link.worker_guard();
    let spawned = std::thread::Builder::new()
        .name("pagescan-sane-list".into())
        .spawn(move || {
            let _guard = guard;
            if let Err(e) = list_thread(&sender) {
                let _ = sender.send(Listed::Failed(e));
            }
        });
    if let Err(e) = spawned {
        return Err(ScanError::new(format!(
            "Could not start the scanner search: {e}"
        )));
    }
    let found = match receiver.recv_timeout(DEVICE_LIST_TIMEOUT) {
        Ok(Listed::Found(found)) => found,
        Ok(Listed::Failed(e)) => return Err(e),
        Ok(Listed::Sources(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(ScanError::new("The scanner search stopped unexpectedly."));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            link.abandon();
            return Err(ScanError::new(NO_RESPONSE));
        }
    };
    let mut stuck = false;
    let mut devices = Vec::with_capacity(found.len());
    for (id, name) in found {
        let sources = if stuck {
            Err(ScanError::new(NO_RESPONSE))
        } else {
            match receiver.recv_timeout(SOURCE_TIMEOUT) {
                Ok(Listed::Sources(sources)) => sources,
                Ok(Listed::Failed(e)) => Err(e),
                Ok(Listed::Found(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(ScanError::new("The scanner search stopped unexpectedly."))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    crate::debug(&format!("{id}: driver did not respond"));
                    stuck = true;
                    link.abandon();
                    Err(ScanError::new(NO_RESPONSE))
                }
            }
        };
        devices.push(match sources {
            Ok(sources) => Device {
                id,
                name,
                sources,
                error: None,
                driver: crate::Driver::Sane,
            },
            Err(e) => Device {
                id,
                name,
                sources: vec![],
                error: Some(e.message),
                driver: crate::Driver::Sane,
            },
        });
    }
    Ok(devices)
}

/// On the listing thread: the device list, then each device's sources, in order.
fn list_thread(sender: &mpsc::Sender<Listed>) -> Result<(), ScanError> {
    let api = ffi::api()?;
    let session = Session::start(api)?;
    let mut list: *const *const ffi::SANE_Device = std::ptr::null();
    // SAFETY: `list` is a valid out pointer; local_only = false so network
    // backends are asked too.
    let status = unsafe { (api.get_devices)(&mut list, 0) };
    if status != ffi::STATUS_GOOD {
        return Err(ScanError::new(format!(
            "Could not list scanners: {}",
            ffi::explain(status)
        )));
    }
    // Copy the list out before opening any device, which may invalidate it.
    let mut found: Vec<(String, String)> = vec![];
    if !list.is_null() {
        for index in 0..MAXIMUM_DEVICES {
            // SAFETY: a NULL-terminated array of device pointers, valid until
            // the next sane_get_devices or sane_exit.
            let Some(device) = (unsafe { (*list.add(index)).as_ref() }) else {
                break;
            };
            let (id, vendor, model) = unsafe {
                (
                    ffi::text(device.name),
                    ffi::text(device.vendor),
                    ffi::text(device.model),
                )
            };
            if id.is_empty() {
                continue;
            }
            found.push((id.clone(), display_name(&id, &vendor, &model)));
        }
    }
    let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
    if sender.send(Listed::Found(found)).is_err() {
        return Ok(());
    }
    for id in ids {
        if sender
            .send(Listed::Sources(device_sources(&session, &id)))
            .is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

fn display_name(id: &str, vendor: &str, model: &str) -> String {
    let vendor = vendor.trim();
    let model = model.trim();
    let name = if model.to_lowercase().starts_with(&vendor.to_lowercase()) {
        model.to_string()
    } else {
        format!("{vendor} {model}").trim().to_string()
    };
    if name.is_empty() {
        id.to_string()
    } else {
        name
    }
}

/// What the scan thread tells the calling thread.
enum Message {
    /// The scan holds the SANE lock, so a cancel from now on is meant for it.
    Started,
    Progress(Progress),
    Page(DynamicImage),
    Done(Result<(), ScanError>),
}

pub fn scan(
    options: &ScanOptions,
    stop: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
    on_page: Option<OnPage<'_>>,
) -> ScanOutcome {
    let flag = ScanFlag::adopt(stop);
    let activity = Activity::new(options.timeout);
    let mut pages = Pages::new(on_page).with_activity(activity.clone());
    // No buffer: each message waits for the caller to take it, so while the
    // caller is busy with a page the scan thread reads at most the next one.
    let (sender, receiver) = mpsc::sync_channel(0);
    let link = Link::default();
    let thread_options = options.clone();
    let thread_activity = activity.clone();
    let thread_flag = flag.0.clone();
    let guard = link.worker_guard();
    let spawned = std::thread::Builder::new()
        .name("pagescan-sane".into())
        .spawn(move || {
            let _guard = guard;
            let result = scan_thread(&thread_options, &thread_activity, &thread_flag, &sender);
            let _ = sender.send(Message::Done(result));
        });
    let result = match spawned {
        Err(e) => Err(ScanError::new(format!(
            "Could not start the scan thread: {e}"
        ))),
        Ok(thread) => {
            let (result, finished) = wait(&receiver, &activity, &flag.0, &mut pages, &mut progress);
            drop(receiver);
            if finished {
                let _ = thread.join();
            } else {
                link.abandon();
            }
            result
        }
    };
    let error = match result {
        Ok(()) if pages.count() == 0 => Some(ScanError::new("The scanner returned no pages.")),
        Ok(()) => None,
        Err(e) => Some(e),
    };
    let delivered = pages.delivered();
    ScanOutcome {
        pages: pages.into_kept(),
        delivered,
        error,
    }
}

/// Take the scan thread's messages until it is done, or until the watchdog
/// gives up on it. Returns how the scan ended and whether the thread did.
fn wait(
    receiver: &mpsc::Receiver<Message>,
    activity: &Activity,
    flag: &AtomicBool,
    pages: &mut Pages<'_>,
    progress: &mut impl FnMut(Progress),
) -> (Result<(), ScanError>, bool) {
    let mut watchdog = Watchdog::new(activity.clone());
    let mut started = false;
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(Message::Started) => {
                started = true;
                activity.touch();
            }
            Ok(Message::Progress(event)) => {
                activity.touch();
                progress(event);
            }
            Ok(Message::Page(page)) => {
                if let Err(e) = pages.accept(page, |n| progress(Progress::PageDone(n))) {
                    // Stop the scan thread at its next read.
                    flag.store(true, Ordering::Release);
                    return (Err(ScanError::new(e)), finish_soon(receiver));
                }
            }
            Ok(Message::Done(result)) => return (result, true),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return (
                    Err(ScanError::new("The scanner thread stopped unexpectedly.")),
                    true,
                );
            }
        }
        // The flag is this scan's own, so a cancel always counts; but until the scan holds the SANE lock, the handle
        // a nudge would reach is another scan's, so the watchdog only acts on it from then.
        let cancelled = started && flag.load(Ordering::Acquire);
        match watchdog.check(Instant::now(), cancelled) {
            Action::Wait => {}
            Action::Nudge if started => nudge_in_background(cancel_from_outside),
            // Still waiting for the SANE lock: the open handle is another scan's, and this one gives up on the lock
            // by itself.
            Action::Nudge => {
                crate::debug("timed out waiting for SANE; not nudging another scan's handle")
            }
            Action::Abandon => {
                crate::debug("the scan thread did not stop; leaving it");
                return (Err(ScanError::new(watchdog.reason(cancelled))), false);
            }
        }
    }
}

/// After the caller stopped taking pages: give the scan thread a moment to
/// end, dropping what it still sends. True if it did.
fn finish_soon(receiver: &mpsc::Receiver<Message>) -> bool {
    let until = Instant::now() + worker::NUDGE_AFTER;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(left) {
            Ok(Message::Done(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => break,
        }
    }
    false
}

/// Run the nudge on a short-lived thread of its own: a backend whose
/// `sane_cancel` blocks (I/O to a dead device) must not hold the caller, or
/// the watchdog's give-up after [`worker::ABANDON_AFTER`] would never run.
fn nudge_in_background(nudge: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new()
        .name("pagescan-sane-nudge".into())
        .spawn(nudge)
    {
        crate::debug(&format!("could not start the cancel nudge: {e}"));
    }
}

fn stop_reason(flag: &AtomicBool, activity: &Activity) -> Option<ScanError> {
    if flag.load(Ordering::Acquire) {
        Some(ScanError::new(crate::common::CANCELLED_MESSAGE))
    } else if activity.expired(Instant::now()) {
        Some(ScanError::new("The scan timed out."))
    } else {
        None
    }
}

/// On the scan thread: the whole SANE session, sending each page to the
/// calling thread. Stops when the caller stops listening.
fn scan_thread(
    options: &ScanOptions,
    activity: &Activity,
    flag: &AtomicBool,
    sender: &mpsc::SyncSender<Message>,
) -> Result<(), ScanError> {
    let gone = || ScanError::new("The scan was stopped.");
    let api = ffi::api()?;
    let session = Session::start(api)?;
    sender.send(Message::Started).map_err(|_| gone())?;
    let handle = Handle::open(&session, &options.device)?;
    let names = source_names(&handle);
    let feeder = configure(&handle, options, &names)?;
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.raw as usize);
    if let Some(reason) = stop_reason(flag, activity) {
        return Err(reason);
    }
    let mut count = 0;
    loop {
        // SAFETY: the handle is open.
        let status = unsafe { (api.start)(handle.raw) };
        match status {
            ffi::STATUS_GOOD => activity.touch(),
            // A feeder that runs out after some pages has finished normally.
            ffi::STATUS_NO_DOCS if feeder && count > 0 => return Ok(()),
            ffi::STATUS_CANCELLED => {
                return Err(stop_reason(flag, activity)
                    .unwrap_or_else(|| ScanError::new(ffi::explain(status))));
            }
            _ => {
                return Err(stop_reason(flag, activity)
                    .unwrap_or_else(|| ScanError::new(ffi::explain(status))));
            }
        }
        let page = read_page(&handle, activity, flag, &mut |event| {
            // Dropped rather than waited for if the caller is busy.
            let _ = sender.try_send(Message::Progress(event));
        })?;
        let page = output::normalize(page, options.color);
        sender.send(Message::Page(page)).map_err(|_| gone())?;
        // The caller may have been busy with the page for a long time.
        activity.touch();
        count += 1;
        if !feeder {
            return Ok(());
        }
        if count >= MAXIMUM_PAGES {
            return Err(ScanError::new(format!(
                "The scan reached {MAXIMUM_PAGES} pages."
            )));
        }
        if let Some(reason) = stop_reason(flag, activity) {
            return Err(reason);
        }
    }
}

/// Read one page (one frame) after a successful `sane_start`.
fn read_page(
    handle: &Handle,
    activity: &Activity,
    flag: &AtomicBool,
    progress: &mut impl FnMut(Progress),
) -> Result<DynamicImage, ScanError> {
    let parameters = handle.parameters()?;
    let layout = frame::Layout::check(&parameters).map_err(ScanError::new)?;
    let limit = layout.byte_limit();
    let mut data: Vec<u8> = Vec::with_capacity(usize::try_from(limit.min(64 << 20)).unwrap_or(0));
    let mut buffer = vec![0u8; 256 * 1024];
    let mut last_percent = -1;
    let mut last_receiving: Option<Instant> = None;
    loop {
        let mut length: SANE_Int = 0;
        // SAFETY: `buffer` has the length passed, and `length` is a valid
        // out pointer.
        let status = unsafe {
            (handle.api.read)(
                handle.raw,
                buffer.as_mut_ptr(),
                buffer.len() as SANE_Int,
                &mut length,
            )
        };
        match status {
            ffi::STATUS_GOOD => {
                // Never trust the reported length beyond the buffer.
                let length = usize::try_from(length).unwrap_or(0).min(buffer.len());
                let room =
                    usize::try_from(limit.saturating_sub(data.len() as u64)).unwrap_or(usize::MAX);
                if length > room && layout.lines.is_none() {
                    return Err(ScanError::new(
                        "The scanner sent more data than the page can hold.",
                    ));
                }
                // A backend whose announced height was a little short: the page as announced is kept, and the
                // extra lines are dropped rather than the whole page.
                data.extend_from_slice(&buffer[..length.min(room)]);
                if length > 0 {
                    activity.touch();
                } else {
                    // A backend that answers GOOD with nothing would otherwise be polled flat out.
                    std::thread::sleep(Duration::from_millis(10));
                }
                if limit > 0 && layout.lines.is_some() {
                    let percent = (data.len() as u64 * 100 / limit) as i32;
                    if percent != last_percent {
                        last_percent = percent;
                        progress(Progress::Percent(percent.clamp(0, 100)));
                    }
                } else if length > 0
                    && last_receiving.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                {
                    // No percent without a height, but a caller timing the scan by its events (as the CLI's
                    // watchdog does) must still see it's alive.
                    last_receiving = Some(Instant::now());
                    progress(Progress::Receiving);
                }
            }
            ffi::STATUS_EOF => break,
            ffi::STATUS_CANCELLED => {
                return Err(stop_reason(flag, activity)
                    .unwrap_or_else(|| ScanError::new(ffi::explain(status))));
            }
            _ => return Err(ScanError::new(ffi::explain(status))),
        }
        if let Some(reason) = stop_reason(flag, activity) {
            return Err(reason);
        }
    }
    if parameters.last_frame == 0 {
        return Err(ScanError::new(
            "This scanner sends pages in several parts, which is not supported.",
        ));
    }
    layout.image(&data).map_err(ScanError::new)
}

/// Apply the source, color, resolution and scan area. Returns whether the
/// chosen source is a feeder.
fn configure(handle: &Handle, options: &ScanOptions, names: &[String]) -> Result<bool, ScanError> {
    let by_option = options.duplex.then(|| duplex_mode(handle)).flatten();
    let (chosen, set_duplex) = match (
        sources::choose(names, &options.source, options.duplex),
        by_option,
    ) {
        (Ok(chosen), _) => (chosen, None),
        // No source scans both sides, but the feeder does with its "adf-mode" option set.
        (Err(e), Some(value)) => {
            let chosen = sources::choose(names, &options.source, false).map_err(ScanError::new)?;
            if chosen.kind != SourceKind::Feeder {
                return Err(ScanError::new(e));
            }
            (chosen, Some(value))
        }
        (Err(e), None) => return Err(ScanError::new(e)),
    };
    if let Some(name) = &chosen.name {
        handle.set_string("source", name)?;
    }
    if let Some(value) = &set_duplex {
        handle.set_string("adf-mode", value)?;
    }
    set_mode(handle, options.color);
    set_resolution(handle, options.dpi)?;
    set_full_area(handle);
    Ok(chosen.kind == SourceKind::Feeder)
}

/// The scan modes to try for `color`, best first: exact names, then names
/// containing the color's key word. Dithered, halftone and 1-bit modes are
/// never candidates for gray: Brother's "Gray[Error Diffusion]" is black and
/// white, and OCR reads it badly.
fn mode_candidates(modes: &[String], color: ColorMode) -> Vec<String> {
    let (exact, key): (&[&str], &str) = match color {
        ColorMode::Color => (&["color", "colour", "24bit color", "rgb"], "colo"),
        ColorMode::Gray => (
            &[
                "gray",
                "grayscale",
                "grey",
                "greyscale",
                "8bit gray",
                "true gray",
                "true grey",
            ],
            "gr",
        ),
    };
    let lower = |s: &String| s.to_lowercase();
    let unwanted = |s: &String| {
        let s = lower(s);
        color == ColorMode::Gray
            && [
                "diffusion",
                "halftone",
                "dither",
                "lineart",
                "black",
                "binary",
            ]
            .iter()
            .any(|bad| s.contains(bad))
    };
    let mut found: Vec<String> = modes
        .iter()
        .filter(|s| exact.contains(&lower(s).as_str()))
        .cloned()
        .collect();
    for mode in modes {
        if lower(mode).contains(key) && !unwanted(mode) && !found.contains(mode) {
            found.push(mode.clone());
        }
    }
    found
}

fn set_mode(handle: &Handle, color: ColorMode) {
    let Some((_, info)) = handle.find("mode") else {
        return;
    };
    // Pages are converted to the requested mode afterwards anyway, so a
    // scanner without a matching mode still works.
    for value in mode_candidates(&info.strings, color) {
        if let Err(e) = handle.set_string("mode", &value) {
            crate::debug(&format!("could not set mode {value}: {e}"));
            continue;
        }
        // Gray must really be 8 bits deep; a 1-bit mode is dithered.
        let shallow = color == ColorMode::Gray
            && handle
                .parameters()
                .is_ok_and(|p| p.depth > 0 && p.depth < 8);
        if !shallow {
            return;
        }
        crate::debug(&format!("mode {value} is not 8-bit gray; trying another"));
    }
    // Every gray mode was 1-bit, and the last is still set: scan in color instead, which converts to gray without
    // dithering.
    if color == ColorMode::Gray {
        for value in mode_candidates(&info.strings, ColorMode::Color) {
            if handle.set_string("mode", &value).is_ok() {
                crate::debug(&format!(
                    "no 8-bit gray mode; scanning in {value} and converting"
                ));
                return;
            }
        }
    }
}

fn set_resolution(handle: &Handle, dpi: u32) -> Result<(), ScanError> {
    let Some((_, info)) = handle.find("resolution") else {
        crate::debug("no resolution option; using the scanner's default");
        return Ok(());
    };
    let (range, values) = info.dpi_choices();
    if !resolution::supported(dpi, range, &values) {
        let choices = resolution::choices(range, &values);
        let list = choices
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ScanError::new(if list.is_empty() {
            format!("The scanner does not support {dpi} DPI.")
        } else {
            format!("The scanner does not support {dpi} DPI. It supports: {list}.")
        }));
    }
    handle.set_word("resolution", info.encode(f64::from(dpi)))?;
    // Some backends adjust the value; check it is what was asked.
    if let Some(actual) = handle.get_word("resolution") {
        let actual = if info.kind == ffi::TYPE_FIXED {
            (f64::from(actual) / ffi::FIXED_SCALE).round() as i64
        } else {
            i64::from(actual)
        };
        if actual != i64::from(dpi) {
            return Err(ScanError::new(format!(
                "The scanner does not support {dpi} DPI (it chose {actual})."
            )));
        }
    }
    Ok(())
}

/// Scan the whole bed: many backends default to a smaller area.
fn set_full_area(handle: &Handle) {
    for (name, use_max) in [
        ("tl-x", false),
        ("tl-y", false),
        ("br-x", true),
        ("br-y", true),
    ] {
        let Some((_, info)) = handle.find(name) else {
            continue;
        };
        let Some((min, max, _)) = info.range else {
            continue;
        };
        if matches!(info.kind, ffi::TYPE_INT | ffi::TYPE_FIXED)
            && let Err(e) = handle.set_word(name, if use_max { max } else { min })
        {
            crate::debug(&format!("could not set {name}: {e}"));
        }
    }
}

#[cfg(test)]
mod tests;
