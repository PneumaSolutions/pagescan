//! Command-line front end. Every command prints one JSON object on stdout.
//! Exit codes: 0 success, 1 scan or device error, 2 bad arguments.
use serde_json::{Value, json};
use std::{path::PathBuf, process::ExitCode, time::Duration};
use wia_scan::{
    ColorMode, Progress, ScanOptions, SourceChoice,
    output::{self, Format},
};

const USAGE: &str = "\
Usage:
  wia-scan list
  wia-scan scan --device ID --out DIR [options]

Scan options:
  --dpi N                 Resolution, 50 to 1200 (default 300)
  --color | --gray        Color mode (default --color)
  --format png|jpeg|pdf   Output format (default png)
  --source auto|flatbed|feeder|ID
                          Paper source (default auto: flatbed if present)
  --duplex                Scan both sides (feeder only)
  --prefix NAME           File name prefix (default scan-YYYYMMDD-HHMMSS)
  --timeout SECONDS       Give up after this long (default 900)
  --progress              Print progress as JSON lines on stderr

While scanning, a line reading \"cancel\" on stdin stops the scan.
Output is one JSON object on stdout.";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let (code, value) = match arguments.first().map(String::as_str) {
        Some("list") if arguments.len() == 1 => list(),
        Some("scan") => match parse_scan(&arguments[1..]) {
            Ok(command) => scan(command),
            Err(message) => (2, failure(&message)),
        },
        Some("--version" | "-V") => {
            println!("wia-scan {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => (2, failure(&format!("Unknown or missing command.\n{USAGE}"))),
    };
    println!("{value}");
    ExitCode::from(code)
}

fn failure(message: &str) -> Value {
    json!({ "ok": false, "error": message })
}

fn list() -> (u8, Value) {
    match wia_scan::list_scanners() {
        Ok(scanners) => (0, json!({ "ok": true, "scanners": scanners })),
        Err(e) => (
            1,
            json!({ "ok": false, "error": e.message, "hresult": e.hresult }),
        ),
    }
}

struct ScanCommand {
    options: ScanOptions,
    out: PathBuf,
    format: Format,
    prefix: String,
    progress: bool,
}

fn parse_scan(arguments: &[String]) -> Result<ScanCommand, String> {
    let mut options = ScanOptions::new(String::new());
    let mut out = None;
    let mut format = Format::Png;
    let mut prefix = None;
    let mut progress = false;
    let mut iter = arguments.iter();
    while let Some(flag) = iter.next() {
        let mut value = || {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value."))
        };
        match flag.as_str() {
            "--device" => options.device = value()?,
            "--out" => out = Some(PathBuf::from(value()?)),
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
                    .map_err(|_| "--timeout must be a whole number of seconds.".to_string())?;
                options.timeout = Duration::from_secs(seconds.max(1));
            }
            "--progress" => progress = true,
            other => return Err(format!("Unknown option {other}.")),
        }
    }
    if options.device.is_empty() {
        return Err("--device is required. Run \"wia-scan list\" to see device IDs.".into());
    }
    Ok(ScanCommand {
        options,
        out: out.ok_or("--out is required.")?,
        format,
        prefix: prefix.unwrap_or_else(output::default_prefix),
        progress,
    })
}

fn scan(command: ScanCommand) -> (u8, Value) {
    // Let the caller stop the scan by writing "cancel" to stdin.
    std::thread::spawn(|| {
        let mut line = String::new();
        while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            if line.trim().eq_ignore_ascii_case("cancel") {
                wia_scan::cancel();
                return;
            }
            line.clear();
        }
    });
    let outcome = wia_scan::scan(&command.options, |event| {
        if command.progress {
            let line = match event {
                Progress::Percent(n) => json!({ "progress": n }),
                Progress::PageDone(n) => json!({ "page": n }),
            };
            eprintln!("{line}");
        }
    });
    // Save whatever pages were finished, even if the scan stopped early.
    let saved = output::save(
        &outcome.pages,
        &command.out,
        &command.prefix,
        command.format,
        command.options.dpi,
    );
    let (files, save_error) = match saved {
        Ok(files) => (files, None),
        Err(e) => (vec![], Some(format!("Could not save pages: {e}"))),
    };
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
    });
    (if error.is_none() { 0 } else { 1 }, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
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
}
