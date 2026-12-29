//! Universal Windows 10/11 Toast notification payload lookup and
//! `INotificationActivationCallback` / protocol invocation so clicking a
//! mirrored notification activates the exact target tab, chat, or item inside
//! Chromium browsers, Electron apps, Outlook, Telegram, and other Win32 apps.
//!
//! Privacy invariant: raw Toast `launch` payloads may contain webpage URLs or
//! message identifiers and must never be written to diagnostic logs.

use std::{
    collections::HashMap,
    ffi::{CString, OsStr, c_char, c_int, c_void},
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HMODULE, MAX_PATH, PROPERTYKEY},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
                COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoUninitialize,
                IDispatch, IServiceProvider, StructuredStorage::PropVariantClear,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey,
                RegOpenKeyExW, RegQueryValueExW,
            },
            Variant::{VARIANT, VT_BSTR, VT_I4, VariantClear},
        },
        UI::{
            Shell::{
                IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows,
                PropertiesSystem::{
                    GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName,
                },
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SID_STopLevelBrowser,
                SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellExecuteExW, ShellWindows,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL},
        },
    },
    core::{BSTR, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, s, w},
};

const MAX_LAUNCH_ARG_BYTES: usize = 4_096;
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

/// Read the original `<toast launch="..." activationType="...">` attributes for
/// a live WPN notification from `%LocalAppData%\Microsoft\Windows\Notifications\wpndatabase.db`
/// in read-only WAL-aware mode so newly posted notifications are seen immediately.
pub(super) fn read_wpn_toast_payload(notification_id: u32) -> Option<ToastLaunchInfo> {
    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_OPEN_READONLY: c_int = 1;

    let api = winsqlite3()?;
    let db_path = wpn_database_path()?;
    let path_c = CString::new(db_path.to_str()?).ok()?;
    let mut db: *mut c_void = std::ptr::null_mut();

    // SAFETY: read-only SQLite open against the current user's WPN database.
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

    let sql = c"SELECT Payload FROM Notification WHERE Id = ?1";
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

    // SAFETY: binds parameter 1 and steps the prepared query.
    let xml = unsafe {
        if (api.bind_int64)(stmt, 1, i64::from(notification_id)) != SQLITE_OK {
            return None;
        }
        if (api.step)(stmt) != SQLITE_ROW {
            return None;
        }
        let len = (api.column_bytes)(stmt, 0);
        let ptr = (api.column_blob)(stmt, 0);
        if ptr.is_null() || len <= 0 || len > 65_536 {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize);
        std::str::from_utf8(slice).ok()?.to_owned()
    };

    parse_toast_xml_launch(&xml)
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

struct OwnedVariant(VARIANT);

impl OwnedVariant {
    fn empty() -> Self {
        Self(VARIANT::default())
    }

    fn bstr(value: &str) -> Self {
        let mut var = VARIANT::default();
        // SAFETY: initializes a valid VT_BSTR variant whose BSTR is freed by VariantClear on Drop.
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_BSTR;
            inner.Anonymous.bstrVal = std::mem::ManuallyDrop::new(BSTR::from(value));
        }
        Self(var)
    }

    fn i32(value: i32) -> Self {
        let mut var = VARIANT::default();
        // SAFETY: initializes a valid VT_I4 variant.
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = value;
        }
        Self(var)
    }
}

impl Drop for OwnedVariant {
    fn drop(&mut self) {
        // SAFETY: clears any COM-owned payload (such as VT_BSTR) in this variant.
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

/// Delegates protocol URI execution to the interactive desktop shell
/// (`explorer.exe`) via `IShellDispatch2::ShellExecute` so target apps (such as
/// New Outlook `olk.exe` via `ms-outlook:` or a cold-started browser) always
/// spawn with standard Medium integrity instead of inheriting the host's
/// `TokenUIAccess` primary token (`0x3010`).
fn shell_execute_via_explorer(uri: &str) -> windows::core::Result<()> {
    // SAFETY: called on a dedicated STA thread initialized by `launch_protocol_uri`.
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let empty = OwnedVariant::empty();
        let mut hwnd = 0i32;
        let desktop: IDispatch = windows.FindWindowSW(
            &empty.0,
            &empty.0,
            SWC_DESKTOP,
            &mut hwnd,
            SWFO_NEEDDISPATCH,
        )?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let view: IShellView = browser.QueryActiveShellView()?;
        let folder_view: IShellFolderViewDual = view.GetItemObject(SVGIO_BACKGROUND)?;
        let shell_dispatch: IShellDispatch2 = folder_view.Application()?.cast()?;
        let file = BSTR::from(uri);
        let verb = OwnedVariant::bstr("open");
        let show = OwnedVariant::i32(SW_SHOWNORMAL.0);
        shell_dispatch.ShellExecute(&file, &empty.0, &empty.0, &verb.0, &show.0)
    }
}

fn launch_protocol_uri(aumid: &str, uri: &str, source: &str) -> bool {
    let uri_owned = uri.trim().to_owned();
    let aumid_owned = aumid.to_owned();
    let source_owned = source.to_owned();

    // `ShellExecuteExW` delegates to Shell/UWP protocol handlers (such as
    // `ms-settings:`), which require an STA thread and standard Medium
    // integrity without `TokenUIAccess`. When running with `TokenUIAccess`,
    // prefer Explorer's `IShellDispatch2::ShellExecute` so Win32 protocol
    // handlers (like `ms-outlook:` -> `olk.exe`) do not inherit our process's
    // UIAccess primary token via `CreateProcess`.
    let handle = std::thread::Builder::new()
        .name("anyremote-toast-uri".into())
        .spawn(move || {
            // SAFETY: private STA initialization for ShellExecute on this short-lived thread.
            let com_ok = unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            }
            .is_ok();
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

            if com_ok && crate::applications::is_non_elevated_uiaccess() {
                match shell_execute_via_explorer(&uri_owned) {
                    Ok(()) => {
                        crate::diagnostic!(
                            "Notification protocol activation (explorer/{source_owned}): aumid={aumid_owned} ok=true"
                        );
                        return true;
                    }
                    Err(err) => {
                        crate::diagnostic!(
                            "Notification explorer ShellExecute fallback ({source_owned}): aumid={aumid_owned} err={err}"
                        );
                    }
                }
            }

            let _medium = match crate::applications::MediumUserImpersonation::enter() {
                Ok(guard) => Some(guard),
                Err(err) => {
                    crate::diagnostic!(
                        "Notification protocol medium impersonation skipped: aumid={aumid_owned} err={err:#}"
                    );
                    None
                }
            };

            let uri_w: Vec<u16> = OsStr::new(&uri_owned)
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
            let result = unsafe { ShellExecuteExW(&mut info) };
            let ok = result.is_ok();
            let code = result.as_ref().err().map_or(0, |e| e.code().0 as u32);
            crate::diagnostic!(
                "Notification protocol activation ({source_owned}): aumid={aumid_owned} ok={ok} hr=0x{code:08x}"
            );
            ok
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
        if let Some(raw) = read_reg_sz(root, &subkey, "CustomActivator")
            && let Some(guid) = parse_guid_string(&raw)
        {
            return Some(guid);
        }
    }
    None
}

fn read_reg_sz(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let value_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut hkey = HKEY::default();
    // SAFETY: opens read-only registry subkey under predefined HKEY root.
    if unsafe { RegOpenKeyExW(root, PCWSTR(subkey_w.as_ptr()), None, KEY_READ, &mut hkey) }.0 != 0 {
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
        let aumid_w: Vec<u16> = OsStr::new(aumid).encode_wide().chain(Some(0)).collect();
        let args_w: Vec<u16> = OsStr::new(args_str).encode_wide().chain(Some(0)).collect();
        let _medium = crate::applications::MediumUserImpersonation::enter().ok();

        // SAFETY: activates the app's registered `INotificationActivationCallback` COM server
        // on this MTA worker thread with NUL-terminated UTF-16 AUMID and launch arguments.
        let hr = unsafe {
            match CoCreateInstance::<_, INotificationActivationCallback>(
                &clsid,
                None,
                CLSCTX_LOCAL_SERVER | CLSCTX_INPROC_SERVER,
            ) {
                Ok(callback) => callback.activate(
                    PCWSTR(aumid_w.as_ptr()),
                    PCWSTR(args_w.as_ptr()),
                    std::ptr::null(),
                    0,
                ),
                Err(err) => {
                    crate::diagnostic!(
                        "Notification CustomActivator CoCreateInstance failed: aumid={aumid} clsid={clsid:?} err={err}"
                    );
                    return ToastActivationResult::default();
                }
            }
        };

        let ok = hr.is_ok();
        crate::diagnostic!(
            "Notification CustomActivator invoked: aumid={aumid} clsid={clsid:?} has_args={} hr=0x{:08x}",
            !args_str.is_empty(),
            hr.0 as u32
        );
        if !ok && hr == E_FAIL {
            return ToastActivationResult::default();
        }
        return ToastActivationResult {
            invoked: ok,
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
        assert!(parse_guid_string("invalid-guid").is_none());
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
}
