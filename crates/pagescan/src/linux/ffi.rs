//! The SANE 1.0 C interface, loaded at run time with `libloading`.
//!
//! Nothing links against SANE at build time, so the same binary runs on a
//! system without it and reports [`ErrorKind::SaneMissing`] instead of
//! failing to start. The declarations follow `sane/sane.h` from
//! sane-backends 1.0 (the ABI every libsane.so.1 has kept since 1.0).
//!
//! Safety rules, kept by every caller in this module's parent:
//! * The library is loaded once and never unloaded ([`api`] keeps it in a
//!   static), and `sane_exit` is never called (see `Session` in the parent),
//!   because backends such as sane-airscan start threads, and the libraries
//!   backends use leave cleanup on threads, that would run after their code
//!   was unloaded and crash.
//! * Every SANE call except `sane_cancel` is made while holding
//!   [`super::OPERATION`], so calls are never concurrent. `sane_cancel` is
//!   documented by the SANE standard as safe to call asynchronously.
//! * Pointers returned by SANE (device lists, option descriptors, strings)
//!   are only read between the call that returned them and the next call
//!   that may invalidate them, are checked for null, and strings are copied
//!   out with a length limit.
#![allow(non_camel_case_types)]

use crate::{ErrorKind, ScanError};
use std::{
    ffi::{CStr, c_char, c_void},
    sync::OnceLock,
};

pub type SANE_Status = i32;
pub type SANE_Int = i32;
pub type SANE_Word = i32;
pub type SANE_Bool = i32;
pub type SANE_Handle = *mut c_void;

pub const STATUS_GOOD: SANE_Status = 0;
pub const STATUS_UNSUPPORTED: SANE_Status = 1;
pub const STATUS_CANCELLED: SANE_Status = 2;
pub const STATUS_DEVICE_BUSY: SANE_Status = 3;
pub const STATUS_INVAL: SANE_Status = 4;
pub const STATUS_EOF: SANE_Status = 5;
pub const STATUS_JAMMED: SANE_Status = 6;
pub const STATUS_NO_DOCS: SANE_Status = 7;
pub const STATUS_COVER_OPEN: SANE_Status = 8;
pub const STATUS_IO_ERROR: SANE_Status = 9;
pub const STATUS_NO_MEM: SANE_Status = 10;
pub const STATUS_ACCESS_DENIED: SANE_Status = 11;

pub const TYPE_INT: i32 = 1;
pub const TYPE_FIXED: i32 = 2;
pub const TYPE_STRING: i32 = 3;

pub const CONSTRAINT_RANGE: i32 = 1;
pub const CONSTRAINT_WORD_LIST: i32 = 2;
pub const CONSTRAINT_STRING_LIST: i32 = 3;

pub const ACTION_GET_VALUE: i32 = 0;
pub const ACTION_SET_VALUE: i32 = 1;

pub const CAP_SOFT_SELECT: SANE_Int = 1;
pub const CAP_INACTIVE: SANE_Int = 32;

pub const FRAME_GRAY: i32 = 0;
pub const FRAME_RGB: i32 = 1;

/// `SANE_FIX`/`SANE_UNFIX`: 16.16 fixed point.
pub const FIXED_SCALE: f64 = 65536.0;

#[repr(C)]
pub struct SANE_Device {
    pub name: *const c_char,
    pub vendor: *const c_char,
    pub model: *const c_char,
    pub kind: *const c_char,
}

#[repr(C)]
pub struct SANE_Range {
    pub min: SANE_Word,
    pub max: SANE_Word,
    pub quant: SANE_Word,
}

#[repr(C)]
pub union SANE_Constraint {
    pub string_list: *const *const c_char,
    pub word_list: *const SANE_Word,
    pub range: *const SANE_Range,
}

#[repr(C)]
pub struct SANE_Option_Descriptor {
    pub name: *const c_char,
    pub title: *const c_char,
    pub desc: *const c_char,
    pub kind: i32,
    pub unit: i32,
    pub size: SANE_Int,
    pub cap: SANE_Int,
    pub constraint_type: i32,
    pub constraint: SANE_Constraint,
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct SANE_Parameters {
    pub format: i32,
    pub last_frame: SANE_Bool,
    pub bytes_per_line: SANE_Int,
    pub pixels_per_line: SANE_Int,
    pub lines: SANE_Int,
    pub depth: SANE_Int,
}

type AuthCallback = Option<unsafe extern "C" fn(*const c_char, *mut c_char, *mut c_char)>;

/// Function pointers into the loaded library. Copied out of the
/// `libloading::Symbol`s, which is sound because the library is never
/// unloaded.
pub struct Api {
    _library: libloading::Library,
    pub init: unsafe extern "C" fn(*mut SANE_Int, AuthCallback) -> SANE_Status,
    pub get_devices: unsafe extern "C" fn(*mut *const *const SANE_Device, SANE_Bool) -> SANE_Status,
    pub open: unsafe extern "C" fn(*const c_char, *mut SANE_Handle) -> SANE_Status,
    pub close: unsafe extern "C" fn(SANE_Handle),
    pub get_option_descriptor:
        unsafe extern "C" fn(SANE_Handle, SANE_Int) -> *const SANE_Option_Descriptor,
    pub control_option:
        unsafe extern "C" fn(SANE_Handle, SANE_Int, i32, *mut c_void, *mut SANE_Int) -> SANE_Status,
    pub get_parameters: unsafe extern "C" fn(SANE_Handle, *mut SANE_Parameters) -> SANE_Status,
    pub start: unsafe extern "C" fn(SANE_Handle) -> SANE_Status,
    pub read: unsafe extern "C" fn(SANE_Handle, *mut u8, SANE_Int, *mut SANE_Int) -> SANE_Status,
    pub cancel: unsafe extern "C" fn(SANE_Handle),
}

// SAFETY: `Api` holds only function pointers and the library handle, which
// may be used from any thread; the callers serialize the calls themselves.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// Library names tried in order: the versioned name every distribution
/// ships, then the development symlink.
pub const LIBRARY_NAMES: [&str; 2] = ["libsane.so.1", "libsane.so"];

pub const MISSING: &str = "Scanning needs SANE, which is not installed. Install the \"libsane1\" or \"sane-backends\" package (and \"sane-airscan\" for network scanners) from your package manager.";

/// The loaded SANE library, loading it on first use.
pub fn api() -> Result<&'static Api, ScanError> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| load(&LIBRARY_NAMES))
        .as_ref()
        .map_err(|detail| missing(detail))
}

pub fn missing(detail: &str) -> ScanError {
    crate::debug(&format!("SANE could not be loaded: {detail}"));
    ScanError::new(MISSING).with_kind(ErrorKind::SaneMissing)
}

/// Load the first library in `names` that has every SANE entry point.
pub fn load(names: &[&str]) -> Result<Api, String> {
    let mut last = String::from("no library names to try");
    for name in names {
        // SAFETY: loading a shared library runs its initializers. Only the
        // system's own libsane, found by its standard name through the
        // dynamic linker's search path, is loaded; no path comes from the
        // scanner, the user or the environment beyond what the dynamic
        // linker itself honors.
        let library = match unsafe { libloading::Library::new(*name) } {
            Ok(library) => library,
            Err(e) => {
                last = format!("{name}: {e}");
                continue;
            }
        };
        match unsafe { symbols(library) } {
            Ok(api) => return Ok(api),
            Err(e) => last = format!("{name}: {e}"),
        }
    }
    Err(last)
}

/// # Safety
/// `library` must be a SANE 1.x library, so that each symbol has the type
/// declared for it in [`Api`].
unsafe fn symbols(library: libloading::Library) -> Result<Api, libloading::Error> {
    macro_rules! symbol {
        ($name:literal) => {
            *unsafe { library.get(concat!($name, "\0").as_bytes())? }
        };
    }
    Ok(Api {
        init: symbol!("sane_init"),
        get_devices: symbol!("sane_get_devices"),
        open: symbol!("sane_open"),
        close: symbol!("sane_close"),
        get_option_descriptor: symbol!("sane_get_option_descriptor"),
        control_option: symbol!("sane_control_option"),
        get_parameters: symbol!("sane_get_parameters"),
        start: symbol!("sane_start"),
        read: symbol!("sane_read"),
        cancel: symbol!("sane_cancel"),
        _library: library,
    })
}

/// Longest string accepted from a backend (names, option values).
const MAXIMUM_STRING: usize = 4096;

/// Copy a C string from SANE. Null gives an empty string; an unterminated
/// or overlong string is cut at [`MAXIMUM_STRING`] bytes.
///
/// # Safety
/// `pointer` must be null or point to memory readable up to its NUL
/// terminator or [`MAXIMUM_STRING`] bytes, whichever comes first.
pub unsafe fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: per this function's contract, every byte up to the NUL (or the
    // limit) is readable.
    while length < MAXIMUM_STRING && unsafe { *pointer.add(length) } != 0 {
        length += 1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), length) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Copy a NUL-terminated list of C strings (at most `limit` entries).
///
/// # Safety
/// `list` must be null or a NULL-terminated array of valid C strings.
pub unsafe fn text_list(list: *const *const c_char, limit: usize) -> Vec<String> {
    let mut out = vec![];
    if list.is_null() {
        return out;
    }
    for index in 0..limit {
        let item = unsafe { *list.add(index) };
        if item.is_null() {
            break;
        }
        out.push(unsafe { text(item) });
    }
    out
}

/// Copy a SANE word list (first word is the count, at most `limit`).
///
/// # Safety
/// `list` must be null or a valid SANE word list.
pub unsafe fn word_list(list: *const SANE_Word, limit: usize) -> Vec<SANE_Word> {
    if list.is_null() {
        return vec![];
    }
    let count = usize::try_from(unsafe { *list }).unwrap_or(0).min(limit);
    (1..=count).map(|i| unsafe { *list.add(i) }).collect()
}

/// A device's own name for a status, as a readable sentence.
pub fn explain(status: SANE_Status) -> String {
    match status {
        STATUS_UNSUPPORTED => "The scanner does not support this operation.",
        STATUS_CANCELLED => crate::common::CANCELLED_MESSAGE,
        STATUS_DEVICE_BUSY => "The scanner is busy. Wait a few seconds and try again.",
        STATUS_INVAL => "The scanner did not accept the scan settings.",
        STATUS_JAMMED => "The scanner reported a paper jam.",
        STATUS_NO_DOCS => "The document feeder is empty.",
        STATUS_COVER_OPEN => "The scanner's cover is open.",
        STATUS_IO_ERROR => "The scanner could not be reached. Check that it is on and connected.",
        STATUS_NO_MEM => "The scanner driver ran out of memory.",
        STATUS_ACCESS_DENIED => "Access to the scanner was denied.",
        other => return format!("The scanner reported an error (SANE status {other})."),
    }
    .into()
}

/// Whether a C string pointer names `wanted` (for option lookups).
///
/// # Safety
/// As for [`text`].
pub unsafe fn is_named(pointer: *const c_char, wanted: &str) -> bool {
    !pointer.is_null() && unsafe { CStr::from_ptr(pointer) }.to_bytes() == wanted.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_is_reported_as_sane_missing() {
        let error = load(&["libpagescan-does-not-exist.so.9"]).err().unwrap();
        assert!(error.contains("libpagescan-does-not-exist"));
        let error = missing(&error);
        assert_eq!(error.kind, ErrorKind::SaneMissing);
        assert_eq!(error.kind.code(), Some("sane_missing"));
        assert!(error.message.contains("SANE"));
    }

    #[test]
    fn a_library_without_sane_symbols_is_not_accepted() {
        // libc loads fine but has no sane_init.
        let error = load(&["libc.so.6"]).err().unwrap();
        assert!(error.contains("libc.so.6"), "{error}");
    }

    #[test]
    fn strings_from_a_backend_are_bounded_and_lossy() {
        let bytes = b"Flat\xffbed\0";
        assert_eq!(unsafe { text(bytes.as_ptr().cast()) }, "Flat\u{fffd}bed");
        assert_eq!(unsafe { text(std::ptr::null()) }, "");
        let long = vec![b'a'; MAXIMUM_STRING + 10];
        // Not NUL-terminated within the limit: cut at the limit.
        assert_eq!(unsafe { text(long.as_ptr().cast()) }.len(), MAXIMUM_STRING);
    }

    #[test]
    fn lists_stop_at_null_and_at_the_limit() {
        let a = c"Flatbed";
        let b = c"ADF";
        let list = [a.as_ptr(), b.as_ptr(), std::ptr::null()];
        assert_eq!(unsafe { text_list(list.as_ptr(), 10) }, ["Flatbed", "ADF"]);
        assert_eq!(unsafe { text_list(list.as_ptr(), 1) }, ["Flatbed"]);
        let words = [3, 75, 150, 300];
        assert_eq!(unsafe { word_list(words.as_ptr(), 10) }, [75, 150, 300]);
        assert_eq!(unsafe { word_list(words.as_ptr(), 2) }, [75, 150]);
        let negative = [-5, 1];
        assert!(unsafe { word_list(negative.as_ptr(), 10) }.is_empty());
    }
}
