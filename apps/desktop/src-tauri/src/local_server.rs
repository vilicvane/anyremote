//! Local AnyRemote Server management from the unified desktop application.
//!
//! Supports zero-elevation user-session `DirectDesktop` hosting out of the box,
//! as well as seamless delegation to the `AnyRemoteServer` Windows System Service
//! for boot persistence and `ExclusiveVirtual` (IDD twin-screen) session hosting.

use crate::{host::authorize, profiles::save_pairing_bundle_file};
use anyremote_session::{Identity, ServerTrust, format_pairing_uri, pairing::unix_now_ms};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tempfile::NamedTempFile;
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE, HLOCAL, LocalFree,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::ConvertSidToStringSidW,
            Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
                CryptProtectData,
            },
            GetTokenInformation, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        },
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
                REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
                RegSetValueExW,
            },
            RemoteDesktop::{
                WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOW, WTSQuerySessionInformationW,
                WTSSessionInfo,
            },
            Services::{
                CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
                SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
                SERVICE_STATUS,
            },
            Threading::{
                CREATE_NO_WINDOW, CreateEventW, GetCurrentProcess, GetExitCodeProcess, INFINITE,
                OpenProcessToken, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
                WaitForSingleObject,
            },
        },
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::{PCWSTR, PWSTR},
};

const SERVICE_ROOT: &str = r"C:\ProgramData\AnyRemote\Server";
const SERVICE_NAME: &str = "AnyRemoteServer";
const SERVER_CONFIG_FILE: &str = "server-config.json";
const HOST_STATUS_FILE: &str = "host-status.json";
const SERVICE_STATUS_FILE: &str = "service-status.json";
const SERVICE_COMMAND_FILE: &str = "service-command.json";
const STOP_HOST_SIGNAL: &str = "stop-host.signal";
const DISCONNECT_CLIENTS_SIGNAL: &str = "disconnect-clients.signal";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServerMode {
    #[default]
    DirectDesktop,
    ExclusiveVirtual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub enabled: bool,
    #[serde(default)]
    pub mode: ServerMode,
    pub server_name: String,
    pub listen_address: String,
    pub allow_desktop: bool,
    pub allow_app_search: bool,
    pub allow_launch_by_path: bool,
    pub allow_app_audio: bool,
    pub allow_clipboard_exchange: bool,
    #[serde(default = "default_true")]
    pub allow_passkey: bool,
    #[serde(default)]
    pub auto_rearm_exclusive: bool,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default)]
    pub owner_sid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pwsh_path: Option<PathBuf>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let server_name = std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows 主机".to_owned());
        let session_account = current_session_account();
        let exclusive_user = session_account
            .as_ref()
            .map(|(user, _)| user.clone())
            .or_else(|| {
                std::env::var("USERNAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let exclusive_domain = session_account
            .as_ref()
            .map(|(_, domain)| domain.clone())
            .or_else(|| {
                std::env::var("USERDOMAIN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        Self {
            enabled: false,
            mode: ServerMode::DirectDesktop,
            server_name,
            listen_address: "0.0.0.0:47990".to_owned(),
            allow_desktop: true,
            allow_app_search: true,
            allow_launch_by_path: false,
            allow_app_audio: true,
            allow_clipboard_exchange: true,
            allow_passkey: true,
            auto_rearm_exclusive: false,
            exclusive_user,
            exclusive_domain,
            owner_sid: current_user_sid().ok(),
            pwsh_path: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfigDraft {
    pub enabled: bool,
    pub mode: ServerMode,
    pub server_name: String,
    pub listen_address: String,
    pub allow_desktop: bool,
    pub allow_app_search: bool,
    pub allow_launch_by_path: bool,
    pub allow_app_audio: bool,
    pub allow_clipboard_exchange: bool,
    #[serde(default = "default_true")]
    pub allow_passkey: bool,
    pub auto_rearm_exclusive: bool,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default)]
    pub auto_start_user_login: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveClientRecord {
    peer_id: String,
    paired_client: bool,
    remote_address: String,
    connected_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostStatusRecord {
    pid: u32,
    listen: String,
    started_at_ms: u64,
    updated_at_ms: u64,
    active_clients: Vec<ActiveClientRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ServicePhase {
    Stopped,
    DirectStarting,
    DirectRunning,
    ExclusiveStarting,
    ExclusiveReady,
    PausedLocalTakeover,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceStatusRecord {
    service_pid: u32,
    service_running: bool,
    phase: ServicePhase,
    active_mode: Option<ServerMode>,
    updated_at_ms: u64,
    run_id: Option<String>,
    last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivePairingView {
    pub code: String,
    pub uri: String,
    pub addresses: Vec<String>,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizedClientView {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: Option<u64>,
    pub online: bool,
    pub remote_address: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExclusiveReadiness {
    pub service_installed: bool,
    pub service_running: bool,
    pub idd_installed: bool,
    pub session_host_present: bool,
    pub provider_present: bool,
    pub credential_configured: bool,
    pub rds_allowed: bool,
    pub pwsh_available: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalServerSnapshot {
    pub config: ServerConfig,
    pub status: &'static str,
    pub status_detail: String,
    pub auto_start_user_login: bool,
    pub server_fingerprint: String,
    pub candidate_addresses: Vec<String>,
    pub active_client_count: usize,
    pub active_pairing: Option<ActivePairingView>,
    pub authorized_clients: Vec<AuthorizedClientView>,
    pub exclusive_readiness: ExclusiveReadiness,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupServiceDraft {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
    #[serde(default = "default_true")]
    pub enable_rds: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyCredentialDraft {
    pub password: String,
    #[serde(default)]
    pub exclusive_user: Option<String>,
    #[serde(default)]
    pub exclusive_domain: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedCredentialView {
    pub user: String,
    pub domain: String,
}

fn default_true() -> bool {
    true
}

/// Brief settle window after a healthy DirectDesktop host exits cleanly
/// (e.g., to establish a new authority/display epoch after RDP or unlock),
/// letting the previous process finish releasing its UDP listen socket.
const DIRECT_CLEAN_RESTART_DELAY: Duration = Duration::from_millis(200);
/// Minimum healthy uptime required before an exit is treated as a clean session
/// handover rather than a rapid startup failure.
const DIRECT_HEALTHY_UPTIME: Duration = Duration::from_secs(2);
/// Bounded recovery backoff when a DirectDesktop child exits rapidly or with an
/// error (for example, when launched while the Windows session is locked).
const DIRECT_ERROR_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];

struct DirectChildState {
    child: Child,
    config: ServerConfig,
    launched_at: Instant,
}

fn direct_restart_delay(
    status: ExitStatus,
    ran_for: Duration,
    rapid_restarts: &mut u32,
) -> Duration {
    if status.success() && ran_for >= DIRECT_HEALTHY_UPTIME {
        *rapid_restarts = 0;
        DIRECT_CLEAN_RESTART_DELAY
    } else {
        let idx = (*rapid_restarts as usize).min(DIRECT_ERROR_BACKOFF_MS.len() - 1);
        *rapid_restarts = rapid_restarts.saturating_add(1);
        Duration::from_millis(DIRECT_ERROR_BACKOFF_MS[idx])
    }
}

struct CachedPairing {
    code: String,
    expires_at_ms: u64,
}

struct StateWatcher {
    stop_event: isize,
    wake_event: isize,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StateWatcher {
    fn drop(&mut self) {
        if self.stop_event != 0 {
            // SAFETY: signal and close owned manual-reset stop event after joining watcher thread.
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut core::ffi::c_void));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.stop_event != 0 {
            // SAFETY: close owned stop event handle once thread has exited.
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event as *mut core::ffi::c_void));
            }
            self.stop_event = 0;
        }
        if self.wake_event != 0 {
            // SAFETY: close owned wake event handle once thread has exited.
            unsafe {
                let _ = CloseHandle(HANDLE(self.wake_event as *mut core::ffi::c_void));
            }
            self.wake_event = 0;
        }
    }
}

pub(crate) struct LocalServer {
    user_root: PathBuf,
    direct_child: Mutex<Option<DirectChildState>>,
    cached_pairing: Mutex<Option<CachedPairing>>,
    watcher: Mutex<Option<StateWatcher>>,
    op_lock: Mutex<()>,
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    let mut out: Vec<u16> = text.as_ref().encode_wide().collect();
    out.push(0);
    out
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path.parent().ok_or("无效的配置文件路径。")?;
    fs::create_dir_all(parent).map_err(|e| format!("无法创建配置目录：{e}"))?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| format!("无法写入临时文件：{e}"))?;
    serde_json::to_writer_pretty(temp.as_file_mut(), value)
        .map_err(|e| format!("序列化配置失败：{e}"))?;
    temp.write_all(b"\n")
        .map_err(|e| format!("写入配置失败：{e}"))?;
    temp.as_file()
        .sync_all()
        .map_err(|e| format!("同步配置失败：{e}"))?;
    temp.persist(path)
        .map_err(|e| format!("保存配置失败：{e}"))?;
    Ok(())
}

fn token_user_sid(token: HANDLE) -> Result<String, String> {
    let mut buf = [0usize; 64];
    let mut returned = 0u32;
    // SAFETY: query TokenUser into aligned local buffer large enough for maximum SID.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut returned,
        )
    }
    .map_err(|e| format!("无法读取用户 SID：{e}"))?;
    let mut str_ptr = PWSTR::null();
    // SAFETY: convert valid SID from TokenUser output into LocalAlloc UTF-16 string.
    unsafe {
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        ConvertSidToStringSidW(user.User.Sid, &mut str_ptr)
    }
    .map_err(|e| format!("无法转换用户 SID：{e}"))?;
    // SAFETY: read terminated UTF-16 SID string and free LocalAlloc buffer once.
    let sid = unsafe {
        let text = str_ptr.to_string().map_err(|e| e.to_string());
        let _ = LocalFree(Some(HLOCAL(str_ptr.0.cast())));
        text?
    };
    Ok(sid)
}

fn current_user_sid() -> Result<String, String> {
    let mut token = HANDLE::default();
    // SAFETY: open current process token with read-only TOKEN_QUERY access.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("无法读取当前用户令牌：{e}"))?;
    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            // SAFETY: close owned token handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = TokenGuard(token);
    token_user_sid(token)
}

/// Returns the `(UserName, Domain)` recorded on the current Windows WTS session
/// — the exact pair validated by `windows-session-provider` during ExclusiveVirtual logon.
fn current_session_account() -> Option<(String, String)> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: Windows allocates the output WTSINFOW buffer; freed below via WTSFreeMemory.
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfo,
            &mut buffer,
            &mut bytes,
        )
        .ok()?;
    }
    struct WtsAlloc(PWSTR);
    impl Drop for WtsAlloc {
        fn drop(&mut self) {
            // SAFETY: pointer was returned by WTSQuerySessionInformationW.
            unsafe {
                WTSFreeMemory(self.0.0.cast());
            }
        }
    }
    let buffer = WtsAlloc(buffer);
    if buffer.0.is_null() || (bytes as usize) < size_of::<WTSINFOW>() {
        return None;
    }
    // SAFETY: WTSQuerySessionInformationW returned at least one full WTSINFOW struct.
    let info = unsafe { &*buffer.0.0.cast::<WTSINFOW>() };
    let decode = |slice: &[u16]| {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len]).trim().to_owned()
    };
    let user = decode(&info.UserName);
    let domain = decode(&info.Domain);
    if user.is_empty() || domain.is_empty() {
        return None;
    }
    Some((user, domain))
}

fn resolve_and_check_session_account(
    user: Option<&str>,
    domain: Option<&str>,
    session_account: Option<&(String, String)>,
) -> Result<(String, String), String> {
    let resolved_user = user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| session_account.map(|(u, _)| u.clone()))
        .ok_or_else(|| "请填写当前 Windows 会话的用户名。".to_owned())?;
    let resolved_domain = domain
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .or_else(|| session_account.map(|(_, d)| d.clone()))
        .ok_or_else(|| "请填写当前 Windows 会话的域或主机名。".to_owned())?;

    for (label, value) in [("Windows 账户", &resolved_user), ("域 / 主机", &resolved_domain)] {
        if value.contains('\0') || value.encode_utf16().count() >= 256 {
            return Err(format!("{label}格式无效或长度超限。"));
        }
    }

    if let Some((session_user, session_domain)) = session_account
        && (!resolved_user.eq_ignore_ascii_case(session_user)
            || !resolved_domain.eq_ignore_ascii_case(session_domain))
    {
        return Err(format!(
            "独占会话只能绑定当前登录账户（{session_domain}\\{session_user}），当前填写的是 {resolved_domain}\\{resolved_user}。"
        ));
    }

    Ok((resolved_user, resolved_domain))
}

fn format_logon_error(code: u32, raw_message: &str) -> String {
    match code {
        1326 => "Windows 用户名或密码不正确（注意：Windows Hello PIN 不能用于独占会话登录，请使用该账户的 Windows / Microsoft 账户密码）。".to_owned(),
        1327 => "该账户受策略限制，无法进行网络登录验证（例如空密码账户需先设置非空 Windows 密码）。".to_owned(),
        1330 | 1907 => "该 Windows 账户密码已过期或要求下次登录修改密码。".to_owned(),
        1331 => "该 Windows 账户已被禁用。".to_owned(),
        1385 => "该账户未被授予网络登录权限（LOGON32_LOGON_NETWORK）。".to_owned(),
        1909 => "该 Windows 账户当前已被锁定，请稍后再试。".to_owned(),
        _ => format!("Windows 凭据验证失败（错误码 {code}）：{raw_message}"),
    }
}

struct ZeroizeWide(Vec<u16>);

impl Drop for ZeroizeWide {
    fn drop(&mut self) {
        for unit in &mut self.0 {
            // SAFETY: volatile zeroization of owned password UTF-16 buffer.
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}

/// Validates credentials with the exact same `LogonUserW(LOGON32_LOGON_NETWORK)` +
/// SID + session `(UserName, Domain)` checks that `windows-session-provider` enforces.
fn verify_exclusive_credential_blocking(
    user: Option<&str>,
    domain: Option<&str>,
    password: &str,
) -> Result<VerifiedCredentialView, String> {
    let mut pw_units: Vec<u16> = password.encode_utf16().collect();
    let pw_len = pw_units.len();
    let has_nul = pw_units.contains(&0);
    pw_units.push(0);
    let pw_buf = ZeroizeWide(pw_units);
    if pw_len == 0 || pw_len >= 255 || has_nul {
        return Err("Windows 登录密码不能为空且长度不能超过 254 个字符。".into());
    }

    let session_account = current_session_account();
    let (resolved_user, resolved_domain) =
        resolve_and_check_session_account(user, domain, session_account.as_ref())?;
    let expected_sid = current_user_sid()?;

    let user_w = wide(&resolved_user);
    let domain_w = wide(&resolved_domain);
    let mut token = HANDLE::default();
    // SAFETY: NUL-terminated UTF-16 credentials remain live during LogonUserW;
    // password buffer is volatile-zeroed on drop and token handle is closed via TokenGuard.
    let logon_res = unsafe {
        LogonUserW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(domain_w.as_ptr()),
            PCWSTR(pw_buf.0.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    if let Err(err) = logon_res {
        let code = (err.code().0 as u32) & 0xFFFF;
        return Err(format_logon_error(code, &err.message()));
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            // SAFETY: close token handle returned by LogonUserW.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _token_guard = TokenGuard(token);
    let logon_sid = token_user_sid(token)?;
    if !logon_sid.eq_ignore_ascii_case(&expected_sid) {
        return Err(format!(
            "该密码验证通过，但对应账户与当前登录会话用户不一致（{resolved_domain}\\{resolved_user}）。"
        ));
    }

    Ok(VerifiedCredentialView {
        user: resolved_user,
        domain: resolved_domain,
    })
}

fn query_windows_service() -> (bool, bool) {
    // SAFETY: read-only connection to local Service Control Manager.
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        return (false, false);
    };
    let name_w = wide(SERVICE_NAME);
    // SAFETY: open AnyRemoteServer service with read-only status permission.
    let result = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) } {
        Ok(svc) => {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: query live service status into local struct.
            let ok = unsafe { QueryServiceStatus(svc, &mut status) }.is_ok();
            // SAFETY: close owned service handle.
            let _ = unsafe { CloseServiceHandle(svc) };
            let running = ok
                && (status.dwCurrentState == SERVICE_RUNNING
                    || status.dwCurrentState == SERVICE_START_PENDING);
            (true, running)
        }
        Err(_) => (false, false),
    };
    // SAFETY: close owned SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
    result
}

fn query_rds_allowed() -> bool {
    let subkey = wide(r"SYSTEM\CurrentControlSet\Control\Terminal Server");
    let value = wide("fDenyTSConnections");
    let mut key = HKEY::default();
    // SAFETY: read-only query of HKLM Terminal Server policy value.
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut data = [0u8; 4];
        let mut len = 4u32;
        let ok = RegQueryValueExW(
            key,
            PCWSTR(value.as_ptr()),
            None,
            None,
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(key);
        ok && len == 4 && u32::from_le_bytes(data) == 0
    }
}

fn prepare_direct_log_dir(state_dir: &Path) -> Option<PathBuf> {
    static NEXT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let logs_root = state_dir.join("logs");
    fs::create_dir_all(&logs_root).ok()?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = NEXT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let run_dir = logs_root.join(format!("direct-{now_ms}-{}-{seq}", std::process::id()));
    fs::create_dir(&run_dir).ok()?;

    // Keep the most recent 10 direct-desktop log directories so disk stays bounded
    // while preserving recent crash/session logs across restarts.
    const KEEP_RECENT: usize = 10;
    if let Ok(entries) = fs::read_dir(&logs_root) {
        let mut dirs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                (path.is_dir() && name.starts_with("direct-")).then_some((name, path))
            })
            .collect();
        if dirs.len() > KEEP_RECENT {
            dirs.sort_by(|a, b| a.0.cmp(&b.0));
            let excess = dirs.len() - KEEP_RECENT;
            for (_, stale) in dirs.into_iter().take(excess) {
                let _ = fs::remove_dir_all(stale);
            }
        }
    }
    Some(run_dir)
}

fn resolve_registered_tip_dll() -> Option<PathBuf> {
    let key_path = wide(r"SOFTWARE\Classes\CLSID\{E09D810A-12EB-4381-9A61-11E23AC0F66D}\InprocServer32");
    let mut key = HKEY::default();
    // SAFETY: read-only HKLM COM InprocServer32 lookup for AnyRemote's registered TIP DLL.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key_path.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    }
    .is_err()
    {
        return None;
    }
    let mut kind = Default::default();
    let mut bytes = vec![0u8; 2048];
    let mut len = bytes.len() as u32;
    // SAFETY: query default REG_SZ value into bounded stack-allocated vector and close key.
    let status = unsafe {
        let res = RegQueryValueExW(
            key,
            PCWSTR::null(),
            None,
            Some(&mut kind),
            Some(bytes.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(key);
        res
    };
    if status.is_ok() && kind == REG_SZ && len >= 2 {
        let words = len as usize / 2;
        let mut u16s = Vec::with_capacity(words);
        for &chunk in bytes[..words * 2].as_chunks::<2>().0 {
            u16s.push(u16::from_le_bytes(chunk));
        }
        if let Some(end) = u16s.iter().position(|&c| c == 0) {
            u16s.truncate(end);
        }
        let text = String::from_utf16_lossy(&u16s);
        let cleaned = text.strip_prefix(r"\\?\").unwrap_or(&text).trim();
        let candidate = PathBuf::from(cleaned);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn query_idd_installed() -> bool {
    let subkey =
        wide(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}");
    let mut key = HKEY::default();
    // SAFETY: read-only open of display adapter class registry key.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    }
    .is_err()
    {
        return false;
    }
    let desc_name = wide("DriverDesc");
    let mut found = false;
    for index in 0..32 {
        let child = wide(format!("{index:04}"));
        let mut child_key = HKEY::default();
        // SAFETY: read-only open of numbered display adapter subkey.
        if unsafe {
            RegOpenKeyExW(
                key,
                PCWSTR(child.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut child_key,
            )
        }
        .is_ok()
        {
            let mut buf = [0u8; 256];
            let mut len = buf.len() as u32;
            // SAFETY: query DriverDesc UTF-16 bytes into bounded stack buffer.
            if unsafe {
                RegQueryValueExW(
                    child_key,
                    PCWSTR(desc_name.as_ptr()),
                    None,
                    None,
                    Some(buf.as_mut_ptr()),
                    Some(&mut len),
                )
            }
            .is_ok()
                && len >= 2
            {
                let units: Vec<u16> = buf[..(len as usize & !1)]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect();
                let text = String::from_utf16_lossy(&units).to_ascii_lowercase();
                if text.contains("anyremote remote display") {
                    found = true;
                }
            }
            // SAFETY: close child display registry key.
            let _ = unsafe { RegCloseKey(child_key) };
            if found {
                break;
            }
        }
    }
    // SAFETY: close display class registry key.
    let _ = unsafe { RegCloseKey(key) };
    if found {
        return true;
    }
    fs::read_dir(r"C:\Windows\System32\DriverStore\FileRepository")
        .ok()
        .is_some_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("anyremoteremotedisplay.inf_")
            })
        })
}

fn query_user_autostart() -> bool {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("AnyRemote");
    let mut key = HKEY::default();
    // SAFETY: read-only check of HKCU Run entry for AnyRemote.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut len = 0u32;
        let exists = RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, None, Some(&mut len))
            .is_ok()
            && len > 2;
        let _ = RegCloseKey(key);
        exists
    }
}

fn set_user_autostart(enabled: bool) -> Result<(), String> {
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("AnyRemote");
    let mut key = HKEY::default();
    // SAFETY: open current user's Run registry key with KEY_SET_VALUE access.
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        )
        .ok()
        .map_err(|e| format!("无法打开自启动注册表项：{e}"))?;
    }
    let res = if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = format!("\"{}\" --background", exe.display());
        let cmd_w = wide(cmd);
        let bytes: &[u8] =
            // SAFETY: cmd_w is an initialized Vec<u16> slice reinterpreted as bytes for REG_SZ.
            unsafe { std::slice::from_raw_parts(cmd_w.as_ptr().cast(), cmd_w.len() * 2) };
        // SAFETY: write UTF-16 NUL-terminated command string to HKCU Run\AnyRemote.
        unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)).ok() }
            .map_err(|e| format!("无法设置开机自启：{e}"))
    } else {
        // SAFETY: remove HKCU Run\AnyRemote if present.
        let _ = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
        Ok(())
    };
    // SAFETY: close HKCU Run registry handle.
    unsafe {
        let _ = RegCloseKey(key);
    }
    res
}

fn find_host_binary_and_repo() -> (Option<PathBuf>, Option<PathBuf>) {
    if let Ok(explicit) = std::env::var("ANYREMOTE_HOST_EXECUTABLE") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return (Some(path), None);
        }
    }
    let mut repo_root = None;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("anyremote-windows-host.exe");
            if sibling.is_file() {
                for ancestor in dir.ancestors().take(6) {
                    if ancestor
                        .join("scripts")
                        .join("Start-WindowsSession.ps1")
                        .is_file()
                    {
                        repo_root = Some(ancestor.to_path_buf());
                        break;
                    }
                }
                return (Some(sibling), repo_root);
            }
        }
        for ancestor in exe.ancestors().take(7) {
            if ancestor
                .join("scripts")
                .join("Start-WindowsSession.ps1")
                .is_file()
            {
                repo_root = Some(ancestor.to_path_buf());
            }
            for profile in ["release", "debug"] {
                let candidate = ancestor
                    .join("target")
                    .join(profile)
                    .join("anyremote-windows-host.exe");
                if candidate.is_file() {
                    return (Some(candidate), repo_root);
                }
            }
        }
    }
    let staged = Path::new(SERVICE_ROOT)
        .join("protected")
        .join("bin")
        .join("anyremote-windows-host.exe");
    if staged.is_file() {
        return (Some(staged), repo_root);
    }
    (None, repo_root)
}

fn candidate_endpoints(listen: &str) -> Vec<String> {
    let port = listen
        .parse::<SocketAddr>()
        .map(|a| a.port())
        .unwrap_or(47990);
    if let Ok(addr) = listen.parse::<SocketAddr>()
        && !addr.ip().is_unspecified()
    {
        return vec![addr.to_string()];
    }
    let mut ips: Vec<IpAddr> = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("198.51.100.1:443").is_ok()
        && let Ok(local) = sock.local_addr()
        && !local.ip().is_loopback()
        && !local.ip().is_unspecified()
        && seen.insert(local.ip())
    {
        ips.push(local.ip());
    }
    if let Ok(host) = std::env::var("COMPUTERNAME")
        && let Ok(addrs) = (host.as_str(), port).to_socket_addrs()
    {
        for addr in addrs {
            let ip = addr.ip();
            if let IpAddr::V4(v4) = ip
                && !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_link_local()
                && seen.insert(ip)
            {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        vec![format!("127.0.0.1:{port}")]
    } else {
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, port).to_string())
            .collect()
    }
}

fn dpapi_encrypt_machine_password(password: &str) -> Result<Vec<u8>, String> {
    let utf16 = ZeroizeWide(password.encode_utf16().collect());
    if utf16.0.is_empty() || utf16.0.len() >= 255 || utf16.0.contains(&0) {
        return Err("Windows 登录密码不能为空且长度不能超过 254 个字符。".into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: (utf16.0.len() * 2) as u32,
        pbData: utf16.0.as_ptr().cast_mut().cast(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: encrypt live UTF-16 bytes using machine-scoped DPAPI without UI prompts.
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|e| format!("加密 Windows 凭据失败：{e}"))?;
    // SAFETY: copy initialized ciphertext bytes and free LocalAlloc buffer once.
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        slice
    };
    Ok(bytes)
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn run_elevated_and_wait(
    executable: &Path,
    arguments: &str,
    error_file: Option<&Path>,
) -> Result<(), String> {
    let verb = wide("runas");
    let file = wide(executable);
    let params = wide(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: launch elevated setup command via standard Windows UAC prompt.
    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|_| "未完成管理员授权（UAC），系统服务配置已取消。".to_owned())?;
    if info.hProcess.is_invalid() {
        return Err("未能获取系统服务配置进程句柄。".into());
    }
    // SAFETY: wait on owned child process handle, read exit code, and close handle.
    let code = unsafe {
        let waited = WaitForSingleObject(info.hProcess, INFINITE);
        let mut exit_code = 1u32;
        if waited == WAIT_OBJECT_0 {
            let _ = GetExitCodeProcess(info.hProcess, &mut exit_code);
        }
        let _ = CloseHandle(info.hProcess);
        exit_code
    };
    if code != 0 {
        if let Some(path) = error_file
            && let Ok(detail) = fs::read_to_string(path)
        {
            let trimmed = strip_ansi_escapes(&detail).trim().to_owned();
            if !trimmed.is_empty() {
                return Err(format!("系统服务配置失败（代码 {code}）：{trimmed}"));
            }
        }
        return Err(format!("系统服务配置返回错误代码 {code}。"));
    }
    Ok(())
}

impl LocalServer {
    pub(crate) fn new(app_config_dir: PathBuf) -> Self {
        let user_root = app_config_dir.join("server");
        Self {
            user_root,
            direct_child: Mutex::new(None),
            cached_pairing: Mutex::new(None),
            watcher: Mutex::new(None),
            op_lock: Mutex::new(()),
        }
    }

    pub(crate) fn initialize(&self, app: &AppHandle) {
        let _ = fs::create_dir_all(&self.user_root);
        let (_, service_running) = query_windows_service();
        if !service_running {
            let config = self.load_config();
            if config.enabled
                && config.mode == ServerMode::DirectDesktop
                && let Err(error) = self.ensure_user_direct_host(&config)
            {
                diagnostic!("Cannot start local direct host on startup: {error}");
            }
        }
        self.start_state_watcher(app.clone());
    }

    fn notify_watcher(&self) {
        let guard = self.watcher.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(watcher) = guard.as_ref()
            && watcher.wake_event != 0
        {
            // SAFETY: signal owned auto-reset event while holding watcher lock so
            // the handle cannot be closed concurrently.
            unsafe {
                let _ = SetEvent(HANDLE(watcher.wake_event as *mut core::ffi::c_void));
            }
        }
    }

    fn duplicate_direct_child_handle(&self) -> Option<OwnedHandle> {
        let guard = self.direct_child.lock().unwrap_or_else(|p| p.into_inner());
        let state = guard.as_ref()?;
        let mut duplicated = HANDLE::default();
        // SAFETY: duplicate the live child process handle with wait-only rights
        // so the supervisor thread can wait on it without holding `direct_child`.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(state.child.as_raw_handle()),
                GetCurrentProcess(),
                &mut duplicated,
                SYNCHRONIZATION_SYNCHRONIZE.0,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
            .ok()?;
            Some(OwnedHandle::from_raw_handle(duplicated.0))
        }
    }

    fn take_exited_direct_child(&self) -> Option<(ExitStatus, Instant)> {
        let mut guard = self.direct_child.lock().unwrap_or_else(|p| p.into_inner());
        let status = guard
            .as_mut()
            .and_then(|state| state.child.try_wait().ok().flatten())?;
        let exited = guard.take()?;
        Some((status, exited.launched_at))
    }

    fn should_supervise_direct_child(&self) -> bool {
        let (_, service_running) = query_windows_service();
        if service_running {
            return false;
        }
        let config = self.load_config();
        config.enabled && config.mode == ServerMode::DirectDesktop
    }

    fn reconcile_direct_child_if_needed(&self) -> Result<bool, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正在更新中。")?;
        let (_, service_running) = query_windows_service();
        if service_running {
            return Ok(false);
        }
        let config = self.load_config();
        if !config.enabled || config.mode != ServerMode::DirectDesktop {
            return Ok(false);
        }
        self.ensure_user_direct_host(&config)?;
        Ok(true)
    }

    fn start_state_watcher(&self, app: AppHandle) {
        // SAFETY: create anonymous manual-reset stop event owned by StateWatcher.
        let Ok(stop_handle) = (unsafe { CreateEventW(None, true, false, None) }) else {
            return;
        };
        // SAFETY: create anonymous auto-reset wake event owned by StateWatcher.
        let Ok(wake_handle) = (unsafe { CreateEventW(None, false, false, None) }) else {
            // SAFETY: close stop_handle on partial initialization failure.
            unsafe {
                let _ = CloseHandle(stop_handle);
            }
            return;
        };
        let stop_raw = stop_handle.0 as isize;
        let wake_raw = wake_handle.0 as isize;
        let user_dir = self.user_root.clone();
        let svc_dir = Path::new(SERVICE_ROOT).join("state");
        let thread = std::thread::spawn(move || {
            let flags = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE;
            let mut watches = Vec::new();
            for dir in [user_dir, svc_dir] {
                if dir.is_dir() {
                    let w = wide(&dir);
                    // SAFETY: register Win32 directory change notification for existing state directory.
                    let notified =
                        unsafe { FindFirstChangeNotificationW(PCWSTR(w.as_ptr()), false, flags) };
                    if let Ok(h) = notified
                        && !h.is_invalid()
                    {
                        watches.push(h);
                    }
                }
            }
            let mut next_restart_at: Option<Instant> = None;
            let mut rapid_restarts: u32 = 0;
            loop {
                let mut child_handle = app
                    .try_state::<LocalServer>()
                    .and_then(|server| server.duplicate_direct_child_handle());
                if child_handle.is_none()
                    && next_restart_at.is_some_and(|at| Instant::now() >= at)
                {
                    if let Some(server) = app.try_state::<LocalServer>() {
                        match server.reconcile_direct_child_if_needed() {
                            Ok(true) => {
                                next_restart_at = None;
                                let _ = app.emit("local-server-changed", ());
                                child_handle = server.duplicate_direct_child_handle();
                            }
                            Ok(false) => {
                                next_restart_at = None;
                                rapid_restarts = 0;
                            }
                            Err(error) => {
                                diagnostic!("Cannot restart local direct host: {error}");
                                let idx = (rapid_restarts as usize)
                                    .min(DIRECT_ERROR_BACKOFF_MS.len() - 1);
                                rapid_restarts = rapid_restarts.saturating_add(1);
                                next_restart_at = Some(
                                    Instant::now()
                                        + Duration::from_millis(DIRECT_ERROR_BACKOFF_MS[idx]),
                                );
                            }
                        }
                    } else {
                        next_restart_at = None;
                    }
                }
                let mut handles = Vec::with_capacity(2 + watches.len() + usize::from(child_handle.is_some()));
                handles.push(HANDLE(stop_raw as *mut core::ffi::c_void));
                handles.push(HANDLE(wake_raw as *mut core::ffi::c_void));
                handles.extend(watches.iter().copied());
                let child_idx = child_handle.as_ref().map(|owned| {
                    let idx = handles.len();
                    handles.push(HANDLE(owned.as_raw_handle()));
                    idx
                });
                let timeout_ms = if child_handle.is_none()
                    && let Some(at) = next_restart_at
                {
                    at.saturating_duration_since(Instant::now())
                        .as_millis()
                        .clamp(50, 15_000) as u32
                } else {
                    INFINITE
                };
                // SAFETY: block on owned stop/wake events, directory notifications,
                // and duplicated child process handle with zero idle polling timers.
                let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
                if wait == WAIT_OBJECT_0 {
                    break;
                }
                if wait == WAIT_TIMEOUT {
                    continue;
                }
                let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
                if idx == 1 {
                    next_restart_at = None;
                    rapid_restarts = 0;
                    continue;
                }
                if child_idx == Some(idx) {
                    if let Some(server) = app.try_state::<LocalServer>()
                        && let Some((status, launched_at)) = server.take_exited_direct_child()
                    {
                        let _ = app.emit("local-server-changed", ());
                        if server.should_supervise_direct_child() {
                            let delay = direct_restart_delay(
                                status,
                                launched_at.elapsed(),
                                &mut rapid_restarts,
                            );
                            diagnostic!(
                                "Local direct host exited ({status}); scheduling respawn in {}ms",
                                delay.as_millis()
                            );
                            next_restart_at = Some(Instant::now() + delay);
                        } else {
                            next_restart_at = None;
                            rapid_restarts = 0;
                        }
                    }
                    continue;
                }
                let watch_idx = idx.saturating_sub(2);
                if idx >= 2 && watch_idx < watches.len() {
                    let _ = app.emit("local-server-changed", ());
                    // SAFETY: re-arm notification handle before next wait iteration.
                    if unsafe { FindNextChangeNotification(watches[watch_idx]) }.is_err() {
                        let dead = watches.remove(watch_idx);
                        // SAFETY: close failed directory notification handle.
                        let _ = unsafe { FindCloseChangeNotification(dead) };
                    }
                    continue;
                }
                break;
            }
            for h in watches {
                // SAFETY: close owned directory notification handle on thread exit.
                let _ = unsafe { FindCloseChangeNotification(h) };
            }
        });
        *self.watcher.lock().unwrap_or_else(|p| p.into_inner()) = Some(StateWatcher {
            stop_event: stop_raw,
            wake_event: wake_raw,
            thread: Some(thread),
        });
    }

    fn stop_direct_child(&self) {
        let mut stopped = false;
        {
            let mut guard = self.direct_child.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(mut state) = guard.take() {
                stopped = true;
                let (_, state_dir) = self.active_paths();
                let _ = fs::write(state_dir.join(STOP_HOST_SIGNAL), b"stop");
                for _ in 0..20 {
                    if state.child.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = state.child.kill();
                let _ = state.child.wait();
                let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
                let _ = fs::remove_file(state_dir.join(HOST_STATUS_FILE));
            }
        }
        if stopped {
            self.notify_watcher();
        }
    }

    pub(crate) fn restart_watcher(&self, app: &AppHandle) {
        let _ = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.start_state_watcher(app.clone());
    }

    pub(crate) fn shutdown(&self) {
        let _ = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        self.stop_direct_child();
    }

    /// Returns `(identity_path, state_dir)` using `C:\ProgramData\AnyRemote\Server`
    /// whenever the system service directory is accessible, or falling back to
    /// the user's app config directory for zero-UAC DirectDesktop mode.
    fn active_paths(&self) -> (PathBuf, PathBuf) {
        let svc_root = Path::new(SERVICE_ROOT);
        let svc_id = svc_root.join("protected").join("server.json");
        let svc_state = svc_root.join("state");
        if svc_id.is_file() && svc_state.is_dir() {
            return (svc_id, svc_state);
        }
        (self.user_root.join("server.json"), self.user_root.clone())
    }

    fn open_trust(&self, server_name: &str) -> Result<std::sync::Arc<ServerTrust>, String> {
        let (identity_path, state_dir) = self.active_paths();
        fs::create_dir_all(&state_dir).map_err(|e| format!("无法创建被控状态目录：{e}"))?;
        let identity = if identity_path.is_file() {
            Identity::load(&identity_path).map_err(|e| format!("无法读取服务器身份：{e}"))?
        } else {
            let generated =
                Identity::generate_server().map_err(|e| format!("无法生成服务器身份：{e}"))?;
            generated
                .save_atomic(&identity_path)
                .map_err(|e| format!("无法保存服务器身份：{e}"))?;
            generated
        };
        ServerTrust::open_directory(identity, server_name.to_owned(), state_dir)
            .map_err(|e| format!("无法打开被控信任存储：{e}"))
    }

    fn load_config(&self) -> ServerConfig {
        let (_, state_dir) = self.active_paths();
        let path = state_dir.join(SERVER_CONFIG_FILE);
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ServerConfig>(&bytes).ok())
            .unwrap_or_default()
    }

    fn ensure_user_direct_host(&self, config: &ServerConfig) -> Result<(), String> {
        let mut guard = self.direct_child.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.as_mut() {
            if existing.child.try_wait().ok().flatten().is_none() && existing.config == *config {
                return Ok(());
            }
            let (_, state_dir) = self.active_paths();
            let _ = fs::write(state_dir.join(STOP_HOST_SIGNAL), b"stop");
            for _ in 0..20 {
                if existing.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = existing.child.kill();
            let _ = existing.child.wait();
            let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
            *guard = None;
        }
        if !config.enabled || config.mode != ServerMode::DirectDesktop {
            return Ok(());
        }
        let (host_bin, _) = find_host_binary_and_repo();
        let host_bin = host_bin.ok_or("未找到 anyremote-windows-host.exe，请先完成构建或安装。")?;
        let (identity_path, state_dir) = self.active_paths();
        let _ = self.open_trust(&config.server_name)?;
        let launchers_path = state_dir.join("launchers.json");
        if !launchers_path.is_file()
            || fs::read(&launchers_path)
                .ok()
                .is_some_and(|b| b.trim_ascii() == br#"{"launchers":[]}"#)
        {
            let _ = fs::write(&launchers_path, b"[]\n");
        }

        let mut cmd = Command::new(&host_bin);
        cmd.creation_flags(CREATE_NO_WINDOW.0)
            .arg("--listen")
            .arg(&config.listen_address)
            .arg("--identity")
            .arg(&identity_path)
            .arg("--launchers")
            .arg(&launchers_path)
            .arg("--state-directory")
            .arg(&state_dir)
            .arg("--server-name")
            .arg(&config.server_name);
        if config.allow_desktop {
            cmd.arg("--desktop");
        }
        if config.allow_app_search {
            cmd.arg("--allow-app-search");
        }
        if config.allow_launch_by_path {
            cmd.arg("--allow-launch-by-path");
        }
        if config.allow_app_audio {
            cmd.arg("--allow-app-audio");
        }
        if config.allow_clipboard_exchange {
            cmd.arg("--allow-clipboard-exchange");
        }
        if config.allow_passkey {
            cmd.arg("--allow-passkey");
        }
        if let Some(log_dir) = prepare_direct_log_dir(&state_dir) {
            cmd.arg("--log-directory").arg(&log_dir);
        }
        if let Some(tip_dll) = resolve_registered_tip_dll() {
            cmd.arg("--text-service").arg(tip_dll);
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("无法启动本机被控服务进程：{e}"))?;
        *guard = Some(DirectChildState {
            child,
            config: config.clone(),
            launched_at: Instant::now(),
        });
        Ok(())
    }

    fn readiness(&self, config: &ServerConfig) -> ExclusiveReadiness {
        let (service_installed, service_running) = query_windows_service();
        let idd_installed = query_idd_installed();
        let rds_allowed = query_rds_allowed();
        let bundled_pwsh = Path::new(SERVICE_ROOT)
            .join("protected")
            .join("pwsh")
            .join("pwsh.exe");
        let pwsh_available = config.pwsh_path.as_ref().is_some_and(|p| p.is_file())
            || bundled_pwsh.is_file()
            || Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe").is_file()
            || Path::new(r"C:\Program Files\PowerShell\7-preview\pwsh.exe").is_file()
            || Command::new("pwsh.exe")
                .creation_flags(CREATE_NO_WINDOW.0)
                .arg("-Version")
                .output()
                .is_ok_and(|o| o.status.success());

        let (host_bin, _) = find_host_binary_and_repo();
        let source_dir = host_bin.as_ref().and_then(|p| p.parent());
        let protected_bin = Path::new(SERVICE_ROOT).join("protected").join("bin");
        let session_host_present = protected_bin
            .join("anyremote-windows-session-host.exe")
            .is_file()
            || source_dir.is_some_and(|d| d.join("anyremote-windows-session-host.exe").is_file());
        let provider_present = protected_bin
            .join("anyremote_windows_session_provider.dll")
            .is_file()
            || source_dir
                .is_some_and(|d| d.join("anyremote_windows_session_provider.dll").is_file());
        let credential_configured = Path::new(SERVICE_ROOT)
            .join("protected")
            .join("credential.dpapi")
            .is_file();

        let ready = service_installed
            && service_running
            && idd_installed
            && session_host_present
            && provider_present
            && credential_configured
            && rds_allowed
            && pwsh_available;

        ExclusiveReadiness {
            service_installed,
            service_running,
            idd_installed,
            session_host_present,
            provider_present,
            credential_configured,
            rds_allowed,
            pwsh_available,
            ready,
        }
    }

    pub(crate) fn snapshot(&self) -> Result<LocalServerSnapshot, String> {
        let config = self.load_config();
        let trust = self.open_trust(&config.server_name)?;
        let (_, state_dir) = self.active_paths();
        let readiness = self.readiness(&config);

        // Check if our user-mode child is still alive.
        let mut user_child_alive = false;
        {
            let mut guard = self.direct_child.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.as_mut() {
                if existing.child.try_wait().ok().flatten().is_none() {
                    user_child_alive = true;
                } else {
                    *guard = None;
                }
            }
        }

        let host_status = fs::read(state_dir.join(HOST_STATUS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<HostStatusRecord>(&b).ok());
        let svc_status = fs::read(state_dir.join(SERVICE_STATUS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<ServiceStatusRecord>(&b).ok());

        let active_clients_raw = host_status
            .as_ref()
            .map(|h| h.active_clients.as_slice())
            .unwrap_or(&[]);

        let (status, status_detail) = if !config.enabled {
            ("stopped", "本机被控未开启".to_owned())
        } else if readiness.service_running
            && let Some(svc) = &svc_status
            && svc.service_running
        {
            match svc.phase {
                ServicePhase::PausedLocalTakeover => (
                    "pausedLocalTakeover",
                    "本机控制台已接回 · 点击「重新进入独占待命」可恢复虚拟屏被控".to_owned(),
                ),
                ServicePhase::Error => (
                    "error",
                    svc.last_error
                        .as_deref()
                        .map(|raw| strip_ansi_escapes(raw).trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "被控服务启动失败".to_owned()),
                ),
                ServicePhase::DirectStarting | ServicePhase::ExclusiveStarting => (
                    "starting",
                    if config.mode == ServerMode::ExclusiveVirtual {
                        "正在准备虚拟屏独占会话…".to_owned()
                    } else {
                        "正在启动当前桌面直连服务…".to_owned()
                    },
                ),
                ServicePhase::DirectRunning | ServicePhase::ExclusiveReady => {
                    if !active_clients_raw.is_empty() {
                        (
                            "connected",
                            format!("已连接 {} 台远端控制设备", active_clients_raw.len()),
                        )
                    } else if config.mode == ServerMode::ExclusiveVirtual {
                        ("running", "虚拟屏独占会话待命中".to_owned())
                    } else {
                        ("running", "当前桌面直连运行中".to_owned())
                    }
                }
                ServicePhase::Stopped => ("stopped", "本机被控已停止".to_owned()),
            }
        } else if config.mode == ServerMode::ExclusiveVirtual && !readiness.service_running {
            (
                "error",
                "虚拟屏独占会话需要先启用系统服务并保存 Windows 登录凭据".to_owned(),
            )
        } else if user_child_alive || host_status.is_some() {
            if !active_clients_raw.is_empty() {
                (
                    "connected",
                    format!("已连接 {} 台远端控制设备", active_clients_raw.len()),
                )
            } else {
                ("running", "当前桌面直连运行中".to_owned())
            }
        } else {
            ("starting", "正在启动本机被控…".to_owned())
        };

        let candidate_addresses = candidate_endpoints(&config.listen_address);
        let primary_addr = candidate_addresses
            .first()
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:47990".to_owned());

        let now = unix_now_ms();
        let live_expiry = trust.active_pairing_expiry_ms();
        let active_pairing = {
            let mut cached = self
                .cached_pairing
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(exp) = live_expiry
                && let Some(entry) = cached.as_ref()
                && entry.expires_at_ms == exp
                && now < exp
            {
                Some(ActivePairingView {
                    code: entry.code.clone(),
                    uri: format_pairing_uri(
                        &primary_addr,
                        trust.server_fingerprint(),
                        &entry.code,
                        &config.server_name,
                    ),
                    addresses: candidate_addresses.clone(),
                    expires_at_ms: exp,
                })
            } else {
                *cached = None;
                None
            }
        };

        let authorized_clients = trust
            .list_clients()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| {
                let live = active_clients_raw
                    .iter()
                    .find(|a| a.peer_id.eq_ignore_ascii_case(&c.fingerprint));
                AuthorizedClientView {
                    id: c.id,
                    name: c.name,
                    fingerprint: c.fingerprint,
                    paired_at_ms: c.paired_at_ms,
                    last_connected_at_ms: c.last_connected_at_ms,
                    online: live.is_some(),
                    remote_address: live.map(|a| a.remote_address.clone()),
                }
            })
            .collect();

        Ok(LocalServerSnapshot {
            config,
            status,
            status_detail,
            auto_start_user_login: query_user_autostart(),
            server_fingerprint: trust.server_fingerprint().to_owned(),
            candidate_addresses,
            active_client_count: active_clients_raw.len(),
            active_pairing,
            authorized_clients,
            exclusive_readiness: readiness,
        })
    }

    pub(crate) fn save_config(
        &self,
        draft: ServerConfigDraft,
    ) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正在更新中。")?;
        let name = draft.server_name.trim().to_owned();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err("请填写有效的本机名称。".into());
        }
        if !draft.allow_desktop && !draft.allow_app_search && !draft.allow_launch_by_path {
            return Err("请至少保留一项访问权限（桌面与窗口发现、应用搜索或按路径启动）。".into());
        }
        let listen: SocketAddr = draft
            .listen_address
            .trim()
            .parse()
            .ok()
            .filter(|a: &SocketAddr| a.port() != 0)
            .ok_or("监听地址格式无效，请输入例如 0.0.0.0:47990。")?;

        if let Some(autostart) = draft.auto_start_user_login {
            set_user_autostart(autostart)?;
        }

        let previous = self.load_config();
        let next = ServerConfig {
            enabled: draft.enabled,
            mode: draft.mode,
            server_name: name,
            listen_address: listen.to_string(),
            allow_desktop: draft.allow_desktop,
            allow_app_search: draft.allow_app_search,
            allow_launch_by_path: draft.allow_launch_by_path,
            allow_app_audio: draft.allow_app_audio,
            allow_clipboard_exchange: draft.allow_clipboard_exchange,
            allow_passkey: draft.allow_passkey,
            auto_rearm_exclusive: draft.auto_rearm_exclusive,
            exclusive_user: draft
                .exclusive_user
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(previous.exclusive_user),
            exclusive_domain: draft
                .exclusive_domain
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(previous.exclusive_domain),
            owner_sid: previous.owner_sid.or_else(|| current_user_sid().ok()),
            pwsh_path: previous.pwsh_path,
        };

        let (_, state_dir) = self.active_paths();
        write_json_atomic(&state_dir.join(SERVER_CONFIG_FILE), &next)?;

        let (_, service_running) = query_windows_service();
        if service_running && state_dir.starts_with(SERVICE_ROOT) {
            // Ensure no duplicate user-mode direct child holds the UDP port.
            self.stop_direct_child();
        } else if next.mode == ServerMode::DirectDesktop {
            self.ensure_user_direct_host(&next)?;
            self.notify_watcher();
        } else {
            self.stop_direct_child();
        }

        self.snapshot()
    }

    pub(crate) fn generate_pairing_code(&self) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.server_name)?;
        let issued = trust
            .issue_pairing_code(Duration::from_secs(300))
            .map_err(|e| format!("生成配对码失败：{e}"))?;
        {
            let mut cached = self
                .cached_pairing
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *cached = Some(CachedPairing {
                code: issued.code,
                expires_at_ms: issued.expires_at_ms,
            });
        }
        self.snapshot()
    }

    pub(crate) fn clear_pairing_code(&self) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.server_name)?;
        trust.clear_pairing_code().map_err(|e| e.to_string())?;
        *self
            .cached_pairing
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.snapshot()
    }

    pub(crate) fn revoke_client(&self, client_id: &str) -> Result<LocalServerSnapshot, String> {
        let _guard = self.op_lock.lock().map_err(|_| "被控配置正忙。")?;
        let config = self.load_config();
        let trust = self.open_trust(&config.server_name)?;
        trust
            .revoke_client(client_id)
            .map_err(|e| format!("吊销设备失败：{e}"))?;
        self.snapshot()
    }

    pub(crate) fn disconnect_clients(&self) -> Result<LocalServerSnapshot, String> {
        let (_, state_dir) = self.active_paths();
        let _ = fs::write(state_dir.join(DISCONNECT_CLIENTS_SIGNAL), b"disconnect");
        self.snapshot()
    }

    pub(crate) fn send_service_action(&self, action: &str) -> Result<LocalServerSnapshot, String> {
        let (_, state_dir) = self.active_paths();
        let cmd = serde_json::json!({
            "id": unix_now_ms(),
            "action": action,
        });
        write_json_atomic(&state_dir.join(SERVICE_COMMAND_FILE), &cmd)?;
        self.snapshot()
    }

    pub(crate) async fn verify_credential(
        &self,
        draft: VerifyCredentialDraft,
    ) -> Result<VerifiedCredentialView, String> {
        let cfg = self.load_config();
        let user = draft
            .exclusive_user
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or(cfg.exclusive_user);
        let domain = draft
            .exclusive_domain
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or(cfg.exclusive_domain);
        let password = draft.password;
        tokio::task::spawn_blocking(move || {
            verify_exclusive_credential_blocking(user.as_deref(), domain.as_deref(), &password)
        })
        .await
        .map_err(|e| format!("等待 Windows 凭据验证失败：{e}"))?
    }

    pub(crate) async fn setup_service(
        &self,
        draft: SetupServiceDraft,
    ) -> Result<LocalServerSnapshot, String> {
        let (host_bin, repo_root) = find_host_binary_and_repo();
        let host_bin = host_bin.ok_or("未找到 anyremote-windows-host.exe，无法安装系统服务。")?;
        let owner_sid = current_user_sid()?;

        // Persist user/domain choice before migrating/configuring service.
        let mut cfg = self.load_config();
        if let Some(u) = draft.exclusive_user.filter(|s| !s.trim().is_empty()) {
            cfg.exclusive_user = Some(u.trim().to_owned());
        }
        if let Some(d) = draft.exclusive_domain.filter(|s| !s.trim().is_empty()) {
            cfg.exclusive_domain = Some(d.trim().to_owned());
        }

        // Verify password against Windows LogonUserW + current session identity
        // BEFORE stopping the active direct host or prompting UAC.
        let verified_password = if let Some(password) = draft.password.filter(|s| !s.is_empty()) {
            let check_user = cfg.exclusive_user.clone();
            let check_domain = cfg.exclusive_domain.clone();
            let check_password = password.clone();
            let verified = tokio::task::spawn_blocking(move || {
                verify_exclusive_credential_blocking(
                    check_user.as_deref(),
                    check_domain.as_deref(),
                    &check_password,
                )
            })
            .await
            .map_err(|e| format!("等待 Windows 凭据验证失败：{e}"))??;
            cfg.exclusive_user = Some(verified.user);
            cfg.exclusive_domain = Some(verified.domain);
            Some(password)
        } else {
            if cfg
                .exclusive_domain
                .as_deref()
                .is_none_or(|d| d.trim().is_empty() || d.trim() == ".")
                && let Some((_, session_domain)) = current_session_account()
            {
                cfg.exclusive_domain = Some(session_domain);
            }
            None
        };

        cfg.owner_sid = Some(owner_sid.clone());
        let (_, current_state_dir) = self.active_paths();
        let _ = self.open_trust(&cfg.server_name)?;
        write_json_atomic(&current_state_dir.join(SERVER_CONFIG_FILE), &cfg)?;

        let cred_temp_path = if let Some(password) = verified_password {
            let encrypted = dpapi_encrypt_machine_password(&password)?;
            fs::create_dir_all(&self.user_root).map_err(|e| e.to_string())?;
            let path = self
                .user_root
                .join(format!(".cred-setup-{}.dpapi", unix_now_ms()));
            fs::write(&path, &encrypted).map_err(|e| format!("无法暂存加密凭据：{e}"))?;
            Some(path)
        } else {
            None
        };

        // Stop any user-mode direct host before the service claims the listen port.
        self.stop_direct_child();

        let source_bin_dir = host_bin.parent().map(Path::to_path_buf);
        let seed_dir = self.user_root.clone();
        fs::create_dir_all(&seed_dir).map_err(|e| e.to_string())?;
        let error_file = seed_dir.join(format!(".setup-error-{}.txt", unix_now_ms()));
        let error_for_cleanup = error_file.clone();
        let enable_rds = draft.enable_rds;
        let cred_for_cleanup = cred_temp_path.clone();

        let outcome = tokio::task::spawn_blocking(move || {
            let mut args = format!(
                "--setup-service --config-root \"{SERVICE_ROOT}\" --owner-sid \"{owner_sid}\" --seed-state-dir \"{}\" --error-file \"{}\"",
                seed_dir.display(),
                error_file.display()
            );
            if let Some(bin_dir) = source_bin_dir {
                args.push_str(&format!(" --source-bin-dir \"{}\"", bin_dir.display()));
            }
            if let Some(repo) = repo_root {
                args.push_str(&format!(" --repo-root \"{}\"", repo.display()));
            }
            if let Some(cred) = cred_temp_path {
                args.push_str(&format!(" --dpapi-credential-file \"{}\"", cred.display()));
            }
            if enable_rds {
                args.push_str(" --enable-rds");
            }
            run_elevated_and_wait(&host_bin, &args, Some(&error_file))
        })
        .await
        .map_err(|e| format!("等待系统服务安装失败：{e}"))?;

        let _ = fs::remove_file(error_for_cleanup);
        if let Some(cred) = cred_for_cleanup {
            let _ = fs::remove_file(cred);
        }
        outcome?;
        std::thread::sleep(Duration::from_millis(250));
        self.snapshot()
    }
}

#[tauri::command]
pub(crate) async fn get_local_server_snapshot(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.snapshot()
}

#[tauri::command]
pub(crate) async fn save_local_server_config(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    draft: ServerConfigDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.save_config(draft)
}

#[tauri::command]
pub(crate) async fn generate_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.generate_pairing_code()
}

#[tauri::command]
pub(crate) async fn clear_local_pairing_code(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.clear_pairing_code()
}

#[tauri::command]
pub(crate) async fn export_local_pairing_bundle(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    device_name: String,
) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    let config = server.load_config();
    let safe_file: String = config
        .server_name
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let default_name = format!(
        "{}.anyremote.json",
        if safe_file.trim().is_empty() {
            "remote"
        } else {
            safe_file.trim()
        }
    );
    let Some(destination) = save_pairing_bundle_file(view, default_name).await? else {
        return Ok(None);
    };
    let trust = server.open_trust(&config.server_name)?;
    let addresses = candidate_endpoints(&config.listen_address);
    let (_, bundle) = trust
        .issue_pairing_bundle(&device_name, addresses)
        .map_err(|e| format!("生成配对包失败：{e}"))?;
    bundle
        .save_atomic(&destination)
        .map_err(|e| format!("保存配对包失败：{e}"))?;
    Ok(Some(destination))
}

#[tauri::command]
pub(crate) async fn revoke_local_authorized_client(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    client_id: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.revoke_client(&client_id)
}

#[tauri::command]
pub(crate) async fn disconnect_local_server_clients(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    server.disconnect_clients()
}

#[tauri::command]
pub(crate) async fn control_local_server_session(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    action: String,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    if !matches!(
        action.as_str(),
        "rearmExclusive" | "returnControl" | "restart"
    ) {
        return Err("不支持的会话操作。".into());
    }
    server.send_service_action(&action)
}

#[tauri::command]
pub(crate) async fn verify_local_server_credential(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    draft: VerifyCredentialDraft,
) -> Result<VerifiedCredentialView, String> {
    authorize(&view, None)?;
    server.verify_credential(draft).await
}

#[tauri::command]
pub(crate) async fn setup_local_server_service(
    view: WebviewWindow,
    server: State<'_, LocalServer>,
    draft: SetupServiceDraft,
) -> Result<LocalServerSnapshot, String> {
    authorize(&view, None)?;
    let snapshot = server.setup_service(draft).await?;
    server.restart_watcher(view.app_handle());
    Ok(snapshot)
}

pub(crate) fn disconnect_from_tray(app: &AppHandle) {
    if let Some(server) = app.try_state::<LocalServer>() {
        let _ = server.disconnect_clients();
        let _ = server.send_service_action("returnControl");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn user_state_pairing_and_revocation_round_trip() {
        let temp = TempDir::new().expect("tempdir");
        let server = LocalServer {
            user_root: temp.path().join("server"),
            direct_child: Mutex::new(None),
            cached_pairing: Mutex::new(None),
            watcher: Mutex::new(None),
            op_lock: Mutex::new(()),
        };
        let (_, state_dir) = (
            server.user_root.join("server.json"),
            server.user_root.clone(),
        );
        fs::create_dir_all(&state_dir).expect("state dir");
        let id = Identity::generate_server().expect("server identity");
        id.save_atomic(&server.user_root.join("server.json"))
            .expect("save identity");
        let trust =
            ServerTrust::open_directory(id, "LAB-HOST".to_owned(), state_dir).expect("trust");
        let issued = trust
            .issue_pairing_code(Duration::from_secs(300))
            .expect("issue code");
        assert_eq!(issued.code.len(), 14);
        assert!(trust.active_pairing_expiry_ms().is_some());

        let (client, bundle) = trust
            .issue_pairing_bundle("Laptop", vec!["192.168.1.9:47990".to_owned()])
            .expect("issue bundle");
        assert_eq!(bundle.name, "LAB-HOST");
        assert_eq!(trust.list_clients().expect("list").len(), 1);

        assert!(trust.revoke_client(&client.id).expect("revoke"));
        assert!(trust.list_clients().expect("list after revoke").is_empty());
        drop(server);
    }

    #[test]
    fn direct_log_dirs_are_unique_per_launch_and_pruned() {
        let temp = TempDir::new().expect("tempdir");
        let mut created = Vec::new();
        for _ in 0..12 {
            let dir = prepare_direct_log_dir(temp.path()).expect("log dir");
            // Matches windows-host Logs::open File::create_new requirement.
            fs::File::create_new(dir.join("host.stdout.jsonl")).expect("stdout log");
            fs::File::create_new(dir.join("host.stderr.log")).expect("stderr log");
            created.push(dir);
        }
        let unique: std::collections::HashSet<_> = created.iter().collect();
        assert_eq!(unique.len(), 12);
        let remaining = fs::read_dir(temp.path().join("logs"))
            .expect("logs dir")
            .flatten()
            .filter(|e| e.path().is_dir())
            .count();
        assert_eq!(remaining, 10);
    }

    #[test]
    fn direct_restart_delay_distinguishes_clean_handover_from_rapid_failures() {
        use std::os::windows::process::ExitStatusExt;
        let ok = ExitStatus::from_raw(0);
        let fail = ExitStatus::from_raw(1);
        // Clean recovery exit after healthy uptime uses brief settle and resets backoff.
        let mut rapid = 3;
        assert_eq!(
            direct_restart_delay(ok, Duration::from_secs(10), &mut rapid),
            DIRECT_CLEAN_RESTART_DELAY
        );
        assert_eq!(rapid, 0);

        // Rapid exit (even code 0) or failure exit applies bounded exponential backoff.
        for expected_ms in DIRECT_ERROR_BACKOFF_MS {
            assert_eq!(
                direct_restart_delay(fail, Duration::from_secs(10), &mut rapid),
                Duration::from_millis(expected_ms)
            );
        }
        assert_eq!(
            direct_restart_delay(ok, Duration::from_millis(500), &mut rapid),
            Duration::from_millis(*DIRECT_ERROR_BACKOFF_MS.last().unwrap())
        );
    }

    #[test]
    fn resolve_session_account_normalizes_dot_domain_and_rejects_mismatch() {
        let session = ("vilicvane".to_owned(), "WSH-STATION".to_owned());
        assert_eq!(
            resolve_and_check_session_account(Some("vilicvane"), Some("."), Some(&session)),
            Ok(("vilicvane".to_owned(), "WSH-STATION".to_owned()))
        );
        assert_eq!(
            resolve_and_check_session_account(None, None, Some(&session)),
            Ok(("vilicvane".to_owned(), "WSH-STATION".to_owned()))
        );
        let wrong_user =
            resolve_and_check_session_account(Some("other"), Some("WSH-STATION"), Some(&session))
                .expect_err("wrong user must be rejected");
        assert!(wrong_user.contains("WSH-STATION\\vilicvane"));
        let wrong_domain =
            resolve_and_check_session_account(Some("vilicvane"), Some("OTHER-PC"), Some(&session))
                .expect_err("wrong domain must be rejected");
        assert!(wrong_domain.contains("WSH-STATION\\vilicvane"));
    }

    #[test]
    fn format_logon_error_covers_common_windows_auth_failures() {
        assert!(format_logon_error(1326, "bad").contains("Windows Hello PIN"));
        assert!(format_logon_error(1327, "restricted").contains("策略限制"));
        assert!(format_logon_error(1909, "locked").contains("锁定"));
        assert!(format_logon_error(9999, "boom").contains("9999"));
    }

    #[test]
    fn verify_exclusive_credential_rejects_empty_and_overlong_password() {
        assert!(verify_exclusive_credential_blocking(Some("u"), Some("d"), "").is_err());
        let long = "a".repeat(255);
        assert!(verify_exclusive_credential_blocking(Some("u"), Some("d"), &long).is_err());
    }
}
