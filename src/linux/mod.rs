//! Linux backend: SANE, loaded at run time (see `ffi.rs` for the safety
//! rules). Works with any SANE backend, including sane-airscan for network
//! (eSCL/WSD) scanners and the `test` backend used in CI.
//!
//! SANE is not reentrant, so every operation holds [`OPERATION`] from
//! `sane_init` to `sane_exit`, and runs on the calling thread.
mod ffi;
mod frame;
mod sources;

use crate::{
    ColorMode, Device, MAXIMUM_PAGES, Progress, ScanError, ScanOptions, ScanOutcome, Source,
    SourceKind, common::delivery::Delivery, decode, output, resolution,
};
use ffi::{Api, SANE_Handle, SANE_Int, SANE_Option_Descriptor, SANE_Parameters, SANE_Word};
use image::DynamicImage;
use std::{
    ffi::{CString, c_void},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

static OPERATION: Mutex<()> = Mutex::new(());
static CANCELLED: AtomicBool = AtomicBool::new(false);
/// The open device of the running scan, so [`cancel`] can reach it. Held
/// while calling `sane_cancel` and while closing, so it is never used after
/// `sane_close`.
static ACTIVE: Mutex<Option<usize>> = Mutex::new(None);

/// Most options and list entries read from one device.
const MAXIMUM_OPTIONS: SANE_Int = 1000;
const MAXIMUM_LIST: usize = 256;
const MAXIMUM_DEVICES: usize = 256;

pub fn cancel() {
    CANCELLED.store(true, Ordering::Release);
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(handle), Ok(api)) = (*active, ffi::api()) {
        // SAFETY: the handle is open (ACTIVE is cleared before sane_close,
        // under this lock), and sane_cancel may be called asynchronously.
        unsafe { (api.cancel)(handle as SANE_Handle) };
    }
}

/// `sane_init` for the length of one operation; `sane_exit` on drop.
struct Session<'a> {
    api: &'a Api,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl<'a> Session<'a> {
    fn start(api: &'a Api) -> Result<Self, ScanError> {
        let guard = OPERATION.lock().unwrap_or_else(|e| e.into_inner());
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
        Ok(Self { api, _guard: guard })
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: every handle opened in this session is closed first
        // (`Handle` borrows the session).
        unsafe { (self.api.exit)() };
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
            return Err(ScanError::new(if status == ffi::STATUS_INVAL {
                "The scanner was not found. Run \"pagescan list\" to see device IDs.".into()
            } else {
                ffi::explain(status)
            }));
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
        // Multi-word options take a whole array; only the first word is set.
        let words = (usize::try_from(info.size).unwrap_or(4) / 4).clamp(1, 1024);
        let mut buffer = vec![value; words];
        self.control(index, buffer.as_mut_ptr().cast(), &info)
    }

    fn get_word(&self, name: &str) -> Option<SANE_Word> {
        let (index, info) = self.find(name)?;
        let words = (usize::try_from(info.size).unwrap_or(4) / 4).clamp(1, 1024);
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

fn device_sources(session: &Session, name: &str) -> Result<Vec<Source>, ScanError> {
    let handle = Handle::open(session, name)?;
    Ok(sources::sources(&source_names(&handle)))
}

pub fn devices() -> Result<Vec<Device>, ScanError> {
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
    Ok(found
        .into_iter()
        .map(|(id, name)| match device_sources(&session, &id) {
            Ok(sources) => Device {
                id,
                name,
                sources,
                error: None,
            },
            Err(e) => Device {
                id,
                name,
                sources: vec![],
                error: Some(e.message),
            },
        })
        .collect())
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

pub fn scan(
    options: &ScanOptions,
    mut progress: impl FnMut(Progress),
    on_page: impl FnMut(usize, &DynamicImage),
) -> ScanOutcome {
    let mut pages = vec![];
    let mut delivery = Delivery::new(on_page);
    let result = scan_into(options, &mut pages, &mut progress, &mut delivery);
    delivery.catch_up(&pages);
    let error = match result {
        Ok(()) if pages.is_empty() => Some(ScanError::new("The scanner returned no pages.")),
        Ok(()) => None,
        Err(e) => Some(e),
    };
    ScanOutcome { pages, error }
}

fn stop_reason(deadline: Instant) -> Option<ScanError> {
    if CANCELLED.load(Ordering::Acquire) {
        Some(ScanError::new("The scan was cancelled."))
    } else if Instant::now() >= deadline {
        Some(ScanError::new("The scan timed out."))
    } else {
        None
    }
}

fn scan_into<F: FnMut(usize, &DynamicImage)>(
    options: &ScanOptions,
    pages: &mut Vec<DynamicImage>,
    progress: &mut impl FnMut(Progress),
    delivery: &mut Delivery<F>,
) -> Result<(), ScanError> {
    let deadline = crate::deadline(options.timeout);
    let api = ffi::api()?;
    let session = Session::start(api)?;
    // Cleared only once this scan holds the SANE lock, so a cancel meant for
    // a scan still running is not lost or carried over.
    CANCELLED.store(false, Ordering::Release);
    let handle = Handle::open(&session, &options.device)?;
    let names = source_names(&handle);
    let feeder = configure(&handle, options, &names)?;
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.raw as usize);
    if let Some(reason) = stop_reason(deadline) {
        return Err(reason);
    }
    loop {
        // SAFETY: the handle is open.
        let status = unsafe { (api.start)(handle.raw) };
        match status {
            ffi::STATUS_GOOD => {}
            // A feeder that runs out after some pages has finished normally.
            ffi::STATUS_NO_DOCS if feeder && !pages.is_empty() => return Ok(()),
            ffi::STATUS_CANCELLED => {
                return Err(
                    stop_reason(deadline).unwrap_or_else(|| ScanError::new(ffi::explain(status)))
                );
            }
            _ => return Err(ScanError::new(ffi::explain(status))),
        }
        let page = read_page(&handle, deadline, progress)?;
        let page = output::normalize(page, options.color);
        decode::check_total(pages, &page).map_err(ScanError::new)?;
        pages.push(page);
        progress(Progress::PageDone(pages.len()));
        delivery.catch_up(pages);
        if !feeder {
            return Ok(());
        }
        if pages.len() >= MAXIMUM_PAGES {
            return Err(ScanError::new(format!(
                "The scan reached {MAXIMUM_PAGES} pages."
            )));
        }
        if let Some(reason) = stop_reason(deadline) {
            return Err(reason);
        }
    }
}

/// Read one page (one frame) after a successful `sane_start`.
fn read_page(
    handle: &Handle,
    deadline: Instant,
    progress: &mut impl FnMut(Progress),
) -> Result<DynamicImage, ScanError> {
    let parameters = handle.parameters()?;
    let layout = frame::Layout::check(&parameters).map_err(ScanError::new)?;
    let limit = layout.byte_limit();
    let mut data: Vec<u8> = Vec::with_capacity(usize::try_from(limit.min(64 << 20)).unwrap_or(0));
    let mut buffer = vec![0u8; 256 * 1024];
    let mut last_percent = -1;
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
                if data.len() as u64 + length as u64 > limit {
                    return Err(ScanError::new(
                        "The scanner sent more data than the page can hold.",
                    ));
                }
                data.extend_from_slice(&buffer[..length]);
                if limit > 0 && layout.lines.is_some() {
                    let percent = (data.len() as u64 * 100 / limit) as i32;
                    if percent != last_percent {
                        last_percent = percent;
                        progress(Progress::Percent(percent.clamp(0, 100)));
                    }
                }
            }
            ffi::STATUS_EOF => break,
            ffi::STATUS_CANCELLED => {
                return Err(
                    stop_reason(deadline).unwrap_or_else(|| ScanError::new(ffi::explain(status)))
                );
            }
            _ => return Err(ScanError::new(ffi::explain(status))),
        }
        if let Some(reason) = stop_reason(deadline) {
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
    let chosen = sources::choose(names, &options.source, options.duplex).map_err(ScanError::new)?;
    if let Some(name) = &chosen.name {
        handle.set_string("source", name)?;
    }
    set_mode(handle, options.color);
    set_resolution(handle, options.dpi)?;
    set_full_area(handle);
    Ok(chosen.kind == SourceKind::Feeder)
}

fn set_mode(handle: &Handle, color: ColorMode) {
    let Some((_, info)) = handle.find("mode") else {
        return;
    };
    let wanted: &[&str] = match color {
        ColorMode::Color => &["color", "colour", "24bit color", "rgb"],
        ColorMode::Gray => &["gray", "grayscale", "grey", "greyscale", "8bit gray"],
    };
    let value = info
        .strings
        .iter()
        .find(|s| wanted.contains(&s.to_lowercase().as_str()))
        .or_else(|| {
            let key = if color == ColorMode::Color {
                "colo"
            } else {
                "gr"
            };
            info.strings.iter().find(|s| s.to_lowercase().contains(key))
        });
    // Pages are converted to the requested mode afterwards anyway, so a
    // scanner without a matching mode still works.
    if let Some(value) = value
        && let Err(e) = handle.set_string("mode", value)
    {
        crate::debug(&format!("could not set mode {value}: {e}"));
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
