//! Scan pages from Windows scanners through WIA 2.0.
//!
//! The library has three parts:
//!
//! * [`list_scanners`] finds local WIA scanners and their sources (flatbed, feeder).
//! * [`scan`] captures one or more pages and returns them as decoded images.
//! * [`output::save`] writes pages to a folder as PNG, JPEG or a single PDF.
//!
//! Scanning only works on Windows. On other platforms the functions return an
//! error, but the image, PDF and output helpers work everywhere.
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

pub mod output;
pub mod pdf;
pub mod resolution;
#[cfg(windows)]
pub mod wia;
#[cfg(windows)]
mod wia1;
#[cfg(windows)]
mod wia_stream;

pub use image::DynamicImage;

/// Largest byte stream accepted from a driver for one page.
pub const MAXIMUM_PAGE_BYTES: u64 = 1_000_000_000;
/// Largest decoded page, in pixels (about 1200 DPI on a legal-size page).
pub const MAXIMUM_PAGE_PIXELS: u64 = 250_000_000;
/// Largest number of pages accepted in one scan.
pub const MAXIMUM_PAGES: usize = 500;

/// A local WIA scanner.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Sources on this scanner. Empty when they could not be read.
    pub sources: Vec<Source>,
    /// Why sources could not be read, if they could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A paper source on a scanner.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Source {
    /// WIA full item name; pass to [`ScanOptions::source`] to pick this source.
    pub id: String,
    pub kind: SourceKind,
    pub duplex: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Flatbed,
    Feeder,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    #[default]
    Color,
    Gray,
}

/// Which source to scan from.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum SourceChoice {
    /// The flatbed if the scanner has one, otherwise its first source.
    #[default]
    Auto,
    Flatbed,
    Feeder,
    /// A WIA full item name, as listed in [`Source::id`].
    Id(String),
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    /// WIA device ID, as listed in [`Device::id`].
    pub device: String,
    pub source: SourceChoice,
    pub dpi: u32,
    pub color: ColorMode,
    /// Scan both sides (feeder only).
    pub duplex: bool,
    /// Give up after this long.
    pub timeout: Duration,
}

impl ScanOptions {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            source: SourceChoice::Auto,
            dpi: 300,
            color: ColorMode::Color,
            duplex: false,
            timeout: Duration::from_secs(900),
        }
    }
}

/// The result of a scan. `pages` holds every completed page, even when
/// `error` says the scan stopped early (for example, a paper jam in a feeder).
#[derive(Debug, Default)]
pub struct ScanOutcome {
    pub pages: Vec<DynamicImage>,
    pub error: Option<ScanError>,
}

#[derive(Clone, Debug)]
pub struct ScanError {
    pub message: String,
    /// The Windows HRESULT, when the error came from Windows or the driver.
    pub hresult: Option<u32>,
}

impl ScanError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hresult: None,
        }
    }
}
impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ScanError {}
impl From<std::io::Error> for ScanError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e.to_string())
    }
}

/// Progress reported during a scan.
#[derive(Clone, Copy, Debug)]
pub enum Progress {
    /// Percent of the current page transferred (0 to 100).
    Percent(i32),
    /// A page finished; the number is its 1-based position.
    PageDone(usize),
}

/// List local WIA scanners and their sources.
pub fn list_scanners() -> Result<Vec<Device>, ScanError> {
    #[cfg(windows)]
    {
        wia::devices()
    }
    #[cfg(not(windows))]
    {
        Err(unsupported())
    }
}

/// Scan pages. `progress` is called on the calling thread while the scan runs.
pub fn scan(options: &ScanOptions, progress: impl FnMut(Progress)) -> ScanOutcome {
    #[cfg(windows)]
    {
        wia::scan(options, progress)
    }
    #[cfg(not(windows))]
    {
        let _ = (options, progress);
        ScanOutcome {
            pages: vec![],
            error: Some(unsupported()),
        }
    }
}

/// Ask a running [`scan`] to stop. Pages finished so far are kept.
pub fn cancel() {
    #[cfg(windows)]
    wia::cancel();
}

#[cfg(not(windows))]
fn unsupported() -> ScanError {
    ScanError::new("Scanning requires Windows (WIA 2.0).")
}
