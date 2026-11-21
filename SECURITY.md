# Security policy

## Supported versions

Security fixes go into the latest release.

## Reporting a vulnerability

Please do not report security problems in public issues. Use GitHub's
private vulnerability reporting instead: open the repository's **Security**
tab and choose **Report a vulnerability**. The maintainers at Pneuma
Solutions will acknowledge the report, keep you informed, and credit you in
the release notes if you wish.

## Scope

pagescan runs locally with the permissions of the user who starts it. It
talks to scanners only through the operating system (WIA on Windows,
ImageCaptureCore on macOS), opens no network ports itself, and writes files
only to the output folder you give it (plus a private temporary folder on
macOS, which it deletes). Relevant reports include memory-safety problems
when handling scanner data, writing outside the output folder, and
overwriting existing files.
