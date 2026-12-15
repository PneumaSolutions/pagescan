//! When a camera's picture is worth keeping. A document camera sends pictures from the moment it starts, but the first ones are black, or a still picture its driver shows while the camera gets ready, and then its exposure and focus take a few seconds to settle. Freedom Scientific's PEARL, through its bridge, took about five seconds from the start every time.
use image::GrayImage;

/// Darker than this, on average, is a picture from before the camera was ready.
pub(crate) const LIT: f64 = 15.0;
/// Pictures in a row that must look alike for the picture to count as settled.
const ALIKE: usize = 4;

/// What one picture looked like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Look {
    pub(crate) brightness: f64,
    /// How much neighboring pixels differ on average, which rises as the camera focuses on print.
    pub(crate) sharpness: f64,
}

impl Look {
    pub(crate) fn of(gray: &GrayImage) -> Self {
        let width = gray.width().max(1) as usize;
        let (mut sum, mut differences, mut pairs) = (0_u64, 0_u64, 0_u64);
        for row in gray.as_raw().chunks_exact(width) {
            sum += row.iter().map(|&value| u64::from(value)).sum::<u64>();
            for pair in row.windows(2) {
                differences += u64::from(pair[0].abs_diff(pair[1]));
            }
            pairs += row.len().saturating_sub(1) as u64;
        }
        Self {
            brightness: sum as f64 / (gray.len() as f64).max(1.0),
            sharpness: differences as f64 / (pairs as f64).max(1.0),
        }
    }

    fn like(self, other: Self) -> bool {
        let close = |a: f64, b: f64, share: f64| (a - b).abs() <= a.max(b) * share;
        close(self.brightness, other.brightness, 0.03)
            && close(self.sharpness, other.sharpness, 0.1)
    }
}

/// The pictures seen so far while waiting for one worth keeping.
#[derive(Default)]
pub(crate) struct Settle {
    /// The live, lit pictures since the last one that wasn't.
    looks: Vec<Look>,
    last_fingerprint: Option<u64>,
}

impl Settle {
    /// Takes the next picture, and says whether the picture has settled. `fingerprint` is a hash of the picture's bytes: a real camera's picture always changes a little from one moment to the next, so one that doesn't is the driver's stand-in picture, or a camera that stopped sending.
    pub(crate) fn add(&mut self, look: Look, fingerprint: u64) -> bool {
        let frozen = self.last_fingerprint == Some(fingerprint);
        self.last_fingerprint = Some(fingerprint);
        if frozen || look.brightness < LIT {
            self.looks.clear();
            return false;
        }
        self.looks.push(look);
        let Some([earlier @ .., last]) = self.looks.last_chunk::<ALIKE>() else {
            return false;
        };
        earlier.iter().all(|look| look.like(*last))
    }

    /// Whether the last picture was live and lit, though it may still have been changing.
    pub(crate) fn live(&self) -> bool {
        !self.looks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(brightness: f64, sharpness: f64) -> Look {
        Look {
            brightness,
            sharpness,
        }
    }

    /// Adds the looks, each with a fingerprint of its own, and gives what was said of the last.
    fn settles(looks: &[Look]) -> bool {
        let mut settle = Settle::default();
        let mut settled = false;
        for (fingerprint, look) in (0..).zip(looks) {
            settled = settle.add(*look, fingerprint);
        }
        settled
    }

    #[test]
    fn a_lit_picture_that_stopped_changing_has_settled() {
        let steady = [
            look(0.0, 0.0),
            look(150.0, 8.0),
            look(151.0, 8.1),
            look(150.0, 8.0),
            look(150.0, 8.2),
        ];
        assert!(settles(&steady));
    }

    #[test]
    fn black_brightening_or_focusing_has_not() {
        assert!(!settles(&[look(0.0, 0.0); 10]));
        let brightening = [90.0, 110.0, 130.0, 150.0].map(|b| look(b, 8.0));
        assert!(!settles(&brightening));
        let focusing = [2.0, 4.0, 6.0, 8.0].map(|s| look(150.0, s));
        assert!(!settles(&focusing));
        assert!(!settles(&[look(150.0, 8.0); 3]));
    }

    #[test]
    fn a_picture_that_never_changes_is_not_the_camera() {
        // The PEARL bridge's stand-in: white, with a crossed-out camera, the same in every frame.
        let mut settle = Settle::default();
        for _ in 0..10 {
            assert!(!settle.add(look(253.1, 0.13), 7));
        }
        assert!(!settle.live());
        // Then the camera starts, and its picture is counted from there.
        for fingerprint in 0..3 {
            assert!(!settle.add(look(55.0, 1.5), fingerprint));
        }
        assert!(settle.live());
        assert!(settle.add(look(55.0, 1.5), 3));
    }

    #[test]
    fn print_is_sharper_than_the_same_print_blurred() {
        let print = GrayImage::from_fn(64, 8, |x, _| {
            image::Luma([if x / 4 % 2 == 0 { 0 } else { 255 }])
        });
        let blurred = image::imageops::blur(&print, 3.0);
        let (sharp, soft) = (Look::of(&print), Look::of(&blurred));
        assert!(sharp.sharpness > soft.sharpness * 1.5);
        assert!((sharp.brightness - 127.5).abs() < 1.0);
    }
}
