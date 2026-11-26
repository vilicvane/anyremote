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
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
        System::{IO::*, JobObjects::*, Threading::*},
    },
    core::{PCWSTR, PWSTR},
};

const MAX_APPS: usize = 32;
const MAX_PROCESSES: usize = 64;

mod installed;
use installed::Installed;

#[derive(Default)]
pub(crate) struct LaunchGrants {
    pub app_search: bool,
    pub launch_by_path: bool,
}

pub(crate) enum LaunchSource<'a> {
    Launcher(&'a str),
    Path(&'a str),
}

struct Program<'a> {
    launcher_id: Option<&'a str>,
    label: &'a str,
    executable: &'a Path,
    arguments: &'a [String],
    directory: Option<&'a Path>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Launcher {
    pub id: String,
    pub label: String,
    pub executable: PathBuf,
    #[serde(default)]
    pub arguments: Vec<String>,
    pub directory: Option<PathBuf>,
}

impl Launcher {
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
            !self.label.is_empty() && self.label.len() <= 1024,
            "invalid launcher label"
        );
        ensure!(
            self.executable.is_absolute() && self.executable.is_file(),
            "launcher executable must name an existing absolute file"
        );
        ensure!(
            self.directory
                .as_ref()
                .is_none_or(|p| p.is_absolute() && p.is_dir()),
            "launcher directory must be an existing absolute directory"
        );
        ensure!(
            self.arguments.len() <= 128 && self.arguments.iter().all(|s| !s.contains('\0')),
            "invalid launcher arguments"
        );
        command_line(&self.executable, &self.arguments)?;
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

struct Application {
    info: AppInfo,
    job: Handle,
    root: Handle,
    members: BTreeMap<u32, native::ProcessLease>,
}
impl Application {
    fn processes(&mut self) -> Result<Vec<u32>> {
        // Two ULONGs followed by pointer-sized process IDs; allocation has native
        // alignment and exceeds the configured job process-count limit.
        let mut storage = vec![0usize; MAX_PROCESSES + 2];
        // SAFETY: storage is aligned and large enough for the flexible array.
        unsafe {
            QueryInformationJobObject(
                Some(self.job.0),
                JobObjectBasicProcessIdList,
                storage.as_mut_ptr().cast(),
                (storage.len() * size_of::<usize>()) as u32,
                None,
            )?;
        }
        // SAFETY: successful native query initialized the header in this buffer.
        let header = unsafe { &*storage.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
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
                IsProcessInJob(process.handle(), Some(self.job.0), &mut belongs)?;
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
    fn exit_code(&self) -> Option<u32> {
        // SAFETY: the retained original process handle prevents PID reuse.
        unsafe {
            if WaitForSingleObject(self.root.0, 0) == WAIT_TIMEOUT {
                return None;
            }
            let mut code = 0;
            GetExitCodeProcess(self.root.0, &mut code)
                .ok()
                .map(|_| code)
        }
    }
    fn empty(&self) -> Result<bool> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: this typed output has the exact native size. Job count, not a
        // notification or a disappearing root window, proves the APP ended.
        unsafe {
            QueryInformationJobObject(
                Some(self.job.0),
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&accounting) as u32,
                None,
            )?;
        }
        Ok(accounting.ActiveProcesses == 0)
    }
}

pub(crate) struct Applications {
    launchers: BTreeMap<String, Launcher>,
    installed: Option<Installed>,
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
            let definitions: Vec<Launcher> = serde_json::from_slice(&std::fs::read(path)?)?;
            ensure!(definitions.len() <= 64, "too many configured launchers");
            for launcher in definitions {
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
            .then(|| Installed::discover(launchers.keys().map(String::as_str)))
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
    pub fn search(&self, query: &str) -> Result<(Vec<LauncherInfo>, bool)> {
        anyremote_session::validate_application_query(query)?;
        Ok(self
            .installed
            .as_ref()
            .context("application search is disabled")?
            .search(query))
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
    pub fn launchers(&self) -> Vec<LauncherInfo> {
        self.launchers.values().map(Launcher::info).collect()
    }
    pub fn apps(&self) -> Vec<AppInfo> {
        self.apps.values().map(|a| a.info.clone()).collect()
    }
    pub fn launch(&mut self, id: u64, source: LaunchSource<'_>) -> Result<AppInfo> {
        ensure!(self.apps.len() < MAX_APPS, "active APP limit reached");
        let configured =
            matches!(source, LaunchSource::Launcher(id) if self.launchers.contains_key(id));
        let program = match source {
            LaunchSource::Launcher(id) => {
                let launcher = self.launcher(id).context("unknown launcher ID")?;
                if configured {
                    launcher.validate()?;
                }
                Program {
                    launcher_id: Some(id),
                    label: &launcher.label,
                    executable: &launcher.executable,
                    arguments: &launcher.arguments,
                    directory: launcher.directory.as_deref(),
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
                Program {
                    launcher_id: None,
                    label,
                    executable,
                    arguments: &[],
                    directory: executable.parent(),
                }
            }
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
        // SAFETY: explicit executable and bounded Windows-quoted command line;
        // generic handle inheritance is disabled. An independent console also
        // prevents console APPs retaining the host's redirected standard pipes;
        // GUI-subsystem APPs do not acquire a console. Suspension closes the
        // process-to-job race.
        unsafe {
            CreateProcessW(
                PCWSTR(executable.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
                None,
                directory
                    .as_ref()
                    .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                &startup,
                &mut process,
            )?;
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
                job,
                root,
                members: BTreeMap::new(),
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
                app.processes()?;
                observation.members.push((
                    id,
                    app.members
                        .values()
                        .map(native::ProcessLease::duplicate)
                        .collect::<Result<_>>()?,
                ));
            }
        }
        for &(id, _) in &observation.exited {
            self.apps.remove(&id);
        }
        Ok(observation)
    }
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

#[cfg(test)]
mod tests;
