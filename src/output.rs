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

/// Save pages into `directory` (created if missing). PNG and JPEG give one
/// file per page (`prefix-001.png`, ...); PDF gives one file (`prefix.pdf`).
/// Existing files are never overwritten. Returns the paths written.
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
    if prefix.is_empty() || prefix.contains(['/', '\\', ':']) || prefix.contains("..") {
        return Err(io::Error::other("Invalid file name prefix."));
    }
    fs::create_dir_all(directory)?;
    let mut written = Vec::new();
    match format {
        Format::Pdf => {
            let jpegs = pages
                .iter()
                .map(|p| jpeg(p, dpi))
                .collect::<io::Result<Vec<_>>>()?;
            let path = directory.join(format!("{prefix}.pdf"));
            write_new(&path, &pdf::from_jpegs(&jpegs, dpi)?)?;
            written.push(path);
        }
        Format::Png | Format::Jpeg => {
            for (i, page) in pages.iter().enumerate() {
                let (ext, bytes) = if format == Format::Jpeg {
                    ("jpg", jpeg(page, dpi)?)
                } else {
                    let mut bytes = io::Cursor::new(Vec::new());
                    page.write_to(&mut bytes, image::ImageFormat::Png)
                        .map_err(io::Error::other)?;
                    ("png", bytes.into_inner())
                };
                let path = directory.join(format!("{prefix}-{:03}.{ext}", i + 1));
                write_new(&path, &bytes)?;
                written.push(path);
            }
        }
    }
    Ok(written)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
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
