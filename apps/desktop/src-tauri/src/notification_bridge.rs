//! Mirrors live remote Windows Toast notifications as native local Windows 11
//! Toasts with bidirectional activation and user dismissal.
//!
//! Design invariants:
//! - Registers a stable per-user HKCU AppUserModelId (`AnyRemote.Desktop`) so
//!   unpackaged Win32 `ToastNotificationManager::CreateToastNotifierWithId`
//!   works without MSIX / Sparse Package installation.
//! - Uses bounded `Tag` (`n<id>`) and `Group` (`r<attempt>`) identifiers so
//!   remote removal (`NotificationRemoved`) and disconnect/exit clean up Action
//!   Center entries cleanly without touching unrelated apps.
//! - Only `ToastDismissalReason::UserCanceled` forwards dismissal back to the
//!   host; `ApplicationHidden` and `TimedOut` never dismiss remote notifications.

use crate::host::Host;
use anyremote_session::SystemNotification;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tauri::{AppHandle, Manager};
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{
        ToastDismissalReason, ToastDismissedEventArgs, ToastNotification, ToastNotificationManager,
    },
    Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    },
    core::{HSTRING, IInspectable, PCWSTR},
};

const TOAST_AUMID: &str = "AnyRemote.Desktop";
const TOAST_DISPLAY_NAME: &str = "AnyRemote";
const MAX_ACTIVE_TOASTS: usize = 64;

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static ICON_DIR: OnceLock<PathBuf> = OnceLock::new();
static REGISTERED: OnceLock<()> = OnceLock::new();
static ACTIVE_TOASTS: OnceLock<Mutex<HashMap<(String, u32), ToastNotification>>> = OnceLock::new();

fn active_toasts() -> &'static Mutex<HashMap<(String, u32), ToastNotification>> {
    ACTIVE_TOASTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn init(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
    if let Ok(cache_dir) = app.path().app_cache_dir() {
        let dir = cache_dir.join("toast-icons");
        let _ = std::fs::create_dir_all(&dir);
        let _ = ICON_DIR.set(dir);
    }
    ensure_aumid_registered();
}

fn ensure_aumid_registered() {
    REGISTERED.get_or_init(|| {
        if let Err(err) = register_hkcu_aumid(TOAST_AUMID, TOAST_DISPLAY_NAME) {
            diagnostic!("Cannot register local Toast AUMID: {err}");
        }
    });
}

fn register_hkcu_aumid(aumid: &str, display_name: &str) -> Result<(), String> {
    let subkey: Vec<u16> = OsStr::new(&format!(r"Software\Classes\AppUserModelId\{aumid}"))
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut hkey = HKEY::default();
    // SAFETY: creates or opens per-user HKCU AppUserModelId registration key.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if status.0 != 0 {
        return Err(format!("RegCreateKeyExW failed ({})", status.0));
    }

    let value_name: Vec<u16> = OsStr::new("DisplayName")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let value_data: Vec<u16> = OsStr::new(display_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: `value_data` is NUL-terminated UTF-16 matching byte length passed to RegSetValueExW.
    let write_status = unsafe {
        let bytes = std::slice::from_raw_parts(
            value_data.as_ptr().cast::<u8>(),
            value_data.len() * std::mem::size_of::<u16>(),
        );
        RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), None, REG_SZ, Some(bytes))
    };
    // SAFETY: closes the registry key opened above.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if write_status.0 != 0 {
        return Err(format!("RegSetValueExW failed ({})", write_status.0));
    }
    Ok(())
}

pub(crate) fn group_for_attempt(attempt: u64) -> String {
    format!("r{attempt}")
}

pub(crate) fn tag_for_notification(notification_id: u32) -> String {
    format!("n{notification_id}")
}

/// Posts a mirrored remote Windows Toast notification on the local desktop and
/// wires click activation and explicit user dismissal back to the remote host.
pub(crate) fn post(
    attempt: u64,
    remote_name: &str,
    token: String,
    notification: SystemNotification,
) {
    if APP_HANDLE.get().is_none() {
        return;
    }
    ensure_aumid_registered();

    let icon_uri = notification
        .icon_png
        .as_deref()
        .and_then(write_cached_icon_uri);
    let xml = build_toast_xml(
        &token,
        &notification.title,
        &notification.body,
        notification.app_name.as_deref(),
        remote_name,
        icon_uri.as_deref(),
    );

    let doc = match XmlDocument::new() {
        Ok(d) => d,
        Err(err) => {
            diagnostic!("Toast XmlDocument::new failed: {err}");
            return;
        }
    };
    if let Err(err) = doc.LoadXml(&HSTRING::from(&xml)) {
        diagnostic!("Toast LoadXml failed: {err}");
        return;
    }
    let toast = match ToastNotification::CreateToastNotification(&doc) {
        Ok(t) => t,
        Err(err) => {
            diagnostic!("CreateToastNotification failed: {err}");
            return;
        }
    };

    let group = group_for_attempt(attempt);
    let tag = tag_for_notification(notification.notification_id);
    let _ = toast.SetGroup(&HSTRING::from(&group));
    let _ = toast.SetTag(&HSTRING::from(&tag));

    let notif_id = notification.notification_id;
    let act_group = group.clone();
    let act_token = token.clone();
    let act_app_group = notification.app_group_id.clone();
    let act_app_name = notification.app_name.clone();
    let _ = toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_sender, _args| {
            {
                let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&(act_group.clone(), notif_id));
            }
            if let Some(app) = APP_HANDLE.get().cloned() {
                let tok = act_token.clone();
                let grp = act_app_group.clone();
                let name = act_app_name.clone();
                tauri::async_runtime::spawn(async move {
                    let window_to_open = {
                        let host = app.state::<Host>();
                        host.activate_remote_notification(&tok, grp, name).await
                    };
                    match window_to_open {
                        Ok(Some((window_token, is_popup))) => {
                            if let Err(err) =
                                crate::host::open_tray_window(app, window_token, is_popup).await
                            {
                                diagnostic!("Notification window open failed: {err}");
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            diagnostic!("Remote notification activation failed: {err}");
                        }
                    }
                });
            }
            Ok(())
        },
    ));

    let dis_group = group.clone();
    let dis_token = token;
    let _ = toast.Dismissed(&TypedEventHandler::<
        ToastNotification,
        ToastDismissedEventArgs,
    >::new(move |_sender, args| {
        let was_tracked = {
            let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&(dis_group.clone(), notif_id)).is_some()
        };
        let user_canceled = args
            .as_ref()
            .and_then(|a| a.Reason().ok())
            .is_some_and(|r| r == ToastDismissalReason::UserCanceled);
        if was_tracked
            && user_canceled
            && let Some(app) = APP_HANDLE.get().cloned()
        {
            let tok = dis_token.clone();
            tauri::async_runtime::spawn(async move {
                let host = app.state::<Host>();
                if let Err(err) = host.dismiss_remote_notification(&tok).await {
                    diagnostic!("Remote notification dismiss failed: {err}");
                }
            });
        }
        Ok(())
    }));

    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_ACTIVE_TOASTS
            && let Some(oldest) = map.keys().next().cloned()
        {
            map.remove(&oldest);
        }
        map.insert((group.clone(), notif_id), toast.clone());
    }

    match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(TOAST_AUMID)) {
        Ok(notifier) => {
            if let Err(err) = notifier.Show(&toast) {
                diagnostic!("ToastNotifier::Show failed: {err}");
                let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&(group, notif_id));
            }
        }
        Err(err) => {
            diagnostic!("CreateToastNotifierWithId failed: {err}");
            let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&(group, notif_id));
        }
    }
}

/// Removes one previously mirrored Toast from local Action Center (triggered
/// when the notification is read or dismissed on the remote host).
pub(crate) fn remove(attempt: u64, notification_id: u32) {
    let group = group_for_attempt(attempt);
    let tag = tag_for_notification(notification_id);
    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(group.clone(), notification_id));
    }
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupedTagWithId(
            &HSTRING::from(&tag),
            &HSTRING::from(&group),
            &HSTRING::from(TOAST_AUMID),
        );
    }
}

/// Clears all mirrored Toasts belonging to one remote connection attempt
/// (on disconnect or session restriction).
pub(crate) fn clear_attempt(attempt: u64) {
    let group = group_for_attempt(attempt);
    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(g, _), _| g != &group);
    }
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupWithId(&HSTRING::from(&group), &HSTRING::from(TOAST_AUMID));
    }
}

/// Clears all mirrored Toasts on desktop client exit.
pub(crate) fn remove_all() {
    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        map.clear();
    }
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.ClearWithId(&HSTRING::from(TOAST_AUMID));
    }
}

fn write_cached_icon_uri(png_bytes: &[u8]) -> Option<String> {
    if !png_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let dir = ICON_DIR.get()?;
    let digest = Sha256::digest(png_bytes);
    let mut name = String::with_capacity(28);
    name.push_str("icon-");
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut name, "{b:02x}");
    }
    name.push_str(".png");
    let path = dir.join(name);
    if !path.exists() {
        let _ = std::fs::write(&path, png_bytes);
    }
    path_to_file_uri(&path)
}

fn path_to_file_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    Some(format!("file:///{}", stripped.replace('\\', "/")))
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && !matches!(c, '\n' | '\r' | '\t') => {}
            c => out.push(c),
        }
    }
    out
}

fn build_toast_xml(
    launch_token: &str,
    title: &str,
    body: &[String],
    app_name: Option<&str>,
    remote_name: &str,
    icon_uri: Option<&str>,
) -> String {
    let attribution = match app_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(app) if !app.eq_ignore_ascii_case(remote_name.trim()) => {
            format!("{app} · {}", remote_name.trim())
        }
        Some(app) => app.to_owned(),
        None => remote_name.trim().to_owned(),
    };
    let mut xml = String::with_capacity(512);
    xml.push_str(r#"<toast activationType="foreground" launch=""#);
    xml.push_str(&xml_escape(launch_token));
    xml.push_str(r#""><visual><binding template="ToastGeneric">"#);
    if let Some(uri) = icon_uri {
        xml.push_str(r#"<image placement="appLogoOverride" src=""#);
        xml.push_str(&xml_escape(uri));
        xml.push_str(r#""/>"#);
    }
    xml.push_str("<text>");
    xml.push_str(&xml_escape(title));
    xml.push_str("</text>");
    for line in body.iter().take(3) {
        xml.push_str("<text>");
        xml.push_str(&xml_escape(line));
        xml.push_str("</text>");
    }
    if !attribution.is_empty() {
        xml.push_str(r#"<text placement="attribution">"#);
        xml.push_str(&xml_escape(&attribution));
        xml.push_str("</text>");
    }
    xml.push_str("</binding></visual></toast>");
    xml
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_xml_escapes_markup_and_formats_attribution_and_logo() {
        let xml = build_toast_xml(
            "r2-n-1-5-42",
            "Alice <VIP> & Bob",
            &["Hello \"world\"".into(), "Line 2 'ok'".into()],
            Some("微信"),
            "wsh-station",
            Some("file:///C:/cache/icon-01.png"),
        );
        assert!(xml.contains(r#"launch="r2-n-1-5-42""#));
        assert!(xml.contains(
            r#"<image placement="appLogoOverride" src="file:///C:/cache/icon-01.png"/>"#
        ));
        assert!(xml.contains("<text>Alice &lt;VIP&gt; &amp; Bob</text>"));
        assert!(xml.contains("<text>Hello &quot;world&quot;</text>"));
        assert!(xml.contains("<text>Line 2 &apos;ok&apos;</text>"));
        assert!(xml.contains(r#"<text placement="attribution">微信 · wsh-station</text>"#));
        assert_eq!(group_for_attempt(7), "r7");
        assert_eq!(tag_for_notification(152222), "n152222");
    }
}
