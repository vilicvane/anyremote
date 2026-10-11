//! Display scaling for the dedicated VM's active remote IDD session.
//!
//! The experiment updates display path zero, which carries Explorer's primary
//! taskbar. This changes the source's monitor DPI rather than scaling captured
//! pixels. Session creation and driver installation belong to the lab controller.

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
// Version 1: [version, display index, scale percent]. The driver preserves all
// other display paths under its configuration lock.
const SET_MONITOR_SCALE_IOCTL: u32 = (0x22 << 16) | (2 << 14) | (0x811 << 2);

struct Device(HANDLE);

impl Drop for Device {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn scale_percent(dpi: u32) -> Result<u32> {
    ensure!((96..=480).contains(&dpi), "remote IDD supports 96..480 DPI");
    Ok((dpi * 100 + 48) / 96)
}

/// Request DPI for the first display of this process's remote IDD session.
///
/// Returns the requested scale percentage. Success means that Windows accepted
/// the configuration; it does not mean that Explorer or the APP has applied it.
/// The caller must observe actual window DPI and a new capture generation before
/// accepting input against the new geometry. The OS may override the DPI hint.
///
/// This synchronous control operation is restricted to `ANYREMOTE-LAB` and a
/// nonzero user session. It never installs a driver, creates a session, changes
/// the console display settings, or falls back to another session's device.
pub fn request_dpi(dpi: u32) -> Result<u32> {
    let scale = scale_percent(dpi)?;
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "remote IDD control is restricted to the lab VM"
    );

    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
    ensure!(session != 0, "remote IDD control requires a user session");
    let instance: Vec<u16> =
        format!("SWD\\REMOTEDISPLAYENUM\\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_{session:04X}\0")
            .encode_utf16()
            .collect();
    let device = open_device(&instance, session)?;
    let request = [1_u32, 0, scale];
    let mut returned = 0;
    unsafe {
        DeviceIoControl(
            device.0,
            SET_MONITOR_SCALE_IOCTL,
            Some(request.as_ptr().cast()),
            size_of_val(&request) as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .context("request primary remote IDD scale")?;
    Ok(scale)
}

fn open_device(instance: &[u16], session: u32) -> Result<Device> {
    // Only retry a real PnP list-size race. There is no discovery polling timer.
    for _ in 0..3 {
        let mut length = 0;
        let status = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            status == CR_SUCCESS,
            "remote IDD interface size query failed: {}",
            status.0
        );
        ensure!(
            (2..=32768).contains(&length),
            "remote IDD is unavailable in session {session}; establish its remote session first"
        );

        let mut paths = vec![0_u16; length as usize];
        let status = unsafe {
            CM_Get_Device_Interface_ListW(
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                &mut paths,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if status == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(
            status == CR_SUCCESS,
            "remote IDD interface query failed: {}",
            status.0
        );
        let entries: Vec<_> = paths
            .split(|unit| *unit == 0)
            .filter(|p| !p.is_empty())
            .collect();
        ensure!(
            entries.len() == 1,
            "expected one remote IDD in session {session}, found {}",
            entries.len()
        );
        let path: Vec<_> = entries[0].iter().copied().chain(Some(0)).collect();
        return Ok(Device(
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
            .context("open this session's remote IDD")?,
        ));
    }
    anyhow::bail!("remote IDD interface changed during discovery")
}
