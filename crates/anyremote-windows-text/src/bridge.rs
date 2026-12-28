//! Worker-thread bridge. No caller-side method waits on the target UI thread.
use crate::ipc::{Command, Mapping, WaitError, wide};
use anyhow::{Context, Result, ensure};
use anyremote_text::{Operation, Reply};
use anyremote_windows_control::TrackedWindow;
use std::{
    mem::transmute,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::Win32::System::DataExchange::{GlobalAddAtomW, GlobalDeleteAtom};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::CoCreateGuid, LibraryLoader::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, s, w},
};

pub(crate) fn message() -> u32 {
    // SAFETY: the constant is a null-terminated stable namespace.
    unsafe { RegisterWindowMessageW(w!("AnyRemote.Text.v1")) }
}
pub(crate) fn unique() -> Result<[u64; 2]> {
    // SAFETY: CoCreateGuid has no caller-owned pointers or apartment requirement.
    let guid = unsafe { CoCreateGuid()? };
    let value = guid.to_u128();
    Ok([(value >> 64) as u64, value as u64])
}
pub(crate) struct Bridge {
    target: TrackedWindow,
    dispatch_hwnd: HWND,
    pid: u32,
    tid: u32,
    hook: HHOOK,
    module: HMODULE,
    lease: [u64; 2],
    marker: Vec<u16>,
    marker_value: u64,
    stop: HANDLE,
    timeout: Duration,
}

/// Returns the currently focused child/root HWND, PID, and UI thread inside
/// `root`, if the foreground thread's focus currently lies within `root`.
///
/// Permits cross-process embedded child windows (such as WebView2
/// `msedgewebview2.exe` inside New Outlook `olk.exe` or UWP host frames) as
/// long as `GetAncestor(hwndFocus, GA_ROOT) == root`.
pub(crate) fn focused_dispatch_target(root: HWND) -> Option<(HWND, u32, u32)> {
    // SAFETY: Read-only Win32 focus/thread queries on live window handles.
    unsafe {
        let mut fg_gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut fg_gui).is_ok()
            && !fg_gui.hwndFocus.0.is_null()
            && GetAncestor(fg_gui.hwndFocus, GA_ROOT) == root
        {
            let mut focus_pid = 0u32;
            let focus_tid = GetWindowThreadProcessId(fg_gui.hwndFocus, Some(&mut focus_pid));
            if focus_tid != 0 && focus_pid != 0 {
                return Some((fg_gui.hwndFocus, focus_pid, focus_tid));
            }
        }
        None
    }
}

/// Resolves the UI window, PID, and thread inside `root` that actually hosts
/// text focus (for example Windows 11 Notepad's `RichEditD2DPT` child running on
/// a dedicated thread, or WebView2 `Chrome_RenderWidgetHostHWND` running in a
/// child process inside New Outlook).
///
/// Never returns an `InputHost.dll` input-site HWND (`InputSiteWindowClass` /
/// `Windows.UI.Input.InputSite.WindowClass`), because `InputHost.dll` enforces
/// WndProc integrity with `__fastfail` (`0xc0000409`) if subclassed. When the
/// focused child shares `root_tid`, always returns `(root, pid, root_tid)`.
pub(crate) fn resolve_dispatch_target(root: HWND, pid: u32, root_tid: u32) -> (HWND, u32, u32) {
    if let Some((focus_hwnd, focus_pid, focus_tid)) = focused_dispatch_target(root) {
        if focus_tid == root_tid && focus_pid == pid {
            return (root, pid, root_tid);
        }
        if !crate::uia::is_input_site_hwnd(focus_hwnd) {
            return (focus_hwnd, focus_pid, focus_tid);
        }
    }
    // SAFETY: Read-only Win32 child enumeration and thread focus queries.
    unsafe {
        struct ChildSearch {
            root: HWND,
            pid: u32,
            root_tid: u32,
            focused_child: Option<(HWND, u32, u32)>,
            editor_child: Option<(HWND, u32, u32)>,
        }

        unsafe extern "system" fn inspect_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: lparam points to ChildSearch alive for the EnumChildWindows call.
            unsafe {
                let state = &mut *(lparam.0 as *mut ChildSearch);
                if !IsWindowVisible(hwnd).as_bool() || crate::uia::is_input_site_hwnd(hwnd) {
                    return BOOL(1);
                }
                let mut child_pid = 0u32;
                let child_tid = GetWindowThreadProcessId(hwnd, Some(&mut child_pid));
                if child_pid == 0
                    || child_tid == 0
                    || (child_pid == state.pid && child_tid == state.root_tid)
                {
                    return BOOL(1);
                }
                if state.focused_child.is_none() {
                    let mut child_gui = GUITHREADINFO {
                        cbSize: size_of::<GUITHREADINFO>() as u32,
                        ..Default::default()
                    };
                    if GetGUIThreadInfo(child_tid, &mut child_gui).is_ok()
                        && !child_gui.hwndFocus.0.is_null()
                        && !crate::uia::is_input_site_hwnd(child_gui.hwndFocus)
                        && GetAncestor(child_gui.hwndFocus, GA_ROOT) == state.root
                    {
                        let mut fpid = 0u32;
                        let ftid = GetWindowThreadProcessId(child_gui.hwndFocus, Some(&mut fpid));
                        if fpid == child_pid && ftid == child_tid {
                            state.focused_child = Some((child_gui.hwndFocus, child_pid, child_tid));
                            return BOOL(0);
                        }
                    }
                }
                if state.editor_child.is_none() && child_pid == state.pid {
                    let mut class_buf = [0u16; 64];
                    let len = GetClassNameW(hwnd, &mut class_buf);
                    if len > 0 {
                        let class = String::from_utf16_lossy(&class_buf[..len as usize])
                            .to_ascii_lowercase();
                        if class.starts_with("richedit") || class == "edit" {
                            state.editor_child = Some((hwnd, child_pid, child_tid));
                        }
                    }
                }
                BOOL(1)
            }
        }

        let mut search = ChildSearch {
            root,
            pid,
            root_tid,
            focused_child: None,
            editor_child: None,
        };
        let _ = EnumChildWindows(
            Some(root),
            Some(inspect_child),
            LPARAM(&mut search as *mut ChildSearch as isize),
        );
        search
            .focused_child
            .or(search.editor_child)
            .unwrap_or((root, pid, root_tid))
    }
}

fn normalize_dll_path(path: &Path) -> Result<String> {
    let canonical = path.canonicalize()?;
    let raw = canonical.to_string_lossy();
    let clean = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    Ok(clean)
}

impl Bridge {
    pub(crate) fn dispatch_thread(&self) -> u32 {
        self.tid
    }
    pub(crate) fn attach(
        target: TrackedWindow,
        dll: &Path,
        lease: [u64; 2],
        notice: &str,
        shared: &crate::session::Shared,
        timeout: Duration,
        dispatched: &AtomicBool,
    ) -> Result<(Self, Reply)> {
        let snapshot = target.snapshot()?;
        // SAFETY: native arguments are owned and live. Handles are closed on
        // failure paths; no COM interface leaves the target's own UI thread.
        unsafe {
            ensure!(
                GetAncestor(target.hwnd(), GA_ROOT) == target.hwnd(),
                "text target must be an explicit top-level window"
            );
            let (dispatch_hwnd, dispatch_pid, dispatch_tid) =
                resolve_dispatch_target(target.hwnd(), snapshot.pid, snapshot.thread_id);
            let dispatch_proc = if dispatch_pid == snapshot.pid {
                None
            } else {
                Some(OwnedHandle::from_raw_handle(
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, dispatch_pid)?.0,
                ))
            };
            let arch_handle = dispatch_proc
                .as_ref()
                .map_or(shared.target_process(), |h| HANDLE(h.as_raw_handle()));
            let (mut target_arch, mut caller_arch) = (Default::default(), Default::default());
            let checked = IsWow64Process2(arch_handle, &mut target_arch, None)
                .and_then(|_| IsWow64Process2(GetCurrentProcess(), &mut caller_arch, None));
            checked?;
            ensure!(
                target_arch == caller_arch,
                "text service requires matching target architecture"
            );
            let target_thread = OpenThread(THREAD_SYNCHRONIZE, false, dispatch_tid)
                .ok()
                .map(|h| OwnedHandle::from_raw_handle(h.0));
            let dll_path = normalize_dll_path(dll)?;
            let module = LoadLibraryExW(
                PCWSTR(wide(&dll_path).as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )?;
            let hook = (|| -> Result<HHOOK> {
                let version = GetProcAddress(module, s!("AnyRemoteTextAbiVersion"))
                    .context("text service ABI export missing")?;
                ensure!(
                    transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn() -> u32,
                    >(version)()
                        == crate::service_support::ABI_VERSION,
                    "text service ABI version mismatch"
                );
                let entry = GetProcAddress(module, s!("AnyRemoteTextHook"))
                    .context("text service DLL export missing")?;
                Ok(SetWindowsHookExW(
                    WH_CALLWNDPROC,
                    Some(transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                    >(entry)),
                    Some(HINSTANCE(module.0)),
                    dispatch_tid,
                )?)
            })();
            let hook = match hook {
                Ok(hook) => hook,
                Err(error) => {
                    let _ = FreeLibrary(module);
                    return Err(error);
                }
            };
            // Use one constant marker name (still matching the agent's
            // `AnyRemote.Text.Target.` prefix check) with a random 64-bit value
            // so repeated text leases never leak session Global Atoms.
            let marker_name = "AnyRemote.Text.Target.v1".to_owned();
            let marker = wide(&marker_name);
            let marker_value = (lease[0] as usize).max(1) as u64;
            let this = Self {
                target,
                dispatch_hwnd,
                pid: dispatch_pid,
                tid: dispatch_tid,
                hook,
                module,
                lease,
                marker,
                marker_value,
                stop: shared.revoke_event(),
                timeout,
            };
            this.target.validate()?;
            shared.set_target_thread(target_thread);
            SetPropW(
                this.target.hwnd(),
                PCWSTR(this.marker.as_ptr()),
                Some(HANDLE(marker_value as usize as *mut _)),
            )?;
            this.target.validate()?;
            let reply = this.command(
                Command::Attach {
                    notice: notice.into(),
                    lease,
                    marker: marker_name,
                    value: marker_value,
                },
                Some(dispatched),
            )?;
            Ok((this, reply))
        }
    }
    pub(crate) fn invoke(&self, operation: Operation) -> Result<Reply> {
        operation.validate()?;
        self.command(
            Command::Invoke {
                lease: self.lease,
                operation,
            },
            None,
        )
    }
    pub(crate) fn detach(&self) -> Result<Reply> {
        self.command(Command::Detach { lease: self.lease }, None)
    }
    fn command(&self, command: Command, dispatched: Option<&AtomicBool>) -> Result<Reply> {
        let deadline = Instant::now() + self.timeout;
        self.target.validate()?;
        let id = unique()?;
        let name = format!(
            "Local\\AnyRemote.Text.{}.{:016x}{:016x}",
            std::process::id(),
            id[0],
            id[1]
        );
        let mapping = Mapping::create(&name, self.pid, self.tid, &command)?;
        // SAFETY: the atom identifies an owned mapping, never a cross-process
        // pointer. The target opens its own mapping before returning dispatch.
        unsafe {
            let atom = GlobalAddAtomW(PCWSTR(wide(&name).as_ptr()));
            ensure!(atom != 0, "allocate text request atom");
            if !matches!(command, Command::Detach { .. }) {
                let status = WaitForSingleObject(self.stop, 0);
                let error = match status {
                    WAIT_TIMEOUT => None,
                    WAIT_OBJECT_0 => Some(WaitError::Cancelled),
                    WAIT_FAILED => Some(WaitError::Native(windows::core::Error::from_thread())),
                    _ => Some(WaitError::Native(windows::core::Error::new(
                        E_UNEXPECTED,
                        format!("unexpected text revocation wait status {:#x}", status.0),
                    ))),
                };
                if let Some(error) = error {
                    let _ = GlobalDeleteAtom(atom);
                    return Err(error.into());
                }
            }
            if let Some(dispatched) = dispatched {
                dispatched.store(true, Ordering::Release);
            }
            SetLastError(ERROR_SUCCESS);
            let dispatched = SendMessageTimeoutW(
                self.dispatch_hwnd,
                message(),
                WPARAM(std::process::id() as usize),
                LPARAM(atom as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .max(1)
                    .min(u128::from(u32::MAX)) as u32,
                None,
            );
            let error = GetLastError();
            let _ = GlobalDeleteAtom(atom);
            if dispatched.0 == 0 {
                mapping.cancel();
                if error != ERROR_SUCCESS {
                    return Err(windows::core::Error::from_hresult(error.to_hresult()).into());
                }
                anyhow::bail!("text dispatch deadline; outcome unknown");
            }
        }
        command.wait_for_reply(
            &mapping,
            self.stop,
            deadline.saturating_duration_since(Instant::now()),
        )
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        // SAFETY: only this exact lease marker is removed; the hook and module
        // are owned by the bridge. No synchronous target callback occurs here.
        unsafe {
            if self.target.validate().is_ok()
                && GetPropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr())).0 as u64
                    == self.marker_value
            {
                let _ = RemovePropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr()));
            }
            let _ = UnhookWindowsHookEx(self.hook);
            let _ = FreeLibrary(self.module);
        }
    }
}
