//! A minimal image-only PDF writer: one JPEG per page, no extra dependencies.
use image::ImageDecoder;
use std::io::{self, Cursor, Write};

/// Build a PDF with one page per JPEG. Each page is sized from the image's
/// pixel size and `dpi`, so a letter page scanned at any DPI prints as letter.
pub fn from_jpegs(pages: &[Vec<u8>], dpi: u32) -> io::Result<Vec<u8>> {
    if pages.is_empty() {
        return Err(io::Error::other("A PDF needs at least one page."));
    }
    if dpi == 0 {
        return Err(io::Error::other("DPI must be greater than zero."));
    }
    let count = pages.len();
    let kids = (0..count)
        .map(|i| format!("{} 0 R", 3 + i * 3))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>").into_bytes(),
    ];
    for (i, jpeg) in pages.iter().enumerate() {
        let decoder =
            image::codecs::jpeg::JpegDecoder::new(Cursor::new(jpeg)).map_err(io::Error::other)?;
        let (w, h) = decoder.dimensions();
        let color = match decoder.color_type() {
            image::ColorType::L8 => "DeviceGray",
            image::ColorType::Rgb8 => "DeviceRGB",
            _ => return Err(io::Error::other("Unsupported JPEG color space.")),
        };
        if w == 0 || h == 0 {
            return Err(io::Error::other("Empty page image."));
        }
        let width = f64::from(w) * 72.0 / f64::from(dpi);
        let height = f64::from(h) * 72.0 / f64::from(dpi);
        let content = format!("q\n{width:.4} 0 0 {height:.4} 0 0 cm\n/Im0 Do\nQ\n");
        let id = 3 + i * 3;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width:.4} {height:.4}] \
                 /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>",
                id + 2,
                id + 1
            )
            .into_bytes(),
        );
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{content}endstream",
                content.len()
            )
            .into_bytes(),
        );
        let mut img = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /{color} \
             /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            jpeg.len()
        )
        .into_bytes();
        img.extend_from_slice(jpeg);
        img.extend(b"\nendstream");
        objects.push(img);
    }
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj", i + 1)?;
        pdf.extend(object);
        pdf.extend(b"\nendobj\n");
    }
    let xref = pdf.len();
    write!(pdf, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1)?;
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ")?;
    }
    write!(
        pdf,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    )?;
    Ok(pdf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(image: image::DynamicImage) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Jpeg)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn pages_are_sized_from_dpi_and_xref_is_valid() {
        let pages = vec![
            jpeg(image::DynamicImage::new_rgb8(300, 600)),
            jpeg(image::DynamicImage::new_luma8(150, 150)),
        ];
        let pdf = from_jpegs(&pages, 300).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.starts_with("%PDF-1.4"));
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/MediaBox [0 0 72.0000 144.0000]"));
        assert!(text.contains("/DeviceGray"));
        assert!(text.contains("/DeviceRGB"));
        // startxref points at the xref table.
        let start: usize = text
            .rsplit("startxref\n")
            .next()
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(pdf[start..].starts_with(b"xref"));
        assert!(from_jpegs(&[], 300).is_err());
    }
}
