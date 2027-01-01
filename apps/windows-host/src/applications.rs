//! Host-selected launch grants and job-owned APP lifetimes.
use crate::native;
use anyhow::{Context, Result, ensure};
use anyremote_session::{AppInfo, AppState, LauncherInfo};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED, HANDLE, HLOCAL,
            INVALID_HANDLE_VALUE, LocalFree, RPC_E_CHANGED_MODE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::ConvertStringSidToSidW, DuplicateTokenEx, GetLengthSid,
            GetTokenInformation, PSID, SID_AND_ATTRIBUTES, SecurityImpersonation,
            SetTokenInformation, TOKEN_ACCESS_MASK, TOKEN_DUPLICATE, TOKEN_ELEVATION,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_TYPE, TokenElevation, TokenImpersonation,
            TokenIntegrityLevel, TokenPrimary, TokenUIAccess,
        },
        System::{
            Com::*,
            IO::*,
            JobObjects::*,
            SystemServices::{MAXIMUM_ALLOWED, SE_GROUP_INTEGRITY},
            Threading::*,
        },
        UI::{
            Shell::{
                AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                ShellExecuteExW,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL},
        },
    },
    core::{HRESULT, PCWSTR, PWSTR},
};

const MAX_APPS: usize = 32;
const MAX_PROCESSES: usize = 64;

mod installed;
use installed::InstalledInventory;

#[derive(Default)]
pub(crate) struct LaunchGrants {
    pub app_search: bool,
    pub launch_by_path: bool,
}

pub(crate) enum LaunchSource<'a> {
    Launcher(&'a str),
    Path(&'a str),
}

pub(crate) enum ElevatedOutcome {
    Started(Option<native::ProcessLease>),
    Cancelled,
    Failed(anyhow::Error),
}

pub(crate) struct PendingElevation {
    pub launcher_id: Option<String>,
    pub label: String,
    pub receiver: std::sync::mpsc::Receiver<ElevatedOutcome>,
}

pub(crate) enum LaunchOutcome {
    Launched(AppInfo),
    Elevating(PendingElevation),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HandoffTarget {
    Executable(PathBuf),
    PackageFamily(String),
}

enum LaunchPlan<'a> {
    Program(Program<'a>),
    Packaged {
        launcher_id: &'a str,
        label: &'a str,
        aumid: &'a str,
    },
}

struct Program<'a> {
    launcher_id: Option<&'a str>,
    label: &'a str,
    executable: &'a Path,
    arguments: &'a [String],
    directory: Option<&'a Path>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredLauncher {
    id: String,
    label: String,
    executable: PathBuf,
    #[serde(default)]
    arguments: Vec<String>,
    directory: Option<PathBuf>,
}

impl From<ConfiguredLauncher> for Launcher {
    fn from(configured: ConfiguredLauncher) -> Self {
        Self::executable(
            configured.id,
            configured.label,
            configured.executable,
            configured.arguments,
            configured.directory,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LauncherTarget {
    Executable {
        executable: PathBuf,
        arguments: Vec<String>,
        directory: Option<PathBuf>,
    },
    AppUserModelId(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Launcher {
    pub id: String,
    pub label: String,
    pub target: LauncherTarget,
}

impl Launcher {
    pub(crate) fn executable(
        id: String,
        label: String,
        executable: PathBuf,
        arguments: Vec<String>,
        directory: Option<PathBuf>,
    ) -> Self {
        Self {
            id,
            label,
            target: LauncherTarget::Executable {
                executable,
                arguments,
                directory,
            },
        }
    }

    pub(crate) fn packaged(id: String, label: String, aumid: String) -> Self {
        Self {
            id,
            label,
            target: LauncherTarget::AppUserModelId(aumid),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty()
                && self.id.len() <= 128
                && self
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid launcher identifier"
        );
        ensure!(
            !self.label.is_empty() && self.label.len() <= 1024 && !self.label.contains('\0'),
            "invalid launcher label"
        );
        match &self.target {
            LauncherTarget::Executable {
                executable,
                arguments,
                directory,
            } => {
                ensure!(
                    executable.is_absolute() && executable.is_file(),
                    "launcher executable must name an existing absolute file"
                );
                ensure!(
                    directory
                        .as_ref()
                        .is_none_or(|p| p.is_absolute() && p.is_dir()),
                    "launcher directory must be an existing absolute directory"
                );
                ensure!(
                    arguments.len() <= 128 && arguments.iter().all(|s| !s.contains('\0')),
                    "invalid launcher arguments"
                );
                command_line(executable, arguments)?;
            }
            LauncherTarget::AppUserModelId(aumid) => {
                ensure!(
                    crate::app_identity::is_packaged_aumid(aumid),
                    "invalid packaged launcher AppUserModelId"
                );
            }
        }
        Ok(())
    }

    fn info(&self) -> LauncherInfo {
        LauncherInfo {
            id: self.id.clone(),
            label: self.label.clone(),
        }
    }
}

struct Handle(HANDLE);
// SAFETY: these owned kernel handles have no thread affinity; no raw alias owns
// their closure. Native API calls provide the synchronization.
unsafe impl Send for Handle {}
// SAFETY: concurrent waits/queries on kernel handles are supported by Windows.
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one valid handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Notifications {
    port: Arc<Handle>,
    failed: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
}
impl Notifications {
    fn new(thread: u32, message: u32) -> Result<Self> {
        // SAFETY: INVALID_HANDLE_VALUE creates a standalone completion port.
        let port = Arc::new(Handle(unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1)?
        }));
        let failed = Arc::new(AtomicBool::new(false));
        let worker_port = port.clone();
        let worker_failed = failed.clone();
        let changed = Arc::new(AtomicBool::new(true));
        let worker_changed = changed.clone();
        std::thread::Builder::new()
            .name("anyremote-app-events".into())
            .spawn(move || {
                loop {
                    let mut code = 0;
                    let mut key = 0;
                    let mut pointer = std::ptr::null_mut();
                    // SAFETY: output storage lives through the blocking wait; job
                    // packets contain a process ID in pointer, which is never dereferenced.
                    if unsafe {
                        GetQueuedCompletionStatus(
                            worker_port.0,
                            &mut code,
                            &mut key,
                            &mut pointer,
                            INFINITE,
                        )
                    }
                    .is_err()
                    {
                        worker_failed.store(true, Ordering::Release);
                        native::wake_thread(thread, message);
                        break;
                    }
                    if key == 0 {
                        break;
                    }
                    // Notifications are hints, not authority. The actor queries job
                    // membership and retains each process handle before using a PID.
                    if !worker_changed.swap(true, Ordering::AcqRel) {
                        native::wake_thread(thread, message);
                    }
                }
            })?;
        Ok(Self {
            port,
            failed,
            changed,
        })
    }
}
impl Drop for Notifications {
    fn drop(&mut self) {
        // SAFETY: the worker retains the port. A private sentinel stops its wait;
        // APP jobs do not terminate when the notification owner exits.
        unsafe {
            let _ = PostQueuedCompletionStatus(self.port.0, 0, 0, None);
        }
    }
}

struct ProcessExitWatch {
    cancel: Arc<Handle>,
}

impl ProcessExitWatch {
    fn new(process: &native::ProcessLease, port: Arc<Handle>, key: u64) -> Result<Self> {
        let retained = Handle(process.duplicate()?.into_raw_handle());

        // SAFETY: creates a private manual-reset cancellation event owned by Arc<Handle>.
        let cancel = Arc::new(Handle(unsafe {
            CreateEventW(None, true, false, PCWSTR::null())?
        }));
        let worker_cancel = cancel.clone();

        std::thread::Builder::new()
            .name("anyremote-pkg-exit".into())
            .spawn(move || {
                let retained = retained;
                let worker_cancel = worker_cancel;
                let port = port;
                let handles = [retained.0, worker_cancel.0];

                // SAFETY: both kernel handles stay alive in `retained` and `worker_cancel`.
                let status = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                if status == WAIT_OBJECT_0 {
                    // SAFETY: `port` is retained via Arc<Handle>; posts completion hint for `key`.
                    unsafe {
                        let _ = PostQueuedCompletionStatus(port.0, 0, key as usize, None);
                    }
                }
            })?;

        Ok(Self { cancel })
    }
}

impl Drop for ProcessExitWatch {
    fn drop(&mut self) {
        // SAFETY: signals our owned manual-reset event so the wait thread exits promptly.
        unsafe {
            let _ = SetEvent(self.cancel.0);
        }
    }
}

enum Lifetime {
    Job {
        job: Handle,
        root: Handle,
    },
    Process {
        lease: native::ProcessLease,
        _watch: ProcessExitWatch,
    },
}

struct Application {
    info: AppInfo,
    lifetime: Lifetime,
    members: BTreeMap<u32, native::ProcessLease>,
    last_reported_pids: Option<Vec<u32>>,
}

impl Application {
    #[cfg(test)]
    fn root_handle(&self) -> HANDLE {
        match &self.lifetime {
            Lifetime::Job { root, .. } => root.0,
            Lifetime::Process { lease, .. } => lease.handle(),
        }
    }

    #[cfg(test)]
    fn job_handle(&self) -> HANDLE {
        match &self.lifetime {
            Lifetime::Job { job, .. } => job.0,
            Lifetime::Process { .. } => panic!("packaged application is not backed by a Job"),
        }
    }

    fn processes(&mut self) -> Result<Vec<u32>> {
        match &self.lifetime {
            Lifetime::Process { lease, .. } => {
                if lease.alive() {
                    let pid = lease.pid();
                    if !self
                        .members
                        .get(&pid)
                        .is_some_and(native::ProcessLease::alive)
                    {
                        self.members.insert(pid, lease.duplicate()?);
                    }
                    Ok(vec![pid])
                } else {
                    self.members.clear();
                    Ok(Vec::new())
                }
            }
            Lifetime::Job { job, .. } => {
                // Two ULONGs followed by pointer-sized process IDs; allocation has native
                // alignment and exceeds the configured job process-count limit.
                let mut storage = vec![0usize; MAX_PROCESSES + 2];
                // SAFETY: storage is aligned and large enough for the flexible array.
                unsafe {
                    QueryInformationJobObject(
                        Some(job.0),
                        JobObjectBasicProcessIdList,
                        storage.as_mut_ptr().cast(),
                        (storage.len() * size_of::<usize>()) as u32,
                        None,
                    )?;
                }
                // SAFETY: successful native query initialized the header in this buffer.
                let header =
                    unsafe { &*storage.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
                ensure!(
                    header.NumberOfAssignedProcesses == header.NumberOfProcessIdsInList
                        && header.NumberOfProcessIdsInList as usize <= MAX_PROCESSES,
                    "APP job membership exceeds its bound"
                );
                // SAFETY: the checked count fits the supplied allocation.
                let ids = unsafe {
                    std::slice::from_raw_parts(
                        header.ProcessIdList.as_ptr(),
                        header.NumberOfProcessIdsInList as usize,
                    )
                };
                let mut observed = HashSet::new();
                for &pid in ids {
                    let pid = u32::try_from(pid)?;
                    if self
                        .members
                        .get(&pid)
                        .is_some_and(native::ProcessLease::alive)
                    {
                        observed.insert(pid);
                        continue;
                    }
                    let process = match native::ProcessLease::open(pid) {
                        Ok(process) => process,
                        Err(_) => continue, // An already exited member cannot authorize a window.
                    };
                    let mut belongs = windows::core::BOOL(0);
                    // SAFETY: both handles are retained, so PID reuse cannot pass this check.
                    unsafe {
                        IsProcessInJob(process.handle(), Some(job.0), &mut belongs)?;
                    }
                    if belongs.as_bool() && process.alive() {
                        observed.insert(pid);
                        self.members.insert(pid, process);
                    }
                }
                self.members
                    .retain(|pid, process| observed.contains(pid) && process.alive());
                Ok(self.members.keys().copied().collect())
            }
        }
    }

    fn exit_code(&self) -> Option<u32> {
        let handle = match &self.lifetime {
            Lifetime::Job { root, .. } => root.0,
            Lifetime::Process { lease, .. } => lease.handle(),
        };
        // SAFETY: the retained original process handle prevents PID reuse.
        unsafe {
            if WaitForSingleObject(handle, 0) == WAIT_TIMEOUT {
                return None;
            }
            let mut code = 0;
            GetExitCodeProcess(handle, &mut code).ok().map(|_| code)
        }
    }

    fn empty(&self) -> Result<bool> {
        match &self.lifetime {
            Lifetime::Process { lease, .. } => Ok(!lease.alive()),
            Lifetime::Job { job, .. } => {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                // SAFETY: this typed output has the exact native size. Job count, not a
                // notification or a disappearing root window, proves the APP ended.
                unsafe {
                    QueryInformationJobObject(
                        Some(job.0),
                        JobObjectBasicAccountingInformation,
                        (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        size_of_val(&accounting) as u32,
                        None,
                    )?;
                }
                Ok(accounting.ActiveProcesses == 0)
            }
        }
    }
}

pub(crate) struct Applications {
    launchers: BTreeMap<String, Launcher>,
    installed: Option<InstalledInventory>,
    launch_by_path: bool,
    apps: BTreeMap<u64, Application>,
    notifications: Notifications,
}
pub(crate) struct Observation {
    pub members: Vec<(u64, Vec<native::ProcessLease>)>,
    pub exited: Vec<(u64, Option<u32>)>,
}
impl Applications {
    pub fn new(
        path: Option<&Path>,
        thread: u32,
        message: u32,
        grants: LaunchGrants,
    ) -> Result<Self> {
        let mut launchers = BTreeMap::new();
        if let Some(path) = path {
            ensure!(
                std::fs::metadata(path)?.len() <= 128 * 1024,
                "launcher configuration exceeds limit"
            );
            let definitions: Vec<ConfiguredLauncher> =
                serde_json::from_slice(&std::fs::read(path)?)?;
            ensure!(definitions.len() <= 64, "too many configured launchers");
            for definition in definitions {
                let launcher = Launcher::from(definition);
                launcher.validate()?;
                ensure!(
                    !launchers.contains_key(&launcher.id),
                    "duplicate launcher ID"
                );
                launchers.insert(launcher.id.clone(), launcher);
            }
        }
        let installed = grants
            .app_search
            .then(|| {
                let reserved: HashSet<String> = launchers.keys().cloned().collect();
                InstalledInventory::new(reserved, thread, message)
            })
            .transpose()?;
        Ok(Self {
            launchers,
            installed,
            launch_by_path: grants.launch_by_path,
            apps: BTreeMap::new(),
            notifications: Notifications::new(thread, message)?,
        })
    }
    pub fn configured(&self) -> bool {
        !self.launchers.is_empty() || self.app_search_enabled() || self.launch_by_path
    }
    pub fn app_search_enabled(&self) -> bool {
        self.installed.is_some()
    }
    pub fn launch_by_path_enabled(&self) -> bool {
        self.launch_by_path
    }
    pub fn sync_installed(&mut self) -> bool {
        self.installed
            .as_mut()
            .is_some_and(InstalledInventory::sync)
    }
    pub fn search(&mut self, query: &str) -> Result<(Vec<LauncherInfo>, bool)> {
        anyremote_session::validate_application_query(query)?;
        let installed = self
            .installed
            .as_mut()
            .context("application search is disabled")?;
        installed.sync();
        installed.maybe_request_degraded_refresh();
        Ok(installed.search(query))
    }
    pub fn has_launcher(&self, id: &str) -> bool {
        self.launcher(id).is_some()
    }
    pub fn launcher(&self, id: &str) -> Option<&Launcher> {
        self.launchers
            .get(id)
            .or_else(|| self.installed.as_ref()?.get(id))
    }
    pub fn contains(&self, id: u64) -> bool {
        self.apps.contains_key(&id)
    }
    pub fn is_in_job(&self, id: u64, pid: u32) -> bool {
        let Some(app) = self.apps.get(&id) else {
            return false;
        };
        match &app.lifetime {
            Lifetime::Process { lease, .. } => lease.alive() && lease.pid() == pid,
            Lifetime::Job { job, .. } => {
                if app
                    .members
                    .get(&pid)
                    .is_some_and(native::ProcessLease::alive)
                {
                    return true;
                }
                let Ok(process) = native::ProcessLease::open(pid) else {
                    return false;
                };
                if !process.alive() {
                    return false;
                }
                let mut belongs = windows::core::BOOL(0);
                // SAFETY: both process and job handles are retained open handles.
                unsafe {
                    IsProcessInJob(process.handle(), Some(job.0), &mut belongs).is_ok()
                        && belongs.as_bool()
                        && process.alive()
                }
            }
        }
    }
    pub fn root_exit_code(&self, id: u64) -> Option<u32> {
        self.apps.get(&id)?.exit_code()
    }
    pub fn detach_handoff(&mut self, id: u64) {
        self.apps.remove(&id);
    }
    pub fn launchers(&self) -> Vec<LauncherInfo> {
        self.launchers.values().map(Launcher::info).collect()
    }
    pub fn apps(&self) -> Vec<AppInfo> {
        self.apps.values().map(|a| a.info.clone()).collect()
    }
    pub fn handoff_target(&self, source: &LaunchSource<'_>) -> Option<HandoffTarget> {
        let raw = match source {
            LaunchSource::Launcher(id) => match &self.launcher(id)?.target {
                LauncherTarget::Executable {
                    executable,
                    arguments,
                    ..
                } => squirrel_process_start_target(executable, arguments)
                    .unwrap_or_else(|| executable.clone()),
                LauncherTarget::AppUserModelId(aumid) => {
                    let (family, _) = aumid.split_once('!')?;
                    return (!family.is_empty())
                        .then(|| HandoffTarget::PackageFamily(family.to_owned()));
                }
            },
            LaunchSource::Path(path) => PathBuf::from(path),
        };
        let resolved = std::fs::canonicalize(&raw)
            .ok()
            .and_then(|canon| {
                canon
                    .to_str()
                    .and_then(|s| s.strip_prefix(r"\\?\"))
                    .map(PathBuf::from)
            })
            .unwrap_or(raw);
        Some(HandoffTarget::Executable(resolved))
    }

    pub fn launch_or_elevate(
        &mut self,
        id: u64,
        source: LaunchSource<'_>,
        elevating_count: usize,
        wake_thread: u32,
        wake_message: u32,
    ) -> Result<LaunchOutcome> {
        ensure!(
            self.apps.len().saturating_add(elevating_count) < MAX_APPS,
            "active APP limit reached"
        );
        match self.launch(
            id,
            match &source {
                LaunchSource::Launcher(s) => LaunchSource::Launcher(s),
                LaunchSource::Path(p) => LaunchSource::Path(p),
            },
        ) {
            Ok(info) => Ok(LaunchOutcome::Launched(info)),
            Err(error) if is_elevation_required(&error) => {
                let elevation = self.spawn_elevated_worker(source, wake_thread, wake_message)?;
                Ok(LaunchOutcome::Elevating(elevation))
            }
            Err(error) => Err(error),
        }
    }

    fn spawn_elevated_worker(
        &self,
        source: LaunchSource<'_>,
        wake_thread: u32,
        wake_message: u32,
    ) -> Result<PendingElevation> {
        let configured =
            matches!(source, LaunchSource::Launcher(id) if self.launchers.contains_key(id));
        let (launcher_id, label, executable, arguments, directory) = match source {
            LaunchSource::Launcher(launcher_id) => {
                let launcher = self.launcher(launcher_id).context("unknown launcher ID")?;
                if configured {
                    launcher.validate()?;
                }
                match &launcher.target {
                    LauncherTarget::Executable {
                        executable,
                        arguments,
                        directory,
                    } => (
                        Some(launcher_id.to_owned()),
                        launcher.label.clone(),
                        executable.clone(),
                        arguments.clone(),
                        directory
                            .clone()
                            .or_else(|| executable.parent().map(Path::to_path_buf)),
                    ),
                    LauncherTarget::AppUserModelId(_) => {
                        anyhow::bail!("packaged application activation does not use Shell runas")
                    }
                }
            }
            LaunchSource::Path(path) => {
                ensure!(self.launch_by_path, "launch by path is disabled");
                anyremote_session::validate_executable_path(path)?;
                let executable = PathBuf::from(path);
                let label = executable
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .filter(|label| !label.is_empty() && label.len() <= 1024)
                    .context("invalid application name")?
                    .to_owned();
                let dir = executable.parent().map(Path::to_path_buf);
                (None, label, executable, Vec::new(), dir)
            }
        };

        let pins = if configured {
            None
        } else {
            let image = crate::local_executable::Image::open(&executable)?;
            let dir_pin = directory
                .as_deref()
                .filter(|dir| Some(*dir) != executable.parent())
                .map(|dir| {
                    crate::local_executable::retain(dir, true, false)
                        .context("local application working directory is unavailable")
                })
                .transpose()?;
            Some((image, dir_pin))
        };

        let shell_exe = crate::broker_launch::shell_path(&executable)?;
        let exe_wide = wide(shell_exe.as_os_str())?;
        let params_wide = arguments_line(&arguments)?;
        let dir_wide = directory
            .as_deref()
            .map(|p| crate::broker_launch::shell_path(p).and_then(|sp| wide(sp.as_os_str())))
            .transpose()?;

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("anyremote-elevated-launch".into())
            .spawn(move || {
                let _retained_pins = pins;
                let outcome = run_shell_elevate(&exe_wide, &params_wide, dir_wide.as_deref());
                let _ = tx.send(outcome);
                if wake_thread != 0 {
                    native::wake_thread(wake_thread, wake_message);
                }
            })
            .context("start elevated launch worker")?;

        Ok(PendingElevation {
            launcher_id,
            label,
            receiver: rx,
        })
    }

    pub fn complete_elevated(
        &mut self,
        id: u64,
        elevating_remaining: usize,
        launcher_id: Option<String>,
        label: String,
        lease: Option<native::ProcessLease>,
    ) -> Result<(AppInfo, bool)> {
        ensure!(
            self.apps.len().saturating_add(elevating_remaining) < MAX_APPS,
            "active APP limit reached"
        );
        if let Some(lease) = lease {
            let pid = lease.pid();
            let watch = ProcessExitWatch::new(&lease, self.notifications.port.clone(), id)?;
            let mut members = BTreeMap::new();
            members.insert(pid, lease.duplicate()?);
            let info = AppInfo {
                app_id: id,
                launcher_id,
                label,
                process_id: Some(pid),
                state: AppState::Running,
            };
            self.apps.insert(
                id,
                Application {
                    info: info.clone(),
                    lifetime: Lifetime::Process {
                        lease,
                        _watch: watch,
                    },
                    members,
                    last_reported_pids: None,
                },
            );
            self.notifications.changed.store(true, Ordering::Release);
            Ok((info, true))
        } else {
            Ok((
                AppInfo {
                    app_id: id,
                    launcher_id,
                    label,
                    process_id: None,
                    state: AppState::Running,
                },
                false,
            ))
        }
    }

    pub fn launch(&mut self, id: u64, source: LaunchSource<'_>) -> Result<AppInfo> {
        ensure!(self.apps.len() < MAX_APPS, "active APP limit reached");
        let configured =
            matches!(source, LaunchSource::Launcher(id) if self.launchers.contains_key(id));
        let plan = match source {
            LaunchSource::Launcher(launcher_id) => {
                let launcher = self.launcher(launcher_id).context("unknown launcher ID")?;
                if configured {
                    launcher.validate()?;
                }
                match &launcher.target {
                    LauncherTarget::Executable {
                        executable,
                        arguments,
                        directory,
                    } => LaunchPlan::Program(Program {
                        launcher_id: Some(launcher_id),
                        label: &launcher.label,
                        executable,
                        arguments,
                        directory: directory.as_deref().or_else(|| executable.parent()),
                    }),
                    LauncherTarget::AppUserModelId(aumid) => LaunchPlan::Packaged {
                        launcher_id,
                        label: &launcher.label,
                        aumid,
                    },
                }
            }
            LaunchSource::Path(path) => {
                ensure!(self.launch_by_path, "launch by path is disabled");
                anyremote_session::validate_executable_path(path)?;
                let executable = Path::new(path);
                let label = executable
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .filter(|label| !label.is_empty() && label.len() <= 1024)
                    .context("invalid application name")?;
                LaunchPlan::Program(Program {
                    launcher_id: None,
                    label,
                    executable,
                    arguments: &[],
                    directory: executable.parent(),
                })
            }
        };

        let program = match plan {
            LaunchPlan::Packaged {
                launcher_id,
                label,
                aumid,
            } => {
                let pid = activate_packaged_application(aumid)?;
                let lease = native::ProcessLease::open(pid)
                    .context("retain activated packaged application")?;
                let watch = ProcessExitWatch::new(&lease, self.notifications.port.clone(), id)?;
                let mut members = BTreeMap::new();
                members.insert(pid, lease.duplicate()?);
                let info = AppInfo {
                    app_id: id,
                    launcher_id: Some(launcher_id.to_owned()),
                    label: label.to_owned(),
                    process_id: Some(pid),
                    state: AppState::Running,
                };
                self.apps.insert(
                    id,
                    Application {
                        info: info.clone(),
                        lifetime: Lifetime::Process {
                            lease,
                            _watch: watch,
                        },
                        members,
                        last_reported_pids: None,
                    },
                );
                self.notifications.changed.store(true, Ordering::Release);
                return Ok(info);
            }
            LaunchPlan::Program(program) => program,
        };

        // A discovered or directly selected image must still be a local executable
        // at launch time. Keep its path pinned through CreateProcessW.
        let _pins = if configured {
            None
        } else {
            let image = crate::local_executable::Image::open(program.executable)?;
            let directory = program
                .directory
                .filter(|directory| Some(*directory) != program.executable.parent())
                .map(|directory| {
                    crate::local_executable::retain(directory, true, false)
                        .context("local application working directory is unavailable")
                })
                .transpose()?;
            Some((image, directory))
        };
        let mut command = command_line(program.executable, program.arguments)?;
        let executable = wide(program.executable.as_os_str())?;
        let directory = program.directory.map(|p| wide(p.as_os_str())).transpose()?;
        // SAFETY: creates an unnamed job owned only by this APP host.
        let job = Handle(unsafe { CreateJobObjectW(None, PCWSTR::null())? });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = MAX_PROCESSES as u32;
        let port = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: id as usize as *mut _,
            CompletionPort: self.notifications.port.0,
        };
        // SAFETY: typed records are valid for these job information classes.
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            )?;
            SetInformationJobObject(
                job.0,
                JobObjectAssociateCompletionPortInformation,
                (&port as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                size_of_val(&port) as u32,
            )?;
        }
        let mut process = PROCESS_INFORMATION::default();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        // Native tests exercise the same launch/stdio path without displaying
        // test-only console windows on the developer's desktop.
        #[cfg(test)]
        let startup = STARTUPINFOW {
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: windows::Win32::UI::WindowsAndMessaging::SW_HIDE.0 as u16,
            ..startup
        };
        // Lower both thread impersonation (for AppExecLink / packaged COM broker
        // handoffs such as Windows 11 Notepad and Windows Terminal) and the
        // child primary token (for direct Win32 executables) to Medium IL
        // without TokenUIAccess so launched apps never inherit the host's
        // UIAccess integrity level (0x3010).
        {
            let _medium = MediumUserImpersonation::enter()?;
            let medium_primary = medium_primary_token().ok().flatten();
            let flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE;
            let dir = directory
                .as_ref()
                .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr()));
            let created = if let Some(primary) = medium_primary.as_ref() {
                // SAFETY: explicit executable, bounded Windows-quoted command line,
                // and a lowered Medium-IL primary copy of our own user token;
                // generic handle inheritance is disabled.
                unsafe {
                    CreateProcessAsUserW(
                        Some(primary.0),
                        PCWSTR(executable.as_ptr()),
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        false,
                        flags,
                        None,
                        dir,
                        &startup,
                        &mut process,
                    )
                }
            } else {
                // SAFETY: explicit executable and bounded Windows-quoted command line;
                // generic handle inheritance is disabled.
                unsafe {
                    CreateProcessW(
                        PCWSTR(executable.as_ptr()),
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        false,
                        flags,
                        None,
                        dir,
                        &startup,
                        &mut process,
                    )
                }
            };
            created?;
        }
        let root = Handle(process.hProcess);
        let thread = Handle(process.hThread);
        let start = (|| -> Result<()> {
            // SAFETY: the newly created process has not executed user code.
            unsafe {
                AssignProcessToJobObject(job.0, root.0)?;
                ensure!(
                    ResumeThread(thread.0) != u32::MAX,
                    "resume APP failed: {}",
                    windows::core::Error::from_thread()
                );
            }
            Ok(())
        })();
        if let Err(error) = start {
            // SAFETY: only our newly created, not successfully released process
            // is terminated. Existing APPs are never killed by launch rollback.
            unsafe {
                TerminateProcess(root.0, 1).context("rollback failed APP launch")?;
                ensure!(
                    WaitForSingleObject(root.0, 3000) == windows::Win32::Foundation::WAIT_OBJECT_0,
                    "failed APP launch rollback exit is unconfirmed (PID {})",
                    process.dwProcessId
                );
            }
            return Err(error);
        }
        let info = AppInfo {
            app_id: id,
            launcher_id: program.launcher_id.map(str::to_owned),
            label: program.label.to_owned(),
            process_id: Some(process.dwProcessId),
            state: AppState::Running,
        };
        self.apps.insert(
            id,
            Application {
                info: info.clone(),
                lifetime: Lifetime::Job { job, root },
                members: BTreeMap::new(),
                last_reported_pids: None,
            },
        );
        self.notifications.changed.store(true, Ordering::Release);
        Ok(info)
    }
    pub fn request_close(&mut self, app: u64) -> Result<AppInfo> {
        let app = self.apps.get_mut(&app).context("unknown managed APP")?;
        app.info.state = AppState::CloseRequested;
        Ok(app.info.clone())
    }
    pub fn observe(&mut self, force: bool) -> Result<Observation> {
        self.sync_installed();
        ensure!(
            !self.notifications.failed.load(Ordering::Acquire),
            "APP lifecycle notification worker failed"
        );
        let mut observation = Observation {
            members: Vec::new(),
            exited: Vec::new(),
        };
        if !self.notifications.changed.swap(false, Ordering::AcqRel) && !force {
            return Ok(observation);
        }
        for (&id, app) in &mut self.apps {
            if app.empty()? {
                observation.exited.push((id, app.exit_code()));
            } else {
                let pids = app.processes()?;
                if force || app.last_reported_pids.as_ref() != Some(&pids) {
                    app.last_reported_pids = Some(pids);
                    observation.members.push((
                        id,
                        app.members
                            .values()
                            .map(native::ProcessLease::duplicate)
                            .collect::<Result<_>>()?,
                    ));
                }
            }
        }
        for &(id, _) in &observation.exited {
            self.apps.remove(&id);
        }
        Ok(observation)
    }
}

fn squirrel_process_start_target(executable: &Path, arguments: &[String]) -> Option<PathBuf> {
    let is_updater = executable
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("Update.exe"));
    if !is_updater {
        return None;
    }

    let mut iter = arguments.iter();
    let target_name = loop {
        let arg = iter.next()?;
        if arg.eq_ignore_ascii_case("--processStart") {
            break iter.next()?.as_str();
        }
        if let Some((flag, value)) = arg.split_once('=')
            && flag.eq_ignore_ascii_case("--processStart")
        {
            break value;
        }
    };

    let target_name = target_name.trim();
    if target_name.is_empty()
        || target_name.contains(['\\', '/', ':', '\0'])
        || target_name == "."
        || target_name == ".."
        || !target_name
            .get(target_name.len().saturating_sub(4)..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"))
    {
        return None;
    }

    let parent = executable.parent()?;
    let canonical_parent = std::fs::canonicalize(parent)
        .ok()
        .and_then(|canon| {
            canon
                .to_str()
                .and_then(|s| s.strip_prefix(r"\\?\"))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| parent.to_path_buf());
    Some(canonical_parent.join(target_name))
}

fn activate_packaged_application(aumid: &str) -> Result<u32> {
    ensure!(
        crate::app_identity::is_packaged_aumid(aumid),
        "invalid packaged AppUserModelId"
    );
    activate_aumid(aumid)
}

/// Activates a packaged MSIX/UWP or Start-Menu-registered Win32 AppUserModelId
/// via Windows' out-of-process `ApplicationActivationManager`.
pub(crate) fn activate_aumid(aumid: &str) -> Result<u32> {
    let trimmed = aumid.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_control),
        "invalid AppUserModelId"
    );
    let wide = wide(OsStr::new(trimmed))?;

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances CoInitializeEx initialized by this helper.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    // Ensure COM is initialized even on ad-hoc helper threads (such as
    // notification fallback activation); tolerate RPC_E_CHANGED_MODE when a
    // caller already initialized COM in another apartment model.
    // SAFETY: pairs CoInitializeEx with CoUninitialize on this thread only when S_OK/S_FALSE.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _com = if com_hr.is_ok() {
        ComGuard(true)
    } else if com_hr == RPC_E_CHANGED_MODE {
        ComGuard(false)
    } else {
        return Err(windows::core::Error::from(com_hr))
            .context("initialize COM for AUMID activation");
    };

    // SAFETY: permits the Windows activation broker to foreground the newly activated app.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    let _medium = MediumUserImpersonation::enter()?;

    // SAFETY: instantiates the system's out-of-proc ApplicationActivationManager COM server.
    let manager: IApplicationActivationManager = unsafe {
        CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
            .or_else(|_| CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL))
    }
    .context("open ApplicationActivationManager")?;

    // SAFETY: `wide` is a validated NUL-terminated UTF-16 AUMID with no raw arguments.
    let pid =
        unsafe { manager.ActivateApplication(PCWSTR(wide.as_ptr()), PCWSTR::null(), AO_NONE) }
            .context("activate application by AUMID")?;
    ensure!(pid != 0, "application activation returned PID 0");
    Ok(pid)
}

fn wide(value: &OsStr) -> Result<Vec<u16>> {
    let mut value: Vec<_> = value.encode_wide().collect();
    ensure!(
        !value.contains(&0) && value.len() < 32767,
        "invalid Windows path/argument"
    );
    value.push(0);
    Ok(value)
}
fn quote(value: &OsStr, output: &mut Vec<u16>) {
    output.push(b'"' as u16);
    let mut slashes = 0;
    for unit in value.encode_wide() {
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        output.extend(std::iter::repeat_n(
            b'\\' as u16,
            if unit == b'"' as u16 {
                slashes * 2 + 1
            } else {
                slashes
            },
        ));
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    output.push(b'"' as u16);
}
fn command_line(executable: &Path, arguments: &[String]) -> Result<Vec<u16>> {
    let mut output = Vec::new();
    quote(executable.as_os_str(), &mut output);
    for arg in arguments {
        output.push(b' ' as u16);
        quote(OsStr::new(arg), &mut output);
    }
    ensure!(
        !output.contains(&0) && output.len() < 32767,
        "APP command line exceeds Windows limit"
    );
    output.push(0);
    Ok(output)
}

fn arguments_line(arguments: &[String]) -> Result<Vec<u16>> {
    let mut output = Vec::new();
    for (index, arg) in arguments.iter().enumerate() {
        if index > 0 {
            output.push(b' ' as u16);
        }
        quote(OsStr::new(arg), &mut output);
    }
    ensure!(
        !output.contains(&0) && output.len() < 32767,
        "APP arguments exceed Windows limit"
    );
    output.push(0);
    Ok(output)
}

fn is_elevation_required(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|native| native.code() == HRESULT::from_win32(ERROR_ELEVATION_REQUIRED.0))
}

fn run_shell_elevate(
    executable: &[u16],
    parameters: &[u16],
    directory: Option<&[u16]>,
) -> ElevatedOutcome {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances CoInitializeEx on this dedicated worker thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
    // SAFETY: initializes a private STA on this dedicated worker thread for ShellExecuteExW.
    let com_init =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok() };
    if let Err(error) = com_init {
        return ElevatedOutcome::Failed(error.into());
    }
    let _apartment = Apartment;

    // SAFETY: allows the UAC prompt and resulting elevated GUI application to take foreground.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    let _medium = match MediumUserImpersonation::enter() {
        Ok(guard) => guard,
        Err(error) => return ElevatedOutcome::Failed(error),
    };

    let verb: [u16; 6] = [
        b'r' as u16,
        b'u' as u16,
        b'n' as u16,
        b'a' as u16,
        b's' as u16,
        0,
    ];
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(executable.as_ptr()),
        lpParameters: if parameters.len() > 1 {
            PCWSTR(parameters.as_ptr())
        } else {
            PCWSTR::null()
        },
        lpDirectory: directory.map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: all UTF-16 buffers outlive this synchronous ShellExecuteExW call.
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            return ElevatedOutcome::Cancelled;
        }
        return ElevatedOutcome::Failed(
            anyhow::Error::from(error).context("launch elevated application"),
        );
    }
    if info.hProcess.is_invalid() || info.hProcess.0.is_null() {
        return ElevatedOutcome::Started(None);
    }
    // SAFETY: SEE_MASK_NOCLOSEPROCESS transferred ownership of info.hProcess to us.
    match unsafe { native::ProcessLease::from_owned_raw(info.hProcess) } {
        Ok(lease) => ElevatedOutcome::Started(Some(lease)),
        Err(error) => ElevatedOutcome::Failed(error),
    }
}

/// Returns `true` when the host process runs with `TokenUIAccess = 1` on a
/// non-elevated split-token logon (`0x3010` / `0x2010`), so shell launches
/// should drop back to standard Medium integrity without UIAccess.
pub(crate) fn is_non_elevated_uiaccess() -> bool {
    let mut proc_token = HANDLE::default();
    // SAFETY: read-only query of the current process primary token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut proc_token) }.is_err() {
        return false;
    }
    let proc_token = Handle(proc_token);
    is_non_elevated_uiaccess_token(proc_token.0).unwrap_or(false)
}

fn is_non_elevated_uiaccess_token(proc_token: HANDLE) -> Result<bool> {
    use std::mem::size_of;
    let mut ui_access = 0u32;
    let mut ret_len = 0u32;
    // SAFETY: read 4-byte TokenUIAccess flag.
    unsafe {
        GetTokenInformation(
            proc_token,
            TokenUIAccess,
            Some((&raw mut ui_access).cast()),
            size_of::<u32>() as u32,
            &mut ret_len,
        )
        .context("query host TokenUIAccess")?;
    }
    if ui_access == 0 {
        return Ok(false);
    }

    let mut elevation = TOKEN_ELEVATION::default();
    // SAFETY: read TokenElevation structure.
    unsafe {
        GetTokenInformation(
            proc_token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .context("query host TokenElevation")?;
    }
    Ok(elevation.TokenIsElevated == 0)
}

fn duplicate_lowered_medium_token(token_type: TOKEN_TYPE) -> Result<Option<Handle>> {
    use std::mem::size_of;
    let mut proc_token = HANDLE::default();
    // SAFETY: open current process primary token for read + duplicate.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut proc_token,
        )
        .context("open current process token")?;
    }
    let proc_token = Handle(proc_token);
    if !is_non_elevated_uiaccess_token(proc_token.0)? {
        return Ok(None);
    }

    let mut dup = HANDLE::default();
    // SAFETY: duplicate process token into the requested impersonation or primary token.
    unsafe {
        DuplicateTokenEx(
            proc_token.0,
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            token_type,
            &mut dup,
        )
        .context("duplicate medium token")?;
    }
    let dup = Handle(dup);

    let zero = 0u32;
    // SAFETY: clear TokenUIAccess on the duplicated token.
    unsafe {
        SetTokenInformation(
            dup.0,
            TokenUIAccess,
            (&raw const zero).cast(),
            size_of::<u32>() as u32,
        )
        .context("clear TokenUIAccess on lowered medium token")?;
    }

    let sid_wide = wide(OsStr::new("S-1-16-8192"))?;
    let mut raw_sid = PSID::default();
    // SAFETY: parse Medium mandatory integrity SID; freed via LocalFree on drop.
    unsafe {
        ConvertStringSidToSidW(PCWSTR(sid_wide.as_ptr()), &mut raw_sid)
            .context("parse Medium integrity SID")?;
    }
    struct SidGuard(PSID);
    impl Drop for SidGuard {
        fn drop(&mut self) {
            // SAFETY: ConvertStringSidToSidW allocated raw_sid with LocalAlloc.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    let _sid_guard = SidGuard(raw_sid);

    // SAFETY: raw_sid is valid for GetLengthSid.
    let sid_len = unsafe { GetLengthSid(raw_sid) } as usize;
    let header_len = size_of::<TOKEN_MANDATORY_LABEL>();
    let total_bytes = header_len + sid_len;
    let mut storage = vec![0usize; total_bytes.div_ceil(size_of::<usize>())];
    // SAFETY: contiguous aligned buffer containing TOKEN_MANDATORY_LABEL + SID bytes.
    unsafe {
        let base_ptr = storage.as_mut_ptr().cast::<u8>();
        let sid_dst = base_ptr.add(header_len);
        std::ptr::copy_nonoverlapping(raw_sid.0.cast::<u8>(), sid_dst, sid_len);
        storage
            .as_mut_ptr()
            .cast::<TOKEN_MANDATORY_LABEL>()
            .write(TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES {
                    Sid: PSID(sid_dst.cast()),
                    Attributes: SE_GROUP_INTEGRITY as u32,
                },
            });
        SetTokenInformation(
            dup.0,
            TokenIntegrityLevel,
            storage.as_ptr().cast(),
            total_bytes as u32,
        )
        .context("lower duplicated token to Medium integrity")?;
    }

    Ok(Some(dup))
}

fn medium_primary_token() -> Result<Option<Handle>> {
    duplicate_lowered_medium_token(TokenPrimary)
}

/// Temporarily impersonates a Medium-integrity (`S-1-16-8192`), non-UIAccess
/// token on the calling thread whenever the host itself runs with
/// `TokenUIAccess = 1` (`S-1-16-12304`). This prevents `DcomLaunch` / `AppInfo`
/// from propagating UIAccess to MSIX or `AppExecLink` user applications.
pub(crate) struct MediumUserImpersonation {
    active: bool,
}

impl MediumUserImpersonation {
    pub(crate) fn enter() -> Result<Self> {
        let Some(imp) = duplicate_lowered_medium_token(TokenImpersonation)? else {
            return Ok(Self { active: false });
        };
        // SAFETY: applies the lowered Medium impersonation token to the calling thread.
        unsafe {
            SetThreadToken(None, Some(imp.0)).context("apply Medium thread impersonation")?;
        }
        Ok(Self { active: true })
    }
}

impl Drop for MediumUserImpersonation {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: revert temporary Medium impersonation on the calling thread.
            unsafe {
                let _ = SetThreadToken(None, None);
            }
        }
    }
}

#[cfg(test)]
mod tests;
