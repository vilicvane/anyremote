//! Persistent `AnyRemoteServer` Windows System Service and elevated installer.
//!
//! Supervises either:
//! - `DirectDesktop`: launches `anyremote-windows-host.exe` into the configured
//!   owner's active interactive console session without disconnecting physical
//!   displays or requiring a Windows logon password.
//! - `ExclusiveVirtual`: establishes a Session 0 native loopback RDP session
//!   (`CredSSP` + `MS-RDPEGFX` Stall + `MS-RDPEDISP`) for the owner's user
//!   session, launches `anyremote-windows-host.exe` inside it, and transitions
//!   cleanly to `PausedLocalTakeover` when the physical console is reclaimed
//!   locally until re-armed from the UI/tray (or auto-rearmed).

use crate::{
    server_state::{
        DEFAULT_SERVICE_ROOT, DISCONNECT_CLIENTS_SIGNAL, DirectoryWatch, HOST_STATUS_FILE,
        HostStatus, SERVER_CONFIG_FILE, SERVICE_COMMAND_FILE, SERVICE_STATUS_FILE,
        STOP_HOST_SIGNAL, ServerConfig, ServerMode, ServiceAction, ServiceCommand, ServicePhase,
        ServiceStatus, write_json_atomic,
    },
    service_exclusive::{
        ExclusiveEnd, ExclusiveRun, InitialDisplaySpec, StandbyGate, StartupLocalTakeover,
    },
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{Identity, pairing::unix_now_ms};
use anyremote_windows_session::{LaunchOptions, Process, Session, TokenPolicy};
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, HANDLE, HLOCAL, LUID, LocalFree},
        Security::{
            AdjustTokenPrivileges, Authorization::*, DACL_SECURITY_INFORMATION,
            LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
            SE_TAKE_OWNERSHIP_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
                REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW,
                RegQueryValueExW, RegSetValueExW,
            },
            Services::*,
            Threading::{
                CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, ResetEvent, SetEvent,
                WaitForMultipleObjects,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

pub const SERVICE_NAME: &str = "AnyRemoteServer";
const SERVICE_DISPLAY_NAME: &str = "AnyRemote Remote Server";

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    let mut buf: Vec<u16> = text.as_ref().encode_wide().collect();
    buf.push(0);
    buf
}

pub(crate) fn apply_sddl(path: &Path, sddl: &str) -> Result<()> {
    enable_security_privileges();
    let sddl_w = wide(sddl);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sddl_w is NUL-terminated; LocalFree releases sd below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            1,
            &mut sd,
            None,
        )?;
    }
    struct Guard(PSECURITY_DESCRIPTOR);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: sd was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    let _guard = Guard(sd);
    let mut dacl_present = false.into();
    let mut dacl_defaulted = false.into();
    let mut dacl = std::ptr::null_mut();
    let mut owner = windows::Win32::Security::PSID::default();
    let mut owner_defaulted = false.into();
    // SAFETY: extract owner and DACL pointers owned by live descriptor sd.
    unsafe {
        windows::Win32::Security::GetSecurityDescriptorDacl(
            sd,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )?;
        windows::Win32::Security::GetSecurityDescriptorOwner(sd, &mut owner, &mut owner_defaulted)?;
    }
    let mut path_w = wide(path);
    let mut flags = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    if !owner.0.is_null() {
        flags |= OWNER_SECURITY_INFORMATION;
    }
    // SAFETY: apply owner and protected DACL to the filesystem object at path_w.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_w.as_mut_ptr()),
            SE_FILE_OBJECT,
            flags,
            (!owner.0.is_null()).then_some(owner),
            None,
            Some(dacl),
            None,
        )
    };
    status
        .ok()
        .with_context(|| format!("set ACL on {}", path.display()))
}

fn enable_security_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: open current process token to enable standard admin ownership privileges if held.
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
    for name in [SE_TAKE_OWNERSHIP_NAME, SE_RESTORE_NAME, SE_SECURITY_NAME] {
        let mut luid = LUID::default();
        // SAFETY: lookup local privilege LUID and enable it if present on this token.
        if unsafe { LookupPrivilegeValueW(None, name, &mut luid) }.is_ok() {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [windows::Win32::Security::LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: tp is initialized for a single privilege adjustment.
            let _ = unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) };
        }
    }
    // SAFETY: close the owned process token handle.
    let _ = unsafe { CloseHandle(token) };
}

pub(crate) fn create_protected_dir(path: &Path, sddl: &str) -> Result<()> {
    fs::create_dir_all(path)?;
    apply_sddl(path, sddl)
}

pub(crate) fn write_protected_file(path: &Path, bytes: &[u8], sddl: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    apply_sddl(path, sddl)
}

pub struct SetupOptions {
    pub config_root: PathBuf,
    pub owner_sid: String,
    pub source_bin_dir: Option<PathBuf>,
    pub seed_state_dir: Option<PathBuf>,
    pub dpapi_credential_file: Option<PathBuf>,
    pub enable_rds: bool,
}

fn wait_for_service_stopped(service: SC_HANDLE, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: query status of an open valid SCM service handle.
        let queried = unsafe { QueryServiceStatus(service, &mut status) }.is_ok();
        if !queried || status.dwCurrentState == SERVICE_STOPPED {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn stop_existing_windows_service() {
    // SAFETY: connect to local SCM with connect/service-stop permissions if installed.
    let Ok(scm) = (unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }) else {
        return;
    };
    let name_w = wide(SERVICE_NAME);
    // SAFETY: open existing AnyRemoteServer service if present to stop it before replacing staged binaries.
    if let Ok(service) = unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        )
    } {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: query current status and send stop if not already stopped.
        if unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
            && status.dwCurrentState != SERVICE_STOPPED
        {
            // SAFETY: request graceful stop on running service before overwriting executables.
            let _ = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
            wait_for_service_stopped(service, Duration::from_secs(25));
        }
        // SAFETY: close owned service handle.
        let _ = unsafe { CloseServiceHandle(service) };
    }
    // SAFETY: close owned SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
}

/// Elevated one-shot installation/update of `C:\ProgramData\AnyRemote\Server`
/// and the `AnyRemoteServer` auto-start Windows Service.
pub fn setup_service(opts: SetupOptions) -> Result<()> {
    ensure!(
        opts.owner_sid.starts_with("S-1-5-"),
        "invalid owner SID: {}",
        opts.owner_sid
    );
    // Stop any running AnyRemoteServer instance BEFORE replacing staged binaries
    // under `protected\bin\` (otherwise Windows rejects overwriting the running exe).
    stop_existing_windows_service();

    let root = &opts.config_root;
    let protected_dir = root.join("protected");
    let bin_dir = protected_dir.join("bin");
    let runs_dir = protected_dir.join("runs");
    let state_dir = root.join("state");

    let readonly_user_sddl = format!(
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;{})",
        opts.owner_sid
    );
    let readonly_leaf_sddl = format!(
        "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;{})",
        opts.owner_sid
    );
    let admin_only_leaf_sddl = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";
    let state_sddl = format!(
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{})",
        opts.owner_sid
    );

    fs::create_dir_all(root)?;
    let mut ancestor = PathBuf::new();
    for (index, component) in root.components().enumerate() {
        ancestor.push(component);
        if index >= 3 {
            apply_sddl(&ancestor, &readonly_user_sddl)?;
        }
    }
    create_protected_dir(&protected_dir, &readonly_user_sddl)?;
    create_protected_dir(&bin_dir, &readonly_user_sddl)?;
    create_protected_dir(&runs_dir, &readonly_user_sddl)?;
    create_protected_dir(&state_dir, &state_sddl)?;

    let current_exe = std::env::current_exe()?;
    let source_bin = opts
        .source_bin_dir
        .or_else(|| current_exe.parent().map(Path::to_path_buf))
        .context("cannot determine binary directory")?;

    let staged_host = bin_dir.join("anyremote-windows-host.exe");
    if current_exe != staged_host {
        let bytes = fs::read(&current_exe)?;
        write_protected_file(&staged_host, &bytes, &readonly_leaf_sddl)?;
    } else {
        apply_sddl(&staged_host, &readonly_leaf_sddl)?;
    }

    for optional_bin in [
        "anyremote-windows-input-broker.exe",
        "anyremote_windows_text_tip.dll",
        "anyremote-windows-text-service.exe",
    ] {
        let candidate = source_bin.join(optional_bin);
        let dest = bin_dir.join(optional_bin);
        if candidate.is_file()
            && candidate != dest
            && let Ok(bytes) = fs::read(&candidate)
        {
            let _ = write_protected_file(&dest, &bytes, &readonly_leaf_sddl);
        }
    }

    // Ensure the registered TIP DLL (e.g.
    // `C:\ProgramData\AnyRemote\text-service\anyremote_windows_text_tip.dll`)
    // has a protected DACL owned by SYSTEM/Administrators while preserving
    // read/execute for standard users and AppContainers (UWP apps).
    if let Some(tip) = resolve_tip_dll(&protected_dir)
        && let Some(anyremote_base) = root.parent()
        && tip.starts_with(anyremote_base)
        && !tip.starts_with(&bin_dir)
    {
        const TIP_DIR_SDDL: &str =
            "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)(A;OICI;FRFX;;;AC)";
        const TIP_FILE_SDDL: &str =
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)(A;;FRFX;;;AC)";
        if let Some(tip_dir) = tip.parent()
            && tip_dir != anyremote_base
            && tip_dir.is_dir()
        {
            let _ = apply_sddl(tip_dir, TIP_DIR_SDDL);
        }
        let _ = apply_sddl(&tip, TIP_FILE_SDDL);
    }

    // Migrate or initialize server.json, launchers.json, authorized-clients.json, server-config.json.
    let server_identity_path = protected_dir.join("server.json");
    if !server_identity_path.is_file() {
        let seeded = opts
            .seed_state_dir
            .as_ref()
            .map(|d| d.join("server.json"))
            .filter(|p| p.is_file());
        let bytes = if let Some(seed) = seeded {
            fs::read(seed)?
        } else {
            let generated = Identity::generate_server()?;
            serde_json::to_vec_pretty(&generated)?
        };
        write_protected_file(&server_identity_path, &bytes, &readonly_leaf_sddl)?;
    } else {
        apply_sddl(&server_identity_path, &readonly_leaf_sddl)?;
    }

    let launchers_path = protected_dir.join("launchers.json");
    if !launchers_path.is_file()
        || fs::read(&launchers_path)
            .ok()
            .is_some_and(|b| b.trim_ascii() == br#"{"launchers":[]}"#)
    {
        write_protected_file(&launchers_path, b"[]\n", &readonly_leaf_sddl)?;
    } else {
        apply_sddl(&launchers_path, &readonly_leaf_sddl)?;
    }

    if let Some(seed_dir) = &opts.seed_state_dir {
        for state_file in ["authorized-clients.json", SERVER_CONFIG_FILE] {
            let src = seed_dir.join(state_file);
            let dst = state_dir.join(state_file);
            if src.is_file() && !dst.is_file() {
                let _ = fs::copy(&src, &dst);
            }
        }
    }

    let config_path = state_dir.join(SERVER_CONFIG_FILE);
    let mut config: ServerConfig = if config_path.is_file() {
        serde_json::from_slice(&fs::read(&config_path)?).unwrap_or_default()
    } else {
        ServerConfig::default()
    };
    config.owner_sid = Some(opts.owner_sid.clone());
    write_json_atomic(&config_path, &config)?;

    if let Some(cred_tmp) = &opts.dpapi_credential_file
        && cred_tmp.is_file()
    {
        let bytes = fs::read(cred_tmp)?;
        let _ = fs::remove_file(cred_tmp);
        ensure!(
            !bytes.is_empty() && bytes.len() <= 32768,
            "invalid encrypted credential blob"
        );
        write_protected_file(
            &protected_dir.join("credential.dpapi"),
            &bytes,
            admin_only_leaf_sddl,
        )?;
    }

    if opts.enable_rds {
        enable_terminal_server_connections()?;
        let _ = crate::loopback_rdp::ensure_dwm_frame_interval();
        ensure_service_running("TermService");
    }

    configure_firewall_rule(&staged_host);
    install_and_start_windows_service(&staged_host, root)?;
    Ok(())
}

fn enable_terminal_server_connections() -> Result<()> {
    let subkey = wide(r"SYSTEM\CurrentControlSet\Control\Terminal Server");
    let value_name = wide("fDenyTSConnections");
    let mut key = HKEY::default();
    // SAFETY: open/create standard Terminal Server policy key in HKLM.
    unsafe {
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        );
        if status.is_err() {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subkey.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
            .ok()?;
        }
        let zero: u32 = 0;
        let res = RegSetValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            REG_DWORD,
            Some(&zero.to_le_bytes()),
        );
        let _ = RegCloseKey(key);
        res.ok()?;
    }
    let _ = Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-CimInstance -Namespace root/cimv2/TerminalServices -ClassName Win32_TerminalServiceSetting) | Invoke-CimMethod -MethodName SetAllowTSConnections -Arguments @{AllowTSConnections=1;ModifyFirewallException=0} | Out-Null",
        ])
        .output();
    Ok(())
}

pub(crate) fn ensure_service_running(name: &str) {
    let _ = Command::new("sc.exe").args(["start", name]).output();
}

fn configure_firewall_rule(host_exe: &Path) {
    let _ = Command::new("netsh.exe")
        .args([
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            "name=AnyRemote QUIC Server",
        ])
        .output();
    let program = format!("program={}", host_exe.display());
    let _ = Command::new("netsh.exe")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=AnyRemote QUIC Server",
            "dir=in",
            "action=allow",
            "protocol=UDP",
            &program,
            "enable=yes",
        ])
        .output();
}

fn install_and_start_windows_service(staged_host: &Path, config_root: &Path) -> Result<()> {
    // SAFETY: connect to local Service Control Manager with create/modify rights.
    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)? };
    struct ScHandle(SC_HANDLE);
    impl Drop for ScHandle {
        fn drop(&mut self) {
            // SAFETY: close owned SCM/Service handle.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
    let _scm_guard = ScHandle(scm);
    let name_w = wide(SERVICE_NAME);
    let display_w = wide(SERVICE_DISPLAY_NAME);
    let bin_cmd = format!(
        "\"{}\" --service --config-root \"{}\"",
        staged_host.display(),
        config_root.display()
    );
    let bin_w = wide(&bin_cmd);

    // SAFETY: open existing AnyRemoteServer service or create it if absent.
    let service = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) } {
        Ok(existing) => {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: ensure service is fully stopped before updating its config and restarting.
            if unsafe { QueryServiceStatus(existing, &mut status) }.is_ok()
                && status.dwCurrentState != SERVICE_STOPPED
            {
                // SAFETY: request graceful stop on running service handle before updating configuration.
                let _ = unsafe { ControlService(existing, SERVICE_CONTROL_STOP, &mut status) };
                wait_for_service_stopped(existing, Duration::from_secs(25));
            }
            // SAFETY: update existing service start type and command line.
            unsafe {
                ChangeServiceConfigW(
                    existing,
                    ENUM_SERVICE_TYPE(SERVICE_WIN32_OWN_PROCESS.0),
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_w.as_ptr()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    PCWSTR(display_w.as_ptr()),
                )?;
            }
            existing
        }
        Err(_) => {
            // SAFETY: create AnyRemoteServer service in SCM with valid UTF-16 parameters.
            unsafe {
                CreateServiceW(
                    scm,
                    PCWSTR(name_w.as_ptr()),
                    PCWSTR(display_w.as_ptr()),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_w.as_ptr()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )?
            }
        }
    };
    let _svc_guard = ScHandle(service);
    // SAFETY: start the configured service immediately.
    let start_res = unsafe { StartServiceW(service, None) };
    if let Err(error) = start_res
        && error.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
    {
        return Err(error.into());
    }
    Ok(())
}

pub fn uninstall_service() -> Result<()> {
    // SAFETY: open local Service Control Manager to stop and remove AnyRemoteServer.
    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)? };
    let name_w = wide(SERVICE_NAME);
    let result = (|| -> Result<()> {
        // SAFETY: open AnyRemoteServer service if installed.
        let opened = unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) };
        if let Ok(service) = opened {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: request stop before deleting service.
            let _ = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
            // SAFETY: mark service for deletion in SCM.
            let deleted = unsafe { DeleteService(service) };
            // SAFETY: close owned service handle.
            let _ = unsafe { CloseServiceHandle(service) };
            deleted?;
        }
        Ok(())
    })();
    // SAFETY: close owned SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
    result
}

struct ServiceRuntimeContext {
    config_root: PathBuf,
    stop_event: usize,
    status_handle: usize,
}

static SERVICE_CTX: OnceLock<ServiceRuntimeContext> = OnceLock::new();

unsafe extern "system" fn service_control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(ctx) = SERVICE_CTX.get() {
                set_scm_state(ctx.status_handle, SERVICE_STOP_PENDING, 15_000);
                // SAFETY: signal the global manual-reset service stop event.
                let _ = unsafe { SetEvent(HANDLE(ctx.stop_event as *mut _)) };
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

fn set_scm_state(raw_handle: usize, state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32) {
    let accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
    } else {
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: report valid SERVICE_STATUS to SCM using registered status handle.
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(raw_handle as *mut _), &status) };
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(ctx_init) = CONFIG_ROOT_ARG.get() else {
        return;
    };
    // SAFETY: create manual-reset event signaled when SCM requests stop/shutdown.
    let Ok(stop_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        return;
    };
    let name_w = wide(SERVICE_NAME);
    // SAFETY: register control handler with SCM inside service_main.
    let Ok(status_handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name_w.as_ptr()), Some(service_control_handler), None)
    }) else {
        // SAFETY: close owned stop event handle on early exit.
        let _ = unsafe { CloseHandle(stop_event) };
        return;
    };
    let _ = SERVICE_CTX.set(ServiceRuntimeContext {
        config_root: ctx_init.clone(),
        stop_event: stop_event.0 as usize,
        status_handle: status_handle.0 as usize,
    });
    set_scm_state(status_handle.0 as usize, SERVICE_RUNNING, 0);
    if let Some(ctx) = SERVICE_CTX.get() {
        let _ = run_supervisor_loop(&ctx.config_root, HANDLE(ctx.stop_event as *mut _));
    }
    set_scm_state(status_handle.0 as usize, SERVICE_STOPPED, 0);
    // SAFETY: close the stop event handle at service termination.
    let _ = unsafe { CloseHandle(stop_event) };
}

static CONFIG_ROOT_ARG: OnceLock<PathBuf> = OnceLock::new();

pub fn run_service_dispatcher(config_root: PathBuf) -> Result<()> {
    let _ = CONFIG_ROOT_ARG.set(config_root);
    let mut name_w = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: dispatch main service entry table until SCM stops the service.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr())? };
    Ok(())
}

/// Grace window after the last remote client disconnects before exiting the
/// loopback RDP session & host (leaving the Windows session locked for local unlock).
const EXCLUSIVE_IDLE_DISCONNECT_GRACE: Duration = Duration::from_secs(3);
/// Maximum time to wait for the waking remote client to establish a session
/// after StandbyGate triggered exclusive startup.
const EXCLUSIVE_WAKE_ARRIVAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Cooldown after physical local takeover or explicit return so stale in-flight
/// reconnects cannot immediately re-lock the user's local console.
const LOCAL_TAKEOVER_WAKE_COOLDOWN: Duration = Duration::from_secs(5);

enum ActiveChild {
    Direct {
        process: Process,
        config_snapshot: Box<ServerConfig>,
    },
    ExclusiveStandby(StandbyGate),
    Exclusive {
        run: Box<ExclusiveRun>,
        started_at: Instant,
        seen_client: bool,
        idle_since: Option<Instant>,
        operator_disconnected: bool,
    },
}

fn stop_exclusive_run(state_dir: &Path, run: Box<ExclusiveRun>, restore_console: bool) {
    run.stop(restore_console);
    let _ = fs::remove_file(state_dir.join(HOST_STATUS_FILE));
}

fn read_active_client_count(state_dir: &Path, expected_pid: u32) -> Option<usize> {
    let bytes = fs::read(state_dir.join(HOST_STATUS_FILE)).ok()?;
    let status: HostStatus = serde_json::from_slice(&bytes).ok()?;
    (status.pid == expected_pid).then_some(status.active_clients.len())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ServiceStatusKey {
    running: bool,
    phase: ServicePhase,
    active_mode: Option<ServerMode>,
    run_id: Option<String>,
    last_error: Option<String>,
}

struct ServiceStatusPublisher<'a> {
    state_dir: &'a Path,
    last: Option<ServiceStatusKey>,
}

impl<'a> ServiceStatusPublisher<'a> {
    fn new(state_dir: &'a Path) -> Self {
        Self {
            state_dir,
            last: None,
        }
    }

    fn publish(
        &mut self,
        running: bool,
        phase: ServicePhase,
        active_mode: Option<ServerMode>,
        run_id: Option<String>,
        last_error: Option<String>,
    ) -> bool {
        let key = ServiceStatusKey {
            running,
            phase,
            active_mode,
            run_id,
            last_error,
        };
        if self.last.as_ref() == Some(&key) {
            return false;
        }
        let published = publish_service_status(
            self.state_dir,
            key.running,
            key.phase,
            key.active_mode,
            key.run_id.clone(),
            key.last_error.clone(),
        );
        if published {
            self.last = Some(key);
        }
        published
    }
}

fn publish_service_status(
    state_dir: &Path,
    running: bool,
    phase: ServicePhase,
    active_mode: Option<ServerMode>,
    run_id: Option<String>,
    last_error: Option<String>,
) -> bool {
    write_json_atomic(
        &state_dir.join(SERVICE_STATUS_FILE),
        &ServiceStatus {
            service_pid: std::process::id(),
            service_running: running,
            phase,
            active_mode,
            updated_at_ms: unix_now_ms(),
            run_id,
            last_error,
        },
    )
    .is_ok()
}

fn stop_direct_child(state_dir: &Path, child: Process) {
    let _ = fs::write(state_dir.join(STOP_HOST_SIGNAL), b"stop");
    if !matches!(child.wait(Duration::from_secs(5)), Ok(Some(_))) {
        let _ = child.lifetime().terminate(1, Duration::from_secs(2));
    }
    let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
}

pub(crate) fn find_owner_user_session(owner_sid: Option<&str>) -> Result<Session> {
    let mut best: Option<(u8, Session)> = None;
    for snap in anyremote_windows_session::enumerate()? {
        if snap.session_id == 0 {
            continue;
        }
        if let Ok(session) = Session::open(snap.session_id)
            && let Ok(live) = session.read()
            && owner_sid.is_none_or(|sid| session.identity().user_sid.eq_ignore_ascii_case(sid))
        {
            let active_unlocked = live.state == anyremote_windows_session::ConnectionState::Active
                && live.lock == anyremote_windows_session::LockState::Unlocked;
            let rank = match (active_unlocked, live.is_console()) {
                (true, true) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) => 3,
            };
            if rank == 0 {
                return Ok(session);
            }
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((rank, session));
            }
        }
    }
    best.map(|(_, session)| session)
        .context("未找到当前登录的本地用户会话")
}

pub(crate) fn resolve_tip_dll(protected_dir: &Path) -> Option<PathBuf> {
    let subkey = wide(format!(
        r"Software\Classes\CLSID\{{{:?}}}\InprocServer32",
        anyremote_windows_text::service_support::CLSID
    ));
    let mut key = HKEY::default();
    // SAFETY: read-only open of the TIP COM registration key if present.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    }
    .is_ok()
    {
        let mut kind = Default::default();
        let mut bytes = vec![0u8; 2048];
        let mut len = bytes.len() as u32;
        // SAFETY: query default value into bounded caller-owned buffer and close key.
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
    }
    let staged = protected_dir
        .join("bin")
        .join("anyremote_windows_text_tip.dll");
    staged.is_file().then_some(staged)
}

fn start_direct_host(
    protected_dir: &Path,
    state_dir: &Path,
    config: &ServerConfig,
) -> Result<Process> {
    let session = find_owner_user_session(config.owner_sid.as_deref())?;
    let host_exe = protected_dir.join("bin").join("anyremote-windows-host.exe");
    ensure!(
        host_exe.is_file(),
        "缺少受保护的 anyremote-windows-host.exe"
    );
    let mut launch = LaunchOptions::new(host_exe);
    launch.create_no_window = true;
    launch.token_policy = TokenPolicy::RequireNonElevatedUiAccess;
    launch.args = vec![
        "--listen".into(),
        config.listen_address.clone().into(),
        "--identity".into(),
        protected_dir.join("server.json").into(),
        "--launchers".into(),
        protected_dir.join("launchers.json").into(),
        "--state-directory".into(),
        state_dir.into(),
        "--server-name".into(),
        config.server_name.clone().into(),
    ];
    if config.allow_desktop {
        launch.args.push("--desktop".into());
    }
    if config.allow_app_search {
        launch.args.push("--allow-app-search".into());
    }
    if config.allow_launch_by_path {
        launch.args.push("--allow-launch-by-path".into());
    }
    if config.allow_app_audio {
        launch.args.push("--allow-app-audio".into());
    }
    if config.allow_clipboard_exchange {
        launch.args.push("--allow-clipboard-exchange".into());
    }
    if config.allow_passkey {
        launch.args.push("--allow-passkey".into());
    }
    if let Some(tip) = resolve_tip_dll(protected_dir) {
        launch.args.extend(["--text-service".into(), tip.into()]);
    }
    Ok(session.launch(&launch)?)
}

pub(crate) fn prune_old_exclusive_runs(runs_dir: &Path) {
    const KEEP_RECENT: usize = 10;
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return;
    };
    let mut run_names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("run-") && !name.ends_with(".control")).then_some(name)
        })
        .collect();
    if run_names.len() <= KEEP_RECENT {
        return;
    }
    run_names.sort();
    let excess = run_names.len() - KEEP_RECENT;
    for stale in run_names.into_iter().take(excess) {
        let _ = fs::remove_dir_all(runs_dir.join(&stale));
        let _ = fs::remove_dir_all(runs_dir.join(format!("{stale}.control")));
    }
}

fn run_supervisor_loop(config_root: &Path, stop_event: HANDLE) -> Result<()> {
    let protected_dir = config_root.join("protected");
    let state_dir = config_root.join("state");
    fs::create_dir_all(&state_dir)?;

    let state_watch = DirectoryWatch::start(&state_dir)?;
    // SAFETY: manual-reset wake event triggered whenever state_dir changes.
    let wake_event = unsafe { CreateEventW(None, true, false, None)? };
    let wake_raw = wake_event.0 as usize;
    let mut rx = state_watch.receiver.clone();
    std::thread::Builder::new()
        .name("anyremote-svc-wake".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(async move {
                    while rx.changed().await.is_ok() {
                        // SAFETY: signal the owned manual-reset wake event.
                        let _ = unsafe { SetEvent(HANDLE(wake_raw as *mut _)) };
                    }
                });
            }
        })?;

    let uac_supervisor = crate::uac_bridge::ServiceUacSupervisor::start(
        protected_dir.join("bin").join("anyremote-windows-host.exe"),
    )
    .ok();

    let mut active: Option<ActiveChild> = None;
    let mut exclusive_wake_pending = false;
    let mut wake_allowed_at: Option<Instant> = None;
    let preferred_exclusive_display: Arc<Mutex<Option<InitialDisplaySpec>>> =
        Arc::new(Mutex::new(InitialDisplaySpec::load(&protected_dir)));
    let mut last_error: Option<String> = None;
    let mut failed_exclusive_config: Option<ServerConfig> = None;
    let mut last_cmd_id = 0u64;
    let mut next_retry_after: Option<Instant> = None;
    let mut status_publisher = ServiceStatusPublisher::new(&state_dir);

    loop {
        // SAFETY: check whether SCM signaled stop_event (timeout 0).
        if unsafe { WaitForMultipleObjects(&[stop_event], false, 0) }
            == windows::Win32::Foundation::WAIT_OBJECT_0
        {
            break;
        }
        // SAFETY: clear wake_event before reading current state files.
        let _ = unsafe { ResetEvent(wake_event) };

        let config: ServerConfig = fs::read(state_dir.join(SERVER_CONFIG_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        if let Ok(cmd_bytes) = fs::read(state_dir.join(SERVICE_COMMAND_FILE)) {
            let _ = fs::remove_file(state_dir.join(SERVICE_COMMAND_FILE));
            if let Ok(cmd) = serde_json::from_slice::<ServiceCommand>(&cmd_bytes)
                && cmd.id != last_cmd_id
            {
                last_cmd_id = cmd.id;
                match cmd.action {
                    ServiceAction::RearmExclusive => {
                        last_error = None;
                        failed_exclusive_config = None;
                        next_retry_after = None;
                        wake_allowed_at = None;
                    }
                    ServiceAction::ReturnControl => {
                        if let Some(ActiveChild::Exclusive { run, .. }) = active.take() {
                            stop_exclusive_run(&state_dir, run, true);
                            wake_allowed_at = Some(Instant::now() + LOCAL_TAKEOVER_WAKE_COOLDOWN);
                        }
                    }
                    ServiceAction::DisconnectClients => {
                        if let Some(ActiveChild::Exclusive {
                            operator_disconnected,
                            ..
                        }) = &mut active
                        {
                            *operator_disconnected = true;
                        }
                        let _ = fs::write(state_dir.join(DISCONNECT_CLIENTS_SIGNAL), b"disconnect");
                    }
                    ServiceAction::Restart => {
                        last_error = None;
                        failed_exclusive_config = None;
                        next_retry_after = None;
                        wake_allowed_at = None;
                        exclusive_wake_pending = false;
                        match active.take() {
                            Some(ActiveChild::Direct { process, .. }) => {
                                stop_direct_child(&state_dir, process);
                            }
                            Some(ActiveChild::ExclusiveStandby(gate)) => {
                                gate.stop();
                            }
                            Some(ActiveChild::Exclusive { run, .. }) => {
                                stop_exclusive_run(&state_dir, run, false);
                            }
                            None => {}
                        }
                    }
                }
            }
        }

        // Check liveness of active child.
        match &mut active {
            Some(ActiveChild::Direct {
                process,
                config_snapshot,
            }) => {
                if !config.enabled
                    || config.mode != ServerMode::DirectDesktop
                    || **config_snapshot != config
                {
                    let ActiveChild::Direct { process, .. } = active.take().unwrap() else {
                        unreachable!()
                    };
                    stop_direct_child(&state_dir, process);
                } else if process.try_wait().ok().flatten().is_some() {
                    active = None;
                    next_retry_after = Some(Instant::now() + Duration::from_secs(2));
                }
            }
            Some(ActiveChild::ExclusiveStandby(gate)) => {
                if !config.enabled
                    || config.mode != ServerMode::ExclusiveVirtual
                    || gate.listen_address != config.listen_address
                    || gate.server_name != config.server_name
                {
                    let ActiveChild::ExclusiveStandby(gate) = active.take().unwrap() else {
                        unreachable!()
                    };
                    gate.stop();
                } else if gate.is_woken() {
                    let ActiveChild::ExclusiveStandby(gate) = active.take().unwrap() else {
                        unreachable!()
                    };
                    gate.stop();
                    exclusive_wake_pending = true;
                } else if gate.is_exited() {
                    let ActiveChild::ExclusiveStandby(gate) = active.take().unwrap() else {
                        unreachable!()
                    };
                    gate.stop();
                    next_retry_after = Some(Instant::now() + Duration::from_secs(2));
                }
            }
            Some(ActiveChild::Exclusive {
                run,
                started_at,
                seen_client,
                idle_since,
                ..
            }) => {
                let needs_restart = !config.enabled
                    || config.mode != ServerMode::ExclusiveVirtual
                    || run.config_snapshot.listen_address != config.listen_address
                    || run.config_snapshot.allow_desktop != config.allow_desktop
                    || run.config_snapshot.allow_app_search != config.allow_app_search
                    || run.config_snapshot.allow_launch_by_path != config.allow_launch_by_path
                    || run.config_snapshot.allow_app_audio != config.allow_app_audio
                    || run.config_snapshot.allow_clipboard_exchange
                        != config.allow_clipboard_exchange
                    || run.config_snapshot.allow_passkey != config.allow_passkey;
                if needs_restart {
                    let ActiveChild::Exclusive { run, .. } = active.take().unwrap() else {
                        unreachable!()
                    };
                    // Never silently unlock a locked session on config change/stop.
                    stop_exclusive_run(&state_dir, run, false);
                } else if let Some(end) = run.poll_end() {
                    let ActiveChild::Exclusive { run, .. } = active.take().unwrap() else {
                        unreachable!()
                    };
                    match end {
                        ExclusiveEnd::LocalTakeover => {
                            stop_exclusive_run(&state_dir, run, false);
                            last_error = None;
                            wake_allowed_at = Some(Instant::now() + LOCAL_TAKEOVER_WAKE_COOLDOWN);
                        }
                        ExclusiveEnd::ExplicitReturn => {
                            stop_exclusive_run(&state_dir, run, true);
                            last_error = None;
                            wake_allowed_at = Some(Instant::now() + LOCAL_TAKEOVER_WAKE_COOLDOWN);
                        }
                        ExclusiveEnd::Failed(reason) => {
                            stop_exclusive_run(&state_dir, run, false);
                            last_error = Some(reason);
                            failed_exclusive_config = Some(config.clone());
                        }
                    }
                } else {
                    if let Some(client_count) = read_active_client_count(&state_dir, run.host_pid) {
                        if client_count > 0 {
                            *seen_client = true;
                            *idle_since = None;
                        } else if *seen_client {
                            idle_since.get_or_insert_with(Instant::now);
                        }
                    }
                    let idle_expired = *seen_client
                        && idle_since.is_some_and(|since| {
                            since.elapsed() >= EXCLUSIVE_IDLE_DISCONNECT_GRACE
                        });
                    let wake_expired =
                        !*seen_client && started_at.elapsed() >= EXCLUSIVE_WAKE_ARRIVAL_TIMEOUT;
                    if idle_expired || wake_expired {
                        let ActiveChild::Exclusive {
                            run,
                            operator_disconnected,
                            ..
                        } = active.take().unwrap()
                        else {
                            unreachable!()
                        };
                        // Exit loopback RDP & host cleanly; keep Windows session locked
                        // so the physical user unlocks locally when they return.
                        stop_exclusive_run(&state_dir, run, false);
                        last_error = None;
                        wake_allowed_at = operator_disconnected
                            .then(|| Instant::now() + LOCAL_TAKEOVER_WAKE_COOLDOWN);
                    }
                }
            }
            None => {}
        }

        if !config.enabled {
            exclusive_wake_pending = false;
            wake_allowed_at = None;
            last_error = None;
            failed_exclusive_config = None;
            next_retry_after = None;
            status_publisher.publish(true, ServicePhase::Stopped, None, None, None);
        } else if active.is_none() {
            let retry_ready = next_retry_after.is_none_or(|at| Instant::now() >= at);
            match config.mode {
                ServerMode::DirectDesktop => {
                    exclusive_wake_pending = false;
                    failed_exclusive_config = None;
                    if retry_ready {
                        status_publisher.publish(
                            true,
                            ServicePhase::DirectStarting,
                            Some(ServerMode::DirectDesktop),
                            None,
                            None,
                        );
                        match start_direct_host(&protected_dir, &state_dir, &config) {
                            Ok(process) => {
                                last_error = None;
                                next_retry_after = None;
                                active = Some(ActiveChild::Direct {
                                    process,
                                    config_snapshot: Box::new(config.clone()),
                                });
                            }
                            Err(error) => {
                                last_error = Some(error.to_string());
                                next_retry_after = Some(Instant::now() + Duration::from_secs(5));
                            }
                        }
                    }
                }
                ServerMode::ExclusiveVirtual => {
                    if failed_exclusive_config
                        .as_ref()
                        .is_some_and(|failed| *failed != config)
                    {
                        failed_exclusive_config = None;
                        last_error = None;
                    }
                    if exclusive_wake_pending {
                        exclusive_wake_pending = false;
                        status_publisher.publish(
                            true,
                            ServicePhase::ExclusiveStarting,
                            Some(ServerMode::ExclusiveVirtual),
                            None,
                            None,
                        );
                        match ExclusiveRun::start(
                            &protected_dir,
                            &state_dir,
                            &config,
                            stop_event,
                            Arc::clone(&preferred_exclusive_display),
                        ) {
                            Ok(run) => {
                                last_error = None;
                                failed_exclusive_config = None;
                                next_retry_after = None;
                                active = Some(ActiveChild::Exclusive {
                                    run: Box::new(run),
                                    started_at: Instant::now(),
                                    seen_client: false,
                                    idle_since: None,
                                    operator_disconnected: false,
                                });
                            }
                            Err(error) if error.is::<StartupLocalTakeover>() => {
                                last_error = None;
                                failed_exclusive_config = None;
                                next_retry_after = None;
                                wake_allowed_at =
                                    Some(Instant::now() + LOCAL_TAKEOVER_WAKE_COOLDOWN);
                            }
                            Err(error) => {
                                last_error = Some(format!("启动虚拟屏独占会话失败：{error}"));
                                failed_exclusive_config = Some(config.clone());
                                next_retry_after = None;
                            }
                        }
                    }
                    if active.is_none() && failed_exclusive_config.is_none() && retry_ready {
                        match StandbyGate::start(
                            &protected_dir,
                            &state_dir,
                            &config,
                            wake_allowed_at,
                        ) {
                            Ok(gate) => {
                                last_error = None;
                                next_retry_after = None;
                                active = Some(ActiveChild::ExclusiveStandby(gate));
                            }
                            Err(error) => {
                                last_error = Some(format!("虚拟屏独占待命未就绪：{error}"));
                                failed_exclusive_config = Some(config.clone());
                                next_retry_after = None;
                            }
                        }
                    }
                }
            }
        }

        if let Some(uac) = &uac_supervisor {
            let scope = match &active {
                Some(ActiveChild::Direct { process, .. }) => {
                    let id = process.identity();
                    Some(crate::uac_bridge::SupervisedHost {
                        pid: id.pid,
                        created_100ns: id.creation_time_100ns,
                        session_id: id.session.session_id,
                        user_sid: id.session.user_sid.clone(),
                    })
                }
                Some(ActiveChild::Exclusive { run, .. }) => {
                    Some(crate::uac_bridge::SupervisedHost {
                        pid: run.host_pid,
                        created_100ns: run.host_created_100ns,
                        session_id: run.session_id,
                        user_sid: run.user_sid.clone(),
                    })
                }
                Some(ActiveChild::ExclusiveStandby(_)) | None => None,
            };
            uac.set_scope(scope);
        }

        match &active {
            Some(ActiveChild::Direct { .. }) => {
                status_publisher.publish(
                    true,
                    ServicePhase::DirectRunning,
                    Some(ServerMode::DirectDesktop),
                    None,
                    None,
                );
            }
            Some(ActiveChild::ExclusiveStandby(_)) => {
                status_publisher.publish(
                    true,
                    ServicePhase::ExclusiveStandby,
                    Some(ServerMode::ExclusiveVirtual),
                    None,
                    None,
                );
            }
            Some(ActiveChild::Exclusive { run, .. }) => {
                status_publisher.publish(
                    true,
                    ServicePhase::ExclusiveReady,
                    Some(ServerMode::ExclusiveVirtual),
                    Some(run.run_id.clone()),
                    None,
                );
            }
            None if config.enabled => {
                status_publisher.publish(
                    true,
                    ServicePhase::Error,
                    Some(config.mode),
                    None,
                    last_error.clone(),
                );
            }
            None => {}
        }

        let mut wait_handles = vec![stop_event, wake_event];
        let mut next_deadline = next_retry_after;
        match &active {
            Some(ActiveChild::Direct { process, .. }) => wait_handles.push(process.handle()),
            Some(ActiveChild::ExclusiveStandby(gate)) => wait_handles.push(gate.woken_event()),
            Some(ActiveChild::Exclusive {
                run,
                started_at,
                seen_client,
                idle_since,
                ..
            }) => {
                wait_handles.extend(run.wait_handles());
                let exclusive_deadline = if *seen_client {
                    idle_since.map(|since| since + EXCLUSIVE_IDLE_DISCONNECT_GRACE)
                } else {
                    Some(*started_at + EXCLUSIVE_WAKE_ARRIVAL_TIMEOUT)
                };
                if let Some(dl) = exclusive_deadline {
                    next_deadline = Some(match next_deadline {
                        Some(existing) => existing.min(dl),
                        None => dl,
                    });
                }
            }
            None => {}
        }
        let timeout_ms = if let Some(at) = next_deadline {
            at.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(50, 30_000) as u32
        } else {
            INFINITE
        };
        // SAFETY: wait on owned stop/wake events and active child/standby/RDP handles.
        let _ = unsafe { WaitForMultipleObjects(&wait_handles, false, timeout_ms) };
    }

    if let Some(uac) = &uac_supervisor {
        uac.set_scope(None);
    }
    match active.take() {
        Some(ActiveChild::Direct { process, .. }) => stop_direct_child(&state_dir, process),
        Some(ActiveChild::ExclusiveStandby(gate)) => gate.stop(),
        Some(ActiveChild::Exclusive { run, .. }) => stop_exclusive_run(&state_dir, run, false),
        None => {}
    }
    publish_service_status(&state_dir, false, ServicePhase::Stopped, None, None, None);
    drop(state_watch);
    // SAFETY: close the owned manual-reset wake event.
    let _ = unsafe { CloseHandle(wake_event) };
    Ok(())
}

pub fn default_service_root() -> PathBuf {
    PathBuf::from(DEFAULT_SERVICE_ROOT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_status_publisher_deduplicates_unchanged_idle_writes() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-service-status-dedup-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut publisher = ServiceStatusPublisher::new(&dir);
        assert!(publisher.publish(
            true,
            ServicePhase::ExclusiveReady,
            Some(ServerMode::ExclusiveVirtual),
            Some("run-1".into()),
            None,
        ));
        let path = dir.join(SERVICE_STATUS_FILE);
        let first_content = fs::read(&path).unwrap();
        // Repeating the same state must not rewrite service-status.json or
        // self-trigger DirectoryWatch in a loop.
        assert!(!publisher.publish(
            true,
            ServicePhase::ExclusiveReady,
            Some(ServerMode::ExclusiveVirtual),
            Some("run-1".into()),
            None,
        ));
        assert_eq!(fs::read(&path).unwrap(), first_content);
        // Any real phase/run/error change publishes immediately.
        assert!(publisher.publish(
            true,
            ServicePhase::PausedLocalTakeover,
            Some(ServerMode::ExclusiveVirtual),
            None,
            None,
        ));
        let updated: ServiceStatus = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(updated.phase, ServicePhase::PausedLocalTakeover);
        let _ = fs::remove_dir_all(&dir);
    }
}
