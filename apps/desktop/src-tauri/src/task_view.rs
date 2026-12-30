//! An explicit launcher action can place its own full-screen viewer on a Task View
//! desktop. Persist only GUIDs returned by creation. Names belong to the user after
//! creation, and desktop indices can change whenever the user reorders Task View.
mod worker;
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, TryLockError},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance},
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW},
        },
        UI::{
            Shell::{IVirtualDesktopManager, VirtualDesktopManager},
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
                IsWindowVisible,
            },
        },
    },
    core::{GUID, w},
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Enter {
    Switched,
    Cancelled,
}

#[derive(Debug)]
pub(crate) struct Error {
    reason: String,
    can_fallback: bool,
}

impl Error {
    pub(crate) fn can_fallback(&self) -> bool {
        self.can_fallback
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Error {}

trait Desktops {
    fn current(&self) -> Result<Uuid, String>;
    fn window(&self) -> Result<Uuid, String>;
    fn on_current(&self) -> bool;
    fn list(&self) -> Result<Vec<Uuid>, String>;
    fn create(&self) -> Result<Uuid, String>;
    fn name(&self, id: Uuid, name: &str) -> Result<(), String>;
    fn place(&self, id: Uuid) -> Result<(), String>;
    fn switch(&self, id: Uuid, origin: Uuid) -> Result<(), String>;
}

#[derive(Default)]
struct Bindings {
    ids: BTreeMap<String, Uuid>,
    origins: BTreeMap<String, Uuid>,
    dirty: bool,
}

pub(crate) struct TaskView {
    directory: PathBuf,
    bindings: Mutex<Option<Bindings>>,
    worker: worker::Worker,
}

impl TaskView {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            directory: config_dir,
            bindings: Mutex::default(),
            worker: worker::Worker::default(),
        }
    }

    /// Switches to the adjacent Windows Task View virtual desktop (`-1` left, `+1` right).
    pub(crate) fn switch_adjacent(&self, delta: isize) {
        if !is_task_view_supported() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let _ = self.worker.call(deadline, move |permit| {
            let desktops = winvd::get_desktops().map_err(|e| format!("{e:?}"))?;
            let current = current_desktop()?;
            let ids: Vec<Uuid> = desktops
                .into_iter()
                .map(|d| desktop_id(Ok(d)))
                .collect::<winvd::Result<Vec<_>>>()
                .map_err(|e| format!("{e:?}"))?;
            let Some(pos) = ids.iter().position(|&id| id == current) else {
                return Ok(());
            };
            let next = pos as isize + delta;
            if next < 0 || (next as usize) >= ids.len() {
                return Ok(());
            }
            permit.check()?;
            let target = ids[next as usize];
            winvd::switch_desktop(winvd_core::GUID::from_u128(target.as_u128()))
                .map_err(|e| format!("{e:?}"))
        });
    }

    /// Run on the viewer's COM-initialized GUI thread. The intent check is valid
    /// until SwitchDesktop: after a successful switch the launcher loses focus.
    pub(crate) fn enter(
        &self,
        remote_id: &str,
        name: &str,
        hwnd: HWND,
        current_intent: &dyn Fn() -> bool,
    ) -> Result<Enter, Error> {
        // SAFETY: remember the initiating foreground window for the worker's
        // final check; no handle ownership or keyboard input crosses threads.
        let foreground = unsafe { GetForegroundWindow() }.0 as isize;
        let activation = crate::launcher::activation();
        if !current_intent() {
            return Ok(Enter::Cancelled);
        }
        if !owned_viewer(hwnd) {
            return Err(Error {
                reason: "远程桌面窗口已变化。".into(),
                can_fallback: false,
            });
        }
        // SAFETY: the caller is on the initialized viewer apartment. The COM
        // interface never escapes this call or crosses an apartment boundary.
        let manager: IVirtualDesktopManager = unsafe {
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)
        }
        .map_err(|e| Error {
            reason: format!("无法连接 Windows 任务视图：{e}"),
            can_fallback: visibly_uncloaked(hwnd),
        })?;
        let shell = Shell {
            hwnd,
            manager,
            foreground,
            activation,
            worker: &self.worker,
            // One interactive request has a shared deadline, including lookup,
            // desktop creation and activation during Explorer recovery.
            deadline: Instant::now() + Duration::from_secs(3),
        };
        let error = |reason| Error {
            reason,
            can_fallback: shell.on_current(),
        };
        let (build, revision) = windows_build().map_err(error)?;
        if !supported(build, revision) {
            return Err(error(format!(
                "任务视图尚未适配 Windows {build}.{revision}。"
            )));
        }
        self.enter_with(remote_id, name, current_intent, &shell)
    }

    fn enter_with(
        &self,
        remote_id: &str,
        name: &str,
        intent: &dyn Fn() -> bool,
        shell: &impl Desktops,
    ) -> Result<Enter, Error> {
        let error = |reason| Error {
            reason,
            can_fallback: shell.on_current(),
        };
        // Explorer can send synchronous messages back to a viewer during a COM
        // call. Never block one viewer's message pump on another viewer's lock.
        let mut state = match self.bindings.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                return Err(error("任务视图正在处理另一次打开请求。".into()));
            }
            Err(TryLockError::Poisoned(_)) => return Err(error("桌面绑定状态不可用。".into())),
        };
        let origin = shell.current().map_err(error)?;
        let original_window = shell.window().map_err(error)?;
        if !intent() {
            return Ok(Enter::Cancelled);
        }
        let bindings = match &mut *state {
            Some(loaded) => loaded,
            slot @ None => slot.insert(
                Bindings::load(&self.directory)
                    .map_err(|e| error(format!("无法读取桌面绑定：{e}")))?,
            ),
        };
        let available = shell.list().map_err(error)?;
        if !available.contains(&origin) {
            return Err(error("Windows 任务视图正在更新桌面列表。".into()));
        }
        let saved = bindings
            .ids
            .get(remote_id)
            .copied()
            .filter(|id| available.contains(id));
        let target = if let Some(id) = saved {
            if bindings.dirty {
                bindings
                    .persist(&self.directory)
                    .map_err(|e| error(format!("无法保存桌面绑定：{e}")))?;
            }
            id
        } else {
            // Test storage before creating a real desktop. On a failed final
            // write keep the known GUID in memory and retry persistence on reuse.
            let file = pending_file(&self.directory)
                .map_err(|e| error(format!("无法保存桌面绑定：{e}")))?;
            if !intent() || shell.current().map_err(error)? != origin {
                return Ok(Enter::Cancelled);
            }
            let id = shell.create().map_err(error)?;
            bindings.ids.insert(remote_id.to_owned(), id);
            bindings.dirty = true;
            if let Err(reason) = shell.name(id, name) {
                diagnostic!("Could not name the new remote Task View desktop: {reason}");
            }
            bindings
                .commit(file, &self.directory)
                .map_err(|e| error(format!("无法保存桌面绑定：{e}")))?;
            id
        };

        if !intent() || shell.current().map_err(error)? != origin {
            return Ok(Enter::Cancelled);
        }
        if original_window != target
            && let Err(reason) = shell.place(target)
        {
            return self.fallback(shell, origin, target, original_window, reason, intent);
        }
        if shell.window().map_err(error)? != target {
            return self.fallback(
                shell,
                origin,
                target,
                original_window,
                "窗口未移到指定的任务视图桌面。".into(),
                intent,
            );
        }
        if !intent() || shell.current().map_err(error)? != origin {
            return Ok(Enter::Cancelled);
        }
        if origin != target
            && let Err(reason) = shell.switch(target, origin)
        {
            // RPC failure can be delivered after Explorer performed the action.
            // Verify its outcome before deciding the viewer needs a fallback.
            if shell.current().ok() != Some(target) {
                return self.fallback(shell, origin, target, original_window, reason, intent);
            }
        }
        // A user can switch again during Shell activation. Never chase them
        // with a second switch or focus a window from an inactive desktop.
        let window = shell.window().map_err(error)?;
        let current = shell.current().map_err(error)?;
        if current == origin && current != target && intent() {
            return self.fallback(
                shell,
                origin,
                target,
                original_window,
                "Windows 未确认任务视图桌面切换。".into(),
                intent,
            );
        }
        if current != target || window != target || (origin == target && !intent()) {
            return Ok(Enter::Cancelled);
        }
        if origin != target {
            bindings.origins.insert(remote_id.to_owned(), origin);
        }
        Ok(Enter::Switched)
    }

    /// Move an owned top-level window (such as the resident launcher) onto the
    /// active virtual desktop when the user invokes it from another Task View
    /// desktop, avoiding an unwanted desktop jump on `SetForegroundWindow`.
    pub(crate) fn place_on_current_desktop(&self, hwnd: HWND) {
        if !is_task_view_supported() {
            return;
        }
        // SAFETY: the caller runs on a COM-initialized GUI thread and owns `hwnd`.
        let Ok(manager): Result<IVirtualDesktopManager, _> =
            (unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL) })
        else {
            return;
        };
        // SAFETY: read-only check for our own top-level HWND.
        if unsafe { manager.IsWindowOnCurrentVirtualDesktop(hwnd) }.is_ok_and(|here| here.as_bool())
        {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        let Ok(current) = self.worker.call(deadline, |_| current_desktop()) else {
            return;
        };
        // SAFETY: move only our own HWND to the currently active virtual desktop GUID.
        let _ = unsafe { manager.MoveWindowToDesktop(hwnd, &GUID::from_u128(current.as_u128())) };
    }

    /// When switching from Full Desktop mode back to a standalone APP window,
    /// return from the remote's dedicated virtual desktop to the user's prior
    /// working desktop (if the user is still on the dedicated desktop) and place
    /// the standalone APP window on that destination desktop.
    pub(crate) fn leave_for_window(
        &self,
        remote_id: &str,
        hwnd: HWND,
        current_intent: &dyn Fn() -> bool,
    ) {
        if !current_intent() || !owned_viewer(hwnd) {
            return;
        }
        let Ok((build, revision)) = windows_build() else {
            return;
        };
        if !supported(build, revision) {
            return;
        }
        // SAFETY: caller runs on the viewer's COM-initialized GUI thread.
        let Ok(manager): Result<IVirtualDesktopManager, _> =
            (unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL) })
        else {
            return;
        };
        // SAFETY: capture current foreground window for switch safety guard.
        let foreground = unsafe { GetForegroundWindow() }.0 as isize;
        let shell = Shell {
            hwnd,
            manager,
            foreground,
            activation: crate::launcher::activation(),
            worker: &self.worker,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let _ = self.leave_with(remote_id, true, current_intent, &shell);
    }

    /// Return from the remote's dedicated virtual desktop when the user
    /// explicitly closes Full Desktop mode while still viewing that desktop.
    pub(crate) fn leave_without_window(&self, remote_id: &str) {
        let Ok((build, revision)) = windows_build() else {
            return;
        };
        if !supported(build, revision) {
            return;
        }
        let Ok(mut state) = self.bindings.try_lock() else {
            return;
        };
        let bindings = match &mut *state {
            Some(loaded) => loaded,
            slot @ None => match Bindings::load(&self.directory) {
                Ok(loaded) => slot.insert(loaded),
                Err(_) => return,
            },
        };
        let Some(&target) = bindings.ids.get(remote_id) else {
            return;
        };
        let saved_origin = bindings.origins.get(remote_id).copied();
        let deadline = Instant::now() + Duration::from_secs(2);
        let _ = self.worker.call(deadline, move |permit| {
            let current = current_desktop()?;
            if current != target {
                return Ok(());
            }
            let available: Vec<Uuid> = winvd::get_desktops()
                .and_then(|ds| ds.into_iter().map(|d| desktop_id(Ok(d))).collect())
                .map_err(|e| format!("{e:?}"))?;
            let destination = saved_origin
                .filter(|o| *o != target && available.contains(o))
                .or_else(|| available.into_iter().find(|d| *d != target));
            if let Some(dest) = destination {
                permit.check()?;
                let _ = winvd::switch_desktop(winvd_core::GUID::from_u128(dest.as_u128()));
            }
            Ok(())
        });
    }

    fn leave_with(
        &self,
        remote_id: &str,
        place_window: bool,
        intent: &dyn Fn() -> bool,
        shell: &impl Desktops,
    ) -> Result<(), String> {
        if !intent() {
            return Ok(());
        }
        let mut state = self
            .bindings
            .try_lock()
            .map_err(|_| "任务视图忙。".to_owned())?;
        let bindings = match &mut *state {
            Some(loaded) => loaded,
            slot @ None => slot.insert(
                Bindings::load(&self.directory).map_err(|e| format!("无法读取桌面绑定：{e}"))?,
            ),
        };
        let current = shell.current()?;
        let target = bindings.ids.get(remote_id).copied();
        if Some(current) == target {
            let available = shell.list()?;
            let destination = bindings
                .origins
                .get(remote_id)
                .copied()
                .filter(|o| Some(*o) != target && available.contains(o))
                .or_else(|| available.into_iter().find(|d| Some(*d) != target));
            if let Some(dest) = destination {
                if place_window && shell.window().ok() != Some(dest) {
                    let _ = shell.place(dest);
                }
                if intent() {
                    let _ = shell.switch(dest, current);
                }
                return Ok(());
            }
        }
        if place_window && !shell.on_current() {
            let _ = shell.place(current);
        }
        Ok(())
    }

    fn fallback(
        &self,
        shell: &impl Desktops,
        origin: Uuid,
        target: Uuid,
        original_window: Uuid,
        reason: String,
        intent: &dyn Fn() -> bool,
    ) -> Result<Enter, Error> {
        if !intent() {
            return Ok(Enter::Cancelled);
        }
        let current = shell.current().map_err(|read| Error {
            reason: format!("{reason}；{read}"),
            can_fallback: shell.on_current(),
        })?;
        if current != origin {
            return Ok(Enter::Cancelled);
        }
        let window = shell.window().ok();
        if window != Some(origin) && (window == Some(target) || window == Some(original_window)) {
            // Restore only our own HWND. Never switch the shell back, and never
            // undo a move of this viewer to a third desktop by the user.
            let _ = shell.place(origin);
        }
        Err(Error {
            reason,
            can_fallback: shell.on_current(),
        })
    }
}

fn pending_file(dir: &Path) -> io::Result<NamedTempFile> {
    fs::create_dir_all(dir)?;
    NamedTempFile::new_in(dir)
}

impl Bindings {
    fn load(dir: &Path) -> io::Result<Self> {
        match File::open(dir.join("task-view-desktops.json")) {
            Ok(file) => Ok(Self {
                ids: serde_json::from_reader(file)?,
                origins: BTreeMap::new(),
                dirty: false,
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }
    fn persist(&mut self, dir: &Path) -> io::Result<()> {
        self.commit(pending_file(dir)?, dir)
    }
    fn commit(&mut self, mut file: NamedTempFile, dir: &Path) -> io::Result<()> {
        serde_json::to_writer_pretty(file.as_file_mut(), &self.ids)?;
        file.as_file().sync_all()?;
        file.persist(dir.join("task-view-desktops.json"))?;
        self.dirty = false;
        Ok(())
    }
}

struct Shell<'a> {
    hwnd: HWND,
    manager: IVirtualDesktopManager,
    foreground: isize,
    activation: u64,
    worker: &'a worker::Worker,
    deadline: Instant,
}

impl Desktops for Shell<'_> {
    fn current(&self) -> Result<Uuid, String> {
        self.worker.call(self.deadline, |_| current_desktop())
    }
    fn window(&self) -> Result<Uuid, String> {
        // SAFETY: the caller owns the top-level HWND; this is a read-only query.
        unsafe { self.manager.GetWindowDesktopId(self.hwnd) }
            .map(|id| Uuid::from_u128(id.to_u128()))
            .map_err(|e| format!("无法确定窗口所在的任务视图桌面：{e}"))
    }
    fn on_current(&self) -> bool {
        // SAFETY: this queries visibility of our viewer through the public API.
        unsafe { self.manager.IsWindowOnCurrentVirtualDesktop(self.hwnd) }
            .map_or_else(|_| visibly_uncloaked(self.hwnd), |here| here.as_bool())
    }
    fn list(&self) -> Result<Vec<Uuid>, String> {
        self.worker.call(self.deadline, |_| {
            winvd::get_desktops()
                .and_then(|ds| ds.into_iter().map(|d| desktop_id(Ok(d))).collect())
                .map_err(|e| format!("无法列出任务视图桌面：{e:?}"))
        })
    }
    fn create(&self) -> Result<Uuid, String> {
        self.worker.call(self.deadline, |request| {
            request.check()?;
            desktop_id(winvd::create_desktop()).map_err(|e| format!("无法创建任务视图桌面：{e:?}"))
        })
    }
    fn name(&self, id: Uuid, name: &str) -> Result<(), String> {
        let name = name.to_owned();
        self.worker.call(self.deadline, move |request| {
            request.check()?;
            winvd::get_desktop(winvd_core::GUID::from_u128(id.as_u128()))
                .set_name(&name)
                .map_err(|e| format!("{e:?}"))
        })
    }
    fn place(&self, id: Uuid) -> Result<(), String> {
        // SAFETY: this public API applies only to our top-level HWND. The GUID
        // lives through this call; the shell does not take a pointer to our state.
        unsafe {
            self.manager
                .MoveWindowToDesktop(self.hwnd, &GUID::from_u128(id.as_u128()))
        }
        .map_err(|e| format!("无法移动远程桌面窗口：{e}"))
    }
    fn switch(&self, id: Uuid, origin: Uuid) -> Result<(), String> {
        let foreground = self.foreground;
        let moved_self = foreground == self.hwnd.0 as isize;
        let activation = self.activation;
        self.worker.call(self.deadline, move |permit| {
            if current_desktop()? != origin {
                return Err("当前任务视图已变化。".into());
            }
            // SAFETY: this only observes the interactive foreground. The GUI
            // keeps ownership of both the launcher and the viewer HWND.
            // Note: when leaving the remote desktop with our own foreground
            // viewer HWND (`moved_self`), `MoveWindowToDesktop` moves that HWND
            // off `origin`, causing `GetForegroundWindow()` to drop to null/desktop;
            // allow the matching switch to complete unless another window took focus.
            let live_fg = unsafe { GetForegroundWindow() }.0 as isize;
            let fg_ok = live_fg == foreground || (moved_self && live_fg == 0);
            if !fg_ok || crate::launcher::activation() != activation {
                return Err("当前前台窗口已变化。".into());
            }
            permit.check()?;
            winvd::switch_desktop(winvd_core::GUID::from_u128(id.as_u128()))
                .map_err(|e| format!("无法切换到任务视图桌面：{e:?}"))
        })
    }
}

fn desktop_id(desktop: winvd::Result<winvd::Desktop>) -> winvd::Result<Uuid> {
    Ok(Uuid::from_u128(desktop?.get_id()?.to_u128()))
}

fn current_desktop() -> Result<Uuid, String> {
    desktop_id(winvd::get_current_desktop()).map_err(|e| format!("无法读取当前任务视图桌面：{e:?}"))
}

fn owned_viewer(hwnd: HWND) -> bool {
    let mut pid = 0;
    let mut class = [0; 64];
    // SAFETY: queries copy bounded data into the provided output buffers.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let len = GetClassNameW(hwnd, &mut class);
        pid == std::process::id()
            && GetAncestor(hwnd, GA_ROOT) == hwnd
            && len > 0
            && class[..len as usize]
                .iter()
                .copied()
                .eq("AnyRemoteDebugViewer".encode_utf16())
    }
}

fn visibly_uncloaked(hwnd: HWND) -> bool {
    let mut cloak = 0u32;
    // SAFETY: DWM writes the documented DWORD attribute into this local value.
    unsafe {
        IsWindowVisible(hwnd).as_bool()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloak).cast(),
                size_of_val(&cloak) as u32,
            )
            .is_ok()
            && cloak == 0
    }
}

// winvd 0.0.49 targets the private interface from 24H2 build 26100.2605. Check
// build families explicitly before calling the private Shell vtable.
fn supported(build: u32, revision: u32) -> bool {
    matches!(build, 26200 | 26300) || build == 26100 && revision >= 2605
}

fn is_task_view_supported() -> bool {
    windows_build().is_ok_and(|(build, revision)| supported(build, revision))
}

#[cfg(test)]
mod tests;

fn windows_build() -> Result<(u32, u32), String> {
    static CACHED: OnceLock<Result<(u32, u32), String>> = OnceLock::new();
    CACHED.get_or_init(query_windows_build).clone()
}

fn query_windows_build() -> Result<(u32, u32), String> {
    let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let mut build = [0u16; 32];
    let mut bytes = size_of_val(&build) as u32;
    let mut revision = 0u32;
    let mut n = size_of_val(&revision) as u32;
    // SAFETY: read bounded REG_SZ/DWORD values from the system version key.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(build.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
        .ok()
        .map_err(|e| format!("无法读取 Windows 版本：{e}"))?;
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut revision).cast()),
            Some(&mut n),
        )
        .ok()
        .map_err(|e| format!("无法读取 Windows 修订版本：{e}"))?;
    }
    let len = build.iter().position(|n| *n == 0).unwrap_or(build.len());
    let build = String::from_utf16_lossy(&build[..len])
        .parse()
        .map_err(|_| "Windows 版本格式无效。".to_owned())?;
    Ok((build, revision))
}
