# Security policy

## Supported versions

pagescan has not had a tagged release yet. Once it does, security fixes go
into the latest release.

## Reporting a vulnerability

Please do not report security problems in public issues. Use GitHub's
private vulnerability reporting instead: open the repository's **Security**
tab and choose **Report a vulnerability**. The maintainers at Pneuma
Solutions will acknowledge the report, keep you informed, and credit you in
the release notes if you wish.

## Scope

pagescan runs locally with the permissions of the user who starts it. It
opens no network ports, sends no telemetry, and contains no credentials. It
talks to scanners only through the operating system (WIA on Windows,
ImageCaptureCore on macOS); network scanners are reached by those
frameworks, not by pagescan.

Files it writes:

- The output files, only in the `--out` folder (created if missing), named
  from `--prefix`, which may not contain path separators or `..`. Existing
  files, and symlinks at the target names, are never overwritten or
  followed.
- On Windows, the WIA 1.0 path has Windows write each page to a temporary
  BMP file, which is read back (at most 1 GB) and deleted.
- On macOS, pages are written to a private temporary folder (random name,
  mode 0700) that is deleted when the scan ends.

Data from scanner drivers is treated as untrusted: image dimensions are
checked before pixels are allocated, and there are limits per page
(1 GB of data, 250 megapixels) and per scan (500 pages, 4 GB of decoded
pages).

Relevant reports include memory-safety problems when handling scanner
data, writing outside the output folder, overwriting existing files,
crashes or memory exhaustion caused by a scanner or driver, and problems
in the release workflow.

The most recent internal review is in [SECURITY_REVIEW.md](SECURITY_REVIEW.md).
