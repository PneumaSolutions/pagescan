//! Distinguish a genuinely empty scanner list from a registered unavailable provider.
use std::io;

pub const PROVIDER_UNAVAILABLE_MESSAGE: &str = "Windows has a registered imaging device whose WIA provider is unavailable. No scan started. Try again; if this persists, restart the Windows Image Acquisition (WIA) service or reconnect the scanner. An empty WIA list does not mean the device is disconnected.";

pub fn check_empty_scanner_list(published_types: &[u32]) -> io::Result<()> {
    if published_types.contains(&u32::from(u16::MAX)) {
        return Err(io::Error::other(PROVIDER_UNAVAILABLE_MESSAGE));
    }
    Ok(())
}

#[cfg(any(windows, test))]
const INTERFACE_LIMIT: usize = 100;
#[cfg(any(windows, test))]
const INTERFACE_LIMIT_MESSAGE: &str =
    "Windows imaging-provider metadata exceeds the supported limit. Try again.";

#[cfg(any(windows, test))]
fn bounded_interface_paths(buffer: &[u16]) -> io::Result<Vec<&[u16]>> {
    let mut paths = Vec::new();
    for path in buffer.split_inclusive(|c| *c == 0).filter(|p| p.len() > 1) {
        if paths.len() == INTERFACE_LIMIT {
            return Err(io::Error::other(INTERFACE_LIMIT_MESSAGE));
        }
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(windows)]
pub fn check_registered_providers() -> io::Result<()> {
    use windows::{
        Win32::{
            Devices::{DeviceAndDriverInstallation::*, Properties::*},
            Foundation::DEVPROPKEY,
        },
        core::{GUID, PCWSTR},
    };
    // Scanner/imaging interface class and documented DEVPKEY_WIA_DeviceType (pid 2).
    let class = GUID::from_u128(0x6bdd1fc6_810f_11d0_bec7_08002be2092f);
    let key = DEVPROPKEY {
        fmtid: class,
        pid: 2,
    };
    let mut length = 0;
    let sized = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut length,
            &class,
            PCWSTR::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if sized != CR_SUCCESS || length > 32768 {
        return Err(io::Error::other(
            "Windows imaging-provider metadata could not be read. Try again.",
        ));
    }
    if length <= 1 {
        return Ok(());
    }
    let mut buffer = vec![0u16; length as usize];
    let listed = unsafe {
        CM_Get_Device_Interface_ListW(
            &class,
            PCWSTR::null(),
            &mut buffer,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if listed != CR_SUCCESS {
        return Err(io::Error::other(
            "Windows imaging-provider metadata changed or could not be read. Try again.",
        ));
    }
    let mut types = Vec::new();
    let paths = bounded_interface_paths(&buffer)?;
    for path in paths {
        let mut value = [0u8; 4];
        let mut size = 4u32;
        let mut kind = DEVPROPTYPE::default();
        let status = unsafe {
            CM_Get_Device_Interface_PropertyW(
                PCWSTR(path.as_ptr()),
                &key,
                &mut kind,
                Some(value.as_mut_ptr()),
                &mut size,
                0,
            )
        };
        if status == CR_NO_SUCH_VALUE {
            continue;
        }
        if status != CR_SUCCESS || kind != DEVPROP_TYPE_UINT32 || size != 4 {
            return Err(io::Error::other(
                "Windows imaging-provider state could not be verified. Try again.",
            ));
        }
        types.push(u32::from_le_bytes(value));
    }
    check_empty_scanner_list(&types)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn interface_buffer(count: usize) -> Vec<u16> {
        let mut buffer = Vec::new();
        for index in 0..count {
            buffer.extend(format!("synthetic-interface-{index}").encode_utf16());
            buffer.push(0);
        }
        buffer.push(0);
        buffer
    }

    #[test]
    fn exactly_one_hundred_interfaces_are_checked() {
        let buffer = interface_buffer(100);
        let paths = bounded_interface_paths(&buffer).unwrap();
        assert_eq!(paths.len(), 100);
        let mut types = vec![2; paths.len()];
        assert!(check_empty_scanner_list(&types).is_ok());
        types[99] = 65535;
        assert_eq!(
            check_empty_scanner_list(&types).unwrap_err().to_string(),
            PROVIDER_UNAVAILABLE_MESSAGE
        );
    }

    #[test]
    fn one_hundred_and_one_interfaces_fail_before_metadata_can_be_truncated() {
        let buffer = interface_buffer(101);
        let mut types = vec![2; 101];
        types[100] = 65535;
        // The same production preflight rejects the list before any property reads,
        // including when the unavailable provider would only be beyond the cap.
        let result = bounded_interface_paths(&buffer)
            .and_then(|paths| check_empty_scanner_list(&types[..paths.len()]));
        assert_eq!(result.unwrap_err().to_string(), INTERFACE_LIMIT_MESSAGE);
        assert!(
            bounded_interface_paths(&interface_buffer(0))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn empty_wia_with_registered_unavailable_provider_is_failure_not_absence() {
        let error = check_empty_scanner_list(&[65535]).unwrap_err();
        assert!(error.to_string().contains("provider is unavailable"));
        assert!(error.to_string().contains("No scan started"));
        assert!(error.to_string().contains("Try again"));
    }
    #[test]
    fn no_devices_or_only_known_non_scanner_types_remain_empty() {
        assert!(check_empty_scanner_list(&[]).is_ok());
        assert!(check_empty_scanner_list(&[2, 3]).is_ok());
    }
}
