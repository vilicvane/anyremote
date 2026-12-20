//! The launcher stays resident; dismissing it never closes mapped windows.
use tauri::{
    AppHandle, Emitter, Manager, Theme, WebviewWindow, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    window::Color,
};

#[cfg(windows)]
static ACTIVATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
static BASE_STYLES: std::sync::OnceLock<(isize, isize)> = std::sync::OnceLock::new();

#[cfg(windows)]
static FLOATING_PALETTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(windows)]
const PALETTE_SUBCLASS_ID: usize = 0x4159;

#[cfg(windows)]
pub(crate) fn activation() -> u64 {
    ACTIVATION.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn foreground() -> isize {
    // SAFETY: reads the current input desktop's foreground window without changing focus.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize }
}

#[cfg(windows)]
#[path = "launcher_hotkey.rs"]
mod hotkey;
#[cfg(windows)]
#[path = "launcher_mapped_keys.rs"]
mod mapped_keys;

#[cfg(windows)]
pub(crate) fn bind_mapped_shortcut(hwnd: windows::Win32::Foundation::HWND, desktop: bool) {
    if (desktop || hotkey::INSTALLED.load(std::sync::atomic::Ordering::Acquire))
        && let Err(error) = mapped_keys::install(hwnd, desktop)
    {
        diagnostic!("Cannot bind the launcher shortcut to the mapped window: {error}");
    }
}

#[cfg(windows)]
pub struct Shortcut(std::sync::Mutex<Option<hotkey::Shortcut>>);

pub fn initialize(
    app: &AppHandle,
    window: &WebviewWindow,
) -> Result<(), Box<dyn std::error::Error>> {
    update_background(window, window.theme()?);
    #[cfg(windows)]
    {
        install_palette_subclass(window)?;
        apply_window_mode(window, true)?;
        round_native_corners(window)?;
    }
    let owned = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if let Err(error) = owned.hide() {
                diagnostic!("Cannot dismiss launcher: {error}");
            }
        }
        WindowEvent::Focused(false) => {
            if let Err(error) = dismiss_if_inactive(&owned) {
                diagnostic!("Cannot dismiss inactive launcher: {error}");
            }
        }
        WindowEvent::ThemeChanged(theme) => update_background(&owned, *theme),
        _ => {}
    });

    let map = MenuItem::with_id(app, "map-remote-app", "映射远端应用…", true, None::<&str>)?;
    #[cfg(windows)]
    let server = MenuItem::with_id(
        app,
        "local-server-settings",
        "本机被控设置…",
        true,
        None::<&str>,
    )?;
    #[cfg(windows)]
    let disconnect_server = MenuItem::with_id(
        app,
        "disconnect-local-server",
        "断开当前远端控制",
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "退出 AnyRemote", true, None::<&str>)?;
    #[cfg(windows)]
    let menu = Menu::with_items(app, &[&map, &server, &disconnect_server, &quit])?;
    #[cfg(not(windows))]
    let menu = Menu::with_items(app, &[&map, &quit])?;
    TrayIconBuilder::with_id("anyremote")
        .icon(crate::icons::brand())
        .tooltip("AnyRemote")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "map-remote-app" => show_or_report(app),
            #[cfg(windows)]
            "local-server-settings" => show_server_or_report(app),
            #[cfg(windows)]
            "disconnect-local-server" => crate::local_server::disconnect_from_tray(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                show_or_report(tray.app_handle());
            }
        })
        .build(app)?;

    #[cfg(windows)]
    {
        let shortcut = match hotkey::Shortcut::start(app.clone()) {
            Ok(shortcut) => Some(shortcut),
            Err(error) => {
                diagnostic!("Launcher remains available without Win+R: {error}");
                report_shortcut_unavailable(app);
                None
            }
        };
        app.manage(Shortcut(std::sync::Mutex::new(shortcut)));
    }

    Ok(())
}

fn dismiss_if_inactive(window: &WebviewWindow) -> Result<(), tauri::Error> {
    // The search surface is topmost. Configuration uses an ordinary window
    // so another app can cover it while the user copies an address or path.
    if !window.is_always_on_top()? {
        return Ok(());
    }
    // WebView focus events can be queued behind a native activation (for
    // example the single-instance WM_COPYDATA callback). Do not hide a window
    // that has already regained foreground by the time its old event arrives.
    #[cfg(windows)]
    let focused = {
        let hwnd = window.hwnd()?;
        use windows::Win32::UI::WindowsAndMessaging::{
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow,
        };
        // SAFETY: read the foreground and its owner on this desktop. A modal
        // file picker or in-process remote UAC viewer belongs to the active
        // launcher interaction for the duration of that prompt.
        unsafe {
            let foreground = GetForegroundWindow();
            foreground == hwnd
                || GetAncestor(foreground, GA_ROOTOWNER) == hwnd
                || anyremote_debug_client::is_uac_viewer_window(foreground.0 as isize)
        }
    };
    #[cfg(not(windows))]
    let focused = window.is_focused()?;
    if !focused {
        window.hide()?;
    }
    Ok(())
}

fn update_background(window: &WebviewWindow, theme: Theme) {
    let color = match theme {
        Theme::Dark => Color(38, 38, 38, 255),
        _ => Color(255, 255, 255, 255),
    };
    if let Err(error) = window.set_background_color(Some(color)) {
        diagnostic!("Cannot update launcher background: {error}");
    }
}

#[cfg(windows)]
fn install_palette_subclass(window: &WebviewWindow) -> Result<(), Box<dyn std::error::Error>> {
    use windows::Win32::UI::Shell::SetWindowSubclass;
    let hwnd = window.hwnd()?;
    // SAFETY: installs static-lifetime subclass on the owned launcher HWND on its UI thread.
    if !unsafe { SetWindowSubclass(hwnd, Some(palette_window_proc), PALETTE_SUBCLASS_ID, 0) }
        .as_bool()
    {
        return Err("Cannot install launcher palette style guard".into());
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn palette_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    _id: usize,
    _data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use std::sync::atomic::Ordering;
    use windows::Win32::UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, STYLESTRUCT, WM_NCDESTROY, WM_STYLECHANGING,
        },
    };
    if message == WM_STYLECHANGING && FLOATING_PALETTE.load(Ordering::Acquire) && lparam.0 != 0 {
        // Intercept tao's WindowFlags::apply_diff SetWindowLongW calls before Windows commits
        // them, so FancyZones never observes WS_CAPTION or WS_EX_APPWINDOW on the search palette.
        // SAFETY: lparam points to a valid STYLESTRUCT supplied by User32 for WM_STYLECHANGING.
        let styles = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
        let which = wparam.0 as i32;
        if which == GWL_STYLE.0 {
            let (style, _) = palette_styles(styles.styleNew as isize, 0);
            styles.styleNew = style as u32;
        } else if which == GWL_EXSTYLE.0 {
            let (_, ex) = palette_styles(0, styles.styleNew as isize);
            styles.styleNew = ex as u32;
        }
    } else if message == WM_NCDESTROY {
        // SAFETY: removes this live subclass before HWND destruction completes.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(palette_window_proc), PALETTE_SUBCLASS_ID);
        }
    }
    // SAFETY: forwards message to remaining subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(windows)]
fn palette_styles(base_style: isize, base_ex: isize) -> (isize, isize) {
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
        WS_SYSMENU, WS_THICKFRAME,
    };
    let strip_style =
        (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0)
            as isize;
    let style = (base_style & !strip_style) | (WS_POPUP.0 as isize);
    let ex_style = (base_ex & !(WS_EX_APPWINDOW.0 as isize)) | (WS_EX_TOOLWINDOW.0 as isize);
    (style, ex_style)
}

#[cfg(windows)]
fn compute_centered_origin(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let work_w = (work_right - work_left).max(0);
    let work_h = (work_bottom - work_top).max(0);
    let x = work_left + ((work_w - width) / 2).max(0);
    let y = work_top + ((work_h - height) / 2).max(0);
    (x, y)
}

#[cfg(windows)]
fn apply_window_mode(window: &WebviewWindow, floating_palette: bool) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    use windows::Win32::{
        Graphics::Dwm::DwmExtendFrameIntoClientArea,
        UI::{
            Controls::MARGINS,
            WindowsAndMessaging::{
                GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
            },
        },
    };

    FLOATING_PALETTE.store(floating_palette, Ordering::Release);
    let _ = window.set_skip_taskbar(floating_palette);
    let owned = window.clone();
    window
        .run_on_main_thread(move || {
            let Ok(hwnd) = owned.hwnd() else {
                return;
            };
            // SAFETY: reads/updates window style flags on the owned launcher HWND on its UI thread.
            let (base_style, base_ex) = *BASE_STYLES.get_or_init(|| unsafe {
                (
                    GetWindowLongPtrW(hwnd, GWL_STYLE),
                    GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
                )
            });
            let (target_style, target_ex) = if floating_palette {
                palette_styles(base_style, base_ex)
            } else {
                (base_style, base_ex)
            };
            // SAFETY: updates style bits on live owned HWND while preserving runtime visibility/topmost flags.
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{WS_EX_TOPMOST, WS_VISIBLE};
                let cur_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let target_style = (target_style & !(WS_VISIBLE.0 as isize))
                    | (cur_style & (WS_VISIBLE.0 as isize));
                let target_ex = (target_ex & !(WS_EX_TOPMOST.0 as isize))
                    | (cur_ex & (WS_EX_TOPMOST.0 as isize));
                if cur_style != target_style || cur_ex != target_ex {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, target_style);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target_ex);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                    let margins = MARGINS {
                        cxLeftWidth: 1,
                        cxRightWidth: 1,
                        cyTopHeight: 1,
                        cyBottomHeight: 1,
                    };
                    let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
                }
            }
            if let Err(error) = round_native_corners(&owned) {
                diagnostic!("Cannot refresh launcher corner preference: {error}");
            }
        })
        .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn center_on_active_monitor(window: &WebviewWindow) {
    use windows::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::WindowsAndMessaging::{
            GetCursorPos, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        },
    };

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    // SAFETY: queries cursor monitor work area and repositions owned launcher HWND.
    unsafe {
        let mut cursor = POINT::default();
        if GetCursorPos(&mut cursor).is_err() {
            return;
        }
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        let (x, y) = compute_centered_origin(
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
            width,
            height,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn round_native_corners(window: &WebviewWindow) -> Result<(), Box<dyn std::error::Error>> {
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };

    let hwnd = window.hwnd()?;
    // SAFETY: the setup callback owns this live window on the UI thread and
    // supplies a correctly sized DWM_WINDOW_CORNER_PREFERENCE value.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&DWMWCP_ROUND as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of_val(&DWMWCP_ROUND) as u32,
        )?;
    }
    Ok(())
}

#[cfg(windows)]
fn report_shortcut_unavailable(app: &AppHandle) {
    if let Some(tray) = app.tray_by_id("anyremote")
        && let Err(error) = tray.set_tooltip(Some("AnyRemote · Win+R 不可用"))
    {
        diagnostic!("Cannot report unavailable launcher shortcut: {error}");
    }
}

#[cfg(windows)]
#[tauri::command]
pub fn is_uac_prompt_active() -> bool {
    anyremote_debug_client::is_uac_viewer_window(foreground())
}

pub fn show(app: &AppHandle) -> Result<(), String> {
    #[cfg(windows)]
    if anyremote_debug_client::focus_live_uac_viewer_window() {
        return Ok(());
    }
    let window = app.get_webview_window("main").ok_or("入口窗口已关闭。")?;
    #[cfg(windows)]
    {
        ACTIVATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(host) = app.try_state::<crate::host::Host>() {
            host.retry_pending_reconnects(app);
        }
        if let Some(task_view) = app.try_state::<std::sync::Arc<crate::task_view::TaskView>>()
            && let Ok(hwnd) = window.hwnd()
        {
            task_view.place_on_current_desktop(hwnd);
        }
    }
    #[cfg(windows)]
    {
        apply_window_mode(&window, true)?;
        center_on_active_monitor(&window);
    }
    window
        .set_always_on_top(true)
        .map_err(|error| error.to_string())?;
    window.unminimize().map_err(|error| error.to_string())?;
    window.show().map_err(|error| error.to_string())?;
    window.set_focus().map_err(|error| error.to_string())?;
    window
        .emit("launcher-activated", ())
        .map_err(|error| error.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LauncherPage {
    Search,
    Remotes,
}

#[tauri::command]
pub(crate) fn set_launcher_page(view: WebviewWindow, page: LauncherPage) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    let search = matches!(page, LauncherPage::Search);
    #[cfg(windows)]
    apply_window_mode(&view, search)?;
    view.set_always_on_top(search)
        .map_err(|error| error.to_string())?;
    if search {
        // A connection can finish in the background and return its form to
        // search without producing another focus event.
        dismiss_if_inactive(&view).map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub fn show_or_report(app: &AppHandle) {
    if let Err(error) = show(app) {
        diagnostic!("Cannot activate launcher: {error}");
    }
}

#[cfg(windows)]
pub fn show_server(app: &AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("入口窗口已关闭。")?;
    ACTIVATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Some(task_view) = app.try_state::<std::sync::Arc<crate::task_view::TaskView>>()
        && let Ok(hwnd) = window.hwnd()
    {
        task_view.place_on_current_desktop(hwnd);
    }
    apply_window_mode(&window, false)?;
    window
        .set_always_on_top(false)
        .map_err(|error| error.to_string())?;
    window.unminimize().map_err(|error| error.to_string())?;
    window.show().map_err(|error| error.to_string())?;
    window.set_focus().map_err(|error| error.to_string())?;
    window
        .emit("open-local-server", ())
        .map_err(|error| error.to_string())
}

#[cfg(windows)]
pub fn show_server_or_report(app: &AppHandle) {
    if let Err(error) = show_server(app) {
        diagnostic!("Cannot activate local server settings: {error}");
    }
}

pub fn shutdown(app: &AppHandle) {
    #[cfg(windows)]
    if let Some(shortcut) = app.try_state::<Shortcut>() {
        // Drop joins only the independent message thread. The hook never waits
        // for this UI thread, so shutdown cannot deadlock behind an activation.
        if let Ok(mut guard) = shortcut.0.lock() {
            guard.take();
        }
    }
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
        WS_SYSMENU, WS_THICKFRAME,
    };

    #[test]
    fn palette_styles_exclude_fancyzones_standard_window_flags() {
        let base_style = (WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0) as isize;
        let base_ex = WS_EX_APPWINDOW.0 as isize;
        let (style, ex) = palette_styles(base_style, base_ex);
        assert_ne!(style & (WS_POPUP.0 as isize), 0);
        assert_eq!(
            style
                & ((WS_CAPTION.0
                    | WS_THICKFRAME.0
                    | WS_MINIMIZEBOX.0
                    | WS_MAXIMIZEBOX.0
                    | WS_SYSMENU.0) as isize),
            0
        );
        assert_ne!(ex & (WS_EX_TOOLWINDOW.0 as isize), 0);
        assert_eq!(ex & (WS_EX_APPWINDOW.0 as isize), 0);
    }

    #[test]
    fn centered_origin_places_launcher_in_monitor_work_area() {
        assert_eq!(
            compute_centered_origin(1920, 0, 3840, 1040, 800, 508),
            (2480, 266)
        );
        // Oversized window clamps to work area origin rather than escaping off-screen.
        assert_eq!(compute_centered_origin(0, 40, 640, 480, 800, 508), (0, 40));
    }
}
