"""Scan pages from flatbed and document-feeder scanners.

For a GUI app, use ``start_scan(device, on_event)``. It returns at once,
never blocks a UI thread, and reports progress, pages and the end of the scan
as events, from a thread of the library's own (Windows, Linux) or from the
main thread's run loop (macOS, where your toolkit's loop is already running).
``handle.cancel()`` stops that scan, and only that scan.

``scan()`` and ``list_scanners()`` block the calling thread (and release the
GIL), so never make them from a UI thread. ``scan()`` is for scripts: on
Windows and Linux call it from any non-UI thread; on macOS it must be called
from the main thread (pass ``app_events=True`` in a GUI app that does that).
``list_scanners()`` may be called from a worker thread everywhere (on macOS
the main thread must be running its run loop).

Only one scan runs at a time on every platform; a second is refused with a
ScanError. A scan that was stopped on purpose ends with ``code == "cancelled"``.
"""

import atexit as _atexit

from pagescan._native import (
    Device,
    Page,
    PagescanError,
    Progress,
    SaneMissingError,
    ScanError,
    ScanEvent,
    ScanHandle,
    ScanResult,
    Source,
    __version__,
    cancel,
    close_cameras,
    list_cameras,
    list_scanners,
    save,
    scan,
    start_scan,
    stuck_driver_threads,
    _stop_running,
)

# A scan still running when the interpreter exits is stopped and waited for,
# so its thread never calls into a finalizing interpreter.
_atexit.register(_stop_running)

__all__ = [
    "Device",
    "Page",
    "PagescanError",
    "Progress",
    "SaneMissingError",
    "ScanError",
    "ScanEvent",
    "ScanHandle",
    "ScanResult",
    "Source",
    "__version__",
    "cancel",
    "close_cameras",
    "list_cameras",
    "list_scanners",
    "save",
    "scan",
    "start_scan",
    "stuck_driver_threads",
]
