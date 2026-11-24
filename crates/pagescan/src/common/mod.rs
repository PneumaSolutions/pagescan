//! Platform-independent code: resolution checks, decoding, image output and PDF writing.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod activity;
pub mod decode;
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod delivery;
#[cfg(any(windows, target_os = "linux", test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod listing;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod main_hop;
pub mod output;
pub mod pdf;
pub mod resolution;
#[cfg(any(windows, target_os = "linux", test))]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) mod worker;
