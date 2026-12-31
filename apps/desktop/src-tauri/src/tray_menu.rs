//! Native Windows system tray icon (`Shell_NotifyIconW`) and Windows 11
//! DWM-rounded Fluent popup menu with deterministic CJK font linking, aligned
//! with `vr-companion`.
//!
//! Why own the tray icon directly via `Shell_NotifyIconW` instead of
//! `tauri::tray::TrayIconBuilder`?
//! - `tray-icon 0.25` calls `Shell_NotifyIconGetRect` on every click and drops
//!   the event if it fails (common in Windows 11's `^` overflow tray as the
//!   flyout closes, or across monitor/DPI switches).
//! - Handling `WM_LBUTTONUP` / `WM_LBUTTONDBLCLK` / `WM_RBUTTONUP` directly on
//!   the main UI thread WndProc preserves Explorer's synchronous foreground
//!   grant so both left-click Launcher activation and right-click popup focus
//!   work deterministically.
//!
//! Why a DWM-rounded `WS_POPUP` instead of Win32 `HMENU` (`TrackPopupMenuEx`)?
//! - Standard `MF_STRING` `HMENU` hardcodes `Segoe UI`, whose `FontLink` table
//!   on English Windows 11 mixes Japanese glyphs with `Microsoft YaHei UI`.
//! - Switching any `HMENU` item to `MFT_OWNERDRAW` drops Windows 11's outer
//!   `#32768` menu window back to classic square borders and uneven padding.

use anyremote_debug_client::UiLocale;
use std::{
    ffi::c_void,
    mem::size_of,
    sync::{
        Mutex, Once, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    },
};
use tauri::{AppHandle, Manager};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, TRUE, WPARAM},
        Graphics::{
            Dwm::{
                DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
            },
            Gdi::{
                BI_BITFIELDS, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BITMAPV5HEADER, BeginPaint,
                BitBlt, CLEARTYPE_QUALITY, CreateBitmap, CreateCompatibleBitmap,
                CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DEFAULT_CHARSET,
                DIB_RGB_COLORS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
                DeleteObject, DrawTextW, EndPaint, GetDC, GetMonitorInfoW, GetTextExtentPoint32W,
                HFONT, HGDIOBJ, InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST,
                MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT, ReleaseDC,
                SRCCOPY, SelectObject, SetBkMode, SetDIBitsToDevice, SetTextColor, TRANSPARENT,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::GetCurrentThreadId,
        },
        UI::{
            HiDpi::{
                GetDpiForMonitor, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI,
                SystemParametersInfoForDpi,
            },
            Input::KeyboardAndMouse::{
                TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_RETURN,
                VK_SPACE, VK_UP,
            },
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CS_HREDRAW, CS_VREDRAW,
                ChangeWindowMessageFilterEx, CreateIconIndirect, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
                GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON, ICONINFO, IDC_ARROW,
                LoadCursorW, MSG, MSGFLT_ALLOW, NONCLIENTMETRICSW, PostMessageW, RegisterClassExW,
                RegisterWindowMessageW, SM_CXSMICON, SPI_GETNONCLIENTMETRICS, SW_SHOW,
                SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WA_INACTIVE,
                WM_ACTIVATE, WM_APP, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS,
                WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY,
                WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

const TRAY_UID: u32 = 1;
const WM_APP_TRAY: u32 = WM_APP + 0x51;
const WM_APP_OPEN_LAUNCHER: u32 = WM_APP + 0x52;
const WM_MOUSELEAVE: u32 = 0x02A3;
const MAX_REMOTE_LABEL_CHARS: usize = 28;

static REGISTER_POPUP_CLASS: Once = Once::new();
static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static HOST_TID: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static TRAY_ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);
static TRAY_ICON_EDGE: AtomicU32 = AtomicU32::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static TRAY_APP: OnceLock<Mutex<Option<AppHandle>>> = OnceLock::new();
static TRAY_TOOLTIP: OnceLock<Mutex<String>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TrayRemoteMic {
    pub allowed: bool,
    pub capturing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrayRemoteItem {
    pub id: String,
    pub label: String,
    pub active: bool,
    pub audio_allowed: Option<bool>,
    pub mic: Option<TrayRemoteMic>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrayMenuSnapshot {
    pub remotes: Vec<TrayRemoteItem>,
    pub local_server_connected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    ConnectRemote(String),
    DisconnectRemote(String),
    ToggleRemoteAudio { id: String, enabled: bool },
    ToggleRemoteMicrophone { id: String, enabled: bool },
    DisconnectAllRemotes,
    DisconnectLocalServer,
    OpenSettings,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PopupEntry {
    Item {
        command: TrayCommand,
        label: String,
        font_face: &'static str,
        checked: Option<bool>,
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
    fg_rgba: Rgba,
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
                fg_rgba: Rgba::new(26, 26, 26, 255),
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
                fg_rgba: Rgba::new(255, 255, 255, 255),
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

    /// Draws an anti-aliased Fluent vector checkmark centered at `(cx, cy)` in
    /// the dedicated menu check gutter (matching Win11 `ToggleMenuFlyoutItem`).
    fn draw_checkmark(&mut self, cx: f32, cy: f32, scale: f32, c: Rgba) {
        let a = (cx - 4.3 * scale, cy + 0.2 * scale);
        let b = (cx - 1.3 * scale, cy + 3.2 * scale);
        let d_pt = (cx + 4.5 * scale, cy - 3.1 * scale);
        let half_stroke = (0.65 * scale).max(0.55);

        let pad = (half_stroke + 2.0).ceil();
        let min_x = ((a.0.min(b.0).min(d_pt.0) - pad).floor() as i32).max(0);
        let max_x = ((a.0.max(b.0).max(d_pt.0) + pad).ceil() as i32).min(self.width as i32);
        let min_y = ((a.1.min(b.1).min(d_pt.1) - pad).floor() as i32).max(0);
        let max_y = ((a.1.max(b.1).max(d_pt.1) + pad).ceil() as i32).min(self.height as i32);

        for y in min_y..max_y {
            let py = y as f32 + 0.5;
            for x in min_x..max_x {
                let px = x as f32 + 0.5;
                let dist =
                    sd_segment((px, py), a, b).min(sd_segment((px, py), b, d_pt)) - half_stroke;
                if dist < 0.75 {
                    let cov = (0.75 - dist) / 1.5;
                    self.blend_pixel(x, y, c, cov);
                }
            }
        }
    }
}

fn sd_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = p.0 - a.0;
    let pay = p.1 - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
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
    check_gutter_px: i32,
    colors: ThemeColors,
    base_logfont: LOGFONTW,
    hovered: Option<usize>,
    pressed: Option<usize>,
    tracking_leave: bool,
    armed: bool,
    chosen: Option<TrayCommand>,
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
            && let Some(PopupEntry::Item { command, .. }) = self.items.get(row.entry_index)
        {
            self.chosen = Some(command.clone());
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

fn stored_app() -> Option<AppHandle> {
    TRAY_APP
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()))
}

fn current_tooltip() -> String {
    TRAY_TOOLTIP
        .get_or_init(|| Mutex::new("AnyRemote".to_owned()))
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| "AnyRemote".to_owned())
}

fn primary_tray_icon_edge() -> u32 {
    // SAFETY: queries primary monitor DPI and exact system small-icon pixel width.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            dpi_x
        } else {
            96
        };
        let metric = GetSystemMetricsForDpi(SM_CXSMICON, dpi);
        if metric > 0 {
            (metric as u32).clamp(16, 128)
        } else {
            ((16 * dpi + 48) / 96).clamp(16, 128)
        }
    }
}

fn create_brand_hicon(edge: u32) -> Option<HICON> {
    let resized = crate::icons::render_brand_tray(edge);
    let pixel_count = (edge as usize).checked_mul(edge as usize)?;
    if resized.rgba().len() < pixel_count * 4 {
        return None;
    }
    let rgba = &resized.rgba()[..pixel_count * 4];

    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: edge as i32,
        bV5Height: -(edge as i32), // top-down DIB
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
    // SAFETY: allocates a 32bpp top-down DIB section and receives its pixel buffer.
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
        // SAFETY: frees temporary DIB bitmap on null pixel buffer.
        unsafe {
            let _ = DeleteObject(color_bmp.into());
        }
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

    // SAFETY: allocates matching 1bpp mask bitmap for `CreateIconIndirect`.
    let mask_bmp = unsafe { CreateBitmap(edge as i32, edge as i32, 1, 1, None) };
    if mask_bmp.is_invalid() {
        // SAFETY: frees temporary DIB bitmap on failure.
        unsafe {
            let _ = DeleteObject(color_bmp.into());
        }
        return None;
    }

    let info = ICONINFO {
        fIcon: TRUE,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    // SAFETY: `CreateIconIndirect` clones both bitmaps into an owned `HICON`.
    let hicon = unsafe { CreateIconIndirect(&info) }.ok();
    // SAFETY: temporary GDI bitmaps are no longer needed after `CreateIconIndirect`.
    unsafe {
        let _ = DeleteObject(mask_bmp.into());
        let _ = DeleteObject(color_bmp.into());
    }
    hicon.filter(|icon| !icon.is_invalid())
}

fn ensure_tray_hicon(force_refresh: bool) -> HICON {
    let target_edge = primary_tray_icon_edge();
    let existing = TRAY_ICON_HANDLE.load(Ordering::Acquire);
    let existing_edge = TRAY_ICON_EDGE.load(Ordering::Acquire);
    if existing != 0 && !force_refresh && existing_edge == target_edge {
        return HICON(existing as *mut c_void);
    }
    if let Some(new_icon) = create_brand_hicon(target_edge) {
        let prev = TRAY_ICON_HANDLE.swap(new_icon.0 as isize, Ordering::AcqRel);
        TRAY_ICON_EDGE.store(target_edge, Ordering::Release);
        if prev != 0 {
            // SAFETY: destroys the superseded `HICON` created by `create_brand_hicon`.
            unsafe {
                let _ = DestroyIcon(HICON(prev as *mut c_void));
            }
        }
        return new_icon;
    }
    HICON(existing as *mut c_void)
}

fn build_notify_icon_data(hwnd: HWND, hicon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: hicon,
        ..Default::default()
    };
    let wide: Vec<u16> = tooltip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..wide.len()].copy_from_slice(&wide);
    nid
}

fn register_native_tray_icon(hwnd: HWND, modify_only: bool) {
    let hicon = ensure_tray_hicon(false);
    if hicon.is_invalid() {
        return;
    }
    let tooltip = current_tooltip();
    let nid = build_notify_icon_data(hwnd, hicon, &tooltip);
    // SAFETY: registers or updates the process's own shell notification icon.
    unsafe {
        if modify_only {
            if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
        } else if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

fn collect_tray_snapshot(app: &AppHandle) -> TrayMenuSnapshot {
    let remotes = app
        .try_state::<crate::host::Host>()
        .map(|host| host.tray_remotes())
        .unwrap_or_default();
    let local_server_connected = crate::local_server::has_active_client(app);
    TrayMenuSnapshot {
        remotes,
        local_server_connected,
    }
}

unsafe extern "system" fn owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if taskbar_created != 0 && msg == taskbar_created {
        register_native_tray_icon(hwnd, false);
        return LRESULT(0);
    }

    match msg {
        WM_DISPLAYCHANGE => {
            let prev_edge = TRAY_ICON_EDGE.load(Ordering::Acquire);
            if primary_tray_icon_edge() != prev_edge {
                register_native_tray_icon(hwnd, true);
            }
            LRESULT(0)
        }
        WM_APP_OPEN_LAUNCHER => {
            if let Some(app) = stored_app() {
                crate::launcher::toggle_or_report(&app);
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    if MENU_OPEN.load(Ordering::Acquire) {
                        // Let the modal tray popup unwind and destroy cleanly before opening.
                        // SAFETY: posts a wakeup message to our own persistent tray owner HWND.
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_APP_OPEN_LAUNCHER,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    } else if let Some(app) = stored_app() {
                        crate::launcher::toggle_or_report(&app);
                    }
                }
                WM_RBUTTONUP => {
                    if let Some(app) = stored_app() {
                        let snapshot = collect_tray_snapshot(&app);
                        if let Some(command) = show_popup_at_cursor(&snapshot) {
                            crate::launcher::dispatch_tray_command(&app, command);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        // SAFETY: default Win32 message processing for the hidden owner HWND.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Creates the persistent hidden owner HWND and native `Shell_NotifyIconW` tray
/// icon on the main UI thread.
pub(crate) fn init(app: AppHandle) -> Result<(), String> {
    {
        let slot = TRAY_APP.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(app);
        }
    }
    if HOST_HWND.load(Ordering::Acquire) != 0 {
        return Ok(());
    }

    let class_name = w!("AnyRemote.TrayMenuOwner");
    // SAFETY: registers a hidden owner window class, creates one persistent
    // owner HWND on the main UI thread, and registers the system tray icon.
    unsafe {
        let module = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let hinstance = HINSTANCE(module.0);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(owner_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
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
        )
        .map_err(|e| format!("CreateWindowExW(TrayMenuOwner): {e}"))?;

        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED_MSG.store(taskbar_created, Ordering::Release);
        if taskbar_created != 0 {
            let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, None);
        }

        HOST_TID.store(GetCurrentThreadId(), Ordering::Release);
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
        register_native_tray_icon(hwnd, false);
    }
    Ok(())
}

/// Updates the native system tray icon tooltip text.
pub(crate) fn set_tooltip(app: &AppHandle, tooltip: &str) {
    {
        let slot = TRAY_TOOLTIP.get_or_init(|| Mutex::new("AnyRemote".to_owned()));
        if let Ok(mut guard) = slot.lock() {
            *guard = tooltip.to_owned();
        }
    }
    let raw = HOST_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let host_tid = HOST_TID.load(Ordering::Acquire);
    // SAFETY: read-only current thread ID query.
    let current_tid = unsafe { GetCurrentThreadId() };
    if host_tid != 0 && current_tid == host_tid {
        register_native_tray_icon(HWND(raw as *mut c_void), true);
    } else {
        let _ = app.run_on_main_thread(move || {
            let live = HOST_HWND.load(Ordering::Acquire);
            if live != 0 {
                register_native_tray_icon(HWND(live as *mut c_void), true);
            }
        });
    }
}

/// Removes the tray icon and destroys the persistent owner HWND during shutdown.
pub(crate) fn shutdown() {
    if let Some(slot) = TRAY_APP.get()
        && let Ok(mut guard) = slot.lock()
    {
        guard.take();
    }
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        let hwnd = HWND(raw as *mut c_void);
        let nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        // SAFETY: removes our own tray icon and destroys our persistent owner HWND.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            let _ = DestroyWindow(hwnd);
        }
    }
    let icon_raw = TRAY_ICON_HANDLE.swap(0, Ordering::AcqRel);
    TRAY_ICON_EDGE.store(0, Ordering::Release);
    if icon_raw != 0 {
        // SAFETY: destroys owned tray `HICON` created via `CreateIconIndirect`.
        unsafe {
            let _ = DestroyIcon(HICON(icon_raw as *mut c_void));
        }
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

fn show_popup_at_cursor(snapshot: &TrayMenuSnapshot) -> Option<TrayCommand> {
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
    let items = menu_entries(locale, snapshot);
    let colors = ThemeColors::fluent(system_uses_light_theme());
    let base_logfont = native_menu_logfont(dpi);

    // Uniform 4 DIP outer padding -> concentric 4 DIP hover pills inside 8 DIP DWM corners.
    let pad_px = s(4.0).max(2);
    let row_h = s(30.0);
    let sep_h = s(9.0);
    let text_pad_x = s(12.0);
    let has_check_column = items.iter().any(|e| {
        matches!(
            e,
            PopupEntry::Item {
                checked: Some(_),
                ..
            }
        )
    });
    let check_gutter_px = if has_check_column { s(24.0) } else { 0 };
    let min_w = s(128.0);

    let mut max_item_w = 0i32;
    for entry in &items {
        if let PopupEntry::Item {
            label, font_face, ..
        } = entry
        {
            let tw = measure_text_width(owner, label, &base_logfont, font_face) as i32;
            max_item_w = max_item_w.max(text_pad_x * 2 + check_gutter_px + tw);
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
        check_gutter_px,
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

        let chosen = state.chosen.take();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        chosen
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
                PopupEntry::Item { checked, .. } => {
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
                    if *checked == Some(true) && state.check_gutter_px > 0 {
                        let cx = (pad + state.text_pad_x) as f32 + 6.0 * state.scale;
                        let cy = (row.top + row.bottom) as f32 * 0.5;
                        surface.draw_checkmark(cx, cy, state.scale, state.colors.fg_rgba);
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

        let text_left = pad + state.text_pad_x + state.check_gutter_px;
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

fn truncate_remote_label(label: &str) -> String {
    let trimmed = label.trim();
    if trimmed.chars().count() <= MAX_REMOTE_LABEL_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(MAX_REMOTE_LABEL_CHARS - 1).collect();
    out.push('…');
    out
}

fn menu_entries(locale: UiLocale, snapshot: &TrayMenuSnapshot) -> Vec<PopupEntry> {
    let font_face = menu_font_face(locale);
    let mut entries = Vec::new();
    let multi_remote = snapshot.remotes.len() > 1;
    let include_remote_name = multi_remote || snapshot.local_server_connected;

    for remote in &snapshot.remotes {
        let label = if include_remote_name {
            let name = truncate_remote_label(&remote.label);
            match (locale, remote.active) {
                (UiLocale::En, true) => format!("Disconnect {name}"),
                (UiLocale::En, false) => format!("Connect {name}"),
                (UiLocale::ZhCn, true) => format!("断开 {name}"),
                (UiLocale::ZhCn, false) => format!("连接 {name}"),
            }
        } else {
            match (locale, remote.active) {
                (UiLocale::En, true) => "Disconnect".to_owned(),
                (UiLocale::En, false) => "Connect".to_owned(),
                (UiLocale::ZhCn, true) => "断开连接".to_owned(),
                (UiLocale::ZhCn, false) => "连接".to_owned(),
            }
        };
        let command = if remote.active {
            TrayCommand::DisconnectRemote(remote.id.clone())
        } else {
            TrayCommand::ConnectRemote(remote.id.clone())
        };
        entries.push(PopupEntry::Item {
            command,
            label,
            font_face,
            checked: None,
        });
        if remote.active
            && let Some(audio_allowed) = remote.audio_allowed
        {
            let name = truncate_remote_label(&remote.label);
            let audio_label = if multi_remote {
                match locale {
                    UiLocale::En => format!("Remote audio · {name}"),
                    UiLocale::ZhCn => format!("远端音频 · {name}"),
                }
            } else {
                match locale {
                    UiLocale::En => "Remote audio".to_owned(),
                    UiLocale::ZhCn => "远端音频".to_owned(),
                }
            };
            entries.push(PopupEntry::Item {
                command: TrayCommand::ToggleRemoteAudio {
                    id: remote.id.clone(),
                    enabled: !audio_allowed,
                },
                label: audio_label,
                font_face,
                checked: Some(audio_allowed),
            });
        }
        if remote.active
            && let Some(mic) = remote.mic
        {
            let name = truncate_remote_label(&remote.label);
            let mic_label = if multi_remote {
                match (locale, mic.allowed && mic.capturing) {
                    (UiLocale::En, true) => format!("Forward microphone · {name} (Live)"),
                    (UiLocale::En, false) => format!("Forward microphone · {name}"),
                    (UiLocale::ZhCn, true) => format!("转发麦克风 · {name}（录音中）"),
                    (UiLocale::ZhCn, false) => format!("转发麦克风 · {name}"),
                }
            } else {
                match (locale, mic.allowed && mic.capturing) {
                    (UiLocale::En, true) => "Forward microphone (Live)".to_owned(),
                    (UiLocale::En, false) => "Forward microphone".to_owned(),
                    (UiLocale::ZhCn, true) => "转发麦克风（录音中）".to_owned(),
                    (UiLocale::ZhCn, false) => "转发麦克风".to_owned(),
                }
            };
            entries.push(PopupEntry::Item {
                command: TrayCommand::ToggleRemoteMicrophone {
                    id: remote.id.clone(),
                    enabled: !mic.allowed,
                },
                label: mic_label,
                font_face,
                checked: Some(mic.allowed),
            });
        }
    }

    let active_remote_count = snapshot.remotes.iter().filter(|r| r.active).count();
    if active_remote_count >= 2 {
        entries.push(PopupEntry::Item {
            command: TrayCommand::DisconnectAllRemotes,
            label: match locale {
                UiLocale::En => "Disconnect All".to_owned(),
                UiLocale::ZhCn => "全部断开".to_owned(),
            },
            font_face,
            checked: None,
        });
    }

    if snapshot.local_server_connected {
        entries.push(PopupEntry::Item {
            command: TrayCommand::DisconnectLocalServer,
            label: match locale {
                UiLocale::En => "Disconnect This PC".to_owned(),
                UiLocale::ZhCn => "断开本机被控".to_owned(),
            },
            font_face,
            checked: None,
        });
    }

    if !entries.is_empty() {
        entries.push(PopupEntry::Separator);
    }

    let (settings, quit) = match locale {
        UiLocale::En => ("Settings...", "Exit"),
        UiLocale::ZhCn => ("设置...", "退出"),
    };
    entries.push(PopupEntry::Item {
        command: TrayCommand::OpenSettings,
        label: settings.to_owned(),
        font_face,
        checked: None,
    });
    entries.push(PopupEntry::Item {
        command: TrayCommand::Quit,
        label: quit.to_owned(),
        font_face,
        checked: None,
    });
    entries
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(id: &str, label: &str, active: bool) -> TrayRemoteItem {
        TrayRemoteItem {
            id: id.into(),
            label: label.into(),
            active,
            audio_allowed: None,
            mic: None,
        }
    }

    #[test]
    fn selects_explicit_locale_font() {
        assert_eq!(menu_font_face(UiLocale::ZhCn), "Microsoft YaHei UI");
        assert_eq!(menu_font_face(UiLocale::En), "Segoe UI");
    }

    #[test]
    fn omits_connection_section_when_no_remotes_and_no_local_client() {
        let empty = TrayMenuSnapshot::default();
        let zh = menu_entries(UiLocale::ZhCn, &empty);
        assert_eq!(
            zh,
            vec![
                PopupEntry::Item {
                    command: TrayCommand::OpenSettings,
                    label: "设置...".into(),
                    font_face: "Microsoft YaHei UI",
                    checked: None,
                },
                PopupEntry::Item {
                    command: TrayCommand::Quit,
                    label: "退出".into(),
                    font_face: "Microsoft YaHei UI",
                    checked: None,
                },
            ]
        );
    }

    #[test]
    fn single_remote_flips_between_connect_and_disconnect() {
        let offline = TrayMenuSnapshot {
            remotes: vec![remote("r1", "Work PC", false)],
            local_server_connected: false,
        };
        let zh_off = menu_entries(UiLocale::ZhCn, &offline);
        assert_eq!(
            zh_off[0],
            PopupEntry::Item {
                command: TrayCommand::ConnectRemote("r1".into()),
                label: "连接".into(),
                font_face: "Microsoft YaHei UI",
                checked: None,
            }
        );
        assert_eq!(zh_off[1], PopupEntry::Separator);

        let en_off = menu_entries(UiLocale::En, &offline);
        assert_eq!(
            en_off[0],
            PopupEntry::Item {
                command: TrayCommand::ConnectRemote("r1".into()),
                label: "Connect".into(),
                font_face: "Segoe UI",
                checked: None,
            }
        );

        let online = TrayMenuSnapshot {
            remotes: vec![remote("r1", "Work PC", true)],
            local_server_connected: false,
        };
        let en_on = menu_entries(UiLocale::En, &online);
        assert_eq!(
            en_on[0],
            PopupEntry::Item {
                command: TrayCommand::DisconnectRemote("r1".into()),
                label: "Disconnect".into(),
                font_face: "Segoe UI",
                checked: None,
            }
        );
    }

    #[test]
    fn multi_remote_lists_per_remote_actions_and_disconnect_all_when_two_active() {
        let mixed = TrayMenuSnapshot {
            remotes: vec![remote("r1", "Work PC", true), remote("r2", "Studio", false)],
            local_server_connected: false,
        };
        let en_mixed = menu_entries(UiLocale::En, &mixed);
        assert_eq!(en_mixed.len(), 5);
        assert_eq!(
            en_mixed[0],
            PopupEntry::Item {
                command: TrayCommand::DisconnectRemote("r1".into()),
                label: "Disconnect Work PC".into(),
                font_face: "Segoe UI",
                checked: None,
            }
        );
        assert_eq!(
            en_mixed[1],
            PopupEntry::Item {
                command: TrayCommand::ConnectRemote("r2".into()),
                label: "Connect Studio".into(),
                font_face: "Segoe UI",
                checked: None,
            }
        );
        assert_eq!(en_mixed[2], PopupEntry::Separator);

        let both_active = TrayMenuSnapshot {
            remotes: vec![remote("r1", "Work PC", true), remote("r2", "Studio", true)],
            local_server_connected: true,
        };
        let zh_both = menu_entries(UiLocale::ZhCn, &both_active);
        assert_eq!(
            zh_both
                .iter()
                .map(|entry| match entry {
                    PopupEntry::Item { label, .. } => label.as_str(),
                    PopupEntry::Separator => "---",
                })
                .collect::<Vec<_>>(),
            vec![
                "断开 Work PC",
                "断开 Studio",
                "全部断开",
                "断开本机被控",
                "---",
                "设置...",
                "退出",
            ]
        );
    }

    #[test]
    fn truncates_overlong_remote_names_in_tray_menu() {
        let long_name = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let truncated = truncate_remote_label(long_name);
        assert_eq!(truncated.chars().count(), MAX_REMOTE_LABEL_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn popup_state_hit_test_and_keyboard_navigation_skip_separators() {
        let snapshot = TrayMenuSnapshot {
            remotes: vec![remote("r1", "Work PC", true)],
            local_server_connected: false,
        };
        let mut state = PopupState {
            items: menu_entries(UiLocale::ZhCn, &snapshot),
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
            check_gutter_px: 0,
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
        assert_eq!(state.chosen, Some(TrayCommand::Quit));
        assert!(state.done);
    }

    #[test]
    fn toggle_items_use_native_check_column_without_unicode_glyph_prefix() {
        let snap = TrayMenuSnapshot {
            remotes: vec![TrayRemoteItem {
                id: "r1".into(),
                label: "Station".into(),
                active: true,
                audio_allowed: Some(true),
                mic: Some(TrayRemoteMic {
                    allowed: false,
                    capturing: false,
                }),
            }],
            local_server_connected: false,
        };
        let entries = menu_entries(UiLocale::En, &snap);
        assert_eq!(
            entries[1],
            PopupEntry::Item {
                command: TrayCommand::ToggleRemoteAudio {
                    id: "r1".into(),
                    enabled: false,
                },
                label: "Remote audio".into(),
                font_face: "Segoe UI",
                checked: Some(true),
            }
        );
        assert_eq!(
            entries[2],
            PopupEntry::Item {
                command: TrayCommand::ToggleRemoteMicrophone {
                    id: "r1".into(),
                    enabled: true,
                },
                label: "Forward microphone".into(),
                font_face: "Segoe UI",
                checked: Some(false),
            }
        );
        assert!(entries.iter().all(|entry| match entry {
            PopupEntry::Item { label, .. } => !label.contains('✓'),
            PopupEntry::Separator => true,
        }));

        // Verify vector checkmark paints anti-aliased foreground strokes cleanly.
        let mut surface = Surface::new(32, 32);
        let bg = Rgba::new(44, 44, 44, 255);
        surface.clear(bg);
        surface.draw_checkmark(16.0, 16.0, 1.5, Rgba::new(255, 255, 255, 255));
        let lit = surface
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[2] > 180)
            .count();
        assert!(lit >= 12, "expected crisp checkmark pixels, got {lit}");
        // Outer corner remains untouched background.
        assert_eq!(&surface.bgra[0..4], &[44, 44, 44, 255]);
    }
}
