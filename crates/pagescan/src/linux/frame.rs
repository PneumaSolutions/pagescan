//! Turning SANE's raw frame data into an image. No SANE calls here, so this
//! is tested on any machine. Everything about the frame comes from the
//! backend and is checked before memory is allocated for it.
use super::ffi::{FRAME_GRAY, FRAME_RGB, SANE_Parameters};
use crate::{MAXIMUM_PAGE_BYTES, MAXIMUM_PAGE_PIXELS};
use image::{DynamicImage, GrayImage, RgbImage};

/// The checked shape of one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub color: bool,
    pub depth: u32,
    pub width: u32,
    pub bytes_per_line: usize,
    /// `None` when the backend does not know the height in advance (hand
    /// scanners, some feeders); the data is then read until the end.
    pub lines: Option<u32>,
}

impl Layout {
    pub fn check(p: &SANE_Parameters) -> Result<Self, String> {
        let color = match p.format {
            FRAME_GRAY => false,
            FRAME_RGB => true,
            // Red, green and blue in separate passes: only very old scanners.
            _ => return Err("This scanner sends color in three passes, which is not supported. Scan in gray instead.".into()),
        };
        let depth = u32::try_from(p.depth).unwrap_or(0);
        if !matches!((color, depth), (false, 1 | 8 | 16) | (true, 8 | 16)) {
            return Err(format!(
                "The scanner sent pages with an unsupported bit depth ({}).",
                p.depth
            ));
        }
        let width = u32::try_from(p.pixels_per_line).ok().filter(|w| *w > 0);
        let bytes_per_line = usize::try_from(p.bytes_per_line).ok().filter(|b| *b > 0);
        let (Some(width), Some(bytes_per_line)) = (width, bytes_per_line) else {
            return Err("The scanner sent a page with no size.".into());
        };
        let channels = if color { 3 } else { 1 };
        let needed = (u64::from(width) * u64::from(depth) * channels).div_ceil(8);
        if (bytes_per_line as u64) < needed {
            return Err("The scanner sent page lines too short for their width.".into());
        }
        let lines = match p.lines {
            -1 => None,
            n if n > 0 => Some(n as u32),
            _ => return Err("The scanner sent a page with no size.".into()),
        };
        let layout = Self {
            color,
            depth,
            width,
            bytes_per_line,
            lines,
        };
        if let Some(lines) = lines {
            layout.check_height(lines)?;
            if layout.bytes_per_line as u64 * u64::from(lines) > MAXIMUM_PAGE_BYTES {
                return Err("The scanned page is too large.".into());
            }
        } else if u64::from(width) > MAXIMUM_PAGE_PIXELS {
            return Err("The scanned page is too large.".into());
        }
        Ok(layout)
    }

    fn check_height(&self, lines: u32) -> Result<(), String> {
        if u64::from(self.width) * u64::from(lines) > MAXIMUM_PAGE_PIXELS {
            return Err("The scanned page is too large.".into());
        }
        Ok(())
    }

    /// Largest number of bytes to accept from the backend for this frame.
    pub fn byte_limit(&self) -> u64 {
        match self.lines {
            Some(lines) => self.bytes_per_line as u64 * u64::from(lines),
            None => {
                let by_pixels = MAXIMUM_PAGE_PIXELS / u64::from(self.width);
                (by_pixels * self.bytes_per_line as u64).min(MAXIMUM_PAGE_BYTES)
            }
        }
    }

    /// Build the page from the bytes read. A frame cut short (the backend
    /// ended early) keeps only its complete lines.
    pub fn image(&self, data: &[u8]) -> Result<DynamicImage, String> {
        let lines = data.len() / self.bytes_per_line;
        let lines = self.lines.map_or(lines, |l| lines.min(l as usize));
        if lines == 0 {
            return Err("The scanner sent an empty page.".into());
        }
        let height = u32::try_from(lines).map_err(|_| "The scanned page is too large.")?;
        self.check_height(height)?;
        let width = self.width as usize;
        let rows = data.chunks_exact(self.bytes_per_line).take(lines);
        Ok(if self.color {
            let mut pixels = Vec::with_capacity(width * lines * 3);
            for row in rows {
                match self.depth {
                    8 => pixels.extend_from_slice(&row[..width * 3]),
                    _ => pixels.extend(row[..width * 6].as_chunks::<2>().0.iter().map(high_byte)),
                }
            }
            DynamicImage::ImageRgb8(
                RgbImage::from_raw(self.width, height, pixels).ok_or("Bad page size.")?,
            )
        } else {
            let mut pixels = Vec::with_capacity(width * lines);
            for row in rows {
                match self.depth {
                    // SANE line art: one bit per pixel, most significant bit
                    // first, and a set bit is black.
                    1 => pixels.extend((0..width).map(|x| {
                        if row[x / 8] & (0x80 >> (x % 8)) != 0 {
                            0
                        } else {
                            255
                        }
                    })),
                    8 => pixels.extend_from_slice(&row[..width]),
                    _ => pixels.extend(row[..width * 2].as_chunks::<2>().0.iter().map(high_byte)),
                }
            }
            DynamicImage::ImageLuma8(
                GrayImage::from_raw(self.width, height, pixels).ok_or("Bad page size.")?,
            )
        })
    }
}

/// 16-bit samples come in the machine's byte order.
fn high_byte(sample: &[u8; 2]) -> u8 {
    (u16::from_ne_bytes([sample[0], sample[1]]) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters(format: i32, depth: i32, width: i32, bpl: i32, lines: i32) -> SANE_Parameters {
        SANE_Parameters {
            format,
            last_frame: 1,
            bytes_per_line: bpl,
            pixels_per_line: width,
            lines,
            depth,
        }
    }

    #[test]
    fn gray_lines_with_padding_drop_the_padding() {
        let layout = Layout::check(&parameters(FRAME_GRAY, 8, 3, 4, 2)).unwrap();
        let page = layout.image(&[1, 2, 3, 99, 4, 5, 6, 99]).unwrap();
        assert_eq!(page.to_luma8().into_raw(), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn line_art_bits_are_black_when_set() {
        let layout = Layout::check(&parameters(FRAME_GRAY, 1, 10, 2, 1)).unwrap();
        let page = layout.image(&[0b1000_0001, 0b0100_0000]).unwrap();
        let pixels = page.to_luma8().into_raw();
        assert_eq!(pixels, vec![0, 255, 255, 255, 255, 255, 255, 0, 255, 0]);
    }

    #[test]
    fn sixteen_bit_color_keeps_the_high_byte() {
        let layout = Layout::check(&parameters(FRAME_RGB, 16, 1, 6, 1)).unwrap();
        let mut row = vec![];
        for value in [0x1234u16, 0xABCD, 0xFF00] {
            row.extend_from_slice(&value.to_ne_bytes());
        }
        assert_eq!(
            layout.image(&row).unwrap().to_rgb8().into_raw(),
            vec![0x12, 0xAB, 0xFF]
        );
    }

    #[test]
    fn unknown_height_reads_whole_lines_only() {
        let layout = Layout::check(&parameters(FRAME_GRAY, 8, 2, 2, -1)).unwrap();
        assert_eq!(layout.lines, None);
        let page = layout.image(&[1, 2, 3, 4, 5]).unwrap();
        assert_eq!((page.width(), page.height()), (2, 2));
        assert!(layout.byte_limit() <= MAXIMUM_PAGE_BYTES);
    }

    #[test]
    fn hostile_parameters_are_rejected_before_allocating() {
        // Lines too short for the width.
        assert!(Layout::check(&parameters(FRAME_RGB, 8, 100, 299, 10)).is_err());
        // Zero, negative and absurd sizes.
        assert!(Layout::check(&parameters(FRAME_GRAY, 8, 0, 1, 1)).is_err());
        assert!(Layout::check(&parameters(FRAME_GRAY, 8, 1, 1, 0)).is_err());
        assert!(Layout::check(&parameters(FRAME_GRAY, 8, -4, 1, 1)).is_err());
        assert!(Layout::check(&parameters(FRAME_GRAY, 8, 100_000, 100_000, 100_000)).is_err());
        assert!(Layout::check(&parameters(FRAME_GRAY, 8, 1, i32::MAX, i32::MAX)).is_err());
        // Unsupported depth and three-pass frames.
        assert!(Layout::check(&parameters(FRAME_GRAY, 12, 1, 2, 1)).is_err());
        assert!(Layout::check(&parameters(FRAME_RGB, 1, 8, 3, 1)).is_err());
        assert!(Layout::check(&parameters(2, 8, 1, 1, 1)).is_err());
    }

    #[test]
    fn a_page_cut_short_keeps_complete_lines_and_an_empty_one_is_an_error() {
        let layout = Layout::check(&parameters(FRAME_GRAY, 8, 2, 2, 3)).unwrap();
        assert_eq!(layout.image(&[1, 2, 3]).unwrap().height(), 1);
        assert!(layout.image(&[1]).is_err());
        // More data than announced is cut at the announced height.
        assert_eq!(layout.image(&[0; 10]).unwrap().height(), 3);
    }
}
