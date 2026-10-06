#![windows_subsystem = "windows"]

//! Temporary, explicitly elevated secure-desktop experiment. No network endpoint.
//! The SYSTEM helper can only inspect consent UI and apply a caller-confirmed
//! cancel or details inspection to a specific foreground consent PID. An explicit
//! bootstrap option also permits approval of the protected fixed diagnostic only.
//! It cannot run arbitrary commands or approve caller-supplied executables.

#[path = "../desktop_capture.rs"]
mod desktop_capture;
#[path = "../secure_desktop.rs"]
mod secure_desktop;
#[path = "../session.rs"]
#[allow(dead_code)]
mod session;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    fs,
    io::Read,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, HLOCAL, LUID, LocalFree,
            WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            *,
        },
        Storage::FileSystem::{
            CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_READ,
        },
        System::{
            RemoteDesktop::{
                WTS_CURRENT_SERVER_HANDLE, WTSConnectState, WTSFreeMemory,
                WTSQuerySessionInformationW,
            },
            Services::*,
            Threading::*,
        },
        UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
    },
    core::{PCWSTR, PWSTR, w},
};

#[derive(Parser)]
#[command(about = "Temporary SYSTEM helper for an explicitly authorized UAC experiment")]
struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Must be elevated by the user. Starts an ephemeral LocalSystem service.
    Bootstrap {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        session: u32,
        #[arg(long, default_value_t = 240)]
        seconds: u64,
        #[arg(long)]
        target_sha256: String,
        /// Permit only the staged, hash-verified diagnostic target's Yes button.
        #[arg(long)]
        allow_fixed_probe_approval: bool,
    },
    /// Internal SCM entrypoint, launched only by Bootstrap.
    Service {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        inbox: PathBuf,
        #[arg(long)]
        session: u32,
        #[arg(long)]
        seconds: u64,
        #[arg(long)]
        name: String,
    },
    /// Internal helper, launched with this service's SYSTEM token in the target session.
    Helper {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        inbox: PathBuf,
        #[arg(long)]
        session: u32,
        #[arg(long)]
        seconds: u64,
    },
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn path_text(path: &Path) -> Result<String> {
    let text = path.to_str().context("path is not Unicode")?;
    ensure!(
        !text.chars().any(|c| matches!(c, '\0' | '"' | '\r' | '\n')),
        "invalid path characters"
    );
    Ok(text.to_string())
}
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    for attempt in 0..5 {
        match fs::rename(&temp, path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt == 4 => {
                return Err(e).with_context(|| format!("publish {}", path.display()));
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    unreachable!()
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct ScHandle(SC_HANDLE);
impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}
struct DeleteOnDrop(SC_HANDLE);
impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteService(self.0);
        }
    }
}
struct TerminateOnDrop(HANDLE);
impl Drop for TerminateOnDrop {
    fn drop(&mut self) {
        unsafe {
            if WaitForSingleObject(self.0, 0) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(self.0, 124);
                let _ = WaitForSingleObject(self.0, 2000);
            }
        }
    }
}

fn process_token(access: TOKEN_ACCESS_MASK) -> Result<Handle> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }?;
    Ok(Handle(token))
}
fn is_system() -> Result<bool> {
    let token = process_token(TOKEN_QUERY)?;
    let mut needed = 0;
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut needed);
    }
    ensure!(needed > 0, "TokenUser size unavailable");
    let mut storage = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        Ok(IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool())
    }
}
fn enable_privilege(token: HANDLE, name: PCWSTR) -> Result<()> {
    let mut luid = LUID::default();
    unsafe {
        LookupPrivilegeValueW(None, name, &mut luid)?;
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None)?;
        ensure!(
            GetLastError() != ERROR_NOT_ALL_ASSIGNED,
            "requested privilege is not held by process"
        );
    }
    Ok(())
}

fn protected_stage() -> Result<PathBuf> {
    let base = std::env::var_os("ProgramData").context("ProgramData missing")?;
    let path = PathBuf::from(base).join(format!(
        "AnyRemoteUacProbe-{}-{}",
        std::process::id(),
        now_ms()
    ));
    ensure!(!path.exists(), "staging path already exists");
    let name = wide(&path_text(&path)?);
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let created = CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&attributes));
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        created.context("create SYSTEM/Administrators-only staging directory")?;
    }
    Ok(path)
}

fn own_by_system(path: &Path) -> Result<()> {
    let path = wide(&path_text(path)?);
    unsafe {
        let mut sid = PSID::default();
        ConvertStringSidToSidW(w!("S-1-5-18"), &mut sid)?;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;BU)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let (mut present, mut defaulted) = (false.into(), false.into());
        let mut dacl = std::ptr::null_mut();
        GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)?;
        let result = SetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(sid),
            None,
            Some(dacl),
            None,
        );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        let _ = LocalFree(Some(HLOCAL(sid.0)));
        result.ok()?;
    }
    Ok(())
}

fn bootstrap(
    inbox: &Path,
    target_session: u32,
    seconds: u64,
    target_sha256: &str,
    allow_fixed_probe_approval: bool,
) -> Result<()> {
    ensure!((30..=300).contains(&seconds), "seconds must be 30..300");
    let snapshot = session::snapshot();
    ensure!(
        snapshot["process_token"]["elevated"] == true,
        "Bootstrap needs explicit administrator elevation"
    );
    require_active_session(target_session)?;
    ensure!(
        inbox.is_dir(),
        "create the experiment inbox directory before elevation"
    );
    ensure!(
        fs::read_dir(inbox)?.next().is_none(),
        "bootstrap requires a new, empty experiment inbox"
    );
    let inbox = fs::canonicalize(inbox)?;
    ensure!(
        target_sha256.len() == 64 && target_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected target SHA256 missing or invalid"
    );
    let elevated_token = process_token(TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)?;
    enable_privilege(elevated_token.0, SE_RESTORE_NAME)
        .context("enable setting SYSTEM ownership on staging files")?;
    let stage = protected_stage()?;
    let out = stage.clone();
    let executable = stage.join("anyremote-uac.exe");
    let service_name = format!("AnyRemoteUacProbe-{}-{}", std::process::id(), now_ms());
    let mut report = json!({"started_unix_ms":now_ms(),"service_name":service_name,"target_session":target_session,
        "maximum_seconds":seconds,"protected_stage":stage,"inbox":inbox,"environment":snapshot,"service_marked_for_deletion":false,"expected_target_sha256":target_sha256,"allow_fixed_probe_approval":allow_fixed_probe_approval});
    write_json(&out.join("bootstrap.json"), &report)?;
    let outcome = (|| -> Result<()> {
        fs::copy(std::env::current_exe()?, &executable)
            .context("stage the exact probe executable")?;
        own_by_system(&executable)?;
        let target = stage.join("anyremote-uac-target.exe");
        fs::copy(
            std::env::current_exe()?.with_file_name("anyremote-uac-target.exe"),
            &target,
        )?;
        own_by_system(&target)?;
        let digest = format!("{:x}", Sha256::digest(fs::read(&target)?));
        ensure!(
            digest.eq_ignore_ascii_case(target_sha256),
            "protected target SHA256 differs from the pre-elevation expected hash"
        );
        report["verified_target_sha256"] = json!(digest);
        let command = format!(
            "\"{}\" service --out \"{}\" --inbox \"{}\" --session {target_session} --seconds {seconds} --name {service_name}",
            path_text(&executable)?,
            path_text(&out)?,
            path_text(&inbox)?
        );
        let command = wide(&command);
        let name = wide(&service_name);
        let manager = ScHandle(unsafe {
            OpenSCManagerW(None, None, SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT)
        }?);
        let service = ScHandle(
            unsafe {
                CreateServiceW(
                    manager.0,
                    PCWSTR(name.as_ptr()),
                    PCWSTR(name.as_ptr()),
                    SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_STOP | 0x0001_0000,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_DEMAND_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(command.as_ptr()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .context("create temporary LocalSystem service")?,
        );
        let _delete = DeleteOnDrop(service.0);
        unsafe { StartServiceW(service.0, None) }.context("start temporary service")?;
        report["service_started"] = json!(true);
        // Deletion is marked while running, so it cannot become a persistent
        // service if the bootstrap exits unexpectedly. SCM removes it on stop.
        unsafe { DeleteService(service.0) }.context("mark running service for deletion")?;
        report["service_marked_for_deletion"] = json!(true);
        write_json(&out.join("bootstrap.json"), &report)?;
        let deadline = Instant::now() + Duration::from_secs(seconds + 20);
        loop {
            let mut status = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0;
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                    size_of::<SERVICE_STATUS_PROCESS>(),
                )
            };
            unsafe {
                QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed)
            }?;
            if status.dwCurrentState == SERVICE_STOPPED {
                report["service_exit_code"] = json!(status.dwWin32ExitCode);
                report["service_stopped"] = json!(true);
                ensure!(
                    status.dwWin32ExitCode == 0,
                    "service ended with failure code {}",
                    status.dwWin32ExitCode
                );
                break;
            }
            if Instant::now() >= deadline {
                let mut status = SERVICE_STATUS::default();
                unsafe {
                    let _ = ControlService(service.0, SERVICE_CONTROL_STOP, &mut status);
                }
                bail!("service exceeded bootstrap deadline; stop requested");
            }
            thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    })();
    if let Err(error) = &outcome {
        report["error"] = json!(format!("{error:#}"));
    }
    if report["service_started"] == true && report["service_stopped"] != true {
        report["cleanup_deferred"] =
            json!("service stop has not been confirmed; protected evidence retained");
        report["finished_unix_ms"] = json!(now_ms());
        write_json(&out.join("bootstrap.json"), &report)?;
        return outcome;
    }
    // Remove executable images after SCM and the helper have stopped. Keep evidence
    // readable until the unprivileged caller confirms it has exported the files.
    for file in [&executable, &stage.join("anyremote-uac-target.exe")] {
        let deadline = Instant::now() + Duration::from_secs(5);
        while file.exists() {
            if fs::remove_file(file).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let target_result = stage.join("target-result.json");
    if target_result.exists() {
        report["target_result"] = serde_json::from_slice(&fs::read(&target_result)?)?;
        fs::remove_file(target_result)?;
    }
    report["finished_unix_ms"] = json!(now_ms());
    write_json(&out.join("bootstrap.json"), &report)?;
    let export_deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < export_deadline && !inbox.join("exported").exists() {
        thread::sleep(Duration::from_millis(200));
    }
    if inbox.join("exported").exists() {
        let resolved = fs::canonicalize(&stage)?;
        let program_data = fs::canonicalize(PathBuf::from(
            std::env::var_os("ProgramData").context("ProgramData missing")?,
        ))?;
        ensure!(
            resolved.parent() == Some(program_data.as_path())
                && resolved.file_name() == stage.file_name(),
            "cleanup target escaped the created staging directory"
        );
        ensure!(
            stage
                .file_name()
                .is_some_and(|s| s.to_string_lossy().starts_with("AnyRemoteUacProbe-")),
            "invalid staging cleanup name"
        );
        fs::remove_dir_all(&resolved)
            .context("remove verified exported experiment staging directory")?;
    }
    outcome
}

// A selected APP may live in an active remote-protocol session while the
// physical console is the lock screen. Never redirect its UAC to that console.
// The administrator explicitly supplies the session; the helper independently
// validates its token, actual session, input desktop, lock state and consent PID.
fn require_active_session(id: u32) -> Result<()> {
    ensure!(
        id > 0 && id != u32::MAX,
        "Explicit nonzero UAC session required"
    );
    let mut data = PWSTR::null();
    let mut bytes = 0;
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            id,
            WTSConnectState,
            &mut data,
            &mut bytes,
        )?;
        let active =
            bytes == 4 && !data.is_null() && std::ptr::read_unaligned(data.0.cast::<u32>()) == 0;
        WTSFreeMemory(data.0.cast());
        ensure!(active, "Selected UAC session is not active");
    }
    Ok(())
}

#[derive(Clone)]
struct ServiceConfig {
    out: PathBuf,
    inbox: PathBuf,
    session: u32,
    seconds: u64,
    name: String,
}
static SERVICE_CONFIG: OnceLock<ServiceConfig> = OnceLock::new();
static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
unsafe extern "system" fn control_handler(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    if control == SERVICE_CONTROL_STOP {
        SERVICE_STOP_REQUESTED.store(true, Ordering::Release);
    }
    0
}
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(config) = SERVICE_CONFIG.get() else {
        return;
    };
    let name = wide(&config.name);
    let handle = match unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control_handler), None)
    } {
        Ok(h) => h,
        Err(_) => return,
    };
    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_RUNNING,
        dwControlsAccepted: SERVICE_ACCEPT_STOP,
        ..Default::default()
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
    let result = spawn_helper(config);
    let report = match &result {
        Ok(value) => value.clone(),
        Err(e) => json!({"error":format!("{e:#}"),"environment":session::snapshot()}),
    };
    let _ = write_json(&config.out.join("service-result.json"), &report);
    status.dwCurrentState = SERVICE_STOPPED;
    status.dwControlsAccepted = 0;
    status.dwWin32ExitCode = if result.is_ok() { 0 } else { 1 };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}
fn service(config: ServiceConfig) -> Result<()> {
    ensure!(is_system()?, "service entrypoint requires LocalSystem");
    ensure!(
        config.name.starts_with("AnyRemoteUacProbe-"),
        "invalid experiment service name"
    );
    let name = wide(&config.name);
    SERVICE_CONFIG
        .set(config)
        .map_err(|_| anyhow::anyhow!("service already initialized"))?;
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr().cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context("connect to SCM")
}

fn spawn_helper(config: &ServiceConfig) -> Result<Value> {
    ensure!(
        (30..=300).contains(&config.seconds),
        "invalid helper deadline"
    );
    require_active_session(config.session)?;
    let token = process_token(TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_PRIVILEGES)?;
    enable_privilege(token.0, SE_TCB_NAME).context("enable service SeTcbPrivilege")?;
    enable_privilege(token.0, SE_ASSIGNPRIMARYTOKEN_NAME)?;
    enable_privilege(token.0, SE_INCREASE_QUOTA_NAME)?;
    let mut duplicate = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut duplicate,
        )
    }?;
    let primary = Handle(duplicate);
    unsafe {
        SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&config.session as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    }
    .context("set SYSTEM token target session")?;
    let executable = std::env::current_exe()?;
    let executable_wide = wide(&path_text(&executable)?);
    let mut command = wide(&format!(
        "\"{}\" helper --out \"{}\" --inbox \"{}\" --session {} --seconds {}",
        path_text(&executable)?,
        path_text(&config.out)?,
        path_text(&config.inbox)?,
        config.session,
        config.seconds
    ));
    let mut desktop = wide("WinSta0\\Winlogon");
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut child = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessAsUserW(
            Some(primary.0),
            PCWSTR(executable_wide.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            None,
            &startup,
            &mut child,
        )
    }
    .context("launch SYSTEM helper on target Winlogon desktop")?;
    let process = Handle(child.hProcess);
    let _terminate = TerminateOnDrop(process.0);
    let _thread = Handle(child.hThread);
    write_json(
        &config.out.join("service-child.json"),
        &json!({"pid":child.dwProcessId,"target_session":config.session,"service_environment":session::snapshot()}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(config.seconds + 5);
    let mut terminated = false;
    loop {
        if unsafe { WaitForSingleObject(process.0, 100) } == WAIT_OBJECT_0 {
            break;
        }
        if SERVICE_STOP_REQUESTED.load(Ordering::Acquire) || Instant::now() >= deadline {
            unsafe { TerminateProcess(process.0, 124) }?;
            let _ = unsafe { WaitForSingleObject(process.0, 2000) };
            terminated = true;
            break;
        }
    }
    let mut code = 0;
    unsafe { GetExitCodeProcess(process.0, &mut code) }?;
    ensure!(
        !terminated && code == 0,
        "helper failed: exit_code={code}, terminated={terminated}"
    );
    Ok(
        json!({"helper_pid":child.dwProcessId,"helper_exit_code":code,"terminated_at_deadline_or_stop":terminated,"finished_unix_ms":now_ms()}),
    )
}

// The permission and expected hash come only from the protected bootstrap report,
// never the unprivileged command inbox. Hold the file without write/delete sharing
// across request-identity validation and the one click.
fn fixed_approval_target(out: &Path) -> Result<(fs::File, PathBuf, String)> {
    let report: Value = serde_json::from_slice(&fs::read(out.join("bootstrap.json"))?)?;
    ensure!(
        report["allow_fixed_probe_approval"] == true,
        "this bootstrap did not permit fixed-probe approval"
    );
    let expected_hash = report["verified_target_sha256"]
        .as_str()
        .context("protected target hash unavailable")?;
    ensure!(
        expected_hash.len() == 64 && expected_hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid protected target hash"
    );
    let stage = fs::canonicalize(out)?;
    let program_data = fs::canonicalize(PathBuf::from(
        std::env::var_os("ProgramData").context("ProgramData missing")?,
    ))?;
    ensure!(
        stage.parent() == Some(program_data.as_path())
            && stage
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("AnyRemoteUacProbe-")),
        "approval target is outside the experiment stage"
    );
    let target = out.join("anyremote-uac-target.exe");
    ensure!(
        fs::canonicalize(&target)?.parent() == Some(stage.as_path()),
        "approval target escaped the stage"
    );
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&target)
        .context("lock fixed probe against writing and replacement")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "fixed probe is not a regular executable"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        digest.eq_ignore_ascii_case(expected_hash),
        "fixed probe no longer matches the protected hash"
    );
    Ok((file, target, digest))
}

const PROMPT_OBSERVATION_WINDOW: Duration = Duration::from_secs(45);
const PROMPT_RETRY_INTERVAL: Duration = Duration::from_millis(750);
const MAX_PROMPT_ATTEMPTS: u32 = 45;

struct PromptObservation {
    first_seen: Instant,
    next_attempt: Instant,
    attempts: u32,
    ready: bool,
}

impl PromptObservation {
    fn new(now: Instant) -> Self {
        Self {
            first_seen: now,
            next_attempt: now,
            attempts: 0,
            ready: false,
        }
    }

    fn begin_attempt(&mut self, now: Instant) -> Option<u32> {
        if self.ready
            || self.attempts >= MAX_PROMPT_ATTEMPTS
            || now.saturating_duration_since(self.first_seen) >= PROMPT_OBSERVATION_WINDOW
            || now < self.next_attempt
        {
            return None;
        }
        self.attempts += 1;
        self.next_attempt = now + PROMPT_RETRY_INTERVAL;
        Some(self.attempts)
    }

    fn evidence(&self, now: Instant) -> Value {
        let elapsed = now.saturating_duration_since(self.first_seen);
        json!({
            "attempts":self.attempts,"ready":self.ready,"elapsed_ms":elapsed.as_millis(),
            "maximum_attempts":MAX_PROMPT_ATTEMPTS,
            "observation_window_ms":PROMPT_OBSERVATION_WINDOW.as_millis(),
            "minimum_retry_interval_ms":PROMPT_RETRY_INTERVAL.as_millis(),
            "retry_budget_exhausted":!self.ready &&
                (self.attempts >= MAX_PROMPT_ATTEMPTS || elapsed >= PROMPT_OBSERVATION_WINDOW),
        })
    }
}

// This only classifies the result of consent_uia, whose existing SYSTEM,
// desktop, session, foreground and trusted-image checks remain mandatory on
// every attempt. A complete but still empty dialog is not ready for selection.
fn prompt_uia_ready(uia: &Value, expected_pid: u32) -> bool {
    fn program_names<'a>(node: &'a Value, names: &mut Vec<&'a str>) {
        if node["automation_id"] == "ProgramName" {
            names.push(node["name"].as_str().unwrap_or(""));
        }
        if let Some(children) = node["children"].as_array() {
            for child in children {
                program_names(child, names);
            }
        }
    }
    if uia.get("error").is_some()
        || uia["complete"] != true
        || uia["truncated"] != false
        || uia["error_count"] != 0
        || uia["expected_pid"] != expected_pid
        || uia["root"]["process_id"] != expected_pid
        || !uia["root_hwnd"].as_u64().is_some_and(|hwnd| hwnd != 0)
    {
        return false;
    }
    let mut names = Vec::new();
    program_names(&uia["root"], &mut names);
    names.len() == 1 && !names[0].trim().is_empty()
}

fn prompt_observation_evidence(observations: &BTreeMap<u32, PromptObservation>) -> Value {
    let now = Instant::now();
    Value::Array(
        observations
            .iter()
            .map(|(pid, observation)| {
                json!({"expected_consent_pid":pid,"observation":observation.evidence(now)})
            })
            .collect(),
    )
}

fn helper(out: &Path, inbox: &Path, target_session: u32, seconds: u64) -> Result<()> {
    ensure!((30..=300).contains(&seconds), "invalid helper deadline");
    ensure!(is_system()?, "helper must run as LocalSystem");
    let environment = session::snapshot();
    ensure!(
        environment["process_session"]["id"].as_u64() == Some(u64::from(target_session)),
        "helper is in the wrong session"
    );
    ensure!(
        environment["thread_desktop"]["name"] == "Winlogon",
        "helper must start on Winlogon"
    );
    ensure!(
        environment["process_token"]["integrity"]["name"] == "system",
        "helper must have system integrity"
    );
    write_json(
        &out.join("helper-ready.json"),
        &json!({"ready":true,"environment":environment,"started_unix_ms":now_ms(),"maximum_seconds":seconds}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut captured = BTreeSet::new();
    let mut observations = BTreeMap::new();
    let mut acted = BTreeSet::new();
    let mut command_index = 0;
    while Instant::now() < deadline && !inbox.join("stop").exists() {
        let environment = session::snapshot();
        let eligible = environment["process_session"]["lock"]["locked"] == false
            && environment["input_desktop"]["name"] == "Winlogon";
        let inspection = if eligible {
            match secure_desktop::inspect() {
                Ok(value) => value,
                Err(error) => json!({"error":format!("{error:#}")}),
            }
        } else {
            Value::Null
        };
        write_json(
            &out.join("helper-state.json"),
            &json!({"unix_ms":now_ms(),"environment":environment,"inspection":inspection,
                "prompt_observations":prompt_observation_evidence(&observations)}),
        )?;
        // The caller starts a bounded watcher before creating the agreed test prompt.
        if eligible && let Some(rows) = inspection.get("windows").and_then(Value::as_array) {
            for window in rows {
                let Some(pid) = window
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                else {
                    continue;
                };
                let image = window
                    .get("process_image")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if image.to_ascii_lowercase().ends_with("\\consent.exe") {
                    if Instant::now() >= deadline || inbox.join("stop").exists() {
                        break;
                    }
                    let observation = observations
                        .entry(pid)
                        .or_insert_with(|| PromptObservation::new(Instant::now()));
                    let Some(attempt) = observation.begin_attempt(Instant::now()) else {
                        continue;
                    };
                    let directory = out.join(format!("consent-{pid}"));
                    if attempt == 1 {
                        fs::create_dir(&directory)?;
                    }
                    let uia = match secure_desktop::consent_uia(pid) {
                        Ok(value) => value,
                        Err(error) => json!({"error":format!("{error:#}")}),
                    };
                    let ready = prompt_uia_ready(&uia, pid);
                    let capture = if ready {
                        match desktop_capture::capture_pngs(&directory) {
                            Ok(value) => value,
                            Err(error) => json!({"error":format!("{error:#}")}),
                        }
                    } else {
                        json!({"skipped":"consent identity, foreground, or complete UIA dialog is not ready"})
                    };
                    observation.ready = ready;
                    let evidence = json!({"unix_ms":now_ms(),"inspection":inspection,
                        "capture":capture,"uia":uia,"expected_consent_pid":pid,
                        "observation":observation.evidence(Instant::now()),
                        "attempt_number":attempt,"actions_performed":false});
                    // Retain every failed attempt before replacing the summary
                    // consumed by the 45-second wrapper watcher.
                    write_json(
                        &directory.join(format!("prompt-attempt-{attempt:02}.json")),
                        &evidence,
                    )?;
                    write_json(&directory.join("prompt.json"), &evidence)?;
                    if ready {
                        captured.insert(pid);
                    }
                }
            }
        }
        let command_path = inbox.join("command.json");
        if command_path.exists() {
            let text = fs::read(&command_path)?;
            let command: Value = serde_json::from_slice(&text)?;
            fs::remove_file(&command_path)?;
            write_json(
                &out.join(format!("command-{command_index:02}.json")),
                &command,
            )?;
            let result = (|| -> Result<Value> {
                ensure!(
                    eligible,
                    "input desktop is not an unlocked Winlogon desktop"
                );
                let pid = u32::try_from(
                    command["expected_pid"]
                        .as_u64()
                        .context("expected_pid missing")?,
                )?;
                ensure!(
                    captured.contains(&pid),
                    "the specified consent PID has no captured evidence"
                );
                ensure!(
                    acted.insert(pid),
                    "an action has already been attempted for this consent PID"
                );
                match command["action"].as_str() {
                    Some("cancel") => secure_desktop::cancel_consent(pid),
                    Some("inspect_then_cancel") => {
                        let details = match secure_desktop::expand_consent_details(pid) {
                            Ok(value) => value,
                            Err(error) => json!({"error":format!("{error:#}")}),
                        };
                        // Keep evidence before cancelling; a failed inspection never
                        // skips the single guarded Escape attempt below.
                        let directory = out.join(format!("consent-{pid}")).join("expanded");
                        let captured = (|| -> Result<Value> {
                            ensure!(
                                details.get("error").is_none(),
                                "details inspection failed; skipping extra capture"
                            );
                            secure_desktop::consent_uia(pid)
                                .context("revalidate consent before extra capture")?;
                            fs::create_dir(&directory)?;
                            desktop_capture::capture_pngs(&directory)
                        })();
                        let capture = match captured {
                            Ok(value) => value,
                            Err(error) => json!({"error":format!("{error:#}")}),
                        };
                        let cancel = secure_desktop::cancel_consent(pid);
                        Ok(
                            json!({"details":details,"capture":capture,"cancel":match cancel {
                                Ok(value) => json!({"success":value["all_events_inserted"] == true,"result":value}),
                                Err(error) => json!({"success":false,"error":format!("{error:#}")}),
                            }}),
                        )
                    }
                    Some("approve_fixed_probe") => {
                        let (target_file, target, digest) = fixed_approval_target(out)?;
                        let details = secure_desktop::expand_consent_details(pid)?;
                        ensure!(
                            details["details_link_text_changed"] == true,
                            "probe details did not expand; approval refused"
                        );
                        let directory = out.join(format!("consent-{pid}")).join("expanded");
                        fs::create_dir(&directory)?;
                        let capture = desktop_capture::capture_pngs(&directory)?;
                        let approval = secure_desktop::approve_fixed_probe(pid, &target)?;
                        drop(target_file);
                        Ok(
                            json!({"all_events_inserted":approval["click"]["all_events_inserted"],
                            "details":details,"capture":capture,"approval":approval,"verified_target_sha256":digest}),
                        )
                    }
                    _ => bail!(
                        "only cancel, inspect_then_cancel, or permitted fixed-probe approval is supported"
                    ),
                }
            })();
            let response = match result {
                Ok(value) => {
                    json!({"success":value.get("cancel").map_or(value["all_events_inserted"] == true, |cancel| cancel["success"] == true),"result":value})
                }
                Err(error) => json!({"success":false,"error":format!("{error:#}")}),
            };
            write_json(
                &out.join(format!("action-{command_index:02}.json")),
                &json!({"unix_ms":now_ms(),"command":command,"response":response}),
            )?;
            command_index += 1;
        }
        thread::sleep(Duration::from_millis(200));
    }
    write_json(
        &out.join("helper-finished.json"),
        &json!({"finished_unix_ms":now_ms(),"stop_requested":inbox.join("stop").exists(),"captured_pids":captured,"attempted_pids":acted,
            "prompt_observations":prompt_observation_evidence(&observations)}),
    )?;
    Ok(())
}

fn main() {
    let args = Args::parse();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (out, result) = match args.command {
        Command::Bootstrap {
            out,
            session,
            seconds,
            target_sha256,
            allow_fixed_probe_approval,
        } => {
            let result = bootstrap(
                &out,
                session,
                seconds,
                &target_sha256,
                allow_fixed_probe_approval,
            );
            (PathBuf::new(), result)
        }
        Command::Service {
            out,
            inbox,
            session,
            seconds,
            name,
        } => {
            let result = service(ServiceConfig {
                out: out.clone(),
                inbox,
                session,
                seconds,
                name,
            });
            (out, result)
        }
        Command::Helper {
            out,
            inbox,
            session,
            seconds,
        } => {
            let result = helper(&out, &inbox, session, seconds);
            (out, result)
        }
    };
    if let Err(error) = result {
        if !out.as_os_str().is_empty() && out.is_dir() {
            let _ = write_json(
                &out.join(format!("error-{}.json", std::process::id())),
                &json!({"error":format!("{error:#}"),"environment":session::snapshot()}),
            );
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod prompt_retry_tests {
    use super::*;

    fn ready_uia(pid: u32) -> Value {
        json!({"complete":true,"truncated":false,"error_count":0,"expected_pid":pid,"root_hwnd":66320,
            "root":{"process_id":pid,"children":[{"automation_id":"ProgramName","name":"anyremote-uac-target.exe"}]}})
    }

    #[test]
    fn early_foreground_failure_remains_retryable_until_ready() {
        let now = Instant::now();
        let mut observation = PromptObservation::new(now);
        assert_eq!(observation.begin_attempt(now), Some(1));
        let early = json!({"error":"foreground does not belong to expected consent PID"});
        observation.ready = prompt_uia_ready(&early, 5556);
        assert!(!observation.ready);
        assert_eq!(observation.begin_attempt(now), None);
        assert_eq!(
            observation.begin_attempt(now + PROMPT_RETRY_INTERVAL),
            Some(2)
        );
        observation.ready = prompt_uia_ready(&ready_uia(5556), 5556);
        assert!(observation.ready);
        assert_eq!(
            observation.begin_attempt(now + Duration::from_secs(2)),
            None
        );
        assert_eq!(observation.attempts, 2);
    }

    #[test]
    fn incomplete_or_unattributable_dialog_does_not_finish_observation() {
        let valid = ready_uia(5556);
        for (key, value) in [
            ("complete", json!(false)),
            ("truncated", json!(true)),
            ("error_count", json!(1)),
            ("expected_pid", json!(7777)),
            ("root_hwnd", json!(0)),
        ] {
            let mut snapshot = valid.clone();
            snapshot[key] = value;
            assert!(!prompt_uia_ready(&snapshot, 5556), "accepted {key}");
        }
        let mut wrong_root = valid.clone();
        wrong_root["root"]["process_id"] = json!(7777);
        assert!(!prompt_uia_ready(&wrong_root, 5556));
        let mut empty = valid.clone();
        empty["root"]["children"] = json!([]);
        assert!(!prompt_uia_ready(&empty, 5556));
        let mut unnamed = valid.clone();
        unnamed["root"]["children"][0]["name"] = json!("");
        assert!(!prompt_uia_ready(&unnamed, 5556));
        let mut duplicate = valid.clone();
        duplicate["root"]["children"] =
            json!([valid["root"]["children"][0], valid["root"]["children"][0]]);
        assert!(!prompt_uia_ready(&duplicate, 5556));
    }

    #[test]
    fn elapsed_window_and_attempt_cap_are_independent_and_never_reset() {
        let now = Instant::now();
        let mut interrupted = PromptObservation::new(now);
        assert_eq!(interrupted.begin_attempt(now), Some(1));
        // Time spent in an ineligible desktop/lock state consumes the same
        // wall-clock budget; returning to Winlogon cannot restart this PID.
        assert_eq!(
            interrupted.begin_attempt(now + PROMPT_OBSERVATION_WINDOW),
            None
        );
        assert_eq!(
            interrupted.evidence(now + PROMPT_OBSERVATION_WINDOW)["retry_budget_exhausted"],
            true
        );
        let mut capped = PromptObservation::new(now);
        for attempt in 0..MAX_PROMPT_ATTEMPTS {
            assert_eq!(
                capped.begin_attempt(now + PROMPT_RETRY_INTERVAL * attempt),
                Some(attempt + 1)
            );
        }
        assert_eq!(
            capped.begin_attempt(now + PROMPT_RETRY_INTERVAL * MAX_PROMPT_ATTEMPTS),
            None
        );
        assert_eq!(capped.attempts, MAX_PROMPT_ATTEMPTS);
    }

    #[test]
    fn publishing_latest_prompt_keeps_each_previous_attempt() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "anyremote-uac-prompt-retry-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir(&directory)?;
        let failed = json!({"attempt_number":1,"uia":{"error":"foreground not ready"}});
        let ready = json!({"attempt_number":2,"uia":ready_uia(5556)});
        write_json(&directory.join("prompt-attempt-01.json"), &failed)?;
        write_json(&directory.join("prompt.json"), &failed)?;
        write_json(&directory.join("prompt-attempt-02.json"), &ready)?;
        // Exercise the actual Windows publisher replacing an existing prompt.
        write_json(&directory.join("prompt.json"), &ready)?;
        let latest: Value = serde_json::from_slice(&fs::read(directory.join("prompt.json"))?)?;
        let original: Value =
            serde_json::from_slice(&fs::read(directory.join("prompt-attempt-01.json"))?)?;
        assert_eq!(latest, ready);
        assert_eq!(original, failed);
        assert!(!directory.join("prompt.tmp").exists());
        for name in [
            "prompt-attempt-01.json",
            "prompt-attempt-02.json",
            "prompt.json",
        ] {
            fs::remove_file(directory.join(name))?;
        }
        fs::remove_dir(directory)?;
        Ok(())
    }
}
