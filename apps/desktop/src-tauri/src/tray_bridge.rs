//! Reconciles user-opted-in remote tray icons with local Tauri `TrayIcon`
//! instances on the Windows notification area.
//!
//! Invariants (`Record 98`):
//! - Default OFF: never creates a local tray icon unless `icon.mapped == true`
//!   and its owning `Backend` is `"online"`.
//! - Immediate cleanup: toggling off, remote `NIM_DELETE`, session restriction,
//!   or disconnect removes the corresponding local `TrayIcon` immediately.
//! - Left-click (`PrimaryClick`) and right-click (`ContextClick`) forward
//!   directly to the owning remote session and source tray icon; if a primary
//!   or context activation causes an unmapped independent window on that remote
//!   to appear or take foreground in standalone APP mode, it is automatically
//!   mapped and focused.

use crate::{
    host::Host,
    model::{Directory, RemoteTrayIcon},
};
use anyremote_session::TrayIconAction;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use std::{
    collections::HashMap,
    io::Cursor,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tauri::{
    AppHandle, Manager, WebviewWindow,
    image::Image,
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

#[derive(Clone, PartialEq, Eq)]
struct DesiredTray {
    token: String,
    tooltip: String,
    icon_url: Option<String>,
}

struct ActiveTray {
    local_id: String,
    desired: DesiredTray,
}

static MIRRORED_TRAYS: Mutex<Option<HashMap<String, ActiveTray>>> = Mutex::new(None);
static NEXT_LOCAL_TRAY_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_local_tray_id() -> String {
    let seq = NEXT_LOCAL_TRAY_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("anyremote-remote-tray-{seq}")
}

fn format_tooltip(icon: &RemoteTrayIcon, remote_name: &str) -> String {
    let title = icon.title.trim();
    if title.is_empty() {
        format!("远端托盘图标（{remote_name}）")
    } else {
        format!("{title}（远端 · {remote_name}）")
    }
}

/// Decodes the remote tray icon PNG without stamping a corner badge: notification
/// area icons are small and apps often encode their own status badges in the
/// bottom-right corner. Remote origin is shown in the hover tooltip instead.
pub(crate) fn decode_png_to_tray_icon(data_url: Option<&str>) -> Image<'static> {
    if let Some(url) = data_url
        && let Some(b64) = url.strip_prefix("data:image/png;base64,")
        && let Ok(bytes) = BASE64.decode(b64)
        && let Some(decoded) = decode_png_rgba(&bytes)
    {
        return decoded;
    }
    crate::icons::fallback()
}

fn decode_png_rgba(png_bytes: &[u8]) -> Option<Image<'static>> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    if buf_size == 0 || buf_size > 1024 * 1024 * 4 {
        return None;
    }
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if !(1..=512).contains(&info.width) || !(1..=512).contains(&info.height) {
        return None;
    }
    let pixel_count = (info.width as usize) * (info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            let needed = pixel_count * 4;
            if info.buffer_size() < needed {
                return None;
            }
            buf.truncate(needed);
            buf
        }
        png::ColorType::GrayscaleAlpha => {
            let needed = pixel_count * 2;
            if info.buffer_size() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[g, a] in buf[..needed].as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Rgb => {
            let needed = pixel_count * 3;
            if info.buffer_size() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[r, g, b] in buf[..needed].as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if info.buffer_size() < pixel_count {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in &buf[..pixel_count] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Some(Image::new_owned(rgba, info.width, info.height))
}

/// Must run on the Tauri main thread (`Host::publish_remote` schedules this there).
pub(crate) fn reconcile(app: &AppHandle) {
    let Ok(snapshot) = app.state::<Host>().snapshot() else {
        return;
    };
    reconcile_directory(app, &snapshot);
}

fn reconcile_directory(app: &AppHandle, snapshot: &Directory) {
    let online_names: HashMap<&str, &str> = snapshot
        .backends
        .iter()
        .filter(|b| b.status == "online")
        .map(|b| (b.id.as_str(), b.name.as_str()))
        .collect();

    let mut desired: HashMap<String, DesiredTray> = HashMap::new();
    for icon in &snapshot.tray_icons {
        if !icon.mapped {
            continue;
        }
        let Some(&remote_name) = online_names.get(icon.backend_id.as_str()) else {
            continue;
        };
        desired.insert(
            icon.id.clone(),
            DesiredTray {
                token: icon.id.clone(),
                tooltip: format_tooltip(icon, remote_name),
                icon_url: icon.icon_url.clone(),
            },
        );
    }

    let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.get_or_insert_with(HashMap::new);

    let removed: Vec<String> = active
        .keys()
        .filter(|token| !desired.contains_key(*token))
        .cloned()
        .collect();
    for token in removed {
        if let Some(old) = active.remove(&token)
            && let Some(tray) = app.remove_tray_by_id(&old.local_id)
        {
            let _ = tray.set_visible(false);
            drop(tray);
        }
    }

    for (key, meta) in desired {
        if let Some(prev) = active.get_mut(&key) {
            if prev.desired == meta {
                continue;
            }
            if let Some(tray) = app.tray_by_id(&prev.local_id) {
                if prev.desired.tooltip != meta.tooltip {
                    let _ = tray.set_tooltip(Some(&meta.tooltip));
                }
                if prev.desired.icon_url != meta.icon_url {
                    let img = decode_png_to_tray_icon(meta.icon_url.as_deref());
                    let _ = tray.set_icon(Some(img));
                }
                prev.desired = meta;
                continue;
            }
            let old_id = prev.local_id.clone();
            active.remove(&key);
            if let Some(tray) = app.remove_tray_by_id(&old_id) {
                let _ = tray.set_visible(false);
                drop(tray);
            }
        }

        let local_id = next_local_tray_id();
        let token = meta.token.clone();
        let img = decode_png_to_tray_icon(meta.icon_url.as_deref());
        let built = TrayIconBuilder::with_id(&local_id)
            .icon(img)
            .tooltip(&meta.tooltip)
            .show_menu_on_left_click(false)
            .on_tray_icon_event(move |tray, event| {
                if let TrayIconEvent::Click {
                    button,
                    button_state: MouseButtonState::Up,
                    position,
                    ..
                } = event
                {
                    let action = match button {
                        MouseButton::Left => Some(TrayIconAction::PrimaryClick),
                        MouseButton::Right => Some(TrayIconAction::ContextClick),
                        MouseButton::Middle => None,
                    };
                    if let Some(action) = action {
                        let click_pos =
                            Some([position.x.round() as i32, position.y.round() as i32]);
                        let handle = tray.app_handle().clone();
                        let tok = token.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Err(error) =
                                dispatch_tray_activation(handle, tok, action, click_pos).await
                            {
                                diagnostic!("Remote tray activation failed: {error}");
                            }
                        });
                    }
                }
            })
            .build(app);
        match built {
            Ok(_) => {
                active.insert(
                    key,
                    ActiveTray {
                        local_id,
                        desired: meta,
                    },
                );
            }
            Err(error) => {
                diagnostic!("Cannot create mirrored local tray icon {local_id}: {error}");
            }
        }
    }
}

pub(crate) fn remove_all(app: &AppHandle) {
    let ids: Vec<String> = {
        let mut guard = MIRRORED_TRAYS.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .take()
            .map(|m| m.into_values().map(|a| a.local_id).collect())
            .unwrap_or_default()
    };
    for tray_id in ids {
        if let Some(tray) = app.remove_tray_by_id(&tray_id) {
            let _ = tray.set_visible(false);
            drop(tray);
        }
    }
}

async fn dispatch_tray_activation(
    app: AppHandle,
    token: String,
    action: TrayIconAction,
    click_pos: Option<[i32; 2]>,
) -> Result<(), String> {
    if matches!(action, TrayIconAction::ContextClick)
        && let Some(pos) = click_pos
    {
        anyremote_debug_client::record_tray_popup_anchor(pos);
    }
    let window_to_open = {
        let host = app.state::<Host>();
        host.activate_remote_tray(&token, action).await?
    };
    if let Some((window_id, is_popup)) = window_to_open {
        let _ = crate::host::open_tray_window(app, window_id, is_popup).await;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayClick {
    Primary,
    Context,
}

impl From<TrayClick> for TrayIconAction {
    fn from(value: TrayClick) -> Self {
        match value {
            TrayClick::Primary => Self::PrimaryClick,
            TrayClick::Context => Self::ContextClick,
        }
    }
}

#[tauri::command]
pub async fn set_remote_tray_icon_mapped(
    view: WebviewWindow,
    host: tauri::State<'_, Host>,
    profiles: tauri::State<'_, crate::profile_commands::Profiles>,
    icon_id: String,
    mapped: bool,
) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    let (backend_id, desired) = host.set_remote_tray_mapped(&icon_id, mapped).await?;
    if let Err(error) = profiles.set_mapped_tray_icons(&backend_id, desired) {
        diagnostic!("Cannot persist mapped tray icons for {backend_id}: {error}");
    }
    Ok(())
}

#[tauri::command]
pub async fn activate_remote_tray_icon(
    app: AppHandle,
    view: WebviewWindow,
    icon_id: String,
    click: TrayClick,
) -> Result<(), String> {
    crate::host::authorize(&view, None)?;
    dispatch_tray_activation(app, icon_id, click.into(), None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_snapshot_without_corner_badge_and_formats_remote_tooltip() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 32, 32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let pixels = [20u8, 140, 240, 255].repeat(32 * 32);
            writer.write_image_data(&pixels).unwrap();
        }
        let url = format!("data:image/png;base64,{}", BASE64.encode(&png_bytes));
        let icon = decode_png_to_tray_icon(Some(&url));
        assert_eq!((icon.width(), icon.height()), (32, 32));
        // Both top-left and bottom-right corner pixels remain unmodified (no corner badge).
        assert_eq!(&icon.rgba()[0..4], &[20, 140, 240, 255]);
        let last = icon.rgba().len() - 4;
        assert_eq!(&icon.rgba()[last..], &[20, 140, 240, 255]);

        let titled = RemoteTrayIcon {
            id: "t1".into(),
            backend_id: "b1".into(),
            title: "WeChat".into(),
            app_name: Some("WeChat".into()),
            icon_url: None,
            mapped: true,
        };
        assert_eq!(format_tooltip(&titled, "A9457"), "WeChat（远端 · A9457）");

        let untitled = RemoteTrayIcon {
            title: "   ".into(),
            ..titled
        };
        assert_eq!(format_tooltip(&untitled, "A9457"), "远端托盘图标（A9457）");
    }
}
