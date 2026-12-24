//! Persistent `AnyRemoteServer` Windows System Service and elevated installer.
//!
//! Supervises either:
//! - `DirectDesktop`: launches `anyremote-windows-host.exe` into the configured
//!   owner's active interactive console session without disconnecting physical
//!   displays or requiring a Windows logon password.
//! - `ExclusiveVirtual`: coordinates `anyremote-windows-session-host` + IDD
//!   twin displays, rotates protected per-run directories automatically, and
//!   transitions cleanly to `PausedLocalTakeover` when the physical console is
//!   reclaimed locally until re-armed from the UI/tray (or auto-rearmed).

use crate::server_state::{
    DEFAULT_SERVICE_ROOT, DISCONNECT_CLIENTS_SIGNAL, DirectoryWatch, SERVER_CONFIG_FILE,
    SERVICE_COMMAND_FILE, SERVICE_STATUS_FILE, STOP_HOST_SIGNAL, ServerConfig, ServerMode,
    ServiceAction, ServiceCommand, ServicePhase, ServiceStatus, write_json_atomic,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{Identity, pairing::unix_now_ms};
use anyremote_windows_session::{LaunchOptions, Process, Session, TokenPolicy};
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, FILETIME, HANDLE, HLOCAL, LUID, LocalFree,
            WAIT_TIMEOUT,
        },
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
                CreateEventW, GetCurrentProcess, GetProcessTimes, INFINITE, OpenProcess,
                OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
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

fn apply_sddl(path: &Path, sddl: &str) -> Result<()> {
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

fn create_protected_dir(path: &Path, sddl: &str) -> Result<()> {
    fs::create_dir_all(path)?;
    apply_sddl(path, sddl)
}

fn write_protected_file(path: &Path, bytes: &[u8], sddl: &str) -> Result<()> {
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
    pub repo_root: Option<PathBuf>,
    pub seed_state_dir: Option<PathBuf>,
    pub dpapi_credential_file: Option<PathBuf>,
    pub pwsh_path: Option<PathBuf>,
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
    let scripts_dir = protected_dir.join("scripts");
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
    create_protected_dir(&scripts_dir, &readonly_user_sddl)?;
    create_protected_dir(&runs_dir, "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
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
        "anyremote-windows-session-host.exe",
        "anyremote_windows_session_provider.dll",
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

    // ExclusiveVirtual validates that the registered TIP DLL (e.g.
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

    if let Some(repo) = &opts.repo_root {
        let src_scripts = repo.join("scripts");
        for script in [
            "Start-WindowsSession.ps1",
            "Invoke-WindowsSession.ps1",
            "WindowsSessionRunner.ps1",
            "WindowsSessionInstallation.ps1",
            "Install-WindowsSessionProvider.ps1",
            "Uninstall-WindowsSessionProvider.ps1",
            "Install-WindowsRemoteDisplay.ps1",
            "Install-WindowsInputBroker.ps1",
        ] {
            let src = src_scripts.join(script);
            if src.is_file()
                && let Ok(bytes) = fs::read(&src)
            {
                let _ =
                    write_protected_file(&scripts_dir.join(script), &bytes, &readonly_leaf_sddl);
            }
        }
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
    if let Some(pwsh) = &opts.pwsh_path
        && pwsh.is_file()
    {
        let _ = apply_sddl(pwsh, &readonly_leaf_sddl);
        config.pwsh_path = Some(pwsh.clone());
    }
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

fn ensure_service_running(name: &str) {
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

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: closes owned kernel process handle opened with OpenProcess.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

enum ActiveChild {
    Direct {
        process: Process,
        config_snapshot: ServerConfig,
    },
    Exclusive {
        control_record: PathBuf,
        run_dir: PathBuf,
        run_id: String,
        config_snapshot: ServerConfig,
        _run_watch: Option<DirectoryWatch>,
        controller_handle: Option<OwnedHandle>,
    },
}

fn find_pwsh(protected_dir: &Path, configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = configured
        && explicit.is_file()
    {
        return Some(explicit.to_path_buf());
    }
    for candidate in [
        protected_dir.join("pwsh").join("pwsh.exe"),
        PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        PathBuf::from(r"C:\Program Files\PowerShell\7-preview\pwsh.exe"),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    Command::new("pwsh.exe")
        .arg("-Version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("pwsh.exe"))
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
    let _ = child.wait(Duration::from_secs(5));
    let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
}

fn retire_provider_registrations(pwsh: &Path, scripts_dir: &Path, provider_record: Option<&Path>) {
    let runner = scripts_dir.join("WindowsSessionRunner.ps1");
    let uninstaller = scripts_dir.join("Uninstall-WindowsSessionProvider.ps1");
    if !runner.is_file() {
        return;
    }
    let record_arg = provider_record
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
. '{}'
$rec = '{}'
$keys = @(
    'SOFTWARE\Classes\CLSID\{{0A735592-0A79-45E3-A0B0-F8CCED661197}}',
    'SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\AnyRemoteSession'
)
$reg = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
try {{
    if (@(Get-Process anyremote-windows-session-host -ErrorAction SilentlyContinue).Count -eq 0) {{
        Get-Process anyremote-windows-host -ErrorAction SilentlyContinue |
            Where-Object {{ $_.SessionId -gt 0 -and $_.Path -like '*\protected\runs\run-*\anyremote-windows-host.exe' }} |
            Stop-Process -Force -ErrorAction SilentlyContinue
    }}
    $hasKeys = $false
    foreach ($k in $keys) {{
        $sub = $reg.OpenSubKey($k)
        if ($sub) {{ $sub.Dispose(); $hasKeys = $true }}
    }}
    if (!$hasKeys) {{ exit 0 }}
    if (!$rec -and @(Get-Process anyremote-windows-session-host -ErrorAction SilentlyContinue).Count -gt 0) {{
        exit 0
    }}
    $svc = Get-Service TermService
    $deps = @($svc.DependentServices | Where-Object Status -eq Running | ForEach-Object Name)
    try {{
        foreach ($d in $deps) {{
            $dep = Get-Service $d
            $dep.Stop()
            $dep.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
        }}
        if ($svc.Status -ne 'Stopped') {{
            $null = Stop-SessionRunnerService 'TermService'
        }}
        if ($rec -and (Test-Path -LiteralPath $rec)) {{
            $st = Get-Content -LiteralPath $rec -Raw | ConvertFrom-Json
            if ($st.phase -ne 'removed') {{
                & '{}' -Record $rec | Out-Null
            }}
        }} else {{
            foreach ($k in $keys) {{
                $sub = $reg.OpenSubKey($k)
                if ($sub) {{
                    $owned = $null -ne $sub.GetValue('AnyRemoteInstallRun')
                    $sub.Dispose()
                    if ($owned) {{ $reg.DeleteSubKeyTree($k, $false) }}
                }}
            }}
        }}
    }} finally {{
        Start-SessionRunnerService 'TermService'
        foreach ($d in $deps) {{ Start-SessionRunnerService $d }}
    }}
}} finally {{
    $reg.Dispose()
}}
"#,
        runner.display().to_string().replace('\'', "''"),
        record_arg.replace('\'', "''"),
        uninstaller.display().to_string().replace('\'', "''"),
    );
    let _ = Command::new(pwsh)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output();
}

fn stop_exclusive_run(
    protected_dir: &Path,
    scripts_dir: &Path,
    control_record: &Path,
    pwsh_override: Option<&Path>,
) {
    let invoke = scripts_dir.join("Invoke-WindowsSession.ps1");
    let Some(pwsh) = find_pwsh(protected_dir, pwsh_override) else {
        return;
    };
    let mut provider_rec: Option<PathBuf> = None;
    let mut run_dir: Option<PathBuf> = None;
    if control_record.is_file() {
        if let Ok(bytes) = fs::read(control_record)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            provider_rec = val
                .get("provider_record")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from);
            run_dir = val
                .get("run_directory")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from);
        }
        if invoke.is_file() {
            let journal_val = run_dir
                .as_deref()
                .and_then(|dir| fs::read(dir.join("journal.json")).ok())
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
            let phase = journal_val
                .as_ref()
                .and_then(|v| v.get("phase"))
                .and_then(serde_json::Value::as_str);
            let controller_alive = journal_val
                .as_ref()
                .map(journal_controller_alive)
                .unwrap_or(true);
            let needs_recover =
                phase == Some("Pending") || (phase != Some("Complete") && !controller_alive);
            let run_invoke = |action: &str| {
                let _ = Command::new(&pwsh)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-File",
                    ])
                    .arg(&invoke)
                    .args(["-Action", action, "-ControlRecord"])
                    .arg(control_record)
                    .output();
            };
            if needs_recover {
                run_invoke("Recover");
            } else if phase != Some("Complete") {
                run_invoke("Return");
            }
            run_invoke("Stop");
        }
    }
    retire_provider_registrations(&pwsh, scripts_dir, provider_rec.as_deref());
}

fn find_owner_user_session(owner_sid: Option<&str>) -> Result<Session> {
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

fn resolve_tip_dll(protected_dir: &Path) -> Option<PathBuf> {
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

fn diagnose_provider_events(run_dir: &Path) -> Option<String> {
    let target_session = fs::read(run_dir.join("connection.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("target_session_id")?.as_u64())
        .map(|id| id as u32);

    let logs_dir = run_dir.join("logs");
    let entries = fs::read_dir(&logs_dir).ok()?;
    let mut events = Vec::<serde_json::Value>::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("provider-events-") || !name.ends_with(".jsonl") {
            continue;
        }
        if let Ok(content) = fs::read_to_string(entry.path()) {
            for line in content.lines() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                    events.push(val);
                }
            }
        }
    }
    if events.is_empty() {
        return None;
    }

    let mut load_failed: Option<i64> = None;
    let mut creds_failed: Option<i64> = None;
    let mut enhanced_enabled = false;
    let mut user_sid_queried = false;
    let mut arbitrated = false;
    let mut selected = false;
    let mut logon_notified = false;
    let mut offered_other_session: Option<u32> = None;

    for ev in &events {
        let cb = ev.get("callback").and_then(serde_json::Value::as_str).unwrap_or("");
        let sid = ev
            .get("session_id")
            .and_then(serde_json::Value::as_u64)
            .map(|id| id as u32);
        let val = ev.get("value").and_then(serde_json::Value::as_i64);
        match cb {
            "Controller.LoadFailed" => load_failed = val,
            "Controller.CredentialsFailed" => creds_failed = val,
            "Connection.EnhancedReconnect.Enabled" => enhanced_enabled = true,
            "Connection.EnhancedReconnect.UserSid" => user_sid_queried = true,
            "Connection.EnhancedReconnect.Arbitrate" => arbitrated = true,
            "Connection.EnhancedReconnect.Selected" => selected = true,
            "Connection.LogonNotify" => logon_notified = true,
            "Connection.NotifySessionId.Rejected"
            | "Connection.ConnectNotify.Rejected"
            | "Connection.LogonNotify.Rejected" => {
                if let Some(s) = sid {
                    offered_other_session = Some(s);
                }
            }
            "Manager.NotifySessionStateChange" if val == Some(0) => {
                if let Some(s) = sid
                    && target_session.is_none_or(|t| s != t)
                {
                    offered_other_session.get_or_insert(s);
                }
            }
            _ => {}
        }
    }

    if let Some(hr) = creds_failed {
        return Some(format!(
            "虚拟屏会话凭据认证失败（0x{:08X}）。请重新核对 Windows 用户名、域与密码后重试。",
            hr as u32
        ));
    }
    if let Some(hr) = load_failed {
        return Some(format!(
            "系统会话扩展未能加载运行配置（0x{:08X}）。",
            hr as u32
        ));
    }
    if enhanced_enabled && user_sid_queried && !arbitrated && !logon_notified {
        let target_label = target_session
            .map(|s| format!("Session {s}"))
            .unwrap_or_else(|| "当前会话".to_owned());
        let offered_hint = offered_other_session
            .map(|s| format!("（系统转而尝试新建 Session {s}）"))
            .unwrap_or_default();
        return Some(format!(
            "当前 Windows 登录会话（{target_label}）无法被虚拟屏独占协议接管{offered_hint}。常见原因：该登录会话此前曾通过普通 Windows 远程桌面（RDP）连接过，Windows 会锁定其会话协议直到注销或重启。请注销并在本机重新登录（或重启电脑）后再试，或临时改用「当前桌面直连」。"
        ));
    }
    if arbitrated && !selected && !logon_notified {
        let target_label = target_session
            .map(|s| format!("Session {s}"))
            .unwrap_or_else(|| "当前会话".to_owned());
        return Some(format!(
            "目标登录会话（{target_label}）未出现在系统返回的可接管会话列表中，请注销并重新登录本机后再试，或改用「当前桌面直连」。"
        ));
    }
    None
}

fn summarize_coordinator_control_failure(run_dir: &Path) -> Option<String> {
    if let Some(provider_diagnosis) = diagnose_provider_events(run_dir) {
        return Some(provider_diagnosis);
    }
    let control_dir = PathBuf::from(format!("{}.control", run_dir.display()));
    let mut parts = Vec::new();
    if let Ok(stderr_raw) = fs::read_to_string(control_dir.join("stderr.log")) {
        let cleaned = strip_ansi_escapes(&stderr_raw);
        let lines: Vec<&str> = cleaned
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !lines.is_empty() {
            let tail = if lines.len() > 6 {
                &lines[lines.len() - 6..]
            } else {
                &lines[..]
            };
            parts.push(tail.join(" | "));
        }
    }
    if let Ok(journal_bytes) = fs::read(run_dir.join("journal.json"))
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&journal_bytes)
        && let Some(failure) = val
            .get("failure")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && parts.iter().all(|p| !p.contains(failure))
    {
        parts.push(format!("journal: {failure}"));
    }
    if parts.is_empty()
        && let Ok(exit_bytes) = fs::read(control_dir.join("exit.json"))
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&exit_bytes)
    {
        let code = val.get("exit_code").and_then(serde_json::Value::as_i64);
        let phase = val.get("phase").and_then(serde_json::Value::as_str);
        if code.is_some() || phase.is_some() {
            parts.push(format!(
                "coordinator exit_code={:?}, phase={:?}",
                code, phase
            ));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("；"))
    }
}

fn format_exclusive_start_failure(run_dir: &Path, stderr: &str, stdout: &str) -> String {
    let raw = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    let cleaned = strip_ansi_escapes(raw);
    let summary_line = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('|') && !l.starts_with("Line |") && !l.chars().all(|c| c == '~' || c == '|' || c == ' '))
        .collect::<Vec<_>>()
        .join(" ");
    let mut detail = if let Some(coord) = summarize_coordinator_control_failure(run_dir) {
        coord
    } else if !summary_line.is_empty() {
        summary_line
    } else {
        cleaned.trim().to_owned()
    };
    const MAX_LEN: usize = 600;
    if detail.chars().count() > MAX_LEN {
        detail = detail.chars().take(MAX_LEN).collect::<String>() + "…";
    }
    format!("启动虚拟屏独占会话失败：{detail}")
}

fn prune_old_exclusive_runs(runs_dir: &Path) {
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

fn start_exclusive_run(
    protected_dir: &Path,
    state_dir: &Path,
    config: &ServerConfig,
) -> Result<(PathBuf, PathBuf, String)> {
    let pwsh = find_pwsh(protected_dir, config.pwsh_path.as_deref())
        .context("虚拟屏独占模式需要 PowerShell 7 (pwsh.exe)")?;
    let scripts_dir = protected_dir.join("scripts");
    let start_script = scripts_dir.join("Start-WindowsSession.ps1");
    ensure!(
        start_script.is_file(),
        "缺少 Start-WindowsSession.ps1 会话编排脚本"
    );
    let bin_dir = protected_dir.join("bin");
    let coordinator = bin_dir.join("anyremote-windows-session-host.exe");
    let provider = bin_dir.join("anyremote_windows_session_provider.dll");
    let host = bin_dir.join("anyremote-windows-host.exe");
    let cred = protected_dir.join("credential.dpapi");
    ensure!(
        coordinator.is_file() && provider.is_file() && host.is_file(),
        "缺少虚拟屏独占会话组件（windows-session-host / session-provider）"
    );
    ensure!(
        cred.is_file(),
        "尚未保存用于虚拟屏独占会话的 Windows 登录凭据"
    );
    let user = config
        .exclusive_user
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("尚未配置虚拟屏独占会话的 Windows 用户名")?;
    let domain = config
        .exclusive_domain
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(".");
    let session = find_owner_user_session(config.owner_sid.as_deref())?;
    let session_id = session.identity().session_id;

    retire_provider_registrations(&pwsh, &scripts_dir, None);

    let runs_dir = protected_dir.join("runs");
    prune_old_exclusive_runs(&runs_dir);
    let run_dir = runs_dir.join(format!("run-{}", unix_now_ms()));

    let mut cmd = Command::new(&pwsh);
    cmd.env("NO_COLOR", "1");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ])
    .arg(&start_script)
    .arg("-Coordinator")
    .arg(&coordinator)
    .args(["-SessionId", &session_id.to_string()])
    .arg("-RunDirectory")
    .arg(&run_dir)
    .arg("-Provider")
    .arg(&provider)
    .arg("-HostExecutable")
    .arg(&host)
    .arg("-IdentityFile")
    .arg(protected_dir.join("server.json"))
    .arg("-Launchers")
    .arg(protected_dir.join("launchers.json"))
    .arg("-CredentialFile")
    .arg(&cred)
    .args([
        "-UserName",
        user,
        "-Domain",
        domain,
        "-Listen",
        &config.listen_address,
        "-StateDirectory",
    ])
    .arg(state_dir)
    .args([
        "-ServerName",
        &config.server_name,
        "-AllowTermServiceRestart",
    ]);

    if config.allow_desktop {
        cmd.args(["-Desktop", "-WorkspaceDrag"]);
    }
    if config.allow_app_search {
        cmd.arg("-AllowAppSearch");
    }
    if config.allow_launch_by_path {
        cmd.arg("-AllowLaunchByPath");
    }
    if config.allow_app_audio {
        cmd.arg("-AllowAppAudio");
    }
    if config.allow_clipboard_exchange {
        cmd.arg("-AllowClipboardExchange");
    }
    if config.allow_passkey {
        cmd.arg("-AllowPasskey");
    }
    if let Some(tip) = resolve_tip_dll(protected_dir) {
        cmd.arg("-TextService").arg(&tip);
    }

    let output = cmd.output().context("启动虚拟屏独占会话失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = format_exclusive_start_failure(&run_dir, &stderr, &stdout);
        let provider_record = run_dir.join("provider-install.json");
        retire_provider_registrations(&pwsh, &scripts_dir, Some(&provider_record));
        bail!("{message}");
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| serde_json::json!({}));
    let control_record = parsed
        .get("control_record")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{}.control\\control.json", run_dir.display())));
    let run_id = parsed
        .pointer("/coordinator/run_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("exclusive")
        .to_owned();
    Ok((control_record, run_dir, run_id))
}

#[derive(Debug, PartialEq, Eq)]
enum ExclusiveRunEnd {
    Returned { takeover: bool },
    Failed(String),
}

fn open_controller_handle(run_dir: &Path) -> Option<OwnedHandle> {
    let bytes = fs::read(run_dir.join("journal.json")).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let pid = val.get("controller_pid")?.as_u64()? as u32;
    let created = val.get("controller_created_100ns")?.as_u64()?;
    open_checked_process(pid, created)
}

fn open_checked_process(pid: u32, expected_created_100ns: u64) -> Option<OwnedHandle> {
    if pid == 0 || expected_created_100ns == 0 {
        return None;
    }
    // SAFETY: query/synchronize access only; identity verified via creation timestamp.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
        .ok()?
    };
    let owned = OwnedHandle(handle);
    let (mut created, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: valid owned process handle and output FILETIME buffers.
    let ok = unsafe {
        GetProcessTimes(owned.0, &mut created, &mut exit, &mut kernel, &mut user).is_ok()
    };
    if !ok {
        return None;
    }
    let actual = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (actual == expected_created_100ns).then_some(owned)
}

fn journal_controller_alive(val: &serde_json::Value) -> bool {
    let Some(pid) = val
        .get("controller_pid")
        .and_then(serde_json::Value::as_u64)
    else {
        return true;
    };
    let Some(created) = val
        .get("controller_created_100ns")
        .and_then(serde_json::Value::as_u64)
    else {
        return true;
    };
    let Some(handle) = open_checked_process(pid as u32, created) else {
        return false;
    };
    // SAFETY: nonblocking wait on owned process handle.
    unsafe { WaitForSingleObject(handle.0, 0) == WAIT_TIMEOUT }
}

fn classify_exclusive_journal(
    val: &serde_json::Value,
    controller_alive: bool,
) -> Option<ExclusiveRunEnd> {
    let phase = val.get("phase").and_then(serde_json::Value::as_str)?;
    let takeover = val
        .get("local_takeover")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let console_restored = val
        .get("console_restored")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let failure = val
        .get("failure")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty());

    if phase == "Complete" {
        return Some(ExclusiveRunEnd::Returned {
            takeover: takeover || console_restored,
        });
    }
    if phase == "Pending" || failure.is_some() {
        let reason = failure
            .map(|s| format!("虚拟屏独占会话异常中断：{s}"))
            .unwrap_or_else(|| "虚拟屏独占会话未完成恢复".to_owned());
        return Some(ExclusiveRunEnd::Failed(reason));
    }
    if !controller_alive {
        return Some(ExclusiveRunEnd::Failed(
            "虚拟屏独占会话协调进程已意外退出".to_owned(),
        ));
    }
    None
}

fn inspect_exclusive_run_end(run_dir: &Path) -> Option<ExclusiveRunEnd> {
    let bytes = fs::read(run_dir.join("journal.json")).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let alive = journal_controller_alive(&val);
    classify_exclusive_journal(&val, alive)
}

fn run_supervisor_loop(config_root: &Path, stop_event: HANDLE) -> Result<()> {
    let protected_dir = config_root.join("protected");
    let scripts_dir = protected_dir.join("scripts");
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
    let mut paused_takeover = false;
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
                        paused_takeover = false;
                        last_error = None;
                        failed_exclusive_config = None;
                        next_retry_after = None;
                    }
                    ServiceAction::ReturnControl => {
                        if let Some(ActiveChild::Exclusive { control_record, .. }) = active.take() {
                            stop_exclusive_run(
                                &protected_dir,
                                &scripts_dir,
                                &control_record,
                                config.pwsh_path.as_deref(),
                            );
                            paused_takeover = true;
                        }
                    }
                    ServiceAction::DisconnectClients => {
                        let _ = fs::write(state_dir.join(DISCONNECT_CLIENTS_SIGNAL), b"disconnect");
                    }
                    ServiceAction::Restart => {
                        paused_takeover = false;
                        last_error = None;
                        failed_exclusive_config = None;
                        next_retry_after = None;
                        match active.take() {
                            Some(ActiveChild::Direct { process, .. }) => {
                                stop_direct_child(&state_dir, process);
                            }
                            Some(ActiveChild::Exclusive { control_record, .. }) => {
                                stop_exclusive_run(
                                    &protected_dir,
                                    &scripts_dir,
                                    &control_record,
                                    config.pwsh_path.as_deref(),
                                );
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
                    || *config_snapshot != config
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
            Some(ActiveChild::Exclusive {
                run_dir,
                config_snapshot,
                ..
            }) => {
                if !config.enabled
                    || config.mode != ServerMode::ExclusiveVirtual
                    || config_snapshot.listen_address != config.listen_address
                    || config_snapshot.allow_desktop != config.allow_desktop
                {
                    let ActiveChild::Exclusive { control_record, .. } = active.take().unwrap()
                    else {
                        unreachable!()
                    };
                    stop_exclusive_run(
                        &protected_dir,
                        &scripts_dir,
                        &control_record,
                        config.pwsh_path.as_deref(),
                    );
                } else if let Some(end) = inspect_exclusive_run_end(run_dir) {
                    let ActiveChild::Exclusive { control_record, .. } = active.take().unwrap()
                    else {
                        unreachable!()
                    };
                    stop_exclusive_run(
                        &protected_dir,
                        &scripts_dir,
                        &control_record,
                        config.pwsh_path.as_deref(),
                    );
                    match end {
                        ExclusiveRunEnd::Returned { takeover } => {
                            last_error = None;
                            if takeover && !config.auto_rearm_exclusive {
                                paused_takeover = true;
                            } else {
                                next_retry_after = Some(Instant::now() + Duration::from_secs(5));
                            }
                        }
                        ExclusiveRunEnd::Failed(reason) => {
                            last_error = Some(reason);
                            paused_takeover = false;
                            next_retry_after = Some(Instant::now() + Duration::from_secs(10));
                        }
                    }
                }
            }
            None => {}
        }

        if !config.enabled {
            paused_takeover = false;
            last_error = None;
            failed_exclusive_config = None;
            next_retry_after = None;
            status_publisher.publish(true, ServicePhase::Stopped, None, None, None);
        } else if active.is_none() {
            let retry_ready = next_retry_after.is_none_or(|at| Instant::now() >= at);
            match config.mode {
                ServerMode::DirectDesktop => {
                    paused_takeover = false;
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
                                    config_snapshot: config.clone(),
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
                    if paused_takeover {
                        status_publisher.publish(
                            true,
                            ServicePhase::PausedLocalTakeover,
                            Some(ServerMode::ExclusiveVirtual),
                            None,
                            None,
                        );
                    } else if failed_exclusive_config.is_some() {
                        // Stay latched in Error until config changes or user explicitly retries/re-arms.
                    } else if retry_ready {
                        status_publisher.publish(
                            true,
                            ServicePhase::ExclusiveStarting,
                            Some(ServerMode::ExclusiveVirtual),
                            None,
                            None,
                        );
                        match start_exclusive_run(&protected_dir, &state_dir, &config) {
                            Ok((control_record, run_dir, run_id)) => {
                                last_error = None;
                                failed_exclusive_config = None;
                                next_retry_after = None;
                                let run_watch = DirectoryWatch::start(&run_dir).ok();
                                if let Some(watch) = &run_watch {
                                    let mut run_rx = watch.receiver.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("anyremote-run-wake".into())
                                        .spawn(move || {
                                            if let Ok(rt) =
                                                tokio::runtime::Builder::new_current_thread()
                                                    .enable_all()
                                                    .build()
                                            {
                                                rt.block_on(async move {
                                                    while run_rx.changed().await.is_ok() {
                                                        // SAFETY: signal owned manual-reset service wake event.
                                                        let _ = unsafe {
                                                            SetEvent(HANDLE(wake_raw as *mut _))
                                                        };
                                                    }
                                                });
                                            }
                                        });
                                }
                                let controller_handle = open_controller_handle(&run_dir);
                                active = Some(ActiveChild::Exclusive {
                                    control_record,
                                    run_dir,
                                    run_id,
                                    config_snapshot: config.clone(),
                                    _run_watch: run_watch,
                                    controller_handle,
                                });
                            }
                            Err(error) => {
                                last_error = Some(error.to_string());
                                // Do not hammer TermService reloads on a bad password, ACL error, or missing driver;
                                // wait until the user updates config/credentials or clicks retry/re-arm.
                                paused_takeover = false;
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
                    Some(crate::uac_bridge::SupervisedHost::Direct {
                        pid: id.pid,
                        created_100ns: id.creation_time_100ns,
                        session_id: id.session.session_id,
                        user_sid: id.session.user_sid.clone(),
                    })
                }
                Some(ActiveChild::Exclusive { run_dir, .. }) => {
                    Some(crate::uac_bridge::SupervisedHost::Exclusive {
                        run_dir: run_dir.clone(),
                    })
                }
                None => None,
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
            Some(ActiveChild::Exclusive { run_id, .. }) => {
                status_publisher.publish(
                    true,
                    ServicePhase::ExclusiveReady,
                    Some(ServerMode::ExclusiveVirtual),
                    Some(run_id.clone()),
                    None,
                );
            }
            None if config.enabled && !paused_takeover => {
                status_publisher.publish(
                    true,
                    ServicePhase::Error,
                    Some(config.mode),
                    None,
                    last_error.clone(),
                );
            }
            _ => {}
        }

        let mut wait_handles = vec![stop_event, wake_event];
        match &active {
            Some(ActiveChild::Direct { process, .. }) => wait_handles.push(process.handle()),
            Some(ActiveChild::Exclusive {
                controller_handle: Some(handle),
                ..
            }) => wait_handles.push(handle.0),
            _ => {}
        }
        let timeout_ms = if let Some(at) = next_retry_after {
            at.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(100, 30_000) as u32
        } else {
            INFINITE
        };
        // SAFETY: wait on owned stop/wake events and optional child process handle.
        let _ = unsafe { WaitForMultipleObjects(&wait_handles, false, timeout_ms) };
    }

    if let Some(uac) = &uac_supervisor {
        uac.set_scope(None);
    }
    let final_config: ServerConfig = fs::read(state_dir.join(SERVER_CONFIG_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    match active.take() {
        Some(ActiveChild::Direct { process, .. }) => stop_direct_child(&state_dir, process),
        Some(ActiveChild::Exclusive { control_record, .. }) => {
            stop_exclusive_run(
                &protected_dir,
                &scripts_dir,
                &control_record,
                final_config.pwsh_path.as_deref(),
            );
        }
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
    fn classify_exclusive_journal_distinguishes_active_complete_pending_and_dead() {
        let active = serde_json::json!({
            "phase": "Active",
            "local_takeover": false,
            "console_restored": false,
            "failure": null
        });
        assert_eq!(classify_exclusive_journal(&active, true), None);
        assert!(matches!(
            classify_exclusive_journal(&active, false),
            Some(ExclusiveRunEnd::Failed(_))
        ));

        // Do not interrupt restore while coordinator is still actively restoring console.
        let restoring = serde_json::json!({
            "phase": "RestoringConsole",
            "local_takeover": false,
            "console_restored": false,
            "failure": null
        });
        assert_eq!(classify_exclusive_journal(&restoring, true), None);

        let complete = serde_json::json!({
            "phase": "Complete",
            "local_takeover": false,
            "console_restored": true,
            "failure": null
        });
        assert_eq!(
            classify_exclusive_journal(&complete, true),
            Some(ExclusiveRunEnd::Returned { takeover: true })
        );

        let pending_failure = serde_json::json!({
            "phase": "Pending",
            "local_takeover": false,
            "console_restored": false,
            "failure": "Access is denied. (0x80070005)"
        });
        assert!(matches!(
            classify_exclusive_journal(&pending_failure, false),
            Some(ExclusiveRunEnd::Failed(msg)) if msg.contains("0x80070005")
        ));
    }

    #[test]
    fn exclusive_failure_diagnostics_strip_ansi_and_extract_coordinator_stderr() {
        let stripped = strip_ansi_escapes("\u{1b}[31;1mException: \u{1b}[0mboom");
        assert_eq!(stripped, "Exception: boom");

        let base = std::env::temp_dir().join(format!(
            "anyremote-service-diag-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let run_dir = base.join("run-123");
        let control_dir = base.join("run-123.control");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&control_dir).unwrap();
        fs::write(
            control_dir.join("stderr.log"),
            "Error: configured credentials name a different session user\n",
        )
        .unwrap();
        let msg = format_exclusive_start_failure(
            &run_dir,
            "\u{1b}[31mCoordinator exited before agent_starting\u{1b}[0m",
            "",
        );
        assert!(msg.contains("configured credentials name a different session user"));
        assert!(!msg.contains('\u{1b}'));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn exclusive_failure_diagnostics_identify_rdp_protocol_tainted_session() {
        let base = std::env::temp_dir().join(format!(
            "anyremote-service-rdp-taint-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let run_dir = base.join("run-456");
        let logs_dir = run_dir.join("logs");
        let control_dir = base.join("run-456.control");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::create_dir_all(&control_dir).unwrap();
        fs::write(
            run_dir.join("connection.json"),
            r#"{"target_session_id":1}"#,
        )
        .unwrap();
        fs::write(
            control_dir.join("stderr.log"),
            "Error: provider startup rejected: ProviderDone\n",
        )
        .unwrap();
        fs::write(
            logs_dir.join("provider-events-99768.jsonl"),
            concat!(
                r#"{"callback":"Connection.EnhancedReconnect.Enabled","object_id":3,"pid":99768,"unix_ms":1,"session_id":null,"value":null}"#, "\n",
                r#"{"callback":"Connection.EnhancedReconnect.UserSid","object_id":3,"pid":99768,"unix_ms":2,"session_id":null,"value":null}"#, "\n",
                r#"{"callback":"Manager.NotifySessionStateChange","object_id":2,"pid":99768,"unix_ms":3,"session_id":8,"value":0}"#, "\n",
                r#"{"callback":"Connection.NotifySessionId.Rejected","object_id":3,"pid":99768,"unix_ms":4,"session_id":8,"value":-2147024891}"#, "\n",
                r#"{"callback":"Connection.Close","object_id":3,"pid":99768,"unix_ms":5,"session_id":null,"value":null}"#, "\n",
            ),
        )
        .unwrap();

        let msg = format_exclusive_start_failure(&run_dir, "", "");
        assert!(msg.contains("Session 1"));
        assert!(msg.contains("Session 8"));
        assert!(msg.contains("RDP"));
        assert!(msg.contains("当前桌面直连"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn exclusive_failure_diagnostics_identify_provider_credential_error() {
        let base = std::env::temp_dir().join(format!(
            "anyremote-service-cred-err-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let run_dir = base.join("run-789");
        let logs_dir = run_dir.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(
            logs_dir.join("provider-events-1234.jsonl"),
            r#"{"callback":"Controller.CredentialsFailed","object_id":3,"pid":1234,"unix_ms":1,"session_id":1,"value":-2147023570}"#,
        )
        .unwrap();

        let msg = format_exclusive_start_failure(&run_dir, "", "");
        assert!(msg.contains("凭据认证失败"));
        assert!(msg.contains("0x8007052E"));
        let _ = fs::remove_dir_all(&base);
    }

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
