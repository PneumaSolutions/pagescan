# pagescan

Scan pages from flatbed and document-feeder scanners on Windows, macOS and Linux,
from Python, from C (and anything that can call C), or as a Rust library.

`pagescan` is a Rust library with two bindings: a Python extension module
(`pip install`, prebuilt wheels, nothing else to ship) and a C API (a shared
library and a header). It was built for screen-reader and accessibility
software that needs a dependable "scan a page" button, but it works for
anything that needs to get pages off a scanner.

- **Windows:** WIA 2.0, with an automatic WIA 1.0 fallback. USB scanners
  and network scanners using Windows' built-in eSCL (AirScan) driver both
  work. No .NET, TWAIN or extra drivers beyond the scanner's own.
- **macOS:** ImageCaptureCore, the framework behind Image Capture and
  Preview. It covers USB, shared and Bonjour (network/AirScan) scanners.
- **Linux:** SANE, loaded at run time (no build-time dependency). Any SANE
  backend works, including sane-airscan for driverless network scanners.
  Without SANE installed, errors are `SaneMissingError` in Python,
  `PAGESCAN_STATUS_SANE_MISSING` in C and `ErrorKind::SaneMissing` in Rust.
- **Pages:** decoded 8-bit color or gray images, 50 to 1200 DPI. Save them
  as PNG, JPEG, or a single image PDF, or keep them in memory.

The crates:

| Crate | What it is |
| --- | --- |
| `crates/pagescan` | The core Rust library. |
| `crates/pagescan-py` | The Python package (`import pagescan`), built with PyO3 and maturin. |
| `crates/pagescan-ffi` | The C API: `libpagescan.so`, `libpagescan.dylib` or `pagescan.dll`, and `include/pagescan.h`. |

## Status

| Platform | Build | Tested on hardware |
| --- | --- | --- |
| Windows x64 | Yes | Yes: an HP Color LaserJet Pro MFP 3301 over eSCL (network), through both WIA 2.0 and WIA 1.0. listing, plus flatbed scans in gray and color PNG and gray PDF at 300 DPI. |
| Windows arm64 | Configured in CI (not yet run) | No |
| macOS (Apple silicon and Intel) | Yes | Yes: an HP OfficeJet 5200 series over the network, inside Paperback. Listing, flatbed, document feeder, duplex and cancelling a scan in progress. |
| Linux (x64, arm64) | Yes | SANE's virtual `test` scanner (flatbed, 10-sheet feeder) and a simulated eSCL network scanner through sane-airscan (flatbed, duplex feeder), in CI and on arm64. A Brother HL-L2380DW over the network (sane-airscan, WSD) on a Raspberry Pi CM5 (arm64, Debian 13): listing, flatbed scans in gray, and cancelling a scan in progress ([#23](https://github.com/PneumaSolutions/pagescan/issues/23)). |

The Python and C bindings are tested on Linux against SANE's virtual test
scanner and the simulated eSCL scanner (in CI), and their build and basic
tests run on Windows and macOS. The macOS run loop, permissions and event
dispatch were tested inside a GUI app (Paperback). Not yet tested on
Windows or Linux hardware: document feeders and duplex scanning, and on
Windows, cancelling a scan in progress. Not yet tested anywhere: USB scanners. See [QA checklist](#qa-checklist). Bug
reports with your scanner model are very welcome.

## Document cameras

On Windows, pagescan also takes pictures with document cameras, and with
any other camera Windows lists for video. Freedom Scientific's PEARL works
through Freedom Scientific's free DirectShow bridge, which lists it as
"PEARL Proxy". Cameras are listed apart from scanners, by `list_cameras()`
(Python and Rust) or `pagescan_list_cameras` (C), so a program that only
wants scanners doesn't get webcams. Each camera has one source, of kind
`camera`, and is scanned from like a flatbed:

- Each scan is one picture. It is taken once the camera's picture is lit
  and has stopped changing, since a camera sends black or stand-in
  pictures for its first seconds and then adjusts its exposure and focus.
  The PEARL took about five seconds.
- The camera is then kept running for a minute, so the next page is
  quicker. `close_cameras()` stops it sooner, for instance when the
  program's scanning window closes.
- The DPI asked for is ignored: the picture is the camera's largest. The
  PEARL's bridge gives 960 x 1280, which Windows' OCR reads well once the
  picture is brightened and enlarged; pagescan leaves that to the program,
  and gives the picture as the camera took it.

Tested with a PEARL through its bridge (version 1.0.1057.101), and with
video files standing in for a camera. macOS and Linux list no cameras yet.

## Install

**Python 3.9 or newer:**

```
pip install pneuma-pagescan
```

The package is imported as `pagescan` (`import pagescan`).

There is one wheel per platform (Windows x64, macOS universal2, Linux
x86_64 and aarch64, the last of which runs on a Raspberry Pi 4 or 5). They are abi3 wheels, so each serves every Python version. On
other platforms pip builds from source, which needs Rust 1.88 or newer. To
build a wheel yourself:

```
pip install maturin
git clone https://github.com/PneumaSolutions/pagescan
cd pagescan/crates/pagescan-py
maturin build --release
pip install ../../target/wheels/pagescan-*.whl
```

**Rust:** `cargo add pagescan`. See
[Using it as a Rust library](#using-it-as-a-rust-library).

**C:** each [GitHub release](https://github.com/PneumaSolutions/pagescan/releases)
has a zip per platform with the shared library and `pagescan.h`.

None of the wheels or libraries is code-signed: sign them as part of your
own app.

py2app and PyInstaller bundle it like any other compiled module.

To build the C library yourself, with Rust 1.88 or newer:

```
cargo build --release -p pagescan-ffi
```

This gives `target/release/libpagescan.so` (`libpagescan.dylib` on macOS,
`pagescan.dll` and `pagescan.dll.lib` on Windows). The header
`crates/pagescan-ffi/include/pagescan.h` is generated by cbindgen on every
build and is committed.

There is no command-line tool any more; see the [changelog](https://github.com/PneumaSolutions/pagescan/blob/main/CHANGELOG.md).

## Using it from Python

```python
import pagescan

devices = pagescan.list_scanners()
if not devices:
    raise SystemExit("No scanner found.")

result = pagescan.scan(devices[0].id, dpi=300, color="gray")
paths = pagescan.save(result.pages, "scans", format="pdf")
print("Scanned", result.page_count, "page(s):", paths)
```

The whole API is in [the type stubs](https://github.com/PneumaSolutions/pagescan/blob/main/crates/pagescan-py/python/pagescan/__init__.pyi):

- `list_scanners() -> list[Device]`. A `Device` has `id`, `name`, `sources`
  (each with `id`, `kind` of `"flatbed"`, `"feeder"`, `"camera"` or `"unknown"`, and `duplex`) and
  `error`.
- `scan(device_id, *, source="auto", dpi=300, color="color", duplex=False,
  timeout=900.0, app_events=False, on_page=None, on_progress=None)` returns a
  `ScanResult` with `pages` (a list of `Page`), `delivered` and `page_count`.
  A `Page` has `width`, `height`, `mode` (`"RGB"` or `"L"`), `tobytes()`,
  `to_png()` and `to_jpeg()`.
- `on_page(number, page)` streams: each page is handed over as it is decoded
  and is not kept in `ScanResult.pages` (`delivered` counts them).
  `on_progress(event)` gets a `Progress` with `kind` (`"percent"`,
  `"page_done"` or `"receiving"`) and `value`. `"receiving"` means data is
  arriving for a page whose size the scanner did not give.
- `list_cameras() -> list[Device]` lists document cameras (Windows only, for
  now), each with one source of kind `"camera"`; scan from one like any
  device. `close_cameras()` stops a camera kept running for the next page.
  See [Document cameras](#document-cameras).
- `cancel()` stops the running scan from any thread. Pages finished so far
  are kept.
- `save(pages, directory, *, format="png", prefix=None, dpi=300)` writes
  PNG or JPEG files, or one PDF, and never overwrites a file.
- `stuck_driver_threads()`, as in the Rust library.

**Errors** are Python exceptions. `ScanError` (a `PagescanError`) is a
scanner or driver error, and its message is written to be read aloud. It
also has `hresult` (Windows), `code` (`"sane_missing"`, `"cancelled"`, `"feeder_empty"`, `"feeder_jam"`, `"not_found"` or `None`), and
`pages` and `delivered`: what was scanned before the error, so a feeder jam
on page 5 still gives you pages 1 to 4. `SaneMissingError` is a `ScanError`.
A cancelled scan also ends with a `ScanError` whose `code` is `"cancelled"`
(do not show it as a failure), with the finished pages on it. Bad arguments raise `ValueError` or
`TypeError`; file problems from `save` raise `OSError`. An exception raised
by your `on_page` or `on_progress` cancels the scan and is raised from
`scan()`, with `pages` and `delivered` set on it as on a `ScanError`. So is
Ctrl-C (it is noticed whenever a progress event arrives).

### Scanning in a GUI app: `start_scan`

`list_scanners()` and `scan()` block until they finish, which can take
seconds or minutes, so a GUI app must not call them from its UI thread. For
scanning, use `start_scan(device_id, on_event, ...)` instead. It returns a
`ScanHandle` at once and never blocks, so the UI thread may call it, on every
platform. The scan reports **events**: any number of `"progress"` and
`"page"` events, then exactly one `"done"`. `handle.cancel()` stops that scan
and only that scan, and `handle.wait(timeout)` waits for the end if a worker
thread needs to.

```python
handle = pagescan.start_scan(device_id, on_event, dpi=300, color="gray")
# Stop button:  handle.cancel()
```

An event has a `kind`, plus `progress` (a `Progress`), `number` and `page`
(a `Page`, delivered rather than kept), and for `"done"`: `error` (`None`
when the scan completed, otherwise a `ScanError`, not raised) and `number`
(the pages delivered, which a cancelled or failed scan still reports). A scan
stopped on purpose ends with `error.code == "cancelled"`; `event.ok` and
`event.cancelled` say it in words. `event.scan` is the handle, so the callback
can cancel without waiting for `start_scan` to return.

**On macOS the scan needs the main run loop.** If it is not running (a plain
script that sleeps or blocks on the main thread), the scan ends after 20
seconds with an error in `done` that says so, instead of hanging.

**Where the callback runs.** On Windows and Linux, on a thread the library
starts for the scan. On macOS, on the main thread, from its run loop:
ImageCaptureCore answers there, and the scan is driven by those answers, so
the app's own run loop runs it and nothing special is needed to keep the
windows responding (`app_events` is only for the blocking `scan()`). Either
way, do not assume which thread, keep the callback short, and hand work to
the UI the way your toolkit does. An exception in it is reported through
`sys.unraisablehook` and stops the scan. Only one scan runs at a time: a
second `start_scan` raises `ScanError` at once, on every platform.

wxPython (`wx.CallAfter` is safe from any thread):

```python
import wx
import pagescan

class ScanFrame(wx.Frame):
    def start(self, device_id):
        self.handle = pagescan.start_scan(device_id, self.on_event, dpi=300)

    def on_event(self, event):  # any thread: only hand off
        wx.CallAfter(self.show_event, event)

    def show_event(self, event):  # UI thread
        if event.kind == "page":
            self.add_page(event.number, event.page)
        elif event.kind == "progress":
            self.set_progress(event.progress.kind, event.progress.value)
        elif event.kind == "done":
            if event.error is None:
                self.finished(event.number)
            elif not event.cancelled:  # a stopped scan is not an error
                self.show_error(str(event.error))

    def on_stop_button(self, _):
        self.handle.cancel()
```

PyObjC (macOS; the callback is already on the main thread, and
`AppHelper.callAfter` is safe from any thread, so the same code is right on
every platform):

```python
import objc
import pagescan
from Foundation import NSObject
from PyObjCTools import AppHelper

class ScanController(NSObject):
    def startScan_(self, sender):
        self.handle = pagescan.start_scan(self.device_id, self.handle_event, dpi=300)

    def stopScan_(self, sender):
        self.handle.cancel()

    def handle_event(self, event):
        AppHelper.callAfter(self.update_ui, event)

    def update_ui(self, event):
        ...  # same branches as the wxPython example
```

The callbacks of `scan()` (`on_page`, `on_progress`) are the older, blocking
style, for scripts and tools. Calling `scan()` from a worker thread is the
simple way to use it on Windows and Linux. **On macOS, `scan()` must be
called from the main thread** (from another thread it raises `ScanError`),
and it runs the main run loop while it waits; with `app_events=True` it also
dispatches the app's pending AppKit events, so a GUI that calls it from the
main thread stays responsive. Your event handlers then run during the scan
and must not start another scan or close the window that started it.
`start_scan` has none of these restrictions, which is why a GUI app should
prefer it. `list_scanners()` is fine from a worker thread on every platform;
on macOS it posts the work to the main thread, which must be running its run
loop. Read [Threading](#threading) below before shipping a macOS app.

## Using it from C

The header is `crates/pagescan-ffi/include/pagescan.h`; every function is
documented there. The shape of the API:

- **Opaque handles, explicit frees.** `pagescan_list_scanners` gives a
  `PagescanDevices` (free with `pagescan_devices_free`);
  `pagescan_options_new` gives `PagescanOptions` (`pagescan_options_free`);
  `pagescan_scan` gives a `PagescanResult` (`pagescan_result_free`);
  encoding a page gives a buffer (`pagescan_buffer_free`). Freeing NULL is a
  no-op. Strings and pages returned as "borrowed" live as long as the handle
  they came from.
- **Error codes plus a last-error string.** Fallible functions return a
  `PagescanStatus`. When it is not `PAGESCAN_STATUS_OK`,
  `pagescan_last_error()` returns a message for the calling thread, valid
  until the next failing call on that thread. A scan that fails or is
  cancelled still returns the pages it finished in its result.
- **Callbacks with a user-data pointer.** Progress and page callbacks get
  your `void *user_data` back. Return nonzero from either to cancel the
  scan. A page passed to a callback is borrowed: it is valid only until the
  callback returns, so copy what you need or keep it with
  `pagescan_page_clone`.
- **Panic-safe.** Every exported function catches Rust panics and turns
  them into `PAGESCAN_STATUS_PANIC` (or a NULL or zero return) and a
  last-error message. Do not throw C++ exceptions or `longjmp` out of a
  callback.

```c
#include "pagescan.h"
#include <stdio.h>

static int32_t on_page(size_t number, const PagescanPage *page, void *user_data) {
    printf("page %zu: %u x %u\n", number, pagescan_page_width(page),
           pagescan_page_height(page));
    return 0; /* nonzero would cancel the scan */
}

int main(void) {
    PagescanDevices *devices = NULL;
    if (pagescan_list_scanners(&devices) != PAGESCAN_STATUS_OK) {
        fprintf(stderr, "%s\n", pagescan_last_error());
        return 1;
    }
    if (pagescan_devices_count(devices) == 0) {
        puts("No scanner found.");
        pagescan_devices_free(devices);
        return 1;
    }
    PagescanOptions *options = NULL;
    pagescan_options_new(pagescan_devices_id(devices, 0), &options);
    pagescan_devices_free(devices);
    pagescan_options_set_dpi(options, 300);
    pagescan_options_set_color(options, PAGESCAN_COLOR_GRAY);

    PagescanStatus status = pagescan_scan(options, NULL, on_page, NULL, NULL);
    if (status != PAGESCAN_STATUS_OK) {
        fprintf(stderr, "%s\n", pagescan_last_error());
    }
    pagescan_options_free(options);
    return status == PAGESCAN_STATUS_OK ? 0 : 1;
}
```

Link it with `-lpagescan` (Windows: `pagescan.dll.lib`, with `pagescan.dll`
next to the program).

### Thread safety

- `pagescan_list_scanners` and `pagescan_scan` block the calling thread, so
  never call them from a UI thread. For scanning in a GUI app use
  `pagescan_start_scan`, which returns at once (see below). On Windows and
  Linux the blocking calls belong on a worker thread. On macOS,
  `pagescan_scan` must start on the main thread and only
  `pagescan_list_scanners` may run on a worker thread. Callbacks of
  `pagescan_scan` run on the thread that called it.
- A scan stopped by `pagescan_cancel()` or by a callback returning nonzero
  returns `PAGESCAN_STATUS_CANCELLED`, with the finished pages in the
  result.
- `pagescan_version()` is the library's version text; the header carries the
  version it was made for as `PAGESCAN_VERSION_STRING` and
  `PAGESCAN_VERSION_NUMBER`, to compare with `pagescan_version_number()` at
  start-up. On Linux the library's SONAME is `libpagescan.so.0`.
- `pagescan_cancel()`, `pagescan_stuck_driver_threads()` and
  `pagescan_last_error()` may be called from any thread, including from a
  callback. The error message is per thread.
- A handle may be moved between threads. Two threads may read one handle at
  the same time (the `_width`, `_pixels`, `_id` functions); changing or
  freeing a handle needs exclusive access. Never use a handle while or after
  another thread frees it. `pagescan_scan` copies the options when it
  starts, so they may be freed once it returns.
- One scan at a time, on every platform. A second `pagescan_scan` while one
  runs fails at once with `PAGESCAN_STATUS_ERROR`; do not call `pagescan_scan` or `pagescan_list_scanners` from inside
  a callback.
- macOS: as for Python, `pagescan_scan` must run on the main thread, with
  `pagescan_options_set_app_events(options, true)` in a GUI app, and
  `pagescan_list_scanners` may run on any thread. See [Threading](#threading).

### Calling it from C# (P/Invoke)

- Use `CallingConvention.Cdecl`. Strings going in are UTF-8: marshal them
  with `UnmanagedType.LPUTF8Str`.
- Declare every `const char *` the library returns as `IntPtr` and read it
  with `Marshal.PtrToStringUTF8`. The library owns that text; if you declare
  it as `string`, the marshaller frees it and corrupts the heap.
- The header's `bool` is one byte. Mark each `bool` parameter and return
  with `[MarshalAs(UnmanagedType.U1)]`. Without it, .NET reads a 4-byte
  Win32 `BOOL`, and `pagescan_scan_is_done` can say `true` while the scan
  still runs.
- Keep each callback delegate alive (in a field, not a local) until the
  scan's Done event has returned, and pass `user_data` as a `GCHandle`
  pointer that you free only after Done.

### Event-driven scans (GUI apps)

```c
static void on_event(const PagescanEvent *event, void *user_data) {
    struct App *app = user_data;
    switch (pagescan_event_kind(event)) {
    case PAGESCAN_EVENT_KIND_PROGRESS:
        /* pagescan_event_progress_kind(event), pagescan_event_progress_value(event) */
        break;
    case PAGESCAN_EVENT_KIND_PAGE: {
        /* Borrowed: copy now, or keep it with pagescan_page_clone(). */
        const PagescanPage *page = pagescan_event_page(event);
        queue_page_for_ui(app, pagescan_event_page_number(event), pagescan_page_clone(page));
        break;
    }
    case PAGESCAN_EVENT_KIND_DONE: {
        PagescanStatus status = pagescan_event_status(event);
        if (status == PAGESCAN_STATUS_CANCELLED) {
            /* The user pressed Stop: not an error. */
        } else if (status != PAGESCAN_STATUS_OK) {
            queue_error_for_ui(app, pagescan_event_message(event)); /* copy the text */
        }
        queue_done_for_ui(app, pagescan_event_delivered(event));
        break;
    }
    default:
        break;
    }
}

PagescanScan *scan = NULL;
PagescanStatus status = pagescan_start_scan(options, on_event, app, &scan);
/* Returns at once. The Stop button calls pagescan_scan_cancel(scan). */
```

- `pagescan_start_scan(options, on_event, user_data, &scan)` does not block,
  so a UI thread may call it. `options` may be freed once it returns. Pages
  are delivered, not kept. `on_event` and `&scan` are required.
- **Callback thread.** On Windows and Linux, a thread the library starts for
  the scan. On macOS, the main thread, from its run loop (which the app is
  already running), so the callback and the app share one thread and nothing
  special keeps the windows responding. Never assume the caller's thread, and
  expect a callback before `pagescan_start_scan` returns. Events come one at
  a time, in order; the last is always `PAGESCAN_EVENT_KIND_DONE`, once.
- **Lifetime.** The event, the page and the message are valid only inside the
  callback. `user_data` must stay valid until the callback for the Done event
  has returned. `pagescan_scan_free(scan)` only releases the handle: the scan
  goes on and still calls back, so cancel first if you are tearing down.
  Never free a handle from its own callback, and never call
  `pagescan_scan_wait` from it.
- **Cancel.** `pagescan_scan_cancel(scan)` (or `pagescan_event_scan(event)`
  inside a callback) reaches that scan only, from any thread. It ends with
  `PAGESCAN_STATUS_CANCELLED` in the Done event.
- **One scan at a time**, on every platform: while one runs,
  `pagescan_start_scan` fails at once with `PAGESCAN_STATUS_ERROR`, no
  callback made. Later failures (unknown device, scanner not answering) arrive
  in the Done event.
- `pagescan_scan_wait(scan)` blocks until the Done callback has returned
  (for a worker thread or a test; on macOS' main thread it runs the run loop
  while it waits). `pagescan_scan_is_done(scan)` polls.
- A panic inside the library or the callback never crosses the boundary; the
  callback must not unwind.

Blocking pattern for Linux and Windows (POSIX threads; use `_beginthreadex`
on Windows). On macOS, call `pagescan_scan` on the main thread instead, or
better, use `pagescan_start_scan`:

```c
#include <pthread.h>

struct Job {
    char device_id[512];
    void (*page_ready)(size_t number, const PagescanPage *page, void *ui);
    void (*finished)(PagescanStatus status, const char *message, void *ui);
    void *ui;
};

static int32_t forward_page(size_t number, const PagescanPage *page, void *user_data) {
    struct Job *job = user_data;
    job->page_ready(number, page, job->ui); /* queue a message to the UI thread; copy the page first */
    return 0;
}

static void *scan_worker(void *arg) {
    struct Job *job = arg;
    PagescanOptions *options = NULL;
    PagescanStatus status = pagescan_options_new(job->device_id, &options);
    if (status == PAGESCAN_STATUS_OK) {
        status = pagescan_scan(options, NULL, forward_page, job, NULL);
        pagescan_options_free(options);
    }
    job->finished(status, pagescan_last_error(), job->ui); /* copy the message */
    return NULL;
}

/* UI thread: start with pthread_create(&thread, NULL, scan_worker, job);
 * the Stop button calls pagescan_cancel(). A scan it stopped finishes with
 * PAGESCAN_STATUS_CANCELLED: do not show that as an error. */
```

## Using it as a Rust library

```toml
[dependencies]
pagescan = "0.1"
```

```rust
use pagescan::{ColorMode, ScanOptions, list_scanners, output, scan};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scanner = list_scanners()?.into_iter().next().ok_or("no scanner")?;
    let mut options = ScanOptions::new(scanner.id);
    options.dpi = 300;
    options.color = ColorMode::Gray;
    let outcome = scan(&options, |progress| eprintln!("{progress:?}"));
    let files = output::save(&outcome.pages, "scans".as_ref(), "page", output::Format::Png, 300)?;
    println!("{files:?}");
    if let Some(error) = outcome.error {
        return Err(error.into());
    }
    Ok(())
}
```

`scan` returns decoded `image::DynamicImage` pages, so you can process them
in memory without saving. `scan_with_pages` streams instead: each page goes to a
callback, by value, as soon as it is decoded, and is not kept in the
outcome, for programs that show or read pages while a feeder is still
running; the memory cap then counts only pages not yet handed over. On
macOS a streaming scan holds one page at a time, and on Linux at most the
next page while the callback has one; on Windows the
driver waits once two decoded pages are waiting for the callback, so a slow
callback slows the scanner instead of filling memory. `pagescan::cancel()`
stops a running scan from any thread.

The timeout is an inactivity timeout: a scan times out when the driver has
delivered nothing for `timeout`, not when the whole run has lasted that
long. Time spent in your `on_page` callback does not count.

Timeouts and hung drivers: on Windows and Linux the driver runs on a thread
of its own. If it has not stopped 30 seconds after the timeout or a cancel,
`scan` returns the pages it has with an error, and leaves that thread
behind (`stuck_driver_threads()` counts such threads). On Linux a later
scan or `list_scanners` then waits about 10 seconds for SANE and fails with an error
saying an earlier scan is still waiting for the driver.

### Threading

`start_scan(&options, on_event)` returns a `ScanHandle` at once and reports
`ScanEvent::Progress`, `ScanEvent::Page` and one `ScanEvent::Done` to
`on_event(&handle, event)`, which must be `Send + 'static`. The callback runs
on a thread the library starts (Windows, Linux) or on the main thread from
its run loop (macOS, which must be running, as any AppKit app's is).
`ScanHandle::cancel` stops that scan only; `Done` carries the outcome, with an
error of kind `ErrorKind::Cancelled` for a scan that was stopped. The
blocking `scan` and `scan_with_pages` below are the older way, for programs
with no event loop of their own.

Only one scan runs at a time on every platform: a second [`start_scan`] or
[`scan`] while one runs returns an error at once (macOS also refuses a scan
during a scanner search), so a cancel always reaches the scan it was meant
for.

On Windows the library runs each operation on its own thread
with its own COM apartment, so you can call it from any thread. On macOS,
call the blocking `scan` **from the main thread**. ImageCaptureCore delivers
its callbacks there, with no way to choose another thread; `scan` runs the
main run loop while it waits, and `start_scan` is driven by the app's own run
loop instead. Calling `scan` from another thread
returns an error. `list_scanners` may be called from any thread: off the
main thread it posts the work to the main thread and waits, so the main
thread must be running its run loop (any AppKit app does). If the main
thread never takes the job (for example, it is blocked waiting for your
call), `list_scanners` fails after 20 seconds with an error rather than
deadlocking; never block the main thread on `list_scanners`. Running the run loop does not dispatch a
GUI app's window events, so a GUI app should set `ScanOptions::app_events`:
pending AppKit events are then dispatched while the scan waits, so the app
responds and its Stop button can call `cancel()` (its handlers must not
start another scan meanwhile).

## Troubleshooting

**Windows: "WIA 1.0 vs 2.0."** Windows has two scanner interfaces. Some
devices only appear through one of them. For example, the built-in eSCL
driver for network scanners was invisible to WIA 2.0 on a test machine until
it had been used once, while WIA 1.0 saw it immediately. pagescan asks
both, merges the results, and scans through WIA 2.0 when it can open the
device, falling back to WIA 1.0 otherwise. Set the environment variable
`PAGESCAN_DEBUG=1` to print which interface was used on stderr.

**Windows: network (eSCL) scanners.** Make sure the scanner shows up in
Settings > Bluetooth & devices > Printers & scanners. Right after a scan, a
network scanner may answer "busy" for a few seconds. pagescan retries for
about 15 seconds before reporting "The scanner is busy."

**Windows: nothing listed.** Check that the "Windows Image Acquisition
(WIA)" service (`stisvc`) is running and that Windows' own Scan app can see
the scanner.

**macOS: permissions.** Scanners do not need camera permission.
ImageCaptureCore runs in your app's own process, run loop and permission
context, which is why there is no separate helper program: the app that
embeds pagescan is the one macOS asks. Network scanners are found over
Bonjour. On macOS 15 and later, the Local Network privacy setting may apply
to that *app* (your py2app or PyInstaller bundle, Terminal, or an IDE). If network
scanners do not appear, check System Settings > Privacy & Security > Local
Network for that app. USB scanners are not affected.

**macOS: scanner not found.** Check that Image Capture.app or Preview
(File > Import from Scanner) can see it. If the scanner needs a vendor
driver, install it first. listing waits about 3 seconds after local devices
are listed so network scanners can appear; slow networks may need a second
try.

**macOS: "cannot be opened because the developer cannot be verified."**
The wheels and the dylib from CI are not code-signed or notarized. Sign
them as part of your app (`codesign` the bundled `_native.abi3.so` or
`libpagescan.dylib` with the app's identity), or build from source. A file
downloaded in a browser carries a quarantine flag; `xattr -d
com.apple.quarantine FILE` removes it once you trust where it came from.

**Linux: "Scanning needs SANE".** Install SANE: `sudo apt install libsane1
sane-utils sane-airscan` (Debian, Ubuntu), `sudo dnf install sane-backends
sane-airscan` (Fedora). `scanimage -L` should then list the scanner; if it
does not, pagescan will not see it either. The error is
`SaneMissingError` (Python), `PAGESCAN_STATUS_SANE_MISSING` (C) or
`ErrorKind::SaneMissing` (Rust). A program looks for SANE once, so restart it
after installing SANE.

**Linux: threading.** SANE is not reentrant, so the library runs one SANE
operation at a time (others wait, for at most about 10 seconds). Listing
runs on the calling thread; a scan runs on a thread of its own and hands
pages to the calling thread one at a time. `cancel()` may be called from
any thread: it sets a flag that the scan thread checks between reads (it
then calls `sane_cancel` itself); `sane_cancel` is called from another
thread only if the scan has not stopped 5 seconds later.

**Empty document feeder (Windows, network scanners).** The Windows eSCL
driver does not notice an empty feeder: it scans the flatbed and reports
success. So before a feeder scan on Windows, pagescan asks the printer itself,
with one plain HTTP GET to its eSCL `ScannerStatus` page (a printer on the
local network only: a private, link-local or loopback IP address, found from
the eSCL driver's own record), and refuses an empty feeder (`FeederEmpty`,
`code="feeder_empty"`, `PAGESCAN_STATUS_FEEDER_EMPTY`) or a jam
(`FeederJam`, `"feeder_jam"`, `PAGESCAN_STATUS_FEEDER_JAM`). This is best
effort: a scanner without that page, one that does not answer, or any other
platform behaves as before, so an empty feeder there can still scan the
flatbed or end in the driver's own error. Do not rely on it for USB scanners.
The printer's address is the one the Windows driver recorded; if the printer
has moved and another eSCL device now holds that address, the answer may be
for the wrong device. On a WIA 1.0 feeder job (the fallback) an eSCL class
driver that falls back to the flatbed after the last sheet ends the job at a
repeated or second blank page, and a job that stops while the printer still
reports paper in the feeder is an error, not a complete scan.

**macOS: source IDs.** On macOS, source IDs are always `flatbed` and
`feeder`.

## QA checklist

Please report results with your OS version and scanner model. Pneuma's full release QA plan, with test cases and release gates, is in [docs/qa-plan.md](https://github.com/PneumaSolutions/pagescan/blob/main/docs/qa-plan.md).

- [ ] Listing finds a USB scanner (Windows, macOS)
- [ ] Listing finds a network/eSCL scanner (Windows: done; macOS)
- [ ] Flatbed scan at 150, 300 and 600 DPI, color and gray; the full page comes through
- [ ] PNG, JPEG and PDF output open correctly; PDF page size matches the paper
- [ ] Unsupported DPI gives an error listing the supported values
- [ ] Feeder scan of several pages, in order
- [ ] Duplex feeder scan
- [ ] Paper jam or empty feeder mid-scan: finished pages are saved, error is reported
- [ ] `cancel()` stops a scan; finished pages are kept
- [ ] The timeout stops a stuck scan
- [ ] Python or C from a GUI app on macOS: `scan` on the main thread with `app_events`, window stays responsive, Stop works, permissions prompts appear for the app

## Origin and credits

pagescan grew out of the scanner component of Accessible Archive, a product
of Pneuma Solutions. The generic WIA scanning code was extracted, extended
(WIA 1.0 fallback, color modes, any DPI, output formats, macOS backend) and
released as open source.

Third-party licenses for the crates pagescan uses are listed in
[THIRD-PARTY-LICENSES.html](https://github.com/PneumaSolutions/pagescan/blob/main/THIRD-PARTY-LICENSES.html).

## Contributing

See [CONTRIBUTING.md](https://github.com/PneumaSolutions/pagescan/blob/main/CONTRIBUTING.md). This project follows the
[Contributor Covenant](https://github.com/PneumaSolutions/pagescan/blob/main/CODE_OF_CONDUCT.md). To report a security problem,
see [SECURITY.md](https://github.com/PneumaSolutions/pagescan/blob/main/SECURITY.md).

## License

MIT. Copyright (c) 2026 Pneuma Solutions. See [LICENSE](https://github.com/PneumaSolutions/pagescan/blob/main/LICENSE).
