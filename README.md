# pagescan

Scan pages from flatbed and document-feeder scanners on Windows, macOS and Linux,
from the command line or as a Rust library.

`pagescan` is a single small executable with no runtime dependencies. Every
command prints one JSON object, so any language can drive it with a
subprocess call. It was built for screen-reader and accessibility software
that needs a dependable "scan a page" button, but it works for anything that
needs to get pages off a scanner.

- **Windows:** WIA 2.0, with an automatic WIA 1.0 fallback. USB scanners
  and network scanners using Windows' built-in eSCL (AirScan) driver both
  work. No .NET, TWAIN or extra drivers beyond the scanner's own.
- **macOS:** ImageCaptureCore, the framework behind Image Capture and
  Preview. It covers USB, shared and Bonjour (network/AirScan) scanners.
- **Linux:** SANE, loaded at run time (no build-time dependency). Any SANE
  backend works, including sane-airscan for driverless network scanners.
  Without SANE installed, errors carry the code `sane_missing`.
- **Output:** PNG, JPEG, or a single image PDF. Color or gray, 50 to 1200 DPI.

## Status

| Platform | Build | Tested on hardware |
| --- | --- | --- |
| Windows x64 | Yes | Yes: an HP Color LaserJet Pro MFP 3301 over eSCL (network), through both WIA 2.0 and WIA 1.0. `list`, plus flatbed scans in gray and color PNG and gray PDF at 300 DPI. |
| Windows arm64 | Configured in CI (not yet run) | No |
| macOS (Apple silicon and Intel) | Type-checks | **No. The macOS backend has not been run on a Mac or a scanner yet.** |
| Linux (x64, arm64) | Yes | SANE's virtual `test` scanner (flatbed, 10-sheet feeder) and a simulated eSCL network scanner through sane-airscan (flatbed, duplex feeder), in CI and on arm64. Not yet on a real scanner. |

Not yet tested anywhere: document feeders, duplex scanning, cancelling a
scan in progress, and USB scanners. See [QA checklist](#qa-checklist). Bug
reports with your scanner model are very welcome.

## Install

There are no published packages yet. Build from source with Rust 1.88 or
newer:

```
git clone https://github.com/PneumaSolutions/pagescan
cd pagescan
cargo build --release
```

The executable is `target/release/pagescan` (`pagescan.exe` on Windows).
Copy it anywhere. Once tagged releases exist, prebuilt binaries for Windows
x64, Windows arm64 and macOS (universal) will be attached to each GitHub
release.

## Command-line usage

### List scanners

```
pagescan list
```

```json
{
  "ok": true,
  "scanners": [
    {
      "id": "SWD\\Escl\\3ebf34d4-7062-4fdc-9f58-9c98295ca96e",
      "name": "HP Color LaserJet Pro MFP 3301 [0B5F1B]",
      "sources": [
        { "id": "SWD\\Escl\\3ebf34d4-7062-4fdc-9f5\\Flatbed", "kind": "flatbed", "duplex": false },
        { "id": "SWD\\Escl\\3ebf34d4-7062-4fdc-9f5\\Feeder", "kind": "feeder", "duplex": true }
      ]
    }
  ]
}
```

Output is shown pretty-printed here; the tool prints it on one line. No
scanners gives `"scanners": []`. If one scanner's sources cannot be read,
that scanner gets an `"error"` field and empty `sources`, and the rest of
the list is unaffected. This includes a driver that does not answer: each
scanner gets about 8 seconds, so `list` finishes even if one driver hangs.
On Windows, a network scanner listed through both Windows' eSCL driver and
the manufacturer's driver is shown once.

On macOS, `list` waits a few seconds so network scanners have time to appear.

### Scan

```
pagescan scan --device "SWD\Escl\3ebf34d4-7062-4fdc-9f58-9c98295ca96e" --dpi 300 --gray --format pdf --out C:\Scans
```

```json
{"ok":true,"pages":1,"files":["C:\\Scans\\scan-20261121-143005.pdf"],"format":"pdf","dpi":300,"color":"gray","error":null,"hresult":null}
```

| Option | Meaning |
| --- | --- |
| `--device ID` | Required. A scanner `id` from `list`. |
| `--out DIR` | Required. Folder for the output files. Created if missing. |
| `--dpi N` | 50 to 1200, default 300. The scanner must support it exactly; there is no silent fallback, and the error lists the values it does support. |
| `--color`, `--gray` | Color mode, default color. |
| `--format png\|jpeg\|pdf` | Default png. PNG and JPEG write one file per page (`PREFIX-001.png`, ...). PDF writes one file (`PREFIX.pdf`). |
| `--source auto\|flatbed\|feeder\|ID` | Default `auto`: the flatbed if there is one, else the feeder. A source `id` from `list` also works. |
| `--duplex` | Scan both sides (feeder only). |
| `--prefix NAME` | File name prefix, default `scan-YYYYMMDD-HHMMSS` (UTC). Up to 100 characters, with no path separators, `..`, or characters Windows does not allow in file names. Existing files are never overwritten: if a name is taken, nothing is saved and `error` says so. With the default prefix, a second scan in the same second gets `-2`, `-3`, ... added instead. |
| `--timeout SECONDS` | Give up after this long, default 900, at most 86400. |
| `--progress` | Print progress as JSON lines on stderr: `{"progress":40}`, `{"page":1}`. |

While a scan runs, writing the line `cancel` to its stdin stops it. Pages
already finished are still saved.

Exit codes: `0` success, `1` scanner or save error, `2` bad arguments. On
failure the JSON has `"ok": false` and an `error` message written to be read
aloud. If a feeder scan stops partway (a paper jam, for example), the
finished pages are still saved and listed in `files`.

The complete protocol is in [docs/protocol.md](docs/protocol.md).

## Calling it from other languages

### Python

```python
import json
import subprocess

EXE = "pagescan"  # or a full path, e.g. r"C:\Tools\pagescan.exe"

def run(*args):
    result = subprocess.run([EXE, *args], capture_output=True, text=True)
    return json.loads(result.stdout)

found = run("list")
if not found["ok"] or not found["scanners"]:
    raise SystemExit(found.get("error") or "No scanner found.")

device = found["scanners"][0]["id"]
scan = run("scan", "--device", device, "--dpi", "300", "--gray",
           "--out", "scans", "--format", "png")
if scan["ok"]:
    print("Scanned", scan["pages"], "page(s):", scan["files"])
else:
    print("Scan failed:", scan["error"], "Saved:", scan["files"])
```

To show progress or offer a Cancel button, start it with `subprocess.Popen`
and `--progress`. Read JSON lines from stderr, write `cancel\n` to stdin to
stop, and read the result from stdout when it exits.

### Node.js

```js
const { execFile } = require("node:child_process");

function pagescan(args) {
  return new Promise((resolve, reject) => {
    execFile("pagescan", args, (error, stdout) => {
      // Exit code 1 still prints JSON describing the failure.
      try { resolve(JSON.parse(stdout)); } catch { reject(error); }
    });
  });
}

(async () => {
  const found = await pagescan(["list"]);
  if (!found.ok || found.scanners.length === 0) throw new Error(found.error || "No scanner found.");
  const result = await pagescan(["scan", "--device", found.scanners[0].id,
                                 "--dpi", "300", "--out", "scans", "--format", "pdf"]);
  console.log(result.ok ? result.files : result.error);
})();
```

## Using it as a Rust library

```toml
[dependencies]
pagescan = { git = "https://github.com/PneumaSolutions/pagescan" }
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
scan or `list` then waits about 10 seconds for SANE and fails with an error
saying an earlier scan is still waiting for the driver.

Threading: on Windows the library runs each operation on its own thread
with its own COM apartment, so you can call it from any thread. On macOS,
call `scan` **from the main thread**. ImageCaptureCore delivers its
callbacks there, with no way to choose another thread, and the library runs
the main run loop while it waits. Calling `scan` from another thread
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
it had been used once, while WIA 1.0 saw it immediately. `pagescan` asks
both, merges the results, and scans through WIA 2.0 when it can open the
device, falling back to WIA 1.0 otherwise. Set the environment variable
`PAGESCAN_DEBUG=1` to print which interface was used on stderr.

**Windows: network (eSCL) scanners.** Make sure the scanner shows up in
Settings > Bluetooth & devices > Printers & scanners. Right after a scan, a
network scanner may answer "busy" for a few seconds. `pagescan` retries for
about 15 seconds before reporting "The scanner is busy."

**Windows: nothing listed.** Check that the "Windows Image Acquisition
(WIA)" service (`stisvc`) is running and that Windows' own Scan app can see
the scanner.

**macOS: permissions.** Scanners do not need camera permission, and a
command-line tool needs no Info.plist or `NSCameraUsageDescription` to use
ImageCaptureCore for scanners. Network scanners are found over Bonjour. On
macOS 15 and later, the Local Network privacy setting may apply to the *app*
that starts `pagescan` (your Python app, Terminal, or an IDE). If network
scanners do not appear, check System Settings > Privacy & Security > Local
Network for that app. USB scanners are not affected.

**macOS: scanner not found.** Check that Image Capture.app or Preview
(File > Import from Scanner) can see it. If the scanner needs a vendor
driver, install it first. `list` waits about 3 seconds after local devices
are listed so network scanners can appear; slow networks may need a second
try.

**macOS: "cannot be opened because the developer cannot be verified."**
Builds from CI are ad-hoc signed, not notarized. After checking where the
file came from, remove the quarantine flag with
`xattr -d com.apple.quarantine pagescan`, or build from source.

**Linux: "Scanning needs SANE".** Install SANE: `sudo apt install libsane1
sane-utils sane-airscan` (Debian, Ubuntu), `sudo dnf install sane-backends
sane-airscan` (Fedora). `scanimage -L` should then list the scanner; if it
does not, pagescan will not see it either. The error has the code
`sane_missing` in JSON and `ErrorKind::SaneMissing` in the library. A program
using the library looks for SANE once, so restart it after installing SANE.

**Linux: threading.** SANE is not reentrant, so the library runs one SANE
operation at a time (others wait, for at most about 10 seconds). Listing
runs on the calling thread; a scan runs on a thread of its own and hands
pages to the calling thread one at a time. `cancel()` may be called from
any thread: it sets a flag that the scan thread checks between reads (it
then calls `sane_cancel` itself); `sane_cancel` is called from another
thread only if the scan has not stopped 5 seconds later.

**macOS: source IDs.** On macOS, source IDs are always `flatbed` and
`feeder`.

## QA checklist

Please report results with your OS version and scanner model. Pneuma's full release QA plan, with test cases and release gates, is in [docs/qa-plan.md](docs/qa-plan.md).

- [ ] `list` finds a USB scanner (Windows, macOS)
- [ ] `list` finds a network/eSCL scanner (Windows: done; macOS)
- [ ] Flatbed scan at 150, 300 and 600 DPI, color and gray; the full page comes through
- [ ] PNG, JPEG and PDF output open correctly; PDF page size matches the paper
- [ ] Unsupported DPI gives an error listing the supported values
- [ ] Feeder scan of several pages, in order
- [ ] Duplex feeder scan
- [ ] Paper jam or empty feeder mid-scan: finished pages are saved, error is reported
- [ ] `cancel` on stdin stops a scan; finished pages are saved
- [ ] `--timeout` stops a stuck scan
- [ ] Library use from a GUI app's main thread (macOS)

## Origin and credits

pagescan grew out of the scanner component of Accessible Archive, a product
of Pneuma Solutions. The generic WIA scanning code was extracted, extended
(WIA 1.0 fallback, color modes, any DPI, output formats, macOS backend) and
released as open source.

Third-party licenses for the crates pagescan uses are listed in
[THIRD-PARTY-LICENSES.html](THIRD-PARTY-LICENSES.html).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). This project follows the
[Contributor Covenant](CODE_OF_CONDUCT.md). To report a security problem,
see [SECURITY.md](SECURITY.md).

## License

MIT. Copyright (c) 2026 Pneuma Solutions. See [LICENSE](LICENSE).
