//! Platform integration stays behind the native host boundary.
use crate::model::{Application, Directory, MediaSession, Progress};
use tauri::WebviewWindow;

#[cfg(windows)]
const LIBRARY_ID: &str = "dev.anyremote.desktop";

/// Called from Tauri's setup callback, on the window's owning UI thread.
pub fn initialize_library(window: &WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    windows::install(window.hwnd().map_err(|e| e.to_string())?, LIBRARY_ID, false)
        .map_err(|e| format!("无法设置窗口任务栏身份：{e}"))?;
    #[cfg(windows)]
    watch_library(window);
    #[cfg(not(windows))]
    let _ = window;
    Ok(())
}

#[cfg(windows)]
fn watch_library(window: &WebviewWindow) {
    if let Err(error) = launcher::watch(window) {
        diagnostic!("Launcher taskbar previews unavailable: {error}");
    }
}

#[cfg(windows)]
pub fn refresh_library(window: &WebviewWindow) -> Result<(), String> {
    launcher::refresh(window)
}

#[cfg(windows)]
pub(crate) fn shutdown_library() {
    launcher::shutdown();
    windows::clear_brand_window_icon();
}

#[cfg(windows)]
pub(crate) fn apply_brand_window_icon(hwnd: ::windows::Win32::Foundation::HWND) {
    windows::apply_brand_window_icon(hwnd);
}

#[cfg(windows)]
pub(crate) fn clear_brand_window_icon() {
    windows::clear_brand_window_icon();
}

/// Called on the native viewer thread before the borrowed HWND is shown.
#[cfg(windows)]
pub fn identify_remote_viewer(
    hwnd: isize,
    backend_id: &str,
    application_id: &str,
    window_key: Option<&str>,
    display_key: Option<&str>,
    media_invoker: Option<
        std::sync::Arc<dyn Fn(anyremote_session::MediaControlAction) + Send + Sync>,
    >,
) -> Result<(), String> {
    let hwnd_raw = hwnd;
    let hwnd = ::windows::Win32::Foundation::HWND(hwnd as _);
    crate::launcher::bind_mapped_shortcut(hwnd, application_id == "desktop");
    let identity = windows::application_id(backend_id, application_id);
    windows::install(hwnd, &identity, true)
        .map_err(|e| format!("无法设置远端窗口任务栏身份：{e}"))?;
    if let Some(key) = window_key {
        jumplist::register_mapped(
            hwnd_raw,
            identity.clone(),
            jumplist::UnmapTarget::Window(key.to_owned()),
        );
    } else if let Some(key) = display_key {
        jumplist::register_mapped(
            hwnd_raw,
            identity.clone(),
            jumplist::UnmapTarget::Display(key.to_owned()),
        );
    }
    mapped_assets::bind(hwnd, backend_id, window_key, media_invoker).map_err(|e| e.to_string())
}

#[cfg(windows)]
pub(crate) fn refresh_remote_badges(backend_id: &str) {
    mapped_assets::refresh_backend_icons(backend_id);
}

#[cfg(windows)]
pub(crate) fn sync_jumplists(directory: &Directory) {
    jumplist::sync_directory(directory);
}

#[cfg(windows)]
pub(crate) fn clear_jumplists() {
    jumplist::clear_all();
}

#[cfg(windows)]
pub(crate) fn refresh_jumplists() {
    jumplist::refresh_all();
}

#[cfg(windows)]
pub(crate) fn refresh_remote_anchor_locale() {
    launcher::refresh_locale();
}

#[cfg(windows)]
#[path = "mapped_shell_assets.rs"]
mod mapped_assets;

#[cfg(windows)]
pub(crate) fn request_remote_attention(key: &str) -> bool {
    mapped_assets::attention(key)
}

#[cfg(windows)]
pub(crate) fn request_unmapped_remote_attention(app: &tauri::AppHandle, key: String) {
    launcher::attention(app, key);
}

#[cfg(windows)]
pub(crate) fn pulse_remote_anchor(app: &tauri::AppHandle, backend_id: String) {
    launcher::pulse_anchor(app, backend_id);
}

#[cfg(windows)]
pub(crate) fn apply_remote_viewer_asset(key: &str, asset: &anyremote_session::WindowAsset) {
    if let Err(error) = mapped_assets::apply(key, asset) {
        diagnostic!("Cannot update mapped taskbar artwork: {error}");
    }
}

#[cfg(windows)]
pub(crate) fn has_remote_viewer_icon(key: &str) -> bool {
    mapped_assets::has_icon(key)
}

#[cfg(windows)]
pub(crate) fn apply_remote_media_controls(
    key: &str,
    controls: Option<anyremote_session::WindowMediaControls>,
) {
    if let Err(error) = mapped_assets::apply_media_controls(key, controls) {
        diagnostic!("Cannot update mapped taskbar media controls: {error}");
    }
}

#[cfg(windows)]
pub(crate) type RemoteMediaSessionEntry = (
    String,
    anyremote_session::WindowMediaControls,
    std::sync::Arc<dyn Fn(anyremote_session::MediaControlAction) + Send + Sync>,
);

#[cfg(windows)]
pub(crate) fn sync_unmapped_remote_media_controls(sessions: Vec<RemoteMediaSessionEntry>) {
    mapped_assets::sync_unmapped_media_controls(sessions);
}

#[cfg(windows)]
pub(crate) fn invalidate_remote_preview(
    app: &tauri::AppHandle,
    key: String,
    kind: anyremote_session::WindowAssetKind,
) {
    launcher::invalidate(app, key, kind);
}

#[cfg(windows)]
pub(crate) fn seed_remote_preview_asset(
    app: &tauri::AppHandle,
    key: String,
    asset: anyremote_session::WindowAsset,
) {
    launcher::seed_asset(app, key, asset);
}

/// Installs identity before the hidden window is shown. COM values and subclass
/// callbacks stay on the UI thread; no native handles cross the renderer boundary.
pub async fn prepare(
    window: &WebviewWindow,
    application: Option<&Application>,
    media: Option<&MediaSession>,
    progress: Option<&Progress>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let identity = application.map(|app| windows::application_id(&app.backend_id, &app.id));
        let owned_window = window.clone();
        let media = media.cloned();
        let progress = progress.cloned();
        let (send, receive) = tokio::sync::oneshot::channel();
        window
            .run_on_main_thread(move || {
                let result = owned_window
                    .hwnd()
                    .map_err(|e| e.to_string())
                    .and_then(|hwnd| {
                        windows::install(
                            hwnd,
                            identity.as_deref().unwrap_or(LIBRARY_ID),
                            identity.is_some(),
                        )
                        .map_err(|e| format!("无法设置窗口任务栏身份：{e}"))?;
                        if identity.is_some() {
                            taskbar::install(
                                hwnd,
                                owned_window.app_handle().clone(),
                                media.as_ref(),
                                progress,
                            )
                            .map_err(|e| format!("无法创建任务栏媒体按钮：{e}"))?;
                        } else {
                            watch_library(&owned_window);
                        }
                        Ok(())
                    });
                let _ = send.send(result);
            })
            .map_err(|e| e.to_string())?;
        receive
            .await
            .map_err(|_| "窗口已关闭，无法设置任务栏身份。".to_owned())?
    }
    #[cfg(not(windows))]
    {
        let _ = (window, application, media, progress);
        Ok(())
    }
}

#[cfg(windows)]
#[path = "shell_jumplist.rs"]
pub(crate) mod jumplist;
#[cfg(windows)]
#[path = "shell_windows.rs"]
mod windows;

#[cfg(windows)]
use tauri::Manager;
#[cfg(windows)]
#[path = "launcher_previews.rs"]
mod launcher;
#[cfg(windows)]
#[path = "taskbar.rs"]
mod taskbar;

pub fn sync_media(app: &tauri::AppHandle, directory: &Directory) {
    #[cfg(windows)]
    for remote in &directory.windows {
        let Some(media) = directory
            .media_sessions
            .iter()
            .find(|media| media.application_id == remote.application_id)
        else {
            continue;
        };
        let Some(window) = app.get_webview_window(&format!("mapped-{}", remote.id)) else {
            continue;
        };
        let playing = media.playing;
        let revision = directory.revision;
        let owned = window.clone();
        if let Err(error) = window.run_on_main_thread(move || {
            let result = owned.hwnd().map_err(|e| e.to_string()).and_then(|hwnd| {
                taskbar::update(hwnd, playing, revision).map_err(|e| e.to_string())
            });
            if let Err(error) = result {
                diagnostic!("Cannot update thumbnail media state: {error}");
            }
        }) {
            diagnostic!("Cannot dispatch thumbnail media state: {error}");
        }
    }
    #[cfg(not(windows))]
    let _ = (app, directory);
}

pub async fn set_progress(window: &WebviewWindow, progress: &Progress) -> Result<(), String> {
    #[cfg(windows)]
    {
        let owned = window.clone();
        let progress = progress.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        window
            .run_on_main_thread(move || {
                let result = owned.hwnd().map_err(|e| e.to_string()).and_then(|hwnd| {
                    taskbar::set_progress(hwnd, progress).map_err(|e| e.to_string())
                });
                let _ = send.send(result);
            })
            .map_err(|e| e.to_string())?;
        receive.await.map_err(|_| "窗口已关闭。".to_owned())?
    }
    #[cfg(not(windows))]
    {
        let _ = (window, progress);
        Err("当前平台尚未接入原生进度展示。".into())
    }
}
