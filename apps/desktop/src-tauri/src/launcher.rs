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
    round_native_corners(window)?;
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
