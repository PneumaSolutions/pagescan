//! Platform-independent code: resolution checks, decoding, image output and PDF writing.
pub mod decode;
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod delivery;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod listing;
pub mod output;
pub mod pdf;
pub mod resolution;
#[cfg(any(windows, target_os = "linux", test))]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) mod worker;
