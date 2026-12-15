from os import PathLike
from pathlib import Path
from typing import Callable, Literal, Optional, Sequence, Union

__version__: str

class PagescanError(Exception):
    """Base class of every error pagescan raises on its own."""

class ScanError(PagescanError):
    """A scanner or driver error.

    ``pages`` and ``delivered`` hold what was scanned before the error (for
    example, before a paper jam in a feeder). A scan stopped on purpose ends
    the same way, with ``code == "cancelled"``.
    """

    hresult: Optional[int]
    """The Windows HRESULT, when the error came from Windows or the driver."""
    code: Optional[str]
    """A stable machine-readable kind, or None. ``"sane_missing"``: SANE is not
    installed. ``"feeder_empty"`` / ``"feeder_jam"``: a feeder scan was refused
    because the scanner (a network scanner on Windows, best effort) reports its
    feeder empty or jammed. ``"not_found"``: no scanner has this ID (it is off,
    not found yet, or its ID changed; list scanners again). ``"cancelled"``: the scan was stopped by ``cancel()`` or by a
    callback, which a GUI should not show as a failure."""
    pages: list[Page]
    """Pages completed before the error (empty when ``on_page`` was used)."""
    delivered: int
    """Pages handed to ``on_page`` before the error."""

class SaneMissingError(ScanError):
    """Linux: the SANE library is not installed, so no scanner can be used.

    Install ``libsane1`` (Debian, Ubuntu) or ``sane-backends`` and restart
    the program.
    """

class Source:
    id: str
    kind: Literal["flatbed", "feeder", "camera", "unknown"]
    duplex: bool

class Device:
    id: str
    name: str
    sources: list[Source]
    error: Optional[str]
    """Why the sources could not be read, or None."""

class Page:
    """One scanned page, decoded."""

    @property
    def width(self) -> int: ...
    @property
    def height(self) -> int: ...
    @property
    def mode(self) -> Literal["RGB", "L"]: ...
    def tobytes(self) -> bytes:
        """The raw pixels, row by row, one byte per channel."""
    def to_png(self) -> bytes: ...
    def to_jpeg(self, dpi: int = 300) -> bytes: ...

class Progress:
    kind: Literal["percent", "page_done", "receiving", "unknown"]
    value: Optional[int]
    """The percent (0-100) or the 1-based page number; None for "receiving"."""

class ScanHandle:
    """A scan started with ``start_scan``. Usable from any thread.

    Dropping it does not stop the scan.
    """

    def cancel(self) -> None:
        """Stop this scan, and only this scan. Does not block; does nothing
        once the scan has ended. The scan then ends with a ``done`` event whose
        ``error.code`` is ``"cancelled"``."""
    @property
    def done(self) -> bool:
        """True once the scan has ended and its ``done`` event was handled."""
    def wait(self, timeout: Optional[float] = None) -> bool:
        """Wait for the scan to end, for at most ``timeout`` seconds (forever
        if None). Returns whether it ended. Releases the GIL; Ctrl-C raises
        KeyboardInterrupt. Never call it from ``on_event`` or a GUI thread."""

class ScanEvent:
    """An event of a scan started with ``start_scan``."""

    kind: Literal["progress", "page", "done", "unknown"]
    scan: ScanHandle
    """The scan this event belongs to (``scan.cancel()`` stops it)."""
    progress: Optional[Progress]
    """For "progress"."""
    number: Optional[int]
    """For "page": the 1-based page number. For "done": pages delivered."""
    page: Optional[Page]
    """For "page"."""
    error: Optional[ScanError]
    """For "done": None when the scan completed; otherwise a ScanError (not
    raised), with ``code == "cancelled"`` when the scan was stopped on purpose,
    which is not a failure to report."""
    @property
    def ok(self) -> bool:
        """For "done": the scan completed."""
    @property
    def cancelled(self) -> bool:
        """For "done": the scan was stopped on purpose."""

class ScanResult:
    pages: list[Page]
    delivered: int
    @property
    def page_count(self) -> int: ...

def list_scanners() -> list[Device]:
    """List scanners and their sources. Blocks; releases the GIL.

    A GUI app should call it from a worker thread, on every platform. On
    macOS the work is handed to the main thread, which must be running its
    run loop; if it never is, the call fails after 20 seconds.

    Raises ScanError (SaneMissingError on Linux without SANE).
    """

def scan(
    device: str,
    *,
    source: str = "auto",
    dpi: int = 300,
    color: Literal["color", "gray"] = "color",
    duplex: bool = False,
    timeout: float = 900.0,
    app_events: bool = False,
    on_page: Optional[Callable[[int, Page], object]] = None,
    on_progress: Optional[Callable[[Progress], object]] = None,
) -> ScanResult:
    """Scan pages. Blocks until the scan ends; releases the GIL.

    Threads: on Windows and Linux, call it from a worker thread in a GUI app.
    On macOS it must START on the main thread (from another thread it raises
    ScanError); the GIL is released while it waits, so toolkit handlers that
    run meanwhile (``app_events=True``) can take it. Only one scan runs at a
    time: a second raises ScanError.

    ``source`` is "auto", "flatbed", "feeder" or a source ID from
    ``Device.sources``. ``timeout`` is an inactivity timeout in seconds.
    The callbacks run on the calling thread; an exception from one (or
    Ctrl-C) cancels the scan and is raised from here, with ``pages`` and
    ``delivered`` set on it. Raises ScanError, with the pages scanned so far
    on the exception. A scan stopped by ``cancel()`` raises ScanError with
    ``code == "cancelled"``.
    """

def start_scan(
    device: str,
    on_event: Callable[[ScanEvent], object],
    *,
    source: str = "auto",
    dpi: int = 300,
    color: Literal["color", "gray"] = "color",
    duplex: bool = False,
    timeout: float = 900.0,
) -> ScanHandle:
    """Start a scan and return its handle at once; ``on_event`` gets events.

    Events come one at a time, in order: ``progress`` and ``page`` events, then
    exactly one ``done``. The pages are delivered, not kept. The callback runs
    with the GIL held, on a thread the library starts (Windows, Linux) or on
    the main thread from its run loop (macOS: the run loop must be running, as
    any GUI toolkit's is). Keep it short, hand work to your UI the way your
    toolkit does, and never block in it. An exception from it is reported
    through ``sys.unraisablehook`` and stops the scan, which then ends with an
    ordinary ScanError in ``done`` (``code`` is None, not "cancelled"). The
    callback is released when ``done`` has been delivered.

    Only one scan runs at a time: a second ``start_scan`` raises ScanError at
    once. Failures that come later (unknown device, scanner not answering)
    arrive in the ``done`` event. The other arguments are those of ``scan()``.
    """

def list_cameras() -> list[Device]:
    """List document cameras, such as Freedom Scientific's PEARL through its
    bridge ("PEARL Proxy"), and webcams. Each has one source, of kind
    ``"camera"``. Scanning from one takes a single picture, once the camera's
    picture has settled (about five seconds the first time), and keeps the
    camera running for a minute, ready for the next page. Windows only for
    now: elsewhere the list is empty. Blocks; releases the GIL.
    """

def close_cameras() -> None:
    """Stop a camera kept running since the last scan from it, so its light
    goes off and other programs can use it. Does not wait."""

def cancel() -> None:
    """Ask the running scan to stop; finished pages are kept. Any thread.
    Prefer ``ScanHandle.cancel()`` for a scan from ``start_scan``."""

def stuck_driver_threads() -> int: ...
def save(
    pages: Sequence[Page],
    directory: Union[str, "PathLike[str]"],
    *,
    format: Literal["png", "jpeg", "pdf"] = "png",
    prefix: Optional[str] = None,
    dpi: int = 300,
) -> list[Path]:
    """Save pages; never overwrites. Returns the paths written."""
