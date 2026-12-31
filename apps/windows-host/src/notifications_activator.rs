//! Universal Windows 10/11 Toast notification payload lookup and
//! `INotificationActivationCallback` / protocol invocation so clicking a
//! mirrored notification activates the exact target tab, chat, or item inside
//! Chromium browsers, Electron apps, Outlook, Telegram, and other Win32 apps.
//!
//! Privacy invariant: raw Toast `launch` payloads may contain webpage URLs or
//! message identifiers and must never be written to diagnostic logs.

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{CString, OsStr, c_char, c_int, c_void},
    io::{Read, Write},
    mem::size_of,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HMODULE, MAX_PATH, PROPERTYKEY, REGDB_E_CLASSNOTREG},
        System::{
            Com::{
                CLSCTX_ACTIVATE_32_BIT_SERVER, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER,
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED,
                CoCreateInstance, CoInitializeEx, CoUninitialize,
                StructuredStorage::PropVariantClear,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, REG_SZ,
                RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
            },
            Threading::CREATE_NO_WINDOW,
        },
        UI::{
            Shell::{
                PropertiesSystem::{
                    GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName,
                },
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL},
        },
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, PCWSTR, s, w},
};

const MAX_LAUNCH_ARG_BYTES: usize = 4_096;
const MAX_WORKER_REQUEST_BYTES: usize = 16_384;
const MAX_WORKER_RESPONSE_BYTES: usize = 4_096;
const WORKER_ACTIVATE_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_START_MENU_SHORTCUTS: usize = 512;
const MAX_START_MENU_DEPTH: usize = 4;

// `PKEY_AppUserModel_ID` = {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 5
const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};
// `PKEY_AppUserModel_ToastActivatorCLSID` = {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 26
const PKEY_TOAST_ACTIVATOR_CLSID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 26,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToastActivationType {
    Foreground,
    Protocol,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToastLaunchInfo {
    pub activation_type: ToastActivationType,
    pub launch_args: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct WpnToastRecord {
    pub primary_id: Option<String>,
    pub launch: Option<ToastLaunchInfo>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ToastActivationResult {
    pub invoked: bool,
    /// Canonical packaged AUMID of the target window when protocol/system-toast
    /// activation opens a different host app than the toast sender (for example
    /// `ms-settings:*` -> Windows Settings).
    pub target_aumid: Option<&'static str>,
}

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

type SqliteOpenV2Fn =
    unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type SqliteBusyTimeoutFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type SqlitePrepareV2Fn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type SqliteBindInt64Fn = unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int;
type SqliteStepFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type SqliteColumnBlobFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_void;
type SqliteColumnBytesFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type SqliteFinalizeFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type SqliteCloseFn = unsafe extern "C" fn(*mut c_void) -> c_int;

struct WinSqlite3 {
    _module: HMODULE,
    open_v2: SqliteOpenV2Fn,
    busy_timeout: SqliteBusyTimeoutFn,
    prepare_v2: SqlitePrepareV2Fn,
    bind_int64: SqliteBindInt64Fn,
    step: SqliteStepFn,
    column_blob: SqliteColumnBlobFn,
    column_bytes: SqliteColumnBytesFn,
    finalize: SqliteFinalizeFn,
    close: SqliteCloseFn,
}

// SAFETY: `winsqlite3.dll` stays loaded for process lifetime and its exported
// C function pointers are thread-safe to share across threads.
unsafe impl Send for WinSqlite3 {}
// SAFETY: read-only function pointer table for a permanently loaded system DLL.
unsafe impl Sync for WinSqlite3 {}

static WINSQLITE3: OnceLock<Option<WinSqlite3>> = OnceLock::new();

fn winsqlite3() -> Option<&'static WinSqlite3> {
    WINSQLITE3
        .get_or_init(|| {
            // SAFETY: loads the standard system `winsqlite3.dll` from System32.
            let module = unsafe { LoadLibraryW(w!("winsqlite3.dll")) }.ok()?;
            // SAFETY: each resolved symbol matches the documented SQLite 3 C ABI.
            unsafe {
                let open_v2: SqliteOpenV2Fn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_open_v2"))?);
                let busy_timeout: SqliteBusyTimeoutFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_busy_timeout"))?);
                let prepare_v2: SqlitePrepareV2Fn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_prepare_v2"))?);
                let bind_int64: SqliteBindInt64Fn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_bind_int64"))?);
                let step: SqliteStepFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_step"))?);
                let column_blob: SqliteColumnBlobFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_column_blob"))?);
                let column_bytes: SqliteColumnBytesFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_column_bytes"))?);
                let finalize: SqliteFinalizeFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_finalize"))?);
                let close: SqliteCloseFn =
                    std::mem::transmute(GetProcAddress(module, s!("sqlite3_close"))?);
                Some(WinSqlite3 {
                    _module: module,
                    open_v2,
                    busy_timeout,
                    prepare_v2,
                    bind_int64,
                    step,
                    column_blob,
                    column_bytes,
                    finalize,
                    close,
                })
            }
        })
        .as_ref()
}

fn wpn_database_path() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    let path = PathBuf::from(local_app_data)
        .join("Microsoft")
        .join("Windows")
        .join("Notifications")
        .join("wpndatabase.db");
    path.is_file().then_some(path)
}

/// Read the original `<toast launch="..." activationType="...">` attributes and
/// handler `PrimaryId` (AUMID) for a live WPN notification from
/// `%LocalAppData%\Microsoft\Windows\Notifications\wpndatabase.db` in read-only
/// WAL-aware mode. Joining `NotificationHandler` recovers the real AUMID for
/// unpackaged `app:desktop` notifications whose WinRT `UserNotification::AppInfo()`
/// returns an error.
pub(super) fn read_wpn_toast_record(notification_id: u32) -> Option<WpnToastRecord> {
    let db_path = wpn_database_path()?;
    read_wpn_toast_record_from_path(&db_path, notification_id)
}

fn read_wpn_toast_record_from_path(db_path: &Path, notification_id: u32) -> Option<WpnToastRecord> {
    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_OPEN_READONLY: c_int = 1;
    const MAX_PRIMARY_ID_BYTES: usize = 512;

    let api = winsqlite3()?;
    let path_c = CString::new(db_path.to_str()?).ok()?;
    let mut db: *mut c_void = std::ptr::null_mut();

    // SAFETY: read-only SQLite open against the WPN database path.
    let rc = unsafe {
        (api.open_v2)(
            path_c.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY,
            std::ptr::null(),
        )
    };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            // SAFETY: balances sqlite3_open_v2 allocation on error.
            unsafe {
                let _ = (api.close)(db);
            }
        }
        return None;
    }

    struct DbGuard {
        api: &'static WinSqlite3,
        db: *mut c_void,
    }
    impl Drop for DbGuard {
        fn drop(&mut self) {
            // SAFETY: closes the opened SQLite handle once.
            unsafe {
                let _ = (self.api.close)(self.db);
            }
        }
    }
    let _db_guard = DbGuard { api, db };

    // SAFETY: live read-only SQLite connection.
    unsafe {
        let _ = (api.busy_timeout)(db, 100);
    }

    let sql = c"SELECT n.Payload, h.PrimaryId FROM Notification n LEFT JOIN NotificationHandler h ON n.HandlerId = h.RecordId WHERE n.Id = ?1";
    let mut stmt: *mut c_void = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated SQL query on live connection `db`.
    let prep_rc =
        unsafe { (api.prepare_v2)(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
    if prep_rc != SQLITE_OK || stmt.is_null() {
        return None;
    }

    struct StmtGuard {
        api: &'static WinSqlite3,
        stmt: *mut c_void,
    }
    impl Drop for StmtGuard {
        fn drop(&mut self) {
            // SAFETY: finalizes prepared statement before `DbGuard` closes `db`.
            unsafe {
                let _ = (self.api.finalize)(self.stmt);
            }
        }
    }
    let _stmt_guard = StmtGuard { api, stmt };

    // SAFETY: binds parameter 1, steps once, and reads UTF-8 column slices within
    // SQLite's documented lifetime (valid until finalize/step). `column_blob` is
    // invoked before `column_bytes` per SQLite 3 C API guidance.
    let (xml, primary_id) = unsafe {
        if (api.bind_int64)(stmt, 1, i64::from(notification_id)) != SQLITE_OK {
            return None;
        }
        if (api.step)(stmt) != SQLITE_ROW {
            return None;
        }
        let read_utf8 = |col: c_int, max_len: usize| -> Option<String> {
            let ptr = (api.column_blob)(stmt, col);
            let len = (api.column_bytes)(stmt, col);
            if ptr.is_null() || len <= 0 || len as usize > max_len {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize);
            let text = std::str::from_utf8(slice).ok()?.trim();
            (!text.is_empty() && !text.contains('\0')).then(|| text.to_owned())
        };
        (read_utf8(0, 65_536), read_utf8(1, MAX_PRIMARY_ID_BYTES))
    };

    let launch = xml.as_deref().and_then(parse_toast_xml_launch);
    if primary_id.is_none() && launch.is_none() {
        return None;
    }
    Some(WpnToastRecord { primary_id, launch })
}

/// Parses `<toast ...>` root attributes (`launch` and `activationType`) from a
/// Windows Toast XML payload without allocating an XML DOM.
pub(super) fn parse_toast_xml_launch(xml: &str) -> Option<ToastLaunchInfo> {
    let lower = xml.to_ascii_lowercase();
    let start = lower.find("<toast")?;
    let rest = &xml[start + "<toast".len()..];
    // Next character after "<toast" must be whitespace, '>' or '/'.
    let first = rest.as_bytes().first().copied()?;
    if !first.is_ascii_whitespace() && first != b'>' && first != b'/' {
        return None;
    }

    // Locate the end of the opening `<toast ...>` tag respecting quoted attributes.
    let mut quote: Option<u8> = None;
    let mut tag_end = None;
    for (i, &b) in rest.as_bytes().iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => {
                tag_end = Some(i);
                break;
            }
            None => {}
        }
    }
    let attrs = &rest[..tag_end?];

    let mut activation_type = ToastActivationType::Foreground;
    let mut launch_args = None;

    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            continue;
        }
        let q = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        let raw_val = &attrs[val_start..i];
        if i < bytes.len() {
            i += 1;
        }

        if name.eq_ignore_ascii_case("activationtype") {
            let v = xml_unescape(raw_val);
            if v.eq_ignore_ascii_case("protocol") {
                activation_type = ToastActivationType::Protocol;
            } else if v.eq_ignore_ascii_case("background") {
                activation_type = ToastActivationType::Background;
            } else {
                activation_type = ToastActivationType::Foreground;
            }
        } else if name.eq_ignore_ascii_case("launch") {
            let unescaped = xml_unescape(raw_val);
            if !unescaped.is_empty() && unescaped.len() <= MAX_LAUNCH_ARG_BYTES {
                launch_args = Some(unescaped);
            }
        }
    }

    Some(ToastLaunchInfo {
        activation_type,
        launch_args,
    })
}

fn xml_unescape(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                if ch != '\0' {
                    out.push(ch);
                }
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(super) fn is_safe_protocol_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_LAUNCH_ARG_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    const BLOCKED: &[&str] = &[
        "file",
        "cmd",
        "powershell",
        "pwsh",
        "mshta",
        "javascript",
        "jscript",
        "vbscript",
        "wscript",
        "cscript",
        "search-ms",
        "ms-msdt",
        "ms-cxh",
    ];
    !BLOCKED.iter().any(|b| scheme.eq_ignore_ascii_case(b))
}

/// Narrower URI check used when `<toast launch="...">` omits
/// `activationType="protocol"`: avoids mistaking arbitrary `key:value` app
/// arguments (such as `ButtonActionId::Settings` or `page:home`) for shell URIs.
pub(super) fn is_implicit_launch_uri(uri: &str) -> bool {
    if !is_safe_protocol_uri(uri) {
        return false;
    }

    let trimmed = uri.trim();
    let Some((scheme, rest)) = trimmed.split_once(':') else {
        return false;
    };

    if scheme.eq_ignore_ascii_case("ms-settings") || scheme.eq_ignore_ascii_case("windowsdefender")
    {
        return true;
    }

    rest.starts_with("//") && rest.len() > 2
}

/// Maps a protocol URI to the packaged Windows app AUMID that hosts it, so the
/// host can immediately match an already-open Settings or Windows Security
/// window even though the originating Toast had a `Windows.SystemToast.*` AUMID.
pub(super) fn protocol_target_aumid(uri: &str) -> Option<&'static str> {
    let (scheme, _) = uri.trim().split_once(':')?;

    if scheme.eq_ignore_ascii_case("ms-settings") {
        Some("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel")
    } else if scheme.eq_ignore_ascii_case("windowsdefender") {
        Some("Microsoft.SecHealthUI_8wekyb3d8bbwe!SecHealthUI")
    } else {
        None
    }
}

/// Windows system Toast handlers (`app:system`) that rely on in-process
/// `ToastNotification.Activated` callbacks without a registered `CustomActivator`
/// COM CLSID and are absent from `FOLDERID_AppsFolder` (so
/// `IApplicationActivationManager::ActivateApplication` rejects them with
/// `E_INVALIDARG 0x80070057`). Maps verified handlers to their canonical
/// `ms-settings:` / `windowsdefender:` destinations.
pub(super) fn resolve_system_toast_uri(
    aumid: &str,
    launch_args: Option<&str>,
) -> Option<&'static str> {
    let lower = aumid.trim().to_ascii_lowercase();

    if lower == "windows.systemtoast.windowsupdate.monotificationapps" {
        return Some("ms-settings:appsfeatures");
    }

    if lower.starts_with("windows.systemtoast.windowsupdate.") {
        if let Some(args) = launch_args {
            let args_lower = args.to_ascii_lowercase();
            if args_lower.contains("activehours") {
                return Some("ms-settings:windowsupdate-activehours");
            }
            if args_lower.contains("restart") || args_lower.contains("reboot") {
                return Some("ms-settings:windowsupdate-restartoptions");
            }
        }
        return Some("ms-settings:windowsupdate");
    }

    match lower.as_str() {
        "windows.systemtoast.startupapp" => Some("ms-settings:startupapps"),
        "windows.systemtoast.autoplay" => Some("ms-settings:autoplay"),
        "windows.systemtoast.bthprops" => Some("ms-settings:bluetooth"),
        "windows.systemtoast.connectionmanager" => Some("ms-settings:network"),
        "windows.systemtoast.ethernet" => Some("ms-settings:network-ethernet"),
        "windows.systemtoast.locationmanager" => Some("ms-settings:privacy-location"),
        "windows.systemtoast.print.notification" => Some("ms-settings:printers"),
        "windows.systemtoast.usb.notification" => Some("ms-settings:usb"),
        "windows.systemtoast.graphics.autohdr" | "windows.systemtoast.graphics.sr" => {
            Some("ms-settings:display-advancedgraphics")
        }
        "windows.systemtoast.cameratroubleshooter" => Some("ms-settings:camera"),
        "windows.systemtoast.devicemanagement" | "windows.systemtoast.deviceenrollmentactivity" => {
            Some("ms-settings:workplace")
        }
        "windows.defender" => Some("windowsdefender://"),
        _ => None,
    }
}

/// Unregistered Windows internal Toast handler IDs (`app:system`) that are
/// never present in `FOLDERID_AppsFolder` and always fail
/// `IApplicationActivationManager::ActivateApplication` with `E_INVALIDARG`.
pub(super) fn is_non_activatable_system_toast_aumid(aumid: &str) -> bool {
    let lower = aumid.trim().to_ascii_lowercase();
    lower.starts_with("windows.systemtoast.")
        || lower.starts_with("windows.actioncenter.")
        || lower.starts_with("windows.system.")
        || lower == "windows.defender"
        || lower.starts_with("windows.defender.")
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkerActivationRequest {
    CustomActivator {
        aumid: String,
        clsid: String,
        args: String,
    },
    ProtocolUri {
        aumid: String,
        uri: String,
    },
    PackagedAumid {
        aumid: String,
    },
}

#[derive(Serialize, Deserialize)]
struct WorkerActivationResponse {
    ok: bool,
    hr: u32,
    #[serde(default)]
    detail: Option<String>,
}

fn format_guid_string(guid: &GUID) -> String {
    let b = guid.data4;
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        guid.data1, guid.data2, guid.data3, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
    )
}

/// Runs inside a short-lived Medium-integrity (`0x2000`, `TokenUIAccess = 0`)
/// child process (`anyremote-windows-host.exe --notification-activate-worker`)
/// so per-user `HKCU\Software\Classes\[WOW6432Node\]CLSID` COM servers (which
/// Windows `combase.dll` rejects with `REGDB_E_CLASSNOTREG` from `0x3010`
/// UIAccess processes), protocol URIs, and packaged AUMID activations all
/// execute natively with standard user integrity.
///
/// Privacy invariant: payloads arrive over an anonymous stdin pipe rather than
/// process command-line arguments and are never echoed to diagnostics.
pub(crate) fn run_activate_worker() -> anyhow::Result<()> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take((MAX_WORKER_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    anyhow::ensure!(
        raw.len() <= MAX_WORKER_REQUEST_BYTES,
        "notification activation request exceeds limit"
    );
    let request: WorkerActivationRequest = serde_json::from_slice(&raw)?;

    // SAFETY: grants foreground activation permission to the target app launched or invoked below.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    let response = execute_worker_request(&request);
    let encoded = serde_json::to_vec(&response)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&encoded)?;
    stdout.flush()?;
    Ok(())
}

fn execute_worker_request(request: &WorkerActivationRequest) -> WorkerActivationResponse {
    match request {
        WorkerActivationRequest::CustomActivator { aumid, clsid, args } => {
            let Some(guid) = parse_guid_string(clsid) else {
                return WorkerActivationResponse {
                    ok: false,
                    hr: E_FAIL.0 as u32,
                    detail: Some("invalid activator CLSID".into()),
                };
            };
            execute_custom_activator_direct(aumid, guid, args)
        }
        WorkerActivationRequest::ProtocolUri { uri, .. } => execute_protocol_uri_direct(uri),
        WorkerActivationRequest::PackagedAumid { aumid } => {
            match crate::applications::activate_aumid(aumid) {
                Ok(_) => WorkerActivationResponse {
                    ok: true,
                    hr: 0,
                    detail: None,
                },
                Err(err) => WorkerActivationResponse {
                    ok: false,
                    hr: E_FAIL.0 as u32,
                    detail: Some(format!("{err:#}")),
                },
            }
        }
    }
}

fn execute_custom_activator_direct(
    aumid: &str,
    clsid: GUID,
    args_str: &str,
) -> WorkerActivationResponse {
    // SAFETY: private MTA initialization for COM activation on this thread/process.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances CoInitializeEx on this thread.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }
    let _com = ComGuard(com_ok);

    let aumid_w: Vec<u16> = OsStr::new(aumid).encode_wide().chain(Some(0)).collect();
    let args_w: Vec<u16> = OsStr::new(args_str).encode_wide().chain(Some(0)).collect();

    // Try default 64-bit / registered view first; if `REGDB_E_CLASSNOTREG`,
    // retry explicitly against 32-bit `WOW6432Node\CLSID\...\LocalServer32`
    // servers (such as 32-bit Intel DSA or legacy Win32 tray apps).
    // SAFETY: activates the app's registered `INotificationActivationCallback`
    // COM server with NUL-terminated UTF-16 AUMID and launch arguments.
    let callback = unsafe {
        match CoCreateInstance::<_, INotificationActivationCallback>(
            &clsid,
            None,
            CLSCTX_LOCAL_SERVER | CLSCTX_INPROC_SERVER,
        ) {
            Ok(cb) => Ok(cb),
            Err(err) if err.code() == REGDB_E_CLASSNOTREG => {
                CoCreateInstance::<_, INotificationActivationCallback>(
                    &clsid,
                    None,
                    CLSCTX_LOCAL_SERVER | CLSCTX_ACTIVATE_32_BIT_SERVER,
                )
            }
            Err(err) => Err(err),
        }
    };

    match callback {
        Ok(cb) => {
            // SAFETY: live COM interface and NUL-terminated UTF-16 buffers.
            let hr = unsafe {
                cb.activate(
                    PCWSTR(aumid_w.as_ptr()),
                    PCWSTR(args_w.as_ptr()),
                    std::ptr::null(),
                    0,
                )
            };
            WorkerActivationResponse {
                ok: hr.is_ok(),
                hr: hr.0 as u32,
                detail: None,
            }
        }
        Err(err) => WorkerActivationResponse {
            ok: false,
            hr: err.code().0 as u32,
            detail: Some(err.to_string()),
        },
    }
}

fn execute_protocol_uri_direct(uri: &str) -> WorkerActivationResponse {
    // SAFETY: private STA initialization for ShellExecuteExW on this thread/process.
    let com_ok =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    struct StaGuard(bool);
    impl Drop for StaGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances CoInitializeEx on this thread.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }
    let _sta = StaGuard(com_ok);

    // SAFETY: grants foreground activation permission to the protocol target.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    let uri_w: Vec<u16> = OsStr::new(uri.trim())
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(uri_w.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY: `uri_w` and `w!("open")` outlive this synchronous ShellExecuteExW call.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => WorkerActivationResponse {
            ok: true,
            hr: 0,
            detail: None,
        },
        Err(err) => WorkerActivationResponse {
            ok: false,
            hr: err.code().0 as u32,
            detail: Some(err.to_string()),
        },
    }
}

/// Runs `request` inside a clean Medium-integrity (`0x2000`, `TokenUIAccess = 0`)
/// child process when the host itself runs with `TokenUIAccess = 1` (`0x3010`),
/// bypassing Windows COM's `g_fDisablePerUserActivations` restriction on `HKCU`
/// CLSIDs and ensuring spawned protocol/COM targets never inherit UIAccess.
fn dispatch_activation_in_medium(request: &WorkerActivationRequest) -> WorkerActivationResponse {
    // SAFETY: grant foreground activation right before handing off to child or COM target.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if !crate::applications::is_non_elevated_uiaccess() {
        return execute_worker_request(request);
    }

    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            return WorkerActivationResponse {
                ok: false,
                hr: E_FAIL.0 as u32,
                detail: Some(format!("resolve host executable: {err}")),
            };
        }
    };
    let payload = match serde_json::to_vec(request) {
        Ok(bytes) => bytes,
        Err(err) => {
            return WorkerActivationResponse {
                ok: false,
                hr: E_FAIL.0 as u32,
                detail: Some(format!("encode activation request: {err}")),
            };
        }
    };

    // Spawning our own executable via `CreateProcessW` automatically strips
    // `TokenUIAccess` and resets mandatory integrity from `0x3010` to `0x2000`.
    let mut child = match Command::new(exe)
        .arg("--notification-activate-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return WorkerActivationResponse {
                ok: false,
                hr: E_FAIL.0 as u32,
                detail: Some(format!("spawn medium notification worker: {err}")),
            };
        }
    };

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&payload)
    {
        let _ = child.kill();
        let _ = child.wait();
        return WorkerActivationResponse {
            ok: false,
            hr: E_FAIL.0 as u32,
            detail: Some(format!("write medium notification worker request: {err}")),
        };
    }

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return WorkerActivationResponse {
            ok: false,
            hr: E_FAIL.0 as u32,
            detail: Some("missing medium notification worker stdout".into()),
        };
    };

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let _reader = std::thread::Builder::new()
        .name("anyremote-notif-worker-io".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let res = stdout
                .take((MAX_WORKER_RESPONSE_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map(|_| buf);
            let _ = tx.send(res);
        });

    match rx.recv_timeout(WORKER_ACTIVATE_TIMEOUT) {
        Ok(Ok(bytes)) => {
            let _ = child.wait();
            match serde_json::from_slice::<WorkerActivationResponse>(&bytes) {
                Ok(resp) => resp,
                Err(err) => WorkerActivationResponse {
                    ok: false,
                    hr: E_FAIL.0 as u32,
                    detail: Some(format!("decode medium notification worker response: {err}")),
                },
            }
        }
        Ok(Err(err)) => {
            let _ = child.kill();
            let _ = child.wait();
            WorkerActivationResponse {
                ok: false,
                hr: E_FAIL.0 as u32,
                detail: Some(format!("read medium notification worker stdout: {err}")),
            }
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            WorkerActivationResponse {
                ok: false,
                hr: E_FAIL.0 as u32,
                detail: Some("medium notification worker timed out".into()),
            }
        }
    }
}

pub(crate) fn activate_aumid_in_medium(aumid: &str) {
    let req = WorkerActivationRequest::PackagedAumid {
        aumid: aumid.to_owned(),
    };
    let resp = dispatch_activation_in_medium(&req);
    if !resp.ok {
        crate::diagnostic!(
            "Notification AUMID activation failed for {aumid}: {}",
            resp.detail.as_deref().unwrap_or("unknown error")
        );
    }
}

fn launch_protocol_uri(aumid: &str, uri: &str, source: &str) -> bool {
    let uri_owned = uri.trim().to_owned();
    let aumid_owned = aumid.to_owned();
    let source_owned = source.to_owned();

    let handle = std::thread::Builder::new()
        .name("anyremote-toast-uri".into())
        .spawn(move || {
            let resp = dispatch_activation_in_medium(&WorkerActivationRequest::ProtocolUri {
                aumid: aumid_owned.clone(),
                uri: uri_owned,
            });
            crate::diagnostic!(
                "Notification protocol activation ({source_owned}): aumid={aumid_owned} ok={} hr=0x{:08x}",
                resp.ok,
                resp.hr
            );
            resp.ok
        });

    match handle {
        Ok(thread) => thread.join().unwrap_or(false),
        Err(err) => {
            crate::diagnostic!(
                "Notification protocol activation thread spawn failed: aumid={aumid} err={err}"
            );
            false
        }
    }
}

#[derive(Default)]
pub(super) struct ToastActivatorResolver {
    resolved: HashMap<String, Option<GUID>>,
    shortcut_index: Option<HashMap<String, GUID>>,
}

impl ToastActivatorResolver {
    pub(super) fn resolve(&mut self, aumid: &str) -> Option<GUID> {
        let key = aumid.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(&cached) = self.resolved.get(&key) {
            return cached;
        }
        let clsid =
            read_registry_custom_activator(aumid).or_else(|| self.lookup_start_menu_clsid(&key));
        self.resolved.insert(key, clsid);
        clsid
    }

    fn lookup_start_menu_clsid(&mut self, key_lower: &str) -> Option<GUID> {
        let index = self
            .shortcut_index
            .get_or_insert_with(scan_start_menu_activators);
        if let Some(&clsid) = index.get(key_lower) {
            return Some(clsid);
        }
        // Secondary Chromium profiles (e.g. `Chrome.<ProfileHash>`) share the
        // channel's primary Start Menu `ToastActivatorCLSID`.
        if let Some((base, _)) = key_lower.split_once('.')
            && !base.is_empty()
            && let Some(&clsid) = index.get(base)
        {
            return Some(clsid);
        }
        None
    }
}

fn read_registry_custom_activator(aumid: &str) -> Option<GUID> {
    let subkey = format!(r"Software\Classes\AppUserModelId\{aumid}");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for access in [KEY_READ, KEY_READ | KEY_WOW64_32KEY] {
            if let Some(raw) = read_reg_sz(root, &subkey, "CustomActivator", access)
                && let Some(guid) = parse_guid_string(&raw)
            {
                return Some(guid);
            }
        }
    }
    None
}

fn read_reg_sz(
    root: HKEY,
    subkey: &str,
    value_name: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Option<String> {
    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let value_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut hkey = HKEY::default();
    // SAFETY: opens read-only registry subkey under predefined HKEY root.
    if unsafe { RegOpenKeyExW(root, PCWSTR(subkey_w.as_ptr()), None, access, &mut hkey) }.0 != 0 {
        return None;
    }
    let mut reg_type = REG_SZ;
    let mut buf = [0u16; MAX_PATH as usize];
    let mut bytes = (buf.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: queries UTF-16 string into stack buffer and closes `hkey`.
    let status = unsafe {
        let status = RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut bytes),
        );
        let _ = RegCloseKey(hkey);
        status
    };
    if status.0 != 0 || reg_type != REG_SZ || bytes < 2 {
        return None;
    }
    let units = (bytes as usize / 2).min(buf.len());
    let len = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    String::from_utf16(&buf[..len]).ok()
}

pub(super) fn parse_guid_string(raw: &str) -> Option<GUID> {
    let trimmed = raw.trim().trim_start_matches('{').trim_end_matches('}');
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return None;
    }
    let d1 = u32::from_str_radix(parts[0], 16).ok()?;
    let d2 = u16::from_str_radix(parts[1], 16).ok()?;
    let d3 = u16::from_str_radix(parts[2], 16).ok()?;
    let d4_hi = u16::from_str_radix(parts[3], 16).ok()?;
    let d4_lo = u64::from_str_radix(parts[4], 16).ok()?;
    let hi = d4_hi.to_be_bytes();
    let lo = d4_lo.to_be_bytes();
    Some(GUID::from_values(
        d1,
        d2,
        d3,
        [hi[0], hi[1], lo[2], lo[3], lo[4], lo[5], lo[6], lo[7]],
    ))
}

fn scan_start_menu_activators() -> HashMap<String, GUID> {
    let mut map = HashMap::new();
    let mut visited = 0usize;
    let roots = [
        std::env::var_os("ProgramData")
            .map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs")),
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs")),
    ];
    for root in roots.into_iter().flatten() {
        scan_shortcut_dir(&root, 0, &mut visited, &mut map);
    }
    map
}

fn scan_shortcut_dir(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    map: &mut HashMap<String, GUID>,
) {
    if depth > MAX_START_MENU_DEPTH || *visited >= MAX_START_MENU_SHORTCUTS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *visited >= MAX_START_MENU_SHORTCUTS {
            break;
        }
        let path = entry.path();
        if path.is_dir() {
            scan_shortcut_dir(&path, depth + 1, visited, map);
        } else if path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        {
            *visited += 1;
            if let Some((aumid, clsid)) = read_shortcut_toast_activator(&path) {
                map.entry(aumid.to_ascii_lowercase()).or_insert(clsid);
            }
        }
    }
}

fn read_shortcut_toast_activator(path: &Path) -> Option<(String, GUID)> {
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: reads standard Shell properties from an existing `.lnk` file on an initialized COM thread.
    let store: IPropertyStore =
        unsafe { SHGetPropertyStoreFromParsingName(PCWSTR(path_w.as_ptr()), None, GPS_DEFAULT) }
            .ok()?;
    // SAFETY: `store` is a valid IPropertyStore; each PROPVARIANT is cleared via Drop/PropVariantClear.
    let aumid = unsafe {
        let mut pv = store.GetValue(&PKEY_AUMID).ok()?;
        let text = (!pv.is_empty()).then(|| pv.to_string());
        let _ = PropVariantClear(&mut pv);
        text
    }?;
    let aumid = aumid.trim().to_owned();
    if aumid.is_empty() {
        return None;
    }
    // SAFETY: reads VT_CLSID (72) or string GUID from PKEY_AppUserModel_ToastActivatorCLSID.
    let clsid = unsafe {
        let mut pv = store.GetValue(&PKEY_TOAST_ACTIVATOR_CLSID).ok()?;
        let parsed = if pv.is_empty() {
            None
        } else {
            parse_guid_string(&pv.to_string())
        };
        let _ = PropVariantClear(&mut pv);
        parsed
    }?;
    Some((aumid, clsid))
}

/// Invoke the target application's native Toast activation handler on the
/// dedicated notification worker thread so browsers/Electron/modern Win32 apps
/// navigate straight to the target tab, message, or item, and Windows system
/// toasts (such as Windows Update) open their target Settings page.
pub(super) fn invoke_toast_activation(
    aumid: &str,
    launch: Option<&ToastLaunchInfo>,
    resolver: &mut ToastActivatorResolver,
) -> ToastActivationResult {
    // SAFETY: grants foreground activation permission to the target app's COM activator.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    if let Some(info) = launch
        && info.activation_type == ToastActivationType::Protocol
    {
        if let Some(uri) = info.launch_args.as_deref()
            && is_safe_protocol_uri(uri)
        {
            let ok = launch_protocol_uri(aumid, uri, "explicit");
            return ToastActivationResult {
                invoked: ok,
                target_aumid: ok.then(|| protocol_target_aumid(uri)).flatten(),
            };
        }
        return ToastActivationResult::default();
    }

    let is_background =
        launch.is_some_and(|info| info.activation_type == ToastActivationType::Background);
    let args_str = launch
        .and_then(|info| info.launch_args.as_deref())
        .unwrap_or("");

    if !is_background && let Some(clsid) = resolver.resolve(aumid) {
        let resp = dispatch_activation_in_medium(&WorkerActivationRequest::CustomActivator {
            aumid: aumid.to_owned(),
            clsid: format_guid_string(&clsid),
            args: args_str.to_owned(),
        });
        if !resp.ok
            && let Some(detail) = resp.detail.as_deref()
        {
            crate::diagnostic!(
                "Notification CustomActivator failed: aumid={aumid} clsid={clsid:?} hr=0x{:08x} detail={detail}",
                resp.hr
            );
            return ToastActivationResult::default();
        }
        crate::diagnostic!(
            "Notification CustomActivator invoked: aumid={aumid} clsid={clsid:?} has_args={} hr=0x{:08x}",
            !args_str.is_empty(),
            resp.hr
        );
        if !resp.ok && HRESULT(resp.hr as i32) == E_FAIL {
            return ToastActivationResult::default();
        }
        return ToastActivationResult {
            invoked: resp.ok,
            target_aumid: None,
        };
    }

    // For unpackaged / system handlers without a `CustomActivator`, support
    // implicit protocol URIs in `<toast launch="...">` (e.g. `https://...` or
    // `ms-settings:...`) and canonical Windows system-toast destinations
    // (such as `Windows.SystemToast.WindowsUpdate.MoNotification*`).
    if !crate::app_identity::is_packaged_aumid(aumid) {
        if !is_background && !args_str.is_empty() && is_implicit_launch_uri(args_str) {
            let ok = launch_protocol_uri(aumid, args_str, "implicit-launch");
            return ToastActivationResult {
                invoked: ok,
                target_aumid: ok.then(|| protocol_target_aumid(args_str)).flatten(),
            };
        }

        if let Some(uri) =
            resolve_system_toast_uri(aumid, (!args_str.is_empty()).then_some(args_str))
        {
            let ok = launch_protocol_uri(aumid, uri, "system-toast");
            return ToastActivationResult {
                invoked: ok,
                target_aumid: ok.then(|| protocol_target_aumid(uri)).flatten(),
            };
        }
    }

    ToastActivationResult::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chrome_and_protocol_toast_xml_launch_attributes() {
        let chrome_xml = r#"<toast launch="0|1|Default|Chrome|0|http://localhost:5173/|n#http://localhost:5173#id&amp;x=1" displayTimestamp="2026-12-26T07:42:23Z"><visual><binding template="ToastGeneric"><text>Hello</text></binding></visual></toast>"#;
        let parsed = parse_toast_xml_launch(chrome_xml).unwrap();
        assert_eq!(parsed.activation_type, ToastActivationType::Foreground);
        assert_eq!(
            parsed.launch_args.as_deref(),
            Some("0|1|Default|Chrome|0|http://localhost:5173/|n#http://localhost:5173#id&x=1")
        );

        let outlook_xml = r#"<toast activationType="protocol" launch="ms-outlook:toastActivated?notificationType=NewEmail&amp;buttonId=Click"><visual/></toast>"#;
        let parsed = parse_toast_xml_launch(outlook_xml).unwrap();
        assert_eq!(parsed.activation_type, ToastActivationType::Protocol);
        assert_eq!(
            parsed.launch_args.as_deref(),
            Some("ms-outlook:toastActivated?notificationType=NewEmail&buttonId=Click")
        );

        let plain_xml = r#"<toast duration="short"><visual/></toast>"#;
        let parsed = parse_toast_xml_launch(plain_xml).unwrap();
        assert_eq!(parsed.activation_type, ToastActivationType::Foreground);
        assert_eq!(parsed.launch_args, None);
    }

    #[test]
    fn validates_safe_protocol_uris_and_guid_parsing() {
        assert!(is_safe_protocol_uri("ms-outlook:toastActivated?itemId=abc"));
        assert!(is_safe_protocol_uri("https://example.com/path?a=1&b=2"));
        assert!(!is_safe_protocol_uri("file:///C:/Windows/System32/cmd.exe"));
        assert!(!is_safe_protocol_uri("powershell:calc"));
        assert!(!is_safe_protocol_uri("javascript:alert(1)"));
        assert!(!is_safe_protocol_uri("not-a-uri"));

        let g = parse_guid_string("{a2c6cb58-c076-425c-acb7-6d19d64428cd}").unwrap();
        assert_eq!(g, GUID::from_u128(0xa2c6cb58_c076_425c_acb7_6d19d64428cd));
        assert_eq!(parse_guid_string(&format_guid_string(&g)), Some(g));
        assert!(parse_guid_string("invalid-guid").is_none());

        let req = WorkerActivationRequest::CustomActivator {
            aumid: "Intel.Dsa.Tray".into(),
            clsid: format_guid_string(&g),
            args: "update".into(),
        };
        let encoded = serde_json::to_vec(&req).unwrap();
        let decoded: WorkerActivationRequest = serde_json::from_slice(&encoded).unwrap();
        assert!(matches!(
            decoded,
            WorkerActivationRequest::CustomActivator { ref aumid, .. } if aumid == "Intel.Dsa.Tray"
        ));
    }

    #[test]
    fn resolves_windows_system_toast_and_implicit_protocol_uris() {
        assert_eq!(
            resolve_system_toast_uri("Windows.SystemToast.WindowsUpdate.MoNotification2", None),
            Some("ms-settings:windowsupdate")
        );
        assert_eq!(
            resolve_system_toast_uri(
                "Windows.SystemToast.WindowsUpdate.MoNotification2",
                Some("ButtonActionId::LaunchSettingsToScheduleReboot")
            ),
            Some("ms-settings:windowsupdate-restartoptions")
        );
        assert_eq!(
            resolve_system_toast_uri(
                "Windows.SystemToast.WindowsUpdate.MoNotification",
                Some("ButtonActionId::ConfirmSuggestedActiveHours")
            ),
            Some("ms-settings:windowsupdate-activehours")
        );
        assert_eq!(
            resolve_system_toast_uri("Windows.SystemToast.WindowsUpdate.MoNotificationApps", None),
            Some("ms-settings:appsfeatures")
        );
        assert_eq!(
            resolve_system_toast_uri("Windows.SystemToast.StartupApp", None),
            Some("ms-settings:startupapps")
        );
        assert_eq!(
            resolve_system_toast_uri("Windows.Defender", None),
            Some("windowsdefender://")
        );
        assert_eq!(resolve_system_toast_uri("Chrome", None), None);

        assert!(is_implicit_launch_uri("https://example.com/update"));
        assert!(is_implicit_launch_uri("ms-settings:windowsupdate"));
        assert!(is_implicit_launch_uri("windowsdefender://"));
        assert!(!is_implicit_launch_uri("ButtonActionId::Settings"));
        assert!(!is_implicit_launch_uri("2|0|sc:foo"));
        assert!(!is_implicit_launch_uri("page:home"));
        assert!(!is_implicit_launch_uri("file:///C:/Windows/cmd.exe"));

        assert_eq!(
            protocol_target_aumid("ms-settings:windowsupdate"),
            Some(
                "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
            )
        );
        assert_eq!(
            protocol_target_aumid("windowsdefender://"),
            Some("Microsoft.SecHealthUI_8wekyb3d8bbwe!SecHealthUI")
        );
        assert_eq!(protocol_target_aumid("https://example.com"), None);

        assert!(is_non_activatable_system_toast_aumid(
            "Windows.SystemToast.WindowsUpdate.MoNotification2"
        ));
        assert!(is_non_activatable_system_toast_aumid("Windows.Defender"));
        assert!(!is_non_activatable_system_toast_aumid(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
        ));
        assert!(!is_non_activatable_system_toast_aumid("Chrome"));
    }

    #[test]
    fn reads_wpn_toast_primary_id_and_launch_payload_from_sqlite() {
        type SqliteExecFn = unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *const c_void,
            *mut c_void,
            *mut *mut c_char,
        ) -> c_int;

        let api = winsqlite3().expect("winsqlite3.dll available on Windows");
        // SAFETY: resolves standard sqlite3_exec from loaded winsqlite3.dll.
        let exec: SqliteExecFn = unsafe {
            std::mem::transmute(
                GetProcAddress(api._module, s!("sqlite3_exec")).expect("sqlite3_exec"),
            )
        };

        let db_path = std::env::temp_dir().join(format!(
            "anyremote_wpn_test_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path_c = CString::new(db_path.to_str().unwrap()).unwrap();
        let mut db: *mut c_void = std::ptr::null_mut();
        // SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE = 2 | 4 = 6.
        // SAFETY: creates a temporary SQLite database file owned by this test.
        let rc = unsafe { (api.open_v2)(path_c.as_ptr(), &mut db, 6, std::ptr::null()) };
        assert_eq!(rc, 0);
        let setup_sql = c"
            CREATE TABLE NotificationHandler (RecordId INTEGER PRIMARY KEY, PrimaryId TEXT);
            CREATE TABLE Notification (Id INTEGER PRIMARY KEY, HandlerId INTEGER, Payload BLOB);
            INSERT INTO NotificationHandler (RecordId, PrimaryId) VALUES (10, 'dev.example.mail-app');
            INSERT INTO Notification (Id, HandlerId, Payload) VALUES (
                101, 10, CAST('<toast launch=\"open=inbox\"><visual/></toast>' AS BLOB)
            );
            INSERT INTO Notification (Id, HandlerId, Payload) VALUES (102, 10, NULL);
        ";
        // SAFETY: executes static DDL/DML against temporary test database.
        let exec_rc = unsafe {
            exec(
                db,
                setup_sql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        // SAFETY: closes the setup connection before read-only lookup.
        unsafe {
            let _ = (api.close)(db);
        }
        assert_eq!(exec_rc, 0);

        let rec_full = read_wpn_toast_record_from_path(&db_path, 101).expect("record 101");
        assert_eq!(rec_full.primary_id.as_deref(), Some("dev.example.mail-app"));
        assert_eq!(
            rec_full
                .launch
                .as_ref()
                .and_then(|l| l.launch_args.as_deref()),
            Some("open=inbox")
        );

        let rec_primary_only = read_wpn_toast_record_from_path(&db_path, 102).expect("record 102");
        assert_eq!(
            rec_primary_only.primary_id.as_deref(),
            Some("dev.example.mail-app")
        );
        assert_eq!(rec_primary_only.launch, None);
        assert_eq!(read_wpn_toast_record_from_path(&db_path, 999), None);

        let _ = std::fs::remove_file(&db_path);
    }
}
