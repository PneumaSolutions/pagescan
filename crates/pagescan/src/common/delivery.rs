//! Where a scan's pages go. A plain [`crate::scan`] keeps them all for its
//! [`crate::ScanOutcome`]; [`crate::scan_with_pages`] streams them, handing
//! each page to the caller as soon as it is decoded and keeping nothing it has
//! handed over. On Linux a long feeder run then holds the page the caller has
//! and at most the next one, and on macOS one page at a time; on Windows the
//! driver's thread decodes pages ahead of the caller, but waits once two are
//! waiting (`MAXIMUM_WAITING_PAGES`). The memory cap
//! ([`crate::MAXIMUM_SCAN_BYTES`]) counts only pages still held.
use crate::{common::activity::Activity, decode};
use image::DynamicImage;

pub(crate) type OnPage<'a> = &'a mut dyn FnMut(usize, DynamicImage);

pub(crate) struct Pages<'a> {
    kept: Vec<DynamicImage>,
    count: usize,
    on_page: Option<OnPage<'a>>,
    /// Touched when a page arrives and again after the caller's callback
    /// returns, so the callback's time does not count toward the timeout.
    activity: Option<Activity>,
    // Windows checks the cap in its driver callback instead (`add_page`).
    #[cfg_attr(windows, allow(dead_code))]
    limit: u64,
}

impl<'a> Pages<'a> {
    pub(crate) fn new(on_page: Option<OnPage<'a>>) -> Self {
        Self {
            kept: vec![],
            count: 0,
            on_page,
            activity: None,
            limit: crate::MAXIMUM_SCAN_BYTES,
        }
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn with_activity(mut self, activity: Activity) -> Self {
        self.activity = Some(activity);
        self
    }

    fn touch(&self) {
        if let Some(activity) = &self.activity {
            activity.touch();
        }
    }

    #[cfg(test)]
    fn with_limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }

    /// Pages accepted so far, streamed or kept.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Pages handed to the caller rather than kept.
    pub(crate) fn delivered(&self) -> usize {
        self.count - self.kept.len()
    }

    /// Take a decoded, normalized page: stream it, or keep it if the held
    /// pages stay under the memory cap. `done` gets the page's number first,
    /// so [`crate::Progress::PageDone`] comes before the page itself.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn accept(
        &mut self,
        page: DynamicImage,
        done: impl FnOnce(usize),
    ) -> Result<(), String> {
        decode::check_total_within(&self.kept, &page, self.limit)?;
        self.count += 1;
        self.touch();
        done(self.count);
        match self.on_page.as_mut() {
            Some(on_page) => on_page(self.count, page),
            None => self.kept.push(page),
        }
        self.touch();
        Ok(())
    }

    /// Hand over pages another thread already accepted and counted (the
    /// Windows driver callback), numbered from `first`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn hand_over(&mut self, first: usize, pages: Vec<DynamicImage>) {
        for (offset, page) in pages.into_iter().enumerate() {
            self.count = self.count.max(first + offset);
            match self.on_page.as_mut() {
                Some(on_page) => on_page(first + offset, page),
                None => self.kept.push(page),
            }
            self.touch();
        }
    }

    #[cfg(windows)]
    pub(crate) fn is_streaming(&self) -> bool {
        self.on_page.is_some()
    }

    pub(crate) fn into_kept(self) -> Vec<DynamicImage> {
        self.kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(width: u32) -> DynamicImage {
        DynamicImage::new_luma8(width, 1)
    }

    #[test]
    fn a_plain_scan_keeps_every_page() {
        let mut pages = Pages::new(None);
        pages.accept(page(1), |_| {}).unwrap();
        pages.accept(page(2), |_| {}).unwrap();
        assert_eq!((pages.count(), pages.delivered()), (2, 0));
        assert_eq!(pages.into_kept().len(), 2);
    }

    #[test]
    fn a_streaming_scan_hands_pages_over_in_order_and_keeps_none() {
        let mut seen = vec![];
        let mut on_page = |n, page: DynamicImage| seen.push((n, page.width()));
        let mut pages = Pages::new(Some(&mut on_page));
        pages.accept(page(1), |_| {}).unwrap();
        pages.accept(page(2), |_| {}).unwrap();
        pages.hand_over(3, vec![page(3), page(4)]);
        assert_eq!((pages.count(), pages.delivered()), (4, 4));
        assert!(pages.into_kept().is_empty());
        assert_eq!(seen, vec![(1, 1), (2, 2), (3, 3), (4, 4)]);
    }

    #[test]
    fn streamed_pages_do_not_count_toward_the_memory_cap() {
        // A cap of 15 bytes and 10-byte pages: kept, the second is refused;
        // streamed, every page passes because nothing is held.
        let big = || DynamicImage::new_luma8(10, 1);
        let mut kept = Pages::new(None).with_limit(15);
        kept.accept(big(), |_| {}).unwrap();
        assert!(kept.accept(big(), |_| {}).is_err());
        let mut on_page = |_, _| {};
        let mut streamed = Pages::new(Some(&mut on_page)).with_limit(15);
        for _ in 0..5 {
            streamed.accept(big(), |_| {}).unwrap();
        }
        assert_eq!(streamed.count(), 5);
    }

    #[test]
    fn time_inside_the_callback_does_not_count_toward_the_timeout() {
        use std::time::{Duration, Instant};
        let clock = Activity::new(Duration::from_millis(300));
        let mut on_page = |_, _| std::thread::sleep(Duration::from_millis(400));
        let mut pages = Pages::new(Some(&mut on_page)).with_activity(clock.clone());
        pages.accept(page(1), |_| {}).unwrap();
        // The callback took longer than the whole timeout, yet the scan has
        // not timed out: the clock restarted when the callback returned.
        assert!(!clock.expired(Instant::now()));
        pages.hand_over(2, vec![page(2)]);
        assert!(!clock.expired(Instant::now()));
    }
}
