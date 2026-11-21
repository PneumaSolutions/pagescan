# pagescan command-line protocol

Version 1, as implemented by pagescan 0.1.0. The protocol is identical on
Windows and macOS.

## General rules

- Every `list` and `scan` invocation prints exactly **one JSON object**,
  followed by a newline, on **stdout**. This holds for errors too, including
  bad arguments.
- Text is UTF-8. Paths are native paths (backslashes on Windows, escaped
  as `\\` in JSON).
- `--help` and `--version` print plain text instead and exit 0.
- Fields may be **added** in later versions. Clients must ignore unknown
  fields. Removing or renaming a field, or changing its type, is a breaking
  change and will bump the protocol version.

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success (`"ok": true`). |
| 1 | Scanner, device or save error (`"ok": false`). |
| 2 | Bad or missing arguments (`"ok": false`). |

### Error messages

`error` strings are complete sentences meant to be shown to, or read aloud
to, the user ("The scanner is busy. Wait a few seconds and try again.").
Their wording may change between versions; do not match on them.

## `list`

```
pagescan list
```

Success:

```json
{
  "ok": true,
  "scanners": [
    {
      "id": "string",
      "name": "string",
      "sources": [
        { "id": "string", "kind": "flatbed", "duplex": false }
      ],
      "error": "string (only present if this scanner's sources could not be read)"
    }
  ]
}
```

| Field | Type | Notes |
| --- | --- | --- |
| `scanners` | array | Empty when no scanner is found (not an error). |
| `scanners[].id` | string | Pass to `scan --device`. Opaque; stable for a given device on a given machine. Windows: WIA device ID. macOS: ImageCaptureCore persistent ID (or UUID). |
| `scanners[].name` | string | Human-readable name. |
| `scanners[].sources` | array | Flatbed and feeder sources. Transparency units are not listed. Empty when `error` is present. |
| `scanners[].sources[].id` | string | Pass to `scan --source`. Windows (WIA 2.0): the driver's item name. Windows (WIA 1.0) and macOS: `flatbed` or `feeder`. On every platform, `flatbed` and `feeder` are also accepted by `--source`. |
| `scanners[].sources[].kind` | `"flatbed"` or `"feeder"` | |
| `scanners[].sources[].duplex` | bool | Feeder can scan both sides. Always false for flatbeds. |
| `scanners[].error` | string | Optional. Present only when this scanner's sources could not be read. |

Failure (the device list itself could not be read):

```json
{ "ok": false, "error": "string", "hresult": 2147500037 }
```

`hresult` is the Windows HRESULT as an unsigned number, or `null`. It is
always `null` on macOS.

## `scan`

```
pagescan scan --device ID --out DIR [--dpi N] [--color|--gray]
              [--format png|jpeg|pdf] [--source auto|flatbed|feeder|ID]
              [--duplex] [--prefix NAME] [--timeout SECONDS] [--progress]
```

Defaults: `--dpi 300`, `--color`, `--format png`, `--source auto`,
`--prefix scan-YYYYMMDD-HHMMSS` (UTC), `--timeout 900`.

Result (success and scan failures have the same shape):

```json
{
  "ok": true,
  "pages": 2,
  "files": ["C:\\Scans\\scan-20261121-143005-001.png", "C:\\Scans\\scan-20261121-143005-002.png"],
  "format": "png",
  "dpi": 300,
  "color": "gray",
  "error": null,
  "hresult": null
}
```

| Field | Type | Notes |
| --- | --- | --- |
| `ok` | bool | True only if the scan finished and every page was saved. |
| `pages` | number | Pages captured, including when `ok` is false. |
| `files` | array of strings | Files written, in page order. PNG/JPEG: one per page, named `PREFIX-NNN.png` / `PREFIX-NNN.jpg`. PDF: one file, `PREFIX.pdf`. Partial results are saved and listed even when `ok` is false. |
| `format` | `"png"`, `"jpeg"` or `"pdf"` | |
| `dpi` | number | As requested. The scanner is required to deliver exactly this; there is no fallback. |
| `color` | `"color"` or `"gray"` | Pages are converted to this mode even if the driver ignores the setting. |
| `error` | string or null | |
| `hresult` | number or null | Windows HRESULT of the scanner error, if any. Always null on macOS. |

Argument errors (exit code 2) only have `ok` and `error`:

```json
{ "ok": false, "error": "--device is required. Run \"pagescan list\" to see device IDs." }
```

Files are never overwritten. If any target file exists, no file is saved,
`files` is empty and `error` says so (the pages are still counted in
`pages`). With the default prefix, the tool instead adds `-2`, `-3`, ... to
the prefix, so two scans in the same second do not collide. A save that
fails partway (for example, a full disk) removes the files it had written,
so `files` always lists exactly the files that exist.

`--prefix` must be 1 to 100 characters with no `/`, `\`, `:`, `*`, `?`,
`"`, `<`, `>`, `|`, control characters or `..`, must not start with a space
or end with a space or dot, and must not be a Windows device name such as
`CON` or `NUL`. Otherwise the result is an argument error (exit code 2).

`--timeout` is 1 to 86400 seconds (0 is treated as 1).

### Progress (stderr)

With `--progress`, the tool writes JSON lines to **stderr** while scanning:

```json
{"progress": 40}
{"page": 1}
```

`progress` is the percent (0 to 100) of the current page; `page` is the
1-based number of a page that just finished. Other stderr lines (for
example `PAGESCAN_DEBUG` output, which starts with `pagescan:`) are not
JSON. Clients should skip lines they cannot parse.

### Cancelling

Write the line `cancel` (case-insensitive, surrounding spaces ignored) to
the process's **stdin**. The
scan stops as soon as the scanner allows. Pages finished so far are saved
and listed, and the result has `"ok": false` with an error saying the scan
was cancelled. Closing stdin does not cancel.

### Timeouts

`--timeout` limits the whole scan. On macOS, finding the device takes up to
10 seconds before scanning starts, and that time counts toward the timeout.

If the scanner driver stops responding completely, so that neither the
timeout nor a cancel can take effect, the tool prints a failure result
(`"ok": false`, `"files": []`) 60 seconds after the timeout, or 60 seconds
after `cancel`, and exits with code 1. Pages captured before that point are
lost in this case.

### Limits

A scan stops with an error, keeping the pages finished so far, when it
reaches 500 pages or 4 GB of decoded page data (about 150 color or 450 gray
letter pages at 300 DPI). A single page may be at most 250 megapixels, and
the driver's data for it at most 1 GB.
