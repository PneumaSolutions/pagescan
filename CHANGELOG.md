# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/).

## [0.1.0] - Unreleased

First public release.

### Review 2026-11-23 fixes (tested on a real Mac)

- macOS: one device browser is kept for the life of the process. A new
  browser per call gave the same scanner a new device object, after which a
  network scanner kept disappearing and reappearing and never answered: a
  scan after a listing (or after a cancel) in the same process always failed
  with "The scanner did not respond". A session left open is closed before a
  new one, and a cancel while connecting waits for the pending open so it can
  be closed (about 1.7 s instead of 0.2 s).
- macOS: no longer panics when ImageCaptureCore hands back nil for a
  functional unit or its list of types, which it does after such a cancel.
- macOS: a device error stops the scanner (a feeder would keep feeding) and a
  cancel's reason is kept over a later driver error; a session the scanner
  closes mid-scan ends the scan instead of waiting out the timeout.
- Windows: the WIA 1.0 feeder loop no longer starts another transfer after a
  cancel, timeout or abandon.
- Linux: each scan has its own cancel flag, made when `scan` is called, so a
  cancel sent while the scan waits for SANE is no longer lost.
- `Device`, `Source`, `ScanOptions`, `ScanOutcome`, `ScanError`, `Progress`,
  `SourceKind`, `SourceChoice` and `ColorMode` are `#[non_exhaustive]`, so
  later versions can add fields and variants. `Device::new` and `Source::new`
  build them for tests.

### Review 2026-11-22 fixes

- `ScanOptions::timeout` is now an inactivity timeout: a scan times out when
  the driver has delivered nothing for that long. Time since the start and
  time spent in the `on_page` callback no longer count (a feeder run that
  keeps delivering used to be cut off at the timeout). The CLI's `--timeout`
  and its last-resort watchdog follow the same rule.
- macOS: `list_scanners` works from any thread; off the main thread it posts
  the work to the main thread and fails after 20 seconds, instead of
  deadlocking, if the main thread never takes it. `scan` still needs the main
  thread. A scan and a search can no longer overlap.
- macOS: a page that fails to decode now stops the scanner before returning.
- Windows: each scan has its own stop flag, so a driver thread that was given
  up on stays stopped when a new scan starts.
- Windows: a WIA 1.0 transfer stopped by cancel or timeout reports that
  reason, not "could not read a scanned page"; a WIA 2.0 stream the driver
  requested but never wrote is not an incomplete page.
- Linux: Grayscale no longer picks a dithered 1-bit mode ("Gray[Error
  Diffusion]" on Brother scanners); "True Gray" is used. The `sane_cancel`
  nudge runs on a helper thread so a blocked backend cannot hold the caller.
- The "scanner was not found" error no longer names the CLI and says the ID
  may have changed; the "earlier scan" error also covers a scanner search.

### Added

- `pagescan list` and `pagescan scan` commands that print one JSON object on
  stdout, as specified in [docs/protocol.md](docs/protocol.md) (protocol
  version 1).
- Scan options: DPI from 50 to 1200 with no silent fallback, color or gray,
  PNG, JPEG or PDF output, source selection (flatbed, feeder or source ID),
  duplex, file name prefix, timeout, progress lines on stderr, and cancel by
  writing `cancel` to stdin.
- Rust library API: `list_scanners`, `scan`, `cancel`, `stuck_driver_threads`,
  and `output::save`.
- `scan_with_pages`: streams a scan. Each page is handed to a callback, by
  value, as soon as it is decoded, and is not kept, so a long feeder run
  holds one page at a time and the 4 GB memory cap counts only pages not yet
  handed over (on Windows the driver waits once two decoded pages are
  waiting, so it can be up to three). `ScanOutcome::delivered` counts the pages handed over, and
  `ScanOutcome::page_count()` counts all of them. Added for Paperback's
  "announce each page" flow. The CLI is unchanged.
- Linux backend using SANE, loaded at run time with `libloading` (no
  build-time dependency). Works with any SANE backend, including
  sane-airscan for network scanners. Tested in CI against SANE's `test`
  backend.
- `ScanError::kind` (`ErrorKind`) and a matching `code` field in the CLI's
  JSON. The first code is `sane_missing`: SANE is not installed, which is
  reported separately from "no scanners found".
- Windows backend using WIA 2.0, with automatic fallback to WIA 1.0 for
  devices that WIA 2.0 cannot list or open, such as network scanners using
  Windows' built-in eSCL driver. Retries for "busy" network scanners.
  `PAGESCAN_DEBUG=1` prints which interface was used.
- macOS backend using ImageCaptureCore (USB, shared and Bonjour scanners,
  flatbed and feeder). **Not yet tested on a Mac or with scanner hardware.**

### Fixed

- Linux: two-sided scanning on Fujitsu, Canon DR, epjitsu and kvs backends
  chose "ADF Back" and scanned only the backs. A back or rear source alone
  is no longer a page source; the two-sided source is found by "duplex" or
  "both".
- The timeout and cancel now work when a driver stops responding. On
  Windows and Linux the driver runs on a thread of its own, and 30 seconds
  after the timeout or a cancel `scan` returns the pages it has and leaves
  that thread (counted by `stuck_driver_threads`). Before, a driver blocked
  in `Download`, `idtGetData`, `sane_start` or `sane_read` held the caller
  for good.
- Linux: `cancel()` no longer calls `sane_cancel` from the caller's thread
  while the scan may be inside `sane_read`, which many backends are not
  written for. The scan thread cancels itself between reads; the
  cross-thread call is only a fallback after 5 seconds.
- Windows: a streaming scan whose callback was slower than the scanner let
  decoded pages pile up toward the 4 GB cap. The driver now waits once two
  are waiting.
- Windows: a panic inside a WIA callback (for example, a decoder bug on bad
  driver data) becomes an error instead of aborting the host process.

- `pagescan list` could hang for minutes on Windows when a scanner's driver
  never answered. Seen with an HP Color LaserJet Pro MFP 3301, which
  Windows sometimes lists a second time through HP's own WIA driver;
  reading that device's sources hung. Each device's sources are now read
  on its own thread with an 8 second deadline (15 seconds for listing the
  devices), and a device that misses it is listed with `"sources": []` and
  an `error`. The CLI exits right after printing, even if a driver thread
  is still stuck.
- The same network scanner seen through Windows' eSCL driver and a vendor
  WIA driver is listed once (matched by Plug and Play container ID, or by
  identical name when that is unknown; only when one of them is eSCL). The
  one that answered is kept, and eSCL if both did.

### Added later

- `ScanOptions::app_events` (macOS): dispatch the app's AppKit events while
  a scan waits, so a GUI app scanning from its main thread stays responsive
  and can cancel.

### Security

Changes from the pre-release security review (see SECURITY_REVIEW.md):

- Page images from drivers are decoded through one bounded path on both
  platforms (size checked before decoding, allocation limits), and a scan's
  decoded pages are capped at 4 GB in total.
- `--prefix` is checked for path separators, `..`, characters Windows does
  not allow, and Windows device names. A name clash saves nothing instead of
  some pages, and a failed save removes what it wrote.
- macOS temp folder is private (0700, random name) and always removed; only
  files inside it are decoded.
- Huge `--timeout` values, non-UTF-8 arguments and closed stdout/stderr no
  longer panic. A watchdog prints a result if the driver hangs.
- Linux: numeric SANE options are used only if they are INT or FIXED with a
  size the buffer holds.
- Release workflow: actions pinned to commit SHAs, write permission only for
  the job that creates the release. cargo-deny runs in CI.

### Tested

- Windows 11 x64 with an HP Color LaserJet Pro MFP 3301 over eSCL (network),
  through both WIA 2.0 and WIA 1.0: `list`, and 300 DPI flatbed scans to gray
  PNG, color PNG and gray PDF (full 2550 x 3507 page).
- Not yet tested: macOS, Windows arm64, USB scanners, document feeders,
  duplex, and cancelling a scan in progress.

[0.1.0]: https://github.com/PneumaSolutions/pagescan/releases/tag/v0.1.0
