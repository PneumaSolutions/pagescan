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
    installed. ``"cancelled"``: the scan was stopped by ``cancel()`` or by a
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
    kind: Literal["flatbed", "feeder", "unknown"]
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

def cancel() -> None:
    """Ask a running scan to stop; finished pages are kept. Any thread."""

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
