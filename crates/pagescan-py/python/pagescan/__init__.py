"""Scan pages from flatbed and document-feeder scanners.

Every blocking call releases the GIL, but it still blocks the calling thread:
make it from a worker thread, never from a UI thread.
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
