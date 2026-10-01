//! Loads the research provider in a disposable child process, without COM registration.
//! This validates its native ABI and object lifetime, not acceptance by TermService.

use std::{
    ffi::c_void,
    fs,
    mem::{MaybeUninit, size_of},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_ACCESSDENIED, E_INVALIDARG,
            E_NOINTERFACE, E_NOTIMPL, E_POINTER, FreeLibrary, GENERIC_ALL, HMODULE, S_FALSE, S_OK,
        },
        Security::{
            ACCESS_ALLOWED_ACE, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
            GetSecurityDescriptorLength, IsValidSecurityDescriptor, IsWellKnownSid,
            PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SE_SELF_RELATIVE,
            WinBuiltinAdministratorsSid, WinLocalSystemSid,
        },
        System::{
            Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IClassFactory,
            },
            LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
                LoadLibraryExW,
            },
            RemoteDesktop::{
                IWRdsProtocolConnection, IWRdsProtocolConnectionCallback,
                IWRdsProtocolListenerCallback, IWRdsProtocolListenerCallback_Impl,
                IWRdsProtocolManager, IWRdsProtocolSettings, IWRdsProtocolSettings_Impl,
                WRDS_CONNECTION_SETTING_LEVEL, WRDS_CONNECTION_SETTINGS,
                WRDS_LISTENER_SETTING_LEVEL, WRDS_LISTENER_SETTING_LEVEL_1, WRDS_LISTENER_SETTINGS,
                WRDS_SETTING_LEVEL, WRDS_SETTING_TYPE, WRDS_SETTINGS,
            },
        },
    },
    core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, implement, s, w},
};

const PROVIDER_CLSID: GUID = GUID::from_u128(0x81ff33ae_3817_461e_a535_2925bf119456);
type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadNow = unsafe extern "system" fn() -> HRESULT;

#[derive(Parser)]
#[command(about = "Research provider ABI checks. Never registers COM or changes Windows sessions.")]
struct Args {
    #[command(subcommand)]
    command: ProbeCommand,
}

#[derive(Subcommand)]
enum ProbeCommand {
    /// Copy the DLL into a fresh evidence directory and check it in a bounded child process.
    Smoke {
        #[arg(long)]
        dll: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=60))]
        timeout_seconds: u64,
    },
    #[command(hide = true)]
    SmokeWorker {
        #[arg(long)]
        dll: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    match Args::parse().command {
        ProbeCommand::Smoke {
            dll,
            out,
            timeout_seconds,
        } => smoke(&dll, &out, timeout_seconds),
        ProbeCommand::SmokeWorker { dll, out } => smoke_worker(&dll, &out),
    }
}

fn hash(path: &Path) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(fs::read(path)?)))
}

fn write_new_json(path: &Path, value: &Value) -> Result<()> {
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)?;
    serde_json::to_writer_pretty(file, value)?;
    Ok(())
}

fn smoke(dll: &Path, out: &Path, timeout_seconds: u64) -> Result<()> {
    let source = dll
        .canonicalize()
        .context("resolve the compiled provider DLL")?;
    ensure!(source.is_file(), "DLL path is not a regular file");
    fs::create_dir(out).context("evidence directory must be new; parent must exist")?;
    let out = out.canonicalize()?;
    fs::create_dir(out.join("logs"))?;
    let copied = out.join("anyremote_rds_provider.dll");
    let source_hash = hash(&source)?;
    fs::copy(&source, &copied)?;
    ensure!(
        hash(&copied)? == source_hash,
        "DLL changed while being copied"
    );

    let stdout = fs::File::options()
        .write(true)
        .create_new(true)
        .open(out.join("worker.stdout.txt"))?;
    let stderr = fs::File::options()
        .write(true)
        .create_new(true)
        .open(out.join("worker.stderr.txt"))?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("smoke-worker")
        .arg("--dll")
        .arg(&copied)
        .arg("--out")
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .context("start isolated ABI check")?;
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(timeout_seconds) {
            timed_out = true;
            // This is our own held child process, never a PID found by name.
            child.kill().context("terminate timed-out ABI check")?;
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(25));
    };
    let worker_path = out.join("worker.json");
    let worker = if worker_path.exists() {
        Some(serde_json::from_slice::<Value>(&fs::read(&worker_path)?)?)
    } else {
        None
    };
    let provider_log = inspect_log(
        &out.join("logs")
            .join(format!("provider-events-{}.jsonl", child.id())),
        child.id(),
    );
    let succeeded = status.success()
        && !timed_out
        && worker.as_ref().and_then(|v| v["passed"].as_bool()) == Some(true)
        && provider_log["passed"].as_bool() == Some(true);
    let summary = json!({
        "scope": "isolated_native_COM_ABI_only",
        "provider_clsid": format!("{PROVIDER_CLSID:?}"),
        "source_dll": source, "dll_sha256": source_hash,
        "worker_pid": child.id(), "elapsed_ms": started.elapsed().as_millis(),
        "exit_code": status.code(), "timed_out": timed_out, "passed": succeeded,
        "termservice_loading_tested": false, "session_connection_attempted": false,
        "system_configuration_changed": false, "worker": worker, "provider_log": provider_log,
    });
    write_new_json(&out.join("summary.json"), &summary)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    ensure!(
        succeeded,
        "provider ABI check failed; evidence: {}",
        out.display()
    );
    Ok(())
}

fn inspect_log(path: &Path, pid: u32) -> Value {
    let result = (|| -> Result<Value> {
        ensure!(
            fs::metadata(path)?.len() <= 1_048_576,
            "provider log exceeds byte limit"
        );
        let text = fs::read_to_string(path)?;
        let records = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ensure!(
            !records.is_empty() && records.len() <= 4096,
            "provider event count is invalid"
        );
        ensure!(
            records
                .iter()
                .all(|e| e["pid"].as_u64() == Some(u64::from(pid))),
            "provider log PID mismatch"
        );
        let required = [
            "DllGetClassObject",
            "Manager.Initialize",
            "Manager.CreateListener",
            "Listener.GetSettings.Result",
            "Listener.StartListen",
            "Listener.StopListen",
            "Manager.Uninitialize",
            "Listener.Drop",
        ];
        for name in required {
            ensure!(
                records.iter().any(|e| e["callback"] == name),
                "missing callback log: {name}"
            );
        }
        Ok(
            json!({"passed": true, "path": path, "events": records.len(), "required_callbacks": required}),
        )
    })();
    match result {
        Ok(report) => report,
        Err(error) => json!({"passed": false, "path": path, "error": format!("{error:#}")}),
    }
}

struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

// Caller-owned COM out-pointer member. Keep it independent of Listener lifetime.
struct ReturnedDescriptor(*mut u8);
impl Drop for ReturnedDescriptor {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

struct Module {
    handle: HMODULE,
    get_class: GetClassObject,
    can_unload: CanUnloadNow,
}

impl Module {
    unsafe fn load(path: &Path) -> Result<Self> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )?
        };
        let get = unsafe { GetProcAddress(handle, s!("DllGetClassObject")) };
        let unload = unsafe { GetProcAddress(handle, s!("DllCanUnloadNow")) };
        match (get, unload) {
            (Some(get), Some(unload)) => Ok(Self {
                handle,
                get_class: unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObject>(get)
                },
                can_unload: unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnloadNow>(
                        unload,
                    )
                },
            }),
            _ => {
                unsafe {
                    FreeLibrary(handle)?;
                }
                bail!("required COM exports are missing")
            }
        }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // A failing lifetime check must not force-unload code behind a surviving interface.
        // This disposable process exits immediately afterward.
        if unsafe { (self.can_unload)() } == S_OK {
            let _ = unsafe { FreeLibrary(self.handle) };
        }
    }
}

#[implement(IWRdsProtocolSettings)]
struct MockSettings;
impl IWRdsProtocolSettings_Impl for MockSettings_Impl {
    fn GetSettings(
        &self,
        _: WRDS_SETTING_TYPE,
        _: WRDS_SETTING_LEVEL,
        output: *mut WRDS_SETTINGS,
    ) -> windows::core::Result<()> {
        if output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            output.write(WRDS_SETTINGS::default());
        }
        Err(E_NOTIMPL.into())
    }
    fn MergeSettings(
        &self,
        _: *const WRDS_SETTINGS,
        _: WRDS_CONNECTION_SETTING_LEVEL,
        output: *mut WRDS_CONNECTION_SETTINGS,
    ) -> windows::core::Result<()> {
        if output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            output.write(WRDS_CONNECTION_SETTINGS::default());
        }
        Err(E_NOTIMPL.into())
    }
}

#[implement(IWRdsProtocolListenerCallback)]
struct MockCallback {
    dropped: Arc<AtomicUsize>,
    connected: Arc<AtomicUsize>,
}
impl Drop for MockCallback {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
impl IWRdsProtocolListenerCallback_Impl for MockCallback_Impl {
    fn OnConnected(
        &self,
        _: Ref<IWRdsProtocolConnection>,
        _: *const WRDS_CONNECTION_SETTINGS,
    ) -> windows::core::Result<IWRdsProtocolConnectionCallback> {
        self.connected.fetch_add(1, Ordering::SeqCst);
        Err(E_ACCESSDENIED.into())
    }
}

fn check(checks: &mut Vec<Value>, name: &str, passed: bool) -> Result<()> {
    checks.push(json!({"name": name, "passed": passed}));
    ensure!(passed, "{name}");
    Ok(())
}

fn check_hr(checks: &mut Vec<Value>, name: &str, actual: HRESULT, expected: HRESULT) -> Result<()> {
    checks.push(json!({"name": name, "passed": actual == expected,
        "actual": format!("0x{:08X}", actual.0 as u32),
        "expected": format!("0x{:08X}", expected.0 as u32)}));
    ensure!(
        actual == expected,
        "{name}: got {actual:?}, expected {expected:?}"
    );
    Ok(())
}

fn smoke_worker(dll: &Path, out: &Path) -> Result<()> {
    let mut checks = Vec::new();
    let result = (|| -> Result<()> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        let _apartment = ComApartment;
        let module = unsafe { Module::load(dll)? };
        unsafe {
            exercise(&module, &mut checks)?;
        }
        Ok(())
    })();
    let report = json!({"scope": "mock_TermService_callbacks_in_disposable_process",
        "pid": std::process::id(), "passed": result.is_ok(), "checks": checks,
        "error": result.as_ref().err().map(|e| format!("{e:#}"))});
    write_new_json(&out.join("worker.json"), &report)?;
    result
}

unsafe fn exercise(module: &Module, checks: &mut Vec<Value>) -> Result<()> {
    // These are real cross-DLL calls through the same ABI used by COM clients.
    unsafe {
        check_hr(checks, "initially_unloadable", (module.can_unload)(), S_OK)?;
        let mut output = ptr::dangling_mut::<c_void>();
        check_hr(
            checks,
            "unknown_class_rejected",
            (module.get_class)(&GUID::zeroed(), &IClassFactory::IID, &mut output),
            CLASS_E_CLASSNOTAVAILABLE,
        )?;
        check(checks, "unknown_class_clears_output", output.is_null())?;
        check_hr(
            checks,
            "null_class_rejected",
            (module.get_class)(ptr::null(), &IClassFactory::IID, &mut output),
            E_POINTER,
        )?;
        check_hr(
            checks,
            "null_export_output_rejected",
            (module.get_class)(&PROVIDER_CLSID, &IClassFactory::IID, ptr::null_mut()),
            E_POINTER,
        )?;
        check_hr(
            checks,
            "unknown_factory_interface_rejected",
            (module.get_class)(&PROVIDER_CLSID, &GUID::zeroed(), &mut output),
            E_NOINTERFACE,
        )?;
        check(
            checks,
            "unknown_factory_interface_clears_output",
            output.is_null(),
        )?;
        check_hr(
            checks,
            "failed_queries_do_not_leak",
            (module.can_unload)(),
            S_OK,
        )?;

        (module.get_class)(&PROVIDER_CLSID, &IClassFactory::IID, &mut output).ok()?;
        let factory = IClassFactory::from_raw(output);
        check_hr(
            checks,
            "factory_prevents_unload",
            (module.can_unload)(),
            S_FALSE,
        )?;
        let fv = factory.vtable();
        output = ptr::dangling_mut();
        check_hr(
            checks,
            "aggregation_rejected",
            (fv.CreateInstance)(
                factory.as_raw(),
                factory.as_raw(),
                &IWRdsProtocolManager::IID,
                &mut output,
            ),
            CLASS_E_NOAGGREGATION,
        )?;
        check(checks, "aggregation_clears_output", output.is_null())?;
        check_hr(
            checks,
            "null_instance_output_rejected",
            (fv.CreateInstance)(
                factory.as_raw(),
                ptr::null_mut(),
                &IWRdsProtocolManager::IID,
                ptr::null_mut(),
            ),
            E_POINTER,
        )?;
        check_hr(
            checks,
            "unknown_instance_interface_rejected",
            (fv.CreateInstance)(
                factory.as_raw(),
                ptr::null_mut(),
                &GUID::zeroed(),
                &mut output,
            ),
            E_NOINTERFACE,
        )?;
        check(
            checks,
            "unknown_instance_interface_clears_output",
            output.is_null(),
        )?;

        let manager: IWRdsProtocolManager = factory.CreateInstance(None)?;
        let settings: IWRdsProtocolSettings = MockSettings.into();
        manager.Initialize(&settings, &WRDS_SETTINGS::default())?;
        check(checks, "manager_initialized", true)?;
        let unknown: IUnknown = manager.cast()?;
        let roundtrip: IWRdsProtocolManager = unknown.cast()?;
        check(
            checks,
            "manager_query_interface_identity",
            roundtrip.as_raw() == manager.as_raw(),
        )?;
        drop(roundtrip);
        drop(unknown);

        let listener = manager.CreateListener(w!("AnyRemoteProbe"))?;
        check(checks, "listener_created", true)?;
        let mut listener_settings = MaybeUninit::<WRDS_LISTENER_SETTINGS>::uninit();
        ptr::write_bytes(listener_settings.as_mut_ptr(), 0xA5, 1);
        check_hr(
            checks,
            "level_one_settings_succeeded",
            (listener.vtable().GetSettings)(
                listener.as_raw(),
                WRDS_LISTENER_SETTING_LEVEL_1,
                listener_settings.as_mut_ptr(),
            ),
            S_OK,
        )?;
        let listener_settings = listener_settings.assume_init();
        check(
            checks,
            "returned_settings_level_one",
            listener_settings.WRdsListenerSettingLevel == WRDS_LISTENER_SETTING_LEVEL_1,
        )?;
        let settings_one = listener_settings.WRdsListenerSetting.WRdsListenerSettings1;
        let descriptor = ReturnedDescriptor(settings_one.pSecurityDescriptor);
        check(
            checks,
            "listener_connection_limit_one",
            settings_one.MaxProtocolListenerConnectionCount == 1,
        )?;
        check(
            checks,
            "descriptor_pointer_and_size",
            !descriptor.0.is_null() && (1..=16_384).contains(&settings_one.SecurityDescriptorSize),
        )?;
        let sd = PSECURITY_DESCRIPTOR(descriptor.0.cast());
        check(
            checks,
            "descriptor_valid",
            IsValidSecurityDescriptor(sd).as_bool(),
        )?;
        check(
            checks,
            "descriptor_size_exact",
            GetSecurityDescriptorLength(sd) == settings_one.SecurityDescriptorSize,
        )?;
        let (mut control, mut revision) = (0, 0);
        GetSecurityDescriptorControl(sd, &mut control, &mut revision)?;
        check(
            checks,
            "descriptor_self_relative_and_protected",
            control & SE_SELF_RELATIVE.0 != 0 && control & SE_DACL_PROTECTED.0 != 0,
        )?;
        let (mut present, mut defaulted) = (BOOL(0), BOOL(0));
        let mut dacl = ptr::null_mut();
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)?;
        check(
            checks,
            "descriptor_has_non_null_dacl",
            present.as_bool() && !dacl.is_null(),
        )?;
        check(checks, "descriptor_has_two_aces", (*dacl).AceCount == 2)?;
        let mut restricted = true;
        for (index, expected_sid) in [WinLocalSystemSid, WinBuiltinAdministratorsSid]
            .into_iter()
            .enumerate()
        {
            let mut raw_ace = ptr::null_mut();
            GetAce(dacl, index as u32, &mut raw_ace)?;
            let ace = &*raw_ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid = PSID(ptr::from_ref(&ace.SidStart).cast_mut().cast());
            restricted &= ace.Header.AceType == 0
                && ace.Mask == GENERIC_ALL.0
                && IsWellKnownSid(sid, expected_sid).as_bool();
        }
        check(
            checks,
            "descriptor_allows_only_system_and_administrators",
            restricted,
        )?;
        let mut second_settings = WRDS_LISTENER_SETTINGS::default();
        check_hr(
            checks,
            "repeated_settings_succeeded",
            (listener.vtable().GetSettings)(
                listener.as_raw(),
                WRDS_LISTENER_SETTING_LEVEL_1,
                &mut second_settings,
            ),
            S_OK,
        )?;
        let second_descriptor = ReturnedDescriptor(
            second_settings
                .WRdsListenerSetting
                .WRdsListenerSettings1
                .pSecurityDescriptor,
        );
        check(
            checks,
            "repeated_settings_have_independent_allocations",
            !second_descriptor.0.is_null() && descriptor.0 != second_descriptor.0,
        )?;

        let mut failed_settings = MaybeUninit::<WRDS_LISTENER_SETTINGS>::uninit();
        ptr::write_bytes(failed_settings.as_mut_ptr(), 0xA5, 1);
        check_hr(
            checks,
            "unsupported_settings_level_rejected",
            (listener.vtable().GetSettings)(
                listener.as_raw(),
                WRDS_LISTENER_SETTING_LEVEL(2),
                failed_settings.as_mut_ptr(),
            ),
            E_INVALIDARG,
        )?;
        let bytes = std::slice::from_raw_parts(
            failed_settings.as_ptr().cast::<u8>(),
            size_of::<WRDS_LISTENER_SETTINGS>(),
        );
        check(
            checks,
            "failed_settings_output_zeroed",
            bytes.iter().all(|byte| *byte == 0),
        )?;
        check_hr(
            checks,
            "null_settings_output_rejected",
            (listener.vtable().GetSettings)(
                listener.as_raw(),
                WRDS_LISTENER_SETTING_LEVEL_1,
                ptr::null_mut(),
            ),
            E_POINTER,
        )?;
        check_hr(
            checks,
            "null_listener_callback_rejected",
            (listener.vtable().StartListen)(listener.as_raw(), ptr::null_mut()),
            E_POINTER,
        )?;

        let dropped = Arc::new(AtomicUsize::new(0));
        let connected = Arc::new(AtomicUsize::new(0));
        let callback: IWRdsProtocolListenerCallback = MockCallback {
            dropped: dropped.clone(),
            connected: connected.clone(),
        }
        .into();
        listener.StartListen(&callback)?;
        drop(callback);
        check(
            checks,
            "listener_retains_callback",
            dropped.load(Ordering::SeqCst) == 0,
        )?;
        listener.StopListen()?;
        check(
            checks,
            "stop_releases_callback",
            dropped.load(Ordering::SeqCst) == 1,
        )?;
        listener.StopListen()?;
        check(
            checks,
            "repeated_stop_is_safe",
            dropped.load(Ordering::SeqCst) == 1,
        )?;

        let callback: IWRdsProtocolListenerCallback = MockCallback {
            dropped: dropped.clone(),
            connected: connected.clone(),
        }
        .into();
        listener.StartListen(&callback)?;
        drop(callback);
        manager.Uninitialize()?;
        drop(manager);
        drop(settings);
        drop(listener);
        check(
            checks,
            "settings_allocations_survive_listener_release",
            IsValidSecurityDescriptor(sd).as_bool()
                && IsValidSecurityDescriptor(PSECURITY_DESCRIPTOR(second_descriptor.0.cast()))
                    .as_bool(),
        )?;
        check(
            checks,
            "listener_drop_releases_callback",
            dropped.load(Ordering::SeqCst) == 2,
        )?;
        check(
            checks,
            "no_connection_attempted",
            connected.load(Ordering::SeqCst) == 0,
        )?;

        factory.LockServer(true)?;
        drop(factory);
        check_hr(
            checks,
            "server_lock_survives_factory_release",
            (module.can_unload)(),
            S_FALSE,
        )?;
        (module.get_class)(&PROVIDER_CLSID, &IClassFactory::IID, &mut output).ok()?;
        let factory = IClassFactory::from_raw(output);
        factory.LockServer(false)?;
        drop(factory);
        check_hr(
            checks,
            "all_objects_and_locks_released",
            (module.can_unload)(),
            S_OK,
        )?;
        check(
            checks,
            "no_self_registration_export",
            GetProcAddress(module.handle, s!("DllRegisterServer")).is_none(),
        )?;
        check(
            checks,
            "no_self_unregistration_export",
            GetProcAddress(module.handle, s!("DllUnregisterServer")).is_none(),
        )?;
    }
    Ok(())
}
