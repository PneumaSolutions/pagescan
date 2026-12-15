//! Raw video frames, as cameras send them, turned into images. No platform calls here, so the conversions are tested everywhere.
use image::{DynamicImage, RgbImage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Rgb24,
    Rgb32,
    Yuy2,
    Uyvy,
    Nv12,
    /// Planar, U before V.
    I420,
    /// Planar, V before U.
    Yv12,
    Jpeg,
}

/// `height` is the header's: positive means bottom-up for RGB, and nothing for the others.
pub(crate) fn decode(
    layout: Layout,
    width: i32,
    height: i32,
    data: &[u8],
) -> Result<DynamicImage, String> {
    if layout == Layout::Jpeg {
        return image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)
            .map_err(|e| format!("the JPEG frame could not be decoded: {e}"));
    }
    let (w, h) = (
        width.unsigned_abs() as usize,
        height.unsigned_abs() as usize,
    );
    if w == 0 || h == 0 || w > 20_000 || h > 20_000 {
        return Err(format!("the frame size {width} x {height} makes no sense"));
    }
    let chroma = w.div_ceil(2);
    let expected = match layout {
        Layout::Rgb24 => (w * 3).next_multiple_of(4) * h,
        Layout::Rgb32 => w * 4 * h,
        Layout::Yuy2 | Layout::Uyvy => chroma * 4 * h,
        Layout::Nv12 | Layout::I420 | Layout::Yv12 => w * h + chroma * 2 * h.div_ceil(2),
        Layout::Jpeg => unreachable!(),
    };
    if data.len() < expected {
        return Err(format!(
            "the frame has {} bytes, but {width} x {height} {layout:?} needs {expected}",
            data.len()
        ));
    }
    let source_row = |y: usize| if height > 0 { h - 1 - y } else { y };
    let pixel = |x: usize, y: usize| -> [u8; 3] {
        match layout {
            Layout::Rgb24 => {
                let at = source_row(y) * (w * 3).next_multiple_of(4) + x * 3;
                [data[at + 2], data[at + 1], data[at]]
            }
            Layout::Rgb32 => {
                let at = (source_row(y) * w + x) * 4;
                [data[at + 2], data[at + 1], data[at]]
            }
            Layout::Yuy2 => {
                let at = y * chroma * 4 + x / 2 * 4;
                yuv(data[at + x % 2 * 2], data[at + 1], data[at + 3])
            }
            Layout::Uyvy => {
                let at = y * chroma * 4 + x / 2 * 4;
                yuv(data[at + 1 + x % 2 * 2], data[at], data[at + 2])
            }
            Layout::Nv12 => {
                let at = w * h + (y / 2 * chroma + x / 2) * 2;
                yuv(data[y * w + x], data[at], data[at + 1])
            }
            Layout::I420 | Layout::Yv12 => {
                let first = w * h + y / 2 * chroma + x / 2;
                let second = first + chroma * h.div_ceil(2);
                let (u, v) = if layout == Layout::I420 {
                    (first, second)
                } else {
                    (second, first)
                };
                yuv(data[y * w + x], data[u], data[v])
            }
            Layout::Jpeg => unreachable!(),
        }
    };
    Ok(DynamicImage::ImageRgb8(RgbImage::from_fn(
        w as u32,
        h as u32,
        |x, y| image::Rgb(pixel(x as usize, y as usize)),
    )))
}

/// BT.601 video range, what webcams send.
fn yuv(y: u8, u: u8, v: u8) -> [u8; 3] {
    let (c, d, e) = (i32::from(y) - 16, i32::from(u) - 128, i32::from(v) - 128);
    let channel = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
    [
        channel(298 * c + 409 * e),
        channel(298 * c - 100 * d - 208 * e),
        channel(298 * c + 516 * d),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(image: &DynamicImage, x: u32, y: u32) -> [u8; 3] {
        image.to_rgb8().get_pixel(x, y).0
    }

    #[test]
    fn rgb_rows_are_bottom_up_unless_the_height_is_negative() {
        // One pixel wide, two high, each row padded to four bytes, in BGR order.
        let data = [1, 2, 3, 0, 4, 5, 6, 0];
        let up = decode(Layout::Rgb24, 1, 2, &data).unwrap();
        assert_eq!((rgb(&up, 0, 0), rgb(&up, 0, 1)), ([6, 5, 4], [3, 2, 1]));
        let down = decode(Layout::Rgb24, 1, -2, &data).unwrap();
        assert_eq!(rgb(&down, 0, 0), [3, 2, 1]);
    }

    #[test]
    fn every_yuv_layout_reads_the_same_red_picture() {
        // Red in BT.601: Y 81, U 90, V 240.
        let (y, u, v) = (81, 90, 240);
        let frames = [
            (Layout::Yuy2, vec![y, u, y, v, y, u, y, v]),
            (Layout::Uyvy, vec![u, y, v, y, u, y, v, y]),
            (Layout::Nv12, vec![y, y, y, y, u, v]),
            (Layout::I420, vec![y, y, y, y, u, v]),
            (Layout::Yv12, vec![y, y, y, y, v, u]),
        ];
        for (layout, data) in frames {
            let image = decode(layout, 2, 2, &data).unwrap();
            for (x, row) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let [r, g, b] = rgb(&image, x, row);
                assert!(r > 250 && g < 5 && b < 5, "{layout:?}: {r} {g} {b}");
            }
        }
    }

    #[test]
    fn a_short_frame_is_an_error_not_a_panic() {
        assert!(decode(Layout::Nv12, 640, 480, &[0; 100]).is_err());
        assert!(decode(Layout::Yuy2, 0, 480, &[]).is_err());
        assert!(decode(Layout::Jpeg, 640, 480, &[0; 100]).is_err());
    }
}
