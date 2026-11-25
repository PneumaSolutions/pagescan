"""Smoke tests against SANE's virtual test scanner (Linux).

They run only when PAGESCAN_SANE_TEST=1, with SANE_CONFIG_DIR pointing at a
folder whose dll.conf lists just "test". The test backend's feeder holds ten
sheets. Without that, only the checks that need no scanner run.
"""

import os
import threading

import pytest

import pagescan

needs_sane = pytest.mark.skipif(
    not os.environ.get("PAGESCAN_SANE_TEST"), reason="needs SANE's test backend"
)


def test_module_surface():
    assert pagescan.__version__
    assert issubclass(pagescan.ScanError, pagescan.PagescanError)
    assert issubclass(pagescan.SaneMissingError, pagescan.ScanError)
    assert pagescan.stuck_driver_threads() == 0


def test_bad_arguments_are_python_errors():
    with pytest.raises(ValueError):
        pagescan.scan("x", color="purple")
    with pytest.raises(ValueError):
        pagescan.scan("x", timeout=0)
    with pytest.raises(ValueError):
        pagescan.scan("x", timeout=float("nan"))
    with pytest.raises(TypeError):
        pagescan.scan("x", on_page=5)
    with pytest.raises(ValueError):
        pagescan.save([], "somewhere", format="tiff")


def test_out_of_range_dpi_is_a_scan_error():
    with pytest.raises(pagescan.ScanError) as info:
        pagescan.scan("nothing", dpi=10)
    assert "DPI" in str(info.value)
    assert info.value.pages == []
    assert info.value.delivered == 0


@needs_sane
def test_list_scanners_finds_the_test_device():
    devices = pagescan.list_scanners()
    device = next(d for d in devices if d.id == "test:0")
    assert device.error is None
    assert [s.kind for s in device.sources] == ["flatbed", "feeder"]


@needs_sane
def test_flatbed_scan_keeps_pages_and_saves_them(tmp_path):
    result = pagescan.scan("test:0", source="flatbed", dpi=75, color="gray")
    assert result.page_count == 1 and result.delivered == 0
    page = result.pages[0]
    assert page.mode == "L"
    assert len(page.tobytes()) == page.width * page.height
    assert page.to_png().startswith(b"\x89PNG")
    assert page.to_jpeg(dpi=75).startswith(b"\xff\xd8")
    paths = pagescan.save(result.pages, tmp_path, format="pdf", prefix="t")
    assert [os.path.basename(p) for p in paths] == ["t.pdf"]
    with pytest.raises(FileExistsError):
        pagescan.save(result.pages, tmp_path, format="pdf", prefix="t")


@needs_sane
def test_feeder_scan_streams_pages_and_progress():
    pages, events = [], []
    result = pagescan.scan(
        "test:0",
        source="feeder",
        dpi=75,
        color="gray",
        on_page=lambda n, page: pages.append((n, page.width)),
        on_progress=events.append,
    )
    assert result.delivered == 10 and result.pages == []
    assert [n for n, _ in pages] == list(range(1, 11))
    kinds = {e.kind for e in events}
    assert "page_done" in kinds
    assert kinds <= {"percent", "page_done", "receiving"}


@needs_sane
def test_exception_in_callback_cancels_and_propagates():
    seen = []

    def on_page(number, page):
        seen.append(number)
        raise RuntimeError("stop")

    with pytest.raises(RuntimeError, match="stop") as info:
        pagescan.scan("test:0", source="feeder", dpi=75, color="gray", on_page=on_page)
    assert len(seen) < 10
    # What was scanned before the exception travels with it.
    assert info.value.delivered >= 1 and info.value.pages == []
    # The library is usable again afterwards.
    assert pagescan.scan("test:0", source="flatbed", dpi=75).page_count == 1


@needs_sane
def test_cancel_from_another_thread_keeps_finished_pages():
    seen = []

    def on_page(number, page):
        seen.append(number)
        if number == 2:
            threading.Thread(target=pagescan.cancel).start()

    # Cancelling ends the scan with a ScanError that carries what was done.
    with pytest.raises(pagescan.ScanError, match="cancelled") as info:
        pagescan.scan("test:0", source="feeder", dpi=75, color="gray", on_page=on_page)
    assert info.value.code == "cancelled"
    assert 2 <= info.value.delivered < 10


@needs_sane
def test_a_second_concurrent_scan_is_refused_and_cancel_hits_the_first():
    started = threading.Event()
    outcome = []

    def first():
        def on_page(number, page):
            started.set()
            threading.Event().wait(0.2)

        try:
            pagescan.scan("test:0", source="feeder", dpi=75, color="gray", on_page=on_page)
        except pagescan.ScanError as e:
            outcome.append(e)

    thread = threading.Thread(target=first)
    thread.start()
    assert started.wait(10)
    with pytest.raises(pagescan.ScanError, match="already running") as refused:
        pagescan.scan("test:0", source="flatbed", dpi=75)
    assert refused.value.code is None
    pagescan.cancel()
    thread.join()
    assert outcome and outcome[0].code == "cancelled"


@needs_sane
def test_gil_is_released_while_scanning():
    """A second Python thread keeps running during a scan."""
    ticks = []
    stop = threading.Event()

    def ticker():
        while not stop.is_set():
            ticks.append(1)
            stop.wait(0.001)

    thread = threading.Thread(target=ticker)
    thread.start()
    try:
        # Ten color pages at 600 DPI take about half a second here.
        pagescan.scan("test:0", source="feeder", dpi=600, color="color")
    finally:
        stop.set()
        thread.join()
    assert len(ticks) > 50


@needs_sane
def test_unknown_device_is_a_scan_error():
    with pytest.raises(pagescan.ScanError):
        pagescan.scan("test:does-not-exist", dpi=75)


@pytest.mark.skipif(
    not os.environ.get("PAGESCAN_EXPECT_SANE_MISSING"),
    reason="only where SANE is known to be absent",
)
def test_sane_missing_is_its_own_exception():
    with pytest.raises(pagescan.SaneMissingError) as info:
        pagescan.list_scanners()
    assert info.value.code == "sane_missing"
    assert isinstance(info.value, pagescan.ScanError)
