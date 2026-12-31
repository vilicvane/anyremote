//! Worker-thread bridge. No caller-side method waits on the target UI thread.
use crate::ipc::{Command, Mapping, WaitError, wide};
use anyhow::{Context, Result, ensure};
use anyremote_text::{Operation, Reply};
use anyremote_windows_control::TrackedWindow;
use std::{
    cell::RefCell,
    mem::transmute,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command as ProcessCommand, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::System::DataExchange::{GlobalAddAtomW, GlobalDeleteAtom};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::CoCreateGuid,
            LibraryLoader::*,
            SystemInformation::{IMAGE_FILE_MACHINE_I386, IMAGE_FILE_MACHINE_UNKNOWN},
            Threading::*,
        },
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
struct SlotPool {
    next: u32,
    free: Vec<u32>,
}

static REQUEST_SLOTS: Mutex<SlotPool> = Mutex::new(SlotPool {
    next: 0,
    free: Vec::new(),
});

fn acquire_request_slot() -> u32 {
    let mut pool = REQUEST_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(slot) = pool.free.pop() {
        return slot;
    }
    let slot = pool.next;
    pool.next = pool.next.wrapping_add(1);
    slot
}

fn release_request_slot(slot: u32) {
    let mut pool = REQUEST_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if pool.free.len() < 64 && !pool.free.contains(&slot) {
        pool.free.push(slot);
    }
}

struct RequestAtom {
    slot: u32,
    name: String,
    atom: u16,
    tainted: bool,
}

impl RequestAtom {
    fn allocate() -> Result<Self> {
        let slot = acquire_request_slot();
        let name = format!("Local\\AnyRemote.Text.{}.s{slot}", std::process::id());
        let wide_name = wide(&name);
        // SAFETY: `wide_name` is NUL-terminated and stays alive for GlobalAddAtomW.
        let atom = unsafe { GlobalAddAtomW(PCWSTR(wide_name.as_ptr())) };
        if atom == 0 {
            let os_err = windows::core::Error::from_thread();
            release_request_slot(slot);
            anyhow::bail!("allocate text request atom: {os_err}");
        }
        Ok(Self {
            slot,
            name,
            atom,
            tainted: false,
        })
    }
}

impl Drop for RequestAtom {
    fn drop(&mut self) {
        // SAFETY: `self.atom` was allocated by GlobalAddAtomW in RequestAtom::allocate.
        unsafe {
            let _ = GlobalDeleteAtom(self.atom);
        }
        if !self.tainted {
            release_request_slot(self.slot);
        }
    }
}

const X86_TIP_DLL_NAME: &str = "anyremote_windows_text_tip_x86.dll";
const X86_HOOK_HELPER_NAME: &str = "anyremote-windows-text-service-x86.exe";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

enum HookOwner {
    InProcess {
        hook: HHOOK,
        module: HMODULE,
    },
    Helper {
        child: Child,
        stop_event: OwnedHandle,
    },
}

impl Drop for HookOwner {
    fn drop(&mut self) {
        match self {
            Self::InProcess { hook, module } => {
                // SAFETY: hook and module are uniquely owned by this Bridge.
                unsafe {
                    let _ = UnhookWindowsHookEx(*hook);
                    let _ = FreeLibrary(*module);
                }
            }
            Self::Helper { child, stop_event } => {
                // SAFETY: signal the owned stop event so the helper unhooks cleanly.
                unsafe {
                    let _ = SetEvent(HANDLE(stop_event.as_raw_handle()));
                    let _ = WaitForSingleObject(HANDLE(child.as_raw_handle()), 500);
                }
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

pub(crate) fn resolve_x86_companion(native_dll: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = native_dll.parent()?;
    let x86_dll = dir.join(X86_TIP_DLL_NAME);
    let x86_helper = dir.join(X86_HOOK_HELPER_NAME);
    (x86_dll.is_file() && x86_helper.is_file()).then_some((x86_dll, x86_helper))
}

/// Computes a non-zero 32-bit-safe target marker value so 64-bit `SetPropW`
/// and 32-bit WoW64 `GetPropW` observe the exact same integer value.
fn target_marker_value(lease_head: u64) -> u64 {
    u64::from((lease_head as u32).max(1))
}

fn spawn_x86_hook_helper(
    x86_helper: &Path,
    x86_dll: &Path,
    dispatch_tid: u32,
    lease: [u64; 2],
    timeout: Duration,
) -> Result<HookOwner> {
    let dll_path = normalize_dll_path(x86_dll)?;
    let pid = std::process::id();
    let ready_name = format!(
        "Local\\AnyRemote.Text.HookReady.{pid}.{:016x}{:016x}",
        lease[0], lease[1]
    );
    let stop_name = format!(
        "Local\\AnyRemote.Text.HookStop.{pid}.{:016x}{:016x}",
        lease[0], lease[1]
    );
    // SAFETY: NUL-terminated names and newly created unique manual-reset events.
    let (ready_event, stop_event) = unsafe {
        let ready = CreateEventW(None, true, false, PCWSTR(wide(&ready_name).as_ptr()))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(ready);
            anyhow::bail!("x86 hook-bridge ready event collision");
        }
        let ready = OwnedHandle::from_raw_handle(ready.0);
        let stop = CreateEventW(None, true, false, PCWSTR(wide(&stop_name).as_ptr()))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(stop);
            anyhow::bail!("x86 hook-bridge stop event collision");
        }
        let stop = OwnedHandle::from_raw_handle(stop.0);
        (ready, stop)
    };

    let mut child = ProcessCommand::new(x86_helper)
        .args([
            "hook-bridge",
            "--tid",
            &dispatch_tid.to_string(),
            "--dll",
            &dll_path,
            "--ready-event",
            &ready_name,
            "--stop-event",
            &stop_name,
            "--parent-pid",
            &pid.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("spawn x86 text hook bridge")?;

    let wait_ms = timeout.as_millis().clamp(250, 5_000) as u32;
    let handles = [
        HANDLE(ready_event.as_raw_handle()),
        HANDLE(child.as_raw_handle()),
    ];
    // SAFETY: both handles remain owned and live during WaitForMultipleObjects.
    let status = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
    if status == WAIT_OBJECT_0 {
        return Ok(HookOwner::Helper { child, stop_event });
    }
    // Helper exited early or timed out before signalling readiness.
    // SAFETY: stop_event is owned; ensure child terminates cleanly.
    unsafe {
        let _ = SetEvent(HANDLE(stop_event.as_raw_handle()));
    }
    let _ = child.kill();
    let _ = child.wait();
    if status == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
        anyhow::bail!("x86 text hook bridge exited before installing hook");
    }
    anyhow::bail!("x86 text hook bridge did not become ready before deadline");
}

pub(crate) struct Bridge {
    target: TrackedWindow,
    dispatch_hwnd: HWND,
    pid: u32,
    tid: u32,
    _hook_owner: HookOwner,
    lease: [u64; 2],
    marker: Vec<u16>,
    marker_value: u64,
    stop: HANDLE,
    timeout: Duration,
    request_atom: RefCell<Option<RequestAtom>>,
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
            let target_thread = OpenThread(THREAD_SYNCHRONIZE, false, dispatch_tid)
                .ok()
                .map(|h| OwnedHandle::from_raw_handle(h.0));
            let hook_owner = if target_arch == caller_arch {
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
                match hook {
                    Ok(hook) => HookOwner::InProcess { hook, module },
                    Err(error) => {
                        let _ = FreeLibrary(module);
                        return Err(error);
                    }
                }
            } else if target_arch == IMAGE_FILE_MACHINE_I386
                && caller_arch == IMAGE_FILE_MACHINE_UNKNOWN
            {
                let (x86_dll, x86_helper) = resolve_x86_companion(dll).context(
                    "text service requires matching target architecture (x86 companion binaries unavailable)",
                )?;
                spawn_x86_hook_helper(&x86_helper, &x86_dll, dispatch_tid, lease, timeout)?
            } else {
                anyhow::bail!("text service requires matching target architecture");
            };
            // Use one constant marker name (still matching the agent's
            // `AnyRemote.Text.Target.` prefix check) with a random 32-bit-safe
            // value so repeated text leases never leak session Global Atoms and
            // 32-bit WoW64 targets read the exact same `GetPropW` value.
            let marker_name = "AnyRemote.Text.Target.v1".to_owned();
            let marker = wide(&marker_name);
            let marker_value = target_marker_value(lease[0]);
            let this = Self {
                target,
                dispatch_hwnd,
                pid: dispatch_pid,
                tid: dispatch_tid,
                _hook_owner: hook_owner,
                lease,
                marker,
                marker_value,
                stop: shared.revoke_event(),
                timeout,
                request_atom: RefCell::new(None),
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
    fn ensure_request_atom(&self, force_fresh: bool) -> Result<(String, u16)> {
        let mut slot = self.request_atom.borrow_mut();
        if force_fresh && let Some(prev) = slot.as_mut() {
            prev.tainted = true;
        }
        if force_fresh || slot.is_none() {
            *slot = Some(RequestAtom::allocate()?);
        }
        let active = slot.as_ref().expect("request atom populated");
        Ok((active.name.clone(), active.atom))
    }

    fn taint_request_atom(&self) {
        let mut slot = self.request_atom.borrow_mut();
        if let Some(prev) = slot.as_mut() {
            prev.tainted = true;
        }
        *slot = None;
    }

    fn command(&self, command: Command, dispatched: Option<&AtomicBool>) -> Result<Reply> {
        let deadline = Instant::now() + self.timeout;
        self.target.validate()?;

        // Reuse one short pre-allocated Global Atom per live Bridge so steady-state
        // text observation and composition allocate zero additional session atoms.
        // If a prior timed-out target still holds the mapping open, rotate to a fresh slot.
        let (mapping, atom) = {
            let mut attempt = 0u8;
            loop {
                let (name, atom) = self.ensure_request_atom(attempt > 0)?;
                match Mapping::create(&name, self.pid, self.tid, &command) {
                    Ok(mapping) => break (mapping, atom),
                    Err(error)
                        if attempt < 4
                            && (error.to_string().contains("IME event collision")
                                || error.to_string().contains("IME mapping collision")) =>
                    {
                        attempt += 1;
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        // SAFETY: the atom identifies an owned mapping, never a cross-process
        // pointer. The target opens its own mapping before returning dispatch.
        unsafe {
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
                    return Err(error.into());
                }
            }
            SetLastError(ERROR_SUCCESS);
            let sent = SendMessageTimeoutW(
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
            if sent.0 == 0 {
                let unclaimed = mapping.try_cancel_unclaimed();
                if !unclaimed {
                    mapping.cancel();
                    if let Some(dispatched) = dispatched {
                        dispatched.store(true, Ordering::Release);
                    }
                }
                self.taint_request_atom();
                if error != ERROR_SUCCESS {
                    return Err(windows::core::Error::from_hresult(error.to_hresult()).into());
                }
                anyhow::bail!("text dispatch deadline; outcome unknown");
            }
            // `WH_CALLWNDPROC` runs synchronously inside `SendMessageTimeoutW`
            // before it returns. On `Command::Attach`, both current (v3) and
            // previously loaded (v2) TIP DLLs execute `attach()` synchronously
            // and write a response before returning. If neither claimed nor
            // responded on `Attach` (for example Windows blocked unsigned hook
            // injection into an elevated or protected process), seal the
            // mapping as cancelled so the caller falls back cleanly instead of
            // stalling 3 seconds and quarantining the host with `OutcomeUnknown`.
            //
            // Do NOT apply this check to `Command::Invoke` or `Command::Detach`:
            // `Bridge::attach` has already proven the hook is injected, and
            // `Invoke` defers asynchronously via `ITfContext::RequestEditSession`
            // (so an already-loaded v2 DLL that predates `try_claim()` leaves
            // both `has_response() == false` and `state == 0` when
            // `SendMessageTimeoutW` returns).
            if should_fail_fast_unclaimed_after_send(&command)
                && !mapping.has_response()
                && mapping.try_cancel_unclaimed()
            {
                self.taint_request_atom();
                anyhow::bail!(
                    "text hook did not receive attach command (hook injection blocked or access denied)"
                );
            }
            if let Some(dispatched) = dispatched {
                dispatched.store(true, Ordering::Release);
            }
        }
        let reply = command.wait_for_reply(
            &mapping,
            self.stop,
            deadline.saturating_duration_since(Instant::now()),
        );
        if reply.is_err() {
            self.taint_request_atom();
        }
        reply
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        // Drop the reusable request atom before releasing the hook and module.
        self.request_atom.borrow_mut().take();
        // SAFETY: only this exact lease marker is removed; the hook owner
        // drops immediately after this body. No synchronous target callback occurs here.
        unsafe {
            if self.target.validate().is_ok()
                && GetPropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr())).0 as usize as u64
                    == self.marker_value
            {
                let _ = RemovePropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr()));
            }
        }
    }
}

fn should_fail_fast_unclaimed_after_send(command: &Command) -> bool {
    matches!(command, Command::Attach { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclaimed_fail_fast_applies_only_to_synchronous_attach() {
        let attach = Command::Attach {
            notice: "test".into(),
            lease: [1, 2],
            marker: "marker".into(),
            value: 1,
        };
        let invoke = Command::Invoke {
            lease: [1, 2],
            operation: Operation::Snapshot,
        };
        let detach = Command::Detach { lease: [1, 2] };

        assert!(should_fail_fast_unclaimed_after_send(&attach));
        assert!(!should_fail_fast_unclaimed_after_send(&invoke));
        assert!(!should_fail_fast_unclaimed_after_send(&detach));

        // Simulate a pre-update v2 DLL receiving Command::Invoke: after
        // SendMessageTimeoutW returns, neither `response` nor `state` is set
        // because v2 defers asynchronously via RequestEditSession without
        // calling `try_claim()`. Because Invoke skips unclaimed fail-fast, the
        // mapping stays live and accepts the later asynchronous reply.
        let name = format!(
            "Local\\AnyRemote.Text.v2compat.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let controller = Mapping::create(&name, std::process::id(), 1, &invoke).unwrap();
        let target = Mapping::open(&name).unwrap();
        assert!(!should_fail_fast_unclaimed_after_send(&invoke));
        assert!(!controller.has_response());
        assert!(!target.cancelled());

        let reply = Reply {
            accepted: true,
            failure: None,
            detail: "v2 async edit session".into(),
            context: anyremote_text::Context::default(),
        };
        target.write(&reply).unwrap();
        assert_eq!(controller.wait().unwrap(), reply);
    }

    #[test]
    fn request_atom_reuses_released_slot_and_retires_tainted_slot() {
        let first = RequestAtom::allocate().expect("allocate first request atom");
        let first_slot = first.slot;
        assert!(
            first
                .name
                .starts_with(&format!("Local\\AnyRemote.Text.{}.", std::process::id()))
        );
        drop(first);

        let reused = RequestAtom::allocate().expect("reuse clean request slot");
        assert_eq!(reused.slot, first_slot);
        let mut tainted = reused;
        tainted.tainted = true;
        drop(tainted);

        let rotated = RequestAtom::allocate().expect("rotate away from tainted slot");
        assert_ne!(rotated.slot, first_slot);
        drop(rotated);
    }

    #[test]
    fn target_marker_value_fits_32bit_wow64_handle() {
        assert_eq!(target_marker_value(0), 1);
        assert_eq!(target_marker_value(0xDEAD_BEEF_0000_0000), 1);
        assert_eq!(target_marker_value(0xDEAD_BEEF_1234_5678), 0x1234_5678);
        assert!(target_marker_value(u64::MAX) <= u64::from(u32::MAX));
    }

    #[test]
    fn resolve_x86_companion_requires_both_dll_and_helper() {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-x86-companion-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let native = dir.join("anyremote_windows_text_tip.dll");
        let x86_dll = dir.join(X86_TIP_DLL_NAME);
        let x86_helper = dir.join(X86_HOOK_HELPER_NAME);

        std::fs::write(&native, b"native").unwrap();
        assert!(resolve_x86_companion(&native).is_none());

        std::fs::write(&x86_dll, b"x86-dll").unwrap();
        assert!(resolve_x86_companion(&native).is_none());

        std::fs::write(&x86_helper, b"x86-helper").unwrap();
        assert_eq!(
            resolve_x86_companion(&native),
            Some((x86_dll.clone(), x86_helper.clone()))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
