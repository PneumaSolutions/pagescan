//! Command-line front end. Every command prints one JSON object on stdout.
//! Exit codes: 0 success, 1 scan or device error, 2 bad arguments.
use pagescan::{
    ColorMode, Progress, ScanOptions, SourceChoice,
    output::{self, Format},
};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Longest accepted `--timeout`, in seconds (one day).
const MAXIMUM_TIMEOUT_SECONDS: u64 = 86_400;
/// If the scanner driver stops responding entirely, give up this long after
/// the timeout (or a cancel request) and still print a JSON result.
const WATCHDOG_GRACE: Duration = Duration::from_secs(60);
/// Set by whichever of the main thread and the watchdog prints the result.
static RESULT_CLAIMED: AtomicBool = AtomicBool::new(false);
/// Set when "cancel" is read from stdin.
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);

const USAGE: &str = "\
Usage:
  pagescan list
  pagescan scan --device ID --out DIR [options]

Scan options:
  --dpi N                 Resolution, 50 to 1200 (default 300)
  --color | --gray        Color mode (default --color)
  --format png|jpeg|pdf   Output format (default png)
  --source auto|flatbed|feeder|ID
                          Paper source (default auto: flatbed if present)
  --duplex                Scan both sides (feeder only)
  --prefix NAME           File name prefix (default scan-YYYYMMDD-HHMMSS)
  --timeout SECONDS       Give up after this long (default 900, at most 86400)
  --progress              Print progress as JSON lines on stderr

While scanning, a line reading \"cancel\" on stdin stops the scan.
Output is one JSON object on stdout.";

fn main() -> ExitCode {
    // args_os: a non-UTF-8 argument must not panic before JSON is printed.
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (code, value) = match arguments.first().and_then(|a| a.to_str()) {
        Some("list") if arguments.len() == 1 => list(),
        Some("scan") => match parse_scan(&arguments[1..]) {
            Ok(command) => scan(command),
            Err(message) => (2, failure(&message)),
        },
        Some("--version" | "-V") => {
            println!("pagescan {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => (2, failure(&format!("Unknown or missing command.\n{USAGE}"))),
    };
    print_result(&value);
    if pagescan::stuck_driver_threads() > 0 {
        exit_now(code);
    }
    ExitCode::from(code)
}

/// Exit at once, after the result has been printed and flushed, without
/// waiting for or cleaning up after a thread that is stuck in a scanner
/// driver. On Windows, TerminateProcess skips DLL detach notifications, and
/// elsewhere `_exit` skips atexit handlers and library destructors, either of
/// which could otherwise wait on state the stuck thread holds.
fn exit_now(code: u8) -> ! {
    let _ = std::io::stderr().flush();
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        let _ = TerminateProcess(GetCurrentProcess(), u32::from(code));
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn _exit(status: std::ffi::c_int) -> !;
        }
        let _ = std::io::stdout().flush();
        // SAFETY: `_exit` is in the C library every Unix program links, and ends the process at once.
        unsafe { _exit(std::ffi::c_int::from(code)) }
    }
    #[cfg(not(unix))]
    std::process::exit(i32::from(code))
}

/// Print the one JSON result line. A closed stdout is ignored, not a panic.
fn print_result(value: &Value) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

/// A path as a JSON string. Paths that are not valid Unicode are shown
/// with replacement characters rather than aborting the output.
fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn failure(message: &str) -> Value {
    json!({ "ok": false, "error": message })
}

fn list() -> (u8, Value) {
    match pagescan::list_scanners() {
        Ok(scanners) => (0, json!({ "ok": true, "scanners": scanners })),
        Err(e) => (
            1,
            json!({ "ok": false, "error": e.message, "hresult": e.hresult, "code": e.kind.code() }),
        ),
    }
}

struct ScanCommand {
    options: ScanOptions,
    out: PathBuf,
    format: Format,
    prefix: String,
    /// True when `prefix` was generated rather than given with --prefix.
    default_prefix: bool,
    progress: bool,
}

fn parse_scan(arguments: &[OsString]) -> Result<ScanCommand, String> {
    let mut options = ScanOptions::new(String::new());
    let mut out = None;
    let mut format = Format::Png;
    let mut prefix = None;
    let mut progress = false;
    let mut iter = arguments.iter();
    while let Some(flag) = iter.next() {
        let flag = flag
            .to_str()
            .ok_or_else(|| format!("Unknown option {}.", flag.to_string_lossy()))?;
        // The raw value, for --out, which may be any native path.
        let mut raw_value = || {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value."))
        };
        if flag == "--out" {
            let path = raw_value()?;
            if path.is_empty() {
                return Err("--out needs a folder.".into());
            }
            out = Some(PathBuf::from(path));
            continue;
        }
        let mut value = || {
            raw_value()?
                .into_string()
                .map_err(|_| format!("The value of {flag} is not valid text."))
        };
        match flag {
            "--device" => options.device = value()?,
            "--dpi" => {
                options.dpi = value()?
                    .parse()
                    .map_err(|_| "--dpi must be a whole number.".to_string())?
            }
            "--color" => options.color = ColorMode::Color,
            "--gray" | "--grey" => options.color = ColorMode::Gray,
            "--format" => format = value()?.parse()?,
            "--source" => {
                options.source = match value()?.as_str() {
                    "auto" => SourceChoice::Auto,
                    "flatbed" => SourceChoice::Flatbed,
                    "feeder" => SourceChoice::Feeder,
                    id => SourceChoice::Id(id.to_string()),
                }
            }
            "--duplex" => options.duplex = true,
            "--prefix" => prefix = Some(value()?),
            "--timeout" => {
                let seconds: u64 = value()?
                    .parse()
                    .ok()
                    .filter(|s| *s <= MAXIMUM_TIMEOUT_SECONDS)
                    .ok_or_else(|| {
                        format!(
                            "--timeout must be a whole number of seconds, at most {MAXIMUM_TIMEOUT_SECONDS}."
                        )
                    })?;
                options.timeout = Duration::from_secs(seconds.max(1));
            }
            "--progress" => progress = true,
            other => return Err(format!("Unknown option {other}.")),
        }
    }
    if options.device.is_empty() {
        return Err("--device is required. Run \"pagescan list\" to see device IDs.".into());
    }
    if let Some(prefix) = &prefix {
        output::validate_prefix(prefix).map_err(|e| e.to_string())?;
    }
    Ok(ScanCommand {
        options,
        out: out.ok_or("--out is required.")?,
        format,
        default_prefix: prefix.is_none(),
        prefix: prefix.unwrap_or_else(output::default_prefix),
        progress,
    })
}

/// Watch stdin for a line reading "cancel". Lines are read in bounded
/// chunks, and bytes that are not UTF-8 are ignored, not fatal.
fn watch_stdin_for_cancel(input: impl Read) {
    let mut input = std::io::BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.by_ref().take(1024).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if String::from_utf8_lossy(&line)
            .trim()
            .eq_ignore_ascii_case("cancel")
        {
            CANCEL_REQUESTED.store(true, Ordering::Release);
            pagescan::cancel();
            return;
        }
    }
}

/// Whether the scan has outlived the library's own timeout handling.
/// `--timeout` is an inactivity timeout (the driver silent that long), so
/// `idle` is the time since the last progress event, not since the start: a
/// long run that keeps delivering pages is never cut off. `since_cancel` is
/// the time since a cancel request, if any.
fn is_stuck(idle: Duration, timeout: Duration, since_cancel: Option<Duration>) -> bool {
    idle > timeout.saturating_add(WATCHDOG_GRACE)
        || since_cancel.is_some_and(|t| t > WATCHDOG_GRACE)
}

/// Milliseconds since `started` at the latest progress event.
type LastEvent = std::sync::Arc<std::sync::atomic::AtomicU64>;

fn touch(last: &LastEvent, started: Instant) {
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    last.fetch_max(ms, Ordering::AcqRel);
}

/// If the driver never returns (so neither the timeout nor a cancel can take
/// effect), print a failure result and exit, so callers are not left hanging.
fn start_watchdog(
    timeout: Duration,
    format: Format,
    dpi: u32,
    color: ColorMode,
    started: Instant,
    last: LastEvent,
) {
    std::thread::spawn(move || {
        let mut cancelled_at = None;
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if cancelled_at.is_none() && CANCEL_REQUESTED.load(Ordering::Acquire) {
                cancelled_at = Some(Instant::now());
            }
            let idle = started
                .elapsed()
                .saturating_sub(Duration::from_millis(last.load(Ordering::Acquire)));
            let stuck = is_stuck(idle, timeout, cancelled_at.map(|at| at.elapsed()));
            if stuck && !RESULT_CLAIMED.swap(true, Ordering::AcqRel) {
                print_result(&json!({
                    "ok": false,
                    "pages": 0,
                    "files": [],
                    "format": format,
                    "dpi": dpi,
                    "color": color,
                    "error": "The scanner stopped responding. No pages were saved.",
                    "hresult": null,
                    "code": null,
                }));
                exit_now(1);
            }
        }
    });
}

/// Save pages. With the default (time-based) prefix, a second scan in the
/// same second gets `-2`, `-3`, ... instead of failing after scanning.
fn save_pages(
    pages: &[pagescan::DynamicImage],
    command: &ScanCommand,
) -> std::io::Result<Vec<PathBuf>> {
    let save = |prefix: &str| {
        output::save(
            pages,
            &command.out,
            prefix,
            command.format,
            command.options.dpi,
        )
    };
    let mut result = save(&command.prefix);
    if command.default_prefix {
        for n in 2..100 {
            match &result {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    result = save(&format!("{}-{n}", command.prefix));
                }
                _ => break,
            }
        }
    }
    result
}

fn scan(command: ScanCommand) -> (u8, Value) {
    // Let the caller stop the scan by writing "cancel" to stdin.
    std::thread::spawn(|| watch_stdin_for_cancel(std::io::stdin()));
    let started = Instant::now();
    let last = LastEvent::default();
    start_watchdog(
        command.options.timeout,
        command.format,
        command.options.dpi,
        command.options.color,
        started,
        last.clone(),
    );
    let outcome = pagescan::scan(&command.options, |event| {
        touch(&last, started);
        if command.progress {
            let line = match event {
                Progress::Percent(n) => json!({ "progress": n }),
                Progress::PageDone(n) => json!({ "page": n }),
                // A kind of event this version doesn't print.
                _ => return,
            };
            // A closed stderr must not abort the scan.
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    });
    if RESULT_CLAIMED.swap(true, Ordering::AcqRel) {
        // The watchdog already reported failure and is exiting.
        loop {
            std::thread::park();
        }
    }
    // Save whatever pages were finished, even if the scan stopped early.
    let (files, save_error) = match save_pages(&outcome.pages, &command) {
        Ok(files) => (files, None),
        Err(e) => (vec![], Some(format!("Could not save pages: {e}"))),
    };
    let files: Vec<String> = files.iter().map(|p| path_text(p)).collect();
    let error = outcome
        .error
        .as_ref()
        .map(|e| e.message.clone())
        .or(save_error);
    let value = json!({
        "ok": error.is_none(),
        "pages": outcome.pages.len(),
        "files": files,
        "format": command.format,
        "dpi": command.options.dpi,
        "color": command.options.color,
        "error": error,
        "hresult": outcome.error.as_ref().and_then(|e| e.hresult),
        "code": outcome.error.as_ref().and_then(|e| e.kind.code()),
    });
    (if error.is_none() { 0 } else { 1 }, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watchdog_counts_silence_not_total_run_time() {
        let timeout = Duration::from_secs(900);
        // Two hours in, with a progress event a second ago: fine.
        assert!(!is_stuck(Duration::from_secs(1), timeout, None));
        // Silent past the timeout plus the grace: stuck.
        assert!(!is_stuck(Duration::from_secs(959), timeout, None));
        assert!(is_stuck(Duration::from_secs(961), timeout, None));
        // A cancel the library did not honour within the grace: stuck.
        assert!(!is_stuck(
            Duration::ZERO,
            timeout,
            Some(Duration::from_secs(59))
        ));
        assert!(is_stuck(
            Duration::ZERO,
            timeout,
            Some(Duration::from_secs(61))
        ));
    }

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_scan_options() {
        let command = parse_scan(&args(&[
            "--device", "dev", "--dpi", "600", "--gray", "--out", "x", "--format", "pdf",
            "--source", "feeder", "--duplex",
        ]))
        .unwrap();
        assert_eq!(command.options.device, "dev");
        assert_eq!(command.options.dpi, 600);
        assert_eq!(command.options.color, ColorMode::Gray);
        assert_eq!(command.format, Format::Pdf);
        assert_eq!(command.options.source, SourceChoice::Feeder);
        assert!(command.options.duplex);
        assert!(parse_scan(&args(&["--out", "x"])).is_err());
        assert!(parse_scan(&args(&["--device", "d"])).is_err());
        assert!(parse_scan(&args(&["--device", "d", "--out", "x", "--dpi"])).is_err());
        assert!(parse_scan(&args(&["--device", "d", "--out", "x", "--bogus"])).is_err());
    }

    #[test]
    fn rejects_hostile_arguments_without_panicking() {
        let base = ["--device", "d", "--out", "x"];
        let with = |extra: &[&str]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            parse_scan(&args(&all))
        };
        // A timeout that would overflow Instant arithmetic.
        assert!(with(&["--timeout", "18446744073709551615"]).is_err());
        assert!(with(&["--timeout", "86401"]).is_err());
        assert!(with(&["--timeout", "-1"]).is_err());
        assert_eq!(
            with(&["--timeout", "0"]).unwrap().options.timeout,
            Duration::from_secs(1)
        );
        assert!(with(&["--prefix", "../../etc/x"]).is_err());
        assert!(with(&["--prefix", "NUL"]).is_err());
        assert!(with(&["--dpi", "99999999999"]).is_err());
        assert!(parse_scan(&args(&["--device", "d", "--out", ""])).is_err());
        let command = with(&[]).unwrap();
        assert!(command.default_prefix);
        assert!(!with(&["--prefix", "mine"]).unwrap().default_prefix);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_are_errors_or_native_paths() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let mut list = args(&["--device", "d", "--out"]);
        list.push(bad.clone());
        let command = parse_scan(&list).unwrap();
        assert_eq!(command.out, PathBuf::from(&bad));
        assert_eq!(path_text(&command.out), "a\u{fffd}b");
        let mut list = args(&["--out", "x", "--device"]);
        list.push(bad);
        assert!(parse_scan(&list).is_err());
    }

    #[test]
    fn cancel_is_read_in_bounded_lines() {
        CANCEL_REQUESTED.store(false, Ordering::Release);
        watch_stdin_for_cancel(&b"hello\n\xff\xfe\n"[..]);
        assert!(!CANCEL_REQUESTED.load(Ordering::Acquire));
        // A long line without a newline neither grows without limit nor
        // counts as "cancel".
        let mut long = vec![b'x'; 10_000];
        long.extend(b"\n  CANCEL \r\n");
        watch_stdin_for_cancel(&long[..]);
        assert!(CANCEL_REQUESTED.load(Ordering::Acquire));
    }
}
