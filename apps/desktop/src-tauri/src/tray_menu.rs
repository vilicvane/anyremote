//! Native Windows 11 DWM-rounded tray popup menu with deterministic CJK font
//! linking, aligned with `vr-companion`'s Fluent popup menu architecture.
//!
//! Why a DWM-rounded `WS_POPUP` instead of Win32 `HMENU` (`TrackPopupMenuEx`)?
//! - Standard `MF_STRING` `HMENU` hardcodes `Segoe UI`, whose `FontLink` table
//!   on English Windows 11 mixes Japanese glyphs with `Microsoft YaHei UI`.
//! - Switching any `HMENU` item to `MFT_OWNERDRAW` drops Windows 11's outer
//!   `#32768` menu window back to classic square borders and uneven padding.
//!
//! This module renders a lightweight native `WS_POPUP` backed by Windows 11
//! DWM (`DWMWCP_ROUND` 8 DIP rounded corners + native DWM drop shadow + 1px
//! `DWMWA_BORDER_COLOR`), exact `SPI_GETNONCLIENTMETRICS.lfMenuFont` sizing,
//! symmetric 4 DIP outer padding with concentric 4 DIP anti-aliased hover
//! pills (`8 - 4 = 4`), live `SystemUsesLightTheme` dark/light palette, and
//! immediate `WM_ACTIVATE(WA_INACTIVE)` / `WM_KILLFOCUS` outside-click
//! dismissal.

use anyremote_debug_client::UiLocale;
use std::{
    mem::size_of,
    sync::{
        Once,
        atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    },
};
use tauri::AppHandle;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{
                DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
                CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, DEFAULT_CHARSET,
                DIB_RGB_COLORS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
                DeleteObject, DrawTextW, EndPaint, GetDC, GetMonitorInfoW, GetTextExtentPoint32W,
                HFONT, HGDIOBJ, InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
                MonitorFromPoint, PAINTSTRUCT, ReleaseDC, SRCCOPY, SelectObject, SetBkMode,
                SetDIBitsToDevice, SetTextColor, TRANSPARENT,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::GetCurrentThreadId,
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::{
                TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_RETURN,
                VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CS_HREDRAW, CS_VREDRAW, CreateWindowExW,
                DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
                GetCursorPos, GetMessageW, GetWindowLongPtrW, IDC_ARROW, LoadCursorW, MSG,
                NONCLIENTMETRICSW, RegisterClassExW, SPI_GETNONCLIENTMETRICS, SW_SHOW,
                SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WA_INACTIVE,
                WM_ACTIVATE, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
                WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

const CMD_DISCONNECT: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_QUIT: usize = 3;

const WM_MOUSELEAVE: u32 = 0x02A3;

static REGISTER_POPUP_CLASS: Once = Once::new();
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

#[derive(Clone, Copy, Debug)]
struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Rgba {
    const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

#[derive(Clone, Copy, Debug)]
struct ThemeColors {
    dark: bool,
    bg: Rgba,
    border_dwm: COLORREF,
    hover_bg: Rgba,
    press_bg: Rgba,
    sep: Rgba,
    fg: COLORREF,
}

impl ThemeColors {
    const fn fluent(light: bool) -> Self {
        if light {
            Self {
                dark: false,
                bg: Rgba::new(249, 249, 249, 255), // #F9F9F9 Win11 Light menu
                border_dwm: rgb(224, 224, 224),    // #E0E0E0 hairline
                hover_bg: Rgba::new(238, 238, 238, 255), // #EEEEEE native hover
                press_bg: Rgba::new(230, 230, 230, 255), // #E6E6E6 pressed
                sep: Rgba::new(229, 229, 229, 255), // #E5E5E5 separator
                fg: rgb(26, 26, 26),               // #1A1A1A
            }
        } else {
            Self {
                dark: true,
                bg: Rgba::new(44, 44, 44, 255), // #2C2C2C Win11 Dark menu
                border_dwm: rgb(64, 64, 64),    // #404040 hairline
                hover_bg: Rgba::new(58, 58, 58, 255), // #3A3A3A native hover
                press_bg: Rgba::new(51, 51, 51, 255), // #333333 pressed
                sep: Rgba::new(66, 66, 66, 255), // #424242 separator
                fg: rgb(255, 255, 255),         // #FFFFFF
            }
        }
    }
}

struct Surface {
    width: usize,
    height: usize,
    bgra: Vec<u8>,
}

impl Surface {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            bgra: vec![0; width * height * 4],
        }
    }

    fn clear(&mut self, c: Rgba) {
        for chunk in self.bgra.as_chunks_mut::<4>().0 {
            chunk[0] = c.b;
            chunk[1] = c.g;
            chunk[2] = c.r;
            chunk[3] = c.a;
        }
    }

    fn fill_rect_opaque(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: Rgba) {
        let l = x0.max(0);
        let t = y0.max(0);
        let r = x1.min(self.width as i32);
        let b = y1.min(self.height as i32);
        if l >= r || t >= b {
            return;
        }
        for y in t..b {
            let row = y as usize * self.width;
            for x in l..r {
                let idx = (row + x as usize) * 4;
                self.bgra[idx] = c.b;
                self.bgra[idx + 1] = c.g;
                self.bgra[idx + 2] = c.r;
                self.bgra[idx + 3] = c.a;
            }
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, c: Rgba, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let cov = coverage.clamp(0.0, 1.0);
        let sa = (c.a as f32 / 255.0) * cov;
        if sa <= 0.0005 {
            return;
        }

        let idx = (y as usize * self.width + x as usize) * 4;
        let inv = 1.0 - sa;
        let sr = (c.r as f32) * sa;
        let sg = (c.g as f32) * sa;
        let sb = (c.b as f32) * sa;
        let sa_u8 = sa * 255.0;

        let db = self.bgra[idx] as f32;
        let dg = self.bgra[idx + 1] as f32;
        let dr = self.bgra[idx + 2] as f32;
        let da = self.bgra[idx + 3] as f32;

        self.bgra[idx] = (sb + db * inv).round().clamp(0.0, 255.0) as u8;
        self.bgra[idx + 1] = (sg + dg * inv).round().clamp(0.0, 255.0) as u8;
        self.bgra[idx + 2] = (sr + dr * inv).round().clamp(0.0, 255.0) as u8;
        self.bgra[idx + 3] = (sa_u8 + da * inv).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_rounded_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, c: Rgba) {
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let hx = ((x1 - x0) * 0.5).max(0.0);
        let hy = ((y1 - y0) * 0.5).max(0.0);
        let r = radius.min(hx).min(hy);

        let min_x = (x0.floor() as i32 - 2).max(0);
        let max_x = (x1.ceil() as i32 + 2).min(self.width as i32);
        let min_y = (y0.floor() as i32 - 2).max(0);
        let max_y = (y1.ceil() as i32 + 2).min(self.height as i32);

        for y in min_y..max_y {
            let py = y as f32 + 0.5;
            for x in min_x..max_x {
                let px = x as f32 + 0.5;
                let d = sd_rounded_box(px - cx, py - cy, hx, hy, r);
                if d < 0.75 {
                    let cov = (0.75 - d) / 1.5;
                    self.blend_pixel(x, y, c, cov);
                }
            }
        }
    }
}

fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

struct RowLayout {
    entry_index: usize,
    top: i32,
    bottom: i32,
    selectable: bool,
}

struct PopupState {
    items: Vec<PopupEntry>,
    rows: Vec<RowLayout>,
    scale: f32,
    pad_px: i32,
    text_pad_x: i32,
    colors: ThemeColors,
    base_logfont: LOGFONTW,
    hovered: Option<usize>,
    pressed: Option<usize>,
    tracking_leave: bool,
    armed: bool,
    chosen: Option<usize>,
    done: bool,
}

impl PopupState {
    fn hit_test(&self, x: i32, y: i32, width: i32) -> Option<usize> {
        if x < self.pad_px || x >= width - self.pad_px {
            return None;
        }
        self.rows
            .iter()
            .position(|row| row.selectable && y >= row.top && y < row.bottom)
    }

    fn move_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| r.selectable.then_some(idx))
            .collect();
        if selectable.is_empty() {
            return;
        }
        let next = match self
            .hovered
            .and_then(|h| selectable.iter().position(|&i| i == h))
        {
            Some(pos) => {
                let len = selectable.len() as isize;
                selectable[(pos as isize + delta).rem_euclid(len) as usize]
            }
            None => {
                if delta >= 0 {
                    selectable[0]
                } else {
                    *selectable.last().unwrap()
                }
            }
        };
        self.hovered = Some(next);
    }

    fn activate_row(&mut self, row_idx: usize) {
        if let Some(row) = self.rows.get(row_idx)
            && row.selectable
            && let Some(PopupEntry::Item { id, .. }) = self.items.get(row.entry_index)
        {
            self.chosen = Some(*id);
            self.done = true;
        }
    }
}

/// Returns the explicit ClearType UI font face for the active UI locale so
/// English Windows never falls back to Japanese glyphs for Simplified Chinese.
pub(crate) fn menu_font_face(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "Microsoft YaHei UI",
        UiLocale::En => "Segoe UI",
    }
}

unsafe extern "system" fn owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: default Win32 message processing for the hidden owner HWND.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Creates the persistent hidden owner HWND on the main UI thread.
pub(crate) fn init() {
    if HOST_HWND.load(Ordering::Acquire) != 0 {
        return;
    }

    let class_name = w!("AnyRemote.TrayMenuOwner");
    // SAFETY: registers a hidden owner window class and creates one persistent
    // owner HWND on the main UI thread for the DWM-rounded popup menu.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let hinstance = HINSTANCE(module.0);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(owner_wnd_proc),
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
        HOST_TID.store(GetCurrentThreadId(), Ordering::Release);
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
    }
}

/// Destroys the persistent owner HWND during app shutdown.
pub(crate) fn shutdown() {
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        // SAFETY: destroys the persistent HWND created in `init()`.
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut _));
        }
    }
}

/// Displays the Windows 11 Fluent DWM-rounded tray menu at the cursor.
/// Runs synchronously when invoked on the UI thread (the standard Win32
/// `WM_RBUTTONUP` path) so Explorer's transient foreground grant stays active.
pub(crate) fn show_for_tray_click(
    app: &AppHandle,
    on_select: impl FnOnce(TrayCommand) + Send + 'static,
) {
    let host_tid = HOST_TID.load(Ordering::Acquire);
    // SAFETY: read-only current thread ID query.
    let current_tid = unsafe { GetCurrentThreadId() };

    if host_tid != 0 && current_tid == host_tid {
        if let Some(command) = show_popup_at_cursor() {
            on_select(command);
        }
        return;
    }

    if let Err(error) = app.run_on_main_thread(move || {
        if HOST_HWND.load(Ordering::Acquire) == 0 {
            init();
        }
        if let Some(command) = show_popup_at_cursor() {
            on_select(command);
        }
    }) {
        diagnostic!("Cannot open tray context menu: {error}");
    }
}

fn ensure_popup_class_registered() {
    REGISTER_POPUP_CLASS.call_once(|| {
        // SAFETY: registers popup window class once. Omits `CS_DROPSHADOW`
        // because Windows 11 DWM supplies native rounded shadows automatically
        // when `DWMWCP_ROUND` is applied.
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            let hinstance = HINSTANCE(module.0);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(popup_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("AnyRemote.FluentTrayMenu"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        }
    });
}

fn show_popup_at_cursor() -> Option<TrayCommand> {
    let owner_raw = HOST_HWND.load(Ordering::Acquire);
    if owner_raw == 0 {
        return None;
    }
    let owner = HWND(owner_raw as *mut _);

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
    // SAFETY: reads cursor position for tray popup anchoring.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return None;
    }

    let dpi = monitor_dpi_at(pt).max(96);
    let scale = dpi as f32 / 96.0;
    let s = |dip: f32| (dip * scale).round() as i32;

    let locale = anyremote_debug_client::ui_locale();
    let items = menu_entries(locale);
    let colors = ThemeColors::fluent(system_uses_light_theme());
    let base_logfont = native_menu_logfont(dpi);

    // Uniform 4 DIP outer padding -> concentric 4 DIP hover pills inside 8 DIP DWM corners.
    let pad_px = s(4.0).max(2);
    let row_h = s(28.0);
    let sep_h = s(9.0);
    let text_pad_x = s(12.0);
    let min_w = s(128.0);

    let mut max_item_w = 0i32;
    for entry in &items {
        if let PopupEntry::Item {
            label, font_face, ..
        } = entry
        {
            let tw = measure_text_width(owner, label, &base_logfont, font_face) as i32;
            max_item_w = max_item_w.max(text_pad_x * 2 + tw);
        }
    }
    let menu_w = (pad_px * 2 + max_item_w).max(min_w);

    let mut rows = Vec::with_capacity(items.len());
    let mut y = pad_px;
    for (idx, entry) in items.iter().enumerate() {
        match entry {
            PopupEntry::Item { .. } => {
                rows.push(RowLayout {
                    entry_index: idx,
                    top: y,
                    bottom: y + row_h,
                    selectable: true,
                });
                y += row_h;
            }
            PopupEntry::Separator => {
                rows.push(RowLayout {
                    entry_index: idx,
                    top: y,
                    bottom: y + sep_h,
                    selectable: false,
                });
                y += sep_h;
            }
        }
    }
    let menu_h = y + pad_px;

    let (win_x, win_y) = clamp_popup_position((pt.x, pt.y - menu_h), (menu_w, menu_h), pt, scale);

    ensure_popup_class_registered();

    let mut state = Box::new(PopupState {
        items,
        rows,
        scale,
        pad_px,
        text_pad_x,
        colors,
        base_logfont,
        hovered: None,
        pressed: None,
        tracking_leave: false,
        armed: false,
        chosen: None,
        done: false,
    });

    // SAFETY: creates and drives a transient Win11 DWM-rounded WS_POPUP modal menu.
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return None;
        };
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("AnyRemote.FluentTrayMenu"),
            PCWSTR::null(),
            WS_POPUP,
            win_x,
            win_y,
            menu_w,
            menu_h,
            Some(owner),
            None,
            Some(HINSTANCE(module.0)),
            None,
        ) else {
            return None;
        };

        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let dark_val = BOOL::from(colors.dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_val).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const colors.border_dwm).cast(),
            size_of::<COLORREF>() as u32,
        );

        let state_ptr: *mut PopupState = &mut *state;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(Some(hwnd), None, false);
        state.armed = true;

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let chosen = state.chosen;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        chosen.and_then(command_from_id)
    }
}

fn clamp_popup_position(
    raw: (i32, i32),
    size: (i32, i32),
    anchor: POINT,
    scale: f32,
) -> (i32, i32) {
    let (raw_x, raw_y) = raw;
    let (w, h) = size;
    let margin = (4.0 * scale).round() as i32;
    // SAFETY: queries monitor bounds containing the anchor point.
    unsafe {
        let hmon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return (raw_x, raw_y);
        }
        let bounds = mi.rcMonitor;
        let min_x = bounds.left + margin;
        let max_x = (bounds.right - margin - w).max(min_x);
        let min_y = bounds.top + margin;
        let max_y = (bounds.bottom - margin - h).max(min_y);
        (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
    }
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds the live PopupState pointer for this modal popup.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupState };
    if ptr.is_null() {
        // SAFETY: default Win32 message handling before/after userdata attachment.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: pointer remains valid for the lifetime of the synchronous modal loop.
    let state = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_ACTIVATE => {
            if state.armed && (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                state.done = true;
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            if state.armed {
                state.done = true;
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !state.tracking_leave {
                state.tracking_leave = true;
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: registers WM_MOUSELEAVE tracking on this owned popup HWND.
                unsafe {
                    let _ = TrackMouseEvent(&mut tme);
                }
            }
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut crc = RECT::default();
            // SAFETY: reads client dimensions of owned popup HWND.
            unsafe {
                let _ = GetClientRect(hwnd, &mut crc);
            }
            let next = state.hit_test(x, y, crc.right - crc.left);
            if next != state.hovered {
                state.hovered = next;
                // SAFETY: requests repaint of owned popup HWND.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.tracking_leave = false;
            if state.hovered.is_some() || state.pressed.is_some() {
                state.hovered = None;
                state.pressed = None;
                // SAFETY: requests repaint of owned popup HWND.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut crc = RECT::default();
            // SAFETY: reads client dimensions of owned popup HWND.
            unsafe {
                let _ = GetClientRect(hwnd, &mut crc);
            }
            state.pressed = state.hit_test(x, y, crc.right - crc.left);
            // SAFETY: requests repaint of owned popup HWND.
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut crc = RECT::default();
            // SAFETY: reads client dimensions of owned popup HWND.
            unsafe {
                let _ = GetClientRect(hwnd, &mut crc);
            }
            let hit = state.hit_test(x, y, crc.right - crc.left);
            let pressed = state.pressed.take();
            if let Some(row_idx) = hit
                && (pressed.is_none() || pressed == Some(row_idx))
            {
                state.activate_row(row_idx);
            } else {
                // SAFETY: requests repaint of owned popup HWND.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                state.done = true;
            } else if vk == VK_DOWN.0 {
                state.move_selection(1);
                // SAFETY: requests repaint of owned popup HWND.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if vk == VK_UP.0 {
                state.move_selection(-1);
                // SAFETY: requests repaint of owned popup HWND.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if (vk == VK_RETURN.0 || vk == VK_SPACE.0)
                && let Some(row_idx) = state.hovered
            {
                state.activate_row(row_idx);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint_popup_menu(hwnd, state);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            state.done = true;
            // SAFETY: forwards WM_NCDESTROY to default Win32 handler.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // SAFETY: forwards remaining messages to default Win32 handler.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_popup_menu(hwnd: HWND, state: &PopupState) {
    let mut ps = PAINTSTRUCT::default();
    let mut crc = RECT::default();
    let pad = state.pad_px;
    let pill_r = 4.0 * state.scale; // Concentric with 8 DIP DWM outer corners (8 - 4 = 4 DIP).

    // SAFETY: double-buffered software Surface + ClearType GDI text composite on WM_PAINT.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let _ = GetClientRect(hwnd, &mut crc);
        let w = (crc.right - crc.left).max(1) as usize;
        let h = (crc.bottom - crc.top).max(1) as usize;

        let mut surface = Surface::new(w, h);
        surface.clear(state.colors.bg);

        for (row_idx, row) in state.rows.iter().enumerate() {
            match &state.items[row.entry_index] {
                PopupEntry::Separator => {
                    let sep_y = (row.top + row.bottom) / 2;
                    surface.fill_rect_opaque(0, sep_y, w as i32, sep_y + 1, state.colors.sep);
                }
                PopupEntry::Item { .. } => {
                    let is_pressed =
                        state.pressed == Some(row_idx) && state.hovered == Some(row_idx);
                    let is_hovered = state.hovered == Some(row_idx);
                    if is_pressed || is_hovered {
                        let fill = if is_pressed {
                            state.colors.press_bg
                        } else {
                            state.colors.hover_bg
                        };
                        surface.fill_rounded_rect(
                            pad as f32,
                            row.top as f32,
                            (w as i32 - pad) as f32,
                            row.bottom as f32,
                            pill_r,
                            fill,
                        );
                    }
                }
            }
        }

        let mem_dc = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, w as i32, h as i32);
        let old_bmp = SelectObject(mem_dc, HGDIOBJ(bmp.0));

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = SetDIBitsToDevice(
            mem_dc,
            0,
            0,
            w as u32,
            h as u32,
            0,
            0,
            0,
            h as u32,
            surface.bgra.as_ptr().cast(),
            &bmi,
            DIB_RGB_COLORS,
        );

        let _ = SetBkMode(mem_dc, TRANSPARENT);
        let _ = SetTextColor(mem_dc, state.colors.fg);

        let text_left = pad + state.text_pad_x;
        let text_right = (w as i32 - pad - state.text_pad_x).max(text_left);

        for row in &state.rows {
            if let PopupEntry::Item {
                label, font_face, ..
            } = &state.items[row.entry_index]
            {
                let font = create_font_from_base(&state.base_logfont, font_face);
                let old_f = SelectObject(mem_dc, HGDIOBJ(font.0));
                let mut text_rc = RECT {
                    left: text_left,
                    top: row.top,
                    right: text_right,
                    bottom: row.bottom,
                };
                let mut text_u16: Vec<u16> = label.encode_utf16().collect();
                let _ = DrawTextW(
                    mem_dc,
                    &mut text_u16,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                let _ = SelectObject(mem_dc, old_f);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }

        let _ = BitBlt(hdc, 0, 0, w as i32, h as i32, Some(mem_dc), 0, 0, SRCCOPY);

        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn native_menu_logfont(dpi: u32) -> LOGFONTW {
    let mut ncm = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: queries native DPI-scaled Win32 menu font metrics into `ncm`.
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

    if ok && ncm.lfMenuFont.lfHeight != 0 {
        let mut lf = ncm.lfMenuFont;
        lf.lfQuality = CLEARTYPE_QUALITY;
        lf
    } else {
        let scale = dpi.max(96) as f32 / 96.0;
        LOGFONTW {
            lfHeight: -((12.0 * scale).round() as i32),
            lfWeight: 400,
            lfCharSet: DEFAULT_CHARSET,
            lfQuality: CLEARTYPE_QUALITY,
            ..Default::default()
        }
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

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_explicit_locale_font_and_maps_commands() {
        assert_eq!(menu_font_face(UiLocale::ZhCn), "Microsoft YaHei UI");
        assert_eq!(menu_font_face(UiLocale::En), "Segoe UI");
        assert_eq!(
            command_from_id(CMD_DISCONNECT),
            Some(TrayCommand::Disconnect)
        );
        assert_eq!(
            command_from_id(CMD_SETTINGS),
            Some(TrayCommand::OpenSettings)
        );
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

    #[test]
    fn popup_state_hit_test_and_keyboard_navigation_skip_separators() {
        let mut state = PopupState {
            items: menu_entries(UiLocale::ZhCn),
            rows: vec![
                RowLayout {
                    entry_index: 0,
                    top: 4,
                    bottom: 32,
                    selectable: true,
                },
                RowLayout {
                    entry_index: 1,
                    top: 32,
                    bottom: 41,
                    selectable: false,
                },
                RowLayout {
                    entry_index: 2,
                    top: 41,
                    bottom: 69,
                    selectable: true,
                },
                RowLayout {
                    entry_index: 3,
                    top: 69,
                    bottom: 97,
                    selectable: true,
                },
            ],
            scale: 1.0,
            pad_px: 4,
            text_pad_x: 12,
            colors: ThemeColors::fluent(false),
            base_logfont: LOGFONTW::default(),
            hovered: None,
            pressed: None,
            tracking_leave: false,
            armed: true,
            chosen: None,
            done: false,
        };

        assert_eq!(state.hit_test(2, 16, 140), None);
        assert_eq!(state.hit_test(20, 16, 140), Some(0));
        assert_eq!(state.hit_test(20, 36, 140), None);
        assert_eq!(state.hit_test(20, 50, 140), Some(2));

        state.move_selection(1);
        assert_eq!(state.hovered, Some(0));
        state.move_selection(1);
        assert_eq!(state.hovered, Some(2));
        state.move_selection(1);
        assert_eq!(state.hovered, Some(3));
        state.move_selection(1);
        assert_eq!(state.hovered, Some(0));
        state.move_selection(-1);
        assert_eq!(state.hovered, Some(3));

        state.activate_row(3);
        assert_eq!(state.chosen, Some(CMD_QUIT));
        assert!(state.done);
    }
}
