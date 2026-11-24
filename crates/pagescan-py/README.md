# pagescan for Python

Scan pages from flatbed and document-feeder scanners on Windows (WIA), macOS
(ImageCaptureCore) and Linux (SANE). See the repository README for the full
guide, including the worker-thread pattern.

```python
import pagescan

devices = pagescan.list_scanners()          # blocks: call it from a worker thread
result = pagescan.scan(devices[0].id, dpi=150, color="gray")
pagescan.save(result.pages, "out", format="pdf")
```
