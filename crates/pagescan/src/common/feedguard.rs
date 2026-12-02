//! A safety net for feeder loops that scan one page per transfer (the
//! Windows WIA 1.0 path). Some drivers do not say when the feeder is empty:
//! they scan the flatbed instead, forever. Such pages are either blank (the
//! glass is clear) or the same page again (a sheet is on the glass), so the
//! loop stops at the first page that is a copy of the one before, and at the
//! second blank page in a row. A single blank page is kept: it can be the
//! back of a sheet. A feeder scan on such a driver may therefore end with one
//! trailing blank page.
use image::DynamicImage;

#[derive(Default)]
pub(crate) struct FeedGuard {
    last: Option<(u32, u32, u64)>,
    blank_in_a_row: usize,
}

/// Pixel bytes at or above this count as paper white.
const WHITE: u8 = 244;

impl FeedGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Whether `page` is a new page of the job. False means the feed is over
    /// and the page must not be delivered.
    pub(crate) fn accept(&mut self, page: &DynamicImage) -> bool {
        let bytes = page.as_bytes();
        // Every 5th byte is plenty to tell a blank page or a repeat apart.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut blank = true;
        for byte in bytes.iter().step_by(5) {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
            blank &= *byte >= WHITE;
        }
        let key = (page.width(), page.height(), hash);
        if self.last == Some(key) {
            return false;
        }
        self.blank_in_a_row = if blank { self.blank_in_a_row + 1 } else { 0 };
        if self.blank_in_a_row >= 2 {
            return false;
        }
        self.last = Some(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma};

    fn page(shade: u8, mark: u32) -> DynamicImage {
        let mut image = GrayImage::from_pixel(40, 40, Luma([shade]));
        for x in 0..mark.min(40) {
            image.put_pixel(x, 3, Luma([0]));
        }
        DynamicImage::ImageLuma8(image)
    }

    #[test]
    fn different_pages_pass() {
        let mut guard = FeedGuard::new();
        assert!(guard.accept(&page(255, 5)));
        assert!(guard.accept(&page(255, 9)));
        assert!(guard.accept(&page(255, 20)));
    }

    #[test]
    fn a_copy_of_the_last_page_ends_the_feed() {
        let mut guard = FeedGuard::new();
        assert!(guard.accept(&page(255, 5)));
        assert!(!guard.accept(&page(255, 5)));
    }

    #[test]
    fn one_blank_page_is_kept_the_second_in_a_row_ends_the_feed() {
        let mut guard = FeedGuard::new();
        assert!(guard.accept(&page(255, 5)));
        // The back of a sheet.
        assert!(guard.accept(&page(255, 0)));
        // The next blank is a copy of it, or a second blank: either way, over.
        assert!(!guard.accept(&page(255, 0)));
    }

    #[test]
    fn a_blank_between_real_pages_does_not_stop_the_feed() {
        let mut guard = FeedGuard::new();
        assert!(guard.accept(&page(255, 5)));
        assert!(guard.accept(&page(255, 0)));
        assert!(guard.accept(&page(255, 12)));
        assert!(guard.accept(&page(255, 0)));
        assert!(guard.accept(&page(255, 7)));
    }

    #[test]
    fn a_gray_page_is_not_blank() {
        let mut guard = FeedGuard::new();
        assert!(guard.accept(&page(200, 0)));
        assert!(guard.accept(&page(180, 0)));
        assert!(guard.accept(&page(160, 0)));
    }
}
