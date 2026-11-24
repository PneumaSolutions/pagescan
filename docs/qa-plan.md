# pagescan release QA plan

> **2026-11-24: the command-line tool was removed** in favor of Python and C
> bindings (see the changelog). The case IDs and steps below that say
> `pagescan list`, `pagescan scan`, stdin `cancel`, exit codes or "the
> executable" were written for the CLI and still describe what to check, but
> must be re-expressed against the bindings (the Python module is the easiest
> way to drive them by hand: `pagescan.list_scanners()`, `pagescan.scan(...)`,
> `pagescan.cancel()`) before the next QA cycle. The CLI-contract cases
> (`PS-CLI-*`) are retired; the C and Python surfaces need their own cases,
> including macOS: `scan` on the main thread of a GUI app with `app_events`,
> permissions prompts for the app, and Stop. This is a follow-up.

This plan says how Pneuma tests a pagescan release before it is signed and published. It replaces ad hoc testing with a fixed core suite that runs every release, plus exploratory sessions that rotate between testers.

Files:

- `docs/qa-plan.md` (this file): the approach, gates, environments, charters, bug template and how to run a cycle.
- `docs/qa/test-cases.yaml`: every test case with steps, expected results and evidence, the environment matrix, the charters and the tester roster. This is the file to load into Ops Hub.
- `docs/qa/assign.py`: makes each cycle's assignments from a seed, so they can be reproduced.

The product facts behind this plan come from `README.md`, `docs/protocol.md`, `docs/architecture.md`, `docs/decisions.md`, `SECURITY_REVIEW.md` and `CHANGELOG.md`. When those change, update the cases in the same commit.

## The approach

Two layers, every release.

1. **Core regression suite.** A fixed list of test cases with permanent IDs (`PS-CLI-001` and so on). Every P1 case must pass on every environment it lists before the build can be signed. The same IDs every release means results can be compared over time, a retest points at the exact case that failed, and Ops Hub can link bugs to them.
2. **Rotating exploratory charters.** Short, timeboxed sessions with a mission ("explore cancel at every moment to find hangs and orphan files"). Each tester gets a different set each release, on one of their own machines, with the hardware and screen reader varied. These find the bugs a fixed script never will.

Assignments come from `assign.py`, seeded with the release string (`pagescan@0.1.0-rc.1`). The seed makes the draw random but repeatable: anyone running the same command on the same files gets the same list, so nobody can quietly reshuffle, and a disputed assignment can be checked.

Why this mix, rather than all standardized or all random:

- Fully standardized tests make every tester repeat the same path on the same kind of machine. They catch regressions but stop finding new bugs after a few releases.
- Fully random tests find new things but give no guarantee that the release gate (signing, macOS, feeders) was ever covered, and no stable history.
- The core suite guarantees coverage of what must never break. The charters spread human curiosity across areas and hardware that would otherwise be skipped. Weighting charters by risk and by how long since they last ran means nothing is ignored for long.
- The script also spreads core cases across testers by the machines they own, so the matrix (Windows x64 and arm64, Apple silicon and Intel, USB and network, flatbed, feeder and duplex) is covered by whoever has that hardware, balanced by each person's time (`capacity` in the roster: Shawn 1.0, Jack 0.5, Mike 0.3).

A third, small layer is **release-focused** testing: when a release changes an area, pass it as `--focus` (for example `--focus cancel,macos`) so charters for that area are assigned first.

## Scope

In scope:

- The `pagescan` CLI and its JSON protocol (version 1), on Windows x64, Windows arm64 and macOS (universal binary: Apple silicon and Intel).
- Listing and scanning through WIA 2.0, the WIA 1.0 fallback and ImageCaptureCore: USB, Windows eSCL (network) and macOS Bonjour scanners; flatbed, feeder and duplex.
- PNG, JPEG and PDF output; DPI, color mode, source, prefix, timeout, progress and cancel.
- Safety behavior from `SECURITY_REVIEW.md`: never overwrite, no partial files, bounded memory, hung-driver deadlines and the watchdog, the private macOS temp folder.
- The Rust library API shown in the README (run by a developer).
- Release artifacts: zips, `SHA256SUMS.txt`, Authenticode signatures, Developer ID signature and notarization.

Out of scope: TWAIN, transparency units, Linux (not supported), scanner vendors' own apps, and QUILL or other callers (they have their own QA; pagescan only promises the protocol).

Known open items to watch rather than fail: a `cancel` sent in the first instant before the scan starts can be lost (review item 18); output files use the default umask (item 19).

## Release gates

There are two gates, like the RIM two-stage process: one before signing, one on the signed files before publishing.

### Gate 1: release candidate (blocks signing)

All of these must be true for the exact commit to be tagged and signed:

1. CI is green on the commit (PS-REL-001).
2. Every P1 case has a Passed result in Ops Hub on every environment in its `run_on` list, for this build.
3. Every P2 case has a result. A P2 failure blocks unless Mike records a waiver in the Ops Hub sign-off, with the reason.
4. No open Critical or High bug against this build.
5. Every assigned charter has session notes, and every bug from them is triaged (fixed, or deferred with a severity of Medium or lower).
6. README Status, CHANGELOG "Tested" and the draft release notes match what actually passed (PS-REL-009). Anything not tested still says so.

Special rule for 0.1.0: the macOS backend has never run on a scanner. If macOS P1 cases fail and Windows passes, Mike decides whether to ship Windows only (with macOS marked experimental) or hold the release.

### Gate 2: signed build (blocks publishing)

On the signed artifacts, downloaded from the draft release:

1. PS-REL-002 to PS-REL-008 pass: artifacts complete, checksums verify, Authenticode valid on x64 and arm64, Developer ID with hardened runtime, notarized and accepted by Gatekeeper on a quarantined download, and a hardware smoke test with the signed binaries.
2. `SHA256SUMS.txt` was regenerated after signing (signing changes the files).
3. For the first public release: private vulnerability reporting and branch protection are on (PS-REL-010).

### Severity

- **Critical:** crash or hang with no JSON result; a file overwritten or lost; output outside the chosen folder; protocol broken (no JSON, wrong field types); invalid or missing signature on a release file.
- **High:** a P1 case fails on a gate environment; wrong pages, wrong order or wrong DPI; a readable error missing where the protocol promises one.
- **Medium:** a P2 failure, a confusing error message, a workaround exists.
- **Low:** wording, docs, cosmetic.

## Environments and hardware matrix

Dimensions (these words are the tags in the roster): OS `windows` or `macos`; architecture `x64`, `arm64` or `intel`; connection `usb`, `escl` (Windows built-in network driver) or `bonjour` (macOS network); source `flatbed`, `feeder`, `duplex`.

The gate matrix, each covered by at least one tester per release:

- Windows 11 x64, USB flatbed
- Windows 11 x64, network eSCL flatbed
- Windows 11 arm64 (any scanner)
- macOS on Apple silicon, USB
- macOS on Apple silicon, network (Bonjour)
- macOS on Intel (any scanner)
- Windows with a duplex feeder
- macOS with a duplex feeder

OS versions: Windows 11 24H2 or later for gate runs (Windows 10 22H2 best effort). macOS 26 and 15 for gate runs (macOS 14 best effort).

Hardware we know about today: Mike's HP OmniBook with the HP Color LaserJet Pro MFP 3301 (network eSCL, feeder, duplex). Shawn's and Jack's machines in the roster are placeholders: please correct the tags in `test-cases.yaml`.

Gaps the script reports with the current roster (each blocks a gate row until filled):

- No Windows on Arm PC (Snapdragon laptop, or Windows 11 arm64 in Parallels on an Apple silicon Mac with USB pass-through).
- No Mac on a network with a Bonjour scanner (a Mac on the same network as any AirScan printer works).
- No Mac with a document feeder.

Record every run's machine in Ops Hub as a Test Environment (OS build, chip, scanner model, connection, screen reader and version). Ops Hub freezes it with the result.

## Setup on each machine

Use the release build from the draft GitHub release (or the CI artifact for an RC). Put it in a folder such as `C:\QA\pagescan` or `~/qa/pagescan` and open a console there.

Windows, PowerShell. Pick the first scanner:

```
$dev = (.\pagescan list | ConvertFrom-Json).scanners[0].id
```

Windows, read any result one field per line (easier with a screen reader than one long line):

```
.\pagescan list | ConvertFrom-Json | ConvertTo-Json -Depth 6
```

Windows, exit code of the last command:

```
$LASTEXITCODE
```

macOS, Terminal (zsh). Pick the first scanner:

```
dev=$(./pagescan list | jq -r '.scanners[0].id')
```

macOS, read a result one field per line (jq is built into macOS 15 and later; otherwise use `python3 -m json.tool`):

```
./pagescan list | jq .
```

macOS, exit code:

```
echo $?
```

In the YAML steps, `$dev` means your scanner id: in PowerShell write `$dev`, in zsh write `"$dev"`. Save outputs as you go (PowerShell: `| Tee-Object -Append results.txt`; zsh: `| tee -a results.txt`) and attach `results.txt` to the Ops Hub result as evidence.

Tips: run cancel tests in the console itself, because typing `cancel` and Enter goes to pagescan's stdin. For anything visual (cropping, color, rotation) use OCR or ask a sighted reviewer, and say which in the evidence.

## Test cases

Full steps, expected results and evidence are in `docs/qa/test-cases.yaml`. 56 cases: 35 P1, 19 P2, 2 P3. Priority: P1 must pass for the gate, P2 must pass or be waived by Mike, P3 runs when time allows.

CLI contract (docs/protocol.md):

- PS-CLI-001 P1: version and help print text, exit 0
- PS-CLI-002 P1: missing arguments give one JSON line, exit 2
- PS-CLI-003 P1: invalid DPI, format and timeout values rejected before scanning
- PS-CLI-004 P2: unsafe `--prefix` values refused (CON, NUL, slashes, `..`, trailing dot, over 100 characters)
- PS-CLI-005 P2: every error message reads well with a screen reader
- PS-CLI-006 P1: unknown device id gives exit 1
- PS-CLI-007 P1: output shape matches protocol version 1
- PS-SCAN-011 P2: `--progress` JSON lines on stderr only

Listing:

- PS-LIST-001 P1: USB scanner listed (Windows x64, arm64, Apple silicon, Intel)
- PS-LIST-002 P1: network scanner listed (eSCL, Bonjour)
- PS-LIST-003 P1: no scanners gives an empty list, exit 0
- PS-LIST-004 P1: feeder and duplex reported correctly
- PS-LIST-005 P2: duplicate network scanner listed once
- PS-LIST-006 P1: unreachable scanner does not hang `list`
- PS-LIST-007 P2: simulated hung driver (debug build) cut off at 8 seconds (developer)
- PS-LIST-008 P2: device ids stable across restarts
- PS-LIST-009 P2: macOS Local Network permission

Scanning and sources:

- PS-SCAN-001 P1: flatbed scan with defaults, every gate environment
- PS-SCAN-003 P1: DPI sweep gives the right pixel size
- PS-SCAN-004 P1: unsupported DPI lists supported values, no fallback
- PS-SCAN-005 P2: source auto, flatbed, feeder and source id
- PS-SCAN-006 P1: multi-page feeder keeps page order
- PS-SCAN-007 P1: duplex order, and a clear error for duplex on a flatbed
- PS-SCAN-009 P1: empty feeder error
- PS-SCAN-012 P2: busy network scanner retried
- PS-SCAN-013 P2: WIA 1.0 fallback
- PS-SCAN-014 P3: scanner in use by another program

Output files:

- PS-SCAN-002 P1: PNG, JPEG and PDF in color and gray
- PS-SCAN-008 P1: PDF page size matches Letter and A4
- PS-OUT-001 P1: output folder created, accented path
- PS-OUT-002 P1: never overwrite
- PS-OUT-003 P2: failed save leaves no partial files
- PS-OUT-004 P2: output usable with OCR and assistive technology

Cancel, timeouts, hung drivers and limits:

- PS-SCAN-010 P1: paper jam keeps finished pages
- PS-ROB-001 P1: cancel from stdin
- PS-ROB-002 P1: cancel mid-feeder keeps finished pages
- PS-ROB-003 P1: `--timeout` enforced
- PS-ROB-004 P1: scanner lost mid-scan, result within timeout plus 60 seconds
- PS-ROB-005 P2: Ctrl+C leaves no temp files
- PS-ROB-006 P2: 4 GB memory cap stops a huge duplex scan and keeps pages
- PS-ROB-007 P3: twenty scans in a row

macOS:

- PS-MAC-001 P1: universal binary native on both chips
- PS-MAC-002 P2: temp folder private (0700) and removed
- PS-MAC-003 P2: rapid cancel never crashes (review item 20)

Library (developer):

- PS-LIB-001 P2: README example builds and scans
- PS-LIB-002 P2: macOS calls off the main thread return an error

Release and signing (Gate 2):

- PS-REL-001 P1: CI green on the tag commit
- PS-REL-002 P1: artifacts complete
- PS-REL-003 P1: checksums verify on Windows and macOS
- PS-REL-004 P1: Authenticode valid and timestamped, x64 and arm64
- PS-REL-005 P2: SmartScreen and Defender accept the download
- PS-REL-006 P1: Developer ID, timestamp, hardened runtime
- PS-REL-007 P1: notarized; quarantined Safari download runs with no Gatekeeper dialog
- PS-REL-008 P1: signed binaries pass a hardware smoke test
- PS-REL-009 P1: version, CHANGELOG and README status match the results
- PS-REL-010 P1: repo ready to go public (first public release)

Notarization note: a bare command-line binary cannot have its notarization ticket stapled (stapling works on apps, disk images and installer packages). Gatekeeper checks the ticket online on first run, so PS-REL-007 needs an internet connection. If offline first-run matters, ship the macOS build inside a signed, notarized, stapled `.pkg` or `.dmg` instead of a zip.

## Exploratory charters

Twelve charters rotate between testers (full text in the YAML). A charter is a mission, not a script: explore the target, with the resources given, to find a kind of problem.

- PS-CH-01: your own scanner, your own way
- PS-CH-02: macOS first contact (high risk until macOS has passed a release)
- PS-CH-03: feeder torture
- PS-CH-04: cancel and timeout at every moment
- PS-CH-05: hostile network conditions
- PS-CH-06: calling pagescan from a real program
- PS-CH-07: paths, names and folders
- PS-CH-08: Windows driver zoo
- PS-CH-09: Windows on Arm
- PS-CH-10: image quality review with a sighted partner
- PS-CH-11: first-time user from the release page
- PS-CH-12: sleep, wake and long sessions

Running a session:

1. Start a timer for the charter's timebox (45 to 90 minutes). Stay on the mission; note side ideas for later.
2. Keep plain-text notes as you go: what you tried, what happened, questions.
3. At the end, write the session report (below) and attach it to the charter's result in Ops Hub (or post it in the release thread until charters are in Ops Hub).
4. File a bug for each problem, linked to the session.

Session report:

```
Charter: PS-CH-04 Cancel and timeout at every moment
Tester / machine / screen reader: Jack / jack-mac (Intel, macOS 15.3) / VoiceOver
Build: pagescan 0.1.0-rc.1 (commit abc1234)
Time spent: 50 of 45 minutes
What I covered:
What I did not get to:
Bugs filed: #NNNN, #NNNN
Questions and surprises:
Suggested new core case (if any):
```

A charter that finds the same kind of bug twice should become a core case. Add it to the YAML with the next free ID.

## Reporting bugs in Ops Hub

Every bug is an Ops Hub ticket of type Bug in product pagescan. Ops Hub requires QA on every bug: link the failed test result (or the charter session) when you file it, using "Create bug from failure" on the result when you can, so the ticket's QA job is linked from the start.

Title: short and specific, starting with the area. Example: `Cancel: second scan after cancel fails on Canon LiDE 400 (macOS)`.

Body:

```
Build: pagescan 0.1.0-rc.1, commit abc1234, artifact pagescan-v0.1.0-rc.1-macos-universal.zip (signed: no)
Test: PS-ROB-001 step 3 (run link)   or   Charter: PS-CH-04 (session link)
Environment: MacBook Air M2, macOS 15.3, Canon LiDE 400 over USB, VoiceOver
Severity: High   Release blocker: yes
Frequency: 3 of 3 tries

Steps:
1. ...
2. ...

Expected: (from the test case)
Actual: (what happened, exact JSON line and exit code)

Evidence: results.txt, progress.txt, PAGESCAN_DEBUG=1 stderr, crash report if any
Notes: (workaround, first build where it appeared)
```

Rules:

- One bug per ticket. Paste the exact JSON output; it is the most useful evidence.
- No customer documents in scans or attachments. Scan test pages only.
- **Retest rule:** a bug closes as Fixed only after a later passed attempt of the same test case, on a build that contains the fix, is linked to the ticket. Ops Hub enforces this. The person who found it retests where possible, on the same environment. If the fix cannot be retested (hardware gone), close with a different resolution and say why, never as Fixed.
- A failed retest stays on the same ticket with the new result linked; do not open a duplicate.

## How to run a QA cycle (for Shawn and Jack)

1. **Build posted.** Matt or Nova posts the RC in the release thread (for example "pagescan 0.1.0-rc.1 is up", with the CI run link) and creates the release and build in Ops Hub.
2. **Make the assignments.** Shawn runs, on any machine with Python and PyYAML (or asks Nova to run it and post the result):

   ```
   python3 docs/qa/assign.py --release 0.1.0-rc.1 --history docs/qa/cycles --json docs/qa/cycles/0.1.0-rc.1.json
   ```

   Add `--focus` with the areas the release changed. Add `--testers shawn,jack` if Mike is not testing this cycle. Commit the JSON file so the next cycle knows what ran.
3. **Create the runs in Ops Hub.** One frozen plan per suite (release gate, full regression) for the release, one run per tester, with the cases the script gave them. Fix any "Problems" the script lists (missing hardware) by borrowing a machine or by recording the gap for Mike.
4. **Test.** Each tester picks their Test Environment in the run, then goes one test and one step at a time, recording Pass, or Failed with what actually happened, and attaching evidence. Then the charters, with session notes.
5. **File bugs** as above, linked to the failed result.
6. **Daily status** in the release thread, short, like the RIM posts:

   ```
   pagescan 0.1.0-rc.1, Shawn: core 28 of 30 passed, 2 failed (#NNNN, #NNNN). Charters PS-CH-02 and PS-CH-06 done, 1 bug.
   ```

7. **Fix and retest.** For each fix, a new RC. Retest the failed cases on the new build and link the passed results to the tickets. If the fix touched shared code (listing, decode, output, the CLI), rerun the release gate suite on one Windows and one macOS machine.
8. **Gate 1.** Shawn opens Review readiness and sign-off for the build in Ops Hub. When it shows no failed, blocked or not-run results and the gate list above is satisfied, Shawn says so in the thread, and Mike (or the person he names) records the approval.
9. **Sign and Gate 2.** The release manager signs, notarizes, regenerates checksums and updates the draft release. Testers run the signed-build suite on the downloaded files.
10. **Publish.** After Gate 2 passes, publish the release and update README Status and CHANGELOG. Post "pagescan 0.1.0 released" in the thread.

A small bug-fix release still runs the release gate suite and the signed-build suite; assign only P1 core cases and one charter each (`--priorities P1 --per-tester 1`).

## Loading into Ops Hub

Ops Hub has no product for pagescan yet and no bulk import. To load this plan:

- Product `pagescan`, with the components listed at the top of `test-cases.yaml`.
- One test case per entry: key, title, component, objective, prerequisites (`preconditions`, plus an "Evidence to record" line from `evidence`), structured steps (action and expected result), and the overall expected outcome (`expected`).
- Suites: "pagescan release gate" (P1), "pagescan full regression" (P1 and P2), "pagescan extended" (P3), "pagescan signed-build check" (release component). Ops Hub has no priority field, so suites carry priority.
- `run_on` entries map to Ops Hub's variant coverage: each entry is a required combination, so the run is not complete until each has a result.
- Charters can be loaded as test cases with one step ("Run the charter for N minutes; attach the session report") in a suite "pagescan charters", so their results and bugs live in Ops Hub too.

Until an importer exists, the cases can be entered by hand once (about two hours), or added by a small seed script in the Ops Hub repo, which is Ops Hub's own decision to make.
