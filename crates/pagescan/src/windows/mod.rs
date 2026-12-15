//! Windows backend: WIA 2.0, with a WIA 1.0 fallback in `wia1`.
//!
//! TWAIN data sources, behind the `twain` feature, are in `twain`.
//!
//! WIA 2.0 scanning. Every call runs on its own thread with a fresh
//! multithreaded COM apartment, so callers never need to set up COM.
mod pnp;
mod stream;
#[cfg(feature = "twain")]
mod twain;
mod wia1;

/// TWAIN sources, as devices (the `twain` feature).
#[cfg(feature = "twain")]
pub fn twain_devices() -> std::result::Result<Vec<Device>, ScanError> {
    twain::devices()
}

use crate::{
    ColorMode, Device, MAXIMUM_PAGE_BYTES, MAXIMUM_PAGES, Progress, ScanError, ScanOptions,
    ScanOutcome, Source, SourceChoice, SourceKind,
    common::{
        activity::Activity,
        delivery::{OnPage, Pages},
        listing,
        worker::{Action, Link, Watchdog},
    },
    decode, output, resolution,
};
use image::DynamicImage;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use stream::PageBuffer;
use windows::{
    Win32::{
        Devices::ImageAcquisition::*,
        System::{
            Com::{StructuredStorage::*, *},
            Variant::VT_I4,
        },
    },
    core::{BSTR, Error, GUID, HRESULT, Interface, Result, implement},
};

/// The stop flag of the scan most recently started. Each scan has a flag of
/// its own (in its [`CaptureState`]), so a driver thread the caller gave up
/// on stays stopped when a new scan starts, instead of waking up to find the
/// flag cleared and carrying on.
static CURRENT: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// A new scan's stop flag, which [`cancel`] now reaches. Earlier scans'
/// flags are left as they are.
fn adopt_scan(flag: &Arc<AtomicBool>) {
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(flag.clone());
}

#[cfg(test)]
fn begin_scan() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    adopt_scan(&flag);
    flag
}

pub(crate) use crate::debug;

/// Stops the current scan only.
pub fn cancel() {
    if let Some(flag) = &*CURRENT.lock().unwrap_or_else(|e| e.into_inner()) {
        flag.store(true, Ordering::Release);
    }
}

pub(crate) fn error(message: impl AsRef<str>) -> Error {
    Error::new(HRESULT(0x80004005u32 as i32), message.as_ref())
}
pub(crate) fn io_error(e: impl std::fmt::Display) -> Error {
    error(e.to_string())
}

pub(crate) struct Apartment;
impl Apartment {
    pub(crate) fn enter() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct Property(PROPVARIANT);
impl Drop for Property {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}
fn spec(id: u32) -> PROPSPEC {
    PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid: id },
    }
}
fn property(storage: &IWiaPropertyStorage, id: u32) -> Result<Property> {
    let mut value = Property(PROPVARIANT::default());
    unsafe {
        storage.ReadMultiple(1, &spec(id), &mut value.0)?;
    }
    Ok(value)
}
pub(crate) fn number(storage: &IWiaPropertyStorage, id: u32) -> Result<i32> {
    unsafe { PropVariantToInt32(&property(storage, id)?.0) }
}
pub(crate) fn guid(storage: &IWiaPropertyStorage, id: u32) -> Result<GUID> {
    unsafe { PropVariantToGUID(&property(storage, id)?.0) }
}
pub(crate) fn text(storage: &IWiaPropertyStorage, id: u32) -> Result<String> {
    let value = property(storage, id)?;
    let text = unsafe { PropVariantToStringAlloc(&value.0)? };
    let result = unsafe { text.to_string() };
    unsafe {
        CoTaskMemFree(Some(text.0.cast()));
    }
    result.map_err(io_error)
}
pub(crate) fn write_number(storage: &IWiaPropertyStorage, id: u32, value: i32) -> Result<()> {
    let mut variant = Property(PROPVARIANT::default());
    unsafe {
        (*variant.0.Anonymous.Anonymous).vt = VT_I4;
        (*variant.0.Anonymous.Anonymous).Anonymous.lVal = value;
        storage.WriteMultiple(1, &spec(id), &variant.0, 2)?;
    }
    Ok(())
}
/// Write a number and confirm the driver kept it.
pub(crate) fn set_number(
    storage: &IWiaPropertyStorage,
    id: u32,
    value: i32,
    what: &str,
) -> Result<()> {
    write_number(storage, id, value)?;
    if number(storage, id)? != value {
        return Err(error(format!(
            "The scanner did not accept the {what} setting."
        )));
    }
    Ok(())
}

/// Read a property's allowed values: `(is_range, values)`, or `None` if fixed.
fn allowed(storage: &IWiaPropertyStorage, id: u32) -> Result<Option<(bool, Vec<i32>)>> {
    let mut flags = 0;
    let mut value = Property(PROPVARIANT::default());
    unsafe {
        storage.GetPropertyAttributes(1, &spec(id), &mut flags, &mut value.0)?;
    }
    if flags & (WIA_PROP_RANGE | WIA_PROP_LIST) == 0 {
        return Ok(None);
    }
    let mut values = [0; 256];
    let mut count = 0;
    unsafe {
        PropVariantToInt32Vector(&value.0, &mut values, &mut count)?;
    }
    let count = (count as usize).min(values.len());
    Ok(Some((
        flags & WIA_PROP_RANGE != 0,
        values[..count].to_vec(),
    )))
}

fn require_dpi_support(storage: &IWiaPropertyStorage, id: u32, dpi: u32) -> Result<()> {
    let ok = match allowed(storage, id)? {
        // A fixed/read-only property can still truthfully report the DPI.
        None => number(storage, id)? == dpi as i32,
        Some((range, values)) => resolution::supported(dpi, range, &values),
    };
    if ok {
        return Ok(());
    }
    let choices = allowed(storage, id)
        .ok()
        .flatten()
        .map(|(range, values)| resolution::choices(range, &values))
        .unwrap_or_default();
    Err(error(if choices.is_empty() {
        format!("This scanner source does not support {dpi} DPI.")
    } else {
        let list: Vec<String> = choices.iter().map(i32::to_string).collect();
        format!(
            "This scanner source does not support {dpi} DPI. Supported: {}.",
            list.join(", ")
        )
    }))
}

fn set_format(storage: &IWiaPropertyStorage) -> Result<()> {
    let value = Property(unsafe { InitPropVariantFromCLSID(&WiaImgFmt_BMP)? });
    unsafe {
        storage.WriteMultiple(1, &spec(WIA_IPA_FORMAT), &value.0, 2)?;
    }
    if guid(storage, WIA_IPA_FORMAT)? != WiaImgFmt_BMP {
        return Err(error("The scanner did not accept bitmap transfer format."));
    }
    Ok(())
}

/// Best effort: every page is converted to the requested mode after transfer,
/// so a driver that refuses (for example, a gray-only scanner) still works.
fn set_color(storage: &IWiaPropertyStorage, color: ColorMode) {
    let (data_type, depth) = match color {
        ColorMode::Color => (WIA_DATA_COLOR, 24),
        ColorMode::Gray => (WIA_DATA_GRAYSCALE, 8),
    };
    if write_number(storage, WIA_IPA_DATATYPE, data_type as i32).is_ok() {
        // Most drivers set the depth from the data type; some need it set.
        let _ = write_number(storage, WIA_IPA_DEPTH, depth);
    }
}

/// Ask for the full scan area at the current DPI. Best effort: drivers that
/// do not report a bed size keep their default area.
fn set_full_area(storage: &IWiaPropertyStorage, dpi: u32) {
    let (Ok(width), Ok(height)) = (
        number(storage, WIA_IPS_MAX_HORIZONTAL_SIZE),
        number(storage, WIA_IPS_MAX_VERTICAL_SIZE),
    ) else {
        return;
    };
    if width <= 0 || height <= 0 {
        return;
    }
    // Sizes are in thousandths of an inch. Saturate rather than wrap if a
    // driver reports an absurd bed size.
    let pixels =
        |size: i32| i32::try_from(i64::from(size) * i64::from(dpi) / 1000).unwrap_or(i32::MAX);
    let _ = write_number(storage, WIA_IPS_XPOS, 0);
    let _ = write_number(storage, WIA_IPS_YPOS, 0);
    let _ = write_number(storage, WIA_IPS_XEXTENT, pixels(width));
    let _ = write_number(storage, WIA_IPS_YEXTENT, pixels(height));
}

pub(crate) fn manager() -> Result<IWiaDevMgr2> {
    unsafe { CoCreateInstance(&WiaDevMgr2, None, CLSCTX_LOCAL_SERVER) }
}

/// True for a WIA device type that is a scanner (StiDeviceTypeScanner = 1).
/// The type is in the high word; some drivers (Windows' eSCL driver reports
/// 0xFFFF0001) put it in the low word instead, so accept either.
pub(crate) fn is_scanner_type(value: i32) -> bool {
    let value = value as u32;
    value & 0xffff == 1 || value >> 16 == 1
}

fn wia2_device_ids() -> Result<Vec<(String, String)>> {
    let enumerator = unsafe { manager()?.EnumDeviceInfo(WIA_DEVINFO_ENUM_LOCAL as i32)? };
    let mut found = Vec::new();
    for _ in 0..100 {
        let mut storage = None;
        let mut count = 0;
        unsafe {
            enumerator.Next(1, &mut storage, &mut count)?;
        }
        if count == 0 {
            break;
        }
        let storage = storage.ok_or_else(|| error("Invalid scanner information."))?;
        if is_scanner_type(number(&storage, WIA_DIP_DEV_TYPE)?) {
            found.push((
                text(&storage, WIA_DIP_DEV_ID)?,
                text(&storage, WIA_DIP_DEV_NAME)?,
            ));
        }
    }
    Ok(found)
}

/// How long `list` waits for Windows to list the devices themselves.
const ENUMERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Scanners known to WIA 2.0 or WIA 1.0, merged by ID, with what Plug and
/// Play knows about each. Runs inside a COM apartment.
fn candidates() -> Result<Vec<listing::Candidate>> {
    let wia2 = wia2_device_ids();
    let wia1 = wia1::device_ids();
    let count = |r: &Result<Vec<_>>| match r {
        Ok(v) => v.len().to_string(),
        Err(e) => format!("error {e}"),
    };
    debug(&format!(
        "WIA 2.0 devices: {}; WIA 1.0 devices: {}",
        count(&wia2),
        count(&wia1)
    ));
    let mut found = match (wia2, wia1) {
        (Err(e), Err(_)) => return Err(e),
        (wia2, wia1) => {
            let mut found = wia2.unwrap_or_default();
            for (id, name) in wia1.unwrap_or_default() {
                if !found
                    .iter()
                    .any(|(known, _)| known.eq_ignore_ascii_case(&id))
                {
                    found.push((id, name));
                }
            }
            found
        }
    };
    found.truncate(100);
    let imaging = pnp::imaging_devices();
    Ok(found
        .into_iter()
        .map(|(id, name)| {
            let facts = pnp::facts(&imaging, &id);
            debug(&format!(
                "{id}: container {}, eSCL {}",
                facts.container.as_deref().unwrap_or("unknown"),
                facts.escl
            ));
            listing::Candidate {
                id,
                name,
                container: facts.container,
                escl: facts.escl,
            }
        })
        .collect())
}

/// One device's sources: from WIA 2.0 when it can open the device and
/// finds a source, otherwise from WIA 1.0. Runs on its own thread, in its
/// own COM apartment, so a driver that never returns blocks only this
/// thread; every COM object it creates stays on it.
fn device_sources(id: &str) -> std::result::Result<Vec<Source>, String> {
    let _apartment = Apartment::enter().map_err(|e| explain(&e))?;
    debug_hang(id);
    let sources = match sources_inner(id) {
        Ok(sources) if !sources.is_empty() => {
            debug(&format!("{id}: sources from WIA 2.0"));
            Ok(sources)
        }
        other => {
            let reason = other.err().map(|e| e.to_string()).unwrap_or_default();
            debug(&format!("{id}: sources from WIA 1.0 {reason}"));
            wia1::sources(id)
        }
    };
    sources.map_err(|e| explain(&e))
}

/// Debug builds only: `PAGESCAN_TEST_HANG=text` makes reading the sources
/// of every device whose ID contains `text` block forever inside its COM
/// apartment, to test how `list` handles a hung driver.
fn debug_hang(id: &str) {
    if cfg!(debug_assertions)
        && let Some(text) = std::env::var_os("PAGESCAN_TEST_HANG")
        && let Some(text) = text.to_str()
        && !text.is_empty()
        && id.to_ascii_lowercase().contains(&text.to_ascii_lowercase())
    {
        debug(&format!("{id}: simulating a hung driver"));
        let _manager = manager();
        loop {
            std::thread::park();
        }
    }
}

/// Scanners from both the WIA 2.0 and WIA 1.0 managers. Each device's
/// sources are read on its own thread with its own deadline
/// (`listing::SOURCE_TIMEOUT`), and the same scanner seen through both the
/// eSCL and a vendor driver is listed once.
pub fn devices() -> std::result::Result<Vec<Device>, ScanError> {
    let found = listing::call_with_timeout(ENUMERATION_TIMEOUT, || {
        let _apartment = Apartment::enter()?;
        candidates()
    })
    .ok_or_else(|| {
        ScanError::new("Windows did not return the list of scanners in time. Try again.")
    })?
    .map_err(scan_error)?;
    let listed = listing::read_sources(found, listing::SOURCE_TIMEOUT, device_sources);
    for entry in listed.iter().filter(|l| !l.answered) {
        debug(&format!("{}: driver did not respond", entry.device.id));
    }
    let (devices, dropped) = listing::remove_duplicates(listed);
    for (dropped, kept) in dropped {
        debug(&format!("{dropped}: same scanner as {kept}; not listed"));
    }
    Ok(devices)
}

fn items(parent: &IWiaItem2, result: &mut Vec<IWiaItem2>, depth: usize) -> Result<()> {
    if depth > 16 || result.len() >= 1000 {
        return Err(error("Scanner source tree exceeds the supported limit."));
    }
    if unsafe { parent.GetItemType()? } & WiaItemTypeFolder as i32 == 0 {
        return Ok(());
    }
    let enumeration = unsafe { parent.EnumChildItems(None)? };
    loop {
        let mut item = None;
        let mut count = 0;
        unsafe {
            enumeration.Next(1, &mut item, &mut count)?;
        }
        if count == 0 {
            break;
        }
        let item = item.ok_or_else(|| error("Invalid scanner source."))?;
        result.push(item.clone());
        items(&item, result, depth + 1)?;
    }
    Ok(())
}
fn all_items(root: &IWiaItem2) -> Result<Vec<IWiaItem2>> {
    let mut result = vec![];
    items(root, &mut result, 0)?;
    Ok(result)
}
fn supports_duplex(root: &IWiaItem2) -> bool {
    root.cast::<IWiaPropertyStorage>()
        .ok()
        .and_then(|s| number(&s, WIA_DPS_DOCUMENT_HANDLING_CAPABILITIES).ok())
        .is_some_and(|n| n & DUP as i32 != 0)
}
fn source_supports_duplex(storage: &IWiaPropertyStorage, root: &IWiaItem2) -> bool {
    let mut attributes = Property(PROPVARIANT::default());
    let mut flags = 0;
    let mut values = [0i32; 2];
    let mut count = 0;
    let advertised = unsafe {
        storage
            .GetPropertyAttributes(
                1,
                &spec(WIA_IPS_DOCUMENT_HANDLING_SELECT),
                &mut flags,
                &mut attributes.0,
            )
            .is_ok()
            && flags & WIA_PROP_FLAG != 0
            && PropVariantToInt32Vector(&attributes.0, &mut values, &mut count).is_ok()
            && count == 2
            && values[WIA_FLAG_VALUES as usize] & DUPLEX as i32 != 0
    };
    advertised || supports_duplex(root)
}

/// Flatbed and feeder items under a device root.
fn source_items(root: &IWiaItem2) -> Result<Vec<(Source, IWiaItem2)>> {
    let mut result = Vec::new();
    for item in all_items(root)? {
        let storage: IWiaPropertyStorage = item.cast()?;
        let Ok(category) = guid(&storage, WIA_IPA_ITEM_CATEGORY) else {
            continue;
        };
        let kind = if category == WIA_CATEGORY_FLATBED {
            SourceKind::Flatbed
        } else if category == WIA_CATEGORY_FEEDER {
            SourceKind::Feeder
        } else {
            continue;
        };
        let source = Source {
            id: text(&storage, WIA_IPA_FULL_ITEM_NAME)?,
            kind,
            duplex: kind == SourceKind::Feeder && source_supports_duplex(&storage, root),
        };
        result.push((source, item));
    }
    Ok(result)
}
fn sources_inner(device: &str) -> Result<Vec<Source>> {
    let root = unsafe { manager()?.CreateDevice(0, &BSTR::from(device))? };
    Ok(source_items(&root)?.into_iter().map(|(s, _)| s).collect())
}

pub(crate) struct CaptureState {
    /// Pages captured and not yet handed to a streaming caller.
    pub(crate) pages: Vec<DynamicImage>,
    /// Pages already handed to a streaming caller, which count toward the
    /// page limit and numbering but not toward the memory limit.
    pub(crate) taken: usize,
    /// The stream handed to the driver for the page in progress, kept so an unwritten one can be handed back.
    stream: Option<(stream::SharedStream, PageBuffer)>,
    /// Why a WIA 2.0 callback stopped the transfer. The callbacks run on a
    /// COM thread, so the message in the returned error does not reach the
    /// caller of `Download`; keep it here instead.
    failure: Option<String>,
    /// The timeout clock: the scan times out when the driver has been quiet
    /// for the whole timeout.
    pub(crate) activity: Activity,
    /// The timeout once seen, by the driver's thread or the caller's watchdog. Latched, since the clock is touched
    /// again when the caller takes a page, which would otherwise undo a timeout already acted on.
    pub(crate) timed_out: AtomicBool,
    /// This scan's own stop flag (see [`CURRENT`]).
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) color: ColorMode,
    pub(crate) progress: mpsc::Sender<Progress>,
    /// Pages go to a streaming caller, so the driver waits while more than
    /// [`MAXIMUM_WAITING_PAGES`] are still to be handed over.
    pub(crate) streaming: bool,
}

/// Decoded pages a streaming scan holds before the driver is made to wait
/// for the caller: a feeder faster than the caller then fills no more than
/// this, instead of growing toward the memory cap.
pub(crate) const MAXIMUM_WAITING_PAGES: usize = 2;

/// Back-pressure for a streaming scan: wait (without holding the lock) until
/// the caller has taken pages, or the scan is stopping. Called by the driver
/// callback (WIA 2.0) or the transfer loop (WIA 1.0) after adding a page.
pub(crate) fn wait_for_room(state: &Mutex<CaptureState>) {
    loop {
        {
            let state = state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.streaming
                || state.pages.len() < MAXIMUM_WAITING_PAGES
                || stopped(&state).is_some()
            {
                return;
            }
            // The driver is idle because the caller is busy: that is not
            // the driver going quiet.
            state.activity.touch();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A panic must not cross back into the driver through COM, which would
/// abort the process: it becomes an error result instead, and its reason is kept and the scan stopped, since the
/// panic poisoned the state's lock and the driver's error alone would only say "Scanner error 0x80004005."
fn guarded<T>(state: &Mutex<CaptureState>, body: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or_else(|_| {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        state.stop.store(true, Ordering::Release);
        Err(remember(
            &mut state,
            error("The scanned page could not be read."),
        ))
    })
}

impl CaptureState {
    /// Whether the driver has written part of a page that is not finished.
    /// A stream it asked for and never wrote to is not a page: some feeder
    /// drivers ask for the next sheet's stream before they know the tray is
    /// empty.
    pub(crate) fn has_partial_page(&self) -> bool {
        self.stream
            .as_ref()
            .is_some_and(|(_, buffer)| buffer.lock().map_or(true, |b| b.written))
    }

    /// Pages captured so far, held or handed over.
    pub(crate) fn total(&self) -> usize {
        self.taken + self.pages.len()
    }
}

#[implement(IWiaTransferCallback)]
struct Callback {
    state: Arc<Mutex<CaptureState>>,
}

/// Decode a BMP page from the driver (size checked before pixels are allocated).
pub(crate) fn decode_bmp(bytes: &[u8]) -> Result<DynamicImage> {
    decode::page(bytes, Some(image::ImageFormat::Bmp)).map_err(error)
}

/// Normalize a decoded page and add it, unless the scan's pages would then
/// exceed the total memory limit.
pub(crate) fn add_page(state: &mut CaptureState, page: DynamicImage) -> Result<()> {
    let page = output::normalize(page, state.color);
    decode::check_total(&state.pages, &page).map_err(error)?;
    state.pages.push(page);
    let _ = state.progress.send(Progress::PageDone(state.total()));
    Ok(())
}

fn finish_page(state: &mut CaptureState) -> Result<()> {
    let Some((_, buffer)) = state.stream.take() else {
        return Ok(());
    };
    let page = {
        let mut buffer = buffer.lock().map_err(io_error)?;
        if !buffer.written {
            // Nothing was written: not a page.
            return Ok(());
        }
        // Taken out, so the raw page is freed once decoded rather than when the driver releases its stream.
        let bytes = std::mem::take(buffer.bytes.get_mut());
        drop(buffer);
        decode_bmp(&bytes)?
    };
    add_page(state, page)
}

pub(crate) fn stopped(state: &CaptureState) -> Option<Error> {
    if state.stop.load(Ordering::Acquire) {
        Some(error(crate::common::CANCELLED_MESSAGE))
    } else if state.timed_out.load(Ordering::Acquire) || state.activity.expired(Instant::now()) {
        state.timed_out.store(true, Ordering::Release);
        Some(error("The scan timed out."))
    } else {
        None
    }
}

/// Record why a callback is stopping the transfer (first reason wins).
fn remember(state: &mut CaptureState, e: Error) -> Error {
    state.failure.get_or_insert_with(|| explain(&e));
    e
}

/// What a transfer callback answers to end the transfer on purpose (a cancel,
/// a timeout): S_FALSE, the documented way to tell WIA to stop the job. An
/// error code (E_FAIL) is not: the driver treats it as a failure, and the
/// eSCL driver then leaves its job open, so the scanner stays busy for
/// every later scan.
fn stop_transfer(state: &mut CaptureState, e: Error) -> Error {
    remember(state, e);
    Error::from(HRESULT(1))
}

impl IWiaTransferCallback_Impl for Callback_Impl {
    fn TransferCallback(&self, _: i32, parameters: *const WiaTransferParams) -> Result<()> {
        let page_done = guarded(&self.state, || self.transfer_callback(parameters))?;
        if page_done {
            wait_for_room(&self.state);
        }
        Ok(())
    }
    fn GetNextStream(&self, _: i32, _: &BSTR, _: &BSTR) -> Result<IStream> {
        guarded(&self.state, || self.next_stream())
    }
}

impl Callback_Impl {
    /// True when a page was completed.
    fn transfer_callback(&self, parameters: *const WiaTransferParams) -> Result<bool> {
        if parameters.is_null() {
            return Err(error("Missing scanner progress."));
        }
        let p = unsafe { &*parameters };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = stopped(&state) {
            return Err(stop_transfer(&mut state, e));
        }
        state.activity.touch();
        // The driver's own error: reported through Download's result.
        p.hrErrorStatus.ok()?;
        if p.ulTransferredBytes > MAXIMUM_PAGE_BYTES {
            let e = error("Scanned page exceeded the size limit.");
            return Err(remember(&mut state, e));
        }
        match p.lMessage as u32 {
            WIA_TRANSFER_MSG_END_OF_STREAM => {
                if let Err(e) = finish_page(&mut state) {
                    return Err(remember(&mut state, e));
                }
                return Ok(true);
            }
            WIA_TRANSFER_MSG_STATUS => {
                let _ = state
                    .progress
                    .send(Progress::Percent(p.lPercentComplete.clamp(0, 100)));
            }
            _ => (),
        }
        Ok(false)
    }

    fn next_stream(&self) -> Result<IStream> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let refusal = if let Some(e) = stopped(&state) {
            Some(e)
        } else if state.has_partial_page() {
            Some(error(
                "The driver requested another page before completing the current page.",
            ))
        } else if state.total() >= MAXIMUM_PAGES {
            Some(error(format!("The scan reached {MAXIMUM_PAGES} pages.")))
        } else {
            None
        };
        if let Some(e) = refusal {
            // Only a stop is ended with S_FALSE; the other refusals are errors.
            return Err(if stopped(&state).is_some() {
                stop_transfer(&mut state, e)
            } else {
                remember(&mut state, e)
            });
        }
        state.activity.touch();
        // A driver may ask for streams ahead, then write to the first; handing back the one not yet written keeps
        // its data instead of losing it to a buffer nobody reads.
        if let Some((stream, _)) = &state.stream {
            return Ok(stream.0.clone());
        }
        let (stream, buffer) = stream::create();
        state.stream = Some((stream::SharedStream(stream.clone()), buffer));
        Ok(stream)
    }
}

fn pick<'a>(
    sources: &'a [(Source, IWiaItem2)],
    options: &ScanOptions,
) -> Result<&'a (Source, IWiaItem2)> {
    let choice = &options.source;
    let found = match choice {
        // Two-sided scanning only exists on the feeder, so it is chosen then.
        SourceChoice::Auto if options.duplex => sources
            .iter()
            .find(|(s, _)| s.kind == SourceKind::Feeder && s.duplex)
            .or_else(|| sources.iter().find(|(s, _)| s.kind == SourceKind::Flatbed))
            .or_else(|| sources.first()),
        SourceChoice::Auto => sources
            .iter()
            .find(|(s, _)| s.kind == SourceKind::Flatbed)
            .or_else(|| sources.first()),
        SourceChoice::Flatbed => sources.iter().find(|(s, _)| s.kind == SourceKind::Flatbed),
        SourceChoice::Feeder => sources.iter().find(|(s, _)| s.kind == SourceKind::Feeder),
        // "flatbed" and "feeder" work as IDs on every backend.
        SourceChoice::Id(id) => sources.iter().find(|(s, _)| &s.id == id).or_else(|| {
            let kind = match id.to_ascii_lowercase().as_str() {
                "flatbed" => SourceKind::Flatbed,
                "feeder" => SourceKind::Feeder,
                _ => return None,
            };
            sources.iter().find(|(s, _)| s.kind == kind)
        }),
    };
    found.ok_or_else(|| error("The scanner does not have the requested source."))
}

fn configure(options: &ScanOptions, source: &Source, item: &IWiaItem2) -> Result<()> {
    let storage: IWiaPropertyStorage = item.cast()?;
    if options.duplex && !source.duplex {
        return Err(error(
            "The selected source does not support two-sided scanning.",
        ));
    }
    if source.kind == SourceKind::Feeder {
        let sides = if options.duplex { DUPLEX } else { FRONT_ONLY };
        set_number(
            &storage,
            WIA_IPS_DOCUMENT_HANDLING_SELECT,
            sides as i32,
            "sides",
        )?;
        // 0 = scan every page in the feeder.
        set_number(&storage, WIA_IPS_PAGES, 0, "page count")?;
    }
    configure_image(&storage, options)
}

/// Format, color mode, resolution and scan area: the same for WIA 1 and 2.
pub(crate) fn configure_image(storage: &IWiaPropertyStorage, options: &ScanOptions) -> Result<()> {
    set_format(storage)?;
    set_color(storage, options.color);
    let dpi = options.dpi;
    let axes = [WIA_IPS_XRES, WIA_IPS_YRES];
    let unsupported = || {
        error(format!(
            "The scanner did not accept {dpi} DPI on both axes."
        ))
    };
    for axis in axes {
        require_dpi_support(storage, axis, dpi)?;
    }
    resolution::configure(
        dpi,
        |axis, value| {
            if number(storage, axes[axis])? == value as i32 {
                return Ok(());
            }
            set_number(storage, axes[axis], value as i32, "resolution").map_err(|_| unsupported())
        },
        |axis| {
            number(storage, axes[axis])
                .map(|value| value as u32)
                .map_err(|_| unsupported())
        },
        unsupported,
    )?;
    set_full_area(storage, dpi);
    Ok(())
}

pub fn scan(
    options: &ScanOptions,
    stop: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
    on_page: Option<OnPage<'_>>,
) -> ScanOutcome {
    #[cfg(feature = "twain")]
    if twain::is_twain(&options.device) {
        return twain::scan(options, stop, progress, on_page);
    }
    let activity = Activity::new(options.timeout);
    let mut delivery = Pages::new(on_page).with_activity(activity.clone());
    // The scan's own flag is the current one from the start, so a cancel
    // during the check below is not lost.
    adopt_scan(&stop);
    // Before anything is started: a feeder scan the printer says cannot work.
    if wants_feeder(options) {
        let checked = check_feeder(&options.device);
        if stop.load(Ordering::Acquire) {
            return ScanOutcome {
                error: Some(
                    ScanError::new(crate::common::CANCELLED_MESSAGE)
                        .with_kind(crate::ErrorKind::Cancelled),
                ),
                ..ScanOutcome::default()
            };
        }
        if let Err(error) = checked {
            return ScanOutcome {
                error: Some(error),
                ..ScanOutcome::default()
            };
        }
    }
    let (sender, receiver) = mpsc::channel();
    let state = Arc::new(Mutex::new(CaptureState {
        pages: vec![],
        taken: 0,
        stream: None,
        failure: None,
        activity: activity.clone(),
        timed_out: AtomicBool::new(false),
        stop: stop.clone(),
        color: options.color,
        progress: sender,
        streaming: delivery.is_streaming(),
    }));
    // The driver runs on a thread of its own, which the caller can give up
    // on if the driver stops responding (it may block inside `Download` or
    // `idtGetData` without ever calling back).
    let link = Link::default();
    let guard = link.worker_guard();
    let thread_state = state.clone();
    let thread_options = options.clone();
    let worker = std::thread::Builder::new()
        .name("pagescan-wia".into())
        .spawn(move || {
            let _guard = guard;
            run(&thread_options, &thread_state)
        });
    // When streaming, pages are moved out under the lock and handed over
    // after it is released, so a slow `on_page` never blocks the driver's
    // callback and the state holds only pages not yet handed over (the
    // driver waits once `MAXIMUM_WAITING_PAGES` are waiting).
    let mut handle = |event: Progress| {
        progress(event);
        if matches!(event, Progress::PageDone(_)) && delivery.is_streaming() {
            let (first, fresh) = {
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                let first = state.taken + 1;
                let fresh = std::mem::take(&mut state.pages);
                state.taken += fresh.len();
                (first, fresh)
            };
            delivery.hand_over(first, fresh);
        }
    };
    // A panic in the caller's `on_page` or `progress` leaves this scan behind: stop the driver and count its thread
    // as given up on, or it waits for room for the rest of the process and the device stays busy.
    let _unwind = StopOnUnwind {
        stop: &stop,
        link: &link,
    };
    let mut abandoned = None;
    let result = match worker {
        Err(e) => Err(error(format!("Could not start the scan thread: {e}"))),
        Ok(worker) => {
            let mut watchdog = Watchdog::new(activity.clone());
            while !worker.is_finished() {
                if let Ok(event) = receiver.recv_timeout(std::time::Duration::from_millis(100)) {
                    handle(event);
                }
                let cancelled = stop.load(Ordering::Acquire);
                let now = Instant::now();
                if activity.expired(now) {
                    // The driver's next callback stops on the same reason the watchdog acts on.
                    state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .timed_out
                        .store(true, Ordering::Release);
                }
                if watchdog.check(now, cancelled) == Action::Abandon {
                    debug("the scanner driver did not stop; leaving its thread");
                    // Keep it stopped for good: a scan started later has a
                    // flag of its own and cannot wake this one.
                    stop.store(true, Ordering::Release);
                    link.abandon();
                    abandoned = Some(watchdog.reason(cancelled));
                    break;
                }
            }
            for event in receiver.try_iter() {
                handle(event);
            }
            if abandoned.is_some() {
                Ok(())
            } else {
                worker
                    .join()
                    .unwrap_or_else(|_| Err(error("The scanner thread stopped unexpectedly.")))
            }
        }
    };
    // The driver may still hold the callback, so take the pages out of the
    // shared state instead of unwrapping it.
    let (remaining, first, incomplete, failure) = {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let first = state.taken + 1;
        (
            std::mem::take(&mut state.pages),
            first,
            state.has_partial_page(),
            state.failure.take(),
        )
    };
    delivery.hand_over(first, remaining);
    let captured = delivery.count() > 0;
    let error = match result {
        _ if abandoned.is_some() => Some(ScanError::new(abandoned.unwrap_or_default())),
        // Our own reason for stopping (cancel, timeout, limits, bad page).
        Ok(()) | Err(_) if failure.is_some() => {
            let code = result.err().map(|e| e.code().0 as u32);
            Some(ScanError {
                message: failure.unwrap_or_default(),
                hresult: code.filter(|c| *c != FEEDER_EMPTY_MARKER && *c != FEEDER_JAM_MARKER),
                kind: code.map_or(crate::ErrorKind::Other, kind_of),
            })
        }
        Ok(()) if incomplete => Some(ScanError::new(
            "The scanner ended the transfer with an incomplete page.",
        )),
        Ok(()) if !captured => Some(ScanError::new("The scanner returned no pages.")),
        Ok(()) => None,
        // A feeder that runs out of paper after some pages has finished normally.
        Err(e) if e.code() == WIA_ERROR_PAPER_EMPTY && captured => None,
        Err(e) => Some(scan_error(e)),
    };
    let delivered = delivery.delivered();
    ScanOutcome {
        pages: delivery.into_kept(),
        delivered,
        error,
    }
}

/// Stops a scan the caller is unwinding out of.
struct StopOnUnwind<'a> {
    stop: &'a AtomicBool,
    link: &'a Link,
}

impl Drop for StopOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.stop.store(true, Ordering::Release);
            self.link.abandon();
        }
    }
}

/// Whether the device is the eSCL class driver's.
pub(crate) fn is_escl(device: &str) -> bool {
    pnp::facts(&pnp::imaging_devices(), device).escl
}

/// Whether the printer says paper is still in its feeder.
pub(crate) fn feeder_still_loaded(device: &str) -> bool {
    printer_status_url(device)
        .and_then(|url| crate::common::escl::adf_state(&url))
        .is_some_and(|state| state == crate::common::escl::AdfState::Loaded)
}

/// Whether the options ask for the document feeder (as far as is known
/// before the scanner's sources are read).
pub(crate) fn wants_feeder(options: &ScanOptions) -> bool {
    match &options.source {
        SourceChoice::Feeder => true,
        SourceChoice::Auto => options.duplex,
        SourceChoice::Id(id) => id.eq_ignore_ascii_case("feeder"),
        _ => false,
    }
}

/// The printer's status address, from the eSCL class driver's own record for
/// the scanner (the eSCL node, or the node that shares its container).
fn printer_status_url(device: &str) -> Option<String> {
    let imaging = pnp::imaging_devices();
    let mine = pnp::facts(&imaging, device);
    let root = mine.escl_root.or_else(|| {
        let container = mine.container?;
        imaging.iter().find_map(|d| {
            let facts = pnp::facts(std::slice::from_ref(d), &d.instance_id());
            (facts.container.as_deref() == Some(container.as_str()))
                .then_some(facts.escl_root)
                .flatten()
        })
    })?;
    crate::common::escl::status_host_from_root(&root)
}

/// Refuse a feeder scan the printer says cannot work (an empty feeder, a
/// jam), when it can be asked: the eSCL class driver does not notice an empty
/// feeder, scans the flatbed instead and reports success. Anything unknown,
/// such as a scanner without an eSCL status page, passes.
pub(crate) fn check_feeder(device: &str) -> std::result::Result<(), ScanError> {
    match printer_status_url(device) {
        Some(url) => crate::common::escl::check_feeder(&url),
        None => Ok(()),
    }
}

/// How many times to look again for a device WIA 2.0 does not list (0.7 s apart).
const OPEN_TRIES: usize = 14;

/// Another WIA 2.0 device with the same Plug and Play container as `id`: the
/// WSD twin of an eSCL scanner, or the other way round.
fn wia2_sibling(id: &str) -> Option<String> {
    let imaging = pnp::imaging_devices();
    let mine = pnp::facts(&imaging, id).container?;
    wia2_device_ids()
        .ok()?
        .into_iter()
        .map(|(other, _)| other)
        .find(|other| {
            !other.eq_ignore_ascii_case(id)
                && pnp::facts(&imaging, other)
                    .container
                    .is_some_and(|c| c.eq_ignore_ascii_case(&mine))
        })
}

/// On the scan thread, in its own COM apartment: the whole transfer.
fn run(options: &ScanOptions, state: &Arc<Mutex<CaptureState>>) -> Result<()> {
    let _apartment = Apartment::enter()?;
    let device = BSTR::from(options.device.as_str());
    // Use WIA 2.0 when it can open the device and finds a source;
    // otherwise fall back to WIA 1.0 (for example, eSCL network scanners).
    // WIA 2.0 lists the eSCL device (SWD\Escl\...) and its WSD twin only some
    // of the time (the scanner appears and vanishes for minutes), and answers
    // "no device available" (0x80210015) while its entry is missing. WIA 2.0
    // handles a whole feeder job in one transfer, which WIA 1.0 cannot, so
    // look again for a while, and try the twin (the same Plug and Play
    // container) too, before falling back. An ID that Windows does not know
    // at all is not retried.
    let known = pnp::facts(&pnp::imaging_devices(), &options.device)
        .container
        .is_some();
    // A flatbed scan does not need WIA 2.0, so only a feeder scan waits for it.
    let tries = if known && wants_feeder(options) {
        OPEN_TRIES
    } else {
        0
    };
    let mut opened = 0;
    let mut device = device;
    let mut on_twin = false;
    let wia2 = loop {
        let result = unsafe { manager()?.CreateDevice(0, &device) }
            .and_then(|root| Ok((source_items(&root)?, root)));
        match &result {
            Err(e)
                if e.code().0 as u32 == 0x80210015
                    && opened < tries
                    && stopped(&state.lock().unwrap_or_else(|e| e.into_inner())).is_none() =>
            {
                opened += 1;
                device = match wia2_sibling(&options.device) {
                    Some(other) => {
                        on_twin = true;
                        debug(&format!(
                            "WIA 2.0 does not list {}; trying {other}",
                            options.device
                        ));
                        BSTR::from(other.as_str())
                    }
                    None => BSTR::from(options.device.as_str()),
                };
                std::thread::sleep(Duration::from_millis(700));
            }
            _ => break result,
        }
    };
    let wia2 = match wia2 {
        Ok((sources, root)) if !sources.is_empty() => Some((sources, root)),
        Ok(_) => {
            debug("WIA 2.0 found no sources; using WIA 1.0");
            None
        }
        Err(e) => {
            debug(&format!("WIA 2.0 open failed ({e}); using WIA 1.0"));
            None
        }
    };
    let Some((sources, _root)) = wia2 else {
        return wia1::scan(options, state);
    };
    debug("scanning through WIA 2.0");
    let mut attempt = 0;
    loop {
        let result = (|| {
            let (source, item) = pick(&sources, options)?;
            if source.kind == SourceKind::Feeder
                && !wants_feeder(options)
                && let Err(refusal) = check_feeder(&options.device)
            {
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                state.failure.get_or_insert(refusal.message.clone());
                return Err(Error::new(feeder_marker(refusal.kind), refusal.message));
            }
            configure(options, source, item)?;
            let callback: IWiaTransferCallback = Callback {
                state: state.clone(),
            }
            .into();
            let transfer: IWiaTransfer = item.cast()?;
            unsafe { transfer.Download(0, &callback) }
        })();
        match result {
            // A network scanner answers "busy" (HTTP 503) for several seconds
            // after the last job. Try again, with a growing wait, as long as
            // nothing was scanned yet and nobody has stopped the scan.
            Err(e) if is_busy(&e) && attempt < BUSY_WAITS.len() && !started(state) => {
                debug(&format!(
                    "the scanner is busy; trying again (attempt {attempt})"
                ));
                if !wait_unless_stopped(state, BUSY_WAITS[attempt]) {
                    return Err(e);
                }
                attempt += 1;
            }
            // The twin may lack what was asked of the scanner (the feeder, two
            // sides, a resolution): WIA 1.0 on the device as the caller named
            // it may still do it, as long as nothing was scanned yet.
            Err(e)
                if on_twin
                    && !started(state)
                    && !is_busy(&e)
                    && ![FEEDER_EMPTY_MARKER, FEEDER_JAM_MARKER].contains(&(e.code().0 as u32)) =>
            {
                debug(&format!("WIA 2.0 on the twin failed ({e}); using WIA 1.0"));
                return wia1::scan(options, state);
            }
            other => return other,
        }
    }
}

/// How long to wait before each new try when the scanner says it is busy.
const BUSY_WAITS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(3),
    Duration::from_secs(3),
    Duration::from_secs(3),
];

/// The scanner is busy, as opposed to broken (HTTP 503, or WIA's own code).
fn is_busy(e: &Error) -> bool {
    matches!(e.code().0 as u32, 0x801901F7 | 0x80210006)
}

/// Whether any page (or part of one) has arrived.
fn started(state: &Arc<Mutex<CaptureState>>) -> bool {
    let state = state.lock().unwrap_or_else(|e| e.into_inner());
    state.total() > 0 || state.has_partial_page()
}

/// Sleep for `wait` in short steps; false if the scan was stopped meanwhile.
fn wait_unless_stopped(state: &Arc<Mutex<CaptureState>>, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if stopped(&state.lock().unwrap_or_else(|e| e.into_inner())).is_some() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Private HRESULTs (customer bit set) that carry a feeder refusal from the
/// scan thread to the outcome, since the thread can only return an `Error`.
const FEEDER_EMPTY_MARKER: u32 = 0xA0F0_E001;
const FEEDER_JAM_MARKER: u32 = 0xA0F0_E002;

pub(crate) fn feeder_marker(kind: crate::ErrorKind) -> HRESULT {
    HRESULT(match kind {
        crate::ErrorKind::FeederJam => FEEDER_JAM_MARKER,
        _ => FEEDER_EMPTY_MARKER,
    } as i32)
}

/// What kind of failure a WIA code (or one of the markers above) is.
fn kind_of(code: u32) -> crate::ErrorKind {
    match code {
        0x80210003 | FEEDER_EMPTY_MARKER => crate::ErrorKind::FeederEmpty,
        0x80210002 | FEEDER_JAM_MARKER => crate::ErrorKind::FeederJam,
        // WIA_S_NO_DEVICE_AVAILABLE, explained as `NOT_FOUND`.
        0x80210015 => crate::ErrorKind::NotFound,
        _ => crate::ErrorKind::Other,
    }
}

fn scan_error(e: Error) -> ScanError {
    let code = e.code().0 as u32;
    ScanError {
        message: explain(&e),
        hresult: (code != FEEDER_EMPTY_MARKER && code != FEEDER_JAM_MARKER).then_some(code),
        kind: kind_of(code),
    }
}

pub(crate) fn explain(e: &Error) -> String {
    match e.code().0 as u32 {
        0x80210002 => "The scanner reported a paper jam.".into(),
        0x80210003 => "The document feeder is empty.".into(),
        0x801901F7 => "The scanner is busy. Wait a few seconds and try again.".into(),
        0x80210006 => "The scanner is busy. Close other scanning programs and try again.".into(),
        // WIA_S_NO_DEVICE_AVAILABLE: what a device ID that matches no scanner gives.
        0x80210015 => crate::NOT_FOUND.into(),
        0x80210005 | 0x8021000a => {
            "The scanner is unavailable. Check its power and connection.".into()
        }
        0x80210016 => "The scanner cover is open.".into(),
        _ => {
            let message = e.message();
            if message.is_empty() {
                format!("Scanner error 0x{:08X}.", e.code().0 as u32)
            } else {
                message
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_in_the_callers_code_stops_the_driver() {
        let stop = AtomicBool::new(false);
        let link = Link::default();
        {
            let _unwind = StopOnUnwind {
                stop: &stop,
                link: &link,
            };
        }
        assert!(
            !stop.load(Ordering::Acquire),
            "a scan that returns normally isn't stopped"
        );
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _unwind = StopOnUnwind {
                stop: &stop,
                link: &link,
            };
            panic!("on_page failed");
        }));
        assert!(caught.is_err());
        assert!(stop.load(Ordering::Acquire), "the driver is told to stop");
    }
    use std::time::Duration;

    #[test]
    fn pages_handed_over_count_for_numbering_but_not_for_memory() {
        let (sender, receiver) = mpsc::channel();
        let mut state = CaptureState {
            pages: vec![],
            taken: 3,
            stream: None,
            failure: None,
            activity: Activity::new(Duration::from_secs(5)),
            timed_out: AtomicBool::new(false),
            stop: Arc::default(),
            color: ColorMode::Gray,
            progress: sender,
            streaming: false,
        };
        add_page(&mut state, DynamicImage::new_luma8(2, 2)).unwrap();
        assert_eq!(state.total(), 4);
        assert_eq!(state.pages.len(), 1);
        assert!(matches!(receiver.try_recv(), Ok(Progress::PageDone(4))));
    }

    #[test]
    fn a_stream_asked_for_ahead_keeps_its_data_and_a_sized_but_unwritten_one_is_no_page() {
        let (sender, _receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(CaptureState {
            pages: vec![],
            taken: 0,
            stream: None,
            failure: None,
            activity: Activity::new(Duration::from_secs(5)),
            timed_out: AtomicBool::new(false),
            stop: Arc::default(),
            color: ColorMode::Gray,
            progress: sender,
            streaming: false,
        }));
        let callback: IWiaTransferCallback = Callback {
            state: state.clone(),
        }
        .into();
        // Sized but never written, as some drivers do before they find the tray empty.
        let sized = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
        unsafe { sized.SetSize(4096) }.unwrap();
        assert!(!state.lock().unwrap().has_partial_page());
        // Asked for twice, then written to the first.
        let second = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
        assert_eq!(sized, second, "the unwritten stream is handed back");
        let mut bmp = std::io::Cursor::new(Vec::new());
        DynamicImage::new_rgb8(2, 3)
            .write_to(&mut bmp, image::ImageFormat::Bmp)
            .unwrap();
        unsafe { sized.SetSize(0) }.unwrap();
        unsafe {
            sized
                .Write(
                    bmp.get_ref().as_ptr().cast(),
                    bmp.get_ref().len() as u32,
                    None,
                )
                .ok()
                .unwrap();
        }
        let end = WiaTransferParams {
            lMessage: WIA_TRANSFER_MSG_END_OF_STREAM as i32,
            ..Default::default()
        };
        unsafe { callback.TransferCallback(0, &end) }.unwrap();
        assert_eq!(
            state.lock().unwrap().pages.len(),
            1,
            "the page written to the first stream arrives"
        );
    }

    #[test]
    fn callback_collects_ordered_pages_and_rejects_partial_page() {
        let (sender, receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(CaptureState {
            pages: vec![],
            taken: 0,
            stream: None,
            failure: None,
            activity: Activity::new(Duration::from_secs(5)),
            timed_out: AtomicBool::new(false),
            stop: Arc::default(),
            color: ColorMode::Gray,
            progress: sender,
            streaming: false,
        }));
        let callback: IWiaTransferCallback = Callback {
            state: state.clone(),
        }
        .into();
        let mut bmp = std::io::Cursor::new(Vec::new());
        DynamicImage::new_rgb8(2, 3)
            .write_to(&mut bmp, image::ImageFormat::Bmp)
            .unwrap();
        let end = WiaTransferParams {
            lMessage: WIA_TRANSFER_MSG_END_OF_STREAM as i32,
            ..Default::default()
        };
        for _ in 0..2 {
            let stream = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
            unsafe {
                stream
                    .Write(
                        bmp.get_ref().as_ptr().cast(),
                        bmp.get_ref().len() as u32,
                        None,
                    )
                    .ok()
                    .unwrap();
            }
            // Part of a page is written: asking for another stream now is
            // refused (an unwritten stream, by contrast, is handed back).
            assert!(unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.is_err());
            unsafe { callback.TransferCallback(0, &end) }.unwrap();
        }
        {
            let state = state.lock().unwrap();
            assert_eq!(state.pages.len(), 2);
            assert!(matches!(state.pages[0], DynamicImage::ImageLuma8(_)));
            assert_eq!((state.pages[1].width(), state.pages[1].height()), (2, 3));
        }
        // The early second request above was refused, and its reason kept.
        let refused = state.lock().unwrap().failure.take().unwrap();
        assert!(refused.contains("another page"), "{refused}");
        let stream = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
        unsafe {
            stream
                .Write(b"broken".as_ptr().cast(), 6, None)
                .ok()
                .unwrap();
        }
        assert!(unsafe { callback.TransferCallback(0, &end) }.is_err());
        assert_eq!(state.lock().unwrap().pages.len(), 2);
        // The reason survives even though the error itself goes to the driver.
        let failure = state.lock().unwrap().failure.clone().unwrap();
        assert!(failure.contains("scanned page"), "{failure}");
        let done: Vec<_> = receiver
            .try_iter()
            .filter_map(|p| match p {
                Progress::PageDone(n) => Some(n),
                _ => None,
            })
            .collect();
        assert_eq!(done, vec![1, 2]);
    }

    fn waiting_state(
        pages: usize,
        streaming: bool,
        activity: Activity,
    ) -> Arc<Mutex<CaptureState>> {
        let (sender, _) = mpsc::channel();
        Arc::new(Mutex::new(CaptureState {
            pages: (0..pages).map(|_| DynamicImage::new_luma8(1, 1)).collect(),
            taken: 0,
            stream: None,
            failure: None,
            activity,
            timed_out: AtomicBool::new(false),
            stop: Arc::default(),
            color: ColorMode::Gray,
            progress: sender,
            streaming,
        }))
    }

    #[test]
    fn a_streaming_driver_waits_while_pages_pile_up_until_the_caller_takes_them() {
        let later = || Activity::new(Duration::from_secs(30));
        let state = waiting_state(MAXIMUM_WAITING_PAGES, true, later());
        let taker = {
            let state = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                state.lock().unwrap().pages.clear();
            })
        };
        let started = Instant::now();
        wait_for_room(&state);
        assert!(started.elapsed() >= Duration::from_millis(150));
        taker.join().unwrap();
        // Room already, a plain scan that keeps every page, or a scan that is
        // stopping: no wait.
        let started = Instant::now();
        wait_for_room(&waiting_state(MAXIMUM_WAITING_PAGES - 1, true, later()));
        wait_for_room(&waiting_state(10, false, later()));
        wait_for_room(&waiting_state(10, true, Activity::new(Duration::ZERO)));
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn a_panic_in_a_driver_callback_becomes_an_error_that_keeps_its_reason() {
        let state = waiting_state(0, false, Activity::new(Duration::from_secs(5)));
        assert_eq!(guarded(&state, || Ok(3)).unwrap(), 3);
        let result: Result<()> = guarded(&state, || {
            let _held = state.lock().unwrap();
            panic!("decoder bug")
        });
        assert!(result.is_err());
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(state.stop.load(Ordering::Acquire), "the scan is stopped");
        assert_eq!(
            state.failure.as_deref(),
            Some("The scanned page could not be read.")
        );
    }

    #[test]
    fn a_driver_kept_waiting_for_the_caller_does_not_time_out() {
        // The timeout is shorter than the caller's delay, yet the driver
        // keeps waiting for room: its waiting is not silence.
        let state = waiting_state(
            MAXIMUM_WAITING_PAGES,
            true,
            Activity::new(Duration::from_millis(300)),
        );
        let taker = {
            let state = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                state.lock().unwrap().pages.clear();
            })
        };
        let started = Instant::now();
        wait_for_room(&state);
        assert!(started.elapsed() >= Duration::from_millis(800));
        taker.join().unwrap();
    }

    #[test]
    fn a_silent_driver_times_out_but_one_that_calls_back_does_not() {
        let state = waiting_state(0, false, Activity::new(Duration::from_millis(200)));
        std::thread::sleep(Duration::from_millis(120));
        state.lock().unwrap().activity.touch();
        std::thread::sleep(Duration::from_millis(120));
        // 240 ms in, but only 120 ms since the driver last called back.
        assert!(stopped(&state.lock().unwrap()).is_none());
        std::thread::sleep(Duration::from_millis(150));
        let reason = stopped(&state.lock().unwrap()).unwrap();
        assert!(explain(&reason).contains("timed out"));
    }

    #[test]
    fn a_timeout_once_seen_stays_the_reason_after_the_clock_is_touched() {
        let state = waiting_state(0, false, Activity::new(Duration::from_millis(50)));
        std::thread::sleep(Duration::from_millis(100));
        let state = state.lock().unwrap();
        assert!(explain(&stopped(&state).unwrap()).contains("timed out"));
        // The caller taking a page touches the clock; the driver must still see the timeout it already acted on.
        state.activity.touch();
        let reason = stopped(&state).expect("still stopped");
        assert!(
            explain(&reason).contains("timed out"),
            "{}",
            explain(&reason)
        );
    }

    #[test]
    fn a_new_scan_does_not_wake_one_that_was_given_up_on() {
        // The abandoned scan's flag is set; starting another scan gives the
        // new one a flag of its own and leaves the old one alone.
        let old = begin_scan();
        let abandoned = waiting_state(0, false, Activity::new(Duration::from_secs(60)));
        abandoned.lock().unwrap().stop = old.clone();
        old.store(true, Ordering::Release);
        let new = begin_scan();
        assert!(!new.load(Ordering::Acquire));
        assert!(old.load(Ordering::Acquire));
        assert!(stopped(&abandoned.lock().unwrap()).is_some());
        // Cancel reaches the current scan only.
        let other = begin_scan();
        cancel();
        assert!(other.load(Ordering::Acquire));
        assert!(!new.load(Ordering::Acquire));
    }

    #[test]
    fn a_stream_the_driver_asked_for_but_never_wrote_is_not_a_page() {
        let state = waiting_state(0, false, Activity::new(Duration::from_secs(60)));
        let callback: IWiaTransferCallback = Callback {
            state: state.clone(),
        }
        .into();
        let end = WiaTransferParams {
            lMessage: WIA_TRANSFER_MSG_END_OF_STREAM as i32,
            ..Default::default()
        };
        // The driver asks for the next sheet's stream, then ends the run.
        let _ = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
        assert!(!state.lock().unwrap().has_partial_page());
        // A second request is fine: nothing was in progress.
        let _ = unsafe { callback.GetNextStream(0, &BSTR::new(), &BSTR::new()) }.unwrap();
        unsafe { callback.TransferCallback(0, &end) }.unwrap();
        let state = state.lock().unwrap();
        assert!(state.pages.is_empty());
        assert!(!state.has_partial_page());
        assert!(state.failure.is_none());
    }
}
