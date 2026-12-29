//! Native Windows 11 owner-drawn tray context menu with explicit locale font
//! selection and automatic dark/light taskbar theming.
//!
//! Why owner-draw instead of standard `MFT_STRING`:
//! Standard Win32 `HMENU` draws with `NONCLIENTMETRICSW.lfMenuFont` (`Segoe UI`)
//! and falls back through the OS FontLink table, which on English Windows links
//! `Yu Gothic UI` (Japanese) before `Microsoft YaHei UI`, causing mixed CJK
//! glyphs within the same Simplified Chinese label. Selecting the explicit
//! locale font via `CreateFontW` eliminates mixed glyph fallback while keeping
//! native Windows 11 `#32768` rounded popup chrome, DWM shadow, keyboard
//! navigation, and click-outside dismissal.

use anyremote_debug_client::UiLocale;
use std::{
    ffi::OsStr,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::AppHandle;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
            DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FF_DONTCARE,
            FW_NORMAL, FillRect, GetDC, GetMonitorInfoW, GetStockObject, GetTextExtentPoint32W,
            HBRUSH, HFONT, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            NULL_PEN, OUT_TT_PRECIS, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor,
            TRANSPARENT,
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        },
        UI::{
            Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED},
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, GWLP_USERDATA, GetCursorPos, GetWindowLongPtrW, HMENU, MENUINFO,
                MF_OWNERDRAW, MF_SEPARATOR, MIM_BACKGROUND, MIM_STYLE, MNS_NOCHECK, PostMessageW,
                RegisterClassExW, SetForegroundWindow, SetMenuInfo, SetWindowLongPtrW,
                TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenuEx, WM_DRAWITEM, WM_MEASUREITEM, WM_NULL, WNDCLASSEXW,
                WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{PCSTR, PCWSTR, w},
};

const CMD_DISCONNECT: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_QUIT: usize = 3;

const ITEM_HEIGHT_DIP: i32 = 32;
const SEPARATOR_HEIGHT_DIP: i32 = 9;
const HORIZONTAL_TEXT_PAD_DIP: i32 = 16;
const PILL_INSET_X_DIP: i32 = 4;
const PILL_INSET_Y_DIP: i32 = 2;
const PILL_RADIUS_DIP: i32 = 6;
const MIN_WIDTH_DIP: i32 = 144;

static MENU_CLASS_REGISTERED: Once = Once::new();
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    Disconnect,
    OpenSettings,
    Quit,
}

#[derive(Clone, Debug)]
enum MenuEntry {
    Action { id: usize, label: &'static str },
    Separator,
}

#[derive(Clone, Copy, Debug)]
struct MenuPalette {
    background: COLORREF,
    hover_fill: COLORREF,
    text: COLORREF,
    separator: COLORREF,
}

struct MenuRenderState {
    entries: Vec<MenuEntry>,
    font: HFONT,
    bg_brush: HBRUSH,
    hover_brush: HBRUSH,
    sep_brush: HBRUSH,
    palette: MenuPalette,
    dpi: u32,
}

impl Drop for MenuRenderState {
    fn drop(&mut self) {
        // SAFETY: destroys GDI objects exclusively owned by this menu session.
        unsafe {
            if !self.font.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            if !self.bg_brush.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            }
            if !self.hover_brush.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.hover_brush.0));
            }
            if !self.sep_brush.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.sep_brush.0));
            }
        }
    }
}

/// Returns the explicit ClearType UI font face for the active UI locale so
/// English Windows never falls back to `Yu Gothic UI` for Simplified Chinese.
pub(crate) fn menu_font_face(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "Microsoft YaHei UI",
        UiLocale::En => "Segoe UI",
    }
}

fn palette_for_theme(light: bool) -> MenuPalette {
    if light {
        MenuPalette {
            background: rgb(249, 249, 249),
            hover_fill: rgb(238, 238, 238),
            text: rgb(24, 24, 24),
            separator: rgb(224, 224, 224),
        }
    } else {
        MenuPalette {
            background: rgb(44, 44, 44),
            hover_fill: rgb(61, 61, 61),
            text: rgb(244, 244, 244),
            separator: rgb(68, 68, 68),
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn scale_dip(dip: i32, dpi: u32) -> i32 {
    let dpi = i64::from(dpi.max(96));
    ((i64::from(dip) * dpi + 48) / 96) as i32
}

fn menu_font_height(dpi: u32) -> i32 {
    // 9 pt Windows 11 system menu font height at the active monitor DPI.
    -(((9 * dpi.max(96) as i32) + 36) / 72)
}

fn system_uses_light_theme() -> bool {
    read_personalize_dword(w!("SystemUsesLightTheme"))
        .or_else(|| read_personalize_dword(w!("AppsUseLightTheme")))
        .is_none_or(|value| value != 0)
}

fn read_personalize_dword(name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: reads a 4-byte REG_DWORD from HKCU Personalize into a stack u32.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    (status.0 == 0 && size == size_of::<u32>() as u32).then_some(value)
}

/// Refreshes Windows' Win32 `#32768` menu non-client border theme (dark vs light)
/// using the documented `uxtheme.dll` app-mode ordinals when available.
fn sync_uxtheme_menu_mode(light: bool) {
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();

    // SAFETY: loads system `uxtheme.dll` and resolves optional undocumented theme ordinals
    // (135 = SetPreferredAppMode, 136 = FlushMenuThemes) with graceful fallback if absent.
    unsafe {
        let Ok(module) = LoadLibraryW(w!("uxtheme.dll")) else {
            return;
        };
        if let Some(proc) = GetProcAddress(module, PCSTR(135 as *const u8)) {
            let set_mode: SetPreferredAppModeFn = std::mem::transmute(proc);
            // 0 = Default (light), 2 = ForceDark; matches live taskbar theme immediately.
            let _ = set_mode(if light { 0 } else { 2 });
        }
        if let Some(proc) = GetProcAddress(module, PCSTR(136 as *const u8)) {
            let flush: FlushMenuThemesFn = std::mem::transmute(proc);
            flush();
        }
    }
}

fn menu_entries(locale: UiLocale) -> Vec<MenuEntry> {
    let (disconnect, settings, quit) = match locale {
        UiLocale::En => ("Disconnect", "Settings...", "Exit"),
        UiLocale::ZhCn => ("断开连接", "设置...", "退出"),
    };
    vec![
        MenuEntry::Action {
            id: CMD_DISCONNECT,
            label: disconnect,
        },
        MenuEntry::Separator,
        MenuEntry::Action {
            id: CMD_SETTINGS,
            label: settings,
        },
        MenuEntry::Action {
            id: CMD_QUIT,
            label: quit,
        },
    ]
}

fn command_from_id(id: usize) -> Option<TrayCommand> {
    match id {
        CMD_DISCONNECT => Some(TrayCommand::Disconnect),
        CMD_SETTINGS => Some(TrayCommand::OpenSettings),
        CMD_QUIT => Some(TrayCommand::Quit),
        _ => None,
    }
}

/// Displays the native owner-drawn tray context menu at the cursor on the main
/// UI thread and invokes `on_select` if the user chooses an item.
pub(crate) fn show_on_main_thread(
    app: &AppHandle,
    on_select: impl FnOnce(TrayCommand) + Send + 'static,
) {
    let app_handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        if let Some(command) = track_popup_at_cursor() {
            on_select(command);
        }
        let _ = app_handle;
    }) {
        diagnostic!("Cannot open tray context menu: {error}");
    }
}

fn track_popup_at_cursor() -> Option<TrayCommand> {
    if MENU_OPEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    struct OpenGuard;
    impl Drop for OpenGuard {
        fn drop(&mut self) {
            MENU_OPEN.store(false, Ordering::Release);
        }
    }
    let _open_guard = OpenGuard;

    let mut cursor = POINT::default();
    // SAFETY: reads current cursor coordinates on the UI thread.
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return None;
    }

    let dpi = monitor_dpi_at(cursor);
    let light = system_uses_light_theme();
    sync_uxtheme_menu_mode(light);

    let locale = anyremote_debug_client::ui_locale();
    let entries = menu_entries(locale);
    let palette = palette_for_theme(light);
    let face_w: Vec<u16> = OsStr::new(menu_font_face(locale))
        .encode_wide()
        .chain(Some(0))
        .collect();

    // SAFETY: creates GDI font and solid brushes owned by `state` until drop.
    let state = unsafe {
        let font = CreateFontW(
            menu_font_height(dpi),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face_w.as_ptr()),
        );
        let bg_brush = CreateSolidBrush(palette.background);
        let hover_brush = CreateSolidBrush(palette.hover_fill);
        let sep_brush = CreateSolidBrush(palette.separator);
        Box::new(MenuRenderState {
            entries,
            font,
            bg_brush,
            hover_brush,
            sep_brush,
            palette,
            dpi,
        })
    };

    let hwnd = create_menu_host_window()?;
    let state_ptr = Box::into_raw(state);

    struct WindowGuard {
        hwnd: HWND,
        state_ptr: *mut MenuRenderState,
    }
    impl Drop for WindowGuard {
        fn drop(&mut self) {
            // SAFETY: clears window user-data, destroys host HWND, and frees boxed state.
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                drop(Box::from_raw(self.state_ptr));
            }
        }
    }
    let _window_guard = WindowGuard { hwnd, state_ptr };

    // SAFETY: associates `state_ptr` with `hwnd` for the synchronous TrackPopupMenuEx call.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    // SAFETY: creates popup menu owned until DestroyMenu below.
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return None;
    };
    struct MenuGuard(HMENU);
    impl Drop for MenuGuard {
        fn drop(&mut self) {
            // SAFETY: destroys popup menu created above.
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
    let _menu_guard = MenuGuard(menu);

    // SAFETY: configures borderless check-gutter and exact theme background brush on `menu`.
    unsafe {
        let info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_STYLE | MIM_BACKGROUND,
            dwStyle: MNS_NOCHECK,
            hbrBack: (*state_ptr).bg_brush,
            ..Default::default()
        };
        let _ = SetMenuInfo(menu, &info);

        for (index, entry) in (*state_ptr).entries.iter().enumerate() {
            match entry {
                MenuEntry::Action { id, .. } => {
                    let _ = AppendMenuW(menu, MF_OWNERDRAW, *id, PCWSTR(index as *const u16));
                }
                MenuEntry::Separator => {
                    let _ = AppendMenuW(
                        menu,
                        MF_OWNERDRAW | MF_SEPARATOR,
                        0,
                        PCWSTR(index as *const u16),
                    );
                }
            }
        }

        // Standard Win32 Q135788 idiom: foreground host window before TrackPopupMenuEx
        // and post WM_NULL afterwards so clicking outside always dismisses reliably.
        let _ = SetForegroundWindow(hwnd);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY).0,
            cursor.x,
            cursor.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        command_from_id(selected.0 as usize)
    }
}

fn monitor_dpi_at(point: POINT) -> u32 {
    // SAFETY: queries monitor DPI for the taskbar point where the user right-clicked.
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return 96;
        }
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            dpi_x
        } else {
            96
        }
    }
}

fn create_menu_host_window() -> Option<HWND> {
    let class_name = w!("AnyRemote.TrayMenuHost");
    // SAFETY: registers a minimal tool-popup window class once and creates a hidden host HWND.
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
        MENU_CLASS_REGISTERED.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(menu_host_wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()
    }
}

unsafe extern "system" fn menu_host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds the live MenuRenderState pointer during TrackPopupMenuEx.
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MenuRenderState };
    if !state_ptr.is_null() {
        // SAFETY: pointer remains valid and immutable for the synchronous modal menu loop.
        let state = unsafe { &*state_ptr };
        if msg == WM_MEASUREITEM && lparam.0 != 0 {
            // SAFETY: User32 passes a valid writable MEASUREITEMSTRUCT in lparam.
            let mis = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            measure_item(hwnd, state, mis);
            return LRESULT(1);
        }
        if msg == WM_DRAWITEM && lparam.0 != 0 {
            // SAFETY: User32 passes a valid readable DRAWITEMSTRUCT in lparam.
            let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            draw_item(state, dis);
            return LRESULT(1);
        }
    }
    // SAFETY: default handling for all other window messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn measure_item(hwnd: HWND, state: &MenuRenderState, mis: &mut MEASUREITEMSTRUCT) {
    let Some(entry) = state.entries.get(mis.itemData) else {
        return;
    };
    match entry {
        MenuEntry::Separator => {
            mis.itemWidth = scale_dip(MIN_WIDTH_DIP, state.dpi) as u32;
            mis.itemHeight = scale_dip(SEPARATOR_HEIGHT_DIP, state.dpi) as u32;
        }
        MenuEntry::Action { label, .. } => {
            let text_w: Vec<u16> = OsStr::new(label).encode_wide().collect();
            let mut text_width = 0i32;
            // SAFETY: acquires transient DC for `hwnd`, measures text with `state.font`, and restores.
            unsafe {
                let hdc = GetDC(Some(hwnd));
                if !hdc.is_invalid() {
                    let prev = SelectObject(hdc, HGDIOBJ(state.font.0));
                    let mut extent = SIZE::default();
                    if GetTextExtentPoint32W(hdc, &text_w, &mut extent).as_bool() {
                        text_width = extent.cx;
                    }
                    let _ = SelectObject(hdc, prev);
                    let _ = ReleaseDC(Some(hwnd), hdc);
                }
            }
            let pad = scale_dip(HORIZONTAL_TEXT_PAD_DIP, state.dpi) * 2;
            let min_w = scale_dip(MIN_WIDTH_DIP, state.dpi);
            mis.itemWidth = (text_width + pad).max(min_w) as u32;
            mis.itemHeight = scale_dip(ITEM_HEIGHT_DIP, state.dpi) as u32;
        }
    }
}

fn draw_item(state: &MenuRenderState, dis: &DRAWITEMSTRUCT) {
    let Some(entry) = state.entries.get(dis.itemData) else {
        return;
    };
    let hdc = dis.hDC;
    let rc = dis.rcItem;

    // SAFETY: paints within the menu item DC and rect supplied by User32.
    unsafe {
        FillRect(hdc, &rc, state.bg_brush);

        match entry {
            MenuEntry::Separator => {
                let inset = scale_dip(10, state.dpi);
                let cy = (rc.top + rc.bottom) / 2;
                let line_h = scale_dip(1, state.dpi).max(1);
                let line_rc = RECT {
                    left: rc.left + inset,
                    top: cy,
                    right: (rc.right - inset).max(rc.left + inset + 1),
                    bottom: cy + line_h,
                };
                FillRect(hdc, &line_rc, state.sep_brush);
            }
            MenuEntry::Action { label, .. } => {
                let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
                if selected {
                    let inset_x = scale_dip(PILL_INSET_X_DIP, state.dpi);
                    let inset_y = scale_dip(PILL_INSET_Y_DIP, state.dpi);
                    let radius = scale_dip(PILL_RADIUS_DIP, state.dpi) * 2;
                    let prev_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
                    let prev_brush = SelectObject(hdc, HGDIOBJ(state.hover_brush.0));
                    let _ = RoundRect(
                        hdc,
                        rc.left + inset_x,
                        rc.top + inset_y,
                        rc.right - inset_x + 1,
                        rc.bottom - inset_y + 1,
                        radius,
                        radius,
                    );
                    let _ = SelectObject(hdc, prev_brush);
                    let _ = SelectObject(hdc, prev_pen);
                }

                let prev_font = SelectObject(hdc, HGDIOBJ(state.font.0));
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, state.palette.text);
                let pad_x = scale_dip(HORIZONTAL_TEXT_PAD_DIP, state.dpi);
                let mut text_rc = RECT {
                    left: rc.left + pad_x,
                    top: rc.top,
                    right: (rc.right - pad_x).max(rc.left + pad_x),
                    bottom: rc.bottom,
                };
                let mut wide: Vec<u16> = OsStr::new(label).encode_wide().collect();
                let _ = DrawTextW(
                    hdc,
                    &mut wide,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                let _ = SelectObject(hdc, prev_font);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_explicit_locale_font_and_dpi_metrics() {
        assert_eq!(menu_font_face(UiLocale::ZhCn), "Microsoft YaHei UI");
        assert_eq!(menu_font_face(UiLocale::En), "Segoe UI");
        assert_eq!(menu_font_height(96), -12);
        assert_eq!(menu_font_height(144), -18);
        assert_eq!(menu_font_height(192), -24);
        assert_eq!(command_from_id(CMD_DISCONNECT), Some(TrayCommand::Disconnect));
        assert_eq!(command_from_id(CMD_SETTINGS), Some(TrayCommand::OpenSettings));
        assert_eq!(command_from_id(CMD_QUIT), Some(TrayCommand::Quit));
        assert_eq!(command_from_id(0), None);
    }

    #[test]
    fn builds_concise_localized_entries_with_separator() {
        let zh = menu_entries(UiLocale::ZhCn);
        assert_eq!(zh.len(), 4);
        assert!(matches!(zh[0], MenuEntry::Action { label: "断开连接", .. }));
        assert!(matches!(zh[1], MenuEntry::Separator));
        assert!(matches!(zh[2], MenuEntry::Action { label: "设置...", .. }));
        assert!(matches!(zh[3], MenuEntry::Action { label: "退出", .. }));

        let en = menu_entries(UiLocale::En);
        assert_eq!(en.len(), 4);
        assert!(matches!(en[0], MenuEntry::Action { label: "Disconnect", .. }));
        assert!(matches!(en[1], MenuEntry::Separator));
        assert!(matches!(en[2], MenuEntry::Action { label: "Settings...", .. }));
        assert!(matches!(en[3], MenuEntry::Action { label: "Exit", .. }));
    }
}
