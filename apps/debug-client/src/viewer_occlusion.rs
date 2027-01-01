//! Complete client-side occlusion detection for mapped APP viewer windows.
//!
//! Computes whether each mapped viewer's painted surface rectangle is 100%
//! covered by opaque top-level windows higher in the local Z-order (or
//! minimized/cloaked). Only completely occluded windows are reported so the
//! host can drop them to an ultra-low 2 FPS / ~300–450 kbps preview tier while
//! keeping taskbar / Alt+Tab thumbnails fresh.

use super::*;
use windows::Win32::{
    Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
};

const MAX_ZORDER_STEPS: usize = 512;
const MAX_UNCOVERED_PIECES: usize = 64;

thread_local! {
    static FOREIGN_REVISION: Cell<u64> = const { Cell::new(1) };
    static OWN_CLOAK_REVISION: Cell<u64> = const { Cell::new(1) };
    static WAKE_PENDING: Cell<bool> = const { Cell::new(false) };
    static HOOK_THREAD_ID: Cell<u32> = const { Cell::new(0) };
}

/// Current monotonic revision of external top-level window Z-order/geometry
/// changes observed by the local WinEvent hook.
pub(crate) fn revision() -> u64 {
    WAKE_PENDING.set(false);
    FOREIGN_REVISION.get()
}

/// Current monotonic revision of DWM cloak/uncloak transitions on our own
/// viewer HWNDs (e.g. Task View virtual desktop switches), allowing 0 ms
/// pause/resume without foreign-window coalescing delay.
pub(crate) fn own_cloak_revision() -> u64 {
    WAKE_PENDING.set(false);
    OWN_CLOAK_REVISION.get()
}

/// Event-driven WinEvent hook observing foreign top-level foreground, minimize,
/// move/size, show/hide, and destroy transitions on the viewer GUI thread.
pub(crate) struct Hook {
    hooks: Vec<HWINEVENTHOOK>,
}

impl Hook {
    pub(crate) fn install() -> Self {
        // SAFETY: read-only thread identity for posting WAKE to this GUI thread.
        let tid = unsafe { GetCurrentThreadId() };
        HOOK_THREAD_ID.set(tid);
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let ranges = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        ];
        let mut hooks = Vec::with_capacity(ranges.len() + 1);
        for (min, max) in ranges {
            // SAFETY: out-of-context hook runs on this GUI thread's message loop
            // and is unhooked in `Drop` before the thread exits.
            let handle =
                unsafe { SetWinEventHook(min, max, None, Some(win_event_proc), 0, 0, flags) };
            if !handle.is_invalid() {
                hooks.push(handle);
            }
        }
        // Explorer/DWM generates `EVENT_OBJECT_CLOAKED` / `EVENT_OBJECT_UNCLOAKED`
        // during Task View virtual desktop switches, so `idProcess` must be 0
        // and `WINEVENT_SKIPOWNPROCESS` must be omitted.
        // SAFETY: out-of-context hook runs on this GUI thread's message loop
        // and is unhooked in `Drop` before the thread exits.
        let cloak_hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_CLOAKED,
                EVENT_OBJECT_UNCLOAKED,
                None,
                Some(cloak_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if !cloak_hook.is_invalid() {
            hooks.push(cloak_hook);
        }
        Self { hooks }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            // SAFETY: handle was returned by `SetWinEventHook` on this thread.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
        HOOK_THREAD_ID.set(0);
    }
}

fn wake_viewer_thread() {
    if !WAKE_PENDING.replace(true) {
        let tid = HOOK_THREAD_ID.get();
        if tid != 0 {
            // SAFETY: posts our private wake message to the owning viewer thread.
            let _ = unsafe { PostThreadMessageW(tid, WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

unsafe extern "system" fn cloak_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.0.is_null() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    // SAFETY: read-only root ancestor and owner-thread lookups on the event's HWND.
    let (is_root, owner_tid) = unsafe {
        (
            GetAncestor(hwnd, GA_ROOT) == hwnd,
            GetWindowThreadProcessId(hwnd, None),
        )
    };
    if !is_root {
        return;
    }
    if owner_tid != 0 && owner_tid == HOOK_THREAD_ID.get() {
        OWN_CLOAK_REVISION.set(OWN_CLOAK_REVISION.get().wrapping_add(1));
    } else {
        FOREIGN_REVISION.set(FOREIGN_REVISION.get().wrapping_add(1));
    }
    wake_viewer_thread();
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let is_system_window_event = matches!(
        event,
        EVENT_SYSTEM_FOREGROUND
            | EVENT_SYSTEM_MOVESIZEEND
            | EVENT_SYSTEM_MINIMIZESTART
            | EVENT_SYSTEM_MINIMIZEEND
    );
    if !is_system_window_event {
        if hwnd.0.is_null() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
            return;
        }
        // Ignore child-control moves/destroys; only top-level windows can occlude.
        // SAFETY: read-only root ancestor lookup on the event's HWND.
        if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            return;
        }
    }
    FOREIGN_REVISION.set(FOREIGN_REVISION.get().wrapping_add(1));
    wake_viewer_thread();
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: DWM writes one scalar u32 for `DWMWA_CLOAKED`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

fn opaque_window_rect(hwnd: HWND) -> Option<[i32; 4]> {
    // SAFETY: read-only visibility, iconic, extended-style, and region queries.
    let eligible = unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || is_cloaked(hwnd) {
            false
        } else {
            let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
            if ex.contains(WS_EX_LAYERED)
                || ex.contains(WS_EX_TRANSPARENT)
                || ex.contains(WS_EX_NOREDIRECTIONBITMAP)
            {
                false
            } else {
                let mut rgn_box = RECT::default();
                let region = GetWindowRgnBox(hwnd, &mut rgn_box);
                region != NULLREGION && region != COMPLEXREGION
            }
        }
    };
    if !eligible {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: DWM writes one RECT; fall back to `GetWindowRect` if unavailable.
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
            || GetWindowRect(hwnd, &mut rect).is_ok()
    };
    if !ok || rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some([rect.left, rect.top, rect.right, rect.bottom])
}

/// Measure which mapped APP attachments are completely occluded (or minimized /
/// cloaked) on the client's local desktop. Returns a sorted, deduplicated list.
pub(crate) fn measure_occluded_attachments<'a>(
    viewers: impl Iterator<Item = (u64, &'a Viewer)>,
) -> Vec<u64> {
    // SAFETY: read-only User32 query for the current local foreground window.
    let foreground = unsafe { GetForegroundWindow() };
    let mut occluded = Vec::new();
    let mut occluders = Vec::new();

    for (attachment, viewer) in viewers {
        if viewer.state.drag_passthrough.get() {
            continue;
        }
        let has_presented = viewer.state.presented.borrow().is_some();
        // SAFETY: read-only visibility/minimized checks on our owned viewer HWNDs.
        let (iconic, hwnd_visible, surface_visible, cloaked) = unsafe {
            (
                IsIconic(viewer.hwnd).as_bool(),
                IsWindowVisible(viewer.hwnd).as_bool(),
                IsWindowVisible(viewer.surface).as_bool(),
                is_cloaked(viewer.hwnd),
            )
        };
        if !has_presented && !iconic && !hwnd_visible {
            // Newly attaching parked window deferring ShowWindow until Frame #1:
            // never prematurely mark it occluded before it is actually shown.
            continue;
        }
        // Evaluate cloak/minimized/hidden BEFORE foreground because Windows
        // Task View switches can briefly leave `GetForegroundWindow()` pointing
        // to the newly cloaked HWND for one message tick.
        if iconic || !hwnd_visible || !surface_visible || cloaked {
            occluded.push(attachment);
            continue;
        }
        if viewer.hwnd == foreground {
            continue;
        }
        let mut rect = RECT::default();
        // SAFETY: read-only screen bounds of our owned video surface HWND.
        if unsafe { GetWindowRect(viewer.surface, &mut rect) }.is_err() {
            continue;
        }
        let target = [rect.left, rect.top, rect.right, rect.bottom];
        if target[2] <= target[0] || target[3] <= target[1] {
            continue;
        }
        occluders.clear();
        let mut cursor = viewer.hwnd;
        for _ in 0..MAX_ZORDER_STEPS {
            // SAFETY: read-only Z-order traversal toward higher (closer) windows.
            let Ok(prev) = (unsafe { GetWindow(cursor, GW_HWNDPREV) }) else {
                break;
            };
            if prev.0.is_null() || prev == cursor {
                break;
            }
            cursor = prev;
            if let Some(occ) = opaque_window_rect(prev)
                && rects_intersect(target, occ)
            {
                occluders.push(occ);
                if is_rect_covered(target, &occluders) {
                    occluded.push(attachment);
                    break;
                }
            }
        }
    }

    occluded.sort_unstable();
    occluded.dedup();
    occluded
}

fn rects_intersect(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Pure geometric coverage check: returns `true` iff every pixel of `target`
/// (`[left, top, right, bottom]`) is covered by the union of `occluders`.
/// Conservatively returns `false` if excessive fragmentation exceeds the
/// bounded piece limit.
pub(crate) fn is_rect_covered(target: [i32; 4], occluders: &[[i32; 4]]) -> bool {
    if target[2] <= target[0] || target[3] <= target[1] {
        return true;
    }
    let mut remaining = vec![target];
    let mut next = Vec::new();

    for &occ in occluders {
        if occ[2] <= occ[0] || occ[3] <= occ[1] {
            continue;
        }
        next.clear();
        for r in remaining.drain(..) {
            if !rects_intersect(r, occ) {
                next.push(r);
                continue;
            }
            let il = r[0].max(occ[0]);
            let it = r[1].max(occ[1]);
            let ir = r[2].min(occ[2]);
            let ib = r[3].min(occ[3]);

            // Top strip
            if it > r[1] {
                next.push([r[0], r[1], r[2], it]);
            }
            // Bottom strip
            if ib < r[3] {
                next.push([r[0], ib, r[2], r[3]]);
            }
            // Left middle strip
            if il > r[0] {
                next.push([r[0], it, il, ib]);
            }
            // Right middle strip
            if ir < r[2] {
                next.push([ir, it, r[2], ib]);
            }
            if next.len() > MAX_UNCOVERED_PIECES {
                return false;
            }
        }
        std::mem::swap(&mut remaining, &mut next);
        if remaining.is_empty() {
            return true;
        }
    }
    remaining.is_empty()
}

#[cfg(test)]
mod tests {
    use super::is_rect_covered;

    #[test]
    fn single_and_tiled_opaque_windows_cover_target_completely() {
        let target = [100, 100, 1100, 900];
        assert!(is_rect_covered(target, &[[0, 0, 1920, 1080]]));
        assert!(is_rect_covered(target, &[target]));
        // Two side-by-side snapped windows covering left and right halves.
        assert!(is_rect_covered(
            target,
            &[[100, 100, 600, 900], [600, 100, 1100, 900]]
        ));
        // Four quadrants covering the target with overlaps.
        assert!(is_rect_covered(
            target,
            &[
                [0, 0, 650, 550],
                [600, 0, 1200, 550],
                [0, 500, 650, 1000],
                [600, 500, 1200, 1000],
            ]
        ));
    }

    #[test]
    fn single_exposed_pixel_prevents_false_occlusion() {
        let target = [100, 100, 1100, 900];
        // 1 px exposed on right edge.
        assert!(!is_rect_covered(target, &[[100, 100, 1099, 900]]));
        // 1 px gap between two tiled windows.
        assert!(!is_rect_covered(
            target,
            &[[100, 100, 599, 900], [600, 100, 1100, 900]]
        ));
        // 1 px exposed in top-left corner.
        assert!(!is_rect_covered(
            target,
            &[[101, 100, 1100, 900], [100, 101, 101, 900]]
        ));
        // Disjoint window.
        assert!(!is_rect_covered(target, &[[1200, 0, 1920, 1080]]));
        // Empty occluder list.
        assert!(!is_rect_covered(target, &[]));
    }
}
