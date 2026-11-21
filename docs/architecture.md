# Architecture

```
src/
  main.rs          CLI: argument parsing, JSON output, stdin cancel thread
  lib.rs           Public API and shared types; dispatches to a backend
  common/          Platform-independent code
    decode.rs      Bounded decoding of page images from drivers; memory limits
    output.rs      Color normalization, PNG/JPEG encoding, file naming, saving
    pdf.rs         Minimal image-only PDF writer (one JPEG per page)
    resolution.rs  DPI capability checks shared by the backends
    listing.rs     Per-device deadlines and duplicate removal for `list`
  windows/         Windows backend (compiled only on Windows)
    mod.rs         WIA 2.0: enumeration, configuration, IWiaTransfer download
    pnp.rs         Plug and Play container IDs, to spot duplicate devices
    wia1.rs        WIA 1.0 fallback: IWiaDevMgr, IWiaItem, IWiaDataTransfer
    stream.rs      Size-bounded in-memory IStream that WIA 2.0 writes pages into
  macos/           macOS backend (compiled only on macOS)
    mod.rs         ImageCaptureCore: ICDeviceBrowser, ICScannerDevice
```

## Public API

`list_scanners() -> Result<Vec<Device>, ScanError>`, `scan(&ScanOptions,
progress) -> ScanOutcome` and `cancel()` are the whole scanning API.
`ScanOutcome` always carries the pages that were captured, plus an optional
error, so a feeder jam on page 5 still returns pages 1 to 4. Saving is
separate (`output::save`), so library users can keep pages in memory.

The CLI is a thin layer: it parses flags into `ScanOptions`, calls `scan`,
saves with `output::save` and prints one JSON object (see
[protocol.md](protocol.md)). Serde field names on `Device` and `Source` are
part of the protocol.

## Windows backend

- **Threading.** Each operation runs on a fresh thread that enters a
  multithreaded COM apartment, so callers never deal with COM. Progress
  events are sent over a channel and delivered to the caller's closure on
  the calling thread. `list` is the exception (next item).
- **Listing with deadlines.** `list` enumerates devices on one thread (15 s
  limit), then reads each device's sources on its own detached thread, in
  its own COM apartment, waiting at most 8 s in total
  (`common/listing.rs`). A device that misses the deadline is reported
  with no sources and an `error`; its thread is abandoned. Only an owned
  device ID goes into a worker and only plain data comes out, so no COM
  pointer crosses threads, and an abandoned worker keeps its COM objects
  (they are leaked, not freed, if the process ends first).
  `stuck_driver_threads()` counts such workers, and the CLI then ends with
  `TerminateProcess` right after printing, so a thread stuck in a driver
  cannot delay exit. Debug builds read `PAGESCAN_TEST_HANG=text` to
  simulate a driver that hangs for device IDs containing `text`.
- **Duplicates.** The same network scanner can appear through Windows'
  eSCL driver and the vendor's WIA driver. `pnp.rs` maps each WIA ID
  (device instance ID or driver key) to its Plug and Play container ID,
  and `listing::remove_duplicates` keeps one entry per container when an
  eSCL device is involved: the one that answered, else eSCL.
- **Enumeration.** Devices are read from both `IWiaDevMgr2` (WIA 2.0) and
  `IWiaDevMgr` (WIA 1.0) and merged by ID. Some devices, notably Windows'
  built-in eSCL driver for network scanners, can be invisible to WIA 2.0
  (it neither lists nor opens them) while WIA 1.0 works. The scanner device
  type is accepted in either 16-bit half of `WIA_DIP_DEV_TYPE`, because the
  eSCL driver reports `0xFFFF0001`.
- **Scanning.** If WIA 2.0 can open the device and finds a flatbed or
  feeder item, it configures the item (format BMP, data type, depth, DPI on
  both axes, full scan area) and downloads through `IWiaTransfer` into a
  bounded stream. Otherwise the WIA 1.0 path sets the same properties and
  calls `IWiaDataTransfer::idtGetData` once per page with a temp-file
  medium. Network scanners that answer HTTP 503 right after a previous scan
  are retried for about 15 seconds.
- **Safety limits.** 1 GB per page stream (or WIA 1.0 temp file, bounded
  while reading), 250 megapixels per page, 500 pages and 4 GB of decoded
  pages per scan, 900 seconds default timeout. Dimensions are checked
  before pixels are decoded (`common/decode.rs`), and the decoder runs with
  allocation limits. The same checks apply on macOS.
- **Resolution.** The DPI must be advertised by the driver (list or range)
  and is read back from both axes after writing, because some drivers change
  one axis when the other is set. There is no silent fallback.

## macOS backend

> Not yet tested on scanner hardware.

- **Threading.** ImageCaptureCore delivers delegate callbacks on the main
  thread. The backend requires the main thread (`MainThreadMarker`) and runs
  `NSRunLoop` in 50 ms slices until the callback it waits for arrives, with
  a timeout at every step.
- **Delegate.** One Objective-C class defined with `objc2::define_class!`
  implements `ICDeviceBrowserDelegate`, `ICDeviceDelegate` and
  `ICScannerDeviceDelegate` and records events in a `RefCell`.
- **Discovery.** `ICDeviceBrowser` browses scanners at all location types
  (local, shared, Bonjour, Bluetooth, remote). It waits for the local
  enumeration callback, then 3 more seconds for network devices (10 s
  maximum), or stops early once the requested device appears.
- **Sources.** Read after opening a session from
  `availableFunctionalUnitTypes`. Duplex support is read by selecting the
  feeder. Source IDs are `flatbed` and `feeder`.
- **Scanning.** Select the functional unit, set inches, resolution (must be
  in `supportedResolutions`), pixel type, 8-bit depth, and the scan area to
  the bed (`physicalSize`) or feeder `documentSize`; set duplex. Transfer
  mode is file-based, writing PNG files into a private temp folder
  (`tempfile`: random name, mode 0700, removed on drop). Only regular files
  directly inside that folder are decoded, whatever URL the driver reports.
  `didScanToURL` collects each page; `didCompleteScanWithError` ends the
  scan. Progress is polled from `scanProgressPercentDone`. Cancel and
  timeout call `cancelScan` and wait up to 15 s for completion. Pages are
  decoded (at most 500, within the same page and total limits as Windows),
  normalized to the requested color mode, and the temp folder is deleted.

## Adding a backend

Add `src/<platform>/mod.rs` exposing `devices()`, `scan()` and `cancel()`
with the same signatures as the existing backends, add the `cfg` arms in
`lib.rs`, and keep platform types out of the public API.
