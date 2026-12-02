//! Plug and Play facts about WIA devices, used to spot the same physical
//! scanner listed twice (eSCL class driver and vendor driver).
//!
//! A WIA device ID is either a device instance ID (`SWD\Escl\...` for the
//! eSCL driver) or the device's driver key (`{6BDD1FC6-...}\0001`, the
//! imaging class GUID and an instance number). Both are matched against the
//! present imaging-class devices to find the device's container ID, which
//! Windows gives every function of one physical device.
use windows::{
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, Properties::*},
        Foundation::DEVPROPKEY,
    },
    core::GUID,
};

/// The container of devices built into the computer itself; not useful for
/// telling peripherals apart.
const LOCAL_MACHINE: GUID = GUID::from_u128(0x00000000_0000_0000_ffff_ffffffffffff);

/// One present imaging-class device.
pub(crate) struct ImagingDevice {
    instance: String,
    driver: Option<String>,
    container: Option<String>,
    /// The eSCL root URL the eSCL class driver recorded for the scanner
    /// (`https://192.168.50.93:443/eSCL`), when it did.
    escl_root: Option<String>,
}

impl ImagingDevice {
    pub(crate) fn instance_id(&self) -> String {
        self.instance.clone()
    }
}

/// What a WIA device ID resolves to.
pub(crate) struct Facts {
    pub(crate) container: Option<String>,
    pub(crate) escl: bool,
    pub(crate) escl_root: Option<String>,
}

fn is_escl_instance(instance: &str) -> bool {
    instance
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("SWD\\Escl\\"))
}

/// Match a WIA device ID against the imaging devices.
pub(crate) fn facts(devices: &[ImagingDevice], wia_id: &str) -> Facts {
    let found = devices.iter().find(|d| {
        d.instance.eq_ignore_ascii_case(wia_id)
            || d.driver
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(wia_id))
    });
    Facts {
        container: found.and_then(|d| d.container.clone()),
        escl_root: found.and_then(|d| d.escl_root.clone()),
        escl: is_escl_instance(found.map_or(wia_id, |d| &d.instance)),
    }
}

/// Device list handle, destroyed on drop.
struct DeviceSet(HDEVINFO);
impl Drop for DeviceSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn wide_text(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// Present imaging-class devices (at most 256). Empty if they cannot be read.
pub(crate) fn imaging_devices() -> Vec<ImagingDevice> {
    let Ok(handle) = (unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_IMAGE),
            windows::core::PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        )
    }) else {
        return vec![];
    };
    let set = DeviceSet(handle);
    let mut result = Vec::new();
    for index in 0..256 {
        let mut data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
            break;
        }
        // Instance IDs are at most 200 characters (MAX_DEVICE_ID_LEN).
        let mut instance = [0u16; 260];
        if unsafe { SetupDiGetDeviceInstanceIdW(set.0, &data, Some(&mut instance), None) }.is_err()
        {
            continue;
        }
        let mut driver = [0u8; 520];
        let driver = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set.0,
                &data,
                SPDRP_DRIVER,
                None,
                Some(&mut driver),
                None,
            )
        }
        .ok()
        .map(|()| {
            let wide: Vec<u16> = driver
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            wide_text(&wide)
        });
        result.push(ImagingDevice {
            instance: wide_text(&instance),
            driver,
            container: container_id(&set, &data),
            escl_root: string_property(&set, &data, ESCL_ROOT),
        });
    }
    result
}

/// Where the eSCL class driver records a scanner's eSCL root URL (a property
/// of its own, not a documented DEVPKEY): fmtid 48C26F43-..., id 2.
const ESCL_ROOT: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x48C26F43_6BD1_4A86_AA1D_543FCFD4BD95),
    pid: 2,
};

/// A string-valued device property, if the device has it.
fn string_property(set: &DeviceSet, data: &SP_DEVINFO_DATA, key: DEVPROPKEY) -> Option<String> {
    let mut kind = DEVPROPTYPE::default();
    let mut buffer = [0u8; 1024];
    unsafe { SetupDiGetDevicePropertyW(set.0, data, &key, &mut kind, Some(&mut buffer), None, 0) }
        .ok()?;
    if kind != DEVPROP_TYPE_STRING {
        return None;
    }
    let wide: Vec<u16> = buffer
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let text = wide_text(&wide);
    (!text.is_empty()).then_some(text)
}

fn container_id(set: &DeviceSet, data: &SP_DEVINFO_DATA) -> Option<String> {
    let key: DEVPROPKEY = DEVPKEY_Device_ContainerId;
    let mut kind = DEVPROPTYPE::default();
    let mut buffer = [0u8; 16];
    unsafe { SetupDiGetDevicePropertyW(set.0, data, &key, &mut kind, Some(&mut buffer), None, 0) }
        .ok()?;
    if kind != DEVPROP_TYPE_GUID {
        return None;
    }
    let guid = guid_from_bytes(buffer);
    (guid != LOCAL_MACHINE && guid != GUID::zeroed()).then(|| format!("{guid:?}"))
}

/// A GUID from its memory layout (first three fields little-endian).
fn guid_from_bytes(b: [u8; 16]) -> GUID {
    GUID::from_values(
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_instance_id_or_driver_key() {
        let devices = vec![
            ImagingDevice {
                instance: "SWD\\ESCL\\3EBF34D4".into(),
                driver: Some("{6bdd1fc6-810f-11d0-bec7-08002be2092f}\\0000".into()),
                container: Some("box".into()),
                escl_root: None,
            },
            ImagingDevice {
                instance: "SWD\\DAFWSDPROVIDER\\URN:UUID:3EBF34D4/SCANSERVICE".into(),
                driver: Some("{6bdd1fc6-810f-11d0-bec7-08002be2092f}\\0001".into()),
                container: Some("box".into()),
                escl_root: None,
            },
        ];
        let escl = facts(&devices, "SWD\\Escl\\3ebf34d4");
        assert!(escl.escl);
        assert_eq!(escl.container.as_deref(), Some("box"));
        let vendor = facts(&devices, "{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0001");
        assert!(!vendor.escl);
        assert_eq!(vendor.container.as_deref(), Some("box"));
        // The eSCL device under its driver key is still eSCL.
        assert!(facts(&devices, "{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0000").escl);
        let unknown = facts(&devices, "{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0009");
        assert!(unknown.container.is_none() && !unknown.escl);
    }

    #[test]
    fn guid_bytes_are_read_in_memory_order() {
        let bytes = [
            0xd4, 0x34, 0xbf, 0x3e, 0x62, 0x70, 0xdc, 0x4f, 0x9f, 0x58, 0x9c, 0x98, 0x29, 0x5c,
            0xa9, 0x6e,
        ];
        assert_eq!(
            format!("{:?}", guid_from_bytes(bytes)),
            "3EBF34D4-7062-4FDC-9F58-9C98295CA96E"
        );
    }
}
