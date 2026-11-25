//! One scan at a time on Windows and Linux. A second scan started while one
//! runs is refused at once, so [`crate::cancel`] and the callers' own stops
//! can only ever reach the scan they were meant for.
use crate::ScanError;
use std::sync::atomic::{AtomicBool, Ordering};

static BUSY: AtomicBool = AtomicBool::new(false);

/// Held for the length of a scan.
pub(crate) struct ScanSlot(&'static AtomicBool);

impl ScanSlot {
    pub(crate) fn claim() -> Result<Self, ScanError> {
        Self::claim_in(&BUSY)
    }

    fn claim_in(flag: &'static AtomicBool) -> Result<Self, ScanError> {
        if flag.swap(true, Ordering::AcqRel) {
            return Err(ScanError::new(
                "Another scan is already running. Wait for it to finish, or cancel it, before starting a new one.",
            ));
        }
        Ok(Self(flag))
    }
}

impl Drop for ScanSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_claim_is_refused_until_the_first_ends() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let first = ScanSlot::claim_in(&FLAG).expect("free");
        assert!(ScanSlot::claim_in(&FLAG).is_err());
        drop(first);
        assert!(ScanSlot::claim_in(&FLAG).is_ok());
    }
}
