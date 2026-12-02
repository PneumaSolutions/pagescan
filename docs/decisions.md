# pagescan decisions

Dated decisions, with who made them. Newest last.

- 2026-11-20 Mike Calvo: open-source the flatbed scanner driver originally written for Accessible Archive, so there's an open-source scanning option (first user: QUILL, by Jeff Bishop / Community Access). Keep it in Rust; QUILL calls it as a CLI.
- 2026-11-21 Nova: the AA-specific parts (sign-in, upload, Windows service, installer, UI) were left out. The scanning code is kept, and credit for where it came from is in the README.
- 2026-11-21 Nova: on Windows, WIA 2.0 is used first, with a WIA 1.0 fallback. Network eSCL scanners such as the HP Color LaserJet Pro MFP 3301 only enumerate through WIA 1.0 on some systems.
- 2026-11-21 Mike: add macOS support (ImageCaptureCore through objc2), and make the package ready to publish. It's renamed from wia-scan to pagescan.
- 2026-11-21 Mike: MIT license, copyright Pneuma Solutions. The repo stays private (PneumaSolutions/pagescan) for Matt's code review and team QA. Pneuma releases it publicly.
- 2026-11-21 Mike: official release binaries will be signed with Pneuma's Windows certificate and Apple Developer ID, with Apple notarization, but only after code review and QA. Forks build and sign their own copies. Signing secrets are added by whoever holds them, as protected GitHub environment secrets, and are only used on release tags.
- 2026-11-21 Nova: security review done (SECURITY_REVIEW.md). Each scan has a 4 GB total memory cap, about 150 color or 450 gray pages at 300 DPI; it can be raised if needed.
- 2026-11-21 Nova: `list` gives each device 8 s to answer (15 s for enumeration) and merges duplicate entries for one physical scanner. This fixes an intermittent hang caused by HP's vendor WIA driver.

- 2026-11-21 Mike: if the macOS backend fails its first real-hardware test, release the Windows version anyway and ship macOS separately when it's ready. Linux (SANE, loaded at run time) is being added at Quin's request for Paperback.
- 2026-11-21 Quin Gillespie (Paperback), relayed by Mike: SANE support lives in pagescan, not in Paperback's wrapper crate, so other pagescan users get Linux too. Load it at run time. Report "SANE missing" separately from "no scanners found": a distinct error kind in the library and a distinct JSON code in the CLI, documented in docs/protocol.md.
- 2026-11-21 Nova: added `scan_with_pages` (per-page callback) for Paperback; the CLI contract is unchanged apart from the new optional `code` field.

- 2026-11-21 Quin Gillespie (code review), relayed by Mike: `scan_with_pages` streams. Pages handed to the callback are passed by value and not kept in `ScanOutcome::pages`, and only undelivered pages count toward `MAXIMUM_SCAN_BYTES`. `ScanOutcome` gains `delivered`.

- 2026-11-21 Nova (second independent review): on Windows and Linux the driver runs on a thread of its own, and the caller gives up on it 30 s after the timeout or a cancel, keeping the pages so far, so the library's timeout holds even when a driver hangs. Linux `cancel()` only sets a flag (the scan thread calls `sane_cancel`; a cross-thread call is the fallback after 5 s). On Windows a streaming scan makes the driver wait once two decoded pages are waiting. SANE's "ADF Back" is not a page source. macOS keeps scanning on the main thread, since ImageCaptureCore calls back only there; `ScanOptions::app_events` lets a GUI app keep responding.

- 2026-11-22 Nova (Fable's independent review of Paperback scanning and pagescan): `ScanOptions::timeout` is an inactivity timeout, one shared clock (`common/activity.rs`) touched on every driver delivery and again when the caller's `on_page` returns; a driver parked by back-pressure keeps it fresh. macOS `list_scanners` hops to the main queue itself when called off the main thread, with a bounded wait so a blocked main thread produces an error, not a deadlock; `scan` stays main-thread-only because its callbacks borrow the caller's state. Windows scans each get their own stop flag; `cancel()` reaches the current scan only.

- 2026-11-24 Matt Campbell (#scribe-dev), approved by Mike: drop the CLI. ImageCaptureCore expects to run in the app's own process, run loop and permission context, and an extra executable made QUILL's developers ship and locate it. Ship a PyO3 Python module (abi3, prebuilt wheels for Windows x64, macOS universal2, Linux x86_64; unsigned) and a C API (shared library, cbindgen header, opaque handles, status codes plus last-error string, callbacks with user data, `catch_unwind` at every boundary; unsigned). Every blocking call releases the GIL and callers use a worker thread. The core API is not redesigned: calls stay blocking. Layout and CI follow scribe-api-client (workspace of crates, maturin wheels).
- 2026-11-24 Nova: on macOS `scan` still has to run on the main thread (the core's rule, ImageCaptureCore calls back there), so the "use a worker thread" advice is for Windows and Linux; macOS GUI apps call `scan` from the main thread with `app_events` and `list_scanners` from any thread. The README says so. To be checked on a Mac in Paperback.

## Review 2026-11-22

Findings from ~/work/reviews/fable-paperback-scanning-2026-11-22.md that live in pagescan, and their fixes. The rest are Paperback's (H1's Paperback side and its watchdog, M1 to M3, M6, M9, L1, L2, L6, L7, L10) and are not touched here.

- H1 (library side): the deadline was fixed at the start. Now an inactivity timeout; time in `on_page` does not count; the CLI watchdog follows. Tests: `activity`, `worker`, `delivery`, CLI `is_stuck`, SANE test backend (run longer than the timeout), Windows back-pressure.
- H2 (library side): macOS `list_scanners` from a non-main thread posts to the main queue and waits, bounded. Rule documented in the crate docs, README and CHANGELOG: the main thread must run its run loop and must not block on the call. Tests: `main_hop` (runs elsewhere, never-run job gives an error, late job skips work, started work is waited for). Paperback can now call `list` on its worker thread; it need not run it on the UI thread.
- M4: Linux gray mode skips dithered, halftone and line-art modes and accepts "True Gray"; after setting it, depth under 8 tries the next candidate. Tests on Brother-style and ordinary mode lists.
- M5 (library message): "not found" no longer names the CLI. Paperback still needs to re-list and match by name.
- M7: per-scan stop flag on Windows, set for good when a thread is abandoned. Test: a new scan leaves an abandoned scan's flag alone, and `cancel` reaches only the current scan.
- L3: WIA 1.0 reports the stop reason when a stopped transfer leaves a half-written page.
- L4: WIA 2.0 treats a stream that was asked for but never written as no page.
- L5: the Linux `sane_cancel` nudge runs on a helper thread. Test: a blocking nudge does not hold the caller.
- L8: macOS stops the scanner when a page fails to decode. Not testable without hardware; type-checks.
- L9 (library message): the SANE lock error now says "scan or scanner search".
- M8 (pagescan half): macOS scans each get their own cancel flag (`ScanFlag`, mirroring M7); `cancel()` reaches only the current scan, scanner searches have no flag so a stale cancel can never abort listing, and cancel is checked while browsing, opening the session and selecting the unit, returning "The scan was cancelled." promptly. Tests: flag scoping, stale cancel, older scan finishing. The connecting path itself needs hardware.
- Windows and macOS changes are checked by clippy for x86_64-pc-windows-gnu and both Apple targets here, and by CI tests on those platforms; no hardware run.

- 2026-12-02 Quin: the macOS backend is tested on hardware, an HP OfficeJet 5200 series over the network, inside Paperback: listing, flatbed, feeder, duplex and cancel. The macOS fixes on main came from that testing.
- 2026-12-02 Quin: the first crates.io release of `pagescan` is published from Matt's crates.io account, not a personal one of Quin's. Later versions publish from `release.yml` with trusted publishing, like scribe-api-client.

## Open

- Before going public: turn on private vulnerability reporting and branch protection on main.
