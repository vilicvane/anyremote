//! Explicit-click activation. No synthetic modifiers or shared input queues.
//! Hover callers must not use this: changing z-order is an input action.
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::*,
        UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::*},
    },
    core::BOOL,
};

#[derive(Debug)]
pub struct Activation {
    pub foreground_requested: Option<bool>,
    pub topmost_roundtrip: bool,
}
struct Entry {
    hwnd: HWND,
    pid: u32,
    tid: u32,
    topmost: bool,
}
fn identity(hwnd: HWND) -> (u32, u32) {
    let mut pid = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid, tid)
}
fn topmost(hwnd: HWND) -> bool {
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
}
fn position(hwnd: HWND, after: HWND) -> Result<()> {
    unsafe {
        SetWindowPos(
            hwnd,
            Some(after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    }
    .context("change selected window z-order")
}
fn family(hwnd: HWND, pid: u32) -> Result<Vec<Entry>> {
    unsafe extern "system" fn enumerate(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let (root, entries) = &mut *(lp.0 as *mut (HWND, Vec<Entry>));
            if GetAncestor(hwnd, GA_ROOTOWNER) == *root {
                let (pid, tid) = identity(hwnd);
                entries.push(Entry {
                    hwnd,
                    pid,
                    tid,
                    topmost: topmost(hwnd),
                });
            }
            BOOL(1)
        }
    }
    let mut data = (
        unsafe { GetAncestor(hwnd, GA_ROOTOWNER) },
        Vec::<Entry>::new(),
    );
    unsafe {
        EnumWindows(
            Some(enumerate),
            LPARAM((&mut data as *mut (HWND, Vec<Entry>)) as isize),
        )?;
    }
    ensure!(
        data.1.iter().any(|e| e.hwnd == hwnd),
        "activation target disappeared"
    );
    ensure!(
        data.1.iter().all(|e| e.pid == pid),
        "cross-process owner family requires separate activation policy"
    );
    Ok(data.1)
}
fn restore_family(entries: &[Entry]) -> Result<()> {
    let mut errors = vec![];
    // Demotion propagates to owners/owned windows. Restore non-topmost entries
    // first, then original topmost entries from back to front.
    for desired in [false, true] {
        for e in entries.iter().rev().filter(|e| e.topmost == desired) {
            if identity(e.hwnd) != (e.pid, e.tid) {
                errors.push("window identity changed".to_owned());
                continue;
            }
            if topmost(e.hwnd) != desired
                && let Err(error) = position(
                    e.hwnd,
                    if desired {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    },
                )
            {
                errors.push(error.to_string());
            }
        }
    }
    ensure!(
        errors.is_empty(),
        "z-order restoration failed: {}",
        errors.join("; ")
    );
    ensure!(
        entries
            .iter()
            .all(|e| identity(e.hwnd) == (e.pid, e.tid) && topmost(e.hwnd) == e.topmost),
        "owned-window topmost state changed"
    );
    Ok(())
}
/// Testable native transaction. Restores every existing owner/owned topmost
/// flag before returning, including on a failed positioning call.
pub fn raise_preserving_topmost(hwnd: HWND, pid: u32) -> Result<()> {
    ensure!(identity(hwnd).0 == pid, "activation PID changed");
    ensure!(
        unsafe { IsWindowEnabled(hwnd) }.as_bool(),
        "disabled owner requires its modal popup"
    );
    let entries = family(hwnd, pid)?;
    let was_topmost = topmost(hwnd);
    let result = (|| -> Result<()> {
        position(hwnd, HWND_TOPMOST)?;
        if !was_topmost {
            position(hwnd, HWND_NOTOPMOST)?;
        }
        Ok(())
    })();
    let restored = restore_family(&entries);
    restored?;
    result
}
pub fn contains(hwnd: HWND, hit: HWND) -> bool {
    hwnd == hit || unsafe { IsChild(hwnd, hit) }.as_bool()
}
pub fn for_click(hwnd: HWND, pid: u32, point: POINT) -> Result<Activation> {
    ensure!(identity(hwnd).0 == pid, "activation PID changed");
    ensure!(
        unsafe { IsWindowEnabled(hwnd) }.as_bool(),
        "disabled owner requires its modal popup"
    );
    let foreground_requested = if unsafe { GetForegroundWindow() } != hwnd {
        Some(unsafe { SetForegroundWindow(hwnd) }.as_bool())
    } else {
        None
    };
    let mut topmost_roundtrip = false;
    if !contains(hwnd, unsafe { WindowFromPoint(point) }) {
        position(hwnd, HWND_TOP)?;
        if !contains(hwnd, unsafe { WindowFromPoint(point) }) {
            raise_preserving_topmost(hwnd, pid)?;
            topmost_roundtrip = true;
        }
    }
    let hit = unsafe { WindowFromPoint(point) };
    ensure!(
        contains(hwnd, hit),
        "selected window remains obscured after activation at ({},{}): target={} hit={} hit_pid={} foreground={}; no input sent",
        point.x,
        point.y,
        hwnd.0 as usize,
        hit.0 as usize,
        identity(hit).0,
        unsafe { GetForegroundWindow() }.0 as usize
    );
    Ok(Activation {
        foreground_requested,
        topmost_roundtrip,
    })
}
