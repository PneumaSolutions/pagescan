# wia-scan

Scan pages from Windows flatbed and document-feeder scanners, from the command
line or as a Rust library. It talks to scanners through Windows Image
Acquisition (WIA 2.0), which ships with Windows, so there is no driver, .NET
runtime or TWAIN layer to install beyond the scanner's own WIA driver.

The command-line tool prints one JSON object on stdout for every command, so
any language can drive it. It was written to be easy to call from screen-reader
and accessibility tools.

## Build

Requires Rust 1.88 or newer and Windows x64.

```
cargo build --release
```

The program is `target\release\wia-scan.exe`. It is a single file with no
runtime dependencies.

## Usage

List scanners:

```
wia-scan list
```

```json
{"ok":true,"scanners":[{"id":"{6BDD1FC6-810F-11D0-BEC7-08002BE10318}\\0000","name":"Canon LiDE 300","sources":[{"id":"0000\\Root\\Flatbed","kind":"flatbed","duplex":false}]}]}
```

Scan:

```
wia-scan scan --device "{6BDD1FC6-810F-11D0-BEC7-08002BE10318}\0000" --dpi 300 --gray --out C:\Scans --format pdf
```

```json
{"ok":true,"pages":1,"files":["C:\\Scans\\scan-20261121-143005.pdf"],"format":"pdf","dpi":300,"color":"gray","error":null,"hresult":null}
```

Scan options:

- `--device ID` (required): a device `id` from `list`.
- `--out DIR` (required): folder for the output files. Created if missing.
- `--dpi N`: 50 to 1200, default 300. The scanner must support it exactly;
  there is no silent fallback. The error lists the values it does support.
- `--color` or `--gray`: default color.
- `--format png|jpeg|pdf`: default png. PNG and JPEG write one file per page
  (`PREFIX-001.png`, `PREFIX-002.png`, ...). PDF writes one file (`PREFIX.pdf`).
- `--source auto|flatbed|feeder|ID`: default auto, which uses the flatbed if
  there is one. A source `id` from `list` also works. Source IDs are driver
  item names for most scanners, or just `flatbed` / `feeder` for devices
  reached through WIA 1.0.
- `--duplex`: scan both sides (feeder only).
- `--prefix NAME`: file name prefix, default `scan-YYYYMMDD-HHMMSS` (UTC).
  Existing files are never overwritten.
- `--timeout SECONDS`: default 900.
- `--progress`: print progress as JSON lines on stderr, such as
  `{"progress":40}` and `{"page":1}`.

While a scan runs, writing the line `cancel` to its stdin stops it.

Exit codes: 0 success, 1 scanner or save error, 2 bad arguments. On failure the
JSON has `"ok": false` and an `error` message written to be read aloud. If a
feeder scan stops partway (for example, a paper jam), the finished pages are
still saved and listed in `files`.

## Calling it from Python

```python
import json
import subprocess

EXE = r"C:\Tools\wia-scan.exe"

def run(*args):
    result = subprocess.run([EXE, *args], capture_output=True, text=True)
    return json.loads(result.stdout)

scanners = run("list")
if not scanners["ok"] or not scanners["scanners"]:
    raise SystemExit(scanners.get("error") or "No scanner found.")

device = scanners["scanners"][0]["id"]
scan = run("scan", "--device", device, "--dpi", "300", "--gray",
           "--out", r"C:\Scans", "--format", "png")
if scan["ok"]:
    print("Scanned", scan["pages"], "page(s):", scan["files"])
else:
    print("Scan failed:", scan["error"], "Saved:", scan["files"])
```

## Using it as a Rust library

```rust
use wia_scan::{ColorMode, ScanOptions, list_scanners, output, scan};

let scanner = &list_scanners()?[0];
let mut options = ScanOptions::new(&scanner.id);
options.dpi = 300;
options.color = ColorMode::Gray;
let outcome = scan(&options, |progress| println!("{progress:?}"));
let files = output::save(&outcome.pages, "scans".as_ref(), "page", output::Format::Png, 300)?;
```

`scan` returns decoded images (`image::DynamicImage`), so you can also process
pages in memory without saving them. `wia_scan::cancel()` stops a running scan
from another thread.

## Notes

- Scanning only works on Windows. The crate still builds on other platforms,
  where `list_scanners` and `scan` return an error; the image, PDF and output
  helpers work everywhere.
- Devices are found through both the WIA 2.0 and WIA 1.0 device managers.
  Some devices, such as network scanners using Windows' built-in eSCL
  driver, only work through WIA 1.0; the tool falls back to it automatically.
- Each scan runs in its own thread with its own COM apartment, so the library
  can be called from any thread, including a GUI thread.
- Pages are transferred from the driver as bitmaps into a size-limited
  in-memory stream, then converted to the requested color mode.

## License

MIT. See [LICENSE](LICENSE).
