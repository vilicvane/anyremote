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
        Foundation::{CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, HANDLE, HLOCAL, LUID, LocalFree},
        Security::{
            AdjustTokenPrivileges, Authorization::*, DACL_SECURITY_INFORMATION,
            LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
            SE_TAKE_OWNERSHIP_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
                RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegSetValueExW,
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
    pub enable_rds: bool,
}

/// Elevated one-shot installation/update of `C:\ProgramData\AnyRemote\Server`
/// and the `AnyRemoteServer` auto-start Windows Service.
pub fn setup_service(opts: SetupOptions) -> Result<()> {
    ensure!(
        opts.owner_sid.starts_with("S-1-5-"),
        "invalid owner SID: {}",
        opts.owner_sid
    );
    let root = &opts.config_root;
    let protected_dir = root.join("protected");
    let bin_dir = protected_dir.join("bin");
    let scripts_dir = protected_dir.join("scripts");
    let runs_dir = protected_dir.join("runs");
    let state_dir = root.join("state");

    let readonly_user_sddl = format!(
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;{})",
        opts.owner_sid
    );
    let readonly_leaf_sddl = format!(
        "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;{})",
        opts.owner_sid
    );
    let admin_only_leaf_sddl = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";
    let state_sddl = format!(
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{})",
        opts.owner_sid
    );

    create_protected_dir(root, &readonly_user_sddl)?;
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
        "anyremote_windows_text_service.dll",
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
            // SAFETY: request stop before updating binary/config if currently running.
            let _ = unsafe { ControlService(existing, SERVICE_CONTROL_STOP, &mut status) };
            std::thread::sleep(Duration::from_millis(400));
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
    },
}

fn find_pwsh() -> Option<PathBuf> {
    let standard = PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
    if standard.is_file() {
        return Some(standard);
    }
    Command::new("pwsh.exe")
        .arg("-Version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("pwsh.exe"))
}

fn publish_service_status(
    state_dir: &Path,
    running: bool,
    phase: ServicePhase,
    active_mode: Option<ServerMode>,
    run_id: Option<String>,
    last_error: Option<String>,
) {
    let _ = write_json_atomic(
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
    );
}

fn stop_direct_child(state_dir: &Path, child: Process) {
    let _ = fs::write(state_dir.join(STOP_HOST_SIGNAL), b"stop");
    let _ = child.wait(Duration::from_secs(5));
    let _ = fs::remove_file(state_dir.join(STOP_HOST_SIGNAL));
}

fn stop_exclusive_run(scripts_dir: &Path, control_record: &Path) {
    let invoke = scripts_dir.join("Invoke-WindowsSession.ps1");
    if let Some(pwsh) = find_pwsh()
        && invoke.is_file()
        && control_record.is_file()
    {
        let _ = Command::new(&pwsh)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&invoke)
            .args(["-Action", "Return", "-ControlRecord"])
            .arg(control_record)
            .output();
        let _ = Command::new(&pwsh)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&invoke)
            .args(["-Action", "Stop", "-ControlRecord"])
            .arg(control_record)
            .output();
    }
}

fn find_owner_console_session(owner_sid: Option<&str>) -> Result<Session> {
    for snap in anyremote_windows_session::enumerate()? {
        if let Ok(session) = Session::open(snap.session_id)
            && let Ok(live) = session.read()
            && live.is_console()
            && owner_sid.is_none_or(|sid| session.identity().user_sid.eq_ignore_ascii_case(sid))
        {
            return Ok(session);
        }
    }
    bail!("未找到当前登录的本地控制台用户会话")
}

fn start_direct_host(
    protected_dir: &Path,
    state_dir: &Path,
    config: &ServerConfig,
) -> Result<Process> {
    let session = find_owner_console_session(config.owner_sid.as_deref())?;
    let host_exe = protected_dir.join("bin").join("anyremote-windows-host.exe");
    ensure!(
        host_exe.is_file(),
        "缺少受保护的 anyremote-windows-host.exe"
    );
    let mut launch = LaunchOptions::new(host_exe);
    launch.create_no_window = true;
    launch.token_policy = TokenPolicy::RequireNonElevated;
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
    let tip = protected_dir
        .join("bin")
        .join("anyremote_windows_text_service.dll");
    if tip.is_file() {
        launch.args.extend(["--text-service".into(), tip.into()]);
    }
    Ok(session.launch(&launch)?)
}

fn start_exclusive_run(
    protected_dir: &Path,
    state_dir: &Path,
    config: &ServerConfig,
) -> Result<(PathBuf, PathBuf, String)> {
    let pwsh = find_pwsh().context("虚拟屏独占模式需要安装 PowerShell 7 (pwsh.exe)")?;
    let start_script = protected_dir
        .join("scripts")
        .join("Start-WindowsSession.ps1");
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
    let session = find_owner_console_session(config.owner_sid.as_deref())?;
    let session_id = session.identity().session_id;
    let run_dir = protected_dir
        .join("runs")
        .join(format!("run-{}", unix_now_ms()));

    let mut cmd = Command::new(pwsh);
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
    let tip = bin_dir.join("anyremote_windows_text_service.dll");
    if tip.is_file() {
        cmd.arg("-TextService").arg(&tip);
    }

    let output = cmd.output().context("启动虚拟屏独占会话失败")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("启动虚拟屏独占会话失败：{detail}");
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

fn exclusive_run_ended_or_taken_over(run_dir: &Path) -> Option<bool> {
    let bytes = fs::read(run_dir.join("journal.json")).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let phase = val.get("phase").and_then(serde_json::Value::as_str)?;
    let takeover = val
        .get("local_takeover")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let console_restored = val
        .get("console_restored")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if matches!(phase, "Complete" | "RestoringConsole" | "Returning")
        || takeover
        || console_restored
    {
        Some(takeover || console_restored)
    } else {
        None
    }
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

    let mut active: Option<ActiveChild> = None;
    let mut paused_takeover = false;
    let mut last_error: Option<String> = None;
    let mut last_cmd_id = 0u64;
    let mut next_retry_after: Option<Instant> = None;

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
                        next_retry_after = None;
                    }
                    ServiceAction::ReturnControl => {
                        if let Some(ActiveChild::Exclusive { control_record, .. }) = active.take() {
                            stop_exclusive_run(&scripts_dir, &control_record);
                            paused_takeover = true;
                        }
                    }
                    ServiceAction::DisconnectClients => {
                        let _ = fs::write(state_dir.join(DISCONNECT_CLIENTS_SIGNAL), b"disconnect");
                    }
                    ServiceAction::Restart => {
                        paused_takeover = false;
                        last_error = None;
                        next_retry_after = None;
                        match active.take() {
                            Some(ActiveChild::Direct { process, .. }) => {
                                stop_direct_child(&state_dir, process);
                            }
                            Some(ActiveChild::Exclusive { control_record, .. }) => {
                                stop_exclusive_run(&scripts_dir, &control_record);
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
                    stop_exclusive_run(&scripts_dir, &control_record);
                } else if let Some(was_takeover) = exclusive_run_ended_or_taken_over(run_dir) {
                    let ActiveChild::Exclusive { control_record, .. } = active.take().unwrap()
                    else {
                        unreachable!()
                    };
                    stop_exclusive_run(&scripts_dir, &control_record);
                    if was_takeover && !config.auto_rearm_exclusive {
                        paused_takeover = true;
                    } else {
                        next_retry_after = Some(Instant::now() + Duration::from_secs(5));
                    }
                }
            }
            None => {}
        }

        if !config.enabled {
            paused_takeover = false;
            last_error = None;
            next_retry_after = None;
            publish_service_status(&state_dir, true, ServicePhase::Stopped, None, None, None);
        } else if active.is_none() {
            let retry_ready = next_retry_after.is_none_or(|at| Instant::now() >= at);
            match config.mode {
                ServerMode::DirectDesktop => {
                    paused_takeover = false;
                    if retry_ready {
                        publish_service_status(
                            &state_dir,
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
                    if paused_takeover {
                        publish_service_status(
                            &state_dir,
                            true,
                            ServicePhase::PausedLocalTakeover,
                            Some(ServerMode::ExclusiveVirtual),
                            None,
                            None,
                        );
                    } else if retry_ready {
                        publish_service_status(
                            &state_dir,
                            true,
                            ServicePhase::ExclusiveStarting,
                            Some(ServerMode::ExclusiveVirtual),
                            None,
                            None,
                        );
                        match start_exclusive_run(&protected_dir, &state_dir, &config) {
                            Ok((control_record, run_dir, run_id)) => {
                                last_error = None;
                                next_retry_after = None;
                                active = Some(ActiveChild::Exclusive {
                                    control_record,
                                    run_dir,
                                    run_id,
                                    config_snapshot: config.clone(),
                                });
                            }
                            Err(error) => {
                                last_error = Some(error.to_string());
                                // Do not hammer TermService reloads on a bad password or missing driver;
                                // pause until the user updates config or clicks re-arm/restart.
                                paused_takeover = false;
                                next_retry_after = Some(Instant::now() + Duration::from_secs(30));
                            }
                        }
                    }
                }
            }
        }

        match &active {
            Some(ActiveChild::Direct { .. }) => publish_service_status(
                &state_dir,
                true,
                ServicePhase::DirectRunning,
                Some(ServerMode::DirectDesktop),
                None,
                None,
            ),
            Some(ActiveChild::Exclusive { run_id, .. }) => publish_service_status(
                &state_dir,
                true,
                ServicePhase::ExclusiveReady,
                Some(ServerMode::ExclusiveVirtual),
                Some(run_id.clone()),
                None,
            ),
            None if config.enabled && !paused_takeover => publish_service_status(
                &state_dir,
                true,
                ServicePhase::Error,
                Some(config.mode),
                None,
                last_error.clone(),
            ),
            _ => {}
        }

        let mut wait_handles = vec![stop_event, wake_event];
        if let Some(ActiveChild::Direct { process, .. }) = &active {
            wait_handles.push(process.handle());
        }
        let timeout_ms = if matches!(active, Some(ActiveChild::Exclusive { .. })) {
            1500
        } else if let Some(at) = next_retry_after {
            at.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(100, 30_000) as u32
        } else {
            INFINITE
        };
        // SAFETY: wait on owned stop/wake events and optional child process handle.
        let _ = unsafe { WaitForMultipleObjects(&wait_handles, false, timeout_ms) };
    }

    match active.take() {
        Some(ActiveChild::Direct { process, .. }) => stop_direct_child(&state_dir, process),
        Some(ActiveChild::Exclusive { control_record, .. }) => {
            stop_exclusive_run(&scripts_dir, &control_record);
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
