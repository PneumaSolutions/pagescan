#!/usr/bin/env python3
"""A simulated eSCL (AirScan) network scanner, for testing pagescan's Linux backend
through sane-airscan without hardware.

It has a flatbed (one page per scan) and a document feeder holding FEEDER_SHEETS
sheets, simplex or duplex. Pages are gray PNGs: white paper with dark bars, so they
are not blank. Standard library only.

Usage: fake_escl.py PORT [FEEDER_SHEETS]
"""
import re
import struct
import sys
import threading
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FEEDER_SHEETS = int(sys.argv[2]) if len(sys.argv) > 2 else 3
MAX_W, MAX_H = 2550, 3300  # letter, in 1/300 inch

CAPS_INPUT = """
      <scan:MinWidth>16</scan:MinWidth><scan:MaxWidth>{w}</scan:MaxWidth>
      <scan:MinHeight>16</scan:MinHeight><scan:MaxHeight>{h}</scan:MaxHeight>
      <scan:MaxScanRegions>1</scan:MaxScanRegions>
      <scan:SettingProfiles><scan:SettingProfile>
        <scan:ColorModes><scan:ColorMode>Grayscale8</scan:ColorMode><scan:ColorMode>RGB24</scan:ColorMode></scan:ColorModes>
        <scan:DocumentFormats><pwg:DocumentFormat>image/png</pwg:DocumentFormat><scan:DocumentFormatExt>image/png</scan:DocumentFormatExt></scan:DocumentFormats>
        <scan:SupportedResolutions><scan:DiscreteResolutions>
          <scan:DiscreteResolution><scan:XResolution>75</scan:XResolution><scan:YResolution>75</scan:YResolution></scan:DiscreteResolution>
          <scan:DiscreteResolution><scan:XResolution>150</scan:XResolution><scan:YResolution>150</scan:YResolution></scan:DiscreteResolution>
          <scan:DiscreteResolution><scan:XResolution>300</scan:XResolution><scan:YResolution>300</scan:YResolution></scan:DiscreteResolution>
        </scan:DiscreteResolutions></scan:SupportedResolutions>
      </scan:SettingProfile></scan:SettingProfiles>""".format(w=MAX_W, h=MAX_H)

CAPABILITIES = f"""<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerCapabilities xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.63</pwg:Version>
  <pwg:MakeAndModel>Pagescan Fake eSCL</pwg:MakeAndModel>
  <scan:Platen><scan:PlatenInputCaps>{CAPS_INPUT}
  </scan:PlatenInputCaps></scan:Platen>
  <scan:Adf>
    <scan:AdfSimplexInputCaps>{CAPS_INPUT}
    </scan:AdfSimplexInputCaps>
    <scan:AdfDuplexInputCaps>{CAPS_INPUT}
    </scan:AdfDuplexInputCaps>
    <scan:FeederCapacity>50</scan:FeederCapacity>
    <scan:AdfOptions><scan:AdfOption>Duplex</scan:AdfOption></scan:AdfOptions>
  </scan:Adf>
</scan:ScannerCapabilities>
"""

STATUS = """<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerStatus xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.63</pwg:Version><pwg:State>Idle</pwg:State><scan:AdfState>ScannerAdfLoaded</scan:AdfState>
</scan:ScannerStatus>
"""


def png_page(width, height, number):
    """White page with dark bars (a different number of bars per page)."""
    rows = []
    for y in range(height):
        bar = (y // max(height // 40, 1)) % 2 == 1 and y < height * (0.3 + 0.1 * (number % 5))
        line = bytearray(b"\xf0" * width)
        if bar:
            start, end = width // 10, width * 9 // 10
            line[start:end] = b"\x20" * (end - start)
        rows.append(b"\x00" + bytes(line))
    raw = zlib.compress(b"".join(rows), 6)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0)) + chunk(b"IDAT", raw) + chunk(b"IEND", b"")


class Job:
    def __init__(self, settings):
        def number(tag, default):
            found = re.search(rf"<[^>]*{tag}>\s*(\d+)\s*<", settings)
            return int(found.group(1)) if found else default

        dpi = number("XResolution", 300)
        self.width = max(1, number("Width", MAX_W) * dpi // 300)
        self.height = max(1, number("Height", MAX_H) * dpi // 300)
        feeder = "Feeder" in settings
        duplex = feeder and re.search(r"<scan:Duplex>\s*true", settings) is not None
        self.remaining = (FEEDER_SHEETS * (2 if duplex else 1)) if feeder else 1
        self.served = 0


JOBS = {}
LOCK = threading.Lock()
COUNTER = [0]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, code, body=b"", content_type="text/xml", headers=()):
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.endswith("/ScannerCapabilities"):
            return self.reply(200, CAPABILITIES.encode())
        if self.path.endswith("/ScannerStatus"):
            return self.reply(200, STATUS.encode())
        found = re.match(r".*/ScanJobs/(\d+)/NextDocument$", self.path)
        if found:
            with LOCK:
                job = JOBS.get(found.group(1))
                if job is None or job.remaining == 0:
                    return self.reply(404)
                job.remaining -= 1
                job.served += 1
                number = job.served
            return self.reply(200, png_page(job.width, job.height, number), "image/png")
        self.reply(404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length).decode("utf-8", "replace")
        if self.path.endswith("/ScanJobs"):
            with LOCK:
                COUNTER[0] += 1
                job_id = str(COUNTER[0])
                JOBS[job_id] = Job(body)
            host = self.headers.get("Host", "127.0.0.1")
            return self.reply(201, headers=[("Location", f"http://{host}/eSCL/ScanJobs/{job_id}")])
        self.reply(404)

    def do_DELETE(self):
        self.reply(200)


if __name__ == "__main__":
    port = int(sys.argv[1])
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
