//! Hands each scanned page to a [`crate::scan_with_pages`] callback once, in order.
use image::DynamicImage;

pub(crate) struct Delivery<F> {
    delivered: usize,
    on_page: F,
}

impl<F: FnMut(usize, &DynamicImage)> Delivery<F> {
    pub(crate) fn new(on_page: F) -> Self {
        Self {
            delivered: 0,
            on_page,
        }
    }

    /// Number of pages handed over so far.
    pub(crate) fn delivered(&self) -> usize {
        self.delivered
    }

    /// Hand over every page of `pages` (all of the scan's pages so far, in
    /// order) that has not been handed over yet.
    pub(crate) fn catch_up(&mut self, pages: &[DynamicImage]) {
        while let Some(page) = pages.get(self.delivered) {
            self.delivered += 1;
            (self.on_page)(self.delivered, page);
        }
    }

    /// Hand over pages that start at 1-based position `first`. Pages already
    /// handed over are skipped; a gap (a page that was never seen) stops the
    /// delivery so positions are never skipped.
    pub(crate) fn deliver_from(&mut self, first: usize, pages: &[DynamicImage]) {
        for (offset, page) in pages.iter().enumerate() {
            let number = first + offset;
            if number <= self.delivered {
                continue;
            }
            if number != self.delivered + 1 {
                return;
            }
            self.delivered = number;
            (self.on_page)(number, page);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(count: u32) -> Vec<DynamicImage> {
        (1..=count).map(|w| DynamicImage::new_luma8(w, 1)).collect()
    }

    #[test]
    fn each_page_is_delivered_once_in_order() {
        let mut seen = vec![];
        let mut delivery = Delivery::new(|n, page: &DynamicImage| seen.push((n, page.width())));
        let all = pages(3);
        delivery.catch_up(&all[..1]);
        delivery.catch_up(&all[..1]);
        delivery.catch_up(&all);
        assert_eq!(delivery.delivered(), 3);
        assert_eq!(seen, vec![(1, 1), (2, 2), (3, 3)]);
    }

    #[test]
    fn deliver_from_skips_repeats_and_never_skips_a_position() {
        let mut seen = vec![];
        let mut delivery = Delivery::new(|n, _: &DynamicImage| seen.push(n));
        let all = pages(4);
        delivery.deliver_from(1, &all[..2]);
        delivery.deliver_from(2, &all[1..3]);
        delivery.deliver_from(4, &all[3..]);
        // A gap: position 6 when 5 was never seen is held back.
        delivery.deliver_from(6, &all[..1]);
        assert_eq!(delivery.delivered(), 4);
        assert_eq!(seen, vec![1, 2, 3, 4]);
    }
}
