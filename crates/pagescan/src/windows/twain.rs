//! Windows TWAIN data sources, behind the `twain` Cargo feature (off by
//! default).
//!
//! **Untested.** This compiles and its pure parts have unit tests, but it has
//! never been run against a TWAIN driver or a scanner.
//!
//! Structures and constants follow `twain.h` from the TWAIN 2.4
//! specification (TWAIN Working Group), with the 2-byte packing it uses on
//! Windows. The application speaks the 1.9 protocol: it does not declare
//! `DF_APP2`, so the Data Source Manager (DSM) uses the classic Windows
//! message loop (`DAT_EVENT` / `MSG_PROCESSEVENT`) instead of callbacks, and
//! Windows global memory (`GlobalAlloc`) for capability containers and
//! native transfers, as for any 1.x application.
//!
//! Ported from QUILL Scan's Python implementation (MIT), which runs the same
//! sequence in a child process. What it learned, kept here:
//!
//! * Only the 64-bit `TWAINDSM.dll` from System32 is loaded, and nothing is
//!   bundled. Without it, TWAIN lists nothing and never errors.
//! * The default source and `MSG_USERSELECT` are never used: a source is
//!   opened only by an identity this code listed itself, and two sources with
//!   the same name are refused as ambiguous rather than guessed at.
//! * No driver window: `ShowUI` is false, and the source gets a hidden parent
//!   window for its message loop. A source that can only scan with its own
//!   window is refused.
//! * One source, one page, from the flatbed (the feeder is switched off), by
//!   native transfer.
//!
//! What differs from QUILL Scan: there each operation runs in a disposable
//! child process, so a driver that hangs or crashes takes only the child with
//! it. Here everything runs in-process, on a thread of its own per operation:
//! a hung driver is given up on as a WIA one is (see `common::worker`), but a
//! driver that crashes takes the host process with it.
//!
//! Every DSM call of one operation is made on that operation's thread, which
//! also owns the hidden window and pumps its messages, since TWAIN sources
//! expect the thread that opened them to be the one that calls them.
use crate::{
    ColorMode, Device, Driver, MAXIMUM_PAGE_BYTES, Progress, ScanError, ScanOptions, ScanOutcome,
    Source, SourceChoice, SourceKind,
    common::{
        CANCELLED_MESSAGE,
        activity::Activity,
        delivery::{OnPage, Pages},
        listing,
        worker::{Action, Link, Watchdog},
    },
    decode, output,
};
use image::DynamicImage;
use std::{
    ffi::c_void,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND},
        Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Memory::{GHND, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, MsgWaitForMultipleObjects,
            PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
        },
    },
    core::{s, w},
};

use super::debug;

/// Device IDs of TWAIN sources start with this, so [`crate::scan`] can tell
/// them from WIA device IDs.
pub(crate) const PREFIX: &str = "twain:";

/// Whether a device ID names a TWAIN source.
pub(crate) fn is_twain(device: &str) -> bool {
    device.starts_with(PREFIX)
}

/// How long listing waits for the DSM and every source's identity. The DSM
/// loads each installed source's driver to ask for its identity, so vendor
/// code runs during listing too.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long an operation waits for an earlier one that still holds the DSM.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// The most sources listed, as a bound on a misbehaving DSM.
const MAXIMUM_SOURCES: usize = 128;

const AMBIGUOUS: &str = "Two TWAIN drivers have this name, so neither can be chosen. Use the scanner's Windows (WIA) entry instead.";
const NO_WINDOWLESS: &str = "This TWAIN driver can only scan with its own window, which pagescan does not show. Use the scanner's Windows (WIA) entry instead.";
const FLATBED_ONLY: &str =
    "TWAIN scanning in pagescan uses the flatbed only, one side, one page at a time.";
const FAILED: &str =
    "The TWAIN driver could not scan. Check the scanner, or use its Windows (WIA) entry instead.";
const NO_DSM: &str = "The 64-bit TWAIN Data Source Manager (TWAINDSM.dll) is not installed, so TWAIN scanners cannot be used.";
const BUSY: &str = "A TWAIN driver from an earlier scan or search is still not responding. Restart the program to use TWAIN again.";

// twain.h, TWAIN 2.4. Data groups.
const DG_CONTROL: u32 = 0x0001;
const DG_IMAGE: u32 = 0x0002;
// Data argument types.
const DAT_CAPABILITY: u16 = 0x0001;
const DAT_EVENT: u16 = 0x0002;
const DAT_IDENTITY: u16 = 0x0003;
const DAT_PARENT: u16 = 0x0004;
const DAT_PENDINGXFERS: u16 = 0x0005;
const DAT_STATUS: u16 = 0x0008;
const DAT_USERINTERFACE: u16 = 0x0009;
const DAT_IMAGENATIVEXFER: u16 = 0x0104;
// Messages.
const MSG_GET: u16 = 0x0001;
const MSG_GETCURRENT: u16 = 0x0002;
const MSG_GETFIRST: u16 = 0x0004;
const MSG_GETNEXT: u16 = 0x0005;
const MSG_SET: u16 = 0x0006;
const MSG_RESET: u16 = 0x0007;
const MSG_XFERREADY: u16 = 0x0101;
const MSG_CLOSEDSREQ: u16 = 0x0102;
const MSG_CLOSEDSOK: u16 = 0x0103;
const MSG_OPENDSM: u16 = 0x0301;
const MSG_CLOSEDSM: u16 = 0x0302;
const MSG_OPENDS: u16 = 0x0401;
const MSG_CLOSEDS: u16 = 0x0402;
const MSG_DISABLEDS: u16 = 0x0501;
const MSG_ENABLEDS: u16 = 0x0502;
const MSG_PROCESSEVENT: u16 = 0x0601;
const MSG_ENDXFER: u16 = 0x0701;
// Return codes.
const TWRC_SUCCESS: u16 = 0;
const TWRC_FAILURE: u16 = 1;
const TWRC_CHECKSTATUS: u16 = 2;
const TWRC_CANCEL: u16 = 3;
const TWRC_DSEVENT: u16 = 4;
const TWRC_NOTDSEVENT: u16 = 5;
const TWRC_XFERDONE: u16 = 6;
const TWRC_ENDOFLIST: u16 = 7;
// Condition codes. TWCC_BADCAP is what 1.x sources answer for a capability
// they do not have; 2.x ones answer TWCC_CAPUNSUPPORTED.
const TWCC_BADCAP: u16 = 6;
const TWCC_CAPUNSUPPORTED: u16 = 13;
// Containers and item types.
const TWON_ONEVALUE: u16 = 5;
const TWON_DONTCARE16: u16 = 0xFFFF;
const TWTY_INT16: u16 = 0x0001;
const TWTY_UINT16: u16 = 0x0004;
const TWTY_BOOL: u16 = 0x0006;
const TWTY_FIX32: u16 = 0x0007;
// Capabilities.
const CAP_XFERCOUNT: u16 = 0x0001;
const ICAP_PIXELTYPE: u16 = 0x0101;
const ICAP_UNITS: u16 = 0x0102;
const ICAP_XFERMECH: u16 = 0x0103;
const CAP_FEEDERENABLED: u16 = 0x1002;
const CAP_INDICATORS: u16 = 0x100B;
const ICAP_XRESOLUTION: u16 = 0x1118;
const ICAP_YRESOLUTION: u16 = 0x1119;
// Values.
const TWPT_GRAY: u32 = 1;
const TWPT_RGB: u32 = 2;
const TWUN_INCHES: u32 = 0;
const TWSX_NATIVE: u32 = 0;
const TWLG_USA: u16 = 13;
const TWCY_USA: u16 = 1;

/// `TW_STR32`: 32 characters, a terminating zero and a pad byte.
type Str32 = [u8; 34];

/// `TW_VERSION`.
#[repr(C, packed(2))]
#[derive(Clone, Copy)]
struct Version {
    major: u16,
    minor: u16,
    language: u16,
    country: u16,
    info: Str32,
}

/// `TW_IDENTITY`. `Id` is a `TW_UINT32` on Windows (a `TW_MEMREF` only on
/// macOS).
#[repr(C, packed(2))]
#[derive(Clone, Copy)]
struct Identity {
    id: u32,
    version: Version,
    protocol_major: u16,
    protocol_minor: u16,
    supported_groups: u32,
    manufacturer: Str32,
    product_family: Str32,
    product_name: Str32,
}

impl Identity {
    fn empty() -> Self {
        Self {
            id: 0,
            version: Version {
                major: 0,
                minor: 0,
                language: 0,
                country: 0,
                info: [0; 34],
            },
            protocol_major: 0,
            protocol_minor: 0,
            supported_groups: 0,
            manufacturer: [0; 34],
            product_family: [0; 34],
            product_name: [0; 34],
        }
    }

    /// This library, as the application the DSM talks to.
    fn application() -> Self {
        let mut identity = Self::empty();
        identity.version = Version {
            major: env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap_or(0),
            minor: env!("CARGO_PKG_VERSION_MINOR").parse().unwrap_or(0),
            language: TWLG_USA,
            country: TWCY_USA,
            info: str32(concat!("pagescan ", env!("CARGO_PKG_VERSION"))),
        };
        identity.protocol_major = 1;
        identity.protocol_minor = 9;
        identity.supported_groups = DG_CONTROL | DG_IMAGE;
        identity.manufacturer = str32("Pneuma Solutions");
        identity.product_family = str32("pagescan");
        identity.product_name = str32("pagescan");
        identity
    }
}

/// `TW_CAPABILITY`.
#[repr(C, packed(2))]
struct Capability {
    cap: u16,
    con_type: u16,
    container: *mut c_void,
}

/// `TW_ONEVALUE`. `Item` holds the value in its low bytes; a `TW_FIX32`'s
/// whole part comes first, so a whole number is stored as itself.
#[repr(C, packed(2))]
#[derive(Clone, Copy)]
struct OneValue {
    item_type: u16,
    item: u32,
}

/// `TW_USERINTERFACE`.
#[repr(C, packed(2))]
struct UserInterface {
    show_ui: u16,
    modal_ui: u16,
    parent: *mut c_void,
}

/// `TW_EVENT`.
#[repr(C, packed(2))]
struct Event {
    event: *mut c_void,
    message: u16,
}

/// `TW_PENDINGXFERS`.
#[repr(C, packed(2))]
struct PendingXfers {
    count: u16,
    eoj: u32,
}

/// `TW_STATUS`.
#[repr(C, packed(2))]
struct Status {
    condition_code: u16,
    data: u16,
}

fn str32(text: &str) -> Str32 {
    let mut out = [0; 34];
    let bytes = text.as_bytes();
    let length = bytes.len().min(32);
    out[..length].copy_from_slice(&bytes[..length]);
    out
}

/// `DSM_Entry`. `PASCAL` in `twain.h`, which is `system` here.
type DsmEntry =
    unsafe extern "system" fn(*mut Identity, *mut Identity, u32, u16, u16, *mut c_void) -> u16;

/// The DSM's entry point, or `None` when no 64-bit DSM is installed. Loaded
/// once and never unloaded: a driver may leave threads behind that still run
/// its code, as SANE's backends did on Linux.
fn dsm() -> Option<DsmEntry> {
    static DSM: OnceLock<Option<DsmEntry>> = OnceLock::new();
    *DSM.get_or_init(|| {
        // SAFETY: loads TWAINDSM.dll from System32 only, so no other folder
        // can plant one; its DllMain runs, as for any TWAIN application.
        let module =
            unsafe { LoadLibraryExW(w!("TWAINDSM.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) };
        let module = match module {
            Ok(module) => module,
            Err(e) => {
                debug(&format!("TWAIN: no DSM ({e})"));
                return None;
            }
        };
        // SAFETY: the module stays loaded for the life of the process.
        let entry = unsafe { GetProcAddress(module, s!("DSM_Entry")) }?;
        // SAFETY: DSM_Entry has this signature in twain.h.
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, DsmEntry>(entry)
        })
    })
}

/// Held while an operation uses the DSM. Operations do not overlap: the DSM
/// and its sources are not known to be safe across threads. A thread given
/// up on keeps it, so later operations fail after [`BUSY_TIMEOUT`] instead of
/// waiting forever.
struct Busy;

static BUSY_FLAG: AtomicBool = AtomicBool::new(false);

impl Busy {
    fn claim() -> Result<Self, ScanError> {
        let until = Instant::now() + BUSY_TIMEOUT;
        loop {
            if BUSY_FLAG
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Self);
            }
            if Instant::now() >= until {
                return Err(ScanError::new(BUSY));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY_FLAG.store(false, Ordering::Release);
    }
}

/// A single-threaded COM apartment for the operation's thread, which pumps
/// messages: the setting most TWAIN sources were written for (a GUI app's
/// main thread). Best effort.
struct Apartment(bool);

impl Apartment {
    fn enter() -> Self {
        // SAFETY: paired with CoUninitialize on drop, on this thread.
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: CoInitializeEx succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// The hidden parent window a source gets in place of the app's window. It
/// is never shown.
struct Window(HWND);

impl Window {
    fn create() -> Result<Self, ScanError> {
        // SAFETY: a plain STATIC window, no parent, never shown.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("pagescan"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|e| ScanError::new(format!("Could not prepare for TWAIN: {e}")))?;
        Ok(Self(window))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: created on this thread, destroyed once.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// One DSM session on the current thread. `state` is the TWAIN state
/// reached (3: DSM open, 4: source open, 5: source enabled, 6: a transfer
/// is ready); dropping the session walks back down from there.
struct Session {
    entry: DsmEntry,
    /// Boxed: the DSM writes the application's ID into it, and it must be the
    /// same identity on every call.
    origin: Box<Identity>,
    source: Option<Box<Identity>>,
    window: Window,
    state: u8,
}

impl Session {
    fn open(entry: DsmEntry) -> Result<Self, ScanError> {
        let mut session = Self {
            entry,
            origin: Box::new(Identity::application()),
            source: None,
            window: Window::create()?,
            state: 2,
        };
        let mut parent = session.window.0.0;
        let rc = session.call(
            false,
            DG_CONTROL,
            DAT_PARENT,
            MSG_OPENDSM,
            (&raw mut parent).cast(),
        );
        if rc != TWRC_SUCCESS {
            debug(&format!("TWAIN: MSG_OPENDSM returned {rc}"));
            return Err(ScanError::new(FAILED));
        }
        session.state = 3;
        Ok(session)
    }

    /// One `DSM_Entry` call, to the DSM itself or to the open source.
    fn call(&mut self, to_source: bool, group: u32, dat: u16, msg: u16, data: *mut c_void) -> u16 {
        let destination = match (&mut self.source, to_source) {
            (Some(source), true) => &raw mut **source,
            _ => std::ptr::null_mut(),
        };
        // SAFETY: `data` points to the structure `dat` requires, and both
        // identities live in boxes for the whole session.
        unsafe { (self.entry)(&raw mut *self.origin, destination, group, dat, msg, data) }
    }

    /// The source's condition code after a failure, for the debug log.
    fn condition(&mut self, to_source: bool) -> u16 {
        let mut status = Status {
            condition_code: 0,
            data: 0,
        };
        self.call(
            to_source,
            DG_CONTROL,
            DAT_STATUS,
            MSG_GET,
            (&raw mut status).cast(),
        );
        status.condition_code
    }

    /// Every image source the DSM knows, in its order.
    fn sources(&mut self) -> Result<Vec<Identity>, ScanError> {
        let mut found = vec![];
        for index in 0..=MAXIMUM_SOURCES {
            let mut identity = Identity::empty();
            let msg = if index == 0 {
                MSG_GETFIRST
            } else {
                MSG_GETNEXT
            };
            let rc = self.call(
                false,
                DG_CONTROL,
                DAT_IDENTITY,
                msg,
                (&raw mut identity).cast(),
            );
            match rc {
                TWRC_ENDOFLIST => return Ok(found),
                TWRC_SUCCESS => {
                    if identity.supported_groups & DG_IMAGE != 0 {
                        found.push(identity);
                    }
                }
                _ => {
                    let condition = self.condition(false);
                    debug(&format!(
                        "TWAIN: listing sources returned {rc}, condition {condition}"
                    ));
                    // An empty list is an answer, not an error.
                    return if index == 0 {
                        Ok(found)
                    } else {
                        Err(ScanError::new(FAILED))
                    };
                }
            }
        }
        Ok(found)
    }

    fn open_source(&mut self, identity: Identity) -> Result<(), ScanError> {
        // The DSM writes the source's ID into this identity, which every
        // later call to the source then passes back.
        let pointer: *mut Identity = &raw mut **self.source.insert(Box::new(identity));
        let rc = self.call(false, DG_CONTROL, DAT_IDENTITY, MSG_OPENDS, pointer.cast());
        if rc != TWRC_SUCCESS {
            let condition = self.condition(false);
            debug(&format!(
                "TWAIN: MSG_OPENDS returned {rc}, condition {condition}"
            ));
            self.source = None;
            return Err(ScanError::new(FAILED));
        }
        self.state = 4;
        Ok(())
    }

    /// Set a capability to one value. Anything but plain success (including
    /// `TWRC_CHECKSTATUS`, a value the source changed) is a refusal.
    fn set(&mut self, cap: u16, item_type: u16, value: u32) -> Result<(), u16> {
        let one = OneValue {
            item_type,
            item: value,
        };
        // SAFETY: a movable block the size of TW_ONEVALUE, locked only while
        // it is written, and freed below whatever the source answers.
        let memory =
            unsafe { GlobalAlloc(GHND, size_of::<OneValue>()) }.map_err(|_| TWRC_FAILURE)?;
        let written = unsafe {
            let pointer = GlobalLock(memory).cast::<OneValue>();
            if pointer.is_null() {
                false
            } else {
                pointer.write_unaligned(one);
                let _ = GlobalUnlock(memory);
                true
            }
        };
        let rc = if written {
            let mut capability = Capability {
                cap,
                con_type: TWON_ONEVALUE,
                container: memory.0,
            };
            self.call(
                true,
                DG_CONTROL,
                DAT_CAPABILITY,
                MSG_SET,
                (&raw mut capability).cast(),
            )
        } else {
            TWRC_FAILURE
        };
        // SAFETY: allocated above; the source copies what it needs.
        let _ = unsafe { GlobalFree(Some(memory)) };
        if rc == TWRC_SUCCESS { Ok(()) } else { Err(rc) }
    }

    /// The current value of a capability held in a `TW_ONEVALUE`, or `None`
    /// when the source does not support it.
    fn current(&mut self, cap: u16) -> Result<Option<OneValue>, ScanError> {
        let mut capability = Capability {
            cap,
            con_type: TWON_DONTCARE16,
            container: std::ptr::null_mut(),
        };
        let rc = self.call(
            true,
            DG_CONTROL,
            DAT_CAPABILITY,
            MSG_GETCURRENT,
            (&raw mut capability).cast(),
        );
        if rc != TWRC_SUCCESS {
            let condition = self.condition(true);
            if rc == TWRC_FAILURE && matches!(condition, TWCC_CAPUNSUPPORTED | TWCC_BADCAP) {
                return Ok(None);
            }
            debug(&format!(
                "TWAIN: getting capability {cap:#06x} returned {rc}, condition {condition}"
            ));
            return Err(ScanError::new(FAILED));
        }
        let con_type = capability.con_type;
        let bytes = take_global(capability.container, 4096).map_err(ScanError::new)?;
        if con_type != TWON_ONEVALUE || bytes.len() < size_of::<OneValue>() {
            return Err(ScanError::new(FAILED));
        }
        // SAFETY: at least size_of::<OneValue>() bytes, read unaligned.
        Ok(Some(unsafe {
            bytes.as_ptr().cast::<OneValue>().read_unaligned()
        }))
    }

    fn feeder_enabled(&mut self) -> Result<bool, ScanError> {
        Ok(match self.current(CAP_FEEDERENABLED)? {
            None => false,
            Some(value) if value.item_type == TWTY_BOOL => value.item & 0xFFFF != 0,
            Some(_) => return Err(ScanError::new(FAILED)),
        })
    }

    /// Flatbed, one page, native transfer, the color mode and resolution
    /// asked for. Pixel type is best effort, as on WIA: every page is
    /// converted to the requested mode after transfer.
    fn configure(&mut self, options: &ScanOptions) -> Result<(), ScanError> {
        let refused =
            |what: &str| ScanError::new(format!("The scanner did not accept the {what} setting."));
        if self.feeder_enabled()? {
            self.set(CAP_FEEDERENABLED, TWTY_BOOL, 0)
                .map_err(|_| ScanError::new(FLATBED_ONLY))?;
        }
        self.set(CAP_XFERCOUNT, TWTY_INT16, 1)
            .map_err(|_| refused("page count"))?;
        self.set(ICAP_XFERMECH, TWTY_UINT16, TWSX_NATIVE)
            .map_err(|_| refused("transfer"))?;
        // No progress window from the driver either. Not every source has it.
        let _ = self.set(CAP_INDICATORS, TWTY_BOOL, 0);
        let pixel = match options.color {
            ColorMode::Gray => TWPT_GRAY,
            _ => TWPT_RGB,
        };
        let _ = self.set(ICAP_PIXELTYPE, TWTY_UINT16, pixel);
        self.set(ICAP_UNITS, TWTY_UINT16, TWUN_INCHES)
            .map_err(|_| refused("units"))?;
        let dpi = options.dpi;
        for axis in [ICAP_XRESOLUTION, ICAP_YRESOLUTION] {
            self.set(axis, TWTY_FIX32, dpi).map_err(|rc| {
                debug(&format!("TWAIN: resolution {axis:#06x} returned {rc}"));
                ScanError::new(format!("The scanner did not accept {dpi} DPI."))
            })?;
        }
        // Some sources turn the feeder back on as a side effect.
        if self.feeder_enabled()? {
            return Err(ScanError::new(FLATBED_ONLY));
        }
        Ok(())
    }

    /// Enable the source without its window (state 5).
    fn enable(&mut self) -> Result<(), ScanError> {
        let mut ui = UserInterface {
            show_ui: 0,
            modal_ui: 0,
            parent: self.window.0.0,
        };
        let rc = self.call(
            true,
            DG_CONTROL,
            DAT_USERINTERFACE,
            MSG_ENABLEDS,
            (&raw mut ui).cast(),
        );
        match rc {
            TWRC_SUCCESS => {
                self.state = 5;
                Ok(())
            }
            // The source is enabled but showing its own window.
            TWRC_CHECKSTATUS => {
                self.state = 5;
                Err(ScanError::new(NO_WINDOWLESS))
            }
            _ => {
                let condition = self.condition(true);
                debug(&format!(
                    "TWAIN: MSG_ENABLEDS returned {rc}, condition {condition}"
                ));
                Err(ScanError::new(FAILED))
            }
        }
    }

    /// Pump this thread's messages through the source until it says a
    /// transfer is ready (state 6), the scan is stopped, or it times out.
    fn wait_ready(&mut self, stop: &AtomicBool, activity: &Activity) -> Result<(), ScanError> {
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(ScanError::new(CANCELLED_MESSAGE));
            }
            if activity.expired(Instant::now()) {
                return Err(ScanError::new("The scan timed out."));
            }
            let mut message = MSG::default();
            // SAFETY: an ordinary message loop on the thread that owns the
            // window and the source.
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                let mut event = Event {
                    event: (&raw mut message).cast(),
                    message: 0,
                };
                let rc = self.call(
                    true,
                    DG_CONTROL,
                    DAT_EVENT,
                    MSG_PROCESSEVENT,
                    (&raw mut event).cast(),
                );
                match rc {
                    TWRC_NOTDSEVENT => unsafe {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    },
                    TWRC_DSEVENT => {}
                    _ => {
                        debug(&format!("TWAIN: MSG_PROCESSEVENT returned {rc}"));
                        return Err(ScanError::new(FAILED));
                    }
                }
                match event.message {
                    MSG_XFERREADY => {
                        self.state = 6;
                        return Ok(());
                    }
                    // The source asks to be closed: with no window of its
                    // own to cancel from, that is the driver giving up.
                    MSG_CLOSEDSREQ | MSG_CLOSEDSOK => {
                        debug("TWAIN: the source asked to be closed before scanning");
                        return Err(ScanError::new(FAILED));
                    }
                    _ => {}
                }
            }
            // SAFETY: waits for a message or 100 ms, whichever is first.
            unsafe { MsgWaitForMultipleObjects(None, false, 100, QS_ALLINPUT) };
        }
    }

    /// The native transfer of the ready page, then the end of the transfer
    /// (back to state 5). Blocks inside the driver while it scans.
    fn transfer(&mut self) -> Result<Vec<u8>, ScanError> {
        let mut handle: *mut c_void = std::ptr::null_mut();
        let rc = self.call(
            true,
            DG_IMAGE,
            DAT_IMAGENATIVEXFER,
            MSG_GET,
            (&raw mut handle).cast(),
        );
        if rc != TWRC_XFERDONE {
            if !handle.is_null() {
                // SAFETY: a block the source handed over; ours to free.
                let _ = unsafe { GlobalFree(Some(HGLOBAL(handle))) };
            }
            let condition = self.condition(true);
            debug(&format!(
                "TWAIN: native transfer returned {rc}, condition {condition}"
            ));
            return Err(ScanError::new(if rc == TWRC_CANCEL {
                CANCELLED_MESSAGE
            } else {
                FAILED
            }));
        }
        let dib = take_global(handle, MAXIMUM_PAGE_BYTES as usize).map_err(ScanError::new);
        let mut pending = PendingXfers { count: 0, eoj: 0 };
        let rc = self.call(
            true,
            DG_CONTROL,
            DAT_PENDINGXFERS,
            MSG_ENDXFER,
            (&raw mut pending).cast(),
        );
        if rc == TWRC_SUCCESS && pending.count == 0 {
            self.state = 5;
        } else {
            // One page was asked for: drop whatever else the source holds.
            debug(&format!(
                "TWAIN: MSG_ENDXFER returned {rc} with {} pending",
                { pending.count }
            ));
            self.reset_pending();
        }
        dib
    }

    fn reset_pending(&mut self) {
        let mut pending = PendingXfers { count: 0, eoj: 0 };
        self.call(
            true,
            DG_CONTROL,
            DAT_PENDINGXFERS,
            MSG_RESET,
            (&raw mut pending).cast(),
        );
        self.state = 5;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.state >= 6 {
            self.reset_pending();
        }
        if self.state >= 5 {
            let mut ui = UserInterface {
                show_ui: 0,
                modal_ui: 0,
                parent: self.window.0.0,
            };
            self.call(
                true,
                DG_CONTROL,
                DAT_USERINTERFACE,
                MSG_DISABLEDS,
                (&raw mut ui).cast(),
            );
        }
        if self.state >= 4
            && let Some(source) = &mut self.source
        {
            let identity: *mut Identity = &raw mut **source;
            self.call(
                false,
                DG_CONTROL,
                DAT_IDENTITY,
                MSG_CLOSEDS,
                identity.cast(),
            );
        }
        if self.state >= 3 {
            let mut parent = self.window.0.0;
            self.call(
                false,
                DG_CONTROL,
                DAT_PARENT,
                MSG_CLOSEDSM,
                (&raw mut parent).cast(),
            );
        }
    }
}

/// Copy and free a Windows global memory block a source handed over, of at
/// most `maximum` bytes.
fn take_global(memory: *mut c_void, maximum: usize) -> Result<Vec<u8>, String> {
    if memory.is_null() {
        return Err(FAILED.into());
    }
    let memory = HGLOBAL(memory);
    // SAFETY: a global block from the source, ours to free once read; locked
    // only while it is copied.
    let bytes = unsafe {
        let size = GlobalSize(memory);
        let pointer = GlobalLock(memory).cast::<u8>();
        let bytes = if size == 0 || size > maximum {
            Err("Scanned page exceeded the size limit.".to_string())
        } else if pointer.is_null() {
            Err(FAILED.to_string())
        } else {
            Ok(std::slice::from_raw_parts(pointer, size).to_vec())
        };
        if !pointer.is_null() {
            let _ = GlobalUnlock(memory);
        }
        bytes
    };
    // SAFETY: as above.
    let _ = unsafe { GlobalFree(Some(memory)) };
    bytes
}

/// A packed DIB (what a native transfer gives: a `BITMAPINFOHEADER` or a
/// later version, its color table, then the pixels) as a BMP file, by
/// putting the 14-byte file header in front.
pub(crate) fn dib_to_bmp(dib: &[u8]) -> Result<Vec<u8>, String> {
    let bad = || "The scanner returned an image that could not be read.".to_string();
    let u32_at = |at: usize| {
        dib.get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let header = u32_at(0).ok_or_else(bad)?;
    if header < 40 || header as usize > dib.len() {
        return Err(bad());
    }
    let bit_count = dib
        .get(14..16)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(bad)?;
    let compression = u32_at(16).ok_or_else(bad)?;
    let colors_used = u32_at(32).ok_or_else(bad)?;
    let colors = match colors_used {
        0 if bit_count <= 8 => 1u32 << bit_count,
        0 => 0,
        n if n <= 256 => n,
        _ => return Err(bad()),
    };
    // BI_BITFIELDS (3) and BI_ALPHABITFIELDS (6) put their masks after a
    // plain 40-byte header; later headers hold them inside.
    let masks = match (header, compression) {
        (40, 3) => 12,
        (40, 6) => 16,
        _ => 0,
    };
    let offset = 14 + header + masks + colors * 4;
    let size = u32::try_from(14 + dib.len()).map_err(|_| bad())?;
    if offset > size {
        return Err(bad());
    }
    let mut bmp = Vec::with_capacity(size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&size.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Ok(bmp)
}

/// A source's name from its `TW_STR32` (the ANSI code page), with runs of
/// white space made one space and control characters left out.
fn product_name(raw: &Str32) -> String {
    let length = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let mut wide = [0u16; 64];
    // SAFETY: both buffers are sized; at most 34 bytes become at most 34
    // UTF-16 units.
    let count = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
            &raw[..length],
            Some(&mut wide),
        )
    };
    let text = String::from_utf16_lossy(&wide[..usize::try_from(count).unwrap_or(0)]);
    clean_name(&text)
}

pub(crate) fn clean_name(text: &str) -> String {
    text.split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Devices for the listed source names: one flatbed each, with the ID
/// `twain:<name>`. Names listed more than once cannot be told apart when
/// opening a source, so such a name is listed once, with no sources and an
/// error saying why, rather than guessed at.
pub(crate) fn devices_for(names: Vec<String>) -> Vec<Device> {
    let mut devices: Vec<Device> = vec![];
    for name in names.into_iter().filter(|n| !n.is_empty()) {
        if let Some(twin) = devices
            .iter_mut()
            .find(|d| d.name.eq_ignore_ascii_case(&name))
        {
            twin.sources.clear();
            twin.error = Some(AMBIGUOUS.into());
            continue;
        }
        devices.push(Device {
            id: format!("{PREFIX}{name}"),
            name,
            sources: vec![Source::new("flatbed", SourceKind::Flatbed, false)],
            error: None,
            driver: Driver::Twain,
        });
    }
    devices
}

/// TWAIN sources, as devices. Empty when no 64-bit DSM is installed.
pub(crate) fn devices() -> Result<Vec<Device>, ScanError> {
    listing::call_with_timeout(LIST_TIMEOUT, list).unwrap_or_else(|| {
        Err(ScanError::new(
            "The TWAIN drivers did not answer in time. Try again.",
        ))
    })
}

/// On a listing thread of its own.
fn list() -> Result<Vec<Device>, ScanError> {
    let Some(entry) = dsm() else {
        return Ok(vec![]);
    };
    let _busy = Busy::claim()?;
    let _apartment = Apartment::enter();
    let mut session = Session::open(entry)?;
    let names = session
        .sources()?
        .iter()
        .map(|identity| product_name(&{ identity.product_name }))
        .collect();
    drop(session);
    let devices = devices_for(names);
    debug(&format!("TWAIN sources: {}", devices.len()));
    Ok(devices)
}

/// Refuse what TWAIN here cannot do, before any driver is loaded.
fn check_request(options: &ScanOptions) -> Result<(), ScanError> {
    let flatbed = match &options.source {
        SourceChoice::Auto | SourceChoice::Flatbed => true,
        SourceChoice::Id(id) => id.eq_ignore_ascii_case("flatbed"),
        _ => false,
    };
    if !flatbed || options.duplex {
        return Err(ScanError::new(FLATBED_ONLY));
    }
    Ok(())
}

/// On the scan's own TWAIN thread: the whole session, start to close.
fn acquire(
    options: &ScanOptions,
    stop: &AtomicBool,
    activity: &Activity,
) -> Result<DynamicImage, ScanError> {
    let entry =
        dsm().ok_or_else(|| ScanError::new(NO_DSM).with_kind(crate::ErrorKind::NotFound))?;
    let _busy = Busy::claim()?;
    let _apartment = Apartment::enter();
    let wanted = &options.device[PREFIX.len()..];
    let mut session = Session::open(entry)?;
    let sources = session.sources()?;
    let mut matching = sources
        .into_iter()
        .filter(|identity| product_name(&{ identity.product_name }).eq_ignore_ascii_case(wanted));
    let identity = match (matching.next(), matching.next()) {
        (Some(identity), None) => identity,
        (Some(_), Some(_)) => return Err(ScanError::new(AMBIGUOUS)),
        (None, _) => {
            return Err(ScanError::new(crate::NOT_FOUND).with_kind(crate::ErrorKind::NotFound));
        }
    };
    if stop.load(Ordering::Acquire) {
        return Err(ScanError::new(CANCELLED_MESSAGE));
    }
    session.open_source(identity)?;
    activity.touch();
    session.configure(options)?;
    session.enable()?;
    activity.touch();
    session.wait_ready(stop, activity)?;
    activity.touch();
    let dib = session.transfer()?;
    activity.touch();
    drop(session);
    let bmp = dib_to_bmp(&dib).map_err(ScanError::new)?;
    drop(dib);
    decode::page(&bmp, Some(image::ImageFormat::Bmp)).map_err(ScanError::new)
}

/// Scan one page from a TWAIN source. The session runs on a thread of its
/// own, which the caller gives up on as for WIA if the driver stops
/// responding.
pub(crate) fn scan(
    options: &ScanOptions,
    stop: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
    on_page: Option<OnPage<'_>>,
) -> ScanOutcome {
    let activity = Activity::new(options.timeout);
    let mut delivery = Pages::new(on_page).with_activity(activity.clone());
    super::adopt_scan(&stop);
    let failed = |error| ScanOutcome {
        error: Some(error),
        ..ScanOutcome::default()
    };
    if let Err(e) = check_request(options) {
        return failed(e);
    }
    debug("scanning through TWAIN");
    let link = Link::default();
    let guard = link.worker_guard();
    let (thread_options, thread_stop, thread_activity) =
        (options.clone(), stop.clone(), activity.clone());
    let worker = std::thread::Builder::new()
        .name("pagescan-twain".into())
        .spawn(move || {
            let _guard = guard;
            acquire(&thread_options, &thread_stop, &thread_activity)
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(e) => {
            return failed(ScanError::new(format!(
                "Could not start the scan thread: {e}"
            )));
        }
    };
    let mut watchdog = Watchdog::new(activity.clone());
    while !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(100));
        let cancelled = stop.load(Ordering::Acquire);
        if watchdog.check(Instant::now(), cancelled) == Action::Abandon {
            debug("the TWAIN driver did not stop; leaving its thread");
            stop.store(true, Ordering::Release);
            link.abandon();
            return failed(ScanError::new(watchdog.reason(cancelled)));
        }
    }
    let page = worker
        .join()
        .unwrap_or_else(|_| Err(ScanError::new("The scanner thread stopped unexpectedly.")));
    let error = match page {
        Ok(page) => {
            let page = output::normalize(page, options.color);
            delivery
                .accept(page, |number| progress(Progress::PageDone(number)))
                .err()
                .map(ScanError::new)
        }
        Err(e) => Some(e),
    };
    let delivered = delivery.delivered();
    ScanOutcome {
        pages: delivery.into_kept(),
        delivered,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_have_the_sizes_twain_h_gives_them_on_64_bit_windows() {
        assert_eq!(size_of::<Version>(), 42);
        assert_eq!(size_of::<Identity>(), 156);
        assert_eq!(size_of::<Capability>(), 12);
        assert_eq!(size_of::<OneValue>(), 6);
        assert_eq!(size_of::<UserInterface>(), 12);
        assert_eq!(size_of::<Event>(), 10);
        assert_eq!(size_of::<PendingXfers>(), 6);
        assert_eq!(size_of::<Status>(), 4);
        assert_eq!(std::mem::offset_of!(Identity, product_name), 122);
    }

    #[test]
    fn strings_are_cut_to_32_bytes_and_always_end_in_zero() {
        let text = str32(&"x".repeat(40));
        assert_eq!(&text[..32], "x".repeat(32).as_bytes());
        assert_eq!(text[32..], [0, 0]);
    }

    #[test]
    fn a_dib_becomes_the_bmp_it_came_from() {
        for page in [
            DynamicImage::new_luma8(3, 2),
            DynamicImage::new_rgb8(5, 4),
            DynamicImage::new_rgba8(2, 2),
        ] {
            let mut bmp = std::io::Cursor::new(Vec::new());
            page.write_to(&mut bmp, image::ImageFormat::Bmp).unwrap();
            let bmp = bmp.into_inner();
            // A native transfer is the file without its 14-byte header.
            assert_eq!(dib_to_bmp(&bmp[14..]).unwrap(), bmp);
        }
    }

    #[test]
    fn a_broken_dib_is_refused() {
        assert!(dib_to_bmp(&[]).is_err());
        assert!(dib_to_bmp(&[12, 0, 0, 0]).is_err(), "a core header");
        let mut header = vec![0u8; 40];
        header[0] = 40;
        header[14] = 8;
        // 256 colors are promised, but there is no color table.
        assert!(dib_to_bmp(&header).is_err());
        header[32..36].copy_from_slice(&1000u32.to_le_bytes());
        assert!(dib_to_bmp(&header).is_err(), "too many colors");
    }

    #[test]
    fn names_are_made_plain() {
        assert_eq!(
            clean_name("  EPSON\tPerfection \u{1b}V600 "),
            "EPSON Perfection V600"
        );
        assert_eq!(clean_name("\u{7}"), "");
    }

    #[test]
    fn each_source_is_a_flatbed_device_and_twins_are_refused() {
        let devices = devices_for(vec![
            "EPSON Perfection V600".into(),
            "Canon LiDE 400".into(),
            "canon lide 400".into(),
            String::new(),
        ]);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "twain:EPSON Perfection V600");
        assert_eq!(devices[0].driver, Driver::Twain);
        assert_eq!(devices[0].sources.len(), 1);
        assert_eq!(devices[0].sources[0].kind, SourceKind::Flatbed);
        assert!(devices[0].error.is_none());
        assert!(devices[1].sources.is_empty());
        assert_eq!(devices[1].error.as_deref(), Some(AMBIGUOUS));
        assert!(is_twain(&devices[0].id));
        assert!(!is_twain("{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0001"));
    }

    #[test]
    fn only_a_one_page_flatbed_scan_is_asked_of_twain() {
        let mut options = ScanOptions::new("twain:x");
        assert!(check_request(&options).is_ok());
        options.source = SourceChoice::Id("Flatbed".into());
        assert!(check_request(&options).is_ok());
        options.source = SourceChoice::Feeder;
        assert_eq!(check_request(&options).unwrap_err().message, FLATBED_ONLY);
        options.source = SourceChoice::Auto;
        options.duplex = true;
        assert!(check_request(&options).is_err());
    }
}
