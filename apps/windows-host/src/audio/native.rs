use anyhow::{Result, ensure};
use anyremote_windows_control::TrackedWindow;
use std::{
    mem::size_of,
    os::windows::io::{FromRawHandle, OwnedHandle},
};
use windows::Win32::{
    Foundation::HANDLE,
    Security::{
        GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenSessionId, TokenStatistics,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::WindowsAndMessaging::GetWindowThreadProcessId,
};

pub(crate) fn process_id(target: &TrackedWindow) -> Result<u32> {
    // Audio follows this retained process, not a window geometry revision.
    // Validate its HWND lifetime on both sides of the native identity query.
    target.validate()?;
    let mut pid = 0;
    // SAFETY: read-only query of the validated HWND; destruction is rejected by
    // the following strong identity check and zero outputs are rejected below.
    let thread = unsafe { GetWindowThreadProcessId(target.hwnd(), Some(&mut pid)) };
    target.validate()?;
    ensure!(
        thread != 0 && pid != 0,
        "APP audio window process is unavailable"
    );
    Ok(crate::app_identity::hosted_uwp_pid(target.hwnd(), pid))
}

fn logon(process: HANDLE) -> Result<(u32, u32, i32)> {
    let mut token = HANDLE::default();
    // SAFETY: read-only token access to the retained process, closed below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    // SAFETY: successful OpenProcessToken transferred a new owned handle.
    let _token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let mut session = 0u32;
    let mut stats = TOKEN_STATISTICS::default();
    let mut returned = 0;
    // SAFETY: fixed token information classes have exactly these output types.
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut session as *mut u32).cast()),
            size_of::<u32>() as u32,
            &mut returned,
        )?;
        GetTokenInformation(
            token,
            TokenStatistics,
            Some((&mut stats as *mut TOKEN_STATISTICS).cast()),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut returned,
        )?;
    }
    Ok((
        session,
        stats.AuthenticationId.LowPart,
        stats.AuthenticationId.HighPart,
    ))
}

pub(crate) fn same_logon(process: HANDLE) -> Result<()> {
    // SAFETY: borrowed pseudo-handle to the current host, never closed.
    let current = unsafe { GetCurrentProcess() };
    ensure!(
        logon(process)? == logon(current)?,
        "APP audio belongs to another Windows logon"
    );
    Ok(())
}
