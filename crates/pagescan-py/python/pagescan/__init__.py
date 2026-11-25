"""Scan pages from flatbed and document-feeder scanners.

Every blocking call releases the GIL, but it still blocks the calling thread,
so never make one from a UI thread. Which thread to use depends on the
platform:

* Windows and Linux: call ``scan()`` and ``list_scanners()`` from a worker
  thread.
* macOS: ``scan()`` must START on the main thread (a call from another
  thread is refused with a ScanError). The GIL is released while it waits, so
  toolkit event handlers can run; pass ``app_events=True`` in a GUI app. Only
  ``list_scanners()`` may be called from a worker thread there, and the main
  thread must be running its run loop.

Only one scan runs at a time on every platform; a second is refused with a
ScanError. ``cancel()`` may be called from any thread.
"""

from pagescan._native import (
    Device,
    Page,
    PagescanError,
    Progress,
    SaneMissingError,
    ScanError,
    ScanResult,
    Source,
    __version__,
    cancel,
    list_scanners,
    save,
    scan,
    stuck_driver_threads,
)

__all__ = [
    "Device",
    "Page",
    "PagescanError",
    "Progress",
    "SaneMissingError",
    "ScanError",
    "ScanResult",
    "Source",
    "__version__",
    "cancel",
    "list_scanners",
    "save",
    "scan",
    "stuck_driver_threads",
]
