//! Reconciles user-opted-in remote tray icons with native Windows notification
//! area (`Shell_NotifyIconW`) icons using deterministic, stable `uID`s.
//!
//! Invariants (`Record 98`):
//! - Default OFF: never creates a local tray icon unless `icon.mapped == true`
//!   and its owning `Backend` is `"online"`.
//! - Immediate cleanup: toggling off, remote `NIM_DELETE`, session restriction,
//!   or disconnect removes the corresponding local tray icon immediately.
//! - Stable Win32 identity: Windows 11 persists taskbar pin/promote state
//!   (`HKCU\Control Panel\NotifyIconSettings`) by `(ExecutablePath, uID)` when
//!   `NIF_GUID` is unset. Each mirrored icon derives a deterministic `uID` from
//!   `(backend_id, source_id)` in a reserved range (`0x4000_0000..=0x7FFF_FFFF`)
//!   that never collides with Tauri/`tray-icon`'s runtime counter, so pinned
//!   positions survive restarts, in-place binary updates, Explorer restarts,
//!   and disconnects/reconnects regardless of icon arrival order.
//! - Left-click (`PrimaryClick`) and right-click (`ContextClick`) forward
//!   directly to the owning remote session and source tray icon; if a primary
//!   or context activation causes an unmapped independent window on that remote
//!   to appear or take foreground in standalone APP mode, it is automatically
//!   mapped and focused.

use crate::{
    host::Host,
    model::{Directory, RemoteTrayIcon},
};
use anyremote_session::TrayIconAction;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::c_void,
    io::Cursor,
    mem::size_of,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicIsize, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, WebviewWindow, image::Image};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, TRUE, WPARAM},
        Graphics::Gdi::{
            BI_BITFIELDS, BITMAPINFO, BITMAPV5HEADER, CreateBitmap, CreateDIBSection,
            DIB_RGB_COLORS, DeleteObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::GetDoubleClickTime,
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
                NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                CW_USEDEFAULT, ChangeWindowMessageFilterEx, CreateIconIndirect, CreateWindowExW,
                DefWindowProcW, DestroyIcon, DestroyWindow, GA_ROOT, GetAncestor, GetClassNameW,
                GetCursorPos, HICON, ICONINFO, KillTimer, MSGFLT_ALLOW, RegisterClassW,
                RegisterWindowMessageW, SPI_GETMOUSEHOVERTIME, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
                SetTimer, SystemParametersInfoW, WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
                WM_MOUSEMOVE, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_OVERLAPPED, WindowFromPoint,
            },
        },
    },
    core::w,
};

const WM_MIRRORED_TRAY: u32 = WM_APP + 77;
const PRIMARY_CLICK_TIMER_ID: usize = 1;
const HOVER_DWELL_TIMER_ID: usize = 2;
const HOVER_LEAVE_TIMER_ID: usize = 3;
const HOVER_LEAVE_POLL_MS: u32 = 100;
const HOVER_BRIDGE_GRACE: Duration = Duration::from_millis(450);
const HOVER_OUTSIDE_POPUP_GRACE: Duration = Duration::from_millis(220);
const HOVER_FLYOUT_PROBE_TIMEOUT: Duration = Duration::from_millis(650);
const ICON_CACHE_PER_TRAY: usize = 8;
const SUPPRESS_DBLCLICK_UP_WINDOW: Duration = Duration::from_millis(600);
const MIRRORED_UID_BASE: u32 = 0x4000_0000;
const MIRRORED_UID_MASK: u32 = 0x3FFF_FFFF;

#[derive(Clone, Copy, Debug)]
struct HoverCandidate {
    uid: u32,
    anchor: Option<[i32; 2]>,
    cursor: Option<[i32; 2]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverPointerZone {
    Icon,
    Popup,
    Bridge,
    Outside,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TooltipPollEffect {
    None,
    Suppress(u32),
    RestoreProbeExpired(u32),
}

#[derive(Clone, Copy, Debug)]
struct ActiveHover {
    uid: u32,
    cursor: Option<[i32; 2]>,
    dispatched_at: Instant,
    saw_popup: bool,
    away_since: Option<Instant>,
}

#[derive(Debug, Default)]
struct TrayHoverStateMachine {
    candidate: Option<HoverCandidate>,
    active: Option<ActiveHover>,
}

#[derive(Debug, PartialEq, Eq)]
enum HoverDecision {
    Ignore,
    ArmDwell { uid: u32, leave_uid: Option<u32> },
    DispatchHover { uid: u32, anchor: Option<[i32; 2]> },
    DispatchLeave { uid: u32 },
    CancelTimers,
}

impl TrayHoverStateMachine {
    fn on_move(
        &mut self,
        uid: u32,
        anchor: Option<[i32; 2]>,
        cursor: Option<[i32; 2]>,
    ) -> HoverDecision {
        if let Some(active) = &mut self.active {
            if active.uid == uid {
                if cursor.is_some() {
                    active.cursor = cursor;
                }
                active.away_since = None;
                return HoverDecision::Ignore;
            }
            let leave_uid = active.uid;
            self.active = None;
            self.candidate = Some(HoverCandidate {
                uid,
                anchor,
                cursor,
            });
            return HoverDecision::ArmDwell {
                uid,
                leave_uid: Some(leave_uid),
            };
        }
        if let Some(cand) = &mut self.candidate
            && cand.uid == uid
        {
            cand.anchor = anchor;
            if cursor.is_some() {
                cand.cursor = cursor;
            }
            return HoverDecision::Ignore;
        }
        self.candidate = Some(HoverCandidate {
            uid,
            anchor,
            cursor,
        });
        HoverDecision::ArmDwell {
            uid,
            leave_uid: None,
        }
    }

    fn on_dwell_timer(&mut self, still_over_icon: bool, now: Instant) -> HoverDecision {
        let Some(cand) = self.candidate.take() else {
            return HoverDecision::CancelTimers;
        };
        if still_over_icon {
            self.active = Some(ActiveHover {
                uid: cand.uid,
                cursor: cand.cursor,
                dispatched_at: now,
                saw_popup: false,
                away_since: None,
            });
            HoverDecision::DispatchHover {
                uid: cand.uid,
                anchor: cand.anchor,
            }
        } else {
            HoverDecision::CancelTimers
        }
    }

    fn on_leave_poll(
        &mut self,
        zone: HoverPointerZone,
        popup_visible: bool,
        now: Instant,
    ) -> (HoverDecision, TooltipPollEffect) {
        let Some(active) = &mut self.active else {
            return (HoverDecision::CancelTimers, TooltipPollEffect::None);
        };

        let tip_effect = if popup_visible {
            active.saw_popup = true;
            TooltipPollEffect::Suppress(active.uid)
        } else if !active.saw_popup
            && now.saturating_duration_since(active.dispatched_at) >= HOVER_FLYOUT_PROBE_TIMEOUT
        {
            TooltipPollEffect::RestoreProbeExpired(active.uid)
        } else {
            TooltipPollEffect::None
        };

        match zone {
            HoverPointerZone::Icon | HoverPointerZone::Popup => {
                active.away_since = None;
                (HoverDecision::Ignore, tip_effect)
            }
            HoverPointerZone::Bridge => {
                let since = *active.away_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= HOVER_BRIDGE_GRACE {
                    let uid = self.active.take().expect("active hover").uid;
                    (
                        HoverDecision::DispatchLeave { uid },
                        TooltipPollEffect::None,
                    )
                } else {
                    (HoverDecision::Ignore, tip_effect)
                }
            }
            HoverPointerZone::Outside => {
                if !popup_visible {
                    let uid = self.active.take().expect("active hover").uid;
                    return (
                        HoverDecision::DispatchLeave { uid },
                        TooltipPollEffect::None,
                    );
                }
                let since = *active.away_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= HOVER_OUTSIDE_POPUP_GRACE {
                    let uid = self.active.take().expect("active hover").uid;
                    (
                        HoverDecision::DispatchLeave { uid },
                        TooltipPollEffect::None,
                    )
                } else {
                    (HoverDecision::Ignore, tip_effect)
                }
            }
        }
    }

    fn on_click(&mut self) -> bool {
        self.candidate.take().is_some() | self.active.take().is_some()
    }
}

static HOVER_MACHINE: Mutex<TrayHoverStateMachine> = Mutex::new(TrayHoverStateMachine {
    candidate: None,
    active: None,
});

#[derive(Default)]
struct TooltipSuppression {
    /// Stable keys of mirrored tray icons observed opening a remote hover flyout.
    flyout_keys: HashSet<String>,
    /// Currently suppressed mirrored tray icon `uID` whose `NIF_TIP` is cleared to `""`.
    suppressed_uid: Option<u32>,
}

static TOOLTIP_SUPPRESSION: Mutex<Option<TooltipSuppression>> = Mutex::new(None);

fn system_hover_dwell_ms() -> u32 {
    let mut ms = 400u32;
    // SAFETY: reads OS mouse hover threshold (`SPI_GETMOUSEHOVERTIME`) into stack u32.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEHOVERTIME,
            0,
            Some((&raw mut ms).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    // Trigger slightly earlier than Explorer's native tooltip threshold (~400 ms)
    // so remote hover flyouts can arrive and suppress `NIF_TIP` before Explorer
    // renders a competing tooltip bubble, while still ignoring casual pass-throughs.
    ms.clamp(180, 280)
}

fn point_within_hover_fallback(
    cursor: [i32; 2],
    last_move: Option<[i32; 2]>,
    over_shell_tray: bool,
) -> bool {
    const FALLBACK_RADIUS_PX: i32 = 28;
    over_shell_tray
        && last_move.is_some_and(|[lx, ly]| {
            (cursor[0] - lx).abs() <= FALLBACK_RADIUS_PX
                && (cursor[1] - ly).abs() <= FALLBACK_RADIUS_PX
        })
}

fn cursor_is_over_shell_tray(pt: POINT) -> bool {
    // SAFETY: read-only root window class check under current pointer position.
    unsafe {
        let hit = WindowFromPoint(pt);
        if hit.0.is_null() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        let check = if root.0.is_null() { hit } else { root };
        let mut buf = [0u16; 64];
        let len = GetClassNameW(check, &mut buf);
        if len <= 0 {
            return false;
        }
        let cls = String::from_utf16_lossy(&buf[..len as usize]);
        matches!(
            cls.as_str(),
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "TopLevelWindowForOverflowXamlIsland"
                | "NotifyIconOverflowWindow"
        )
    }
}

fn mirrored_icon_rect(hwnd: HWND, uid: u32, last_move: Option<[i32; 2]>) -> Option<[i32; 4]> {
    let ident = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: uid,
        guidItem: Default::default(),
    };
    const TOL: i32 = 12;
    // SAFETY: read-only Shell query for our own mirrored tray icon rect.
    if let Ok(rect) = unsafe { Shell_NotifyIconGetRect(&ident) }
        && rect.right > rect.left
        && rect.bottom > rect.top
    {
        let last_near_rect = last_move.is_none_or(|[lx, ly]| {
            lx >= rect.left - TOL
                && lx <= rect.right + TOL
                && ly >= rect.top - TOL
                && ly <= rect.bottom + TOL
        });
        if last_near_rect {
            return Some([rect.left, rect.top, rect.right, rect.bottom]);
        }
    }
    last_move.map(|[lx, ly]| [lx - 20, ly - 20, lx + 20, ly + 20])
}

fn cursor_is_over_icon(hwnd: HWND, uid: u32, last_move: Option<[i32; 2]>) -> bool {
    let mut pt = POINT::default();
    // SAFETY: reads current physical pointer coordinates.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    let ident = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: uid,
        guidItem: Default::default(),
    };
    const TOL: i32 = 6;
    // SAFETY: read-only Shell query for our own mirrored tray icon rect.
    if let Ok(rect) = unsafe { Shell_NotifyIconGetRect(&ident) }
        && rect.right > rect.left
        && rect.bottom > rect.top
    {
        if pt.x >= rect.left - TOL
            && pt.x <= rect.right + TOL
            && pt.y >= rect.top - TOL
            && pt.y <= rect.bottom + TOL
        {
            return true;
        }
        // If the icon lives inside Windows 11's overflow flyout, Shell_NotifyIconGetRect
        // returns the taskbar chevron rect rather than the flyout tile rect; accept
        // cursor proximity to the last WM_MOUSEMOVE delivered on the overflow surface.
        let last_in_rect = last_move.is_some_and(|[lx, ly]| {
            lx >= rect.left - TOL
                && lx <= rect.right + TOL
                && ly >= rect.top - TOL
                && ly <= rect.bottom + TOL
        });
        if !last_in_rect {
            return point_within_hover_fallback(
                [pt.x, pt.y],
                last_move,
                cursor_is_over_shell_tray(pt),
            );
        }
        return false;
    }
    point_within_hover_fallback([pt.x, pt.y], last_move, cursor_is_over_shell_tray(pt))
}

/// Checks whether physical point `pt` lies inside the convex trapezoid corridor
/// bridging the gap between a taskbar tray icon and its hover flyout on any of
/// the four taskbar edges (bottom, top, left, right). Horizontal sweeps onto
/// adjacent taskbar icons stay strictly outside this bridge.
fn point_in_icon_popup_bridge(pt: [i32; 2], icon_rect: [i32; 4], popup_rect: [i32; 4]) -> bool {
    let [px, py] = pt;
    let [il, it, ir, ib] = icon_rect;
    let [pl, pt_y, pr, pb] = popup_rect;
    if ir <= il || ib <= it || pr <= pl || pb <= pt_y {
        return false;
    }
    const ICON_PAD: i32 = 8;
    const EDGE_PAD: i32 = 4;

    // Popup above icon (standard bottom taskbar or overflow flyout)
    if pt_y < it && pb <= ib {
        let gap_top = pb.min(it) - EDGE_PAD;
        let gap_bottom = it + EDGE_PAD;
        if py >= gap_top && py <= gap_bottom {
            let span = i64::from((gap_bottom - gap_top).max(1));
            let t = i64::from(gap_bottom - py);
            let i_lo = i64::from(il - ICON_PAD);
            let i_hi = i64::from(ir + ICON_PAD);
            let left = i_lo + (i64::from(pl) - i_lo) * t / span;
            let right = i_hi + (i64::from(pr) - i_hi) * t / span;
            return i64::from(px) >= left.min(right) && i64::from(px) <= left.max(right);
        }
    }

    // Popup below icon (top taskbar)
    if pb > ib && pt_y >= it {
        let gap_top = ib - EDGE_PAD;
        let gap_bottom = pt_y.max(ib) + EDGE_PAD;
        if py >= gap_top && py <= gap_bottom {
            let span = i64::from((gap_bottom - gap_top).max(1));
            let t = i64::from(py - gap_top);
            let i_lo = i64::from(il - ICON_PAD);
            let i_hi = i64::from(ir + ICON_PAD);
            let left = i_lo + (i64::from(pl) - i_lo) * t / span;
            let right = i_hi + (i64::from(pr) - i_hi) * t / span;
            return i64::from(px) >= left.min(right) && i64::from(px) <= left.max(right);
        }
    }

    // Popup left of icon (right-edge vertical taskbar on Win10)
    if pl < il && pr <= ir {
        let gap_left = pr.min(il) - EDGE_PAD;
        let gap_right = il + EDGE_PAD;
        if px >= gap_left && px <= gap_right {
            let span = i64::from((gap_right - gap_left).max(1));
            let t = i64::from(gap_right - px);
            let i_lo = i64::from(it - ICON_PAD);
            let i_hi = i64::from(ib + ICON_PAD);
            let top = i_lo + (i64::from(pt_y) - i_lo) * t / span;
            let bottom = i_hi + (i64::from(pb) - i_hi) * t / span;
            return i64::from(py) >= top.min(bottom) && i64::from(py) <= top.max(bottom);
        }
    }

    // Popup right of icon (left-edge vertical taskbar on Win10)
    if pr > ir && pl >= il {
        let gap_left = ir - EDGE_PAD;
        let gap_right = pl.max(ir) + EDGE_PAD;
        if px >= gap_left && px <= gap_right {
            let span = i64::from((gap_right - gap_left).max(1));
            let t = i64::from(px - gap_left);
            let i_lo = i64::from(it - ICON_PAD);
            let i_hi = i64::from(ib + ICON_PAD);
            let top = i_lo + (i64::from(pt_y) - i_lo) * t / span;
            let bottom = i_hi + (i64::from(pb) - i_hi) * t / span;
            return i64::from(py) >= top.min(bottom) && i64::from(py) <= top.max(bottom);
        }
    }

    false
}

fn classify_hover_pointer(
    cursor: Option<[i32; 2]>,
    over_icon: bool,
    icon_rect: Option<[i32; 4]>,
    popups: &[anyremote_debug_client::ActiveTransientPopup],
) -> (HoverPointerZone, bool) {
    let hover_popups: Vec<&anyremote_debug_client::ActiveTransientPopup> =
        popups.iter().filter(|p| p.no_activate).collect();
    let popup_visible = !hover_popups.is_empty();
    if over_icon {
        return (HoverPointerZone::Icon, popup_visible);
    }
    if hover_popups.iter().any(|p| p.contains_point) {
        return (HoverPointerZone::Popup, true);
    }
    if let (Some(pt), Some(ir)) = (cursor, icon_rect)
        && hover_popups
            .iter()
            .any(|p| point_in_icon_popup_bridge(pt, ir, p.rect))
    {
        return (HoverPointerZone::Bridge, true);
    }
    (HoverPointerZone::Outside, popup_visible)
}

fn uid_stable_key(uid: u32) -> Option<String> {
    let guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref()?.by_uid.get(&uid).cloned()
}

fn uid_tooltip(uid: u32) -> Option<String> {
    let guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
    let reg = guard.as_ref()?;
    let key = reg.by_uid.get(&uid)?;
    reg.by_key
        .get(key)
        .map(|entry| entry.desired.tooltip.clone())
}

fn is_known_flyout_uid(uid: u32) -> bool {
    let Some(key) = uid_stable_key(uid) else {
        return false;
    };
    let guard = TOOLTIP_SUPPRESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.as_ref().is_some_and(|s| s.flyout_keys.contains(&key))
}

fn is_tooltip_suppressed(uid: u32) -> bool {
    let guard = TOOLTIP_SUPPRESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|s| s.suppressed_uid == Some(uid))
}

fn suppress_tooltip_for_uid(hwnd: HWND, uid: u32, mark_flyout_key: bool) {
    let key = mark_flyout_key.then(|| uid_stable_key(uid)).flatten();
    let (prev_to_restore, should_clear) = {
        let mut guard = TOOLTIP_SUPPRESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let state = guard.get_or_insert_with(TooltipSuppression::default);
        if let Some(k) = key {
            state.flyout_keys.insert(k);
        }
        if state.suppressed_uid == Some(uid) {
            (None, false)
        } else {
            let prev = state.suppressed_uid.replace(uid);
            (prev, true)
        }
    };
    if let Some(prev_uid) = prev_to_restore
        && let Some(tip) = uid_tooltip(prev_uid)
    {
        shell_modify_icon(hwnd, prev_uid, None, Some(&tip));
    }
    if should_clear {
        shell_modify_icon(hwnd, uid, None, Some(""));
    }
}

fn restore_suppressed_tooltip(hwnd: HWND, forget_flyout_uid: Option<u32>) {
    let forget_key = forget_flyout_uid.and_then(uid_stable_key);
    let uid_to_restore = {
        let mut guard = TOOLTIP_SUPPRESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            if let Some(k) = forget_key {
                state.flyout_keys.remove(&k);
            }
            state.suppressed_uid.take()
        } else {
            None
        }
    };
    if let Some(uid) = uid_to_restore
        && let Some(tip) = uid_tooltip(uid)
    {
        shell_modify_icon(hwnd, uid, None, Some(&tip));
    }
}

#[derive(Debug, Default)]
struct TrayClickStateMachine {
    pending_primary: Option<(u32, Option<[i32; 2]>)>,
    suppressed_up: Option<(u32, Instant)>,
}

#[derive(Debug, PartialEq, Eq)]
enum ClickDecision {
    Ignore,
    ArmPrimaryTimer,
    Dispatch {
        uid: u32,
        action: TrayIconAction,
        click_pos: Option<[i32; 2]>,
        cancel_timer: bool,
    },
    FlushAndArm {
        flushed_uid: u32,
        flushed_pos: Option<[i32; 2]>,
    },
}

impl TrayClickStateMachine {
    fn on_mouse(
        &mut self,
        uid: u32,
        mouse_msg: u32,
        click_pos: Option<[i32; 2]>,
        now: Instant,
    ) -> ClickDecision {
        match mouse_msg {
            WM_RBUTTONUP => {
                let cancel_timer = self.pending_primary.take().is_some();
                ClickDecision::Dispatch {
                    uid,
                    action: TrayIconAction::ContextClick,
                    click_pos,
                    cancel_timer,
                }
            }
            WM_LBUTTONDBLCLK => {
                let cancel_timer = self.pending_primary.take().is_some();
                self.suppressed_up = Some((uid, now));
                ClickDecision::Dispatch {
                    uid,
                    action: TrayIconAction::DoubleClick,
                    click_pos,
                    cancel_timer,
                }
            }
            WM_LBUTTONUP => {
                if let Some((sup_uid, at)) = self.suppressed_up {
                    self.suppressed_up = None;
                    if sup_uid == uid
                        && now.saturating_duration_since(at) < SUPPRESS_DBLCLICK_UP_WINDOW
                    {
                        return ClickDecision::Ignore;
                    }
                }
                if let Some((prev_uid, prev_pos)) = self.pending_primary.replace((uid, click_pos))
                    && prev_uid != uid
                {
                    return ClickDecision::FlushAndArm {
                        flushed_uid: prev_uid,
                        flushed_pos: prev_pos,
                    };
                }
                ClickDecision::ArmPrimaryTimer
            }
            _ => ClickDecision::Ignore,
        }
    }

    fn on_timer(&mut self) -> Option<(u32, Option<[i32; 2]>)> {
        self.pending_primary.take()
    }
}

static CLICK_MACHINE: Mutex<TrayClickStateMachine> = Mutex::new(TrayClickStateMachine {
    pending_primary: None,
    suppressed_up: None,
});

fn double_click_coalesce_ms() -> u32 {
    // SAFETY: read-only OS user double-click threshold query.
    let sys = unsafe { GetDoubleClickTime() };
    sys.clamp(180, 260)
}

#[derive(Clone, PartialEq, Eq)]
struct DesiredTray {
    stable_key: String,
    uid_seed: u32,
    token: String,
    tooltip: String,
    icon_url: Option<String>,
    icon_frame_key: Option<u64>,
    icon_blank: bool,
}

struct OwnedIcon(isize);

impl OwnedIcon {
    fn from_image(img: &Image<'_>) -> Option<Self> {
        let width = img.width();
        let height = img.height();
        let rgba = img.rgba();
        let pixel_count = (width as usize).checked_mul(height as usize)?;
        if width == 0 || height == 0 || rgba.len() < pixel_count.checked_mul(4)? {
            return None;
        }

        let header = BITMAPV5HEADER {
            bV5Size: size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: width as i32,
            bV5Height: -(height as i32), // top-down DIB
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5RedMask: 0x00FF_0000,
            bV5GreenMask: 0x0000_FF00,
            bV5BlueMask: 0x0000_00FF,
            bV5AlphaMask: 0xFF00_0000,
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: allocates a 32bpp top-down DIB section and returns a valid pixel buffer pointer.
        let color_bmp = unsafe {
            CreateDIBSection(
                None,
                (&raw const header).cast::<BITMAPINFO>(),
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .ok()?
        };
        if bits.is_null() {
            // SAFETY: frees newly created GDI bitmap on unexpected null buffer.
            let _ = unsafe { DeleteObject(color_bmp.into()) };
            return None;
        }

        // SAFETY: `bits` points to `pixel_count * 4` writable bytes owned by `color_bmp`.
        let dst = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), pixel_count * 4) };
        for (src_px, dst_px) in rgba[..pixel_count * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }

        // Build an exact 1bpp AND mask (WORD-aligned rows, MSB-first, 1 = transparent,
        // 0 = opaque). When every pixel in `hbmColor` has `alpha == 0` (such as an
        // all-transparent blank blink frame), Win32 `CreateIconIndirect` treats the
        // color bitmap as legacy RGBX and relies on `hbmMask`; a zeroed mask would
        // render an opaque black square instead of transparency.
        let mask_stride = (width as usize).div_ceil(16) * 2;
        let mut mask_bits = vec![0u8; mask_stride * height as usize];
        for y in 0..height as usize {
            let row_off = y * mask_stride;
            for x in 0..width as usize {
                let alpha = rgba[(y * width as usize + x) * 4 + 3];
                if alpha == 0 {
                    mask_bits[row_off + (x >> 3)] |= 0x80 >> (x & 7);
                }
            }
        }
        // SAFETY: allocates a 1bpp monochrome AND mask bitmap from WORD-aligned `mask_bits`.
        let mask_bmp = unsafe {
            CreateBitmap(
                width as i32,
                height as i32,
                1,
                1,
                Some(mask_bits.as_ptr().cast()),
            )
        };
        if mask_bmp.is_invalid() {
            // SAFETY: releases `color_bmp` before returning on failure.
            let _ = unsafe { DeleteObject(color_bmp.into()) };
            return None;
        }

        let info = ICONINFO {
            fIcon: TRUE,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        // SAFETY: `CreateIconIndirect` copies both bitmaps into a new independent `HICON`.
        let hicon = unsafe { CreateIconIndirect(&info) }.ok();
        // SAFETY: both temporary GDI bitmaps are owned by this function and no longer needed.
        unsafe {
            let _ = DeleteObject(mask_bmp.into());
            let _ = DeleteObject(color_bmp.into());
        }

        let hicon = hicon?;
        if hicon.is_invalid() {
            return None;
        }
        Some(Self(hicon.0 as isize))
    }

    fn raw(&self) -> HICON {
        HICON(self.0 as *mut c_void)
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: destroys owned `HICON` created via `CreateIconIndirect` once.
            let _ = unsafe { DestroyIcon(self.raw()) };
        }
    }
}

struct ActiveTray {
    uid: u32,
    /// Fallback/unkeyed `HICON` used when the host omits `icon_frame_key`.
    icon: OwnedIcon,
    /// Bounded LRU of decoded `HICON`s keyed by `icon_frame_key` so dynamic
    /// animations (blank-blink, two-frame swaps, spinners) switch handles with
    /// zero PNG decoding or GDI reallocation.
    icon_cache: VecDeque<(u64, OwnedIcon)>,
    desired: DesiredTray,
}

impl ActiveTray {
    fn touch_cached_raw(&mut self, key: u64) -> Option<isize> {
        let pos = self.icon_cache.iter().position(|(k, _)| *k == key)?;
        let entry = self.icon_cache.remove(pos)?;
        let raw = entry.1.0;
        self.icon_cache.push_back(entry);
        Some(raw)
    }

    fn insert_cached(&mut self, key: u64, owned: OwnedIcon) -> (isize, Option<OwnedIcon>) {
        let raw = owned.0;
        let evicted = if let Some(pos) = self.icon_cache.iter().position(|(k, _)| *k == key) {
            self.icon_cache.remove(pos).map(|(_, old)| old)
        } else if self.icon_cache.len() >= ICON_CACHE_PER_TRAY {
            self.icon_cache.pop_front().map(|(_, old)| old)
        } else {
            None
        };
        self.icon_cache.push_back((key, owned));
        (raw, evicted)
    }

    fn visible_raw(&self) -> isize {
        if let Some(key) = self.desired.icon_frame_key
            && let Some((_, owned)) = self.icon_cache.iter().find(|(k, _)| *k == key)
        {
            return owned.0;
        }
        self.icon.0
    }
}

#[derive(Default)]
struct TrayRegistry {
    by_key: HashMap<String, ActiveTray>,
    by_uid: HashMap<u32, String>,
}

static MIRRORED_TRAYS: Mutex<Option<TrayRegistry>> = Mutex::new(None);
static BLANK_ICON: Mutex<Option<OwnedIcon>> = Mutex::new(None);
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

fn ensure_blank_icon_raw() -> Option<HICON> {
    let mut guard = BLANK_ICON.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let blank = Image::new_owned(vec![0u8; 16 * 16 * 4], 16, 16);
        *guard = OwnedIcon::from_image(&blank);
    }
    guard.as_ref().map(OwnedIcon::raw)
}

/// Deterministic Win32 `NOTIFYICONDATAW.uID` in `0x4000_0000..=0x7FFF_FFFF`
/// derived from `(backend_id, source_id)` so Windows 11 preserves pinned
/// taskbar positions across restarts, upgrades, and reconnects.
pub(crate) fn stable_tray_uid(backend_id: &str, source_id: &str) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(b"anyremote-mirrored-tray-uid-v1:");
    hasher.update(backend_id.as_bytes());
    hasher.update(b":");
    hasher.update(source_id.as_bytes());
    let digest = hasher.finalize();
    let raw = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    MIRRORED_UID_BASE | (raw & MIRRORED_UID_MASK)
}

fn allocate_stable_uid(seed: u32, used: &HashSet<u32>) -> u32 {
    let mut offset = seed & MIRRORED_UID_MASK;
    loop {
        let candidate = MIRRORED_UID_BASE | offset;
        if !used.contains(&candidate) {
            return candidate;
        }
        offset = offset.wrapping_add(1) & MIRRORED_UID_MASK;
    }
}

fn format_tooltip(icon: &RemoteTrayIcon, remote_name: &str) -> String {
    format_tooltip_for_locale(icon, remote_name, anyremote_debug_client::ui_locale())
}

fn format_tooltip_for_locale(
    icon: &RemoteTrayIcon,
    remote_name: &str,
    locale: anyremote_debug_client::UiLocale,
) -> String {
    let title = icon.title.trim();
    match locale {
        anyremote_debug_client::UiLocale::ZhCn => {
            if title.is_empty() {
                format!("远端托盘图标（{remote_name}）")
            } else {
                format!("{title}（远端 · {remote_name}）")
            }
        }
        anyremote_debug_client::UiLocale::En => {
            if title.is_empty() {
                format!("Remote tray icon ({remote_name})")
            } else {
                format!("{title} (Remote · {remote_name})")
            }
        }
    }
}

fn fill_tip(buf: &mut [u16; 128], tooltip: &str) {
    buf.fill(0);
    for (slot, unit) in buf.iter_mut().take(127).zip(tooltip.encode_utf16()) {
        *slot = unit;
    }
}

fn make_notify_data(hwnd: HWND, uid: u32) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: uid,
        ..Default::default()
    }
}

fn shell_add_icon(hwnd: HWND, uid: u32, hicon: HICON, tooltip: &str) -> bool {
    let mut nid = make_notify_data(hwnd, uid);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_MIRRORED_TRAY;
    nid.hIcon = hicon;
    fill_tip(&mut nid.szTip, tooltip);
    // SAFETY: `hwnd` and `hicon` are live owned Win32 handles; `nid.cbSize` is exact.
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool()
}

fn shell_modify_icon(hwnd: HWND, uid: u32, hicon: Option<HICON>, tooltip: Option<&str>) {
    let mut nid = make_notify_data(hwnd, uid);
    if let Some(icon) = hicon {
        nid.uFlags |= NIF_ICON;
        nid.hIcon = icon;
    }
    if let Some(tip) = tooltip {
        nid.uFlags |= NIF_TIP;
        fill_tip(&mut nid.szTip, tip);
    }
    if nid.uFlags.0 != 0 {
        // SAFETY: `hwnd` and optional `hicon` are live owned Win32 handles.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }
}

fn shell_delete_icon(hwnd: HWND, uid: u32) {
    let nid = make_notify_data(hwnd, uid);
    // SAFETY: removes the previously registered `(hwnd, uid)` notification icon.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn ensure_host_window() -> Option<HWND> {
    let existing = HOST_HWND.load(Ordering::Acquire);
    if existing != 0 {
        return Some(HWND(existing as *mut c_void));
    }

    // SAFETY: registers a private hidden tool window on the Tauri main UI thread
    // to own mirrored `Shell_NotifyIconW` icons and receive click & `TaskbarCreated` messages.
    unsafe {
        let hmod = GetModuleHandleW(None).ok()?;
        let hinstance = HINSTANCE(hmod.0);
        let class_name = w!("AnyRemoteMirroredTrayHost");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mirrored_tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class_name,
            w!(""),
            WS_OVERLAPPED,
            CW_USEDEFAULT,
            0,
            CW_USEDEFAULT,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()?;
        if hwnd.is_invalid() {
            return None;
        }

        let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_msg != 0 {
            TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Release);
            let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_msg, MSGFLT_ALLOW, None);
        }
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
        Some(hwnd)
    }
}

fn spawn_uid_activation(uid: u32, action: TrayIconAction, click_pos: Option<[i32; 2]>) {
    let token = {
        let guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|reg| {
            let key = reg.by_uid.get(&uid)?;
            reg.by_key.get(key).map(|entry| entry.desired.token.clone())
        })
    };
    if let (Some(handle), Some(tok)) = (APP_HANDLE.get().cloned(), token) {
        tauri::async_runtime::spawn(async move {
            if let Err(error) = dispatch_tray_activation(handle, tok, action, click_pos).await {
                diagnostic!("Remote tray activation failed: {error}");
            }
        });
    }
}

/// Opens and focuses a remote window discovered asynchronously after a user
/// activation intent (such as clicking an item in a mirrored tray menu).
pub(crate) fn open_window_from_intent(window_token: String, is_popup: bool) {
    if let Some(handle) = APP_HANDLE.get().cloned() {
        tauri::async_runtime::spawn(async move {
            if let Err(error) = crate::host::open_tray_window(handle, window_token, is_popup).await
            {
                diagnostic!("Deferred activation window open failed: {error}");
            }
        });
    }
}

fn mirrored_icon_anchor(hwnd: HWND, uid: u32) -> Option<[i32; 2]> {
    let mut pt = POINT::default();
    // SAFETY: reads current physical pointer coordinates as fallback and flyout sanity check.
    let cursor = unsafe { GetCursorPos(&mut pt) }.ok().map(|()| [pt.x, pt.y]);
    let ident = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: uid,
        guidItem: Default::default(),
    };
    const TOL: i32 = 12;
    // SAFETY: read-only Shell query for our own mirrored tray icon's bounding rect.
    if let Ok(rect) = unsafe { Shell_NotifyIconGetRect(&ident) }
        && rect.right > rect.left
        && rect.bottom > rect.top
        && cursor.is_none_or(|[cx, cy]| {
            cx >= rect.left - TOL
                && cx <= rect.right + TOL
                && cy >= rect.top - TOL
                && cy <= rect.bottom + TOL
        })
    {
        return Some([(rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2]);
    }
    cursor
}

unsafe extern "system" fn mirrored_tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && wparam.0 == PRIMARY_CLICK_TIMER_ID {
        // SAFETY: cancels our private one-shot double-click coalesce timer on this HWND.
        unsafe {
            let _ = KillTimer(Some(hwnd), PRIMARY_CLICK_TIMER_ID);
        }
        let fired = {
            let mut machine = CLICK_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
            machine.on_timer()
        };
        if let Some((uid, click_pos)) = fired {
            spawn_uid_activation(uid, TrayIconAction::PrimaryClick, click_pos);
        }
        return LRESULT(0);
    }

    if msg == WM_TIMER && wparam.0 == HOVER_DWELL_TIMER_ID {
        // SAFETY: cancels our private one-shot hover dwell timer on this HWND.
        unsafe {
            let _ = KillTimer(Some(hwnd), HOVER_DWELL_TIMER_ID);
        }
        let candidate = {
            let machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
            machine.candidate.map(|cand| (cand.uid, cand.cursor))
        };
        let still_over =
            candidate.is_some_and(|(uid, last_move)| cursor_is_over_icon(hwnd, uid, last_move));
        let decision = {
            let mut machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
            machine.on_dwell_timer(still_over, Instant::now())
        };
        match decision {
            HoverDecision::DispatchHover { uid, anchor } => {
                if is_known_flyout_uid(uid) {
                    suppress_tooltip_for_uid(hwnd, uid, false);
                }
                anyremote_debug_client::log_diagnostic(&format!(
                    "tray_hover_dispatch uid=0x{uid:08x} anchor={anchor:?}"
                ));
                spawn_uid_activation(uid, TrayIconAction::Hover, anchor);
                // SAFETY: arms leave check timer only while a tray icon hover is active.
                unsafe {
                    let _ = SetTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID, HOVER_LEAVE_POLL_MS, None);
                }
            }
            HoverDecision::CancelTimers => {
                restore_suppressed_tooltip(hwnd, None);
                if let Some((uid, last_move)) = candidate {
                    anyremote_debug_client::log_diagnostic(&format!(
                        "tray_hover_dwell_cancelled uid=0x{uid:08x} last_move={last_move:?}"
                    ));
                }
                // SAFETY: stops leave check timer when hover dwell was cancelled.
                unsafe {
                    let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
                }
            }
            _ => {}
        }
        return LRESULT(0);
    }

    if msg == WM_TIMER && wparam.0 == HOVER_LEAVE_TIMER_ID {
        let active = {
            let machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
            machine.active.map(|a| (a.uid, a.cursor))
        };
        let (zone, popup_visible) = if let Some((uid, last_move)) = active {
            let mut pt = POINT::default();
            // SAFETY: reads current physical pointer coordinates for hover-leave classification.
            let cursor = unsafe { GetCursorPos(&mut pt) }.ok().map(|()| [pt.x, pt.y]);
            let over_icon = cursor_is_over_icon(hwnd, uid, last_move);
            let icon_rect = mirrored_icon_rect(hwnd, uid, last_move);
            let popups = cursor
                .map(anyremote_debug_client::inspect_visible_transient_popups)
                .unwrap_or_default();
            classify_hover_pointer(cursor, over_icon, icon_rect, &popups)
        } else {
            (HoverPointerZone::Outside, false)
        };
        let (decision, tip_effect) = {
            let mut machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
            machine.on_leave_poll(zone, popup_visible, Instant::now())
        };
        match tip_effect {
            TooltipPollEffect::None => {}
            TooltipPollEffect::Suppress(uid) => suppress_tooltip_for_uid(hwnd, uid, true),
            TooltipPollEffect::RestoreProbeExpired(uid) => {
                restore_suppressed_tooltip(hwnd, Some(uid));
            }
        }
        match decision {
            HoverDecision::DispatchLeave { uid } => {
                // SAFETY: stops leave check timer now that pointer exited both icon and flyout.
                unsafe {
                    let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
                }
                restore_suppressed_tooltip(hwnd, None);
                spawn_uid_activation(uid, TrayIconAction::HoverLeave, None);
            }
            HoverDecision::CancelTimers => {
                // SAFETY: stops leave check timer when no hover is active.
                unsafe {
                    let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
                }
                restore_suppressed_tooltip(hwnd, None);
            }
            _ => {}
        }
        return LRESULT(0);
    }

    if msg == WM_MIRRORED_TRAY {
        let uid = wparam.0 as u32;
        let mouse_msg = (lparam.0 & 0xFFFF) as u32;
        if mouse_msg == WM_MOUSEMOVE {
            let mut pt = POINT::default();
            // SAFETY: reads current physical pointer coordinates for overflow hover fallback.
            let cursor = unsafe { GetCursorPos(&mut pt) }.ok().map(|()| [pt.x, pt.y]);
            let anchor = mirrored_icon_anchor(hwnd, uid);
            let decision = {
                let mut machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
                machine.on_move(uid, anchor, cursor)
            };
            if let HoverDecision::ArmDwell {
                uid: next_uid,
                leave_uid,
            } = decision
            {
                if let Some(old_uid) = leave_uid {
                    restore_suppressed_tooltip(hwnd, None);
                    spawn_uid_activation(old_uid, TrayIconAction::HoverLeave, None);
                }
                if is_known_flyout_uid(next_uid) {
                    suppress_tooltip_for_uid(hwnd, next_uid, false);
                }
                // SAFETY: arms OS-configured hover dwell timer on this private tray host HWND.
                unsafe {
                    let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
                    let _ = SetTimer(
                        Some(hwnd),
                        HOVER_DWELL_TIMER_ID,
                        system_hover_dwell_ms(),
                        None,
                    );
                }
            }
            return LRESULT(0);
        }
        if matches!(mouse_msg, WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONUP) {
            let had_hover = {
                let mut machine = HOVER_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
                machine.on_click()
            };
            if had_hover {
                // SAFETY: cancels pending hover timers so clicks take priority cleanly.
                unsafe {
                    let _ = KillTimer(Some(hwnd), HOVER_DWELL_TIMER_ID);
                    let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
                }
            }
            restore_suppressed_tooltip(hwnd, None);
            let restore_icon = {
                let guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
                guard.as_ref().and_then(|reg| {
                    let key = reg.by_uid.get(&uid)?;
                    let entry = reg.by_key.get(key)?;
                    entry.desired.icon_blank.then(|| entry.visible_raw())
                })
            };
            if let Some(raw_icon) = restore_icon {
                shell_modify_icon(hwnd, uid, Some(HICON(raw_icon as *mut c_void)), None);
            }
            let click_pos = mirrored_icon_anchor(hwnd, uid);
            let decision = {
                let mut machine = CLICK_MACHINE.lock().unwrap_or_else(|e| e.into_inner());
                machine.on_mouse(uid, mouse_msg, click_pos, Instant::now())
            };
            match decision {
                ClickDecision::Ignore => {}
                ClickDecision::ArmPrimaryTimer => {
                    // SAFETY: arms a bounded one-shot timer on this private tray host HWND.
                    unsafe {
                        let _ = SetTimer(
                            Some(hwnd),
                            PRIMARY_CLICK_TIMER_ID,
                            double_click_coalesce_ms(),
                            None,
                        );
                    }
                }
                ClickDecision::FlushAndArm {
                    flushed_uid,
                    flushed_pos,
                } => {
                    spawn_uid_activation(flushed_uid, TrayIconAction::PrimaryClick, flushed_pos);
                    // SAFETY: re-arms the coalesce timer for the newly clicked tray icon.
                    unsafe {
                        let _ = SetTimer(
                            Some(hwnd),
                            PRIMARY_CLICK_TIMER_ID,
                            double_click_coalesce_ms(),
                            None,
                        );
                    }
                }
                ClickDecision::Dispatch {
                    uid,
                    action,
                    click_pos,
                    cancel_timer,
                } => {
                    if cancel_timer {
                        // SAFETY: cancels the pending single-click coalesce timer.
                        unsafe {
                            let _ = KillTimer(Some(hwnd), PRIMARY_CLICK_TIMER_ID);
                        }
                    }
                    spawn_uid_activation(uid, action, click_pos);
                }
            }
        }
        return LRESULT(0);
    }

    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if taskbar_msg != 0 && msg == taskbar_msg {
        // Snapshot active icons before invoking Shell_NotifyIconW so the mutex is
        // never held across a Win32 Shell call. All mutations happen on this same
        // main thread, so every `HICON` handle remains live across this loop.
        let snapshot: Vec<(u32, isize, bool, String)> = {
            let guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .map(|reg| {
                    reg.by_key
                        .values()
                        .map(|a| {
                            (
                                a.uid,
                                a.visible_raw(),
                                a.desired.icon_blank,
                                a.desired.tooltip.clone(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let blank = snapshot
            .iter()
            .any(|(_, _, is_blank, _)| *is_blank)
            .then(ensure_blank_icon_raw)
            .flatten();
        for (uid, raw_icon, is_blank, tooltip) in snapshot {
            let hicon = if is_blank {
                blank.unwrap_or(HICON(raw_icon as *mut c_void))
            } else {
                HICON(raw_icon as *mut c_void)
            };
            let tip = if is_tooltip_suppressed(uid) {
                ""
            } else {
                tooltip.as_str()
            };
            let _ = shell_add_icon(hwnd, uid, hicon, tip);
        }
        return LRESULT(0);
    }

    // SAFETY: forwards unhandled window messages to the default Win32 procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Decodes the remote tray icon PNG without stamping a corner badge: notification
/// area icons are small and apps often encode their own status badges in the
/// bottom-right corner. Remote origin is shown in the hover tooltip instead.
pub(crate) fn decode_png_to_tray_icon(data_url: Option<&str>) -> Image<'static> {
    if let Some(url) = data_url
        && let Some(b64) = url.strip_prefix("data:image/png;base64,")
        && let Ok(bytes) = BASE64.decode(b64)
        && let Some(decoded) = decode_png_rgba(&bytes)
    {
        return decoded;
    }
    crate::icons::fallback()
}

fn decode_png_rgba(png_bytes: &[u8]) -> Option<Image<'static>> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    if buf_size == 0 || buf_size > 1024 * 1024 * 4 {
        return None;
    }
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if !(1..=512).contains(&info.width) || !(1..=512).contains(&info.height) {
        return None;
    }
    let pixel_count = (info.width as usize) * (info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            let needed = pixel_count * 4;
            if info.buffer_size() < needed {
                return None;
            }
            buf.truncate(needed);
            buf
        }
        png::ColorType::GrayscaleAlpha => {
            let needed = pixel_count * 2;
            if info.buffer_size() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[g, a] in buf[..needed].as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Rgb => {
            let needed = pixel_count * 3;
            if info.buffer_size() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[r, g, b] in buf[..needed].as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if info.buffer_size() < pixel_count {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in &buf[..pixel_count] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Some(Image::new_owned(rgba, info.width, info.height))
}

/// Must run on the Tauri main thread (`Host::publish_remote` schedules this there).
pub(crate) fn reconcile(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
    let Ok(snapshot) = app.state::<Host>().snapshot() else {
        return;
    };
    reconcile_directory(&snapshot);
}

fn reconcile_directory(snapshot: &Directory) {
    let in_desktop: HashSet<&str> = snapshot
        .displays
        .iter()
        .filter(|d| d.mapped)
        .map(|d| d.backend_id.as_str())
        .collect();
    let online_names: HashMap<&str, &str> = snapshot
        .backends
        .iter()
        .filter(|b| b.status == "online" && !in_desktop.contains(b.id.as_str()))
        .map(|b| (b.id.as_str(), b.name.as_str()))
        .collect();

    let mut desired_list: Vec<DesiredTray> = Vec::new();
    let mut desired_keys: HashSet<String> = HashSet::new();
    for icon in &snapshot.tray_icons {
        if !icon.mapped {
            continue;
        }
        let Some(&remote_name) = online_names.get(icon.backend_id.as_str()) else {
            continue;
        };
        let source = if icon.source_id.is_empty() {
            icon.id.as_str()
        } else {
            icon.source_id.as_str()
        };
        let stable_key = format!("{}:{source}", icon.backend_id);
        if !desired_keys.insert(stable_key.clone()) {
            continue;
        }
        desired_list.push(DesiredTray {
            uid_seed: stable_tray_uid(&icon.backend_id, source),
            stable_key,
            token: icon.id.clone(),
            tooltip: format_tooltip(icon, remote_name),
            icon_url: icon.icon_url.clone(),
            icon_frame_key: icon.icon_frame_key,
            icon_blank: icon.icon_blank,
        });
    }
    // Sort deterministically so any theoretical hash-collision probe stays stable.
    desired_list.sort_by(|a, b| a.stable_key.cmp(&b.stable_key));

    let hwnd = if desired_list.is_empty() {
        let raw = HOST_HWND.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        HWND(raw as *mut c_void)
    } else {
        let Some(hwnd) = ensure_host_window() else {
            diagnostic!("Cannot create hidden host window for mirrored remote tray icons");
            return;
        };
        hwnd
    };

    // 1. Remove icons no longer desired (delete from Shell outside the mutex).
    let removed: Vec<ActiveTray> = {
        let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
        let reg = guard.get_or_insert_with(TrayRegistry::default);
        let stale_keys: Vec<String> = reg
            .by_key
            .keys()
            .filter(|key| !desired_keys.contains(*key))
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(stale_keys.len());
        for key in stale_keys {
            if let Some(old) = reg.by_key.remove(&key) {
                reg.by_uid.remove(&old.uid);
                out.push(old);
            }
        }
        out
    };
    for old in removed {
        shell_delete_icon(hwnd, old.uid);
        drop(old);
    }

    // 2. Update existing icons or add newly mapped icons with deterministic `uID`.
    for meta in desired_list {
        enum Plan {
            Skip,
            ModifyCached {
                uid: u32,
                hicon: Option<HICON>,
                tip_changed: bool,
            },
            ModifyDecode {
                uid: u32,
                tip_changed: bool,
            },
            Add {
                uid: u32,
            },
        }

        let plan = {
            let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
            let reg = guard.get_or_insert_with(TrayRegistry::default);
            if let Some(prev) = reg.by_key.get_mut(&meta.stable_key) {
                let blank_changed = prev.desired.icon_blank != meta.icon_blank;
                let tip_changed = prev.desired.tooltip != meta.tooltip;
                let frame_changed = match (prev.desired.icon_frame_key, meta.icon_frame_key) {
                    (Some(a), Some(b)) => a != b,
                    (None, None) => prev.desired.icon_url != meta.icon_url,
                    _ => true,
                };
                prev.desired.token = meta.token.clone();
                if !blank_changed && !frame_changed && !tip_changed {
                    Plan::Skip
                } else if meta.icon_blank {
                    let hicon = blank_changed.then(ensure_blank_icon_raw).flatten();
                    prev.desired = meta.clone();
                    Plan::ModifyCached {
                        uid: prev.uid,
                        hicon,
                        tip_changed,
                    }
                } else if !frame_changed && !blank_changed {
                    prev.desired = meta.clone();
                    Plan::ModifyCached {
                        uid: prev.uid,
                        hicon: None,
                        tip_changed,
                    }
                } else if let Some(key) = meta.icon_frame_key
                    && let Some(raw) = prev.touch_cached_raw(key)
                {
                    prev.desired = meta.clone();
                    Plan::ModifyCached {
                        uid: prev.uid,
                        hicon: Some(HICON(raw as *mut c_void)),
                        tip_changed,
                    }
                } else if !frame_changed && blank_changed {
                    let raw = prev.visible_raw();
                    prev.desired = meta.clone();
                    Plan::ModifyCached {
                        uid: prev.uid,
                        hicon: Some(HICON(raw as *mut c_void)),
                        tip_changed,
                    }
                } else {
                    Plan::ModifyDecode {
                        uid: prev.uid,
                        tip_changed,
                    }
                }
            } else {
                let used: HashSet<u32> = reg.by_uid.keys().copied().collect();
                let uid = allocate_stable_uid(meta.uid_seed, &used);
                Plan::Add { uid }
            }
        };

        match plan {
            Plan::Skip => {}
            Plan::ModifyCached {
                uid,
                hicon,
                tip_changed,
            } => {
                let tip =
                    (tip_changed && !is_tooltip_suppressed(uid)).then_some(meta.tooltip.as_str());
                shell_modify_icon(hwnd, uid, hicon, tip);
            }
            Plan::ModifyDecode { uid, tip_changed } => {
                let img = decode_png_to_tray_icon(meta.icon_url.as_deref());
                let new_icon = OwnedIcon::from_image(&img);
                let hicon = new_icon.as_ref().map(OwnedIcon::raw);
                let tip =
                    (tip_changed && !is_tooltip_suppressed(uid)).then_some(meta.tooltip.as_str());
                shell_modify_icon(hwnd, uid, hicon, tip);
                let mut old_icon = None;
                {
                    let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(reg) = guard.as_mut()
                        && let Some(prev) = reg.by_key.get_mut(&meta.stable_key)
                    {
                        if let Some(replacement) = new_icon {
                            if let Some(key) = meta.icon_frame_key {
                                let (_, evicted) = prev.insert_cached(key, replacement);
                                old_icon = evicted;
                            } else {
                                old_icon = Some(std::mem::replace(&mut prev.icon, replacement));
                            }
                        }
                        prev.desired = meta;
                    }
                }
                drop(old_icon);
            }
            Plan::Add { uid } => {
                let img = decode_png_to_tray_icon(meta.icon_url.as_deref());
                let Some(owned_icon) = OwnedIcon::from_image(&img) else {
                    diagnostic!(
                        "Cannot create Win32 HICON for mirrored tray icon {}",
                        meta.stable_key
                    );
                    continue;
                };
                let initial_hicon = if meta.icon_blank {
                    ensure_blank_icon_raw().unwrap_or_else(|| owned_icon.raw())
                } else {
                    owned_icon.raw()
                };
                if !shell_add_icon(hwnd, uid, initial_hicon, &meta.tooltip) {
                    // Explorer may be restarting; retain state so `TaskbarCreated` registers it.
                    diagnostic!(
                        "Shell_NotifyIconW(NIM_ADD) deferred for mirrored tray icon {} (uid=0x{uid:08x})",
                        meta.stable_key
                    );
                }
                let mut icon_cache = VecDeque::new();
                let fallback_icon = if let Some(key) = meta.icon_frame_key {
                    let fallback = OwnedIcon::from_image(&crate::icons::fallback());
                    icon_cache.push_back((key, owned_icon));
                    fallback
                } else {
                    Some(owned_icon)
                };
                let Some(fallback_icon) = fallback_icon else {
                    continue;
                };
                let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
                let reg = guard.get_or_insert_with(TrayRegistry::default);
                reg.by_uid.insert(uid, meta.stable_key.clone());
                reg.by_key.insert(
                    meta.stable_key.clone(),
                    ActiveTray {
                        uid,
                        icon: fallback_icon,
                        icon_cache,
                        desired: meta,
                    },
                );
            }
        }
    }
}

pub(crate) fn remove_all(_app: &AppHandle) {
    let raw_hwnd = HOST_HWND.swap(0, Ordering::AcqRel);
    let removed: Vec<ActiveTray> = {
        let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .take()
            .map(|reg| reg.by_key.into_values().collect())
            .unwrap_or_default()
    };
    if raw_hwnd != 0 {
        let hwnd = HWND(raw_hwnd as *mut c_void);
        // SAFETY: cancels any active hover timers before destroying the tray host window.
        unsafe {
            let _ = KillTimer(Some(hwnd), HOVER_DWELL_TIMER_ID);
            let _ = KillTimer(Some(hwnd), HOVER_LEAVE_TIMER_ID);
        }
        for old in removed {
            shell_delete_icon(hwnd, old.uid);
            drop(old);
        }
        // SAFETY: destroys the private hidden tray window on shutdown.
        let _ = unsafe { DestroyWindow(hwnd) };
    }
    let _ = HOVER_MACHINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_click();
    *TOOLTIP_SUPPRESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    *BLANK_ICON.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

async fn dispatch_tray_activation(
    app: AppHandle,
    token: String,
    action: TrayIconAction,
    click_pos: Option<[i32; 2]>,
) -> Result<(), String> {
    let started = Instant::now();
    let window_to_open = {
        let host = app.state::<Host>();
        host.activate_remote_tray(&token, action, click_pos).await?
    };
    let activate_ms = started.elapsed().as_millis();
    let has_window = window_to_open.is_some();
    let open_started = Instant::now();
    if let Some((window_id, is_popup)) = window_to_open {
        let open_res = if action == TrayIconAction::Hover {
            crate::host::open_tray_hover_popup(app, window_id).await
        } else {
            crate::host::open_tray_window(app, window_id, is_popup).await
        };
        if let Err(error) = open_res {
            diagnostic!(
                "Opening tray-activated window failed (action={action:?} is_popup={is_popup}): {error}"
            );
        }
    }
    let total_ms = started.elapsed().as_millis();
    if action == TrayIconAction::ContextClick && total_ms >= 400 {
        let open_ms = open_started.elapsed().as_millis();
        let msg = format!(
            "tray_open_slow total_ms={total_ms} activate_ms={activate_ms} open_ms={open_ms} has_window={has_window}"
        );
        diagnostic!("{msg}");
        anyremote_debug_client::log_diagnostic(&msg);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayClick {
    Primary,
    Double,
    Context,
}

impl From<TrayClick> for TrayIconAction {
    fn from(value: TrayClick) -> Self {
        match value {
            TrayClick::Primary => Self::PrimaryClick,
            TrayClick::Double => Self::DoubleClick,
            TrayClick::Context => Self::ContextClick,
        }
    }
}

#[tauri::command]
pub async fn set_remote_tray_icon_mapped(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    profiles: tauri::State<'_, crate::profile_commands::Profiles>,
    icon_id: String,
    mapped: bool,
) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    let (backend_id, desired) = host.set_remote_tray_mapped(&icon_id, mapped).await?;
    if let Err(error) = profiles.set_mapped_tray_icons(&backend_id, desired) {
        diagnostic!("Cannot persist mapped tray icons for {backend_id}: {error}");
    }
    Ok(())
}

#[tauri::command]
pub async fn activate_remote_tray_icon(
    app: AppHandle,
    view: WebviewWindow,
    icon_id: String,
    click: TrayClick,
) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    let mut pt = POINT::default();
    // SAFETY: reads current physical pointer coordinates at click time before
    // the remote round-trip so context popups anchor at the clicked position.
    let click_pos = unsafe { GetCursorPos(&mut pt) }.ok().map(|()| [pt.x, pt.y]);
    dispatch_tray_activation(app, icon_id, click.into(), click_pos).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_snapshot_without_corner_badge_and_formats_remote_tooltip() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 32, 32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let pixels = [20u8, 140, 240, 255].repeat(32 * 32);
            writer.write_image_data(&pixels).unwrap();
        }
        let url = format!("data:image/png;base64,{}", BASE64.encode(&png_bytes));
        let icon = decode_png_to_tray_icon(Some(&url));
        assert_eq!((icon.width(), icon.height()), (32, 32));
        // Both top-left and bottom-right corner pixels remain unmodified (no corner badge).
        assert_eq!(&icon.rgba()[0..4], &[20, 140, 240, 255]);
        let last = icon.rgba().len() - 4;
        assert_eq!(&icon.rgba()[last..], &[20, 140, 240, 255]);

        let titled = RemoteTrayIcon {
            id: "t1".into(),
            backend_id: "b1".into(),
            source_id: "5478789133421814442".into(),
            title: "WeChat".into(),
            app_name: Some("WeChat".into()),
            icon_url: None,
            mapped: true,
            icon_frame_key: None,
            icon_blank: false,
        };
        assert_eq!(
            format_tooltip_for_locale(&titled, "A9457", anyremote_debug_client::UiLocale::ZhCn),
            "WeChat（远端 · A9457）"
        );
        assert_eq!(
            format_tooltip_for_locale(&titled, "A9457", anyremote_debug_client::UiLocale::En),
            "WeChat (Remote · A9457)"
        );

        let untitled = RemoteTrayIcon {
            title: "   ".into(),
            ..titled
        };
        assert_eq!(
            format_tooltip_for_locale(&untitled, "A9457", anyremote_debug_client::UiLocale::ZhCn),
            "远端托盘图标（A9457）"
        );
        assert_eq!(
            format_tooltip_for_locale(&untitled, "A9457", anyremote_debug_client::UiLocale::En),
            "Remote tray icon (A9457)"
        );
    }

    #[test]
    fn stable_tray_uid_is_deterministic_in_reserved_range_and_distinguishes_icons() {
        let wechat_a = stable_tray_uid("profile-station", "5478789133421814442");
        let wechat_b = stable_tray_uid("profile-station", "5478789133421814442");
        let other_icon = stable_tray_uid("profile-station", "9999999999999999999");
        let other_host = stable_tray_uid("profile-office", "5478789133421814442");

        assert_eq!(wechat_a, wechat_b);
        assert!((MIRRORED_UID_BASE..=0x7FFF_FFFF).contains(&wechat_a));
        assert_ne!(wechat_a, other_icon);
        assert_ne!(wechat_a, other_host);

        let mut used = HashSet::new();
        used.insert(wechat_a);
        let probed = allocate_stable_uid(wechat_a, &used);
        assert_ne!(probed, wechat_a);
        assert!((MIRRORED_UID_BASE..=0x7FFF_FFFF).contains(&probed));

        // Verify HICON construction and bounded per-icon LRU cache hit/eviction.
        let make_icon = |rgb: [u8; 3]| {
            let img = Image::new_owned([rgb[0], rgb[1], rgb[2], 255].repeat(16 * 16), 16, 16);
            OwnedIcon::from_image(&img).expect("build Win32 HICON from RGBA")
        };
        let mut active = ActiveTray {
            uid: wechat_a,
            icon: make_icon([20, 140, 240]),
            icon_cache: VecDeque::new(),
            desired: DesiredTray {
                stable_key: "b:k".into(),
                uid_seed: wechat_a,
                token: "t".into(),
                tooltip: "WeChat".into(),
                icon_url: None,
                icon_frame_key: Some(1),
                icon_blank: false,
            },
        };
        let (raw1, ev) = active.insert_cached(1, make_icon([7, 193, 96]));
        assert!(ev.is_none());
        assert_eq!(active.touch_cached_raw(1), Some(raw1));
        for k in 2..=(ICON_CACHE_PER_TRAY as u64 + 1) {
            let _ = active.insert_cached(k, make_icon([k as u8 * 20, 80, 160]));
        }
        assert_eq!(active.icon_cache.len(), ICON_CACHE_PER_TRAY);
        assert!(active.touch_cached_raw(1).is_none());
        assert!(
            active
                .touch_cached_raw(ICON_CACHE_PER_TRAY as u64 + 1)
                .is_some()
        );
        drop(active);
    }

    #[test]
    fn fully_transparent_owned_icon_draws_without_opaque_black_square() {
        use windows::Win32::{
            Graphics::Gdi::{CreateCompatibleDC, DeleteDC, SelectObject},
            UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx},
        };

        let blank_img = Image::new_owned(vec![0u8; 16 * 16 * 4], 16, 16);
        let blank_icon = OwnedIcon::from_image(&blank_img).expect("build transparent HICON");

        let header = BITMAPV5HEADER {
            bV5Size: size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: 16,
            bV5Height: -16,
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5RedMask: 0x00FF_0000,
            bV5GreenMask: 0x0000_FF00,
            bV5BlueMask: 0x0000_00FF,
            bV5AlphaMask: 0xFF00_0000,
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: private 16x16 DIB + memory DC strictly for verifying DrawIconEx pixels.
        unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let dib = CreateDIBSection(
                Some(dc),
                (&raw const header).cast::<BITMAPINFO>(),
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .expect("CreateDIBSection");
            let old = SelectObject(dc, dib.into());
            let canvas = std::slice::from_raw_parts_mut(bits.cast::<u8>(), 16 * 16 * 4);
            for px in canvas.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[0x66, 0x44, 0x22, 0xFF]); // BGRA
            }
            DrawIconEx(dc, 0, 0, blank_icon.raw(), 16, 16, 0, None, DI_NORMAL).expect("DrawIconEx");
            for (idx, px) in canvas.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(
                    &px[..3],
                    &[0x66, 0x44, 0x22],
                    "transparent HICON painted over pixel {idx}: {px:?}"
                );
            }
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(dc);
        }
    }

    #[test]
    fn tray_click_state_machine_coalesces_double_click_and_suppresses_trailing_up() {
        let mut sm = TrayClickStateMachine::default();
        let t0 = Instant::now();
        let uid = 0x4000_0042;

        // 1. Single left click arms timer, then fires one PrimaryClick on timeout.
        assert_eq!(
            sm.on_mouse(uid, WM_LBUTTONUP, Some([10, 20]), t0),
            ClickDecision::ArmPrimaryTimer
        );
        assert_eq!(sm.on_timer(), Some((uid, Some([10, 20]))));
        assert_eq!(sm.on_timer(), None);

        // 2. Fast double click: LBUTTONUP -> LBUTTONDBLCLK -> LBUTTONUP dispatches
        // exactly one DoubleClick, cancels the single-click timer, and ignores trailing UP.
        assert_eq!(
            sm.on_mouse(uid, WM_LBUTTONUP, Some([10, 20]), t0),
            ClickDecision::ArmPrimaryTimer
        );
        assert_eq!(
            sm.on_mouse(
                uid,
                WM_LBUTTONDBLCLK,
                Some([10, 20]),
                t0 + Duration::from_millis(120),
            ),
            ClickDecision::Dispatch {
                uid,
                action: TrayIconAction::DoubleClick,
                click_pos: Some([10, 20]),
                cancel_timer: true,
            }
        );
        assert_eq!(
            sm.on_mouse(
                uid,
                WM_LBUTTONUP,
                Some([10, 20]),
                t0 + Duration::from_millis(150),
            ),
            ClickDecision::Ignore
        );
        assert_eq!(sm.on_timer(), None);

        // 3. Right click fires ContextClick immediately and cancels any pending primary click.
        assert_eq!(
            sm.on_mouse(
                uid,
                WM_LBUTTONUP,
                Some([10, 20]),
                t0 + Duration::from_secs(1)
            ),
            ClickDecision::ArmPrimaryTimer
        );
        assert_eq!(
            sm.on_mouse(
                uid,
                WM_RBUTTONUP,
                Some([12, 22]),
                t0 + Duration::from_millis(1050),
            ),
            ClickDecision::Dispatch {
                uid,
                action: TrayIconAction::ContextClick,
                click_pos: Some([12, 22]),
                cancel_timer: true,
            }
        );
        assert_eq!(sm.on_timer(), None);
    }

    #[test]
    fn tray_hover_state_machine_handles_bridge_grace_tooltip_suppression_and_icon_switching() {
        let mut hm = TrayHoverStateMachine::default();
        let uid_a = 0x4000_0010;
        let uid_b = 0x4000_0020;
        let t0 = Instant::now();

        // 1. First move arms dwell; jitter on the same icon does not re-arm.
        assert_eq!(
            hm.on_move(uid_a, Some([100, 200]), Some([100, 200])),
            HoverDecision::ArmDwell {
                uid: uid_a,
                leave_uid: None,
            }
        );
        assert_eq!(
            hm.on_move(uid_a, Some([101, 201]), Some([101, 201])),
            HoverDecision::Ignore
        );

        // 2. Dwell fires while still over icon -> DispatchHover.
        assert_eq!(
            hm.on_dwell_timer(true, t0),
            HoverDecision::DispatchHover {
                uid: uid_a,
                anchor: Some([101, 201]),
            }
        );
        // Additional moves on the active icon are ignored (never re-dispatch Hover).
        assert_eq!(
            hm.on_move(uid_a, Some([102, 201]), Some([102, 201])),
            HoverDecision::Ignore
        );

        // 3. When hover flyout appears, leave poll emits Suppress(uid_a) and stays open.
        assert_eq!(
            hm.on_leave_poll(HoverPointerZone::Icon, true, t0 + Duration::from_millis(80)),
            (HoverDecision::Ignore, TooltipPollEffect::Suppress(uid_a))
        );

        // 4. Crossing the icon-to-popup gap (Bridge) survives short transit (< 450 ms)
        //    and resets once pointer reaches the Popup.
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Bridge,
                true,
                t0 + Duration::from_millis(160)
            ),
            (HoverDecision::Ignore, TooltipPollEffect::Suppress(uid_a))
        );
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Bridge,
                true,
                t0 + Duration::from_millis(360)
            ),
            (HoverDecision::Ignore, TooltipPollEffect::Suppress(uid_a))
        );
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Popup,
                true,
                t0 + Duration::from_millis(400)
            ),
            (HoverDecision::Ignore, TooltipPollEffect::Suppress(uid_a))
        );

        // 5. Moving off the popup onto another mapped window or desktop (Outside)
        //    dispatches HoverLeave after the brief outside grace (~220 ms).
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Outside,
                true,
                t0 + Duration::from_millis(500)
            ),
            (HoverDecision::Ignore, TooltipPollEffect::Suppress(uid_a))
        );
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Outside,
                true,
                t0 + Duration::from_millis(730)
            ),
            (
                HoverDecision::DispatchLeave { uid: uid_a },
                TooltipPollEffect::None
            )
        );
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Outside,
                false,
                t0 + Duration::from_millis(800)
            ),
            (HoverDecision::CancelTimers, TooltipPollEffect::None)
        );

        // 6. Icon without hover flyout restores suppressed tooltip after probe timeout
        //    and exits immediately when cursor leaves the icon.
        assert_eq!(
            hm.on_move(uid_b, Some([150, 200]), Some([150, 200])),
            HoverDecision::ArmDwell {
                uid: uid_b,
                leave_uid: None,
            }
        );
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            hm.on_dwell_timer(true, t1),
            HoverDecision::DispatchHover {
                uid: uid_b,
                anchor: Some([150, 200]),
            }
        );
        assert_eq!(
            hm.on_leave_poll(
                HoverPointerZone::Icon,
                false,
                t1 + HOVER_FLYOUT_PROBE_TIMEOUT + Duration::from_millis(10)
            ),
            (
                HoverDecision::Ignore,
                TooltipPollEffect::RestoreProbeExpired(uid_b)
            )
        );
        // Switching directly to another icon returns `leave_uid: Some(uid_b)`.
        assert_eq!(
            hm.on_move(uid_a, Some([100, 200]), Some([100, 200])),
            HoverDecision::ArmDwell {
                uid: uid_a,
                leave_uid: Some(uid_b),
            }
        );
        assert_eq!(
            hm.on_dwell_timer(false, t1 + Duration::from_secs(1)),
            HoverDecision::CancelTimers
        );

        // 7. Clicking clears pending hover immediately.
        assert_eq!(
            hm.on_move(uid_a, Some([100, 200]), Some([100, 200])),
            HoverDecision::ArmDwell {
                uid: uid_a,
                leave_uid: None,
            }
        );
        assert!(hm.on_click());
        assert!(!hm.on_click());

        // 8. Geometric bridge connects icon to popup above it while excluding
        //    horizontal moves to adjacent taskbar icons.
        let icon = [2060, 1856, 2092, 1888];
        let popup = [1786, 1400, 2366, 1816];
        // Directly in the gap between icon top (1856) and popup bottom (1816) -> Bridge.
        assert!(point_in_icon_popup_bridge([2076, 1836], icon, popup));
        // Diagonally gliding upward toward popup left side -> Bridge.
        assert!(point_in_icon_popup_bridge([1950, 1824], icon, popup));
        // Moving horizontally onto neighbor icon on taskbar (y=1872) -> NOT Bridge.
        assert!(!point_in_icon_popup_bridge([1964, 1872], icon, popup));
        assert!(!point_in_icon_popup_bridge([2140, 1872], icon, popup));
        // Moving onto another window far above/left -> NOT Bridge.
        assert!(!point_in_icon_popup_bridge([1000, 1000], icon, popup));

        // 9. Classifier ignores ordinary non-hover popups and matches registered hover popups.
        let hover_popup = anyremote_debug_client::ActiveTransientPopup {
            rect: popup,
            no_activate: true,
            contains_point: false,
        };
        assert_eq!(
            classify_hover_pointer(Some([2076, 1836]), false, Some(icon), &[hover_popup]),
            (HoverPointerZone::Bridge, true)
        );
        assert_eq!(
            classify_hover_pointer(Some([1000, 1000]), false, Some(icon), &[hover_popup]),
            (HoverPointerZone::Outside, true)
        );
        let inside_popup = anyremote_debug_client::ActiveTransientPopup {
            contains_point: true,
            ..hover_popup
        };
        assert_eq!(
            classify_hover_pointer(Some([2000, 1600]), false, Some(icon), &[inside_popup]),
            (HoverPointerZone::Popup, true)
        );

        // Overflow flyout proximity fallback requires pointer on a shell tray window.
        assert!(point_within_hover_fallback(
            [110, 210],
            Some([100, 200]),
            true
        ));
        assert!(!point_within_hover_fallback(
            [110, 210],
            Some([100, 200]),
            false
        ));
        assert!(!point_within_hover_fallback(
            [150, 200],
            Some([100, 200]),
            true
        ));
    }
}
