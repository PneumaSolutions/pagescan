# Security review: pagescan 0.1.0

Date: 2026-11-21. Reviewer: Nova (Claude), for Pneuma Solutions, before
team QA and open-source release.

Scope: all of `src/` (CLI, library, common code, Windows WIA 2.0 and 1.0
backends, macOS ImageCaptureCore backend; the Linux SANE backend was added
later and reviewed in finding 24), `Cargo.toml` and `Cargo.lock`,
the GitHub Actions workflows, and `SECURITY.md`. Method: manual code review,
plus `cargo audit`, `cargo deny check`, Linux tests, and clippy for the
Windows and macOS targets. The Windows and macOS code was reviewed and
type-checked here; its tests run in CI on real Windows and macOS runners,
but not against scanner hardware in this review.

Severity scale: High (memory corruption, writing outside the output
folder, or code execution), Medium (crash, hang or data loss reachable
from a scanner, driver or normal use), Low (hardening, robustness),
Info (no change needed, or a decision for the maintainers).

No High findings. Apart from finding 17 (a dangling delegate after a panic), no misuse of `unsafe` or FFI was found.

## Summary

| # | Severity | Finding | Status |
| --- | --- | --- | --- |
| 1 | Medium | No limit on total memory for one scan | Fixed |
| 2 | Medium | macOS: page decoding had no allocation limits and could exceed the page count | Fixed |
| 3 | Medium | macOS temp folder world-readable with a predictable name, not removed on panic | Fixed |
| 4 | Medium | Huge `--timeout` panics (Instant overflow) | Fixed |
| 5 | Medium | A hung driver hangs the CLI forever, despite `--timeout` and `cancel` | Fixed (watchdog) |
| 6 | Medium | Partial saves left unlisted files; default prefix collides within one second | Fixed |
| 7 | Low | `--prefix` accepted Windows device names and invalid characters | Fixed |
| 8 | Low | WIA 2.0 callback errors lost their message (cancel, timeout, limits) | Fixed |
| 9 | Low | Non-UTF-8 arguments/paths and closed stdout/stderr caused panics | Fixed |
| 10 | Low | stdin cancel reader: unbounded line, stops on invalid UTF-8 | Fixed |
| 11 | Low | WIA 1.0 temp file size checked from metadata, then read unbounded | Fixed |
| 12 | Low | macOS: page path from the driver was trusted | Fixed |
| 13 | Low | Scan-area pixel count could wrap on an absurd bed size | Fixed |
| 14 | Low | Workflows: actions not pinned to SHAs; release job token `contents: write` for every job | Fixed |
| 15 | Low | `rustix` 1.1.5 unsound advisory (RUSTSEC-2026-0486) | Fixed (1.1.6) |
| 16 | Low | SECURITY.md incomplete (WIA temp files, "private" macOS folder was not) | Fixed |
| 17 | Low | macOS: delegate pointers left dangling if a step panics | Fixed |
| 18 | Info | Cancel sent before the scan starts is lost | Open |
| 19 | Info | Output files use the default umask | Open |
| 20 | Info | macOS delegate: a re-entrant callback would panic | Open |
| 21 | Info | Release binaries are not code-signed, notarized or attested | Decision |
| 22 | Medium | `list` hung while one device's driver never answered | Fixed (follow-up, see below) |
| 23 | Info | A library caller that calls `list_scanners` repeatedly with a permanently hung driver leaks one thread per call | Open |
| 24 | Info | Linux SANE backend (run-time `dlopen` FFI): reviewed, see below | Reviewed |
| 25 | Info | Linux: a SANE backend that hangs inside `sane_read` or `sane_get_devices` blocks the calling thread | Open |

## Findings and fixes

### 1. Medium: no limit on total memory for one scan

Pages are held decoded in memory until the scan ends and `output::save`
runs. The per-page limits (250 megapixels) and the 500-page limit multiply
to hundreds of GB. An honest 500-page color feeder scan at 300 DPI is about
12.5 GB; a misbehaving driver could do worse. Running out of memory kills
the process and loses every page, since nothing is saved until the end.

Fix: `MAXIMUM_SCAN_BYTES` (4 GB of decoded pages, about 150 color or 450
gray letter pages at 300 DPI). `decode::check_total` is applied to each
page on WIA 2.0, WIA 1.0 and macOS. The scan stops with a readable error
and keeps (and saves) the pages already captured. Test:
`decode::tests::total_scan_memory_is_bounded`.

### 2. Medium: macOS decoding had no allocation limits

`decode_page` checked dimensions but decoded with the image crate's default
limits and auto-detected format. The Windows BMP path had its own limits;
the two had drifted. Separately, after a cancel the driver can keep
delivering pages during the grace period, and every reported file was
decoded, so the 500-page limit was not enforced on macOS.

Fix: new `common/decode.rs`, used by both backends: read the header, reject
empty or over-limit dimensions before allocating, then decode with
`max_image_width/height` set to the header values and `max_alloc` bounded.
macOS decodes at most `MAXIMUM_PAGES` files. Tests use crafted BMP and PNG
headers declaring 400-megapixel pages in a few bytes, top-down BMPs, zero
sizes, truncated and non-image data.

### 3. Medium: macOS temp folder

The scan folder was `$TMPDIR/pagescan-<pid>-<nanos>` created with the
default mode (usually 0755). `$TMPDIR` is per-user on macOS, but when it
points to a shared directory such as `/tmp`, other local users could read
scanned documents while a scan ran, or pre-create the name to make scans
fail. A panic between creating and removing the folder left the pages on
disk.

Fix: `tempfile::Builder` with a random name and mode 0700 set explicitly
(tempfile's default directory mode follows the umask, usually 0755; the
macOS CI test caught this), removed on drop, so also on early return or
panic, and closed explicitly right after decoding. Test
(macOS CI): `temp_folder_is_private_and_pages_must_be_inside_it`.

### 4. Medium: huge `--timeout` panics

`Instant::now() + options.timeout` panics on overflow, so
`--timeout 18446744073709551615` aborted on Windows and macOS with no JSON,
breaking the protocol. Library callers could hit the same.

Fix: the CLI accepts 1 to 86400 seconds (0 still means 1); the library
computes deadlines with `checked_add` (`crate::deadline`). Test:
`rejects_hostile_arguments_without_panicking`.

### 5. Medium: a hung driver hangs the CLI

The timeout and cancel are checked inside driver callbacks (Windows) or
between run-loop slices (macOS, which is bounded). On Windows, a driver
that stops calling back leaves `IWiaTransfer::Download` or `idtGetData`
blocked forever, and the calling app (a screen reader's "scan" button)
waits forever.

Fix: a CLI watchdog. If the scan has not returned 60 seconds after the
timeout, or 60 seconds after `cancel`, it prints a failure result
(`"ok": false`, `"files": []`) and exits with code 1. Exactly one of the
main thread and the watchdog prints. Documented in `docs/protocol.md`.
Trade-off: pages captured before the hang are lost in that case.

### 6. Medium: partial saves and same-second collisions

`output::save` stopped at the first existing file (or disk error) but left
the files it had already written, while the CLI reported `"files": []`,
so files existed that the client was never told about. A failed write left
a truncated file. And the default prefix has one-second resolution, so two
quick flatbed scans collided and the second scan's pages were discarded
after scanning.

Fix: `save` checks every target name first (`symlink_metadata`, so
dangling symlinks count as taken) and writes nothing on a clash
(`ErrorKind::AlreadyExists`); a failure partway removes the files that
call wrote, and `write_new` removes a partly written file. Files are still
created with `create_new` (O_EXCL), which never follows a symlink at the
final name. With the default prefix only, the CLI retries with `-2` to
`-99`. Tests: `a_name_clash_writes_nothing`,
`symlinks_at_target_names_are_not_followed`.

### 7. Low: `--prefix` validation

`/`, `\`, `:` and `..` were already rejected, so no traversal was possible.
Still accepted: Windows device names (`NUL`, `CON`, `COM1`; `NUL.pdf`
silently discards the PDF while reporting success on older Windows),
characters Windows forbids, control characters, trailing dots and spaces
(stripped by Windows, so the reported name differed from the file), and
unlimited length.

Fix: `output::validate_prefix`, checked at argument parsing (exit code 2)
and again in `save` for library callers. Test:
`prefixes_cannot_escape_or_name_devices`.

### 8. Low: WIA 2.0 callback errors lost their message

`IWiaTransferCallback` runs on a COM thread. The error text returned from
the callback (such as "The scan was cancelled.") is attached to that
thread, not to the worker calling `Download`, so users got a generic
"Unspecified error" instead.

Fix: callbacks record their reason in `CaptureState::failure`, and the scan
result uses it. The existing callback test now checks it.

### 9. Low: panics on unusual input or closed pipes

`std::env::args()` panics on a non-UTF-8 argument; `json!` with a
`PathBuf` panics on a non-UTF-8 path; `println!`/`eprintln!` panic when the
client has closed stdout or stderr (an `eprintln!` panic mid-scan would
discard the pages). Each broke the "always one JSON object" rule.

Fix: arguments are read with `args_os`; `--out` keeps the native path;
other values must be text (exit code 2 otherwise); paths in `files` are
converted lossily; output uses `writeln!` with errors ignored. Test:
`non_utf8_arguments_are_errors_or_native_paths`.

### 10. Low: stdin cancel reader

`read_line` buffered an unbounded line, and invalid UTF-8 ended the reader
silently, so a later `cancel` was ignored.

Fix: bytes are read in chunks of at most 1 KB, decoded lossily, trimmed,
compared case-insensitively. Test: `cancel_is_read_in_bounded_lines`.

### 11. Low: WIA 1.0 temp file read

The size was checked with `metadata`, then the file was read with
`fs::read`, so a file that grew in between was read whole.

Fix: `decode::read_file` reads with `take(MAXIMUM_PAGE_BYTES + 1)`.

### 12. Low: macOS page path from the driver

Any path the driver reported through `didScanToURL` was decoded.

Fix: only regular files whose canonical parent is the canonical temp
folder are read (symlinks are resolved first, so a link pointing outside
is refused).

### 13. Low: scan-area overflow

`set_full_area` computed `size * dpi / 1000` in `i64` and cast to `i32`,
which wraps for an absurd driver-reported bed size. Now saturates.

### 14. Low: GitHub Actions

Actions were referenced by moving tags (`@v4`), and the release workflow
granted `contents: write` to every job, including the build jobs that run
`cargo build` (and so every build script in the dependency tree). The tag
name was pasted into a PowerShell script with `${{ }}`; tag names can only
be pushed by maintainers, but environment variables are the safe pattern.

Fix: all actions pinned to full commit SHAs (checkout v7.0.1,
upload-artifact v7.0.2, download-artifact v8.0.2, cargo-deny-action
v2.1.3) with the version in a comment; workflow-level `contents: read`,
`contents: write` only on the release job; `persist-credentials: false` on
checkout; job timeouts; tag name passed through the environment;
`if-no-files-found: error`. The release job only runs for `v*` tags, and
the workflow can be run by hand as a packaging dry run. Added a cargo-deny
CI job (`deny.toml`) and `.github/dependabot.yml` to keep the SHA pins and
crates current. No secrets are used anywhere; the only token is the
built-in `GITHUB_TOKEN`. There is no `pull_request_target`.

### 15. Low: dependencies

`cargo audit` reported RUSTSEC-2026-0486 (rustix 1.1.5, unsound xattr
functions; reached through `tempfile`, and pagescan does not use xattr).
Updated to 1.1.6. After that, `cargo audit` and `cargo deny check`
(advisories, licenses, bans, sources) are clean, apart from duplicate-
version warnings for `syn` and `miniz_oxide`, which are harmless. All
crates come from crates.io; there are no git dependencies, no network or
telemetry crates, and no build-time downloads. `tempfile` is now a normal
dependency on macOS, and `THIRD-PARTY-LICENSES.html` was regenerated.

### 16. Low: SECURITY.md

It did not mention the WIA 1.0 temporary BMP files, called the macOS folder
private when it was 0755, and listed "the latest release" when none exists.
Rewritten to match the code, and it links this review.

### 17. Low: macOS delegate pointers left dangling on panic

`ICDeviceBrowser.delegate` and `ICDevice.delegate` are unretained (the
objc2 bindings mark the setters unsafe for this reason). The code cleared
them on every normal path, but if anything panicked between setting and
clearing (most plausibly a library caller's progress closure), the
`Delegate` was freed while ImageCaptureCore still pointed at it. A caller
that catches the panic and keeps running its run loop would then get a
callback on freed memory.

Fix: a `Detach` drop guard, declared after the delegate, that clears the
browser's and scanners' delegates and stops browsing on every exit path,
including unwinding.

## Checked, no issue found

- COM: interface pointers are `windows-rs` smart pointers (AddRef on clone,
  Release on drop); the device root is kept alive for the whole transfer;
  the COM apartment guard is declared first, so it is dropped after every
  COM object on that thread. Callbacks share state through `Arc<Mutex>`, so
  a driver that releases the callback late cannot cause a use-after-free.
- PROPVARIANT/BSTR: every PROPVARIANT is cleared by the `Property` guard,
  including `InitPropVariantFromCLSID` and vector attributes;
  `PropVariantToStringAlloc` results are freed with `CoTaskMemFree`; BSTRs
  are owned. `PropVariantToInt32Vector` writes into fixed buffers with the
  count clamped.
- Driver buffers: the WIA 2.0 `IStream` bounds every write, seek and
  resize at 1 GB, uses checked `i128` arithmetic for seeks, and validates
  null pointers. `BandedDataCallback` ignores the driver's buffer.
  `ReleaseStgMedium` deletes the WIA 1.0 temp file on every path.
- Device and item enumeration is capped (100 devices, item tree depth and
  count limits), so a hostile driver cannot loop forever there.
- objc2: delegate class implements only the methods it needs; device
  objects are retained (`Retained`) when added; delegates are cleared on the
  browser and the devices before the delegate is dropped (see 17). No blocks are used, so there are no
  block-lifetime issues. `selectedFunctionalUnit` is read as nullable.
- JSON: all output goes through `serde_json`, which escapes quotes,
  backslashes and control characters; driver-supplied names cannot break
  the one-line protocol. Test: `hostile_driver_strings_are_escaped_in_json`.
- No network listeners, no outbound connections, no telemetry, no secrets
  or keys in the repository or workflows. The only environment variable
  read is `PAGESCAN_DEBUG` (and, in debug builds only, `PAGESCAN_TEST_HANG`).
- PDF writer: built only from JPEGs pagescan itself encoded; offsets and
  lengths are computed, not parsed.
- `--out` is the user's chosen folder and is used as given (it may be
  anywhere the user can write); that is by design, not traversal.

## Follow-up: 22. Medium: one hung driver hangs `list`

Found in testing on Windows: `list` read every device's sources on one
thread joined with `thread::scope`, so a driver that never returned (HP's
vendor WIA driver for a network MFP, listed alongside the eSCL device)
hung the whole command for minutes. The scan watchdog (5) does not cover
`list`.

Fix: `common/listing.rs`. Enumeration runs on a detached thread with a
15 s limit, and each device's sources on its own detached thread, in its
own COM apartment, with an 8 s shared deadline. Checked for the new code:

- No COM pointer crosses threads. A worker receives an owned `String` ID
  and returns `Result<Vec<Source>, String>`; every COM object is created
  and released on the worker, after its `Apartment` guard (declared first,
  dropped last).
- An abandoned worker owns everything it touches. The caller only drops
  its channel receiver; a late `send` fails and is ignored. Nothing the
  worker uses is freed by another thread; if the process ends first, its
  COM references are leaked with the process, never released twice.
- The CLI flushes stdout and calls `TerminateProcess` when
  `stuck_driver_threads()` is non-zero, so DLL detach code cannot wait on
  state a stuck thread holds. stdout is flushed before; stderr is
  unbuffered.
- At most 101 worker threads per `list` (100 devices, capped as before).
- `pnp.rs`: fixed-size buffers passed as slices (the API is told their
  size), UTF-16 read up to the first NUL, property type checked before the
  16-byte GUID is read, the device list destroyed by a drop guard.
- `PAGESCAN_TEST_HANG` is read only in debug builds (`cfg!(debug_assertions)`).
- Duplicate removal only drops entries when an eSCL device shares a
  container ID with another (or, without container IDs, an identical name
  with a non-eSCL device), so different scanners are not merged. Tests:
  `different_scanners_are_never_merged` and the other `listing` tests.

## Follow-up: 24. Linux SANE backend (`src/linux`)

Added 2026-11-21. Scope: `ffi.rs`, `mod.rs`, `frame.rs`, `sources.rs`.

- **Library loading.** Only `libsane.so.1`, then `libsane.so`, by soname
  through the dynamic linker's normal search. No path comes from the
  scanner, the command line or a pagescan-specific environment variable
  (an environment that can set `LD_LIBRARY_PATH` or `LD_PRELOAD` already
  controls the process). A library is only accepted if all eleven SANE
  entry points resolve. The library is never unloaded, so function
  pointers copied out of it stay valid for the life of the process, and
  backend threads that outlive `sane_exit` (sane-airscan) never run
  unmapped code. Failure to load is `ErrorKind::SaneMissing`, not a panic.
  Test: `ffi::tests::a_missing_library_is_reported_as_sane_missing`,
  `a_library_without_sane_symbols_is_not_accepted`; CI runs the CLI on a
  runner without SANE and expects `"code":"sane_missing"`.
- **Declarations.** Types follow `sane/sane.h` 1.0 (`SANE_Word`/`Int`/
  `Bool` are C `int`, enums are `int`, `#[repr(C)]` structs and the
  constraint union). The union member read is always the one
  `constraint_type` names.
- **Concurrency.** SANE is not reentrant. All calls but `sane_cancel` run
  under one global lock from `sane_init` to `sane_exit`. `sane_cancel`,
  which the SANE standard allows asynchronously, is called by `cancel()`
  under a second lock that `close` also takes, and the handle is removed
  before `sane_close`, so it is never used after close.
- **Data from the backend is untrusted.** Strings are copied with a
  4096-byte limit and lossy UTF-8; null pointers give empty values. Lists
  (devices, sources, resolutions) are capped (256 entries) and option
  counts at 1000. A negative word-list count gives an empty list. Option
  value buffers are sized from the descriptor (clamped) and never smaller
  than what is written into them.
- **Frames.** `sane_get_parameters` is validated before any allocation:
  known format and depth only, positive width and line length, a line long
  enough for its width, and the existing page pixel (250 MP) and byte
  (1 GB) limits, also for frames of unknown height. `sane_read`'s reported
  length is clamped to the buffer, and data past the frame's limit stops
  the scan. Short frames keep only whole lines. Tests in
  `frame::tests` (hostile parameters, padding, 1/8/16-bit).
- **Memory across pages.** Each page goes through `decode::check_total`
  and the 500-page limit, as on the other platforms.
- **Test-only network code.** `tests/escl/fake_escl.py`, a simulated eSCL
  scanner used by CI, listens on 127.0.0.1 only and is not part of the
  crate or the binary.
- **No network access by pagescan itself.** Network backends
  (sane-airscan, vendor backends) talk to scanners on their own, as
  configured by the system.

### 25. Info: a hung SANE backend blocks the caller

The SANE backend runs on the calling thread. A backend that never returns
from `sane_read` or `sane_get_devices` blocks that thread; `cancel()`
calls `sane_cancel`, which unblocks well-behaved backends. The CLI's
watchdog still prints a result and exits 60 s after the timeout. A
library caller should run `scan` off its UI thread (Paperback does).

Resolved 2026-11-21 (second independent review): a scan now runs on a
thread of its own and the caller gives up on it 30 s after the timeout or
a cancel, keeping the pages so far. `cancel()` only sets a flag; the scan
thread calls `sane_cancel` itself between reads, and the cross-thread call
is a fallback after 5 s. Listing still runs on the calling thread, and an
operation waits at most 10 s for SANE held by a stuck scan.

## Open items

18. **Info: cancel before the scan starts.** `scan()` resets the cancel
    flag when it starts, so a `cancel` line read in the first instant,
    before that reset, is lost. Harmless in practice (the client can send
    it again); fixing it properly means a per-scan cancel token in the
    library API.
19. **Info: output file permissions.** Output files get the default
    umask (usually readable by other local users on macOS). Scans are often
    private documents; callers that care should choose a private `--out`
    folder. Changing the default would surprise users who share scan
    folders.
20. **Info: macOS delegate re-entrancy.** Delegate callbacks take a
    `RefCell` borrow. If ImageCaptureCore ever delivered a callback
    synchronously while pagescan held a borrow (it calls a few device
    getters under one), the program would panic inside an Objective-C
    callback and abort. Not expected from the framework's documented
    behavior; verify during hardware QA on macOS.
21. **Decision: release signing.** Release binaries are not code-signed on
    Windows (SmartScreen warnings) and only ad-hoc signed, not notarized,
    on macOS (Gatekeeper blocks them until the quarantine flag is removed).
    `SHA256SUMS.txt` is published with each release. Options for Pneuma:
    an Authenticode certificate and an Apple Developer ID with
    notarization, stored as GitHub environment secrets behind a protected
    `release` environment with required reviewers; and GitHub artifact
    attestations (`actions/attest-build-provenance`, needs `id-token:
    write` and `attestations: write` on the release job only).

23. **Info: thread per hung `list` call.** An abandoned worker stays
    blocked as long as the driver does. A long-running program that calls
    `list_scanners` repeatedly while a driver is permanently hung gains one
    blocked thread per call. Restarting the WIA service or the program
    clears them. The CLI is unaffected (one call per process).

Before the repository goes public, also enable **private vulnerability
reporting** (Settings > Code security), which SECURITY.md relies on, and
consider branch protection on `main` requiring the CI checks.

## Review 2026-11-24: Python and C bindings

Reviewer: Nova (Claude). Scope: `crates/pagescan-py` and
`crates/pagescan-ffi`, before the first review by Quin. The core crate is
unchanged by the bindings and its earlier findings stand. Method: manual
review of every `unsafe` block and every callback path, unit tests, a C
program linked against the shared library (run normally and built with
AddressSanitizer and UBSan against SANE's test scanner), and the Python tests
against the same scanner.

Checked, and what came of it:

- **Memory safety at the C boundary.** Every pointer argument is checked for
  NULL before use, and out pointers are set to NULL first, so a caller that
  ignores a failure gets NULL, not garbage. Text must be NUL-terminated
  UTF-8 and is validated (`InvalidArgument` otherwise). Values C chooses
  (source kind, color mode) are `int32_t`, never Rust enums, because an
  out-of-range value in a Rust enum is undefined behavior. Every `unsafe`
  block carries a SAFETY comment and `unsafe_op_in_unsafe_fn` is denied.
- **Fixed: `pagescan_buffer_free` trusted the caller's length.** It took
  `(pointer, length)` and rebuilt a boxed slice from them, so a wrong length
  was heap corruption. The length now lives in a 16-byte header in front of
  the buffer and `pagescan_buffer_free` takes only the pointer.
- **Fixed: freeing a borrowed page.** A page passed to a callback or held by
  a result belongs to the library; a `pagescan_page_free` on it would free
  memory the library frees again. Such pages carry a `borrowed` flag, and
  freeing one is refused with a last-error message. Only
  `pagescan_page_clone` makes a page the caller owns.
- **Use after free of handles.** Handles are plain boxed values; the API
  cannot detect a dangling one, so the rules are documented: frees are
  explicit, free(NULL) is a no-op, borrowed strings and pages die with their
  handle, and a handle must not be freed while another thread uses it.
  `pagescan_scan` copies the options at the start, so freeing them from a
  callback or after the call cannot dangle. A page handed to a callback lives
  on the scan's stack for the duration of that callback only, which the header
  says next to `pagescan_page_clone`.
- **Callback lifetimes.** Callbacks run on the thread that called
  `pagescan_scan`, with the caller's `user_data` unchanged, and nothing is
  held across them (no lock of ours is taken while one runs). A callback may
  call `pagescan_cancel` or return nonzero. Calling `pagescan_scan` from a
  callback fails cleanly (one scan at a time). Unwinding out of a callback
  (C++ exception, `longjmp`) is undefined and documented as forbidden.
- **Panics across FFI.** All exported functions, including the trivial ones,
  run inside `catch_unwind` and return a status or a safe default; the last
  error message is thread-local and set with `try_with`, so a panic during
  thread exit cannot panic again. Tested with an injected panic. The crate
  must stay on `panic = "unwind"`.
- **GIL deadlocks and Python object handling.** Blocking calls run inside
  `Python::detach`; the callbacks run on the same thread and re-take the GIL
  with `Python::attach`, so no lock ordering exists to invert. Nothing owned
  by Python is created or dropped while the GIL is released: callbacks are
  held as `Py` values that are only used and dropped inside `attach` or after
  `detach` returns (one exception: when `start_scan` is refused, its unused
  callback is dropped inside `detach`, and PyO3 defers that release until the
  GIL is next held), and the slot holding a callback's exception is a plain
  mutex that is never held across a Python call. The Python tests assert
  that another thread runs while a scan does. An exception or Ctrl-C in a
  callback cancels the scan and is raised after it returns.
- **Resource limits.** Unchanged from the core (page, scan and DPI limits
  apply before anything reaches a binding). `pagescan.save` copies the pages
  it saves, so memory briefly doubles for a very long scan; stream with
  `on_page` instead of keeping thousands of pages.
- **Dependencies.** pyo3 and cbindgen added. cbindgen (MPL-2.0) is a build
  tool that generates the header and is not linked into anything shipped;
  `deny.toml` allows it by name. `cargo deny` and `cargo audit` are clean.

Open: the macOS run loop, permission and event-dispatch behavior inside a GUI
app, with Python or C, has not been run (needs a Mac, a scanner and an app).
