//! Local Win32 system menu ("还原 / 移动 / 大小 / 最小化 / 最大化 / 关闭 / 取消映射")
//! for mapped application windows.
//!
//! Standard-caption windows get this menu automatically from Windows on
//! titlebar right-click, and taskbar thumbnail previews use `GetSystemMenu`
//! directly. Custom-caption apps (Explorer, Notepad, Terminal, VS Code) draw
//! their title bar inside `HTCLIENT`, and `Alt+Space` is normally captured as
//! a raw key on `surface_proc`; invoking `show()` ensures both entry points
//! open the local mapped window's system menu (including "取消映射") rather
//! than the remote app's menu.
use super::{Event, UNMAP_COMMAND, current, enqueue};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

fn sync_item(menu: HMENU, command: u32, enabled: bool) {
    let flags = MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED };
    // SAFETY: menu is our owned window's live system menu handle.
    unsafe {
        let _ = EnableMenuItem(menu, command, flags);
    }
}

/// Opens the mapped window's local Win32 system menu at `screen` (for titlebar
/// right-click) or at the window's top-left client origin (for `Alt+Space`).
pub(super) fn show(hwnd: HWND, screen: Option<[i32; 2]>) {
    if !current().mapped_only.get() || current().desktop.get().is_fullscreen() {
        return;
    }
    // SAFETY: hwnd is this GUI thread's live mapped top-level window.
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        if menu.is_invalid() {
            return;
        }
        let zoomed = IsZoomed(hwnd).as_bool();
        let iconic = IsIconic(hwnd).as_bool();
        let frame = current().frame.get();
        let can_resize = frame.is_none_or(|f| f.can_resize);
        let can_minimize = frame.is_none_or(|f| f.can_minimize);
        let can_maximize = frame.is_none_or(|f| f.can_maximize);

        sync_item(menu, SC_RESTORE, zoomed || iconic);
        sync_item(menu, SC_MOVE, !zoomed && !iconic);
        sync_item(menu, SC_SIZE, !zoomed && !iconic && can_resize);
        sync_item(menu, SC_MINIMIZE, !iconic && can_minimize);
        sync_item(menu, SC_MAXIMIZE, !zoomed && can_maximize);
        sync_item(menu, SC_CLOSE, true);
        let unmap_label = if crate::ui_locale().is_zh() {
            w!("取消映射")
        } else {
            w!("Unmap")
        };
        let _ = ModifyMenuW(
            menu,
            UNMAP_COMMAND as u32,
            MF_BYCOMMAND | MF_STRING,
            UNMAP_COMMAND,
            unmap_label,
        );
        sync_item(menu, UNMAP_COMMAND as u32, true);

        let pos = match screen {
            Some([x, y]) => POINT { x, y },
            None => {
                let mut pt = POINT { x: 0, y: 0 };
                let _ = ClientToScreen(hwnd, &mut pt);
                pt
            }
        };

        if GetForegroundWindow() != hwnd {
            let _ = SetForegroundWindow(hwnd);
        }
        enqueue(Event::Focus(false));
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            pos.x,
            pos.y,
            hwnd,
            None,
        )
        .0 as u32;
        if cmd != 0 {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
        }
        if cmd != UNMAP_COMMAND as u32
            && cmd != SC_CLOSE
            && current().mapped_view.get().is_some()
            && GetForegroundWindow() == hwnd
            && let Ok(surface) = GetWindow(hwnd, GW_CHILD)
        {
            if GetFocus() != surface {
                let _ = SetFocus(Some(surface));
            }
            if GetFocus() == surface {
                enqueue(Event::Focus(true));
            }
        }
    }
}
