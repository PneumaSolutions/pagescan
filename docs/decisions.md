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

- 2026-11-21 Quin Gillespie (Paperback), relayed by Mike: SANE support lives in pagescan, not in Paperback's wrapper crate, so other pagescan users get Linux too. Load it at run time. Report "SANE missing" separately from "no scanners found": a distinct error kind in the library and a distinct JSON code in the CLI, documented in docs/protocol.md.
- 2026-11-21 Nova: added `scan_with_pages` (per-page callback) for Paperback; the CLI contract is unchanged apart from the new optional `code` field.

- 2026-11-21 Quin Gillespie (code review), relayed by Mike: `scan_with_pages` streams. Pages handed to the callback are passed by value and not kept in `ScanOutcome::pages`, and only undelivered pages count toward `MAXIMUM_SCAN_BYTES`. `ScanOutcome` gains `delivered`.

- 2026-11-21 Nova (second independent review): on Windows and Linux the driver runs on a thread of its own, and the caller gives up on it 30 s after the timeout or a cancel, keeping the pages so far, so the library's timeout holds even when a driver hangs. Linux `cancel()` only sets a flag (the scan thread calls `sane_cancel`; a cross-thread call is the fallback after 5 s). On Windows a streaming scan makes the driver wait once two decoded pages are waiting. SANE's "ADF Back" is not a page source. macOS keeps scanning on the main thread, since ImageCaptureCore calls back only there; `ScanOptions::app_events` lets a GUI app keep responding.

## Open

- The macOS backend has never run on real hardware. That's QA's top item.
- Before going public: turn on private vulnerability reporting and branch protection on main.
