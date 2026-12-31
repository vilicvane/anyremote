//! Native Windows Session 0 headless loopback RDP client for `ExclusiveVirtual`.
//!
//! Uses Windows native `Secur32.dll` `CREDSSP` SSPI (supporting local NTLM,
//! domain Kerberos, and Microsoft Account `CloudAP`) over `127.0.0.1` to take
//! over the target user's interactive session into a native `RDP-Tcp` session
//! without custom WRDS Session Providers, custom IDD drivers, or `TermService`
//! restarts.
//!
//! Graphics overhead is kept zero when idle and unthrottled when active via
//! immediate `[MS-RDPEGFX]` frame acknowledgements (`0 ms`), keeping
//! `RDPUDD`, `dwm.exe`, and hardware D3D11 WGC running at full 60 FPS during
//! active motion while sleeping on `INFINITE` (`0%` CPU) whenever the desktop
//! is static. Dynamic multi-monitor mixed-DPI layouts are driven live through
//! `MS-RDPEDISP` (`Microsoft::Windows::RDS::DisplayControl`).

pub(crate) mod audin;
pub(crate) mod audin_pipe;
mod client;
mod protocol;
mod rdpgfx;
mod sspi;

#[cfg(test)]
mod tests;

pub(crate) use audin_pipe::{AudioInputPipeClient, AudioInputPipeServer};
pub(crate) use client::{
    DisconnectReason, LoopbackRdpConfig, LoopbackRdpHandle, LoopbackRdpSession,
};
pub(crate) use protocol::DisplayMonitorSpec;
#[cfg(test)]
pub(crate) use sspi::ZeroizingSecret;
pub(crate) use sspi::unprotect_dpapi_password;

use anyhow::Result;
use windows::{
    Win32::System::{
        Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
            REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW,
            RegSetValueExW,
        },
        SystemInformation::{ComputerNameNetBIOS, GetComputerNameExW},
    },
    core::{PCWSTR, PWSTR},
};

/// Default RDP frame interval (15 ms = Microsoft's documented 60 Hz setting)
/// written under `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\DWMFRAMEINTERVAL`.
///
/// Setting `15` unlocks a clean `60.00 Hz` (`16.67 ms`) virtual display cadence
/// that divides evenly into 60 Hz and 120 Hz client panels (2:2:2) without the
/// 4 Hz beat judder produced by `17` (`58.00 Hz`, `17.24 ms`).
const TARGET_DWM_FRAME_INTERVAL_MS: u32 = 15;

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Query the local NetBIOS computer name for the CredSSP `TERMSRV/<host>` SPN.
pub(crate) fn local_computer_name() -> String {
    let mut len = 0u32;
    // SAFETY: probes required UTF-16 buffer length for local NetBIOS name.
    let _ = unsafe { GetComputerNameExW(ComputerNameNetBIOS, None, &mut len) };
    if len > 1 && len <= 256 {
        let mut buf = vec![0u16; len as usize];
        // SAFETY: buffer is sized to the reported UTF-16 character length.
        if unsafe {
            GetComputerNameExW(ComputerNameNetBIOS, Some(PWSTR(buf.as_mut_ptr())), &mut len)
        }
        .is_ok()
        {
            return String::from_utf16_lossy(&buf[..len as usize]);
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_owned())
}

/// Read the configured local `RDP-Tcp` listening port (defaults to `3389`).
pub(crate) fn read_rdp_listen_port() -> u16 {
    let subkey = wide_nul(r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp");
    let value_name = wide_nul("PortNumber");
    let mut key = HKEY::default();
    // SAFETY: read-only registry query of standard RDP-Tcp PortNumber DWORD.
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
        .is_err()
        {
            return 3389;
        }
        let mut data = [0u8; 4];
        let mut len = 4u32;
        let ok = RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(key);
        if ok && len == 4 {
            let port = u32::from_le_bytes(data);
            if (1..=65535).contains(&port) {
                return port as u16;
            }
        }
    }
    3389
}

/// Ensure `WinStations\DWMFRAMEINTERVAL` is configured to at most 15 ms (60 Hz)
/// so RDP virtual displays are not capped at the 32 Hz default or the legacy
/// 17 ms (58 Hz) value.
///
/// Takes effect on the next RDP connection without restarting `TermService`.
/// Preserves any existing user value that is already `<= 15`.
pub(crate) fn ensure_dwm_frame_interval() -> Result<()> {
    let subkey = wide_nul(r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations");
    let value_name = wide_nul("DWMFRAMEINTERVAL");
    let mut key = HKEY::default();
    // SAFETY: opens or creates the standard WinStations HKLM key to inspect/set DWMFRAMEINTERVAL.
    unsafe {
        let opened = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut key,
        );
        if opened.is_err() {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subkey.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
            .ok()?;
        }

        let mut data = [0u8; 4];
        let mut len = 4u32;
        let existing = RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
        .is_ok()
            && len == 4;

        let already_fast = existing && {
            let val = u32::from_le_bytes(data);
            (1..=TARGET_DWM_FRAME_INTERVAL_MS).contains(&val)
        };

        let result = if already_fast {
            Ok(())
        } else {
            RegSetValueExW(
                key,
                PCWSTR(value_name.as_ptr()),
                None,
                REG_DWORD,
                Some(&TARGET_DWM_FRAME_INTERVAL_MS.to_le_bytes()),
            )
            .ok()
        };
        let _ = RegCloseKey(key);
        result?;
    }
    Ok(())
}
