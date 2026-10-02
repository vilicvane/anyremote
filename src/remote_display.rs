//! Opt-in control of our own remote IDD inside the disposable Windows VM.
//! Device discovery is bound to the caller's session. The driver independently
//! verifies the requestor's session and allows only the fixed lab account.
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
            CM_Get_Device_Interface_ListW, CR_BUFFER_SMALL, CR_SUCCESS,
        },
        Foundation::{CloseHandle, GENERIC_WRITE, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            IO::DeviceIoControl, RemoteDesktop::ProcessIdToSessionId,
            Threading::GetCurrentProcessId,
        },
    },
    core::{GUID, PCWSTR},
};

const CONTROL_INTERFACE: GUID = GUID::from_u128(0x6728b82e_105e_4fa7_b694_249dd48bf120);
const SET_SCALE_IOCTL: u32 = (0x22 << 16) | (2 << 14) | (0x801 << 2);
struct Device(HANDLE);
impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn scale_percent(dpi: u32) -> Result<u32> {
    ensure!((96..=480).contains(&dpi), "remote IDD supports 96..480 DPI");
    Ok((dpi * 100 + 48) / 96)
}

/// Success acknowledges the requested display configuration, not the eventual
/// APP DPI. Native geometry events and WGC frames confirm that separately.
pub fn request_dpi(dpi: u32) -> Result<u32> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "remote IDD control is restricted to the lab VM"
    );
    let scale = scale_percent(dpi)?;
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
    }
    ensure!(session != 0, "remote IDD control requires a user session");
    let instance: Vec<u16> =
        format!("SWD\\REMOTEDISPLAYENUM\\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_{session:04X}\0")
            .encode_utf16()
            .collect();
    // Retry only an actual PnP size race; no discovery polling or fixed delay.
    for _ in 0..3 {
        let mut length = 0;
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            result == CR_SUCCESS,
            "remote IDD interface size query failed: {}",
            result.0
        );
        ensure!(
            (2..=32768).contains(&length),
            "invalid remote IDD interface list size"
        );
        let mut paths = vec![0u16; length as usize];
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                &mut paths,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(
            result == CR_SUCCESS,
            "remote IDD interface query failed: {}",
            result.0
        );
        let entries: Vec<_> = paths.split(|v| *v == 0).filter(|v| !v.is_empty()).collect();
        ensure!(
            entries.len() == 1,
            "expected one remote IDD interface in session {session}, found {}",
            entries.len()
        );
        let path: Vec<_> = entries[0].iter().copied().chain(Some(0)).collect();
        let device = Device(
            unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            }
            .context("open session remote IDD")?,
        );
        let input = [1u32, scale]; // ScaleRequest: version, percentage; Windows LE ABI.
        let mut returned = 0;
        unsafe {
            DeviceIoControl(
                device.0,
                SET_SCALE_IOCTL,
                Some(input.as_ptr().cast()),
                std::mem::size_of_val(&input) as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .context("request remote IDD scale")?;
        return Ok(scale);
    }
    anyhow::bail!("remote IDD interface changed during discovery")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_dpi_maps_to_scale_without_double_scaling() {
        for (dpi, scale) in [
            (96, 100),
            (120, 125),
            (144, 150),
            (168, 175),
            (192, 200),
            (240, 250),
            (480, 500),
        ] {
            assert_eq!(scale_percent(dpi).unwrap(), scale);
        }
        for dpi in [0, 48, 95, 481, u32::MAX] {
            assert!(scale_percent(dpi).is_err());
        }
        assert_eq!(SET_SCALE_IOCTL, 0x22a004);
    }
}
