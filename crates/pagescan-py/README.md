# pagescan for Python

Scan pages from flatbed and document-feeder scanners on Windows (WIA), macOS
(ImageCaptureCore) and Linux (SANE). See the repository README for the full
guide, including which thread to call from on each platform.

```python
import pagescan

devices = pagescan.list_scanners()          # blocks
result = pagescan.scan(devices[0].id, dpi=150, color="gray")   # blocks
pagescan.save(result.pages, "out", format="pdf")
```

Both calls block. A script can call them from its main thread. A GUI app
must not call them from its UI thread: on Windows and Linux use a worker
thread; on macOS `scan()` must start on the main thread (pass
`app_events=True`) and only `list_scanners()` may run from a worker thread.
