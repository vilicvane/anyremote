//! Native Windows 11 Fluent auto-hide top connection bar for Full Desktop mode.
//!
//! Attached on the desktop viewer's own GUI thread so lifetime, virtual-desktop
//! membership, and visibility remain locked to the remote fullscreen desktop:
//! - Uses a per-pixel alpha layered window (`WS_EX_LAYERED` + `UpdateLayeredWindow`)
//!   instead of DWM `DWMWCP_ROUND` so the slim collapsed pull-tab is never
//!   stretched into Windows 11's ~32px minimum rounded-corner frame.
//! - Both Collapsed (`64×8 DIP`) and Expanded (`auto×36 DIP`) states dock flush
//!   to `monitor.top` (`y = 0`) with flat top edges and rounded bottom corners,
//!   eliminating the top-pixel dead zone that caused hover/collapse oscillation.
//! - Shows briefly (4s) on entry so first-time users immediately see how to open
//!   the Launcher or exit Full Desktop mode; expands on hover/click or
//!   `Ctrl+Alt+Home`; `Exit Desktop` (or `Ctrl+Alt+Pause`) unmaps the remote
//!   display, returns from the dedicated virtual desktop, and restores
//!   surviving previously mapped APP windows.

use crate::shell::jumplist::ShellAction;
use anyremote_debug_client::UiLocale;
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    ptr::null_mut,
    sync::{Once, OnceLock},
    time::{Duration, Instant},
};
use tauri::AppHandle;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
            CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
            DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
            DeleteObject, DrawTextW, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, GetDC, GetMonitorInfoW,
            GetTextExtentPoint32W, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromWindow, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode,
            SetTextColor, TRANSPARENT,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
            },
        },
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_STYLE, GWLP_USERDATA,
                GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowLongW,
                GetWindowRect, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IsIconic, IsWindow,
                IsWindowVisible, KillTimer, LoadCursorW, MA_NOACTIVATE, RegisterClassExW,
                SPI_GETCLIENTAREAANIMATION, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursor,
                SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW,
                ULW_ALPHA, UpdateLayeredWindow, WA_INACTIVE, WM_ACTIVATE, WM_DISPLAYCHANGE,
                WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
                WM_NCDESTROY, WM_SETCURSOR, WM_SHOWWINDOW, WM_TIMER, WM_WINDOWPOSCHANGED,
                WNDCLASSEXW, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

const BAR_CLASS: PCWSTR = w!("AnyRemoteDesktopBarClass");
const OWNER_SUBCLASS_ID: usize = 0x4152_4442; // "ARDB"

const TIMER_INTRO: usize = 1;
const TIMER_EXPAND: usize = 2;
const TIMER_COLLAPSE: usize = 3;
const TIMER_ANIM: usize = 4;

const INTRO_DURATION_MS: u32 = 4_000;
const EXPAND_DWELL_MS: u32 = 160;
const COLLAPSE_DELAY_MS: u32 = 420;
const ANIM_FRAME_MS: u32 = 15;
const ANIM_DURATION_MS: f32 = 180.0;
const MIN_ANIM_DURATION_MS: f32 = 70.0;

const HANDLE_WIDTH_DIP: i32 = 64;
const HANDLE_HEIGHT_DIP: i32 = 7;
const HANDLE_RADIUS_DIP: f32 = 4.0;
const BAR_HEIGHT_DIP: i32 = 31;
const BAR_RADIUS_DIP: f32 = 8.0;
const BAR_PAD_TOP_DIP: i32 = 2;
const BAR_PAD_X_DIP: i32 = 12;
const DOT_SIZE_DIP: i32 = 8;
const MAX_NAME_DIP: i32 = 148;
const BUTTON_HEIGHT_DIP: i32 = 24;
const BUTTON_PAD_X_DIP: i32 = 10;
const BUTTON_GAP_DIP: i32 = 6;
const BUTTON_RADIUS_DIP: f32 = 6.0;

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static CLASS_REG: Once = Once::new();

thread_local! {
    static BARS: RefCell<HashMap<isize, *mut BarState>> = RefCell::new(HashMap::new());
}

pub(crate) fn init(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BarMediaState {
    pub audio_supported: bool,
    pub audio_allowed: bool,
    pub mic_supported: bool,
    pub mic_allowed: bool,
    pub mic_capturing: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BarMode {
    Collapsed,
    Expanded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitZone {
    None,
    Audio,
    Mic,
    Launcher,
    Exit,
}

#[derive(Clone, Copy)]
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

struct Palette {
    bg: Rgba,
    border: Rgba,
    handle_bg: Rgba,
    handle_border: Rgba,
    handle_pill: Rgba,
    mic_live: Rgba,
    divider: Rgba,
    hover_bg: Rgba,
    exit_hover_bg: Rgba,
    fg: u32,
    muted_fg: u32,
    exit_hover_fg: u32,
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

impl Palette {
    fn current() -> Self {
        if system_uses_light_theme() {
            Self {
                bg: Rgba::new(249, 249, 249, 255),
                border: Rgba::new(212, 212, 216, 255),
                handle_bg: Rgba::new(246, 246, 248, 238),
                handle_border: Rgba::new(204, 206, 212, 235),
                handle_pill: Rgba::new(124, 128, 136, 255),
                mic_live: Rgba::new(220, 38, 38, 255),
                divider: Rgba::new(222, 222, 222, 255),
                hover_bg: Rgba::new(234, 234, 234, 255),
                exit_hover_bg: Rgba::new(218, 30, 40, 255),
                fg: rgb(26, 26, 26),
                muted_fg: rgb(118, 122, 130),
                exit_hover_fg: rgb(255, 255, 255),
            }
        } else {
            Self {
                bg: Rgba::new(36, 36, 36, 255),
                border: Rgba::new(68, 68, 72, 255),
                handle_bg: Rgba::new(32, 32, 34, 232),
                handle_border: Rgba::new(72, 72, 78, 225),
                handle_pill: Rgba::new(164, 168, 176, 255),
                mic_live: Rgba::new(239, 68, 68, 255),
                divider: Rgba::new(66, 66, 66, 255),
                hover_bg: Rgba::new(58, 58, 58, 255),
                exit_hover_bg: Rgba::new(218, 30, 40, 255),
                fg: rgb(244, 244, 244),
                muted_fg: rgb(156, 160, 168),
                exit_hover_fg: rgb(255, 255, 255),
            }
        }
    }
}

fn system_uses_light_theme() -> bool {
    let mut key = HKEY::default();
    let subkey = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    // SAFETY: read-only HKCU registry lookup for Windows light/dark theme.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey, Some(0), KEY_READ, &mut key) }.is_err() {
        return false;
    }
    let mut value: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    let name = w!("SystemUsesLightTheme");
    // SAFETY: query 4-byte DWORD value into local stack variable and close handle.
    let ok = unsafe {
        let res = RegQueryValueExW(
            key,
            name,
            None,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        res.is_ok()
    };
    ok && value == 1
}

#[derive(Clone, Copy, Default)]
struct BarLayout {
    width: i32,
    height: i32,
    dot_center: (f32, f32),
    dot_radius: f32,
    name_rect: RECT,
    divider_x: i32,
    audio_rect: Option<RECT>,
    mic_rect: Option<RECT>,
    mic_text_rect: Option<RECT>,
    mic_dot_center: Option<(f32, f32)>,
    mic_dot_radius: f32,
    launcher_rect: RECT,
    exit_rect: RECT,
}

struct BarState {
    owner: HWND,
    bar: HWND,
    backend_id: String,
    remote_name: String,
    accent_rgb: [u8; 3],
    display_key: String,
    media: BarMediaState,
    mode: BarMode,
    hover: HitZone,
    tracking_mouse: bool,
    shown_intro: bool,
    /// Continuous morph progress: `0.0` = collapsed pull-tab, `1.0` = expanded bar.
    anim_progress: f32,
    anim_from: f32,
    anim_to: f32,
    anim_started: Option<Instant>,
    anim_duration: Duration,
    /// When collapsed while the pointer happens to rest at `y = 0`, ignore
    /// synthetic `WM_MOUSEMOVE` events at this exact screen coordinate until
    /// the user genuinely moves the pointer.
    suppressed_expand_cursor: Option<POINT>,
    layout: BarLayout,
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    lerp_f32(f32::from(a), f32::from(b), t)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba {
        r: lerp_u8(a.r, b.r, t),
        g: lerp_u8(a.g, b.g, t),
        b: lerp_u8(a.b, b.b, t),
        a: lerp_u8(a.a, b.a, t),
    }
}

fn lerp_rgb_u32(bg: Rgba, fg: u32, t: f32) -> u32 {
    let fr = (fg & 0xff) as u8;
    let fg_g = ((fg >> 8) & 0xff) as u8;
    let fb = ((fg >> 16) & 0xff) as u8;
    rgb(
        lerp_u8(bg.r, fr, t),
        lerp_u8(bg.g, fg_g, t),
        lerp_u8(bg.b, fb, t),
    )
}

fn scale_alpha(c: Rgba, factor: f32) -> Rgba {
    Rgba {
        a: (f32::from(c.a) * factor.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8,
        ..c
    }
}

fn animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: queries Windows' user-wide "Animation effects" preference into a BOOL.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    !ok || enabled.as_bool()
}

fn compute_collapsed_pill_top(height: i32, pill_h: i32, border_px: f32) -> i32 {
    let inner_h = (height as f32 - border_px).max(pill_h as f32);
    ((inner_h - pill_h as f32) * 0.30).round().max(1.0) as i32
}

fn shift_rect(rect: RECT, dx: i32, dy: i32) -> RECT {
    RECT {
        left: rect.left + dx,
        top: rect.top + dy,
        right: rect.right + dx,
        bottom: rect.bottom + dy,
    }
}

fn scale(dip: i32, dpi: u32) -> i32 {
    ((dip as i64 * i64::from(dpi) + 48) / 96).max(1) as i32
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn locale_labels(locale: UiLocale) -> (&'static str, &'static str, &'static str) {
    match locale {
        UiLocale::ZhCn => ("Microsoft YaHei UI", "启动器", "退出桌面"),
        UiLocale::En => ("Segoe UI", "Launcher", "Exit Desktop"),
    }
}

fn audio_label(locale: UiLocale, allowed: bool) -> &'static str {
    match (locale, allowed) {
        (UiLocale::ZhCn, true) => "音频",
        (UiLocale::ZhCn, false) => "已静音",
        (UiLocale::En, true) => "Audio",
        (UiLocale::En, false) => "Muted",
    }
}

fn mic_label(locale: UiLocale, allowed: bool) -> &'static str {
    match (locale, allowed) {
        (UiLocale::ZhCn, true) => "麦克风",
        (UiLocale::ZhCn, false) => "麦克风已关",
        (UiLocale::En, true) => "Mic",
        (UiLocale::En, false) => "Mic Off",
    }
}

fn register_bar_class() {
    CLASS_REG.call_once(|| {
        // SAFETY: current process module handle is valid for the lifetime of the process.
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(bar_wnd_proc),
            hInstance: HINSTANCE(hinst.0),
            lpszClassName: BAR_CLASS,
            // SAFETY: standard IDC_ARROW system cursor requires no destruction.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            ..Default::default()
        };
        // SAFETY: class struct is fully initialized with static wndproc and class name.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }
    });
}

fn owner_is_fullscreen_desktop(owner: HWND) -> bool {
    // SAFETY: read-only window state and style queries on this GUI thread's owner HWND.
    unsafe {
        if !IsWindow(Some(owner)).as_bool()
            || !IsWindowVisible(owner).as_bool()
            || IsIconic(owner).as_bool()
        {
            return false;
        }
        let style = GetWindowLongW(owner, GWL_STYLE) as u32;
        (style & WS_POPUP.0) != 0 && (style & WS_CAPTION.0) == 0
    }
}

fn owner_or_bar_active(owner: HWND, bar: HWND) -> bool {
    // SAFETY: read-only foreground window identity check.
    let fg = unsafe { GetForegroundWindow() };
    fg == owner || fg == bar
}

fn cursor_screen_pos() -> Option<POINT> {
    let mut pt = POINT::default();
    // SAFETY: read-only cursor screen coordinate query.
    unsafe { GetCursorPos(&mut pt) }.is_ok().then_some(pt)
}

fn rect_contains(rect: RECT, pt: POINT) -> bool {
    pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom
}

fn cursor_in_bar(bar: HWND) -> Option<POINT> {
    let pt = cursor_screen_pos()?;
    let mut rect = RECT::default();
    // SAFETY: read-only screen bounds lookup for our live popup HWND.
    if unsafe { GetWindowRect(bar, &mut rect) }.is_err() {
        return None;
    }
    rect_contains(rect, pt).then_some(POINT {
        x: pt.x - rect.left,
        y: pt.y - rect.top,
    })
}

fn arm_mouse_leave(state: &mut BarState) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: state.bar,
        dwHoverTime: 0,
    };
    // SAFETY: registers WM_MOUSELEAVE on our own bar HWND.
    if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
        state.tracking_mouse = true;
    }
}

fn should_suppress_expand(suppressed: &mut Option<POINT>, current: Option<POINT>) -> bool {
    match (*suppressed, current) {
        (Some(prev), Some(now)) if prev.x == now.x && prev.y == now.y => true,
        _ => {
            *suppressed = None;
            false
        }
    }
}

/// Attach or refresh the native Full Desktop exit bar for `owner_hwnd`.
/// Must be called on the GUI thread that owns `owner_hwnd`.
pub(crate) fn attach(
    owner_hwnd: HWND,
    backend_id: String,
    remote_name: String,
    accent_rgb: [u8; 3],
    display_key: String,
    media: BarMediaState,
) {
    register_bar_class();
    let key = owner_hwnd.0 as isize;
    let existing = BARS.with(|map| map.borrow().get(&key).copied());
    if let Some(ptr) = existing {
        // SAFETY: `ptr` belongs to this GUI thread and stays valid until owner WM_NCDESTROY.
        let state = unsafe { &mut *ptr };
        state.backend_id = backend_id;
        state.remote_name = remote_name;
        state.accent_rgb = accent_rgb;
        state.display_key = display_key;
        state.media = media;
        state.shown_intro = false;
        sync_visibility(state, true);
        return;
    }

    // SAFETY: current process HINSTANCE is valid for creating our popup HWND.
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    // SAFETY: creates a top-level owned per-pixel alpha popup bar on the owner
    // viewer's GUI thread. Omitting DWM rounded-corner attributes prevents
    // Windows 11 from stretching the slim collapsed pull-tab to ~32px.
    let Ok(bar) = (unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            BAR_CLASS,
            w!("AnyRemote Desktop Bar"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(owner_hwnd),
            None,
            Some(HINSTANCE(hinst.0)),
            None,
        )
    }) else {
        return;
    };

    let boxed = Box::new(BarState {
        owner: owner_hwnd,
        bar,
        backend_id,
        remote_name,
        accent_rgb,
        display_key,
        media,
        mode: BarMode::Collapsed,
        hover: HitZone::None,
        tracking_mouse: false,
        shown_intro: false,
        anim_progress: 0.0,
        anim_from: 0.0,
        anim_to: 0.0,
        anim_started: None,
        anim_duration: Duration::from_millis(ANIM_DURATION_MS as u64),
        suppressed_expand_cursor: None,
        layout: BarLayout::default(),
    });
    let raw = Box::into_raw(boxed);
    // SAFETY: `bar` is owned on this GUI thread; GWLP_USERDATA stores `raw` until teardown.
    unsafe {
        SetWindowLongPtrW(bar, GWLP_USERDATA, raw as isize);
    }
    // SAFETY: install owner subclass on the same GUI thread; removed in owner WM_NCDESTROY.
    if unsafe {
        SetWindowSubclass(
            owner_hwnd,
            Some(owner_subclass_proc),
            OWNER_SUBCLASS_ID,
            raw as usize,
        )
    }
    .as_bool()
    {
        BARS.with(|map| {
            map.borrow_mut().insert(key, raw);
        });
        // SAFETY: `raw` was just allocated and registered on this thread.
        sync_visibility(unsafe { &mut *raw }, true);
    } else {
        // SAFETY: clean up bar HWND and state on subclass registration failure.
        unsafe {
            SetWindowLongPtrW(bar, GWLP_USERDATA, 0);
            let _ = DestroyWindow(bar);
            drop(Box::from_raw(raw));
        }
    }
}

/// Called from `launcher_mapped_keys` on `Ctrl+Alt+Home` in Full Desktop mode.
/// Expands the bar if collapsed, or opens the Launcher directly if already expanded.
pub(crate) fn reveal_or_open_launcher(owner_hwnd: HWND) {
    let key = owner_hwnd.0 as isize;
    let ptr = BARS.with(|map| map.borrow().get(&key).copied());
    if let Some(ptr) = ptr {
        // SAFETY: called on the viewer GUI thread owning `ptr`.
        let state = unsafe { &mut *ptr };
        if state.mode == BarMode::Collapsed {
            set_mode(state, BarMode::Expanded, Some(5_000));
            return;
        }
        set_mode(state, BarMode::Collapsed, None);
    }
    trigger_launcher();
}

/// Called from `launcher_mapped_keys` on `Ctrl+Alt+Pause` / `Ctrl+Alt+Break` in
/// Full Desktop mode to immediately exit Full Desktop mode cleanly.
pub(crate) fn exit_desktop(owner_hwnd: HWND) {
    let key = owner_hwnd.0 as isize;
    let display_key = BARS.with(|map| {
        map.borrow().get(&key).copied().map(|ptr| {
            // SAFETY: called on the viewer GUI thread owning `ptr`.
            let state = unsafe { &mut *ptr };
            hide_bar(state);
            state.display_key.clone()
        })
    });
    if let Some(display_key) = display_key {
        trigger_exit_desktop(display_key);
    }
}

/// Updates live audio & microphone toggle/capturing state on an attached Full
/// Desktop bar. Must be called on the viewer GUI thread that owns `owner_hwnd`.
pub(crate) fn update_media(owner_hwnd: HWND, media: BarMediaState) {
    let key = owner_hwnd.0 as isize;
    let ptr = BARS.with(|map| map.borrow().get(&key).copied());
    if let Some(ptr) = ptr {
        // SAFETY: called on the viewer GUI thread owning `ptr`.
        let state = unsafe { &mut *ptr };
        if state.media != media {
            state.media = media;
            if owner_is_fullscreen_desktop(state.owner)
                && owner_or_bar_active(state.owner, state.bar)
            {
                position_and_present(state);
            }
        }
    }
}

fn trigger_toggle_audio(backend_id: String, enabled: bool) {
    if let Some(app) = APP_HANDLE.get() {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            use tauri::Manager as _;
            if let Some(host) = handle.try_state::<crate::host::Host>()
                && let Err(error) = host.set_remote_session_audio(&handle, &backend_id, enabled)
            {
                diagnostic!("Cannot toggle session audio from desktop bar: {error}");
            }
        });
    }
}

fn trigger_toggle_microphone(backend_id: String, enabled: bool) {
    if let Some(app) = APP_HANDLE.get() {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            use tauri::Manager as _;
            if let Some(host) = handle.try_state::<crate::host::Host>()
                && let Err(error) =
                    host.set_remote_session_microphone(&handle, &backend_id, enabled)
            {
                diagnostic!("Cannot toggle session microphone from desktop bar: {error}");
            }
        });
    }
}

fn trigger_launcher() {
    if let Some(app) = APP_HANDLE.get() {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            crate::launcher::show_or_report(&handle);
        });
    }
}

fn trigger_exit_desktop(display_key: String) {
    if let Some(app) = APP_HANDLE.get() {
        crate::host::handle_shell_action(app, ShellAction::UnmapDisplay(display_key));
    }
}

fn cancel_timers(bar: HWND) {
    // SAFETY: cancelling nonexistent timers on our own HWND is a safe Win32 no-op.
    unsafe {
        let _ = KillTimer(Some(bar), TIMER_INTRO);
        let _ = KillTimer(Some(bar), TIMER_EXPAND);
        let _ = KillTimer(Some(bar), TIMER_COLLAPSE);
        let _ = KillTimer(Some(bar), TIMER_ANIM);
    }
}

fn hide_bar(state: &mut BarState) {
    cancel_timers(state.bar);
    state.mode = BarMode::Collapsed;
    state.anim_progress = 0.0;
    state.anim_from = 0.0;
    state.anim_to = 0.0;
    state.anim_started = None;
    state.hover = HitZone::None;
    state.tracking_mouse = false;
    state.suppressed_expand_cursor = None;
    // SAFETY: hides our own popup bar HWND on its GUI thread.
    unsafe {
        let _ = ShowWindow(state.bar, SW_HIDE);
    }
}

fn sync_visibility(state: &mut BarState, allow_intro: bool) {
    if !owner_is_fullscreen_desktop(state.owner) || !owner_or_bar_active(state.owner, state.bar) {
        hide_bar(state);
        return;
    }
    if allow_intro && !state.shown_intro {
        state.shown_intro = true;
        set_mode(state, BarMode::Expanded, Some(INTRO_DURATION_MS));
    } else {
        position_and_present(state);
    }
}

fn set_mode(state: &mut BarState, mode: BarMode, auto_collapse_ms: Option<u32>) {
    cancel_timers(state.bar);
    state.mode = mode;
    state.hover = HitZone::None;
    if mode == BarMode::Expanded {
        state.suppressed_expand_cursor = None;
    }
    if !owner_is_fullscreen_desktop(state.owner) || !owner_or_bar_active(state.owner, state.bar) {
        hide_bar(state);
        return;
    }
    let target = match mode {
        BarMode::Collapsed => 0.0,
        BarMode::Expanded => 1.0,
    };
    let delta = (target - state.anim_progress).abs();
    if animations_enabled() && delta > 0.001 {
        let ms = (delta * ANIM_DURATION_MS).max(MIN_ANIM_DURATION_MS).round() as u64;
        state.anim_from = state.anim_progress;
        state.anim_to = target;
        state.anim_started = Some(Instant::now());
        state.anim_duration = Duration::from_millis(ms);
        // SAFETY: installs smooth transition tick timer on our own bar HWND.
        unsafe {
            let _ = SetTimer(Some(state.bar), TIMER_ANIM, ANIM_FRAME_MS, None);
        }
    } else {
        state.anim_progress = target;
        state.anim_from = target;
        state.anim_to = target;
        state.anim_started = None;
    }
    position_and_present(state);
    if mode == BarMode::Collapsed {
        state.suppressed_expand_cursor = cursor_in_bar(state.bar).and_then(|_| cursor_screen_pos());
        state.tracking_mouse = false;
    } else if let Some(local_pt) = cursor_in_bar(state.bar) {
        arm_mouse_leave(state);
        let next_hover = hit_test(&state.layout, state.mode, local_pt);
        if next_hover != state.hover {
            state.hover = next_hover;
            position_and_present(state);
        }
    } else {
        state.tracking_mouse = false;
    }
    if mode == BarMode::Expanded
        && let Some(ms) = auto_collapse_ms
    {
        // SAFETY: installs one-shot auto-collapse timer on our own bar HWND.
        unsafe {
            let _ = SetTimer(Some(state.bar), TIMER_INTRO, ms, None);
        }
    }
}

fn monitor_rect_for(hwnd: HWND) -> Option<RECT> {
    // SAFETY: read-only monitor bounds lookup for our own live HWND.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then_some(info.rcMonitor)
    }
}

fn measure_text(face: &str, height_px: i32, weight: i32, text: &str) -> i32 {
    let face_w = wide(face);
    let text_w: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: temporary memory DC and GDI font created and destroyed within this scope.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return (text.chars().count() as i32) * (height_px.abs().max(10) * 6 / 10);
        }
        let font = CreateFontW(
            height_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face_w.as_ptr()),
        );
        let prev = SelectObject(dc, HGDIOBJ(font.0));
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &text_w, &mut sz);
        let _ = SelectObject(dc, prev);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(dc);
        sz.cx
    }
}

fn compute_expanded_layout(
    remote_name: &str,
    dpi: u32,
    locale: UiLocale,
    media: BarMediaState,
) -> BarLayout {
    let (face, launcher_label, exit_label) = locale_labels(locale);
    let font_px = -scale(12, dpi);
    let pad_x = scale(BAR_PAD_X_DIP, dpi);
    let height = scale(BAR_HEIGHT_DIP, dpi);
    let dot_d = scale(DOT_SIZE_DIP, dpi);
    let gap = scale(BUTTON_GAP_DIP, dpi);
    let btn_h = scale(BUTTON_HEIGHT_DIP, dpi);
    let btn_pad = scale(BUTTON_PAD_X_DIP, dpi);
    // Keep top padding tighter than bottom padding (+ 1 DIP bottom hairline)
    // so the top-docked bar looks optically balanced flush against monitor.top.
    let btn_y = scale(BAR_PAD_TOP_DIP, dpi).min((height - btn_h).max(0));
    let content_center_y = btn_y as f32 + btn_h as f32 * 0.5;

    let name_measured = measure_text(face, font_px, FW_SEMIBOLD.0 as i32, remote_name);
    let name_w = name_measured.clamp(scale(36, dpi), scale(MAX_NAME_DIP, dpi));
    let launcher_w = measure_text(face, font_px, FW_NORMAL.0 as i32, launcher_label) + btn_pad * 2;
    let exit_w = measure_text(face, font_px, FW_NORMAL.0 as i32, exit_label) + btn_pad * 2;

    let mut x = pad_x;
    let dot_cx = x as f32 + dot_d as f32 * 0.5;
    let dot_cy = content_center_y;
    x += dot_d + scale(8, dpi);

    let name_rect = RECT {
        left: x,
        top: btn_y,
        right: x + name_w,
        bottom: btn_y + btn_h,
    };
    x += name_w + scale(10, dpi);

    let divider_x = x;
    x += scale(1, dpi) + scale(10, dpi);

    let audio_rect = if media.audio_supported {
        let label = audio_label(locale, media.audio_allowed);
        let audio_w = measure_text(face, font_px, FW_NORMAL.0 as i32, label) + btn_pad * 2;
        let rect = RECT {
            left: x,
            top: btn_y,
            right: x + audio_w,
            bottom: btn_y + btn_h,
        };
        x += audio_w + gap;
        Some(rect)
    } else {
        None
    };

    let (mic_rect, mic_text_rect, mic_dot_center, mic_dot_radius) = if media.mic_supported {
        let label = mic_label(locale, media.mic_allowed);
        let text_w = measure_text(face, font_px, FW_NORMAL.0 as i32, label);
        let live_dot_d = scale(6, dpi);
        let dot_extra = if media.mic_capturing {
            live_dot_d + scale(5, dpi)
        } else {
            0
        };
        let mic_w = text_w + btn_pad * 2 + dot_extra;
        let rect = RECT {
            left: x,
            top: btn_y,
            right: x + mic_w,
            bottom: btn_y + btn_h,
        };
        let (text_rect, dot_center) = if media.mic_capturing {
            let cx = (x + btn_pad) as f32 + live_dot_d as f32 * 0.5;
            let text_left = x + btn_pad + dot_extra;
            (
                RECT {
                    left: text_left,
                    top: btn_y,
                    right: rect.right - btn_pad,
                    bottom: btn_y + btn_h,
                },
                Some((cx, content_center_y)),
            )
        } else {
            (rect, None)
        };
        x += mic_w + gap;
        (
            Some(rect),
            Some(text_rect),
            dot_center,
            live_dot_d as f32 * 0.5,
        )
    } else {
        (None, None, None, 0.0)
    };

    let launcher_rect = RECT {
        left: x,
        top: btn_y,
        right: x + launcher_w,
        bottom: btn_y + btn_h,
    };
    x += launcher_w + gap;

    let exit_rect = RECT {
        left: x,
        top: btn_y,
        right: x + exit_w,
        bottom: btn_y + btn_h,
    };
    x += exit_w + scale(6, dpi);

    BarLayout {
        width: x,
        height,
        dot_center: (dot_cx, dot_cy),
        dot_radius: dot_d as f32 * 0.5,
        name_rect,
        divider_x,
        audio_rect,
        mic_rect,
        mic_text_rect,
        mic_dot_center,
        mic_dot_radius,
        launcher_rect,
        exit_rect,
    }
}

fn hit_test(layout: &BarLayout, mode: BarMode, pt: POINT) -> HitZone {
    if mode != BarMode::Expanded {
        return HitZone::None;
    }
    if rect_contains(layout.exit_rect, pt) {
        HitZone::Exit
    } else if rect_contains(layout.launcher_rect, pt) {
        HitZone::Launcher
    } else if layout.mic_rect.is_some_and(|r| rect_contains(r, pt)) {
        HitZone::Mic
    } else if layout.audio_rect.is_some_and(|r| rect_contains(r, pt)) {
        HitZone::Audio
    } else {
        HitZone::None
    }
}

/// Signed distance for a top-docked rectangle `[0, width] × [0, height]` with
/// flat top corners (`r_top = 0`) and rounded bottom corners (`r_bottom`).
fn sd_top_docked_box(px: f32, py: f32, width: f32, height: f32, bottom_radius: f32) -> f32 {
    let r = bottom_radius.min(width * 0.5).min(height).max(0.0);
    // Treat the top edge as extending above y = 0 for rounding purposes so the
    // top-left and top-right corners remain crisp 90-degree edges flush with
    // the monitor top border, then clamp against `py >= 0`.
    let cx = width * 0.5;
    let ext_top = -r;
    let cy = (ext_top + height) * 0.5;
    let hx = width * 0.5;
    let hy = (height - ext_top) * 0.5;
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let rounded = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
    rounded.max(-py)
}

fn fill_solid(pixels: &mut [u8], color: Rgba) {
    let (chunks, _) = pixels.as_chunks_mut::<4>();
    for px in chunks {
        px[0] = color.b;
        px[1] = color.g;
        px[2] = color.r;
        px[3] = color.a;
    }
}

fn blend_pixel_opaque(px: &mut [u8; 4], color: Rgba, coverage: f32) {
    let a = (coverage.clamp(0.0, 1.0) * (color.a as f32 / 255.0)).clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let inv = 1.0 - a;
    px[0] = (color.b as f32 * a + px[0] as f32 * inv + 0.5) as u8;
    px[1] = (color.g as f32 * a + px[1] as f32 * inv + 0.5) as u8;
    px[2] = (color.r as f32 * a + px[2] as f32 * inv + 0.5) as u8;
    px[3] = 255;
}

fn fill_rounded_rect_aa(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    rect: RECT,
    radius: f32,
    color: Rgba,
) {
    let left = rect.left.max(0);
    let top = rect.top.max(0);
    let right = rect.right.min(width);
    let bottom = rect.bottom.min(height);
    if left >= right || top >= bottom {
        return;
    }
    let cx = (rect.left + rect.right) as f32 * 0.5;
    let cy = (rect.top + rect.bottom) as f32 * 0.5;
    let hx = (rect.right - rect.left) as f32 * 0.5;
    let hy = (rect.bottom - rect.top) as f32 * 0.5;
    let r = radius.min(hx).min(hy).max(0.0);
    let (chunks, _) = pixels.as_chunks_mut::<4>();
    for y in top..bottom {
        let py = y as f32 + 0.5;
        let qy = (py - cy).abs() - (hy - r);
        let row_offset = (y * width) as usize;
        for x in left..right {
            let px = x as f32 + 0.5;
            let qx = (px - cx).abs() - (hx - r);
            let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_opaque(&mut chunks[row_offset + x as usize], color, cov);
            }
        }
    }
}

fn fill_circle_aa(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    center: (f32, f32),
    radius: f32,
    color: Rgba,
) {
    let min_x = (center.0 - radius - 1.5).floor().max(0.0) as i32;
    let max_x = (center.0 + radius + 1.5).ceil().min(width as f32) as i32;
    let min_y = (center.1 - radius - 1.5).floor().max(0.0) as i32;
    let max_y = (center.1 + radius + 1.5).ceil().min(height as f32) as i32;
    let (chunks, _) = pixels.as_chunks_mut::<4>();
    for y in min_y..max_y {
        let dy = (y as f32 + 0.5) - center.1;
        let row_offset = (y * width) as usize;
        for x in min_x..max_x {
            let dx = (x as f32 + 0.5) - center.0;
            let cov = (radius + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel_opaque(&mut chunks[row_offset + x as usize], color, cov);
            }
        }
    }
}

/// Applies the flat-top bottom-rounded outer silhouette, left/bottom/right
/// hairline border, restores opaque interior alpha after GDI `DrawTextW`, and
/// premultiplies RGB by alpha for `UpdateLayeredWindow(ULW_ALPHA)`.
fn apply_top_docked_shape(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    bottom_radius: f32,
    surface_alpha: u8,
    border_px: f32,
    border_color: Rgba,
) {
    let wf = width as f32;
    let hf = height as f32;
    let base_alpha = f32::from(surface_alpha) / 255.0;
    let border_alpha = f32::from(border_color.a) / 255.0;
    let (chunks, _) = pixels.as_chunks_mut::<4>();
    for y in 0..height {
        let py = y as f32 + 0.5;
        let row_offset = (y * width) as usize;
        for x in 0..width {
            let px = x as f32 + 0.5;
            let dist = sd_top_docked_box(px, py, wf, hf, bottom_radius);
            let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
            let slot = &mut chunks[row_offset + x as usize];
            if outer_cov <= 0.0 {
                *slot = [0, 0, 0, 0];
                continue;
            }
            // Hairline border on left, bottom, and right edges only (keep top
            // edge at y = 0 seamlessly flush against the monitor boundary).
            let dist_no_top = sd_top_docked_box(px, py.max(border_px + 2.0), wf, hf, bottom_radius);
            let border_cov = if py >= border_px + 2.0 {
                (dist_no_top + border_px + 0.5).clamp(0.0, 1.0)
            } else {
                // Near the top edge, only draw the left/right vertical border strokes.
                let side_dist = (-px).max(px - wf);
                (side_dist + border_px + 0.5).clamp(0.0, 1.0)
            };

            let mut b = f32::from(slot[0]);
            let mut g = f32::from(slot[1]);
            let mut r = f32::from(slot[2]);
            let mut a = base_alpha;
            if border_cov > 0.0 {
                let blend = border_cov * border_alpha;
                let inv = 1.0 - blend;
                b = f32::from(border_color.b) * blend + b * inv;
                g = f32::from(border_color.g) * blend + g * inv;
                r = f32::from(border_color.r) * blend + r * inv;
                a = a.max(border_alpha * border_cov + a * (1.0 - border_cov));
            }
            let final_a = (outer_cov * a).clamp(0.0, 1.0);
            let alpha_u8 = (final_a * 255.0 + 0.5) as u8;
            // Premultiply RGB by final alpha as required by AC_SRC_ALPHA.
            slot[0] = (b * final_a + 0.5).clamp(0.0, 255.0) as u8;
            slot[1] = (g * final_a + 0.5).clamp(0.0, 255.0) as u8;
            slot[2] = (r * final_a + 0.5).clamp(0.0, 255.0) as u8;
            slot[3] = alpha_u8;
        }
    }
}

fn position_and_present(state: &mut BarState) {
    let Some(monitor) = monitor_rect_for(state.owner) else {
        return;
    };
    // SAFETY: read-only DPI lookup for our own live HWND.
    let dpi = unsafe { GetDpiForWindow(state.owner) }.max(96);
    let palette = Palette::current();
    let locale = anyremote_debug_client::ui_locale();
    let p = state.anim_progress.clamp(0.0, 1.0);

    let cw = scale(HANDLE_WIDTH_DIP, dpi);
    let ch = scale(HANDLE_HEIGHT_DIP, dpi);
    let expanded_layout = compute_expanded_layout(&state.remote_name, dpi, locale, state.media);
    state.layout = match state.mode {
        BarMode::Collapsed => BarLayout {
            width: cw,
            height: ch,
            ..Default::default()
        },
        BarMode::Expanded => expanded_layout,
    };

    let w = lerp_f32(cw as f32, expanded_layout.width as f32, p)
        .round()
        .max(1.0) as i32;
    let h = lerp_f32(ch as f32, expanded_layout.height as f32, p)
        .round()
        .max(1.0) as i32;
    if w <= 0 || h <= 0 {
        return;
    }

    let x = monitor.left + ((monitor.right - monitor.left) - w) / 2;
    let y = monitor.top;
    let scale_f = dpi as f32 / 96.0;
    let border_px = scale_f.max(1.0);
    let bg = lerp_rgba(palette.handle_bg, palette.bg, p);
    let border = lerp_rgba(palette.handle_border, palette.border, p);
    let radius = lerp_f32(HANDLE_RADIUS_DIP, BAR_RADIUS_DIP, p) * scale_f;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = null_mut();
    // SAFETY: creates a temporary 32-bpp top-down DIB and updates our owned
    // WS_EX_LAYERED popup HWND atomically via UpdateLayeredWindow.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        if let Ok(dib) = dib
            && !bits.is_null()
        {
            let prev_bmp = SelectObject(mem_dc, HGDIOBJ(dib.0));
            let slice = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (w * h * 4) as usize);
            fill_solid(slice, bg);

            if p < 0.40 {
                let pill_fade = (1.0 - p / 0.40).clamp(0.0, 1.0);
                let pill_w = scale(28, dpi).min(w - scale(14, dpi)).max(12);
                let pill_h = ((2.2 * scale_f).round() as i32).clamp(2, (ch - 3).max(2));
                let pill_top = compute_collapsed_pill_top(ch, pill_h, border_px);
                let pill = RECT {
                    left: (w - pill_w) / 2,
                    top: pill_top,
                    right: (w + pill_w) / 2,
                    bottom: pill_top + pill_h,
                };
                let pill_color = if state.media.mic_supported && state.media.mic_capturing {
                    palette.mic_live
                } else {
                    palette.handle_pill
                };
                fill_rounded_rect_aa(
                    slice,
                    w,
                    h,
                    pill,
                    pill_h as f32 * 0.5,
                    scale_alpha(pill_color, pill_fade),
                );
            }

            if p > 0.25 {
                let content_fade = ((p - 0.25) / 0.75).clamp(0.0, 1.0);
                let dx = (w - expanded_layout.width) / 2;
                let dy = h - expanded_layout.height;
                let accent = scale_alpha(
                    Rgba::new(
                        state.accent_rgb[0],
                        state.accent_rgb[1],
                        state.accent_rgb[2],
                        255,
                    ),
                    content_fade,
                );
                fill_circle_aa(
                    slice,
                    w,
                    h,
                    (
                        expanded_layout.dot_center.0 + dx as f32,
                        expanded_layout.dot_center.1 + dy as f32,
                    ),
                    expanded_layout.dot_radius,
                    accent,
                );

                let div_y0 = expanded_layout.name_rect.top + scale(5, dpi) + dy;
                let div_y1 =
                    (expanded_layout.name_rect.bottom - scale(5, dpi) + dy).max(div_y0 + 1);
                let div_rect = RECT {
                    left: expanded_layout.divider_x + dx,
                    top: div_y0,
                    right: expanded_layout.divider_x + dx + scale(1, dpi),
                    bottom: div_y1,
                };
                fill_rounded_rect_aa(
                    slice,
                    w,
                    h,
                    div_rect,
                    0.0,
                    scale_alpha(palette.divider, content_fade),
                );

                let audio_rect = expanded_layout.audio_rect.map(|r| shift_rect(r, dx, dy));
                let mic_rect = expanded_layout.mic_rect.map(|r| shift_rect(r, dx, dy));
                let launcher_rect = shift_rect(expanded_layout.launcher_rect, dx, dy);
                let exit_rect = shift_rect(expanded_layout.exit_rect, dx, dy);
                let btn_radius = BUTTON_RADIUS_DIP * scale_f;
                if state.mode == BarMode::Expanded
                    && state.hover == HitZone::Audio
                    && let Some(rect) = audio_rect
                {
                    fill_rounded_rect_aa(
                        slice,
                        w,
                        h,
                        rect,
                        btn_radius,
                        scale_alpha(palette.hover_bg, content_fade),
                    );
                }
                if state.mode == BarMode::Expanded
                    && state.hover == HitZone::Mic
                    && let Some(rect) = mic_rect
                {
                    fill_rounded_rect_aa(
                        slice,
                        w,
                        h,
                        rect,
                        btn_radius,
                        scale_alpha(palette.hover_bg, content_fade),
                    );
                }
                if let Some((mcx, mcy)) = expanded_layout.mic_dot_center {
                    fill_circle_aa(
                        slice,
                        w,
                        h,
                        (mcx + dx as f32, mcy + dy as f32),
                        expanded_layout.mic_dot_radius,
                        scale_alpha(palette.mic_live, content_fade),
                    );
                }
                if state.mode == BarMode::Expanded && state.hover == HitZone::Launcher {
                    fill_rounded_rect_aa(
                        slice,
                        w,
                        h,
                        launcher_rect,
                        btn_radius,
                        scale_alpha(palette.hover_bg, content_fade),
                    );
                }
                if state.mode == BarMode::Expanded && state.hover == HitZone::Exit {
                    fill_rounded_rect_aa(
                        slice,
                        w,
                        h,
                        exit_rect,
                        btn_radius,
                        scale_alpha(palette.exit_hover_bg, content_fade),
                    );
                }

                let (face, launcher_label, exit_label) = locale_labels(locale);
                let face_w = wide(face);
                let font_px = -scale(12, dpi);
                let name_font = CreateFontW(
                    font_px,
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    PCWSTR(face_w.as_ptr()),
                );
                let btn_font = CreateFontW(
                    font_px,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    PCWSTR(face_w.as_ptr()),
                );
                let fg_color = lerp_rgb_u32(bg, palette.fg, content_fade);
                let exit_fg_color =
                    if state.mode == BarMode::Expanded && state.hover == HitZone::Exit {
                        lerp_rgb_u32(palette.exit_hover_bg, palette.exit_hover_fg, content_fade)
                    } else {
                        fg_color
                    };
                let _ = SetBkMode(mem_dc, TRANSPARENT);
                let _ = SetTextColor(mem_dc, COLORREF(fg_color));
                let prev_font = SelectObject(mem_dc, HGDIOBJ(name_font.0));
                let mut name_w: Vec<u16> = state.remote_name.encode_utf16().collect();
                let mut name_r = shift_rect(expanded_layout.name_rect, dx, dy);
                let _ = DrawTextW(
                    mem_dc,
                    &mut name_w,
                    &mut name_r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                );

                let _ = SelectObject(mem_dc, HGDIOBJ(btn_font.0));
                if let Some(audio_r_raw) = audio_rect {
                    let audio_fg = if state.media.audio_allowed {
                        fg_color
                    } else {
                        lerp_rgb_u32(bg, palette.muted_fg, content_fade)
                    };
                    let _ = SetTextColor(mem_dc, COLORREF(audio_fg));
                    let mut audio_w: Vec<u16> = audio_label(locale, state.media.audio_allowed)
                        .encode_utf16()
                        .collect();
                    let mut audio_r = audio_r_raw;
                    let _ = DrawTextW(
                        mem_dc,
                        &mut audio_w,
                        &mut audio_r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                    let _ = SetTextColor(mem_dc, COLORREF(fg_color));
                }
                if let Some(mic_text_raw) = expanded_layout.mic_text_rect {
                    let mic_fg = if state.media.mic_allowed {
                        fg_color
                    } else {
                        lerp_rgb_u32(bg, palette.muted_fg, content_fade)
                    };
                    let _ = SetTextColor(mem_dc, COLORREF(mic_fg));
                    let mut mic_w: Vec<u16> = mic_label(locale, state.media.mic_allowed)
                        .encode_utf16()
                        .collect();
                    let mut mic_r = shift_rect(mic_text_raw, dx, dy);
                    let align = if expanded_layout.mic_dot_center.is_some() {
                        DT_LEFT
                    } else {
                        DT_CENTER
                    };
                    let _ = DrawTextW(
                        mem_dc,
                        &mut mic_w,
                        &mut mic_r,
                        align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                    let _ = SetTextColor(mem_dc, COLORREF(fg_color));
                }
                let mut launcher_w: Vec<u16> = launcher_label.encode_utf16().collect();
                let mut launcher_r = launcher_rect;
                let _ = DrawTextW(
                    mem_dc,
                    &mut launcher_w,
                    &mut launcher_r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );

                let _ = SetTextColor(mem_dc, COLORREF(exit_fg_color));
                let mut exit_w: Vec<u16> = exit_label.encode_utf16().collect();
                let mut exit_r = exit_rect;
                let _ = DrawTextW(
                    mem_dc,
                    &mut exit_w,
                    &mut exit_r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );

                let _ = SelectObject(mem_dc, prev_font);
                let _ = DeleteObject(HGDIOBJ(name_font.0));
                let _ = DeleteObject(HGDIOBJ(btn_font.0));
            }

            apply_top_docked_shape(slice, w, h, radius, bg.a, border_px, border);

            let dst_pt = POINT { x, y };
            let size = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                state.bar,
                Some(screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SetWindowPos(
                state.bar,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(state.bar, SW_SHOWNOACTIVATE);

            let _ = SelectObject(mem_dc, prev_bmp);
            let _ = DeleteObject(HGDIOBJ(dib.0));
        }
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}

unsafe extern "system" fn owner_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    ref_data: usize,
) -> LRESULT {
    let ptr = ref_data as *mut BarState;
    if msg == WM_NCDESTROY {
        BARS.with(|map| {
            map.borrow_mut().remove(&(hwnd.0 as isize));
        });
        // SAFETY: removes our own subclass on teardown and destroys owned bar HWND + state.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(owner_subclass_proc), id);
            if !ptr.is_null() {
                let state = Box::from_raw(ptr);
                SetWindowLongPtrW(state.bar, GWLP_USERDATA, 0);
                if IsWindow(Some(state.bar)).as_bool() {
                    let _ = DestroyWindow(state.bar);
                }
            }
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
    }

    // SAFETY: forward message first so owner bounds/visibility settle before syncing bar.
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if !ptr.is_null() {
        // SAFETY: `ptr` lives until WM_NCDESTROY on this same GUI thread.
        let state = unsafe { &mut *ptr };
        match msg {
            WM_ACTIVATE => {
                if (wparam.0 & 0xffff) == WA_INACTIVE as usize {
                    let new_active = HWND(lparam.0 as *mut c_void);
                    if new_active != state.bar {
                        hide_bar(state);
                    }
                } else {
                    sync_visibility(state, true);
                }
            }
            WM_SHOWWINDOW => {
                if wparam.0 == 0 {
                    hide_bar(state);
                } else {
                    sync_visibility(state, true);
                }
            }
            WM_WINDOWPOSCHANGED | WM_DISPLAYCHANGE | WM_DPICHANGED => {
                sync_visibility(state, true);
            }
            _ => {}
        }
    }
    result
}

unsafe extern "system" fn bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: reads pointer stored by `attach` on this GUI thread.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarState };
    if ptr.is_null() {
        // SAFETY: default handling before attach completes or after teardown.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `ptr` is valid on this GUI thread until owner WM_NCDESTROY zeroes GWLP_USERDATA.
    let state = unsafe { &mut *ptr };
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETCURSOR => {
            let cursor_id = if state.mode == BarMode::Collapsed || state.hover != HitZone::None {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            // SAFETY: sets standard system cursor without taking ownership.
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(cursor));
                }
            }
            return LRESULT(1);
        }
        WM_MOUSEMOVE => {
            if !state.tracking_mouse {
                arm_mouse_leave(state);
            }
            // SAFETY: cancels pending collapse/intro timers while cursor is inside the bar.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_COLLAPSE);
                let _ = KillTimer(Some(hwnd), TIMER_INTRO);
            }
            match state.mode {
                BarMode::Collapsed => {
                    if !should_suppress_expand(
                        &mut state.suppressed_expand_cursor,
                        cursor_screen_pos(),
                    ) {
                        // SAFETY: schedules brief hover-dwell expand timer.
                        unsafe {
                            let _ = SetTimer(Some(hwnd), TIMER_EXPAND, EXPAND_DWELL_MS, None);
                        }
                    }
                }
                BarMode::Expanded => {
                    let pt = POINT {
                        x: (lparam.0 as i16) as i32,
                        y: ((lparam.0 >> 16) as i16) as i32,
                    };
                    let next_hover = hit_test(&state.layout, state.mode, pt);
                    if next_hover != state.hover {
                        state.hover = next_hover;
                        position_and_present(state);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse = false;
            state.suppressed_expand_cursor = None;
            // SAFETY: cancels dwell expand timer if user moved away before expanding.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_EXPAND);
            }
            if state.hover != HitZone::None {
                state.hover = HitZone::None;
                position_and_present(state);
            }
            if state.mode == BarMode::Expanded {
                // SAFETY: collapses bar back to pull-tab shortly after cursor leaves.
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_COLLAPSE, COLLAPSE_DELAY_MS, None);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            if state.mode == BarMode::Collapsed {
                set_mode(state, BarMode::Expanded, None);
                return LRESULT(0);
            }
            let pt = POINT {
                x: (lparam.0 as i16) as i32,
                y: ((lparam.0 >> 16) as i16) as i32,
            };
            match hit_test(&state.layout, state.mode, pt) {
                HitZone::Audio => {
                    let next_allowed = !state.media.audio_allowed;
                    state.media.audio_allowed = next_allowed;
                    position_and_present(state);
                    trigger_toggle_audio(state.backend_id.clone(), next_allowed);
                }
                HitZone::Mic => {
                    let next_allowed = !state.media.mic_allowed;
                    state.media.mic_allowed = next_allowed;
                    if !next_allowed {
                        state.media.mic_capturing = false;
                    }
                    position_and_present(state);
                    trigger_toggle_microphone(state.backend_id.clone(), next_allowed);
                }
                HitZone::Launcher => {
                    set_mode(state, BarMode::Collapsed, None);
                    trigger_launcher();
                }
                HitZone::Exit => {
                    let display_key = state.display_key.clone();
                    hide_bar(state);
                    trigger_exit_desktop(display_key);
                }
                HitZone::None => {}
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_ANIM => {
                    if let Some(started) = state.anim_started {
                        let dur = state.anim_duration.as_secs_f32();
                        let t = if dur <= 0.0 {
                            1.0
                        } else {
                            (started.elapsed().as_secs_f32() / dur).clamp(0.0, 1.0)
                        };
                        let eased = ease_out_cubic(t);
                        state.anim_progress = lerp_f32(state.anim_from, state.anim_to, eased);
                        let finished = t >= 1.0;
                        if finished {
                            state.anim_progress = state.anim_to;
                            state.anim_started = None;
                            // SAFETY: stops animation timer once target progress settles.
                            unsafe {
                                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                            }
                        }
                        position_and_present(state);
                        if finished && state.mode == BarMode::Collapsed {
                            state.suppressed_expand_cursor =
                                cursor_in_bar(state.bar).and_then(|_| cursor_screen_pos());
                        }
                    } else {
                        // SAFETY: stops orphaned animation timer.
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                        }
                    }
                }
                TIMER_EXPAND => {
                    // SAFETY: stops one-shot dwell timer before expanding.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_EXPAND);
                    }
                    if state.mode == BarMode::Collapsed && cursor_in_bar(state.bar).is_some() {
                        set_mode(state, BarMode::Expanded, None);
                    }
                }
                TIMER_INTRO | TIMER_COLLAPSE => {
                    // SAFETY: stops one-shot collapse timer.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), wparam.0);
                    }
                    if state.mode == BarMode::Expanded {
                        // Never collapse while the pointer is still resting
                        // anywhere on the top-docked bar (including y = 0).
                        if cursor_in_bar(state.bar).is_some() {
                            arm_mouse_leave(state);
                        } else {
                            set_mode(state, BarMode::Collapsed, None);
                        }
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: forwards all unhandled messages to Windows default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_layout_places_non_overlapping_buttons_and_hit_tests_accurately() {
        let media = BarMediaState {
            audio_supported: true,
            audio_allowed: true,
            mic_supported: true,
            mic_allowed: true,
            mic_capturing: true,
        };
        let layout = compute_expanded_layout("Work PC", 96, UiLocale::En, media);
        assert!(layout.width > 220);
        assert_eq!(layout.height, BAR_HEIGHT_DIP);
        assert!(layout.name_rect.right < layout.divider_x);
        let audio_rect = layout
            .audio_rect
            .expect("audio button present when supported");
        let mic_rect = layout.mic_rect.expect("mic button present when supported");
        assert!(layout.divider_x < audio_rect.left);
        assert!(audio_rect.right < mic_rect.left);
        assert!(mic_rect.right < layout.launcher_rect.left);
        assert!(layout.launcher_rect.right < layout.exit_rect.left);
        assert!(layout.exit_rect.right < layout.width);

        let audio_center = POINT {
            x: (audio_rect.left + audio_rect.right) / 2,
            y: (audio_rect.top + audio_rect.bottom) / 2,
        };
        let mic_center = POINT {
            x: (mic_rect.left + mic_rect.right) / 2,
            y: (mic_rect.top + mic_rect.bottom) / 2,
        };
        let launcher_center = POINT {
            x: (layout.launcher_rect.left + layout.launcher_rect.right) / 2,
            y: (layout.launcher_rect.top + layout.launcher_rect.bottom) / 2,
        };
        let exit_center = POINT {
            x: (layout.exit_rect.left + layout.exit_rect.right) / 2,
            y: (layout.exit_rect.top + layout.exit_rect.bottom) / 2,
        };
        assert_eq!(
            hit_test(&layout, BarMode::Expanded, audio_center),
            HitZone::Audio
        );
        assert_eq!(
            hit_test(&layout, BarMode::Expanded, mic_center),
            HitZone::Mic
        );
        assert_eq!(
            hit_test(&layout, BarMode::Expanded, launcher_center),
            HitZone::Launcher
        );
        assert_eq!(
            hit_test(&layout, BarMode::Expanded, exit_center),
            HitZone::Exit
        );
        assert_eq!(
            hit_test(&layout, BarMode::Collapsed, exit_center),
            HitZone::None
        );
    }

    #[test]
    fn locale_labels_return_matching_font_and_copy() {
        let (zh_font, zh_launcher, zh_exit) = locale_labels(UiLocale::ZhCn);
        assert_eq!(zh_font, "Microsoft YaHei UI");
        assert_eq!(zh_launcher, "启动器");
        assert_eq!(zh_exit, "退出桌面");

        let (en_font, en_launcher, en_exit) = locale_labels(UiLocale::En);
        assert_eq!(en_font, "Segoe UI");
        assert_eq!(en_launcher, "Launcher");
        assert_eq!(en_exit, "Exit Desktop");
    }

    #[test]
    fn top_docked_shape_keeps_top_corners_square_rounds_bottom_and_restores_text_alpha() {
        let (w, h) = (128, 16);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        fill_solid(&mut pixels, Rgba::new(36, 36, 36, 255));
        // Simulate GDI DrawTextW zeroing the alpha channel on an interior pixel.
        let center_idx = ((h / 2) * w + (w / 2)) as usize * 4;
        pixels[center_idx] = 244;
        pixels[center_idx + 1] = 244;
        pixels[center_idx + 2] = 244;
        pixels[center_idx + 3] = 0;

        apply_top_docked_shape(&mut pixels, w, h, 9.0, 255, 1.5, Rgba::new(72, 72, 78, 255));

        // Top-left corner stays square and opaque (flush with monitor top edge).
        assert_eq!(pixels[3], 255);
        // Bottom-left corner pixel is outside the 9px corner radius -> transparent.
        let bottom_left_alpha = pixels[((h - 1) * w) as usize * 4 + 3];
        assert_eq!(bottom_left_alpha, 0);
        // Interior ClearType text pixel has full alpha restored.
        assert_eq!(pixels[center_idx + 3], 255);
        assert_eq!(pixels[center_idx], 244);
    }

    #[test]
    fn collapse_suppression_ignores_same_point_synthetic_move_and_clears_on_motion() {
        let mut suppressed = Some(POINT { x: 1440, y: 0 });
        assert!(should_suppress_expand(
            &mut suppressed,
            Some(POINT { x: 1440, y: 0 })
        ));
        assert!(suppressed.is_some());
        assert!(!should_suppress_expand(
            &mut suppressed,
            Some(POINT { x: 1441, y: 0 })
        ));
        assert!(suppressed.is_none());
    }

    #[test]
    fn top_whitespace_is_tighter_than_bottom_and_animation_curves_are_monotonic() {
        let layout =
            compute_expanded_layout("Work PC", 192, UiLocale::En, BarMediaState::default());
        let top_pad = layout.launcher_rect.top;
        let bottom_pad = layout.height - layout.launcher_rect.bottom;
        assert!(top_pad < bottom_pad);

        // Collapsed pull-tab also places the handle closer to monitor.top than
        // the bottom edge + hairline border.
        let ch = scale(HANDLE_HEIGHT_DIP, 192);
        let pill_h = 4;
        let pill_top = compute_collapsed_pill_top(ch, pill_h, 2.0);
        assert!(pill_top < ch - (pill_top + pill_h));

        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.5) > 0.5);
    }
}
