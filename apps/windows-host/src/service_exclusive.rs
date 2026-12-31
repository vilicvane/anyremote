//! Native loopback-RDP lifecycle manager for `AnyRemoteServer` `ExclusiveVirtual` mode.
//!
//! Replaces the legacy PowerShell + custom WRDS Session Provider + custom IDD
//! orchestration with a direct, in-process Session 0 headless loopback RDP
//! connection (`CredSSP` + `MS-RDPEGFX` Stall + `MS-RDPEDISP` + `WebAuthN_Channel`).

use crate::{
    loopback_rdp::{
        DisconnectReason, LoopbackRdpConfig, LoopbackRdpHandle, LoopbackRdpSession,
        ensure_dwm_frame_interval, read_rdp_listen_port, unprotect_dpapi_password,
    },
    remote_display::{DisplayPipeReply, DisplayPipeRequest, MAX_DISPLAY_PIPE_PACKET_BYTES},
    server_state::ServerConfig,
    service::{
        apply_sddl, create_protected_dir, ensure_service_running, find_owner_user_session,
        prune_old_exclusive_runs, resolve_tip_dll, write_protected_file,
    },
    windows_session::control_model::{
        AgentConfig, AgentSignal, InputBackend, RemoteDisplayAssignment,
    },
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{
    Identity, Server, ServerTrust, pairing::unix_now_ms, transport::EndpointClosed,
};
use anyremote_windows_session::{
    ConnectionState, LaunchOptions, LockState, Process, Session, TokenPolicy,
};
use std::{
    fmt,
    mem::size_of,
    net::SocketAddr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED,
            ERROR_SUCCESS, FILETIME, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LUID,
            LocalFree, SetLastError, WAIT_OBJECT_0,
        },
        Security::{
            AdjustTokenPrivileges,
            Authorization::*,
            Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, LookupPrivilegeValueW,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_PRIVILEGE_ENABLED,
            SECURITY_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile},
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW,
                RegQueryValueExW,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, INFINITE,
                OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

const HOST_READY_TIMEOUT: Duration = Duration::from_secs(15);
const HOST_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_TAKEOVER_FLUSH_DELAY: Duration = Duration::from_millis(250);
const UNLOCK_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// Typed error marker returned when the physical console reclaims the session
/// mid-startup (e.g. Windows Hello face-scan while starting exclusive mode).
#[derive(Debug)]
pub(crate) struct StartupLocalTakeover;

impl fmt::Display for StartupLocalTakeover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("启动期间本机控制台已接管会话。")
    }
}

impl std::error::Error for StartupLocalTakeover {}

/// Lightweight Session 0 QUIC listener that holds the configured UDP port while
/// `ExclusiveVirtual` is idle — keeping physical displays completely untouched
/// until an authenticated (`ServerTrust` mTLS) client actually connects.
///
/// Online pairing (`anyremote-pair-v1`) continues to work natively while in
/// standby without locking or disturbing the local console.
pub(crate) struct StandbyGate {
    pub(crate) listen_address: String,
    pub(crate) server_name: String,
    #[cfg(test)]
    local_addr: SocketAddr,
    state_event: Arc<OwnedHandle>,
    woken: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

struct SignalOnExit {
    exited: Arc<AtomicBool>,
    state_event: Arc<OwnedHandle>,
}

impl Drop for SignalOnExit {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        // SAFETY: signals owned manual-reset event so the supervisor immediately
        // notices either normal wake or unexpected thread termination/panic.
        let _ = unsafe { SetEvent(self.state_event.0) };
    }
}

impl StandbyGate {
    /// Verify exclusive prerequisites (encrypted credential + loopback RDS enabled)
    /// and bind the Session 0 QUIC standby gate on `config.listen_address`.
    pub(crate) fn start(
        protected_dir: &Path,
        state_dir: &Path,
        config: &ServerConfig,
        wake_allowed_at: Option<Instant>,
    ) -> Result<Self> {
        let cred_path = protected_dir.join("credential.dpapi");
        ensure!(
            cred_path.is_file(),
            "尚未配置 Windows 登录凭据，请先在「本机被控」中保存登录密码。"
        );
        ensure!(
            query_rds_enabled(),
            "尚未启用本机远程桌面服务（fDenyTSConnections），请先在「本机被控」中点击「配置并启用系统服务」。"
        );
        let listen_address = config.effective_listen_address().to_owned();
        let server_name = config.effective_server_name();
        let listen: SocketAddr = listen_address
            .parse()
            .with_context(|| format!("无效的监听地址：{listen_address}"))?;
        let identity = Identity::load(&protected_dir.join("server.json"))
            .context("读取受保护的 server.json 身份文件失败")?;
        let trust =
            ServerTrust::open_directory(identity, server_name.clone(), state_dir.to_path_buf())
                .context("打开服务器信任目录失败")?;

        Self::start_with_trust(listen, listen_address, server_name, trust, wake_allowed_at)
    }

    fn start_with_trust(
        listen: SocketAddr,
        listen_address: String,
        server_name: String,
        trust: Arc<ServerTrust>,
        wake_allowed_at: Option<Instant>,
    ) -> Result<Self> {
        // SAFETY: manual-reset Win32 event signaled on client wake or thread exit.
        let state_event = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, None)?
        }));
        let woken = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<SocketAddr>>(1);
        let state_event_for_thread = Arc::clone(&state_event);
        let woken_for_thread = Arc::clone(&woken);
        let exited_for_thread = Arc::clone(&exited);

        let thread = thread::Builder::new()
            .name("anyremote-exclusive-standby".into())
            .spawn(move || {
                // Ensure the supervisor is always woken on exit (including panic),
                // AFTER the Tokio runtime and UDP socket have been dropped below.
                let _signal_on_exit = SignalOnExit {
                    exited: exited_for_thread,
                    state_event: state_event_for_thread,
                };
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let woke = rt.block_on(async move {
                    let server = match Server::bind_with_trust(listen, trust) {
                        Ok(srv) => {
                            let bound = srv.local_addr().unwrap_or(listen);
                            let _ = ready_tx.send(Ok(bound));
                            srv
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return false;
                        }
                    };
                    let mut stop = stop_rx;
                    let mut woke_exclusive = false;
                    loop {
                        tokio::select! {
                            _ = &mut stop => {
                                break;
                            }
                            accepted = server.accept() => {
                                match accepted {
                                    Ok(link) => {
                                        if wake_allowed_at.is_some_and(|at| Instant::now() < at) {
                                            link.connection
                                                .close(0u32.into(), b"local session active");
                                            continue;
                                        }
                                        link.connection
                                            .close(0u32.into(), b"waking exclusive session");
                                        woke_exclusive = true;
                                        break;
                                    }
                                    Err(err) if err.is::<EndpointClosed>() => {
                                        break;
                                    }
                                    Err(_) => {
                                        // A single client handshake timeout, unauthorized peer,
                                        // or transient network drop must NOT tear down the
                                        // standby UDP listener. Keep accepting subsequent clients.
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    server.close();
                    // Brief pause for QUIC CONNECTION_CLOSE flush before dropping socket.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    drop(server);
                    woke_exclusive
                });
                // Ensure the Tokio runtime and its UDP socket driver are completely dropped
                // BEFORE `_signal_on_exit` wakes the supervisor so the OS releases the UDP port first.
                rt.shutdown_timeout(Duration::from_millis(250));
                if woke {
                    woken_for_thread.store(true, Ordering::Release);
                }
            })
            .context("spawn exclusive standby thread")?;

        match ready_rx.recv() {
            Ok(Ok(_bound_addr)) => Ok(Self {
                listen_address,
                server_name,
                #[cfg(test)]
                local_addr: _bound_addr,
                state_event,
                woken,
                exited,
                stop_tx: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err).with_context(|| format!("在 {listen_address} 启动独占待命监听失败"))
            }
            Err(_) => {
                let _ = thread.join();
                bail!("独占待命监听线程启动失败");
            }
        }
    }

    /// Win32 event handle signaled once an authorized client requests wake OR
    /// if the standby listener thread exits unexpectedly.
    pub(crate) fn woken_event(&self) -> HANDLE {
        self.state_event.0
    }

    /// Non-blocking check whether an authorized client has triggered wake.
    pub(crate) fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }

    /// Non-blocking check whether the standby listener thread exited without a wake.
    pub(crate) fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Stop the standby listener and wait for the OS UDP socket to be released.
    pub(crate) fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for StandbyGate {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const INITIAL_WIDTH: u16 = 1920;
const INITIAL_HEIGHT: u16 = 1080;
const INITIAL_SCALE_PERCENT: u32 = 100;
const LAST_DISPLAY_FILE: &str = "last-display.json";

/// Primary monitor geometry/scale cached from the most recent client workspace
/// so repeat on-demand `ExclusiveVirtual` wakeups (including after service
/// restarts) connect directly at the client's native resolution and DPI
/// without a `192 -> 96 -> 192` thrash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct InitialDisplaySpec {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) scale_percent: u32,
}

impl Default for InitialDisplaySpec {
    fn default() -> Self {
        Self {
            width: INITIAL_WIDTH,
            height: INITIAL_HEIGHT,
            scale_percent: INITIAL_SCALE_PERCENT,
        }
    }
}

impl InitialDisplaySpec {
    fn sanitized(self) -> Self {
        Self {
            width: (self.width.clamp(640, 8192) & !1),
            height: self.height.clamp(480, 8192),
            scale_percent: self.scale_percent.clamp(100, 500),
        }
    }

    pub(crate) fn load(protected_dir: &Path) -> Option<Self> {
        let bytes = std::fs::read(protected_dir.join(LAST_DISPLAY_FILE)).ok()?;
        serde_json::from_slice::<Self>(&bytes)
            .ok()
            .map(Self::sanitized)
    }

    pub(crate) fn save(protected_dir: &Path, spec: Self) {
        let clean = spec.sanitized();
        let Ok(bytes) = serde_json::to_vec(&clean) else {
            return;
        };
        let path = protected_dir.join(LAST_DISPLAY_FILE);
        let tmp = protected_dir.join(format!("{LAST_DISPLAY_FILE}.tmp"));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path).or_else(|_| {
                let _ = std::fs::remove_file(&tmp);
                std::fs::write(&path, &bytes)
            });
        }
    }

    fn from_monitors(monitors: &[crate::loopback_rdp::DisplayMonitorSpec]) -> Option<Self> {
        let primary = monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())?;
        let width = (primary.width.clamp(640, 8192) & !1) as u16;
        let height = primary.height.clamp(480, 8192) as u16;
        let scale_percent = primary.scale_percent.clamp(100, 500);
        Some(Self {
            width,
            height,
            scale_percent,
        })
    }
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    let mut buf: Vec<u16> = text.as_ref().encode_wide().collect();
    buf.push(0);
    buf
}

struct OwnedHandle(HANDLE);
// SAFETY: Win32 kernel event/pipe/process handles are thread-safe OS objects.
unsafe impl Send for OwnedHandle {}
// SAFETY: Win32 kernel handles have no thread affinity.
unsafe impl Sync for OwnedHandle {}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: closes owned Win32 handle once on drop.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedSd(PSECURITY_DESCRIPTOR);
impl Drop for OwnedSd {
    fn drop(&mut self) {
        // SAFETY: releases security descriptor allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

impl OwnedSd {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl_w = wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: sddl_w is NUL-terminated; OwnedSd releases sd on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                1,
                &mut sd,
                None,
            )?;
        }
        Ok(Self(sd))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }

    fn dacl(&self) -> Result<*mut windows::Win32::Security::ACL> {
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut dacl = std::ptr::null_mut();
        // SAFETY: queries DACL pointer owned by live descriptor self.0.
        unsafe {
            GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted)?;
        }
        ensure!(present.as_bool() && !dacl.is_null(), "SDDL missing DACL");
        Ok(dacl)
    }
}

fn generate_uuid_v4() -> Result<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: fills 16 random bytes using the system preferred RNG.
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()? };
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

fn process_created_100ns(handle: HANDLE) -> Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: reads creation FILETIME from valid process handle.
    unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user)? };
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn grant_controller_queries(user_sid: &str) -> Result<()> {
    let sd = OwnedSd::from_sddl(&format!(
        "O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x101000;;;{user_sid})"
    ))?;
    // SAFETY: updates the current LocalSystem service process DACL to allow
    // SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION for the target session user.
    unsafe {
        SetSecurityInfo(
            GetCurrentProcess(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(sd.dacl()?),
            None,
        )
        .ok()?;
    }
    Ok(())
}

fn enable_session_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: opens current LocalSystem process token to enable session/token privileges.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .is_err()
    {
        return;
    }
    let token = OwnedHandle(token);
    for name in [
        "SeTcbPrivilege",
        "SeAssignPrimaryTokenPrivilege",
        "SeIncreaseQuotaPrivilege",
    ] {
        let name_w = wide(name);
        let mut luid = LUID::default();
        // SAFETY: looks up privilege LUID and enables it on our own process token.
        if unsafe { LookupPrivilegeValueW(None, PCWSTR(name_w.as_ptr()), &mut luid) }.is_ok() {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [windows::Win32::Security::LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: single-privilege TOKEN_PRIVILEGES struct.
            let _ = unsafe { AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None) };
        }
    }
}

fn query_rds_enabled() -> bool {
    let subkey = wide(r"SYSTEM\CurrentControlSet\Control\Terminal Server");
    let value = wide("fDenyTSConnections");
    let mut key = HKEY::default();
    // SAFETY: read-only query of HKLM Terminal Server policy key.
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

fn create_named_event(
    name: &str,
    user_sid: &str,
    user_access: u32,
    manual_reset: bool,
    initial_state: bool,
) -> Result<OwnedHandle> {
    let sd = OwnedSd::from_sddl(&format!(
        "O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{user_access:x};;;{user_sid})"
    ))?;
    let attrs = sd.attributes();
    let name_w = wide(name);
    // SAFETY: creates a private run-scoped named event with explicit SDDL.
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let handle = OwnedHandle(CreateEventW(
            Some(&attrs),
            manual_reset,
            initial_state,
            PCWSTR(name_w.as_ptr()),
        )?);
        ensure!(
            GetLastError() != ERROR_ALREADY_EXISTS,
            "named event {name} already exists"
        );
        Ok(handle)
    }
}

struct AgentEvents {
    _startup_claim: OwnedHandle,
    revoke: OwnedHandle,
    stop: OwnedHandle,
    return_requested: OwnedHandle,
    ready: OwnedHandle,
    cleaned: OwnedHandle,
    _input_activity: OwnedHandle,
}

impl AgentEvents {
    fn create(config: &AgentConfig, user_sid: &str) -> Result<Self> {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const EVENT_MODIFY_STATE: u32 = 0x0000_0002;
        Ok(Self {
            // StartupClaim is auto-reset & initially signaled so the launched host consumes it once.
            _startup_claim: create_named_event(
                &config.event_name(AgentSignal::StartupClaim),
                user_sid,
                SYNCHRONIZE,
                false,
                true,
            )?,
            revoke: create_named_event(
                &config.event_name(AgentSignal::Revoke),
                user_sid,
                SYNCHRONIZE,
                true,
                false,
            )?,
            stop: create_named_event(
                &config.event_name(AgentSignal::Stop),
                user_sid,
                SYNCHRONIZE,
                true,
                false,
            )?,
            return_requested: create_named_event(
                &config.event_name(AgentSignal::ReturnRequested),
                user_sid,
                SYNCHRONIZE | EVENT_MODIFY_STATE,
                true,
                false,
            )?,
            ready: create_named_event(
                &config.event_name(AgentSignal::Ready),
                user_sid,
                SYNCHRONIZE | EVENT_MODIFY_STATE,
                true,
                false,
            )?,
            cleaned: create_named_event(
                &config.event_name(AgentSignal::Cleaned),
                user_sid,
                SYNCHRONIZE | EVENT_MODIFY_STATE,
                true,
                false,
            )?,
            _input_activity: create_named_event(
                &config.input_activity_event_name(),
                user_sid,
                EVENT_MODIFY_STATE,
                false,
                false,
            )?,
        })
    }
}

struct DisplayPipeServer {
    stop_event: Arc<OwnedHandle>,
    allowed_host: Arc<Mutex<Option<(u32, u64)>>>,
    thread: Option<JoinHandle<()>>,
}

impl DisplayPipeServer {
    fn start(
        pipe_name: String,
        user_sid: String,
        rdp: LoopbackRdpHandle,
        protected_dir: PathBuf,
        preferred_initial: Arc<Mutex<Option<InitialDisplaySpec>>>,
    ) -> Result<Self> {
        // SAFETY: private manual-reset stop event for clean overlapped pipe shutdown.
        let stop_event = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, None)?
        }));
        let allowed_host: Arc<Mutex<Option<(u32, u64)>>> = Arc::new(Mutex::new(None));

        let worker_stop = Arc::clone(&stop_event);
        let worker_allowed = Arc::clone(&allowed_host);
        let thread = thread::Builder::new()
            .name("anyremote-rdp-disp-pipe".into())
            .spawn(move || {
                run_display_pipe_loop(
                    &pipe_name,
                    &user_sid,
                    rdp,
                    worker_stop,
                    worker_allowed,
                    &protected_dir,
                    preferred_initial,
                )
            })
            .context("spawn display control named-pipe server")?;

        Ok(Self {
            stop_event,
            allowed_host,
            thread: Some(thread),
        })
    }

    fn authorize_host(&self, pid: u32, created_100ns: u64) {
        *self.allowed_host.lock().unwrap_or_else(|e| e.into_inner()) = Some((pid, created_100ns));
    }
}

impl Drop for DisplayPipeServer {
    fn drop(&mut self) {
        // SAFETY: signals owned manual-reset stop event before joining thread.
        let _ = unsafe { SetEvent(self.stop_event.0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_display_pipe_loop(
    pipe_name: &str,
    user_sid: &str,
    rdp: LoopbackRdpHandle,
    stop_event: Arc<OwnedHandle>,
    allowed_host: Arc<Mutex<Option<(u32, u64)>>>,
    protected_dir: &Path,
    preferred_initial: Arc<Mutex<Option<InitialDisplaySpec>>>,
) {
    let sddl = format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{user_sid})");
    let Ok(sd) = OwnedSd::from_sddl(&sddl) else {
        return;
    };
    let pipe_w = wide(pipe_name);
    // SAFETY: private manual-reset event reused across overlapped ConnectNamedPipe calls.
    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, None) }).map(OwnedHandle) else {
        return;
    };

    loop {
        // SAFETY: non-blocking check whether stop_event is signaled.
        if unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0 {
            break;
        }
        let sa = sd.attributes();
        // SAFETY: creates one overlapped byte-stream named pipe instance with explicit SDDL.
        let raw = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_w.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                MAX_DISPLAY_PIPE_PACKET_BYTES as u32,
                MAX_DISPLAY_PIPE_PACKET_BYTES as u32,
                0,
                Some(&sa),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        let pipe = OwnedHandle(raw);

        // SAFETY: resets io_event before initiating overlapped ConnectNamedPipe.
        let _ = unsafe { windows::Win32::System::Threading::ResetEvent(io_event.0) };
        let mut ov = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        // SAFETY: ov lives on this stack frame until GetOverlappedResult completes/drains.
        let connected = match unsafe { ConnectNamedPipe(pipe.0, Some(&mut ov)) } {
            Ok(()) => true,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                // SAFETY: waits for either server stop or client pipe connection.
                let wait =
                    unsafe { WaitForMultipleObjects(&[stop_event.0, io_event.0], false, INFINITE) };
                if wait.0 == WAIT_OBJECT_0.0 + 1 {
                    let mut dummy = 0u32;
                    // SAFETY: drains overlapped ConnectNamedPipe completion.
                    unsafe { GetOverlappedResult(pipe.0, &ov, &mut dummy, true) }.is_ok()
                } else {
                    // SAFETY: cancels pending ConnectNamedPipe before ov drops.
                    unsafe {
                        let _ = CancelIoEx(pipe.0, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(pipe.0, &ov, &mut dummy, true);
                    }
                    break;
                }
            }
            Err(_) => false,
        };
        if !connected {
            continue;
        }

        let reply = match handle_display_pipe_request(
            pipe.0,
            &rdp,
            &allowed_host,
            protected_dir,
            &preferred_initial,
        ) {
            Ok(()) => DisplayPipeReply {
                ok: true,
                error: None,
                epoch_ended: false,
            },
            Err(err) => DisplayPipeReply {
                ok: false,
                error: Some(err.to_string()),
                epoch_ended: rdp.is_disconnected(),
            },
        };

        if let Ok(bytes) = serde_json::to_vec(&reply) {
            let len = (bytes.len() as u32).to_le_bytes();
            let _ = write_all_overlapped(pipe.0, &len, io_event.0);
            let _ = write_all_overlapped(pipe.0, &bytes, io_event.0);
        }
    }
}

fn handle_display_pipe_request(
    pipe: HANDLE,
    rdp: &LoopbackRdpHandle,
    allowed_host: &Arc<Mutex<Option<(u32, u64)>>>,
    protected_dir: &Path,
    preferred_initial: &Arc<Mutex<Option<InitialDisplaySpec>>>,
) -> Result<()> {
    let mut client_pid = 0u32;
    // SAFETY: kernel-authenticated PID of connected named-pipe client.
    unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) }
        .context("query display pipe client PID")?;
    let expected = *allowed_host.lock().unwrap_or_else(|e| e.into_inner());
    let (expected_pid, expected_created) = expected.context("exclusive host not authorized yet")?;
    ensure!(
        client_pid == expected_pid,
        "display pipe caller PID mismatch"
    );

    // SAFETY: opens caller process to verify creation timestamp prevents PID reuse.
    let proc_handle = OwnedHandle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            client_pid,
        )?
    });
    ensure!(
        process_created_100ns(proc_handle.0)? == expected_created,
        "display pipe caller process creation time mismatch"
    );

    // SAFETY: creates a private manual-reset event for overlapped ReadFile.
    let io_ev = OwnedHandle(unsafe { CreateEventW(None, true, false, None)? });
    let mut len_buf = [0u8; 4];
    read_exact_overlapped(pipe, &mut len_buf, io_ev.0)?;
    let req_len = u32::from_le_bytes(len_buf) as usize;
    ensure!(
        req_len > 0 && req_len <= MAX_DISPLAY_PIPE_PACKET_BYTES,
        "invalid display pipe request length {req_len}"
    );
    let mut body = vec![0u8; req_len];
    read_exact_overlapped(pipe, &mut body, io_ev.0)?;
    let req: DisplayPipeRequest =
        serde_json::from_slice(&body).context("parse display pipe request")?;
    if !req.cleanup
        && let Some(spec) = InitialDisplaySpec::from_monitors(&req.monitors)
    {
        let mut slot = preferred_initial.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *slot != Some(spec);
        *slot = Some(spec);
        drop(slot);
        if changed {
            InitialDisplaySpec::save(protected_dir, spec);
        }
    }
    rdp.apply_monitors(&req.monitors)
}

fn read_exact_overlapped(pipe: HANDLE, mut buf: &mut [u8], io_event: HANDLE) -> Result<()> {
    while !buf.is_empty() {
        // SAFETY: resets io_event and performs one overlapped ReadFile drained before return.
        let transferred = unsafe {
            let _ = windows::Win32::System::Threading::ResetEvent(io_event);
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut n = 0u32;
            match ReadFile(pipe, Some(buf), Some(&mut n), Some(&mut ov)) {
                Ok(()) => n as usize,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let mut done = 0u32;
                    GetOverlappedResult(pipe, &ov, &mut done, true)?;
                    done as usize
                }
                Err(e) => return Err(e.into()),
            }
        };
        ensure!(transferred > 0, "display pipe EOF");
        buf = &mut buf[transferred..];
    }
    Ok(())
}

fn write_all_overlapped(pipe: HANDLE, mut buf: &[u8], io_event: HANDLE) -> Result<()> {
    while !buf.is_empty() {
        // SAFETY: resets io_event and performs one overlapped WriteFile drained before return.
        let transferred = unsafe {
            let _ = windows::Win32::System::Threading::ResetEvent(io_event);
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut n = 0u32;
            match WriteFile(pipe, Some(buf), Some(&mut n), Some(&mut ov)) {
                Ok(()) => n as usize,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let mut done = 0u32;
                    GetOverlappedResult(pipe, &ov, &mut done, true)?;
                    done as usize
                }
                Err(e) => return Err(e.into()),
            }
        };
        ensure!(transferred > 0, "display pipe wrote 0 bytes");
        buf = &buf[transferred..];
    }
    Ok(())
}

fn wait_for_remote_session_unlocked(
    session: &Session,
    rdp_disconnected: HANDLE,
    stop_event: HANDLE,
) -> Result<()> {
    let observer = session.observe().context("observe target WTS session")?;
    let deadline = Instant::now() + UNLOCK_CONFIRM_TIMEOUT;

    loop {
        if let Ok(snap) = session.read()
            && snap.state == ConnectionState::Active
            && snap.lock == LockState::Unlocked
            && !snap.is_console()
        {
            return Ok(());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            bail!("本地回环 RDP 会话已连接，但等待 Windows 会话解锁就绪超时。");
        };
        let handles = [observer.event(), rdp_disconnected, stop_event];
        // SAFETY: waits reactively on WTS observer, RDP disconnect, or service stop.
        let wait = unsafe {
            WaitForMultipleObjects(
                &handles,
                false,
                remaining.as_millis().min(u32::MAX as u128) as u32,
            )
        };
        if wait == WAIT_OBJECT_0 {
            let _ = observer.try_recv();
            continue;
        }
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            bail!("等待会话解锁期间回环 RDP 连接已中断。");
        }
        if wait.0 == WAIT_OBJECT_0.0 + 2 {
            bail!("服务正在停止，已中止独占会话启动。");
        }
    }
}

fn format_exclusive_launch_error(err: anyremote_windows_session::Error) -> anyhow::Error {
    let hint = match &err {
        anyremote_windows_session::Error::TokenPolicyViolation { elevated: true, .. } => {
            "（当前 Windows 会话主令牌本身处于高权限状态，常见于内置 Administrator 账号或关闭了 UAC；请确认已启用 UAC 并使用标准拆分令牌账号）"
        }
        _ => "",
    };
    anyhow::Error::new(err).context(format!(
        "在虚拟屏独占会话内启动 anyremote-windows-host 失败{hint}"
    ))
}

/// Reason a live [`ExclusiveRun`] ended during supervision.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExclusiveEnd {
    /// Physical console reclaimed the session (e.g. local unlock / Windows Hello / `tscon`).
    LocalTakeover,
    /// Remote client requested returning control to the physical workstation.
    ExplicitReturn,
    /// Host or loopback RDP terminated unexpectedly.
    Failed(String),
}

/// Active native loopback-RDP `ExclusiveVirtual` session owned by `AnyRemoteServer`.
pub(crate) struct ExclusiveRun {
    pub(crate) run_id: String,
    pub(crate) config_snapshot: ServerConfig,
    pub(crate) host_pid: u32,
    pub(crate) host_created_100ns: u64,
    pub(crate) session_id: u32,
    pub(crate) user_sid: String,
    session: Session,
    rdp: LoopbackRdpSession,
    host: Process,
    events: AgentEvents,
    _display_server: DisplayPipeServer,
    _audio_input_server: Option<crate::loopback_rdp::AudioInputPipeServer>,
    _power_guard: Option<crate::power::ActiveSessionPowerGuard>,
}

impl ExclusiveRun {
    /// Establish a native loopback RDP session for the owner's user session and
    /// launch `anyremote-windows-host.exe` inside it.
    pub(crate) fn start(
        protected_dir: &Path,
        state_dir: &Path,
        config: &ServerConfig,
        stop_event: HANDLE,
        preferred_initial: Arc<Mutex<Option<InitialDisplaySpec>>>,
    ) -> Result<Self> {
        enable_session_privileges();

        let host_exe = protected_dir.join("bin").join("anyremote-windows-host.exe");
        ensure!(
            host_exe.is_file(),
            "缺少受保护的 anyremote-windows-host.exe"
        );
        let cred_path = protected_dir.join("credential.dpapi");
        ensure!(
            cred_path.is_file(),
            "尚未保存用于虚拟屏独占会话的 Windows 登录凭据"
        );
        let user = config
            .exclusive_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("尚未配置虚拟屏独占会话的 Windows 用户名")?;
        let domain = config
            .exclusive_domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");

        ensure!(
            query_rds_enabled(),
            "本机尚未启用远程桌面服务（fDenyTSConnections），请在设置页重新保存并启用服务。"
        );
        ensure_service_running("TermService");
        let _ = ensure_dwm_frame_interval();

        let session = find_owner_user_session(config.owner_sid.as_deref())?;
        let user_sid = session.identity().user_sid.clone();
        let session_id = session.id();
        let started_on_console = session.read().ok().is_some_and(|s| s.is_console());

        grant_controller_queries(&user_sid)
            .context("grant service process query access to owner SID")?;

        let password = unprotect_dpapi_password(&cred_path)
            .context("解密虚拟屏独占会话 Windows 登录凭据失败")?;
        let port = read_rdp_listen_port();

        let initial_display = preferred_initial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_default();

        let mut rdp = LoopbackRdpSession::connect(
            LoopbackRdpConfig {
                port,
                domain: domain.to_owned(),
                user: user.to_owned(),
                password,
                initial_width: initial_display.width,
                initial_height: initial_display.height,
                initial_scale_percent: initial_display.scale_percent,
                allow_audio_capture: true,
            },
            Some(stop_event),
        )?;

        // Rollback helper: if anything fails after loopback RDP took over the
        // session, disconnect and restore the physical console immediately.
        let rollback = |rdp: &mut LoopbackRdpSession, session: &Session| {
            let local_takeover = matches!(
                rdp.disconnect_reason(),
                Some(DisconnectReason::LocalTakeover)
            );
            rdp.disconnect();
            if started_on_console && !local_takeover {
                let _ = session.connect_console();
            }
        };

        if let Err(err) =
            wait_for_remote_session_unlocked(&session, rdp.disconnected_event(), stop_event)
        {
            let local_takeover = matches!(
                rdp.disconnect_reason(),
                Some(DisconnectReason::LocalTakeover)
            );
            rollback(&mut rdp, &session);
            if local_takeover {
                return Err(StartupLocalTakeover.into());
            }
            return Err(err);
        }

        let fresh_session = match Session::open(session_id) {
            Ok(s) => s,
            Err(err) => {
                rollback(&mut rdp, &session);
                return Err(err).context("reopen unlocked remote session");
            }
        };

        let run_id = generate_uuid_v4()?;
        let runs_dir = protected_dir.join("runs");
        let user_read_sddl =
            format!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;{user_sid})");
        let user_logs_sddl =
            format!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{user_sid})");
        let user_leaf_sddl = format!("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;{user_sid})");
        let _ = apply_sddl(&runs_dir, &user_read_sddl);
        prune_old_exclusive_runs(&runs_dir);

        let run_dir = runs_dir.join(format!("run-{}", unix_now_ms()));
        let logs_dir = run_dir.join("logs");
        if let Err(err) = create_protected_dir(&run_dir, &user_read_sddl)
            .and_then(|()| create_protected_dir(&logs_dir, &user_logs_sddl))
        {
            rollback(&mut rdp, &fresh_session);
            return Err(err);
        }

        let display_pipe = format!(r"\\.\pipe\AnyRemote.Display.{run_id}");
        // SAFETY: queries our own service process ID and creation time.
        let controller_pid = unsafe { GetCurrentProcessId() };
        // SAFETY: GetCurrentProcess returns the valid current-process pseudo handle.
        let controller_created_100ns = match process_created_100ns(unsafe { GetCurrentProcess() }) {
            Ok(ts) => ts,
            Err(err) => {
                rollback(&mut rdp, &fresh_session);
                return Err(err);
            }
        };

        let agent_config = AgentConfig {
            run_id: run_id.clone(),
            generation: 1,
            session: fresh_session.identity().clone(),
            controller_pid,
            controller_created_100ns,
            input_backend: InputBackend::MediumOnly,
            remote_display: Some(RemoteDisplayAssignment::LoopbackRdp {
                display_pipe: display_pipe.clone(),
            }),
        };

        let events = match AgentEvents::create(&agent_config, &user_sid) {
            Ok(ev) => ev,
            Err(err) => {
                rollback(&mut rdp, &fresh_session);
                return Err(err);
            }
        };

        let display_server = match DisplayPipeServer::start(
            display_pipe,
            user_sid.clone(),
            rdp.handle(),
            protected_dir.to_path_buf(),
            preferred_initial,
        ) {
            Ok(srv) => srv,
            Err(err) => {
                rollback(&mut rdp, &fresh_session);
                return Err(err);
            }
        };

        let agent_path = run_dir.join("agent.json");
        let stderr_log = logs_dir.join("host.stderr.log");
        let agent_bytes = serde_json::to_vec_pretty(&agent_config)?;
        if let Err(err) = write_protected_file(&agent_path, &agent_bytes, &user_leaf_sddl) {
            drop(display_server);
            rollback(&mut rdp, &fresh_session);
            return Err(err);
        }

        let audio_input_pipe = agent_config.audio_input_pipe_name();
        let audio_input_server = match crate::loopback_rdp::AudioInputPipeServer::start(
            audio_input_pipe.clone(),
            user_sid.clone(),
            rdp.handle().audio_input_shared(),
        ) {
            Ok(srv) => Some(srv),
            Err(err) => {
                drop(display_server);
                rollback(&mut rdp, &fresh_session);
                return Err(err);
            }
        };

        // Register WebAuthn DVC relay pipe on loopback RDP before host launches.
        rdp.handle()
            .set_webauthn_pipe(Some(agent_config.webauthn_pipe_name()));

        let mut launch = LaunchOptions::new(host_exe);
        launch.create_no_window = true;
        launch.token_policy = TokenPolicy::RequireNonElevatedUiAccess;
        launch.args = vec![
            "--listen".into(),
            config.effective_listen_address().into(),
            "--identity".into(),
            protected_dir.join("server.json").into(),
            "--launchers".into(),
            protected_dir.join("launchers.json").into(),
            "--state-directory".into(),
            state_dir.into(),
            "--server-name".into(),
            config.effective_server_name().into(),
            "--session-control".into(),
            agent_path.into(),
            "--log-directory".into(),
            logs_dir.into(),
            "--desktop".into(),
            "--workspace-drag".into(),
            "--allow-app-search".into(),
            "--allow-launch-by-path".into(),
            "--allow-app-audio".into(),
            "--audio-input-pipe".into(),
            audio_input_pipe.into(),
            "--allow-clipboard-exchange".into(),
            "--allow-passkey".into(),
        ];
        if let Some(tip) = resolve_tip_dll(protected_dir) {
            launch.args.extend(["--text-service".into(), tip.into()]);
        }

        let host = match fresh_session.launch(&launch) {
            Ok(proc) => proc,
            Err(err) => {
                drop(display_server);
                rollback(&mut rdp, &fresh_session);
                return Err(format_exclusive_launch_error(err));
            }
        };

        let host_id = host.identity().clone();
        display_server.authorize_host(host_id.pid, host_id.creation_time_100ns);
        if let Some(ref srv) = audio_input_server {
            srv.authorize_host(host_id.pid, host_id.creation_time_100ns);
        }

        // Wait reactively for host `Ready` event, racing against host exit, RDP drop, or stop.
        let wait_handles = [
            events.ready.0,
            host.handle(),
            rdp.disconnected_event(),
            stop_event,
        ];
        // SAFETY: all four handles are valid and owned for this wait.
        let wait = unsafe {
            WaitForMultipleObjects(&wait_handles, false, HOST_READY_TIMEOUT.as_millis() as u32)
        };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: signal stop so host shuts down cleanly.
            let _ = unsafe { SetEvent(events.stop.0) };
            if !matches!(host.wait(Duration::from_secs(3)), Ok(Some(_))) {
                let _ = host.lifetime().terminate(1, Duration::from_secs(2));
            }
            drop(display_server);
            rollback(&mut rdp, &fresh_session);

            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                let code = host.try_wait().ok().flatten();
                let detail = std::fs::read_to_string(&stderr_log)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                if let Some(detail) = detail {
                    bail!("虚拟屏独占会话内宿主机进程提前退出（exit={code:?}）：{detail}");
                }
                bail!("虚拟屏独占会话内宿主机进程提前退出（exit={code:?}）。");
            }
            if wait.0 == WAIT_OBJECT_0.0 + 2 {
                if matches!(
                    rdp.disconnect_reason(),
                    Some(DisconnectReason::LocalTakeover)
                ) {
                    return Err(StartupLocalTakeover.into());
                }
                bail!("等待宿主机就绪期间回环 RDP 连接中断。");
            }
            if wait.0 == WAIT_OBJECT_0.0 + 3 {
                bail!("服务正在停止，已中止独占会话启动。");
            }
            bail!("等待虚拟屏独占会话宿主机就绪超时（15 秒）。");
        }

        let power_guard =
            crate::power::ActiveSessionPowerGuard::acquire("AnyRemote exclusive remote session")
                .ok();

        Ok(Self {
            run_id,
            config_snapshot: config.clone(),
            host_pid: host_id.pid,
            host_created_100ns: host_id.creation_time_100ns,
            session_id,
            user_sid,
            session: fresh_session,
            rdp,
            host,
            events,
            _display_server: display_server,
            _audio_input_server: audio_input_server,
            _power_guard: power_guard,
        })
    }

    /// Event handles to include in the service supervisor's `WaitForMultipleObjects`.
    pub(crate) fn wait_handles(&self) -> [HANDLE; 3] {
        [
            self.rdp.disconnected_event(),
            self.events.return_requested.0,
            self.host.handle(),
        ]
    }

    /// Non-blocking inspection of whether the exclusive run has ended.
    pub(crate) fn poll_end(&self) -> Option<ExclusiveEnd> {
        if let Some(reason) = self.rdp.disconnect_reason() {
            return Some(match reason {
                DisconnectReason::LocalTakeover => ExclusiveEnd::LocalTakeover,
                DisconnectReason::Stopped => ExclusiveEnd::ExplicitReturn,
                DisconnectReason::ServerClosed => {
                    ExclusiveEnd::Failed("本地回环 RDP 连接已由系统关闭。".to_owned())
                }
                DisconnectReason::Error(msg) => {
                    ExclusiveEnd::Failed(format!("虚拟屏独占会话异常中断：{msg}"))
                }
            });
        }
        // SAFETY: non-blocking query on owned ReturnRequested manual-reset event.
        if unsafe { WaitForSingleObject(self.events.return_requested.0, 0) } == WAIT_OBJECT_0 {
            return Some(ExclusiveEnd::ExplicitReturn);
        }
        if let Ok(Some(code)) = self.host.try_wait() {
            return Some(ExclusiveEnd::Failed(format!(
                "虚拟屏独占会话宿主机进程已退出（exit={code}）。"
            )));
        }
        None
    }

    /// Cleanly revoke input/display authority, wait for host cleanup, stop the
    /// host, close the loopback RDP connection, and optionally return the user
    /// session back to the physical console.
    pub(crate) fn stop(mut self, restore_console: bool) {
        let already_local = matches!(
            self.rdp.disconnect_reason(),
            Some(DisconnectReason::LocalTakeover)
        );
        // SAFETY: signals owned manual-reset Revoke event so host releases keys/IME/display.
        let _ = unsafe { SetEvent(self.events.revoke.0) };

        let wait_cleaned = [self.events.cleaned.0, self.host.handle()];
        // SAFETY: waits boundedly for host cleanup confirmation or exit.
        let _ = unsafe {
            WaitForMultipleObjects(
                &wait_cleaned,
                false,
                HOST_CLEANUP_TIMEOUT.as_millis() as u32,
            )
        };

        // When physical local takeover just happened, give the host a brief moment
        // after signaling Cleaned so its QUIC task flushes WindowsSessionChanged(LocalTakeover)
        // to remote clients (stopping their auto-reconnect) before closing the socket.
        if already_local {
            thread::sleep(LOCAL_TAKEOVER_FLUSH_DELAY);
        }

        // SAFETY: signals owned manual-reset Stop event so host exits cleanly.
        let _ = unsafe { SetEvent(self.events.stop.0) };
        if !matches!(self.host.wait(HOST_STOP_TIMEOUT), Ok(Some(_))) {
            let _ = self.host.lifetime().terminate(1, Duration::from_secs(2));
        }

        self.rdp.disconnect();

        if !already_local {
            enable_session_privileges();
            if let Ok(live) = self.session.read()
                && !live.is_console()
            {
                if restore_console {
                    let _ = self.session.connect_console();
                } else {
                    let _ = self.session.disconnect();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback_rdp::DisplayMonitorSpec;

    #[test]
    fn initial_display_spec_selects_primary_and_clamps_to_even_rdp_bounds() {
        let monitors = vec![
            DisplayMonitorSpec {
                left: 2880,
                top: 0,
                width: 1920,
                height: 1080,
                scale_percent: 100,
                primary: false,
            },
            DisplayMonitorSpec {
                left: 0,
                top: 0,
                width: 2881,
                height: 1920,
                scale_percent: 200,
                primary: true,
            },
        ];
        assert_eq!(
            InitialDisplaySpec::from_monitors(&monitors),
            Some(InitialDisplaySpec {
                width: 2880,
                height: 1920,
                scale_percent: 200,
            })
        );
        assert_eq!(InitialDisplaySpec::from_monitors(&[]), None);
    }

    #[test]
    fn initial_display_spec_persists_and_sanitizes_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-initial-display-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(InitialDisplaySpec::load(&dir), None);

        InitialDisplaySpec::save(
            &dir,
            InitialDisplaySpec {
                width: 2881,
                height: 1920,
                scale_percent: 200,
            },
        );
        assert_eq!(
            InitialDisplaySpec::load(&dir),
            Some(InitialDisplaySpec {
                width: 2880,
                height: 1920,
                scale_percent: 200,
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn standby_gate_survives_unauthorized_handshake_and_wakes_for_authorized_client() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-standby-gate-test-{}",
            std::process::id()
        ));
        let trusted_dir = dir.join("trusted");
        let stray_dir = dir.join("stray");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&trusted_dir).unwrap();
        std::fs::create_dir_all(&stray_dir).unwrap();

        anyremote_session::generate_identity_pair(&trusted_dir).expect("generate trusted pair");
        anyremote_session::generate_identity_pair(&stray_dir).expect("generate stray pair");
        let server_id = Identity::load(&trusted_dir.join("server.json")).unwrap();
        let authorized_client_id = Identity::load(&trusted_dir.join("client.json")).unwrap();
        let stray_client_id = Identity::load(&stray_dir.join("client.json")).unwrap();

        let trust = ServerTrust::legacy_identity(server_id);
        let gate = StandbyGate::start_with_trust(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".into(),
            "TEST-SERVER".into(),
            trust,
            None,
        )
        .expect("start standby gate");
        let addr = gate.local_addr;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. An untrusted/failed QUIC client handshake must NOT terminate StandbyGate.
        let stray_result = rt.block_on(anyremote_session::connect(addr, &stray_client_id));
        assert!(stray_result.is_err(), "untrusted client must be rejected");
        thread::sleep(Duration::from_millis(80));
        assert!(
            !gate.is_exited(),
            "StandbyGate must remain alive after a failed client handshake"
        );
        assert!(
            !gate.is_woken(),
            "failed handshake must not trigger exclusive wake"
        );

        // 2. A subsequent authorized client connects and wakes StandbyGate cleanly.
        // Keep the client link alive inside the runtime until StandbyGate closes it
        // after confirming wake, so Quinn flushes both AR1 channel tags over UDP.
        rt.block_on(async {
            let link = anyremote_session::connect(addr, &authorized_client_id)
                .await
                .expect("authorized client connect");
            let _ = tokio::time::timeout(Duration::from_secs(3), link.connection.closed()).await;
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !gate.is_woken() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            gate.is_woken(),
            "authorized client must still wake StandbyGate after prior handshake errors"
        );
        gate.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclusive_launch_error_preserves_inner_cause_and_hints_elevated_tokens() {
        let elevated_err = anyremote_windows_session::Error::TokenPolicyViolation {
            policy: TokenPolicy::RequireNonElevated,
            elevated: true,
            integrity_rid: 0x3000,
        };
        let formatted = format!(
            "Failed to start loopback RDP session: {:#}",
            format_exclusive_launch_error(elevated_err)
        );
        assert!(formatted.contains("在虚拟屏独占会话内启动 anyremote-windows-host 失败"));
        assert!(formatted.contains("UAC"));
        assert!(formatted.contains("elevated=true"));
        assert!(formatted.contains("0x3000"));

        let stale = format!(
            "Failed to start loopback RDP session: {:#}",
            format_exclusive_launch_error(anyremote_windows_session::Error::StaleSession)
        );
        assert!(stale.contains("original logon lifetime no longer exists"));
        assert!(!stale.contains("Administrator"));
    }

    #[test]
    #[ignore = "requires NT AUTHORITY\\SYSTEM inside Win10 lab VM with RDP enabled"]
    fn probe_loopback_rdp_launch_in_win10_vm() {
        enable_session_privileges();
        let user = std::env::var("ANYREMOTE_LAB_USER").unwrap_or_else(|_| "Win10Test".into());
        let pass =
            std::env::var("ANYREMOTE_LAB_PASS").unwrap_or_else(|_| "AnyRemoteTest!2026".into());
        let session = find_owner_user_session(None).expect("find active user session");
        let sid = session.id();
        let started_on_console = session.read().ok().is_some_and(|s| s.is_console());
        eprintln!("[rdp-probe] found session id={sid} on_console={started_on_console}");
        // SAFETY: private manual-reset stop event for loopback RDP probe.
        let stop_ev = OwnedHandle(unsafe { CreateEventW(None, true, false, None).unwrap() });
        let port = read_rdp_listen_port();
        let mut rdp = LoopbackRdpSession::connect(
            LoopbackRdpConfig {
                port,
                domain: ".".into(),
                user,
                password: crate::loopback_rdp::ZeroizingSecret::from_str_for_test(&pass),
                initial_width: 1280,
                initial_height: 720,
                initial_scale_percent: 100,
                allow_audio_capture: true,
            },
            Some(stop_ev.0),
        )
        .expect("LoopbackRdpSession::connect");
        eprintln!("[rdp-probe] LoopbackRdpSession::connect succeeded");
        let unlock =
            wait_for_remote_session_unlocked(&session, rdp.disconnected_event(), stop_ev.0);
        eprintln!("[rdp-probe] wait_for_remote_session_unlocked => {unlock:#?}");
        let launch_res = unlock.and_then(|()| {
            let fresh = Session::open(sid).context("reopen unlocked remote session")?;
            let mut opts = LaunchOptions::new(r"C:\Windows\System32\cmd.exe");
            opts.args = vec!["/c".into(), "exit".into(), "0".into()];
            opts.create_no_window = true;
            opts.token_policy = TokenPolicy::RequireNonElevatedUiAccess;
            let proc = fresh
                .launch(&opts)
                .context("在虚拟屏独占会话内启动测试进程失败")?;
            let code = proc.wait(Duration::from_secs(5)).ok().flatten();
            Ok((proc.identity().pid, code))
        });
        eprintln!("[rdp-probe] fresh_session.launch => {launch_res:#?}");
        rdp.disconnect();
        if started_on_console {
            let _ = session.connect_console();
        }
        launch_res.expect("loopback RDP session launch failed");
    }
}
