//! Save scanned pages to a folder.
use crate::{ColorMode, pdf};
use image::{DynamicImage, codecs::jpeg::JpegEncoder};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Png,
    Jpeg,
    Pdf,
}

impl FromStr for Format {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "png" => Ok(Self::Png),
            "jpeg" | "jpg" => Ok(Self::Jpeg),
            "pdf" => Ok(Self::Pdf),
            _ => Err(format!("Unknown format \"{value}\". Use png, jpeg or pdf.")),
        }
    }
}

/// JPEG quality used for JPEG files and PDF pages.
pub const JPEG_QUALITY: u8 = 90;

/// Encode one page as JPEG, tagged with its DPI.
pub fn jpeg(page: &DynamicImage, dpi: u32) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
    let density = u16::try_from(dpi).unwrap_or(u16::MAX);
    encoder.set_pixel_density(image::codecs::jpeg::PixelDensity::dpi(density));
    // Encode the raw pixels so gray pages stay single-channel JPEGs.
    let page = match page {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_) => page,
        other => &DynamicImage::ImageRgb8(other.to_rgb8()),
    };
    encoder
        .encode(
            page.as_bytes(),
            page.width(),
            page.height(),
            page.color().into(),
        )
        .map_err(io::Error::other)?;
    Ok(bytes)
}

/// Make sure a page is in the requested color mode (drivers do not always obey).
pub fn normalize(page: DynamicImage, color: ColorMode) -> DynamicImage {
    match color {
        ColorMode::Gray => match page {
            DynamicImage::ImageLuma8(_) => page,
            other => DynamicImage::ImageLuma8(other.to_luma8()),
        },
        ColorMode::Color => match page {
            DynamicImage::ImageRgb8(_) => page,
            other => DynamicImage::ImageRgb8(other.to_rgb8()),
        },
    }
}

/// A default file name prefix such as `scan-20261121-143005` (UTC).
pub fn default_prefix() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "scan-{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Longest accepted file name prefix, in characters.
pub const MAXIMUM_PREFIX_CHARS: usize = 100;

/// Check that `prefix` is a plain file name part on every platform: no path
/// separators, no `..`, no characters Windows forbids or control characters,
/// no Windows device name (`CON`, `NUL`, `COM1`, ...), and no trailing dot or
/// space (which Windows strips).
pub fn validate_prefix(prefix: &str) -> io::Result<()> {
    let invalid = || {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid file name prefix. Use letters, numbers, spaces, dashes or underscores.",
        ))
    };
    if prefix.is_empty()
        || prefix.chars().count() > MAXIMUM_PREFIX_CHARS
        || prefix.contains("..")
        || prefix.ends_with(['.', ' '])
        || prefix.starts_with(' ')
        || prefix.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return invalid();
    }
    // Windows treats these names as devices, with or without an extension.
    let stem = prefix.split('.').next().unwrap_or(prefix).trim_end();
    let upper = stem.to_ascii_uppercase();
    let device = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper[3..].chars().all(|c| c.is_ascii_digit()))
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(&stem[3..], "\u{b9}" | "\u{b2}" | "\u{b3}"));
    if device {
        return invalid();
    }
    Ok(())
}

/// The file names [`save`] would write for `count` pages.
pub fn file_names(prefix: &str, format: Format, count: usize) -> Vec<String> {
    match format {
        Format::Pdf => vec![format!("{prefix}.pdf")],
        Format::Png | Format::Jpeg => {
            let ext = if format == Format::Jpeg { "jpg" } else { "png" };
            (1..=count)
                .map(|i| format!("{prefix}-{i:03}.{ext}"))
                .collect()
        }
    }
}

/// Save pages into `directory` (created if missing). PNG and JPEG give one
/// file per page (`prefix-001.png`, ...); PDF gives one file (`prefix.pdf`).
/// Existing files are never overwritten: if any target name exists, nothing
/// is written and the error kind is [`io::ErrorKind::AlreadyExists`]. If
/// writing fails partway, the files this call wrote are removed, so an error
/// always means no files were left behind. Returns the paths written.
pub fn save(
    pages: &[DynamicImage],
    directory: &Path,
    prefix: &str,
    format: Format,
    dpi: u32,
) -> io::Result<Vec<PathBuf>> {
    if pages.is_empty() {
        return Ok(vec![]);
    }
    validate_prefix(prefix)?;
    if directory.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The output folder is empty.",
        ));
    }
    fs::create_dir_all(directory)?;
    let paths: Vec<PathBuf> = file_names(prefix, format, pages.len())
        .into_iter()
        .map(|name| directory.join(name))
        .collect();
    // Check every name first, so a name clash does not leave some pages saved.
    if let Some(existing) = paths.iter().find(|p| p.symlink_metadata().is_ok()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists.", existing.display()),
        ));
    }
    let mut written = Vec::new();
    let result = (|| {
        match format {
            Format::Pdf => {
                let jpegs = pages
                    .iter()
                    .map(|p| jpeg(p, dpi))
                    .collect::<io::Result<Vec<_>>>()?;
                write_new(&paths[0], &pdf::from_jpegs(&jpegs, dpi)?)?;
                written.push(paths[0].clone());
            }
            Format::Png | Format::Jpeg => {
                for (page, path) in pages.iter().zip(&paths) {
                    let bytes = if format == Format::Jpeg {
                        jpeg(page, dpi)?
                    } else {
                        let mut bytes = io::Cursor::new(Vec::new());
                        page.write_to(&mut bytes, image::ImageFormat::Png)
                            .map_err(io::Error::other)?;
                        bytes.into_inner()
                    };
                    write_new(path, &bytes)?;
                    written.push(path.clone());
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(written),
        Err(e) => {
            for path in &written {
                let _ = fs::remove_file(path);
            }
            Err(e)
        }
    }
}

/// Create `path` (never replacing an existing file or following a symlink at
/// that name) and write `bytes`. A partly written file is removed.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_each_format_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let pages = vec![DynamicImage::new_rgb8(4, 6), DynamicImage::new_rgb8(4, 6)];
        let png = save(&pages, dir.path(), "a", Format::Png, 300).unwrap();
        assert_eq!(png.len(), 2);
        assert!(png[1].ends_with("a-002.png"));
        let decoded = image::open(&png[0]).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (4, 6));
        let jpg = save(&pages, dir.path(), "b", Format::Jpeg, 300).unwrap();
        assert!(jpg[0].ends_with("b-001.jpg"));
        let pdf = save(&pages, dir.path(), "c", Format::Pdf, 300).unwrap();
        assert_eq!(pdf.len(), 1);
        assert!(fs::read(&pdf[0]).unwrap().starts_with(b"%PDF"));
        assert!(save(&pages, dir.path(), "a", Format::Png, 300).is_err());
        assert!(save(&pages, dir.path(), "../x", Format::Png, 300).is_err());
    }

    #[test]
    fn prefixes_cannot_escape_or_name_devices() {
        for good in [
            "scan-20261121-143005",
            "Letter to Bob",
            "a.b",
            "page_1",
            "r\u{e9}sum\u{e9}",
            "CONFIG",
            "COM10",
        ] {
            assert!(validate_prefix(good).is_ok(), "{good}");
        }
        let long = "x".repeat(MAXIMUM_PREFIX_CHARS + 1);
        for bad in [
            "",
            "..",
            "../x",
            "a/b",
            "a\\b",
            "C:x",
            "x:stream",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a|b",
            "tab\there",
            "nul\0",
            "trailing.",
            "trailing ",
            " leading",
            "CON",
            "con",
            "NUL.txt",
            "Com1",
            "LPT9",
            "aux .x",
            "COM\u{b9}",
            long.as_str(),
        ] {
            assert!(validate_prefix(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_name_clash_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pages = vec![DynamicImage::new_rgb8(4, 6); 3];
        // Page 2's name is taken: no page may be written.
        fs::write(dir.path().join("p-002.png"), b"keep").unwrap();
        let err = save(&pages, dir.path(), "p", Format::Png, 300).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!dir.path().join("p-001.png").exists());
        assert!(!dir.path().join("p-003.png").exists());
        assert_eq!(fs::read(dir.path().join("p-002.png")).unwrap(), b"keep");
        assert!(save(&pages, Path::new(""), "p", Format::Png, 300).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_at_target_names_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"secret").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("s.pdf")).unwrap();
        let pages = vec![DynamicImage::new_rgb8(4, 6)];
        assert!(save(&pages, dir.path(), "s", Format::Pdf, 300).is_err());
        // A dangling link is refused too.
        std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join("d.pdf")).unwrap();
        assert!(save(&pages, dir.path(), "d", Format::Pdf, 300).is_err());
        assert!(!dir.path().join("nowhere").exists());
        assert_eq!(fs::read(&victim).unwrap(), b"secret");
    }

    #[test]
    fn gray_mode_is_enforced() {
        let page = normalize(DynamicImage::new_rgb8(2, 2), ColorMode::Gray);
        assert!(matches!(page, DynamicImage::ImageLuma8(_)));
        let jpeg = jpeg(&page, 200).unwrap();
        use image::ImageDecoder;
        let decoder = image::codecs::jpeg::JpegDecoder::new(io::Cursor::new(&jpeg)).unwrap();
        assert_eq!(decoder.color_type(), image::ColorType::L8);
    }

    #[test]
    fn formats_and_dates() {
        assert_eq!("JPG".parse::<Format>().unwrap(), Format::Jpeg);
        assert!("tiff".parse::<Format>().is_err());
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_413), (2025, 11, 21));
        assert!(default_prefix().starts_with("scan-"));
    }
}
