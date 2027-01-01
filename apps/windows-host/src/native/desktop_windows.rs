//! Ordinary roots admitted by the host's explicit whole-desktop grant.
//! This filter adds no process-family or input authority. It consumes existing
//! strong tracker identities and never adopts a raw HWND supplied by a client.
use super::ProcessLease;
use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{DesktopSnapshot, DiscoveredWindow, Error, WindowTracker};
use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::Mutex,
};
use windows::Win32::{
    Foundation::{
        E_ACCESSDENIED, GetLastError, HANDLE, HWND, RECT, SetLastError, WAIT_OBJECT_0,
        WAIT_TIMEOUT, WIN32_ERROR,
    },
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
    },
    Security::{
        GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        TOKEN_ELEVATION, TOKEN_LINKED_TOKEN, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_STATISTICS,
        TOKEN_USER, TokenElevation, TokenIntegrityLevel, TokenLinkedToken, TokenSessionId,
        TokenStatistics, TokenUIAccess, TokenUser,
    },
    System::Threading::{
        GetCurrentProcess, OpenProcessToken, PROCESS_NAME_WIN32, QueryFullProcessImageNameW,
        WaitForSingleObject,
    },
    UI::WindowsAndMessaging::*,
};
use windows::core::{PWSTR, w};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Login {
    user: Vec<u8>,
    integrity: u32,
    elevated: bool,
    ui_access: bool,
    session: u32,
    low: u32,
    high: i32,
    linked: Option<(u32, i32)>,
}

impl Login {
    fn permits(&self, target: &Self) -> bool {
        if self.user != target.user || self.session != target.session {
            return false;
        }
        let same_token = self.low == target.low && self.high == target.high;
        if same_token && target.integrity <= self.integrity && target.integrity < 0x3000 {
            return true;
        }
        // A non-elevated UIAccess host provisioned by LocalSystem in this user's
        // split-token session may also admit the same user's own High-IL (0x3000)
        // and UIAccess (e.g. 0x3010) windows up to its own integrity ceiling
        // while continuing to exclude SYSTEM (0x4000) and foreign logons.
        !self.elevated
            && self.ui_access
            && self.integrity >= 0x3000
            && (same_token || self.linked == Some((target.low, target.high)))
            && target.integrity <= self.integrity
            && target.integrity < 0x4000
    }
}

fn token_basic_identity(token: HANDLE) -> Result<(Vec<u8>, u32, u32, i32)> {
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
    Ok((
        user_sid,
        session,
        stats.AuthenticationId.LowPart,
        stats.AuthenticationId.HighPart,
    ))
}

fn login(process: HANDLE) -> Result<Login> {
    let mut token = HANDLE::default();
    // SAFETY: query-only primary token on a retained process; transferred below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    // SAFETY: successful OpenProcessToken transfers one handle, closed by RAII.
    let _owned = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let (user_sid, session, low, high) = token_basic_identity(token)?;
    let mut returned = 0;
    let mut user = [0usize; 128];
    let mut elevation = TOKEN_ELEVATION::default();
    let mut ui_access = 0u32;
    // SAFETY: fixed-size elevation and UIAccess queries on the live owned token.
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )?;
        GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut ui_access as *mut u32).cast()),
            size_of::<u32>() as u32,
            &mut returned,
        )?;
    }
    // SAFETY: aligned buffer for the mandatory label and its SID.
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
    let mut linked = None;
    let mut linked_info = TOKEN_LINKED_TOKEN::default();
    // SAFETY: read-only query of the split-token pair's linked authentication ID, if present.
    if unsafe {
        GetTokenInformation(
            token,
            TokenLinkedToken,
            Some((&mut linked_info as *mut TOKEN_LINKED_TOKEN).cast()),
            size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut returned,
        )
    }
    .is_ok()
        && !linked_info.LinkedToken.is_invalid()
    {
        // SAFETY: successful TokenLinkedToken transfers one handle, closed by RAII.
        let _linked_owned = unsafe { OwnedHandle::from_raw_handle(linked_info.LinkedToken.0) };
        if let Ok((linked_user, linked_session, linked_low, linked_high)) =
            token_basic_identity(linked_info.LinkedToken)
            && linked_user == user_sid
            && linked_session == session
        {
            linked = Some((linked_low, linked_high));
        }
    }
    Ok(Login {
        user: user_sid,
        integrity,
        elevated: elevation.TokenIsElevated != 0,
        ui_access: ui_access != 0,
        session,
        low,
        high,
        linked,
    })
}

fn has_extent_or_minimized(snapshot: &anyremote_windows_control::WindowSnapshot) -> bool {
    snapshot.minimized || (snapshot.window.width() > 0 && snapshot.window.height() > 0)
}

const BACKDROP_WORK_AREA_TOLERANCE_PX: i32 = 2;

fn rect_covers_work(rect: anyremote_windows_control::Rect, work: RECT) -> bool {
    work.right > work.left
        && work.bottom > work.top
        && rect.left <= work.left.saturating_add(BACKDROP_WORK_AREA_TOLERANCE_PX)
        && rect.top <= work.top.saturating_add(BACKDROP_WORK_AREA_TOLERANCE_PX)
        && rect.right >= work.right.saturating_sub(BACKDROP_WORK_AREA_TOLERANCE_PX)
        && rect.bottom >= work.bottom.saturating_sub(BACKDROP_WORK_AREA_TOLERANCE_PX)
}

fn covers_monitor_work(hwnd: HWND, rect: anyremote_windows_control::Rect) -> bool {
    let Ok(_pixels) = super::PhysicalPixels::new() else {
        return false;
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only monitor bounds query in physical pixels for a live HWND.
    let ok = unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool()
    };
    ok && rect_covers_work(rect, info.rcWork)
}

/// True for non-application fullscreen modal dimming scrims and light-dismiss
/// backdrop layers (such as Windows' `Shell_Dim`, `Shell_SystemDim`,
/// `Shell_LightDismissOverlay`, any frameless layered popup carrying
/// `Shell_Dimming_Window_Prop`, or any third-party monitor-covering frameless
/// `WS_POPUP | WS_EX_LAYERED` uniform-alpha scrim with `LWA_ALPHA < 255` and
/// no `LWA_COLORKEY`).
pub(crate) fn is_dimmer_or_dismiss_backdrop(window: &DiscoveredWindow) -> bool {
    if matches!(
        window.class_name.as_str(),
        "Shell_Dim" | "Shell_SystemDim" | "Shell_LightDismissOverlay"
    ) {
        return true;
    }
    const FRAME_STYLES: u32 =
        WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
    let snapshot = &window.snapshot;
    if !snapshot.visible
        || snapshot.minimized
        || window.root != snapshot.hwnd
        || (window.style.0 & WS_CHILD.0) != 0
        || (window.style.0 & WS_POPUP.0) == 0
        || (window.style.0 & FRAME_STYLES) != 0
        || (window.extended_style.0 & (WS_EX_APPWINDOW.0 | WS_EX_TRANSPARENT.0)) != 0
        || (window.extended_style.0 & WS_EX_LAYERED.0) == 0
    {
        return false;
    }
    // SAFETY: pure kernel property-table lookup on a live discovered HWND;
    // sends no cross-process window messages.
    if !unsafe { GetPropW(window.target.hwnd(), w!("Shell_Dimming_Window_Prop")) }
        .0
        .is_null()
    {
        return true;
    }
    let mut alpha = 255u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    // SAFETY: read-only kernel layered-attribute query; succeeds only for
    // uniform `SetLayeredWindowAttributes` windows (fails cleanly for per-pixel
    // `UpdateLayeredWindow` and non-LWA DirectComposition surfaces).
    let has_uniform_alpha = unsafe {
        GetLayeredWindowAttributes(
            window.target.hwnd(),
            None,
            Some(&mut alpha),
            Some(&mut flags),
        )
    }
    .is_ok()
        && (flags.0 & LWA_ALPHA.0) != 0
        && (flags.0 & LWA_COLORKEY.0) == 0
        && alpha < 255;
    has_uniform_alpha && covers_monitor_work(window.target.hwnd(), snapshot.window)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveOwner {
    /// Directly unowned (`owner == None && root_owner == hwnd`), or every
    /// ancestor along `GW_OWNER` is a non-retained hidden/zero-extent stub or
    /// excluded dimmer/dismiss backdrop.
    Unowned,
    /// Reached a live, non-backdrop visible/minimized or retained-root owner.
    OwnedBy(HWND),
    /// Cycle, `desktop.unavailable` gap, mismatched `GA_ROOTOWNER`, or
    /// untracked visible owner: never promote to an independent root.
    Blocked { unavailable_gap: bool },
}

/// Walk a `GW_OWNER` chain starting from `first_owner`, skipping any
/// non-retained hidden/zero-extent top-level stub/proxy or excluded modal
/// dimmer backdrop until reaching either a real parent window or the top of
/// the chain.
pub(crate) fn resolve_owner_chain(
    self_hwnd: HWND,
    first_owner: HWND,
    desktop: &DesktopSnapshot,
    by_hwnd: &HashMap<usize, &DiscoveredWindow>,
    mut is_retained_root: impl FnMut(u64) -> bool,
) -> EffectiveOwner {
    let mut cursor = first_owner;
    let mut visited = HashSet::from([self_hwnd.0 as usize]);
    loop {
        if !visited.insert(cursor.0 as usize) {
            return EffectiveOwner::Blocked {
                unavailable_gap: false,
            };
        }
        if desktop.unavailable.iter().any(|gap| gap.hwnd == cursor) {
            return EffectiveOwner::Blocked {
                unavailable_gap: true,
            };
        }
        let Some(&owner) = by_hwnd.get(&(cursor.0 as usize)) else {
            // Under `discover_visible()`, untracked permanently hidden stub
            // owners (such as `StubWindow32` or hidden tray message HWNDs) are
            // omitted from `desktop.windows`. Follow live hidden top-level
            // desktop owners directly without opening processes or tracking them.
            // SAFETY: read-only kernel queries on an observed owner HWND.
            let hidden_stub = unsafe {
                let desktop_root = GetDesktopWindow();
                !desktop_root.0.is_null()
                    && IsWindow(Some(cursor)).as_bool()
                    && !IsWindowVisible(cursor).as_bool()
                    && GetAncestor(cursor, GA_PARENT) == desktop_root
            };
            if !hidden_stub {
                return EffectiveOwner::Blocked {
                    unavailable_gap: false,
                };
            }
            // SAFETY: read-only owner link lookup on the verified live hidden stub.
            let next = unsafe { GetWindow(cursor, GW_OWNER) }
                .ok()
                .filter(|owner| !owner.0.is_null());
            let Some(next) = next else {
                return EffectiveOwner::Unowned;
            };
            cursor = next;
            continue;
        };
        if is_retained_root(owner.target.id().value()) {
            return EffectiveOwner::OwnedBy(owner.snapshot.hwnd);
        }
        let transparent_intermediary = !owner.snapshot.visible
            || !has_extent_or_minimized(&owner.snapshot)
            || is_dimmer_or_dismiss_backdrop(owner);
        if !transparent_intermediary {
            return EffectiveOwner::OwnedBy(owner.snapshot.hwnd);
        }
        let Some(next) = owner.snapshot.owner else {
            return EffectiveOwner::Unowned;
        };
        cursor = next;
    }
}

/// Resolve the effective top-level application owner of `window` after
/// collapsing any intermediate hidden/zero-extent stubs and excluded modal
/// dimmer backdrops along its `GW_OWNER` chain.
pub(crate) fn resolve_effective_owner(
    window: &DiscoveredWindow,
    desktop: &DesktopSnapshot,
    by_hwnd: &HashMap<usize, &DiscoveredWindow>,
    is_retained_root: impl FnMut(u64) -> bool,
) -> EffectiveOwner {
    match window.snapshot.owner {
        None if window.root_owner == window.snapshot.hwnd => EffectiveOwner::Unowned,
        None => EffectiveOwner::Blocked {
            unavailable_gap: false,
        },
        Some(first_owner) => resolve_owner_chain(
            window.snapshot.hwnd,
            first_owner,
            desktop,
            by_hwnd,
            is_retained_root,
        ),
    }
}

/// True when `window` has no visible non-backdrop or retained native owner —
/// either directly unowned (`owner.is_none() && root_owner == hwnd`) or owned
/// only through a chain of hidden / zero-extent stubs and excluded modal
/// dimming backdrops.
pub(crate) fn is_effectively_unowned(
    window: &DiscoveredWindow,
    desktop: &DesktopSnapshot,
    by_hwnd: &HashMap<usize, &DiscoveredWindow>,
    is_retained_root: impl FnMut(u64) -> bool,
) -> bool {
    matches!(
        resolve_effective_owner(window, desktop, by_hwnd, is_retained_root),
        EffectiveOwner::Unowned
    )
}

/// Windows Shell chrome classes that must never be admitted as standalone
/// remote application windows across both Windows 10 (19044/19045) and
/// Windows 11 (22H2–26300).
pub(crate) fn is_universal_shell_chrome_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Windows.UI.Core.CoreWindow"
            | "Windows.UI.Core.CoreComponentInputSource"
            | "tooltips_class32"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "TaskListThumbnailWnd"
            | "TaskSwitcherWnd"
            | "TaskSwitcherOverlayWnd"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
            | "Shell_Dim"
            | "Shell_SystemDim"
            | "Shell_LightDismissOverlay"
    )
}

/// Explorer (`shell_pid`) chrome classes excluded from standalone admission
/// while preserving real File Explorer windows (`CabinetWClass`, dialogs,
/// `OperationStatusWindow`, and owned `#32768` menus inside `CabinetWClass`).
pub(crate) fn is_shell_overlay_class(class_name: &str) -> bool {
    is_universal_shell_chrome_class(class_name)
        || matches!(
            class_name,
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "EdgeUiInputTopWndClass"
                | "TrayNotifyWnd"
                | "Shell_InputSwitchTopLevelWindow"
                | "Xaml_WindowedPopupClass"
                | "XamlExplorerHostIslandWindow"
                | "XamlExplorerHostIslandWindow_WASDK"
                | "#32768"
        )
}

/// Windows Shell experience host processes (Start Menu, Action Center,
/// Taskbar Search, Lock Screen) across Windows 10 and Windows 11 whose
/// surfaces must never be mapped as standalone remote application windows.
pub(crate) fn is_shell_experience_process(image_stem: &str) -> bool {
    matches!(
        image_stem.to_ascii_lowercase().as_str(),
        "shellexperiencehost"
            | "startmenuexperiencehost"
            | "searchapp"
            | "searchhost"
            | "searchui"
            | "lockapp"
            | "cortana"
    )
}

#[cfg(test)]
fn ordinary(window: &DiscoveredWindow, shell_pid: u32, shell: HWND, desktop: HWND) -> bool {
    let unowned = window.snapshot.owner.is_none() && window.root_owner == window.snapshot.hwnd;
    ordinary_with_unowned(window, unowned, shell_pid, shell, desktop)
}

fn ordinary_with_unowned(
    window: &DiscoveredWindow,
    effectively_unowned: bool,
    shell_pid: u32,
    shell: HWND,
    desktop: HWND,
) -> bool {
    let snapshot = &window.snapshot;
    snapshot.visible
        && has_extent_or_minimized(snapshot)
        && effectively_unowned
        && window.root == snapshot.hwnd
        && window.style.0 & WS_CHILD.0 == 0
        && window.extended_style.0 & WS_EX_NOACTIVATE.0 == 0
        && window.extended_style.0 & WS_EX_TOOLWINDOW.0 == 0
        && window.extended_style.0 & WS_EX_TRANSPARENT.0 == 0
        && snapshot.hwnd != shell
        && snapshot.hwnd != desktop
        && window.class_name != "#32768"
        && !is_dimmer_or_dismiss_backdrop(window)
        && !is_universal_shell_chrome_class(&window.class_name)
        && !is_ime_overlay_class(&window.class_name)
        && !(shell_pid != 0
            && snapshot.pid == shell_pid
            && is_shell_overlay_class(&window.class_name))
}

fn owned_popup(window: &DiscoveredWindow, shell_pid: u32, shell: HWND, desktop: HWND) -> bool {
    let snapshot = &window.snapshot;
    snapshot.visible
        && snapshot.window.width() > 0
        && snapshot.window.height() > 0
        && (snapshot.owner.is_some()
            || window.class_name == "#32768"
            || is_same_thread_tool_popup(window, shell_pid, shell, desktop))
        && window.root == snapshot.hwnd
        && window.style.0 & WS_CHILD.0 == 0
        && snapshot.hwnd != shell
        && snapshot.hwnd != desktop
        && !is_dimmer_or_dismiss_backdrop(window)
        && !matches!(
            window.class_name.as_str(),
            "Windows.UI.Core.CoreWindow" | "Windows.UI.Core.CoreComponentInputSource"
        )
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

/// True for a visible, non-transparent, non-shell `WS_EX_TOOLWINDOW` popup
/// (such as Qt 5 `Qt::Popup` / `Qt::Tool` emoji pickers, color pickers, and
/// floating panels) that has no explicit Win32 `GW_OWNER` or is owned by a
/// hidden helper window, and should join an admitted root on the exact same
/// `(pid, thread_id)`. Excludes click-through/tiny helper shims (such as
/// `Tao Thread Event Target` or `1x1` DWM thumbnail helpers).
/// True for Win32 window classes belonging to Windows or third-party IME
/// candidate bars, composition popups, status bars, and toolbars. Remote IME
/// UI must never be mapped as a standalone overlay or popover because input
/// composition is driven natively on the client.
pub(crate) fn is_ime_overlay_class(class_name: &str) -> bool {
    let lower = class_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ime"
            | "msctfime ui"
            | "shell_inputswitchtoplevelwindow"
            | "cicloaderwndclass"
            | "cicmarshalwndclass"
    ) || lower.starts_with("wetype.")
        || lower.starts_with("sogou_")
        || lower.starts_with("sogouime")
        || lower.starts_with("sg_ime")
        || lower.starts_with("so_py_")
        || lower.starts_with("qqpy")
        || lower.starts_with("qqpinyin")
        || lower.starts_with("baiduime")
        || lower.starts_with("bdime")
        || lower.starts_with("weasel")
        || lower.starts_with("msime")
        || lower.starts_with("chsime")
        || lower.starts_with("chx")
        || lower.starts_with("imjp")
        || lower.starts_with("imkr")
        || lower.starts_with("iflyime")
        || lower.starts_with("ifly_")
        || lower.starts_with("unispim")
        || lower.starts_with("huayu")
}

/// True for process image basenames (lowercased, without `.exe`) that host
/// Windows or third-party IME candidate/toolbar/status overlays.
pub(crate) fn is_ime_overlay_process(image_stem: &str) -> bool {
    let lower = image_stem.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "textinputhost"
            | "ctfmon"
            | "chsime"
            | "tabtip"
            | "imjpuex"
            | "imkrmig"
            | "weaselserver"
            | "sogoucloud"
            | "sgtool"
            | "sgsmartassistant"
    ) || lower.starts_with("wetype")
        || lower.starts_with("sogouime")
        || lower.starts_with("baiduime")
        || lower.starts_with("qqpy")
        || lower.starts_with("iflyime")
}

fn process_image_stem(process: &ProcessLease) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `process` retains PROCESS_QUERY_LIMITED_INFORMATION; `buf` is
    // writable for `len` UTF-16 code units.
    unsafe {
        QueryFullProcessImageNameW(
            process.handle(),
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    std::path::Path::new(&full)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
}

pub(crate) fn is_same_thread_tool_popup(
    window: &DiscoveredWindow,
    shell_pid: u32,
    shell: HWND,
    desktop: HWND,
) -> bool {
    let snapshot = &window.snapshot;
    let is_tool = (window.extended_style.0 & WS_EX_TOOLWINDOW.0) != 0;
    let is_no_activate = (window.extended_style.0 & WS_EX_NOACTIVATE.0) != 0;
    if !snapshot.visible
        || snapshot.minimized
        || snapshot.window.width() == 0
        || snapshot.window.height() == 0
        || window.root != snapshot.hwnd
        || (window.style.0 & WS_CHILD.0) != 0
        || snapshot.hwnd == shell
        || snapshot.hwnd == desktop
        || (!is_tool && !is_no_activate)
        || (window.extended_style.0 & WS_EX_APPWINDOW.0) != 0
        || (window.extended_style.0 & WS_EX_TRANSPARENT.0) != 0
        || is_ime_overlay_class(&window.class_name)
        || is_dimmer_or_dismiss_backdrop(window)
        || is_universal_shell_chrome_class(&window.class_name)
        || window.class_name == "#32768"
        || (shell_pid != 0
            && snapshot.pid == shell_pid
            && is_shell_overlay_class(&window.class_name))
    {
        return false;
    }
    !is_no_activate || (snapshot.window.width() >= 16 && snapshot.window.height() >= 16)
}

/// True for a visible effectively-unowned frameless `WS_POPUP` (no frame/caption/
/// resize chrome and no `WS_EX_APPWINDOW` or `WS_EX_TRANSPARENT`). When an ordinary
/// independent root already exists on the exact same `(pid, thread_id)`, this
/// surface is a popover belonging to that root rather than a standalone app.
pub(crate) fn is_frameless_popup(window: &DiscoveredWindow, effectively_unowned: bool) -> bool {
    const FRAME_STYLES: u32 =
        WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
    let snapshot = &window.snapshot;
    snapshot.visible
        && !snapshot.minimized
        && snapshot.window.width() > 0
        && snapshot.window.height() > 0
        && effectively_unowned
        && window.root == snapshot.hwnd
        && (window.style.0 & WS_CHILD.0) == 0
        && (window.style.0 & WS_POPUP.0) != 0
        && (window.style.0 & FRAME_STYLES) == 0
        && (window.extended_style.0 & WS_EX_APPWINDOW.0) == 0
        && (window.extended_style.0 & WS_EX_TRANSPARENT.0) == 0
        && !is_ime_overlay_class(&window.class_name)
        && !is_dimmer_or_dismiss_backdrop(window)
        && !is_universal_shell_chrome_class(&window.class_name)
        && window.class_name != "#32768"
        && ((window.extended_style.0 & WS_EX_NOACTIVATE.0) == 0
            || (snapshot.window.width() >= 16 && snapshot.window.height() >= 16))
}

/// Default-admit (blocklist-only) classifier for standalone top-level overlay
/// and popup surfaces that have no visible ordinary parent window to composite
/// into (including tray menus, hover flyouts like WeChat `WS_EX_LAYERED |
/// WS_EX_TOOLWINDOW`, approval cards, password unlock popups, system dialogs,
/// and notification cards). Excludes only OS structural chrome, click-through
/// helpers (`WS_EX_TRANSPARENT`), tiny `< 16x16` shims, and remote IME UI.
pub(crate) fn is_standalone_overlay(
    window: &DiscoveredWindow,
    effectively_unowned: bool,
    shell_pid: u32,
    shell: HWND,
    desktop: HWND,
) -> bool {
    let snapshot = &window.snapshot;
    if !snapshot.visible
        || snapshot.minimized
        || snapshot.window.width() < 16
        || snapshot.window.height() < 16
        || !effectively_unowned
        || window.root != snapshot.hwnd
        || (window.style.0 & WS_CHILD.0) != 0
        || (window.extended_style.0 & WS_EX_TRANSPARENT.0) != 0
        || snapshot.hwnd == shell
        || snapshot.hwnd == desktop
        || is_ime_overlay_class(&window.class_name)
        || is_dimmer_or_dismiss_backdrop(window)
        || is_universal_shell_chrome_class(&window.class_name)
        || window.class_name == "ApplicationFrameWindow"
        || (shell_pid != 0
            && snapshot.pid == shell_pid
            && is_shell_overlay_class(&window.class_name))
    {
        return false;
    }
    true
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

fn unchanged(
    window: &DiscoveredWindow,
    published: bool,
    uncloaked_revisions: Option<&mut HashMap<u64, u64>>,
) -> Result<bool> {
    const DWM_CLOAKED_APP: u32 = 0x1;
    const MAX_UNCLOAKED_CACHE_ENTRIES: usize = 1024;
    const STYLE_MASK: u32 = WS_CHILD.0;
    let extended_mask = WS_EX_TOOLWINDOW.0
        | WS_EX_NOACTIVATE.0
        | WS_EX_APPWINDOW.0
        | WS_EX_TRANSPARENT.0
        | WS_EX_LAYERED.0;
    let target = &window.target;
    target.validate()?;
    let rev_before = target.event_revision();
    let window_id = target.id().value();
    let current_style = style(target.hwnd(), GWL_STYLE)? & STYLE_MASK;
    let current_extended = style(target.hwnd(), GWL_EXSTYLE)? & extended_mask;
    let mut cloaked = 0u32;
    let cache_hit = uncloaked_revisions
        .as_deref()
        .and_then(|map| map.get(&window_id).copied())
        == Some(rev_before);
    if !cache_hit {
        // SAFETY: bounded read-only DWM metadata; failure never means uncloaked.
        unsafe {
            DwmGetWindowAttribute(
                target.hwnd(),
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            )?;
        }
        if let Some(map) = uncloaked_revisions {
            if cloaked == 0 && target.event_revision() == rev_before {
                if map.len() >= MAX_UNCLOAKED_CACHE_ENTRIES {
                    map.clear();
                }
                map.insert(window_id, rev_before);
            } else {
                map.remove(&window_id);
            }
        }
    }
    // New Outlook (`olk.exe`) and WebView2/Electron windows briefly set
    // `DWM_CLOAKED_APP` while restoring from minimized or swapping frames.
    // Keep already-published ordinary visible windows admitted across that
    // transient cloak while still rejecting unpublished windows, hidden-to-tray
    // windows (`WS_VISIBLE == 0`), suspended UWP frames (`ApplicationFrameWindow`),
    // and windows cloaked by the Shell (`DWM_CLOAKED_SHELL`, e.g. other virtual desktops).
    let allow_transient_app_cloak = published
        && window.snapshot.visible
        && window.class_name != "ApplicationFrameWindow"
        && cloaked == DWM_CLOAKED_APP;
    let cloak_ok = cloaked == 0 || allow_transient_app_cloak;
    // Fast path: when no WinEvent landed on this window since `discovery::read`
    // and its style/visibility flags still match, avoid a redundant second
    // `snapshot()` + `GetAncestor` + `GetClassNameW` sweep.
    // SAFETY: read-only kernel visibility flag query on a validated HWND.
    let current_visible = unsafe { IsWindowVisible(target.hwnd()).as_bool() };
    if rev_before == window.snapshot.input_revision
        && current_visible == window.snapshot.visible
        && current_style == window.style.0 & STYLE_MASK
        && current_extended == window.extended_style.0 & extended_mask
    {
        target.validate()?;
        if target.event_revision() == window.snapshot.input_revision {
            return Ok(cloak_ok);
        }
    }
    let after = target.snapshot()?;
    let mut class = [0u16; 256];
    // SAFETY: read-only metadata for the retained HWND. Revalidate the exact
    // lifetime below; these queries never activate or send application input.
    let (root, root_owner, length, failure) = unsafe {
        let root = GetAncestor(target.hwnd(), GA_ROOT);
        let root_owner = GetAncestor(target.hwnd(), GA_ROOTOWNER);
        SetLastError(WIN32_ERROR(0));
        let length = GetClassNameW(target.hwnd(), &mut class);
        let failure =
            (length == 0 && GetLastError().0 != 0).then(windows::core::Error::from_thread);
        (root, root_owner, length, failure)
    };
    target.validate()?;
    if let Some(failure) = failure {
        return Err(failure.into());
    }
    if root.0.is_null() || root_owner.0.is_null() || length == 0 {
        return Err(Error::StateChanged.into());
    }
    // Input/geometry revisions and unrelated style bits can change without
    // changing directory eligibility (for example a foreground notification or
    // EnableWindow). They must still fence input, not manufacture source closure.
    if after.id != window.snapshot.id
        || after.owner != window.snapshot.owner
        || after.visible != window.snapshot.visible
        || has_extent_or_minimized(&after) != has_extent_or_minimized(&window.snapshot)
        || root != window.root
        || root_owner != window.root_owner
        || String::from_utf16_lossy(&class[..length as usize]) != window.class_name
        || current_style != window.style.0 & STYLE_MASK
        || current_extended != window.extended_style.0 & extended_mask
        || current_style != style(target.hwnd(), GWL_STYLE)? & STYLE_MASK
        || current_extended != style(target.hwnd(), GWL_EXSTYLE)? & extended_mask
    {
        return Err(Error::StateChanged.into());
    }
    target.validate()?;
    Ok(cloak_ok)
}

fn rejected(error: &(dyn std::error::Error + 'static), published: bool) -> Result<()> {
    let mut terminal = false;
    let mut cause = Some(error);
    while let Some(current) = cause {
        match current.downcast_ref::<Error>() {
            Some(Error::Closed) => return Err(Error::Closed.into()),
            Some(Error::ObservationLost) => return Err(Error::ObservationLost.into()),
            Some(Error::StaleTarget) => terminal = true,
            _ => {}
        }
        terminal |= current
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|native| native.code() == E_ACCESSDENIED);
        cause = current.source();
    }
    if published && !terminal {
        // Unknown reads grant no new access. The existing actor recovery fences
        // input and media, and keeps its original deadline; it is not permission.
        return Err(Error::StateChanged)
            .with_context(|| format!("desktop root eligibility: {error}"));
    }
    Ok(())
}

fn alive(process: &ProcessLease) -> Result<bool> {
    // SAFETY: nonblocking wait on the original retained process handle.
    match unsafe { WaitForSingleObject(process.handle(), 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(windows::core::Error::from_thread().into()),
    }
}

static HOST_LOGIN: Mutex<Option<Login>> = Mutex::new(None);
const MAX_PROCESS_CACHE_ENTRIES: usize = 512;

fn current_process_login() -> Result<Login> {
    let mut guard = HOST_LOGIN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = guard.as_ref() {
        return Ok(cached.clone());
    }
    // SAFETY: borrowed current process pseudo-handle, never closed here.
    let resolved = login(unsafe { GetCurrentProcess() })?;
    *guard = Some(resolved.clone());
    Ok(resolved)
}

#[derive(Clone, Debug)]
struct CachedProcessAdmission {
    permitted: bool,
    image_stem: Option<Option<String>>,
}

/// Bounded cross-sweep cache of per-process token admission, overlay image
/// stems (keyed by `(pid, process_start_time)`, immune to PID reuse), and
/// confirmed-uncloaked DWM state keyed by `(window_id, event_revision)`.
#[derive(Default)]
pub(crate) struct EligibilityCache {
    processes: HashMap<(u32, u64), CachedProcessAdmission>,
    /// Window IDs confirmed uncloaked (`DWMWA_CLOAKED == 0`) at a specific
    /// `TrackedWindow::event_revision()`. Any `EVENT_OBJECT_CLOAKED` /
    /// `UNCLOAKED`, focus, or desktop switch advances `event_revision()` and
    /// invalidates the entry; non-zero cloak values are never cached.
    uncloaked_revisions: HashMap<u64, u64>,
}

/// Drag recipients in an explicitly granted workspace may include the shell
/// and unlisted windows. Apply the ordinary login and integrity boundary to
/// the actual hit, independently of directory membership.
pub(crate) fn permits_drag_landing(
    target: &anyremote_windows_control::TrackedWindow,
) -> Result<bool> {
    let snapshot = target.snapshot()?;
    let process = ProcessLease::open(snapshot.pid)?;
    let permitted = current_process_login()?.permits(&login(process.handle())?);
    target.validate()?;
    Ok(permitted && alive(&process)?)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DesktopEligible {
    pub roots: HashSet<u64>,
    pub owned: HashSet<u64>,
    /// Subset of `roots` admitted as standalone interactive floating overlays.
    pub overlays: HashSet<u64>,
}

/// Return eligible IDs from this exact tracker observation. Minimized ordinary
/// roots remain eligible; this is catalog admission, never an input/capture grant.
/// Other desktop/logon and inaccessible windows are omitted. An uncertain new
/// candidate grants nothing; an already published strong root's StateChanged
/// defers the transaction through the actor's bounded recovery instead of
/// publishing a false closure. `tracker` must be this actor's tracker.
#[cfg(test)]
pub(crate) fn roots(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    was_published: impl Fn(u64) -> bool,
) -> Result<HashSet<u64>> {
    Ok(eligible(tracker, desktop, was_published)?.roots)
}

#[cfg(test)]
fn roots_for_login(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    ours: &Login,
    was_published: impl Fn(u64) -> bool,
) -> Result<HashSet<u64>> {
    Ok(eligible_for_login(tracker, desktop, ours, None, was_published)?.roots)
}

#[cfg(test)]
pub(crate) fn eligible(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    was_published: impl Fn(u64) -> bool,
) -> Result<DesktopEligible> {
    let ours = current_process_login()?;
    eligible_for_login(tracker, desktop, &ours, None, was_published)
}

pub(crate) fn eligible_cached(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    cache: &mut EligibilityCache,
    was_published: impl Fn(u64) -> bool,
) -> Result<DesktopEligible> {
    let ours = current_process_login()?;
    eligible_for_login(tracker, desktop, &ours, Some(cache), was_published)
}

fn eligible_for_login(
    tracker: &WindowTracker,
    desktop: &DesktopSnapshot,
    ours: &Login,
    mut cache: Option<&mut EligibilityCache>,
    was_published: impl Fn(u64) -> bool,
) -> Result<DesktopEligible> {
    for gap in &desktop.unavailable {
        // Only an already-tracked lease can match a previously published root.
        // Never call `tracker.track(gap.hwnd)` here: doing so would bypass
        // discovery's `inaccessible` negative cache and repeat full desktop
        // containment + OpenProcess/SetPropW queries for every inaccessible window.
        match tracker.existing(gap.hwnd) {
            Ok(Some(target)) if was_published(target.id().value()) => match target.validate() {
                Ok(()) => rejected(&gap.error, true)?,
                Err(error) => rejected(&error, true)?,
            },
            Ok(_) => {}
            Err(error) => rejected(&error, false)?,
        }
    }
    // SAFETY: read-only optional shell and desktop handles, never closed here.
    let (shell, desktop_hwnd) = unsafe { (GetShellWindow(), GetDesktopWindow()) };
    let mut shell_pid = 0;
    // SAFETY: read-only optional shell identity; absent shell retains PID 0.
    unsafe { GetWindowThreadProcessId(shell, Some(&mut shell_pid)) };
    let mut processes: HashMap<u32, Result<Option<ProcessLease>>> = HashMap::new();
    let by_hwnd: HashMap<usize, &DiscoveredWindow> = desktop
        .windows
        .iter()
        .map(|window| (window.target.hwnd().0 as usize, window))
        .collect();
    // Compute topological ownership once per window so ordinary-root, frameless
    // popover, and standalone-overlay decisions never diverge.
    let effectively_unowned: Vec<bool> = desktop
        .windows
        .iter()
        .map(|window| is_effectively_unowned(window, desktop, &by_hwnd, &was_published))
        .collect();
    // Threads that already own a non-frameless-popup independent root: any
    // effectively-unowned frameless WS_POPUP on the same (pid, tid) is a popover
    // belonging to that root rather than a separate launcher window.
    let mut threads_with_ordinary_root: HashSet<(u32, u32)> = HashSet::new();
    let mut threads_with_visible_ordinary_root: HashSet<(u32, u32)> = HashSet::new();
    for (window, &unowned) in desktop.windows.iter().zip(&effectively_unowned) {
        if !is_frameless_popup(window, unowned)
            && ordinary_with_unowned(window, unowned, shell_pid, shell, desktop_hwnd)
        {
            threads_with_ordinary_root.insert((window.snapshot.pid, window.snapshot.thread_id));
            if !window.snapshot.minimized {
                threads_with_visible_ordinary_root
                    .insert((window.snapshot.pid, window.snapshot.thread_id));
            }
        }
    }
    let mut result = DesktopEligible::default();
    for (window, &unowned) in desktop.windows.iter().zip(&effectively_unowned) {
        let frameless_popup = is_frameless_popup(window, unowned);
        let frameless_same_thread_popup = frameless_popup
            && threads_with_ordinary_root
                .contains(&(window.snapshot.pid, window.snapshot.thread_id));
        // Follow Windows taskbar rules: a truly unowned frameless WS_POPUP
        // (e.g. Qt FramelessWindowHint / borderless login app) is an ordinary
        // root when no other ordinary root shares its thread, whereas a
        // hidden-stub-owned frameless WS_POPUP without WS_EX_APPWINDOW stays a
        // same-thread popup or standalone floating overlay.
        let is_ordinary_root = !frameless_same_thread_popup
            && !(frameless_popup && window.snapshot.owner.is_some())
            && ordinary_with_unowned(window, unowned, shell_pid, shell, desktop_hwnd);
        let is_overlay = !is_ordinary_root
            && !frameless_same_thread_popup
            && !threads_with_visible_ordinary_root
                .contains(&(window.snapshot.pid, window.snapshot.thread_id))
            && is_standalone_overlay(window, unowned, shell_pid, shell, desktop_hwnd);
        let is_root = is_ordinary_root || is_overlay;
        let is_owned = !is_root
            && (frameless_same_thread_popup || owned_popup(window, shell_pid, shell, desktop_hwnd));
        if !is_root && !is_owned {
            continue;
        }
        // Ordinary observations hit this tracker's existing lifetime registry:
        // no second desktop enumeration. A foreign tracker/desktop can never
        // transfer its ID into this actor's authority.
        match tracker.existing(window.target.hwnd()) {
            Ok(Some(tracked)) if tracked.id() == window.target.id() => {}
            Ok(_) => continue,
            Err(error) => {
                rejected(&error, was_published(window.target.id().value()))?;
                continue;
            }
        }
        let excluded_process =
            |stem: &str| is_ime_overlay_process(stem) || is_shell_experience_process(stem);
        let cache_key = window
            .target
            .process_start_time()
            .map(|start| (window.snapshot.pid, start));
        let mut cached_admission = cache
            .as_deref()
            .zip(cache_key)
            .and_then(|(c, key)| c.processes.get(&key).cloned());
        if let Some(admission) = cached_admission.as_mut() {
            if !admission.permitted {
                continue;
            }
            if is_root {
                let stem = match &admission.image_stem {
                    Some(stem) => stem.as_deref(),
                    None => {
                        let process = processes.entry(window.snapshot.pid).or_insert_with(|| {
                            let retained = ProcessLease::open(window.snapshot.pid)?;
                            Ok(Some(retained))
                        });
                        let stem = match process {
                            Ok(Some(process)) => process_image_stem(process),
                            Ok(None) => None,
                            Err(error) => {
                                rejected(
                                    error.as_ref(),
                                    was_published(window.target.id().value()),
                                )?;
                                continue;
                            }
                        };
                        if let (Some(c), Some(key)) = (cache.as_deref_mut(), cache_key)
                            && let Some(entry) = c.processes.get_mut(&key)
                        {
                            entry.image_stem = Some(stem.clone());
                        }
                        admission.image_stem = Some(stem);
                        admission.image_stem.as_ref().and_then(|s| s.as_deref())
                    }
                };
                if stem.is_some_and(excluded_process) {
                    continue;
                }
            }
        } else {
            let process = processes.entry(window.snapshot.pid).or_insert_with(|| {
                let retained = ProcessLease::open(window.snapshot.pid)?;
                Ok(ours.permits(&login(retained.handle())?).then_some(retained))
            });
            let process = match process {
                Ok(Some(process)) => process,
                Ok(None) => {
                    if let (Some(c), Some(key)) = (cache.as_deref_mut(), cache_key) {
                        if c.processes.len() >= MAX_PROCESS_CACHE_ENTRIES {
                            c.processes.clear();
                        }
                        c.processes.insert(
                            key,
                            CachedProcessAdmission {
                                permitted: false,
                                image_stem: None,
                            },
                        );
                    }
                    continue; // Readable, confirmed login or integrity mismatch.
                }
                Err(error) => {
                    rejected(error.as_ref(), was_published(window.target.id().value()))?;
                    continue;
                }
            };
            let live = match alive(process) {
                Ok(live) => live,
                Err(error) => {
                    rejected(error.as_ref(), was_published(window.target.id().value()))?;
                    continue;
                }
            };
            if !live {
                continue;
            }
            let image_stem = is_root.then(|| process_image_stem(process));
            if let (Some(c), Some(key)) = (cache.as_deref_mut(), cache_key) {
                if c.processes.len() >= MAX_PROCESS_CACHE_ENTRIES {
                    c.processes.clear();
                }
                c.processes.insert(
                    key,
                    CachedProcessAdmission {
                        permitted: true,
                        image_stem: image_stem.clone(),
                    },
                );
            }
            if image_stem
                .as_ref()
                .and_then(|s| s.as_deref())
                .is_some_and(excluded_process)
            {
                continue;
            }
        }
        let published = was_published(window.target.id().value());
        match unchanged(
            window,
            published,
            cache.as_deref_mut().map(|c| &mut c.uncloaked_revisions),
        ) {
            Ok(true) => {
                if is_root {
                    let id = window.target.id().value();
                    result.roots.insert(id);
                    if is_overlay {
                        result.overlays.insert(id);
                    }
                } else {
                    result.owned.insert(window.target.id().value());
                }
            }
            Ok(false) => {}
            Err(error) => rejected(error.as_ref(), published)?,
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
