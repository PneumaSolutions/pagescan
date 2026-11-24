//! Decode page images handed over by a scanner driver. Driver data is
//! untrusted: the header is checked against the page limits before any
//! pixel buffer is allocated, and the decoder runs with allocation limits.
use crate::{MAXIMUM_PAGE_BYTES, MAXIMUM_PAGE_PIXELS, MAXIMUM_SCAN_BYTES};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::{
    io::{self, Cursor, Read},
    path::Path,
};

/// Decode one page. `format` is the expected format, or `None` to detect it
/// from the data. Fails, without allocating pixels, when the declared size
/// is empty or larger than [`MAXIMUM_PAGE_PIXELS`].
pub fn page(bytes: &[u8], format: Option<ImageFormat>) -> Result<DynamicImage, String> {
    let reader = || -> Result<ImageReader<Cursor<&[u8]>>, String> {
        let reader = ImageReader::new(Cursor::new(bytes));
        match format {
            Some(format) => Ok(ImageReader::with_format(Cursor::new(bytes), format)),
            None => reader.with_guessed_format().map_err(|e| e.to_string()),
        }
    };
    let (width, height) = reader()?
        .into_dimensions()
        .map_err(|e| format!("Could not read a scanned page: {e}"))?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAXIMUM_PAGE_PIXELS {
        return Err("Scanned page dimensions exceed the supported limit.".into());
    }
    let mut reader = reader()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    // Room for 8-bit RGBA; 16-bit pages near the pixel limit are refused.
    limits.max_alloc = Some(MAXIMUM_PAGE_PIXELS * 4);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("Could not read a scanned page: {e}"))
}

/// Read a page file written by a driver, refusing files over
/// [`MAXIMUM_PAGE_BYTES`] (checked while reading, not just from metadata).
pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAXIMUM_PAGE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAXIMUM_PAGE_BYTES {
        return Err(io::Error::other("Scanned page exceeded the size limit."));
    }
    Ok(bytes)
}

/// Memory held by a decoded page.
pub fn page_bytes(page: &DynamicImage) -> u64 {
    page.as_bytes().len() as u64
}

/// Check that adding `next` keeps the pages of one scan within
/// [`MAXIMUM_SCAN_BYTES`]. Returns the error message to report otherwise.
pub fn check_total(pages: &[DynamicImage], next: &DynamicImage) -> Result<(), String> {
    check_total_within(pages, next, MAXIMUM_SCAN_BYTES)
}

pub(crate) fn check_total_within(
    pages: &[DynamicImage],
    next: &DynamicImage,
    limit: u64,
) -> Result<(), String> {
    let held: u64 = pages.iter().map(page_bytes).sum();
    if held.saturating_add(page_bytes(next)) > limit {
        return Err(format!(
            "The scan stopped after {} pages because it reached the memory limit. \
             Scan fewer pages at a time, or use a lower DPI or gray.",
            pages.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A BMP header declaring `width` x `height` at 24 bits, with no pixels.
    fn bmp_header(width: i32, height: i32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(b"BM");
        b.extend(54u32.to_le_bytes()); // file size (wrong on purpose)
        b.extend([0u8; 4]);
        b.extend(54u32.to_le_bytes()); // pixel data offset
        b.extend(40u32.to_le_bytes()); // BITMAPINFOHEADER
        b.extend(width.to_le_bytes());
        b.extend(height.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(24u16.to_le_bytes());
        b.extend([0u8; 24]);
        b
    }

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn decodes_valid_pages() {
        let bmp = encode(&DynamicImage::new_rgb8(3, 2), ImageFormat::Bmp);
        let page = page(&bmp, Some(ImageFormat::Bmp)).unwrap();
        assert_eq!((page.width(), page.height()), (3, 2));
        let png = encode(&DynamicImage::new_luma8(5, 4), ImageFormat::Png);
        assert_eq!(super::page(&png, None).unwrap().width(), 5);
    }

    #[test]
    fn rejects_giant_empty_and_malformed_pages() {
        // 20000 x 20000 (400 megapixels) declared in a 54-byte file: refused before decoding.
        let err = page(&bmp_header(20_000, 20_000), Some(ImageFormat::Bmp)).unwrap_err();
        assert!(err.contains("exceed"), "{err}");
        // Top-down BMP (negative height) with a giant size.
        assert!(page(&bmp_header(30_000, -30_000), Some(ImageFormat::Bmp)).is_err());
        assert!(page(&bmp_header(0, 10), Some(ImageFormat::Bmp)).is_err());
        // Plausible size but no pixel data.
        assert!(page(&bmp_header(1000, 1000), Some(ImageFormat::Bmp)).is_err());
        assert!(page(b"not an image", None).is_err());
        assert!(page(b"", Some(ImageFormat::Bmp)).is_err());
        // A PNG whose header declares a huge size.
        let mut png = encode(&DynamicImage::new_luma8(1, 1), ImageFormat::Png);
        png[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        assert!(page(&png, None).is_err());
    }

    #[test]
    fn total_scan_memory_is_bounded() {
        let small = DynamicImage::new_luma8(10, 10);
        assert_eq!(page_bytes(&DynamicImage::new_rgb8(10, 10)), 300);
        assert!(check_total(std::slice::from_ref(&small), &small).is_ok());
        let pages = vec![small.clone(), small.clone()];
        assert!(check_total_within(&pages, &small, 300).is_ok());
        let err = check_total_within(&pages, &small, 299).unwrap_err();
        assert!(err.contains("after 2 pages"), "{err}");
    }

    #[test]
    fn page_files_are_read_with_a_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.bmp");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(read_file(&path).unwrap(), b"abc");
        assert!(read_file(&dir.path().join("missing")).is_err());
    }
}
