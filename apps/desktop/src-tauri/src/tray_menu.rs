//! Native Windows 11 tray popup menu with deterministic CJK font linking.
//!
//! Design invariants:
//! - Uses a single persistent hidden `WS_OVERLAPPED` controller HWND created
//!   on the main UI thread with `uxtheme` `#133` (`AllowDarkModeForWindow`),
//!   `#135` (`SetPreferredAppMode(AllowDark)`), and `#136` (`FlushMenuThemes`),
//!   and invokes `TrackPopupMenuEx` synchronously on right-click while
//!   Explorer's foreground grant is active so clicking outside always dismisses.
//! - Never calls `SetMenuInfo(MIM_BACKGROUND)`, preserving Windows 11's native
//!   rounded `#32768` popup chrome, border, and DWM shadow.
//! - Pure Latin menus (`Segoe UI`) use 100% native `MF_STRING` + `MF_SEPARATOR`
//!   with zero owner-drawing.
//! - CJK menus (`Microsoft YaHei UI`) keep native `MF_SEPARATOR` dividers and
//!   use `MFT_OWNERDRAW` only for text rows, matching native Win11 metrics via
//!   `SPI_GETNONCLIENTMETRICS`, sampling the live `#32768` surface pixel for
//!   zero-seam backgrounds, and painting hover states via
//!   `OpenThemeData("DarkMode_ImmersiveStart::Menu" / "ImmersiveStart::Menu")`.

use anyremote_debug_client::UiLocale;
use std::{
    cell::RefCell,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
};
use tauri::AppHandle;
use windows::{
    Win32::{
        Foundation::{COLORREF, FreeLibrary, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CreateFontIndirectW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET,
            DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FillRect,
            GetDC, GetMonitorInfoW, GetPixel, GetTextExtentPoint32W, HFONT, HGDIOBJ, LOGFONTW,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, PS_SOLID, ReleaseDC,
            RoundRect, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Controls::{
                CloseThemeData, DRAWITEMSTRUCT, DrawThemeBackground, MEASUREITEMSTRUCT,
                ODS_SELECTED, OpenThemeData,
            },
            HiDpi::{GetDpiForMonitor, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI, SystemParametersInfoForDpi},
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, GetCursorPos, InsertMenuItemW, MENUITEMINFOW, MF_SEPARATOR,
                MF_STRING, MFS_ENABLED, MFT_OWNERDRAW, MIIM_DATA, MIIM_FTYPE, MIIM_ID, MIIM_STATE,
                NONCLIENTMETRICSW, PostMessageW, RegisterClassExW, SM_CXMENUCHECK,
                SPI_GETNONCLIENTMETRICS, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM, WM_MEASUREITEM,
                WM_NULL, WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
            },
        },
    },
    core::{BOOL, PCSTR, PCWSTR, w},
};

const CMD_DISCONNECT: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_QUIT: usize = 3;

// UxTheme `Menu` part & state IDs (vsstyle.h).
const MENU_POPUPITEM: i32 = 14;
const MPI_NORMAL: i32 = 1;
const MPI_HOT: i32 = 2;

const CLR_INVALID: u32 = 0xFFFF_FFFF;
const HORIZONTAL_PAD_DIP: f32 = 14.0;
const MIN_WIDTH_DIP: f32 = 132.0;

static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static HOST_TID: AtomicU32 = AtomicU32::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    Disconnect,
    OpenSettings,
    Quit,
}

#[derive(Clone, Debug)]
enum PopupEntry {
    Item {
        id: usize,
        label: &'static str,
        font_face: &'static str,
    },
    Separator,
}

struct ActiveMenu {
    items: Vec<PopupEntry>,
    dpi: u32,
    dark_mode: bool,
    detected_bg: Option<COLORREF>,
    min_width_px: u32,
    item_height_px: u32,
    base_logfont: LOGFONTW,
}

thread_local! {
    static ACTIVE_MENU: RefCell<Option<ActiveMenu>> = const { RefCell::new(None) };
}

struct ActiveMenuGuard;

impl Drop for ActiveMenuGuard {
    fn drop(&mut self) {
        ACTIVE_MENU.with(|slot| {
            *slot.borrow_mut() = None;
        });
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

/// Initializes dark-mode menu support and creates the persistent hidden tray
/// menu owner HWND on the main UI thread.
pub(crate) fn init() {
    enable_dark_mode_menus();
    if HOST_HWND.load(Ordering::Acquire) != 0 {
        return;
    }

    let class_name = w!("AnyRemote.TrayMenuHost");
    // SAFETY: registers a hidden controller window class and creates one persistent
    // owner HWND on the main UI thread for native Win32 tray popup menus.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let hinstance = HINSTANCE(module.0);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(menu_host_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            PCWSTR::null(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            return;
        };
        allow_dark_mode_for_window(hwnd);
        HOST_TID.store(GetCurrentThreadId(), Ordering::Release);
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
    }
}

/// Destroys the persistent tray menu owner HWND during app shutdown.
pub(crate) fn shutdown() {
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        // SAFETY: destroys the persistent HWND created in `init()`.
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

/// Displays the native tray context menu at the cursor. Runs synchronously when
/// invoked on the UI thread (the standard Win32 `WM_RBUTTONUP` path) so
/// Explorer's transient foreground grant stays active and clicking outside
/// always dismisses the menu reliably.
pub(crate) fn show_for_tray_click(
    app: &AppHandle,
    on_select: impl FnOnce(TrayCommand) + Send + 'static,
) {
    let host_tid = HOST_TID.load(Ordering::Acquire);
    // SAFETY: read-only current thread ID query.
    let current_tid = unsafe { GetCurrentThreadId() };

    if host_tid != 0 && current_tid == host_tid {
        if let Some(command) = track_popup_at_cursor() {
            on_select(command);
        }
        return;
    }

    if let Err(error) = app.run_on_main_thread(move || {
        if HOST_HWND.load(Ordering::Acquire) == 0 {
            init();
        }
        if let Some(command) = track_popup_at_cursor() {
            on_select(command);
        }
    }) {
        diagnostic!("Cannot open tray context menu: {error}");
    }
}

fn track_popup_at_cursor() -> Option<TrayCommand> {
    let raw = HOST_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return None;
    }
    let owner = HWND(raw as *mut _);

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

    let mut pt = POINT::default();
    // SAFETY: queries current cursor coordinates on the UI thread.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return None;
    }

    enable_dark_mode_menus();

    let locale = anyremote_debug_client::ui_locale();
    let entries = menu_entries(locale);
    let dpi = monitor_dpi_at(pt);
    let flags = TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN;

    let needs_custom_font = entries.iter().any(|entry| {
        matches!(
            entry,
            PopupEntry::Item { font_face, .. } if *font_face != "Segoe UI"
        )
    });

    let chosen = if !needs_custom_font {
        show_pure_native_menu(owner, &entries, pt.x, pt.y, flags.0)
    } else {
        show_cjk_themed_menu(owner, entries, pt.x, pt.y, flags.0, dpi)
    };

    chosen.and_then(command_from_id)
}

fn show_pure_native_menu(
    owner: HWND,
    entries: &[PopupEntry],
    x: i32,
    y: i32,
    flags: u32,
) -> Option<usize> {
    // SAFETY: standard Win32 native MF_STRING + MF_SEPARATOR popup menu.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return None;
        };

        for entry in entries {
            match entry {
                PopupEntry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                PopupEntry::Item { id, label, .. } => {
                    let label_w = wide(label);
                    let _ = AppendMenuW(menu, MF_STRING, *id, PCWSTR(label_w.as_ptr()));
                }
            }
        }

        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenuEx(menu, flags | TPM_RETURNCMD.0, x, y, owner, None);
        // Microsoft KB135788: finalize notification-area focus handoff.
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        (chosen.0 > 0).then_some(chosen.0 as usize)
    }
}

fn show_cjk_themed_menu(
    owner: HWND,
    entries: Vec<PopupEntry>,
    x: i32,
    y: i32,
    flags: u32,
    dpi: u32,
) -> Option<usize> {
    let dpi = dpi.max(96);
    let scale = dpi as f32 / 96.0;
    let dark_mode = apps_use_dark_mode();
    let (base_logfont, item_height_px) = native_menu_metrics(dpi);
    let min_width_px = (MIN_WIDTH_DIP * scale).round() as u32;

    ACTIVE_MENU.with(|slot| {
        *slot.borrow_mut() = Some(ActiveMenu {
            items: entries.clone(),
            dpi,
            dark_mode,
            detected_bg: None,
            min_width_px,
            item_height_px,
            base_logfont,
        });
    });
    let _guard = ActiveMenuGuard;

    // SAFETY: standard Win32 TrackPopupMenuEx with native MF_SEPARATOR and
    // MFT_OWNERDRAW text items backed by live `#32768` UxTheme rendering.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return None;
        };

        for (idx, entry) in entries.iter().enumerate() {
            match entry {
                PopupEntry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                PopupEntry::Item { id, .. } => {
                    let mii = MENUITEMINFOW {
                        cbSize: size_of::<MENUITEMINFOW>() as u32,
                        fMask: MIIM_ID | MIIM_FTYPE | MIIM_STATE | MIIM_DATA,
                        fType: MFT_OWNERDRAW,
                        fState: MFS_ENABLED,
                        wID: *id as u32,
                        dwItemData: idx,
                        ..Default::default()
                    };
                    let _ = InsertMenuItemW(menu, idx as u32, true, &mii);
                }
            }
        }

        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenuEx(menu, flags | TPM_RETURNCMD.0, x, y, owner, None);
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        (chosen.0 > 0).then_some(chosen.0 as usize)
    }
}

unsafe extern "system" fn menu_host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MEASUREITEM => {
            if handle_measure_item(hwnd, lparam) {
                return LRESULT(1);
            }
        }
        WM_DRAWITEM => {
            if handle_draw_item(lparam) {
                return LRESULT(1);
            }
        }
        WM_SETTINGCHANGE => {
            enable_dark_mode_menus();
        }
        _ => {}
    }
    // SAFETY: forwards unhandled messages to default Win32 window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn handle_measure_item(hwnd: HWND, lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }

    ACTIVE_MENU.with(|slot| {
        let borrow = slot.borrow();
        let Some(active) = borrow.as_ref() else {
            return false;
        };

        // SAFETY: `lparam` is a valid writable `MEASUREITEMSTRUCT*` during `WM_MEASUREITEM`.
        let mis = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
        let Some(PopupEntry::Item {
            label, font_face, ..
        }) = active.items.get(mis.itemData)
        else {
            return false;
        };

        let scale = active.dpi as f32 / 96.0;
        let text_w = measure_text_width(hwnd, label, &active.base_logfont, font_face);
        let pad_x = (HORIZONTAL_PAD_DIP * scale).round() as u32;
        // Win32 automatically adds `SM_CXMENUCHECK` to owner-draw `itemWidth`.
        // SAFETY: read-only DPI-scaled system metric query.
        let sys_check_w = unsafe { GetSystemMetricsForDpi(SM_CXMENUCHECK, active.dpi) }.max(0) as u32;
        let desired_total_w = (pad_x * 2 + text_w).max(active.min_width_px);
        mis.itemWidth = desired_total_w.saturating_sub(sys_check_w);
        mis.itemHeight = active.item_height_px;
        true
    })
}

fn handle_draw_item(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }

    ACTIVE_MENU.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(active) = borrow.as_mut() else {
            return false;
        };

        // SAFETY: `lparam` is a valid readable `DRAWITEMSTRUCT*` during `WM_DRAWITEM`.
        let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
        let Some(PopupEntry::Item {
            label, font_face, ..
        }) = active.items.get(dis.itemData).cloned()
        else {
            return false;
        };

        let hdc = dis.hDC;
        let rc = dis.rcItem;
        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;

        // Sample the untouched `#32768` menu surface pixel on the very first
        // unselected draw so every row matches the real OS menu base with zero
        // seam in dark, Win11 light, and classic light themes.
        if active.detected_bg.is_none() && !selected {
            // SAFETY: reads one pixel inside User32's valid menu item DC.
            let sampled = unsafe { GetPixel(hdc, rc.left + 1, rc.top + 1) };
            if sampled.0 != CLR_INVALID {
                active.dark_mode = color_luma(sampled) < 128;
                active.detected_bg = Some(sampled);
            }
        }

        let scale = active.dpi as f32 / 96.0;
        let dark_mode = active.dark_mode;
        let detected_bg = active.detected_bg;
        let theme_class = if dark_mode {
            w!("DarkMode_ImmersiveStart::Menu")
        } else {
            w!("ImmersiveStart::Menu")
        };
        let (fallback_bg, fallback_hot, fg) = if dark_mode {
            (rgb(44, 44, 44), rgb(53, 53, 53), rgb(255, 255, 255))
        } else {
            (rgb(249, 249, 249), rgb(228, 228, 228), rgb(0, 0, 0))
        };

        // SAFETY: native UxTheme + GDI drawing into Win32 menu item DC (`dis.hDC`).
        unsafe {
            let theme = OpenThemeData(None, theme_class);
            let has_theme = !theme.is_invalid();

            if let Some(bg_col) = detected_bg {
                let bg_brush = CreateSolidBrush(bg_col);
                let _ = FillRect(hdc, &rc, bg_brush);
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));
            } else if !has_theme
                || DrawThemeBackground(theme, hdc, MENU_POPUPITEM, MPI_NORMAL, &rc, None).is_err()
            {
                let bg_brush = CreateSolidBrush(fallback_bg);
                let _ = FillRect(hdc, &rc, bg_brush);
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));
            }

            if selected {
                let inset_x = (3.0 * scale).round() as i32;
                let inset_y = (1.0 * scale).round() as i32;
                let hot_rc = RECT {
                    left: rc.left + inset_x,
                    top: rc.top + inset_y,
                    right: (rc.right - inset_x).max(rc.left + inset_x + 1),
                    bottom: (rc.bottom - inset_y).max(rc.top + inset_y + 1),
                };

                let light_classic_base =
                    !dark_mode && detected_bg.is_some_and(|c| color_luma(c) < 245);
                let hot_drawn = !light_classic_base
                    && has_theme
                    && DrawThemeBackground(theme, hdc, MENU_POPUPITEM, MPI_HOT, &hot_rc, None)
                        .is_ok();

                if !hot_drawn {
                    let hot_col = if light_classic_base {
                        rgb(224, 224, 224)
                    } else {
                        fallback_hot
                    };
                    let pen = CreatePen(PS_SOLID, 1, hot_col);
                    let brush = CreateSolidBrush(hot_col);
                    let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
                    let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
                    let rad = (8.0 * scale).round() as i32;
                    let _ = RoundRect(
                        hdc,
                        hot_rc.left,
                        hot_rc.top,
                        hot_rc.right,
                        hot_rc.bottom,
                        rad,
                        rad,
                    );
                    let _ = SelectObject(hdc, old_brush);
                    let _ = SelectObject(hdc, old_pen);
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                    let _ = DeleteObject(HGDIOBJ(pen.0));
                }
            }

            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, fg);

            let font = create_font_from_base(&active.base_logfont, font_face);
            let old_font = SelectObject(hdc, HGDIOBJ(font.0));

            let pad_x = (HORIZONTAL_PAD_DIP * scale).round() as i32;
            let mut text_rc = RECT {
                left: rc.left + pad_x,
                top: rc.top,
                right: (rc.right - pad_x).max(rc.left + pad_x),
                bottom: rc.bottom,
            };
            let mut text_u16: Vec<u16> = label.encode_utf16().collect();
            let _ = DrawTextW(
                hdc,
                &mut text_u16,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            let _ = SelectObject(hdc, old_font);
            let _ = DeleteObject(HGDIOBJ(font.0));

            if has_theme {
                let _ = CloseThemeData(theme);
            }
        }
        true
    })
}

fn native_menu_metrics(dpi: u32) -> (LOGFONTW, u32) {
    let mut ncm = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: queries native DPI-scaled Win32 menu metrics into `ncm`.
    let ok = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some((&raw mut ncm).cast()),
            0,
            dpi.max(96),
        )
    }
    .is_ok();

    let scale = dpi.max(96) as f32 / 96.0;
    if ok && ncm.lfMenuFont.lfHeight != 0 {
        let mut lf = ncm.lfMenuFont;
        lf.lfQuality = CLEARTYPE_QUALITY;
        let row_h = (ncm.iMenuHeight.max(19) as f32 + 5.0 * scale).round() as u32;
        (lf, row_h)
    } else {
        let lf = LOGFONTW {
            lfHeight: -((12.0 * scale).round() as i32),
            lfWeight: 400,
            lfCharSet: DEFAULT_CHARSET,
            lfQuality: CLEARTYPE_QUALITY,
            ..Default::default()
        };
        (lf, (24.0 * scale).round() as u32)
    }
}

fn measure_text_width(hwnd: HWND, text: &str, base: &LOGFONTW, font_face: &str) -> u32 {
    // SAFETY: measures UTF-16 text extent on `hwnd`'s DC and restores state.
    unsafe {
        let hdc = GetDC(Some(hwnd));
        if hdc.is_invalid() {
            return 0;
        }
        let font = create_font_from_base(base, font_face);
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        let text_u16: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &text_u16, &mut sz);
        let _ = SelectObject(hdc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = ReleaseDC(Some(hwnd), hdc);
        sz.cx.max(0) as u32
    }
}

unsafe fn create_font_from_base(base: &LOGFONTW, font_face: &str) -> HFONT {
    let mut lf = *base;
    lf.lfFaceName = [0; 32];
    for (dst, ch) in lf
        .lfFaceName
        .iter_mut()
        .take(31)
        .zip(font_face.encode_utf16())
    {
        *dst = ch;
    }
    // SAFETY: creates a GDI font from a valid stack `LOGFONTW`.
    unsafe { CreateFontIndirectW(&lf) }
}

fn enable_dark_mode_menus() {
    // SAFETY: dynamic lookup of Windows 10/11 uxtheme ordinals #135
    // (`SetPreferredAppMode(AllowDark)`) and #136 (`FlushMenuThemes`).
    unsafe {
        let Ok(hmod) = LoadLibraryW(w!("uxtheme.dll")) else {
            return;
        };
        if let Some(proc_ptr) = GetProcAddress(hmod, PCSTR(135usize as *const u8)) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(proc_ptr);
            let _ = set_mode(1); // AllowDark
        }
        if let Some(proc_ptr) = GetProcAddress(hmod, PCSTR(136usize as *const u8)) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(proc_ptr);
            flush();
        }
        let _ = FreeLibrary(hmod);
    }
}

fn allow_dark_mode_for_window(hwnd: HWND) {
    // SAFETY: dynamic lookup of Windows 10/11 uxtheme ordinal #133
    // (`AllowDarkModeForWindow`).
    unsafe {
        let Ok(hmod) = LoadLibraryW(w!("uxtheme.dll")) else {
            return;
        };
        if let Some(proc_ptr) = GetProcAddress(hmod, PCSTR(133usize as *const u8)) {
            let allow_dark: unsafe extern "system" fn(HWND, BOOL) -> BOOL =
                std::mem::transmute(proc_ptr);
            let _ = allow_dark(hwnd, BOOL(1));
        }
        let _ = FreeLibrary(hmod);
    }
}

fn apps_use_dark_mode() -> bool {
    let mut data: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: reads HKCU AppsUseLightTheme DWORD into a stack u32.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&mut size),
        )
    };
    status.is_ok() && data == 0
}

fn monitor_dpi_at(point: POINT) -> u32 {
    // SAFETY: queries monitor DPI at the taskbar cursor point.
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

fn menu_entries(locale: UiLocale) -> Vec<PopupEntry> {
    let font_face = menu_font_face(locale);
    let (disconnect, settings, quit) = match locale {
        UiLocale::En => ("Disconnect", "Settings...", "Exit"),
        UiLocale::ZhCn => ("断开连接", "设置...", "退出"),
    };
    vec![
        PopupEntry::Item {
            id: CMD_DISCONNECT,
            label: disconnect,
            font_face,
        },
        PopupEntry::Separator,
        PopupEntry::Item {
            id: CMD_SETTINGS,
            label: settings,
            font_face,
        },
        PopupEntry::Item {
            id: CMD_QUIT,
            label: quit,
            font_face,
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

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[inline]
const fn color_luma(c: COLORREF) -> u32 {
    let r = c.0 & 0xFF;
    let g = (c.0 >> 8) & 0xFF;
    let b = (c.0 >> 16) & 0xFF;
    (r * 299 + g * 587 + b * 114) / 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_explicit_locale_font_and_maps_commands() {
        assert_eq!(menu_font_face(UiLocale::ZhCn), "Microsoft YaHei UI");
        assert_eq!(menu_font_face(UiLocale::En), "Segoe UI");
        assert_eq!(command_from_id(CMD_DISCONNECT), Some(TrayCommand::Disconnect));
        assert_eq!(command_from_id(CMD_SETTINGS), Some(TrayCommand::OpenSettings));
        assert_eq!(command_from_id(CMD_QUIT), Some(TrayCommand::Quit));
        assert_eq!(command_from_id(0), None);
    }

    #[test]
    fn builds_concise_localized_entries_with_separator() {
        let zh = menu_entries(UiLocale::ZhCn);
        assert_eq!(zh.len(), 4);
        assert!(matches!(
            zh[0],
            PopupEntry::Item {
                label: "断开连接",
                font_face: "Microsoft YaHei UI",
                ..
            }
        ));
        assert!(matches!(zh[1], PopupEntry::Separator));
        assert!(matches!(
            zh[2],
            PopupEntry::Item {
                label: "设置...",
                font_face: "Microsoft YaHei UI",
                ..
            }
        ));
        assert!(matches!(
            zh[3],
            PopupEntry::Item {
                label: "退出",
                font_face: "Microsoft YaHei UI",
                ..
            }
        ));

        let en = menu_entries(UiLocale::En);
        assert_eq!(en.len(), 4);
        assert!(matches!(
            en[0],
            PopupEntry::Item {
                label: "Disconnect",
                font_face: "Segoe UI",
                ..
            }
        ));
        assert!(matches!(en[1], PopupEntry::Separator));
        assert!(matches!(
            en[2],
            PopupEntry::Item {
                label: "Settings...",
                font_face: "Segoe UI",
                ..
            }
        ));
        assert!(matches!(
            en[3],
            PopupEntry::Item {
                label: "Exit",
                font_face: "Segoe UI",
                ..
            }
        ));
    }
}
