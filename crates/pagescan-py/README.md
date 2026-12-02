# pagescan for Python

Scan pages from flatbed and document-feeder scanners on Windows (WIA), macOS
(ImageCaptureCore) and Linux (SANE). See the [repository README](https://github.com/PneumaSolutions/pagescan#readme) for the full
guide, including which thread to call from on each platform.

```python
import pagescan

devices = pagescan.list_scanners()          # blocks
result = pagescan.scan(devices[0].id, dpi=150, color="gray")   # blocks
pagescan.save(result.pages, "out", format="pdf")
```

Both calls block. A script can call them from its main thread. A GUI app
must not call them from its UI thread: use `start_scan(device, on_event)`,
which returns a handle at once and reports `progress`, `page` and one `done`
event (from a library thread on Windows and Linux, from the main run loop on
macOS), and `handle.cancel()` stops that scan. See the [repository README](https://github.com/PneumaSolutions/pagescan#scanning-in-a-gui-app-start_scan) for
wxPython and PyObjC examples. `list_scanners()` may run from a worker thread
on every platform; the blocking `scan()` must start on the main thread on
macOS.
