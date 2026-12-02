"""Against a simulated eSCL network scanner (tests/escl/fake_escl.py) through
sane-airscan. CI sets PAGESCAN_ESCL=1 and starts the simulator first; the
scanner has a flatbed and a duplex feeder holding three sheets."""

import os

import pytest

import pagescan

pytestmark = pytest.mark.skipif(
    not os.environ.get("PAGESCAN_ESCL"), reason="needs the simulated eSCL scanner"
)


def test_duplex_feeder_and_flatbed():
    device = pagescan.list_scanners()[0]
    assert any(s.duplex for s in device.sources)
    feeder = pagescan.scan(
        device.id, source="feeder", duplex=True, dpi=150, color="gray"
    )
    assert feeder.page_count == 6
    flatbed = pagescan.scan(device.id, source="flatbed", dpi=150, color="gray")
    assert flatbed.page_count == 1
