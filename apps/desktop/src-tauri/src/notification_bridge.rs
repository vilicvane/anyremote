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
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tauri::{AppHandle, Manager};
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{
        ToastDismissalReason, ToastDismissedEventArgs, ToastNotification, ToastNotificationManager,
    },
    Win32::{
        Foundation::{CLASS_E_NOAGGREGATION, E_NOINTERFACE},
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoInitializeEx, CoRegisterClassObject,
                CoRevokeClassObject, CoUninitialize, IClassFactory, IClassFactory_Impl,
                REGCLS_MULTIPLEUSE,
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
                RegCreateKeyExW, RegSetValueExW,
            },
        },
        UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
    },
    core::{
        BOOL, GUID, HRESULT, HSTRING, IInspectable, IUnknown, IUnknown_Vtbl, Interface, PCWSTR,
        Ref, implement,
    },
};

const TOAST_AUMID: &str = "AnyRemote.Desktop";
/// Canonical shell AppUserModelID matching `tauri.conf.json` (`identifier`) and
/// Tauri NSIS Start Menu shortcut (`AnyRemote.lnk`), used by client SMTC so
/// Windows 11 Quick Settings displays "AnyRemote" instead of "Unknown app".
pub(crate) const DESKTOP_SHELL_AUMID: &str = "dev.anyremote.desktop";
const TOAST_DISPLAY_NAME: &str = "AnyRemote";
const TOAST_APP_ICON_PNG: &[u8] = include_bytes!("../icons/128x128.png");
const TOAST_ACTIVATOR_CLSID_STR: &str = "{9E4B7C2D-5A31-4F8E-8B62-1D4C7A9E3F10}";
const TOAST_ACTIVATOR_CLSID: GUID = GUID::from_u128(0x9E4B7C2D_5A31_4F8E_8B62_1D4C7A9E3F10);
const MAX_ACTIVE_TOASTS: usize = 64;

#[repr(C)]
struct NotificationUserInputData {
    key: PCWSTR,
    value: PCWSTR,
}

#[windows_core::interface("53E31837-6600-4A81-9395-75CFFE746F94")]
unsafe trait INotificationActivationCallback: IUnknown {
    fn activate(
        &self,
        app_user_model_id: PCWSTR,
        invoked_args: PCWSTR,
        data: *const NotificationUserInputData,
        count: u32,
    ) -> HRESULT;
}

#[implement(INotificationActivationCallback)]
struct DesktopToastActivator;

impl INotificationActivationCallback_Impl for DesktopToastActivator_Impl {
    unsafe fn activate(
        &self,
        _app_user_model_id: PCWSTR,
        invoked_args: PCWSTR,
        _data: *const NotificationUserInputData,
        _count: u32,
    ) -> HRESULT {
        if !invoked_args.is_null()
            // SAFETY: COM supplies a NUL-terminated UTF-16 `invoked_args` string for the callback duration.
            && let Ok(token) = unsafe { invoked_args.to_string() }
            && !token.is_empty()
        {
            dispatch_activation(&token, "com");
        }
        HRESULT(0)
    }
}

#[implement(IClassFactory)]
struct DesktopToastClassFactory;

impl IClassFactory_Impl for DesktopToastClassFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        riid: *const GUID,
        object: *mut *mut std::ffi::c_void,
    ) -> windows::core::Result<()> {
        if object.is_null() || riid.is_null() {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_POINTER,
            ));
        }
        // SAFETY: caller supplied a valid out-pointer to receive the COM interface.
        unsafe {
            *object = std::ptr::null_mut();
        }
        if !outer.is_null() {
            return Err(windows::core::Error::from(CLASS_E_NOAGGREGATION));
        }
        let instance: INotificationActivationCallback = DesktopToastActivator.into();
        // SAFETY: queries the requested IID on our newly constructed COM object.
        unsafe {
            let hr = (Interface::vtable(&instance).base__.QueryInterface)(
                Interface::as_raw(&instance),
                riid,
                object,
            );
            if hr.is_ok() {
                Ok(())
            } else {
                Err(windows::core::Error::from(E_NOINTERFACE))
            }
        }
    }

    fn LockServer(&self, _lock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct ToastActivationMeta {
    group: String,
    notification_id: u32,
    app_group_id: Option<String>,
    app_name: Option<String>,
}

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static ICON_DIR: OnceLock<PathBuf> = OnceLock::new();
static REGISTERED: OnceLock<()> = OnceLock::new();
static COM_SERVER_STARTED: OnceLock<()> = OnceLock::new();
static COM_SERVER_STOP: AtomicBool = AtomicBool::new(false);
static ACTIVE_TOASTS: OnceLock<Mutex<HashMap<(String, u32), ToastNotification>>> = OnceLock::new();
static ACTIVE_META: OnceLock<Mutex<HashMap<String, ToastActivationMeta>>> = OnceLock::new();

fn active_toasts() -> &'static Mutex<HashMap<(String, u32), ToastNotification>> {
    ACTIVE_TOASTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_meta() -> &'static Mutex<HashMap<String, ToastActivationMeta>> {
    ACTIVE_META.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn init(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
    if let Ok(cache_dir) = app.path().app_cache_dir() {
        let dir = cache_dir.join("toast-icons");
        let _ = std::fs::create_dir_all(&dir);
        let _ = ICON_DIR.set(dir);
    }
    ensure_aumid_registered();
    ensure_com_activator_registered();
}

fn ensure_com_activator_registered() {
    COM_SERVER_STARTED.get_or_init(|| {
        COM_SERVER_STOP.store(false, Ordering::Release);
        let _ = thread::Builder::new()
            .name("anyremote-toast-com".into())
            .spawn(|| {
                // SAFETY: dedicated MTA thread owning the in-process COM class
                // object registration for Windows 11 Toast activation callbacks.
                if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                    return;
                }
                let factory: IClassFactory = DesktopToastClassFactory.into();
                // SAFETY: registers our live `IClassFactory` for `TOAST_ACTIVATOR_CLSID`.
                let cookie = unsafe {
                    CoRegisterClassObject(
                        &TOAST_ACTIVATOR_CLSID,
                        &factory,
                        CLSCTX_LOCAL_SERVER,
                        REGCLS_MULTIPLEUSE,
                    )
                };
                match cookie {
                    Ok(cookie) => {
                        while !COM_SERVER_STOP.load(Ordering::Acquire) {
                            thread::sleep(std::time::Duration::from_millis(250));
                        }
                        // SAFETY: revokes the COM class registration before CoUninitialize.
                        unsafe {
                            let _ = CoRevokeClassObject(cookie);
                        }
                    }
                    Err(err) => {
                        diagnostic!("Toast COM CustomActivator registration failed: {err}");
                    }
                }
                drop(factory);
                // SAFETY: balances CoInitializeEx on this dedicated MTA thread.
                unsafe {
                    CoUninitialize();
                }
            });
    });
}

fn dispatch_activation(token: &str, source: &str) {
    // Deduplicate WinRT `ToastNotification::Activated` and COM
    // `INotificationActivationCallback::Activate` so each click executes once.
    let Some(meta) = ({
        let mut map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(token)
    }) else {
        diagnostic!(
            "Toast activation ignored (source={source} no active metadata for token={token})"
        );
        return;
    };
    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(meta.group.clone(), meta.notification_id));
    }
    diagnostic!("Toast activation dispatched (source={source} token={token})");
    // SAFETY: allows our process's viewer thread to foreground the mapped window
    // while Windows Shell foreground activation rights are active from the Toast click.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if let Some(app) = APP_HANDLE.get().cloned() {
        let tok = token.to_owned();
        let grp = meta.app_group_id;
        let name = meta.app_name;
        tauri::async_runtime::spawn(async move {
            let window_to_open = {
                let host = app.state::<Host>();
                host.activate_remote_notification(&tok, grp, name).await
            };
            match window_to_open {
                Ok(Some((window_token, is_popup))) => {
                    if let Err(err) =
                        crate::host::open_tray_window(app, window_token.clone(), is_popup).await
                    {
                        diagnostic!(
                            "Notification window open failed (token={tok} window={window_token}): {err}"
                        );
                    } else {
                        diagnostic!(
                            "Notification window opened (token={tok} window={window_token} popup={is_popup})"
                        );
                    }
                }
                Ok(None) => {
                    diagnostic!(
                        "Remote notification activated with no matching window to open (token={tok})"
                    );
                }
                Err(err) => {
                    diagnostic!("Remote notification activation failed (token={tok}): {err}");
                }
            }
        });
    }
}

fn ensure_aumid_registered() {
    REGISTERED.get_or_init(|| {
        if let Err(err) = register_hkcu_aumid(TOAST_AUMID, TOAST_DISPLAY_NAME) {
            diagnostic!("Cannot register local Toast AUMID: {err}");
        }
    });
}

static SMTC_AUMID_REGISTERED: OnceLock<()> = OnceLock::new();

/// Ensures `HKCU\Software\Classes\AppUserModelId\dev.anyremote.desktop` carries
/// a friendly `DisplayName` and `IconUri` even in portable or dev runs where no
/// NSIS Start Menu shortcut exists.
pub(crate) fn ensure_smtc_aumid_registered() {
    SMTC_AUMID_REGISTERED.get_or_init(|| {
        let aumid_key = format!(r"Software\Classes\AppUserModelId\{DESKTOP_SHELL_AUMID}");
        if let Err(err) = write_hkcu_reg_sz(&aumid_key, Some("DisplayName"), TOAST_DISPLAY_NAME) {
            diagnostic!("Cannot register SMTC shell AUMID DisplayName: {err}");
        }
        if let Some(icon_path) = write_brand_aumid_icon() {
            let _ = write_hkcu_reg_sz(&aumid_key, Some("IconUri"), &icon_path);
        }
    });
}

fn write_hkcu_reg_sz(subkey: &str, value_name: Option<&str>, value: &str) -> Result<(), String> {
    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let mut hkey = HKEY::default();
    // SAFETY: creates or opens a per-user HKCU registry subkey.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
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
        return Err(format!("RegCreateKeyExW({subkey}) failed ({})", status.0));
    }
    let name_w: Option<Vec<u16>> =
        value_name.map(|n| OsStr::new(n).encode_wide().chain(Some(0)).collect());
    let data_w: Vec<u16> = OsStr::new(value).encode_wide().chain(Some(0)).collect();
    // SAFETY: `data_w` is NUL-terminated UTF-16 matching byte length passed to RegSetValueExW.
    let write_status = unsafe {
        let bytes = std::slice::from_raw_parts(
            data_w.as_ptr().cast::<u8>(),
            data_w.len() * std::mem::size_of::<u16>(),
        );
        let name_ptr = name_w
            .as_ref()
            .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
        RegSetValueExW(hkey, name_ptr, None, REG_SZ, Some(bytes))
    };
    // SAFETY: closes the registry key opened above.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if write_status.0 != 0 {
        return Err(format!(
            "RegSetValueExW({subkey}) failed ({})",
            write_status.0
        ));
    }
    Ok(())
}

fn write_brand_aumid_icon() -> Option<String> {
    let dir = ICON_DIR.get()?;
    let path = dir.join("anyremote-aumid-icon.png");
    let needs_write = std::fs::read(&path)
        .map(|existing| existing.as_slice() != TOAST_APP_ICON_PNG)
        .unwrap_or(true);
    if needs_write {
        let _ = std::fs::write(&path, TOAST_APP_ICON_PNG);
    }
    let raw = path.to_str()?;
    Some(raw.strip_prefix(r"\\?\").unwrap_or(raw).to_owned())
}

fn register_hkcu_aumid(aumid: &str, display_name: &str) -> Result<(), String> {
    let aumid_key = format!(r"Software\Classes\AppUserModelId\{aumid}");
    write_hkcu_reg_sz(&aumid_key, Some("DisplayName"), display_name)?;
    write_hkcu_reg_sz(
        &aumid_key,
        Some("CustomActivator"),
        TOAST_ACTIVATOR_CLSID_STR,
    )?;
    if let Some(icon_path) = write_brand_aumid_icon() {
        let _ = write_hkcu_reg_sz(&aumid_key, Some("IconUri"), &icon_path);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_str) = exe.to_str()
    {
        let clsid_key =
            format!(r"Software\Classes\CLSID\{TOAST_ACTIVATOR_CLSID_STR}\LocalServer32");
        let cmd = format!("\"{exe_str}\" --background");
        let _ = write_hkcu_reg_sz(&clsid_key, None, &cmd);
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
    {
        let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
        if meta_map.len() >= MAX_ACTIVE_TOASTS * 2
            && let Some(oldest) = meta_map.keys().next().cloned()
        {
            meta_map.remove(&oldest);
        }
        meta_map.insert(
            token.clone(),
            ToastActivationMeta {
                group: group.clone(),
                notification_id: notif_id,
                app_group_id: notification.app_group_id.clone(),
                app_name: notification.app_name.clone(),
            },
        );
    }

    let act_token = token.clone();
    let _ = toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_sender, _args| {
            dispatch_activation(&act_token, "winrt");
            Ok(())
        },
    ));

    let dis_group = group.clone();
    let dis_token = token.clone();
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
        if user_canceled {
            let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
            meta_map.remove(&dis_token);
        }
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
                let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
                meta_map.remove(&token);
            }
        }
        Err(err) => {
            diagnostic!("CreateToastNotifierWithId failed: {err}");
            let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&(group, notif_id));
            let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
            meta_map.remove(&token);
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
    // Intentionally keep `active_meta` bounded until activation, user dismiss,
    // or `clear_attempt`: clicking a Toast banner right as the remote app
    // replaces or auto-clears it must still route the activation cleanly.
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
    {
        let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
        meta_map.retain(|_, m| m.group != group);
    }
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupWithId(&HSTRING::from(&group), &HSTRING::from(TOAST_AUMID));
    }
}

/// Clears all mirrored Toasts on desktop client exit.
pub(crate) fn remove_all() {
    COM_SERVER_STOP.store(true, Ordering::Release);
    {
        let mut map = active_toasts().lock().unwrap_or_else(|e| e.into_inner());
        map.clear();
    }
    {
        let mut meta_map = active_meta().lock().unwrap_or_else(|e| e.into_inner());
        meta_map.clear();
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

fn toast_header_id(app_name: &str, remote_name: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((remote_name.len() as u64).to_be_bytes());
    hash.update(remote_name.as_bytes());
    hash.update((app_name.len() as u64).to_be_bytes());
    hash.update(app_name.as_bytes());
    let digest = hash.finalize();
    let mut id = String::with_capacity(18);
    id.push_str("h-");
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{b:02x}");
    }
    id
}

fn build_toast_xml(
    launch_token: &str,
    title: &str,
    body: &[String],
    app_name: Option<&str>,
    remote_name: &str,
    icon_uri: Option<&str>,
) -> String {
    build_toast_xml_for_locale(
        launch_token,
        title,
        body,
        app_name,
        remote_name,
        icon_uri,
        anyremote_debug_client::ui_locale(),
    )
}

fn build_toast_xml_for_locale(
    launch_token: &str,
    title: &str,
    body: &[String],
    app_name: Option<&str>,
    remote_name: &str,
    icon_uri: Option<&str>,
    locale: anyremote_debug_client::UiLocale,
) -> String {
    let remote = remote_name.trim();
    let app = app_name.map(str::trim).filter(|s| !s.is_empty());
    let suffix = match locale {
        anyremote_debug_client::UiLocale::ZhCn => {
            if remote.is_empty() {
                "（远端）".to_owned()
            } else {
                format!("（远端 · {remote}）")
            }
        }
        anyremote_debug_client::UiLocale::En => {
            if remote.is_empty() {
                " (Remote)".to_owned()
            } else {
                format!(" (Remote · {remote})")
            }
        }
    };
    let header_title = app.map(|app_label| format!("{app_label}{suffix}"));
    let display_title = if header_title.is_some() {
        title.to_owned()
    } else {
        format!("{title}{suffix}")
    };
    let mut xml = String::with_capacity(512);
    xml.push_str(r#"<toast activationType="foreground" launch=""#);
    xml.push_str(&xml_escape(launch_token));
    xml.push_str(r#"">"#);
    if let (Some(app_label), Some(header)) = (app, header_title.as_deref()) {
        let header_id = toast_header_id(app_label, remote);
        xml.push_str(r#"<header id=""#);
        xml.push_str(&header_id);
        xml.push_str(r#"" title=""#);
        xml.push_str(&xml_escape(header));
        xml.push_str(r#"" arguments=""#);
        xml.push_str(&xml_escape(launch_token));
        xml.push_str(r#""/>"#);
    }
    xml.push_str(r#"<visual><binding template="ToastGeneric">"#);
    if let Some(uri) = icon_uri {
        xml.push_str(r#"<image placement="appLogoOverride" src=""#);
        xml.push_str(&xml_escape(uri));
        xml.push_str(r#""/>"#);
    }
    xml.push_str("<text>");
    xml.push_str(&xml_escape(&display_title));
    xml.push_str("</text>");
    for line in body.iter().take(3) {
        xml.push_str("<text>");
        xml.push_str(&xml_escape(line));
        xml.push_str("</text>");
    }
    xml.push_str("</binding></visual></toast>");
    xml
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_xml_escapes_markup_and_formats_header_and_logo() {
        let xml = build_toast_xml_for_locale(
            "r2-n-1-5-42",
            "Alice <VIP> & Bob",
            &["Hello \"world\"".into(), "Line 2 'ok'".into()],
            Some("微信"),
            "work-pc",
            Some("file:///C:/cache/icon-01.png"),
            anyremote_debug_client::UiLocale::ZhCn,
        );
        assert!(xml.contains(r#"launch="r2-n-1-5-42""#));
        assert!(xml.contains(r#"title="微信（远端 · work-pc）""#));
        assert!(xml.contains(
            r#"<image placement="appLogoOverride" src="file:///C:/cache/icon-01.png"/>"#
        ));
        assert!(xml.contains("<text>Alice &lt;VIP&gt; &amp; Bob</text>"));
        assert!(xml.contains("<text>Hello &quot;world&quot;</text>"));
        assert!(xml.contains("<text>Line 2 &apos;ok&apos;</text>"));
        let untitled_app = build_toast_xml_for_locale(
            "r2-n-1-5-43",
            "系统通知",
            &[],
            None,
            "work-pc",
            None,
            anyremote_debug_client::UiLocale::ZhCn,
        );
        assert!(untitled_app.contains("<text>系统通知（远端 · work-pc）</text>"));
        assert!(!untitled_app.contains("<header "));
        let xml_en = build_toast_xml_for_locale(
            "r2-n-1-5-44",
            "New message",
            &[],
            Some("Mail"),
            "work-pc",
            None,
            anyremote_debug_client::UiLocale::En,
        );
        assert!(xml_en.contains(r#"title="Mail (Remote · work-pc)""#));
        assert!(xml_en.contains("<text>New message</text>"));
        assert_eq!(group_for_attempt(7), "r7");
        assert_eq!(tag_for_notification(152222), "n152222");
    }
}
