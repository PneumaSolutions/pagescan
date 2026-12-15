//! Python bindings for `pagescan` (PyO3, abi3).
//!
//! Every call that can block (listing scanners, scanning, encoding and saving
//! pages) releases the GIL with [`Python::detach`] (called `allow_threads`
//! before PyO3 0.26), so other Python threads keep running. The callbacks
//! take the GIL again for as long as they run. The calls stay blocking, so
//! a GUI app must not make them from its UI thread. Which thread to use
//! depends on the platform:
//!
//! * Windows and Linux: make `scan` and `list_scanners` from a worker thread.
//! * macOS: `scan` must START on the main thread (ImageCaptureCore delivers
//!   its callbacks there; a call from another thread is refused). Releasing
//!   the GIL is fine: toolkit event handlers re-take it. Only `list_scanners`
//!   may run from a worker thread, and the main thread must then be running
//!   its run loop.
//!
//! The compiled module is `pagescan._native`; `python/pagescan/__init__.py`
//! re-exports it as `pagescan`.

use std::{path::PathBuf, sync::Mutex, time::Duration};

use image::DynamicImage;
use pagescan_core as core;
use pyo3::{
    create_exception,
    exceptions::{PyException, PyTypeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyList},
};

create_exception!(
    pagescan,
    PagescanError,
    PyException,
    "Base class of every error pagescan raises on its own."
);
create_exception!(
    pagescan,
    ScanError,
    PagescanError,
    "A scanner or driver error. `pages` and `delivered` hold what was scanned before it."
);
create_exception!(
    pagescan,
    SaneMissingError,
    ScanError,
    "Linux: the SANE library is not installed, so no scanner can be used."
);

/// Longest accepted timeout, in seconds (one day).
const MAXIMUM_TIMEOUT_SECONDS: f64 = 86_400.0;

/// Put what was scanned so far on an exception raised from a callback, as
/// `ScanError` has it. An attribute the exception already has is left alone.
fn attach_progress(py: Python<'_>, error: &PyErr, pages: Vec<Page>, delivered: usize) {
    let value = error.value(py);
    if !value.hasattr("pages").unwrap_or(true) {
        let _ = value.setattr("pages", pages);
    }
    if !value.hasattr("delivered").unwrap_or(true) {
        let _ = value.setattr("delivered", delivered);
    }
}

fn scan_error(py: Python<'_>, error: core::ScanError, pages: Vec<Page>, delivered: usize) -> PyErr {
    let sane_missing = error.kind == core::ErrorKind::SaneMissing;
    let err = if sane_missing {
        SaneMissingError::new_err(error.message.clone())
    } else {
        ScanError::new_err(error.message.clone())
    };
    let value = err.value(py);
    // Setting a plain attribute on a fresh exception instance cannot fail.
    let _ = value.setattr("hresult", error.hresult);
    let _ = value.setattr("code", error.kind.code());
    let _ = value.setattr("delivered", delivered);
    let _ = value.setattr("pages", pages);
    err
}

/// A paper source on a scanner.
#[pyclass(frozen, module = "pagescan")]
#[derive(Clone)]
struct Source {
    #[pyo3(get)]
    id: String,
    /// `"flatbed"` or `"feeder"` (`"unknown"` for a kind this version does
    /// not know).
    #[pyo3(get)]
    kind: &'static str,
    #[pyo3(get)]
    duplex: bool,
}

#[pymethods]
impl Source {
    fn __repr__(&self) -> String {
        format!(
            "Source(id={:?}, kind={:?}, duplex={})",
            self.id,
            self.kind,
            if self.duplex { "True" } else { "False" }
        )
    }
}

/// A scanner.
#[pyclass(frozen, module = "pagescan")]
#[derive(Clone)]
struct Device {
    #[pyo3(get)]
    id: String,
    #[pyo3(get)]
    name: String,
    /// Why the sources could not be read, or `None`.
    #[pyo3(get)]
    error: Option<String>,
    sources: Vec<Source>,
}

#[pymethods]
impl Device {
    #[getter]
    fn sources(&self) -> Vec<Source> {
        self.sources.clone()
    }

    fn __repr__(&self) -> String {
        format!("Device(id={:?}, name={:?})", self.id, self.name)
    }
}

fn kind_name(kind: core::SourceKind) -> &'static str {
    match kind {
        core::SourceKind::Flatbed => "flatbed",
        core::SourceKind::Feeder => "feeder",
        core::SourceKind::Camera => "camera",
        _ => "unknown",
    }
}

impl From<core::Device> for Device {
    fn from(device: core::Device) -> Self {
        Self {
            id: device.id,
            name: device.name,
            error: device.error,
            sources: device
                .sources
                .into_iter()
                .map(|s| Source {
                    id: s.id,
                    kind: kind_name(s.kind),
                    duplex: s.duplex,
                })
                .collect(),
        }
    }
}

/// One scanned page, decoded.
#[pyclass(frozen, module = "pagescan")]
struct Page {
    image: DynamicImage,
}

#[pymethods]
impl Page {
    #[getter]
    fn width(&self) -> u32 {
        self.image.width()
    }

    #[getter]
    fn height(&self) -> u32 {
        self.image.height()
    }

    /// `"RGB"` (8-bit color) or `"L"` (8-bit gray).
    #[getter]
    fn mode(&self) -> &'static str {
        match self.image {
            DynamicImage::ImageLuma8(_) => "L",
            _ => "RGB",
        }
    }

    /// The raw pixels, row by row, one byte per channel.
    fn tobytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.image.as_bytes())
    }

    /// The page as a PNG file.
    fn to_png<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let encoded = py.detach(|| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            self.image
                .write_to(&mut bytes, image::ImageFormat::Png)
                .map(|()| bytes.into_inner())
        });
        let encoded = encoded.map_err(|e| PagescanError::new_err(e.to_string()))?;
        Ok(PyBytes::new(py, &encoded))
    }

    /// The page as a JPEG file, tagged with `dpi`.
    #[pyo3(signature = (dpi = 300))]
    fn to_jpeg<'py>(&self, py: Python<'py>, dpi: u32) -> PyResult<Bound<'py, PyBytes>> {
        let encoded = py
            .detach(|| core::output::jpeg(&self.image, dpi))
            .map_err(|e| PagescanError::new_err(e.to_string()))?;
        Ok(PyBytes::new(py, &encoded))
    }

    fn __repr__(&self) -> String {
        format!(
            "Page({}x{}, {})",
            self.image.width(),
            self.image.height(),
            self.mode()
        )
    }
}

/// A progress event from a running scan.
#[pyclass(frozen, module = "pagescan")]
struct Progress {
    /// `"percent"`, `"page_done"` or `"receiving"`.
    #[pyo3(get)]
    kind: &'static str,
    /// The percent (0 to 100) or the 1-based page number; `None` for
    /// `"receiving"`.
    #[pyo3(get)]
    value: Option<i64>,
}

#[pymethods]
impl Progress {
    fn __repr__(&self) -> String {
        match self.value {
            Some(v) => format!("Progress({:?}, {v})", self.kind),
            None => format!("Progress({:?})", self.kind),
        }
    }
}

impl From<core::Progress> for Progress {
    fn from(progress: core::Progress) -> Self {
        match progress {
            core::Progress::Percent(p) => Self {
                kind: "percent",
                value: Some(i64::from(p)),
            },
            core::Progress::PageDone(n) => Self {
                kind: "page_done",
                value: Some(i64::try_from(n).unwrap_or(i64::MAX)),
            },
            core::Progress::Receiving => Self {
                kind: "receiving",
                value: None,
            },
            _ => Self {
                kind: "unknown",
                value: None,
            },
        }
    }
}

/// What a finished scan produced.
#[pyclass(frozen, module = "pagescan")]
struct ScanResult {
    pages: Vec<Py<Page>>,
    /// Pages handed to `on_page` instead of being kept in `pages`.
    #[pyo3(get)]
    delivered: usize,
}

#[pymethods]
impl ScanResult {
    #[getter]
    fn pages<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, self.pages.iter().map(|p| p.clone_ref(py)))
    }

    #[getter]
    fn page_count(&self) -> usize {
        self.pages.len() + self.delivered
    }

    fn __repr__(&self) -> String {
        format!(
            "ScanResult(pages={}, delivered={})",
            self.pages.len(),
            self.delivered
        )
    }
}

/// List scanners and their sources. Blocks; releases the GIL. A GUI app
/// should call it from a worker thread. That works on every platform: on
/// macOS the work is handed to the main thread, which must be running its run
/// loop.
#[pyfunction]
fn list_scanners(py: Python<'_>) -> PyResult<Vec<Device>> {
    match py.detach(core::list_scanners) {
        Ok(devices) => Ok(devices.into_iter().map(Device::from).collect()),
        Err(e) => Err(scan_error(py, e, Vec::new(), 0)),
    }
}

fn parse_source(source: &str) -> core::SourceChoice {
    match source {
        "auto" => core::SourceChoice::Auto,
        "flatbed" => core::SourceChoice::Flatbed,
        "feeder" => core::SourceChoice::Feeder,
        id => core::SourceChoice::Id(id.to_owned()),
    }
}

fn build_options(
    device: String,
    source: &str,
    dpi: u32,
    color: &str,
    duplex: bool,
    timeout: f64,
    app_events: bool,
) -> PyResult<core::ScanOptions> {
    let mut options = core::ScanOptions::new(device);
    options.source = parse_source(source);
    options.dpi = dpi;
    options.color = match color {
        "color" => core::ColorMode::Color,
        "gray" | "grey" => core::ColorMode::Gray,
        other => {
            return Err(PyValueError::new_err(format!(
                "color must be \"color\" or \"gray\", not {other:?}"
            )));
        }
    };
    options.duplex = duplex;
    options.timeout = parse_timeout(timeout)?;
    options.app_events = app_events;
    Ok(options)
}

fn parse_timeout(seconds: f64) -> PyResult<Duration> {
    if seconds.is_finite() && seconds > 0.0 && seconds <= MAXIMUM_TIMEOUT_SECONDS {
        Ok(Duration::from_secs_f64(seconds))
    } else {
        Err(PyValueError::new_err(format!(
            "timeout must be more than 0 and at most {MAXIMUM_TIMEOUT_SECONDS} seconds"
        )))
    }
}

/// Scan pages. Blocks until the scan ends; releases the GIL meanwhile.
///
/// Threads: on Windows and Linux, a GUI app calls this from a worker thread.
/// On macOS it must START on the main thread (a call from another thread is
/// refused); the GIL is released while it waits, so toolkit handlers that run
/// meanwhile (with `app_events=True`) can take it. Only one scan runs at a
/// time: a second one is refused with a `ScanError`.
///
/// `on_page(number, page)` and `on_progress(event)`, when given, are called
/// on the calling thread, with the GIL held, while the scan runs. An
/// exception from either one (or Ctrl-C) cancels the scan and is raised from
/// here. With `on_page`, pages are handed over and not kept.
#[pyfunction]
#[pyo3(signature = (
    device,
    *,
    source = "auto",
    dpi = 300,
    color = "color",
    duplex = false,
    timeout = 900.0,
    app_events = false,
    on_page = None,
    on_progress = None,
))]
#[allow(clippy::too_many_arguments)]
fn scan(
    py: Python<'_>,
    device: String,
    source: &str,
    dpi: u32,
    color: &str,
    duplex: bool,
    timeout: f64,
    app_events: bool,
    on_page: Option<Py<PyAny>>,
    on_progress: Option<Py<PyAny>>,
) -> PyResult<ScanResult> {
    let options = build_options(device, source, dpi, color, duplex, timeout, app_events)?;
    for (name, callback) in [("on_page", &on_page), ("on_progress", &on_progress)] {
        if let Some(callback) = callback
            && !callback.bind(py).is_callable()
        {
            return Err(PyTypeError::new_err(format!("{name} must be callable")));
        }
    }

    // The first exception a callback raised. Both callbacks run on this
    // thread, one at a time; the Mutex is only there to satisfy the closures'
    // Send bound.
    let failure: Mutex<Option<PyErr>> = Mutex::new(None);
    let fail = |error: PyErr| {
        let mut slot = failure.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(error);
        }
        core::cancel();
    };
    let failed = || failure.lock().unwrap_or_else(|e| e.into_inner()).is_some();

    let progress = |event: core::Progress| {
        if failed() {
            return;
        }
        Python::attach(|py| {
            // Lets Ctrl-C stop a scan whose caller has no callbacks.
            let result = py.check_signals().and_then(|()| match &on_progress {
                Some(callback) => callback.call1(py, (Progress::from(event),)).map(|_| ()),
                None => Ok(()),
            });
            if let Err(e) = result {
                fail(e);
            }
        });
    };

    let outcome = if on_page.is_some() {
        py.detach(|| {
            core::scan_with_pages(&options, progress, |number, image| {
                if failed() {
                    return;
                }
                Python::attach(|py| {
                    let result = Py::new(py, Page { image }).and_then(|page| match &on_page {
                        Some(callback) => callback.call1(py, (number, page)).map(|_| ()),
                        None => Ok(()),
                    });
                    if let Err(e) = result {
                        fail(e);
                    }
                });
            })
        })
    } else {
        py.detach(|| core::scan(&options, progress))
    };

    let delivered = outcome.delivered;
    let pages = outcome
        .pages
        .into_iter()
        .map(|image| Page { image })
        .collect::<Vec<_>>();
    if let Some(error) = failure.into_inner().unwrap_or_else(|e| e.into_inner()) {
        attach_progress(py, &error, pages, delivered);
        return Err(error);
    }
    match outcome.error {
        Some(error) => Err(scan_error(py, error, pages, delivered)),
        None => {
            let pages = pages
                .into_iter()
                .map(|p| Py::new(py, p))
                .collect::<PyResult<Vec<_>>>()?;
            Ok(ScanResult { pages, delivered })
        }
    }
}

/// Ask a running scan to stop; the pages finished so far are kept. Does not
/// block, and may be called from any thread.
#[pyfunction]
fn cancel() {
    core::cancel();
}

/// Document cameras, each with one source of kind "camera". Windows only for
/// now: elsewhere the list is empty.
#[pyfunction]
fn list_cameras(py: Python<'_>) -> PyResult<Vec<Device>> {
    match py.detach(core::list_cameras) {
        Ok(devices) => Ok(devices.into_iter().map(Device::from).collect()),
        Err(e) => Err(scan_error(py, e, Vec::new(), 0)),
    }
}

/// Stop a camera kept running since the last scan from it. Does not wait.
#[pyfunction]
fn close_cameras() {
    core::close_cameras();
}

/// Threads still stuck inside a scanner driver that a call gave up on. A
/// program about to exit should not wait for them.
#[pyfunction]
fn stuck_driver_threads() -> usize {
    core::stuck_driver_threads()
}

/// Save pages into `directory` as PNG or JPEG files, or one PDF. Existing
/// files are never overwritten. Returns the paths written.
#[pyfunction]
#[pyo3(signature = (pages, directory, *, format = "png", prefix = None, dpi = 300))]
fn save(
    py: Python<'_>,
    pages: Vec<Py<Page>>,
    directory: PathBuf,
    format: &str,
    prefix: Option<String>,
    dpi: u32,
) -> PyResult<Vec<PathBuf>> {
    let format: core::output::Format = format.parse().map_err(PyValueError::new_err)?;
    let images: Vec<DynamicImage> = pages.iter().map(|p| p.get().image.clone()).collect();
    let prefix = prefix.unwrap_or_else(core::output::default_prefix);
    py.detach(|| core::output::save(&images, &directory, &prefix, format, dpi))
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidInput {
                PyValueError::new_err(e.to_string())
            } else {
                e.into()
            }
        })
}

/// A scan started with `start_scan`. Cheap to pass around; any thread may use it.
/// Dropping it does not stop the scan.
#[pyclass(frozen, module = "pagescan")]
#[derive(Clone)]
struct ScanHandle {
    handle: core::ScanHandle,
}

#[pymethods]
impl ScanHandle {
    /// Stop this scan, and only this scan. Does not block, and does nothing
    /// once the scan has ended. The scan then ends with a `done` event whose
    /// `error.code` is `"cancelled"`.
    fn cancel(&self) {
        self.handle.cancel();
    }

    /// Whether the scan has ended and its `done` event has been handled.
    #[getter]
    fn done(&self) -> bool {
        self.handle.is_done()
    }

    /// Wait for the scan to end (its `done` callback has returned), for at
    /// most `timeout` seconds (forever if None). Returns whether it ended.
    /// Releases the GIL, and Ctrl-C raises KeyboardInterrupt. Never call it
    /// from `on_event`. Do not wait on a GUI thread.
    #[pyo3(signature = (timeout = None))]
    fn wait(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<bool> {
        let deadline = match timeout {
            None => None,
            Some(seconds) if seconds.is_finite() && seconds >= 0.0 => Some(
                std::time::Instant::now()
                    + Duration::from_secs_f64(seconds.min(MAXIMUM_TIMEOUT_SECONDS)),
            ),
            Some(_) => return Err(PyValueError::new_err("timeout must be 0 or more seconds")),
        };
        loop {
            let slice = match deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(100)),
                None => Duration::from_millis(100),
            };
            if py.detach(|| self.handle.wait_timeout(slice)) {
                return Ok(true);
            }
            py.check_signals()?;
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Ok(false);
            }
        }
    }

    fn __repr__(&self) -> String {
        format!("ScanHandle(done={})", self.handle.is_done())
    }
}

/// An event of a scan started with `start_scan`.
#[pyclass(frozen, module = "pagescan")]
struct ScanEvent {
    /// `"progress"`, `"page"` or `"done"`.
    #[pyo3(get)]
    kind: &'static str,
    /// The scan this event belongs to; `scan.cancel()` stops it.
    #[pyo3(get)]
    scan: ScanHandle,
    /// For `"progress"`: the `Progress`; otherwise `None`.
    #[pyo3(get)]
    progress: Option<Py<Progress>>,
    /// For `"page"`: the page's 1-based position; for `"done"`, how many
    /// pages were delivered; otherwise `None`.
    #[pyo3(get)]
    number: Option<usize>,
    /// For `"page"`: the `Page`; otherwise `None`.
    #[pyo3(get)]
    page: Option<Py<Page>>,
    /// For `"done"`: how the scan ended. `None` when it completed; a
    /// `ScanError` (not raised) otherwise, with `code == "cancelled"` when it
    /// was stopped on purpose, which is not a failure to report.
    #[pyo3(get)]
    error: Option<Py<PyAny>>,
}

#[pymethods]
impl ScanEvent {
    /// For `"done"`: True when the scan completed.
    #[getter]
    fn ok(&self) -> bool {
        self.kind == "done" && self.error.is_none()
    }

    /// For `"done"`: True when the scan was stopped on purpose.
    #[getter]
    fn cancelled(&self, py: Python<'_>) -> bool {
        self.error.as_ref().is_some_and(|error| {
            error
                .bind(py)
                .getattr("code")
                .and_then(|code| code.extract::<String>())
                .is_ok_and(|code| code == "cancelled")
        })
    }

    fn __repr__(&self) -> String {
        format!("ScanEvent({:?})", self.kind)
    }
}

/// Start a scan and return its handle at once; `on_event(event)` gets the
/// scan's events. The arguments are those of `scan()`, except `app_events`,
/// which is not needed here.
///
/// The callback runs with the GIL held, on a thread the library starts
/// (Windows and Linux) or on the main thread, from its run loop (macOS), so a
/// GUI app that already runs its loop there needs nothing more. The last
/// event is always `"done"`. An exception from the callback is reported
/// through `sys.unraisablehook` and stops the scan, which then ends with an
/// ordinary error (not a cancel). Only one scan runs at a
/// time: a second `start_scan` raises `ScanError` at once.
#[pyfunction]
#[pyo3(signature = (
    device,
    on_event,
    *,
    source = "auto",
    dpi = 300,
    color = "color",
    duplex = false,
    timeout = 900.0,
))]
#[allow(clippy::too_many_arguments)]
fn start_scan(
    py: Python<'_>,
    device: String,
    on_event: Py<PyAny>,
    source: &str,
    dpi: u32,
    color: &str,
    duplex: bool,
    timeout: f64,
) -> PyResult<ScanHandle> {
    if !on_event.bind(py).is_callable() {
        return Err(PyTypeError::new_err("on_event must be callable"));
    }
    let options = build_options(device, source, dpi, color, duplex, timeout, false)?;
    // The callback and what it raised belong to the scan's thread; the callback
    // is dropped there too, with the GIL held, when `done` has been delivered.
    let mut on_event = Some(on_event);
    let mut raised: Option<String> = None;
    let started = py.detach(|| {
        core::start_scan(&options, move |handle, event| {
            // A scan the exit hook gave up waiting for can call back while the
            // interpreter shuts down; its events are then dropped.
            let _ = Python::try_attach(|py| {
                let scan = ScanHandle {
                    handle: handle.clone(),
                };
                let last = matches!(event, core::ScanEvent::Done(_));
                let event = match event {
                    // A callback that raised did not stop the scan on purpose: its
                    // end is an ordinary error, not a cancel the program would
                    // take for the user pressing Stop.
                    core::ScanEvent::Done(mut outcome) if raised.is_some() => {
                        let why = raised.take().unwrap_or_default();
                        outcome.error = Some(core::ScanError::new(format!(
                            "The scan was stopped because the on_event callback raised an exception: {why}"
                        )));
                        core::ScanEvent::Done(outcome)
                    }
                    other => other,
                };
                if let Some(callback) = &on_event
                    // After an exception the callback hears nothing more but `done`.
                    && (raised.is_none() || last)
                {
                    let result = make_event(py, scan.clone(), event)
                        .and_then(|event| callback.call1(py, (event,)));
                    if let Err(error) = result {
                        scan.handle.cancel();
                        if raised.is_none() {
                            raised = Some(error.to_string());
                        }
                        error.write_unraisable(py, Some(callback.bind(py)));
                    }
                }
                if last {
                    // Dropped here, with the GIL, not at some later call.
                    drop(on_event.take());
                }
            });
        })
    });
    match started {
        Ok(handle) => {
            remember_running(&handle);
            Ok(ScanHandle { handle })
        }
        Err(e) => Err(scan_error(py, e, Vec::new(), 0)),
    }
}

/// Scans that may still be running, for the exit hook.
static RUNNING: Mutex<Vec<core::ScanHandle>> = Mutex::new(Vec::new());

fn remember_running(handle: &core::ScanHandle) {
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    running.retain(|h| !h.is_done());
    if !handle.is_done() {
        running.push(handle.clone());
    }
}

/// Run at interpreter exit: stop any scan still running and wait for it (GIL
/// released), so its thread does not call into a finalizing interpreter and
/// the scanner is told to stop.
#[pyfunction]
fn _stop_running(py: Python<'_>) {
    let running = std::mem::take(&mut *RUNNING.lock().unwrap_or_else(|e| e.into_inner()));
    for handle in &running {
        handle.cancel();
    }
    py.detach(|| {
        for handle in &running {
            handle.wait_timeout(Duration::from_secs(10));
        }
    });
}

fn make_event(py: Python<'_>, scan: ScanHandle, event: core::ScanEvent) -> PyResult<ScanEvent> {
    let plain = |kind| ScanEvent {
        kind,
        scan: scan.clone(),
        progress: None,
        number: None,
        page: None,
        error: None,
    };
    Ok(match event {
        core::ScanEvent::Progress(p) => ScanEvent {
            progress: Some(Py::new(py, Progress::from(p))?),
            ..plain("progress")
        },
        core::ScanEvent::Page { number, image } => ScanEvent {
            number: Some(number),
            page: Some(Py::new(py, Page { image })?),
            ..plain("page")
        },
        core::ScanEvent::Done(outcome) => ScanEvent {
            number: Some(outcome.delivered),
            error: outcome.error.map(|e| {
                scan_error(py, e, Vec::new(), outcome.delivered)
                    .into_value(py)
                    .into_any()
            }),
            ..plain("done")
        },
        _ => plain("unknown"),
    })
}

#[pymodule]
fn _native(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Source>()?;
    m.add_class::<Device>()?;
    m.add_class::<Page>()?;
    m.add_class::<Progress>()?;
    m.add_class::<ScanResult>()?;
    m.add_class::<ScanHandle>()?;
    m.add_class::<ScanEvent>()?;
    m.add("PagescanError", py.get_type::<PagescanError>())?;
    m.add("ScanError", py.get_type::<ScanError>())?;
    m.add("SaneMissingError", py.get_type::<SaneMissingError>())?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_function(wrap_pyfunction!(list_scanners, m)?)?;
    m.add_function(wrap_pyfunction!(list_cameras, m)?)?;
    m.add_function(wrap_pyfunction!(close_cameras, m)?)?;
    m.add_function(wrap_pyfunction!(scan, m)?)?;
    m.add_function(wrap_pyfunction!(start_scan, m)?)?;
    m.add_function(wrap_pyfunction!(_stop_running, m)?)?;
    m.add_function(wrap_pyfunction!(cancel, m)?)?;
    m.add_function(wrap_pyfunction!(stuck_driver_threads, m)?)?;
    m.add_function(wrap_pyfunction!(save, m)?)?;
    Ok(())
}
