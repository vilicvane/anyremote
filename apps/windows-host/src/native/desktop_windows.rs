//! Ordinary roots admitted by the host's explicit whole-desktop grant.
//! This filter adds no process-family or input authority. It consumes existing
//! strong tracker identities and never adopts a raw HWND supplied by a client.
use super::ProcessLease;
use anyhow::{Result, ensure};
use anyremote_windows_control::{DesktopSnapshot, DiscoveredWindow, Error, WindowTracker};
use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    os::windows::io::{FromRawHandle, OwnedHandle},
};
use windows::Win32::{
    Foundation::{GetLastError, HANDLE, HWND, SetLastError, WIN32_ERROR},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    Security::{
        GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER, TokenIntegrityLevel,
        TokenSessionId, TokenStatistics, TokenUser,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::WindowsAndMessaging::*,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Login {
    user: Vec<u8>,
    integrity: u32,
    session: u32,
    low: u32,
    high: i32,
}

impl Login {
    fn permits(&self, target: &Self) -> bool {
        self.user == target.user
            && self.session == target.session
            && self.low == target.low
            && self.high == target.high
            && target.integrity <= self.integrity
            // SECURITY_MANDATORY_HIGH_RID: automatic directory discovery does
            // not add High access, including when the host itself is elevated.
            && target.integrity < 0x3000
    }
}

fn login(process: HANDLE) -> Result<Login> {
    let mut token = HANDLE::default();
    // SAFETY: query-only primary token on a retained process; transferred below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    // SAFETY: successful OpenProcessToken transfers one handle, closed by RAII.
    let _owned = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let mut session = 0u32;
    let mut stats = TOKEN_STATISTICS::default();
    let mut returned = 0;
    // TOKEN_USER contains a pointer into the returned variable-length buffer.
    // The allocation is pointer-aligned and much larger than a maximum-size SID.
    let mut user = [0usize; 128];
    // SAFETY: fixed token classes and exactly sized initialized output buffers.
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
        GetTokenInformation(
            token,
            TokenUser,
            Some(user.as_mut_ptr().cast()),
            size_of_val(&user) as u32,
            &mut returned,
        )?;
    }
    ensure!(
        returned as usize >= size_of::<TOKEN_USER>(),
        "short token user"
    );
    // SAFETY: successful TokenUser query initializes TOKEN_USER and its SID
    // inside this still-live aligned buffer. Copy only the validated SID bytes.
    let user_sid = unsafe {
        let sid = (*(user.as_ptr().cast::<TOKEN_USER>())).User.Sid;
        ensure!(IsValidSid(sid).as_bool(), "invalid token user SID");
        std::slice::from_raw_parts(sid.0.cast::<u8>(), GetLengthSid(sid) as usize).to_vec()
    };
    // SAFETY: reuse the aligned buffer for the mandatory label and its SID;
    // no pointers into the prior TokenUser output survive the owned byte copy.
    let integrity = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(user.as_mut_ptr().cast()),
            size_of_val(&user) as u32,
            &mut returned,
        )?;
        ensure!(
            returned as usize >= size_of::<TOKEN_MANDATORY_LABEL>(),
            "short integrity label"
        );
        let sid = (*(user.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())).Label.Sid;
        ensure!(IsValidSid(sid).as_bool(), "invalid integrity SID");
        let count = *GetSidSubAuthorityCount(sid);
        ensure!(count != 0, "missing integrity RID");
        *GetSidSubAuthority(sid, u32::from(count - 1))
    };
    Ok(Login {
        user: user_sid,
        integrity,
        session,
        low: stats.AuthenticationId.LowPart,
        high: stats.AuthenticationId.HighPart,
    })
}

fn ordinary(window: &DiscoveredWindow, shell_pid: u32, shell: HWND, desktop: HWND) -> bool {
    let snapshot = &window.snapshot;
    snapshot.visible
        && snapshot.owner.is_none()
        && window.root == snapshot.hwnd
        && window.root_owner == snapshot.hwnd
        && window.style.0 & WS_CHILD.0 == 0
        && window.extended_style.0 & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0
        && snapshot.hwnd != shell
        && snapshot.hwnd != desktop
        && window.class_name != "#32768"
        && !(shell_pid != 0
            && snapshot.pid == shell_pid
            && matches!(
                window.class_name.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "EdgeUiInputTopWndClass"
            ))
}

fn style(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> Result<u32> {
    // SAFETY: read-only native metadata; zero is valid unless last-error is set.
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let value = GetWindowLongPtrW(hwnd, index);
        if value == 0 && GetLastError().0 != 0 {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(value as u32)
    }
}

fn unchanged(window: &DiscoveredWindow) -> Result<bool> {
    let target = &window.target;
    target.validate()?;
    let current_style = style(target.hwnd(), GWL_STYLE)?;
    let current_extended = style(target.hwnd(), GWL_EXSTYLE)?;
    let mut cloaked = 0u32;
    // SAFETY: bounded read-only DWM metadata; failure never means uncloaked.
    unsafe {
        DwmGetWindowAttribute(
            target.hwnd(),
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )?;
    }
    let after = target.snapshot()?;
    if after.id != window.snapshot.id
        || after.input_revision != window.snapshot.input_revision
        || after.owner != window.snapshot.owner
        || after.visible != window.snapshot.visible
        || current_style != window.style.0
        || current_extended != window.extended_style.0
    {
        return Err(Error::StateChanged.into());
    }
    Ok(cloaked == 0)
}

/// Return eligible IDs from this exact tracker observation. Minimized ordinary
/// roots remain eligible; this is catalog admission, never an input/capture grant.
/// Other desktop/logon and inaccessible windows are omitted. A concurrently
/// changing candidate is omitted until a later native observation; only a failed
/// tracker invalidates the whole batch. `tracker` must be this actor's tracker.
pub(crate) fn roots(tracker: &WindowTracker, desktop: &DesktopSnapshot) -> Result<HashSet<u64>> {
    // SAFETY: borrowed current process pseudo-handle, never closed here.
    let ours = login(unsafe { GetCurrentProcess() })?;
    roots_for_login(tracker, desktop, &ours)
}

fn roots_for_login(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    ours: &Login,
) -> Result<HashSet<u64>> {
    // SAFETY: read-only optional shell and desktop handles, never closed here.
    let (shell, desktop_hwnd) = unsafe { (GetShellWindow(), GetDesktopWindow()) };
    let mut shell_pid = 0;
    // SAFETY: read-only optional shell identity; absent shell retains PID 0.
    unsafe { GetWindowThreadProcessId(shell, Some(&mut shell_pid)) };
    let mut processes: HashMap<u32, Option<ProcessLease>> = HashMap::new();
    let mut result = HashSet::new();
    for window in &desktop.windows {
        if !ordinary(window, shell_pid, shell, desktop_hwnd) {
            continue;
        }
        // Ordinary observations hit this tracker's existing lifetime registry:
        // no second desktop enumeration. A foreign tracker/desktop can never
        // transfer its ID into this actor's authority.
        match tracker.track(window.target.hwnd()) {
            Ok(tracked) if tracked.id() == window.target.id() => {}
            Ok(_) => continue,
            Err(error @ (Error::Closed | Error::ObservationLost)) => return Err(error.into()),
            Err(_) => continue,
        }
        let process = processes.entry(window.snapshot.pid).or_insert_with(|| {
            let retained = ProcessLease::open(window.snapshot.pid).ok()?;
            ours.permits(&login(retained.handle()).ok()?)
                .then_some(retained)
        });
        let Some(process) = process else { continue };
        if !process.alive() {
            continue;
        }
        match unchanged(window) {
            Ok(true) => {
                result.insert(window.target.id().value());
            }
            Ok(false) => {}
            Err(error)
                if error
                    .downcast_ref::<Error>()
                    .is_some_and(|e| matches!(e, Error::Closed | Error::ObservationLost)) =>
            {
                return Err(error);
            }
            Err(_) => {} // Native access failure or lost HWND is not admission.
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
