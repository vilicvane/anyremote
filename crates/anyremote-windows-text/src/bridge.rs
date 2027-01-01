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
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::CoCreateGuid,
            LibraryLoader::*,
            ProcessStatus::{EnumProcessModulesEx, GetModuleFileNameExW, LIST_MODULES_ALL},
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_WOW64_32KEY, REG_SZ, RegCloseKey,
                RegOpenKeyExW, RegQueryValueExW,
            },
            SystemInformation::{IMAGE_FILE_MACHINE_I386, IMAGE_FILE_MACHINE_UNKNOWN},
            Threading::*,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, s, w},
};

pub(crate) fn message() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| {
        // SAFETY: the constant is a null-terminated ABI-versioned namespace.
        unsafe { RegisterWindowMessageW(w!("AnyRemote.Text.v4")) }
    })
}
pub(crate) fn unique() -> Result<[u64; 2]> {
    // SAFETY: CoCreateGuid has no caller-owned pointers or apartment requirement.
    let guid = unsafe { CoCreateGuid()? };
    let value = guid.to_u128();
    Ok([(value >> 64) as u64, value as u64])
}

/// High-16-bit tag placed in `SendMessageTimeoutW` `LPARAM` to pass a numeric
/// request slot directly without allocating any Windows session Global Atom.
/// Disjoint from all Win32 string atoms (`0xC000..=0xFFFF`) and positive in
/// both 32-bit WoW64 signed `LPARAM` (`i32`) and 64-bit `LPARAM`.
pub(crate) const DIRECT_SLOT_TAG: u32 = 0x4152_0000;
/// Exclusive upper bound on slot indices so low 16 bits stay below the Win32
/// string atom range (`0xC000..=0xFFFF`).
const MAX_REQUEST_SLOTS: u16 = 0xC000;

pub(crate) fn encode_direct_slot_lparam(slot: u16) -> LPARAM {
    debug_assert!(slot < MAX_REQUEST_SLOTS);
    LPARAM((DIRECT_SLOT_TAG | u32::from(slot)) as isize)
}

pub(crate) fn request_mapping_name(sender_pid: u32, slot: u16) -> String {
    format!("Local\\AnyRemote.Text.{sender_pid}.s{slot}")
}

/// Decodes the shared-memory mapping name from an incoming `WH_CALLWNDPROC`
/// message using zero-atom direct slot encoding (`DIRECT_SLOT_TAG | slot`).
pub(crate) fn decode_dispatch_mapping_name(sender_pid: u32, lparam: LPARAM) -> Option<String> {
    let raw = lparam.0 as u32;
    if (raw & 0xFFFF_0000) != DIRECT_SLOT_TAG {
        return None;
    }
    let slot = (raw & 0xFFFF) as u16;
    (slot < MAX_REQUEST_SLOTS).then(|| request_mapping_name(sender_pid, slot))
}

struct SlotPool {
    next: u16,
    free: Vec<u16>,
}

static REQUEST_SLOTS: Mutex<SlotPool> = Mutex::new(SlotPool {
    next: 0,
    free: Vec::new(),
});

fn acquire_request_slot() -> u16 {
    let mut pool = REQUEST_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(slot) = pool.free.pop() {
        return slot;
    }
    let slot = pool.next;
    pool.next = (pool.next + 1) % MAX_REQUEST_SLOTS;
    slot
}

fn release_request_slot(slot: u16) {
    let mut pool = REQUEST_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if pool.free.len() < 64 && !pool.free.contains(&slot) {
        pool.free.push(slot);
    }
}

struct RequestSlot {
    slot: u16,
    name: String,
    tainted: bool,
}

impl RequestSlot {
    fn acquire() -> Self {
        let slot = acquire_request_slot();
        Self {
            slot,
            name: request_mapping_name(std::process::id(), slot),
            tainted: false,
        }
    }

    fn lparam(&self) -> LPARAM {
        encode_direct_slot_lparam(self.slot)
    }
}

impl Drop for RequestSlot {
    fn drop(&mut self) {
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

fn registered_wow64_tip_dll_from_registry() -> Option<PathBuf> {
    let subkey = wide(&format!(
        r"Software\Classes\CLSID\{{{:?}}}\InprocServer32",
        crate::service_support::CLSID
    ));
    let mut key = HKEY::default();
    // SAFETY: read-only open of HKLM 32-bit WoW64 COM registration key if present.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE | KEY_WOW64_32KEY,
            &mut key,
        )
    }
    .is_err()
    {
        return None;
    }
    let mut kind = Default::default();
    let mut bytes = vec![0u8; 2048];
    let mut len = bytes.len() as u32;
    // SAFETY: query default REG_SZ value into bounded local buffer and close handle.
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
    if status.is_err() || kind != REG_SZ || len < 2 {
        return None;
    }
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
    (!cleaned.is_empty()).then(|| PathBuf::from(cleaned))
}

fn is_matching_tip_module_name(file_name: &str, want_x86: bool) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.contains(".old.") || lower.contains(".staging.") || !lower.ends_with(".dll") {
        return false;
    }
    if want_x86 {
        lower.starts_with("anyremote_windows_text_tip_x86")
    } else {
        lower.starts_with("anyremote_windows_text_tip")
            && !lower.starts_with("anyremote_windows_text_tip_x86")
    }
}

/// Checks whether the target dispatch process already has an immutable AnyRemote
/// TIP DLL mapped on disk. `EnumProcessModulesEx` returns modules in load order
/// so the first matching on-disk module is the earliest-loaded instance (the
/// one COM bound in-process). Hooking that exact module preserves Invariant I2
/// even after a routine same-ABI host update deploys a new content-addressed
/// DLL for newly launched applications.
fn find_loaded_tip_module(dispatch_pid: u32, want_x86: bool) -> Option<PathBuf> {
    // SAFETY: read-only process module enumeration on an owned process handle.
    unsafe {
        let process = OwnedHandle::from_raw_handle(
            OpenProcess(
                PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
                false,
                dispatch_pid,
            )
            .ok()?
            .0,
        );
        let handle = HANDLE(process.as_raw_handle());
        let mut modules = vec![HMODULE::default(); 256];
        let mut needed = 0u32;
        loop {
            let capacity = (modules.len() * size_of::<HMODULE>()) as u32;
            if EnumProcessModulesEx(
                handle,
                modules.as_mut_ptr(),
                capacity,
                &mut needed,
                LIST_MODULES_ALL,
            )
            .is_err()
            {
                return None;
            }
            let count = (needed as usize) / size_of::<HMODULE>();
            if count <= modules.len() {
                modules.truncate(count);
                break;
            }
            if count > 4096 {
                return None;
            }
            modules.resize(count, HMODULE::default());
        }
        let mut buf = [0u16; 1024];
        for module in modules {
            let len = GetModuleFileNameExW(Some(handle), Some(module), &mut buf) as usize;
            if len == 0 || len >= buf.len() {
                continue;
            }
            let raw = String::from_utf16_lossy(&buf[..len]);
            let cleaned = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            let path = PathBuf::from(cleaned);
            let matches = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| is_matching_tip_module_name(n, want_x86));
            if matches && path.is_file() {
                return Some(path);
            }
        }
        None
    }
}

fn resolve_x86_companion_with(
    native_dll: &Path,
    registered_wow64: Option<&Path>,
) -> Option<(PathBuf, PathBuf)> {
    let dir = native_dll.parent()?;
    let abi_version = crate::service_support::ABI_VERSION;
    let native_lower = native_dll
        .file_name()
        .and_then(|n| n.to_str())?
        .to_ascii_lowercase();
    let versioned_prefix = format!("anyremote_windows_text_tip_v{abi_version}");
    let x86_versioned_prefix = format!("anyremote_windows_text_tip_x86_v{abi_version}");
    let native_is_versioned = native_lower.starts_with(&versioned_prefix);

    if native_is_versioned {
        // Content-addressed x64 and x86 DLLs carry distinct SHA-256 prefixes,
        // so consult the HKLM WoW64 registration first when it lives alongside
        // the managed TIP directory and matches the current ABI prefix.
        if let Some(reg) = registered_wow64
            && reg.is_file()
            && reg
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().starts_with(&x86_versioned_prefix))
            && let Some(reg_dir) = reg.parent()
            && reg_dir
                .to_string_lossy()
                .eq_ignore_ascii_case(&dir.to_string_lossy())
        {
            let x86_helper = reg_dir.join(X86_HOOK_HELPER_NAME);
            if x86_helper.is_file() {
                return Some((reg.to_path_buf(), x86_helper));
            }
        }
        let x86_dll = dir.join(format!("{x86_versioned_prefix}.dll"));
        let x86_helper = dir.join(X86_HOOK_HELPER_NAME);
        return (x86_dll.is_file() && x86_helper.is_file()).then_some((x86_dll, x86_helper));
    }

    let x86_dll = dir.join(X86_TIP_DLL_NAME);
    let x86_helper = dir.join(X86_HOOK_HELPER_NAME);
    (x86_dll.is_file() && x86_helper.is_file()).then_some((x86_dll, x86_helper))
}

pub(crate) fn resolve_x86_companion(native_dll: &Path) -> Option<(PathBuf, PathBuf)> {
    let registered = registered_wow64_tip_dll_from_registry();
    resolve_x86_companion_with(native_dll, registered.as_deref())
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
    request_slot: RefCell<Option<RequestSlot>>,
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
                let effective_dll = find_loaded_tip_module(dispatch_pid, false)
                    .unwrap_or_else(|| dll.to_path_buf());
                let dll_path = normalize_dll_path(&effective_dll)?;
                let module = LoadLibraryExW(
                    PCWSTR(wide(&dll_path).as_ptr()),
                    None,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )?;
                let hook = (|| -> Result<HHOOK> {
                    let version = GetProcAddress(module, s!("AnyRemoteTextAbiVersion"))
                        .context("text service ABI export missing")?;
                    let actual_abi = transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn() -> u32,
                    >(version)();
                    ensure!(
                        actual_abi == crate::service_support::ABI_VERSION,
                        "text service ABI version mismatch (loaded v{actual_abi}, host expects v{}; restart target application to restore native IME)",
                        crate::service_support::ABI_VERSION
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
                let (registered_x86_dll, x86_helper) = resolve_x86_companion(dll).context(
                    "text service requires matching target architecture (x86 companion binaries unavailable)",
                )?;
                let effective_x86_dll =
                    find_loaded_tip_module(dispatch_pid, true).unwrap_or(registered_x86_dll);
                spawn_x86_hook_helper(
                    &x86_helper,
                    &effective_x86_dll,
                    dispatch_tid,
                    lease,
                    timeout,
                )?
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
                request_slot: RefCell::new(None),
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
                timeout,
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
            self.timeout,
        )
    }
    pub(crate) fn detach_with_timeout(&self, timeout: Duration) -> Result<Reply> {
        self.command(Command::Detach { lease: self.lease }, None, timeout)
    }
    fn ensure_request_slot(&self, force_fresh: bool) -> (String, LPARAM) {
        let mut slot = self.request_slot.borrow_mut();
        if force_fresh && let Some(prev) = slot.as_mut() {
            prev.tainted = true;
        }
        if force_fresh || slot.is_none() {
            *slot = Some(RequestSlot::acquire());
        }
        let active = slot.as_ref().expect("request slot populated");
        (active.name.clone(), active.lparam())
    }

    fn taint_request_slot(&self) {
        let mut slot = self.request_slot.borrow_mut();
        if let Some(prev) = slot.as_mut() {
            prev.tainted = true;
        }
        *slot = None;
    }

    fn command(
        &self,
        command: Command,
        dispatched: Option<&AtomicBool>,
        timeout: Duration,
    ) -> Result<Reply> {
        let deadline = Instant::now() + timeout;
        self.target.validate()?;

        // Pass the reusable slot directly in LPARAM (`DIRECT_SLOT_TAG | slot`)
        // without allocating any Global Atom. If a prior timed-out target still
        // holds the shared mapping open, rotate to a fresh slot on collision.
        let (mapping, lparam) = {
            let mut attempt = 0u8;
            loop {
                let (name, lparam) = self.ensure_request_slot(attempt > 0);
                match Mapping::create(&name, self.pid, self.tid, &command) {
                    Ok(mapping) => break (mapping, lparam),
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

        // SAFETY: `lparam` encodes an owned numeric slot, never a cross-process
        // pointer. The target opens its own mapping before returning.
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
                lparam,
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
                    self.taint_request_slot();
                }
                if error != ERROR_SUCCESS {
                    return Err(windows::core::Error::from_hresult(error.to_hresult()).into());
                }
                anyhow::bail!("text dispatch deadline; outcome unknown");
            }
            // `WH_CALLWNDPROC` runs synchronously inside `SendMessageTimeoutW`
            // before it returns. On `Command::Attach`, our hook executes
            // synchronously and writes a response before returning. If neither
            // claimed nor responded (for example Windows blocked unsigned hook
            // injection into an elevated or protected process), seal the
            // mapping as cancelled so the caller falls back cleanly.
            //
            // Do NOT apply this check to `Command::Invoke` or `Command::Detach`,
            // where `Invoke` may defer asynchronously via `RequestEditSession`.
            if should_fail_fast_unclaimed_after_send(&command)
                && !mapping.has_response()
                && mapping.try_cancel_unclaimed()
            {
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
            self.taint_request_slot();
        }
        reply
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        // Release the reusable request slot before releasing the hook and module.
        self.request_slot.borrow_mut().take();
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
    fn direct_slot_lparam_roundtrips_without_global_atoms_and_stays_disjoint_from_win32_atoms() {
        let sender_pid = 125_176u32;
        for slot in [0u16, 1, 7, 42, MAX_REQUEST_SLOTS - 1] {
            let lp = encode_direct_slot_lparam(slot);
            // Must fit as a positive 32-bit signed LPARAM for WoW64 x86 targets
            // and keep low 16 bits strictly below Win32 string atoms (`0xC000..=0xFFFF`).
            let raw32 = lp.0 as u32;
            assert!(raw32 > u32::from(u16::MAX));
            assert!((raw32 as i32) > 0);
            assert!((raw32 as u16) < 0xC000);
            assert_eq!(
                decode_dispatch_mapping_name(sender_pid, lp).as_deref(),
                Some(request_mapping_name(sender_pid, slot).as_str())
            );
        }
        assert_eq!(decode_dispatch_mapping_name(sender_pid, LPARAM(0)), None);
        assert_eq!(
            decode_dispatch_mapping_name(sender_pid, LPARAM(0xC001)),
            None
        );
        assert_eq!(
            decode_dispatch_mapping_name(sender_pid, LPARAM((DIRECT_SLOT_TAG | 0xC000) as isize)),
            None
        );
        assert_eq!(
            decode_dispatch_mapping_name(sender_pid, LPARAM(0x1234_0001)),
            None
        );
    }

    #[test]
    fn request_slot_reuses_clean_slot_and_wraps_below_string_atoms() {
        let first = RequestSlot::acquire();
        let first_slot = first.slot;
        assert!(
            first
                .name
                .starts_with(&format!("Local\\AnyRemote.Text.{}.", std::process::id()))
        );
        assert_eq!(first.lparam(), encode_direct_slot_lparam(first_slot));
        drop(first);

        for _ in 0..100 {
            let reused = RequestSlot::acquire();
            assert_eq!(reused.slot, first_slot);
            drop(reused);
        }

        let mut tainted = RequestSlot::acquire();
        assert_eq!(tainted.slot, first_slot);
        tainted.tainted = true;
        drop(tainted);

        let rotated = RequestSlot::acquire();
        assert_ne!(rotated.slot, first_slot);
        drop(rotated);

        // Verify wrap-around at MAX_REQUEST_SLOTS never exhausts and stays < 0xC000.
        {
            let mut pool = REQUEST_SLOTS.lock().unwrap();
            pool.free.clear();
            pool.next = MAX_REQUEST_SLOTS - 1;
        }
        let last = RequestSlot::acquire();
        assert_eq!(last.slot, MAX_REQUEST_SLOTS - 1);
        let wrapped = RequestSlot::acquire();
        assert_eq!(wrapped.slot, 0);
        drop(last);
        drop(wrapped);
    }

    #[test]
    fn target_marker_value_fits_32bit_wow64_handle() {
        assert_eq!(target_marker_value(0), 1);
        assert_eq!(target_marker_value(0xDEAD_BEEF_0000_0000), 1);
        assert_eq!(target_marker_value(0xDEAD_BEEF_1234_5678), 0x1234_5678);
        assert!(target_marker_value(u64::MAX) <= u64::from(u32::MAX));
    }

    #[test]
    fn resolve_x86_companion_requires_matching_abi_dll_and_helper() {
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

        // Versioned native DLL must NOT fall back to an unversioned x86 DLL.
        let abi = crate::service_support::ABI_VERSION;
        let native_v = dir.join(format!("anyremote_windows_text_tip_v{abi}.dll"));
        let x86_v = dir.join(format!("anyremote_windows_text_tip_x86_v{abi}.dll"));
        std::fs::write(&native_v, b"native-v").unwrap();
        assert!(resolve_x86_companion_with(&native_v, None).is_none());

        std::fs::write(&x86_v, b"x86-v").unwrap();
        assert_eq!(
            resolve_x86_companion_with(&native_v, None),
            Some((x86_v, x86_helper.clone()))
        );

        // Content-addressed x64 and x86 DLLs have distinct hashes; WoW64
        // registration resolves the matching x86 DLL in the same directory.
        let native_hashed = dir.join(format!("anyremote_windows_text_tip_v{abi}_11223344.dll"));
        let x86_hashed = dir.join(format!(
            "anyremote_windows_text_tip_x86_v{abi}_aabbccdd.dll"
        ));
        std::fs::write(&native_hashed, b"native-hashed").unwrap();
        std::fs::write(&x86_hashed, b"x86-hashed").unwrap();
        assert_eq!(
            resolve_x86_companion_with(&native_hashed, Some(&x86_hashed)),
            Some((x86_hashed, x86_helper))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn matching_tip_module_name_separates_arches_and_ignores_retired_files() {
        assert!(is_matching_tip_module_name(
            "anyremote_windows_text_tip_v4_11223344.dll",
            false
        ));
        assert!(!is_matching_tip_module_name(
            "anyremote_windows_text_tip_x86_v4_11223344.dll",
            false
        ));
        assert!(is_matching_tip_module_name(
            "anyremote_windows_text_tip_x86_v4_11223344.dll",
            true
        ));
        assert!(!is_matching_tip_module_name(
            "anyremote_windows_text_tip_v4_11223344.dll",
            true
        ));
        assert!(!is_matching_tip_module_name(
            "anyremote_windows_text_tip.dll.old.56492",
            false
        ));
        assert!(!is_matching_tip_module_name(
            "anyremote_windows_text_tip_v4_11223344.dll.staging.1",
            false
        ));
    }
}
