//! Platform-independent code: resolution checks, decoding, image output and PDF writing.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod activity;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) mod busy;
pub mod decode;
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod delivery;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod escl;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod feedguard;
pub(crate) mod handle;
#[cfg(any(windows, target_os = "linux", test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod listing;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod main_hop;
pub mod output;
pub mod pdf;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod rawvideo;
pub mod resolution;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod settle;
#[cfg(any(windows, target_os = "linux", test))]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) mod worker;

/// The message of a scan that ended because the caller cancelled it. Every
/// backend uses it, and [`crate::scan`] turns it into [`crate::ErrorKind::Cancelled`].
pub(crate) const CANCELLED_MESSAGE: &str = "The scan was cancelled.";
