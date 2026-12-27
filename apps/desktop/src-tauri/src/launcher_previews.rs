//! One taskbar launch entry per top-level window accepted by Explorer. These hidden HWNDs
//! never become mapped windows and never represent the target's internal tabs.
use super::windows::Icon;
use crate::{host::Host, icons, model::Directory, preview_bitmap::Bitmap};
use anyremote_session::{TaskbarProgress, TaskbarState, TaskbarValue, WindowAsset, WindowAssetKind};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{Manager, WebviewWindow};
use windows::{
    Win32::{
        Foundation::{
            E_FAIL, E_INVALIDARG, ERROR_CLASS_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER,
            GetLastError, HWND, LPARAM, LRESULT, WPARAM,
        },
        Graphics::Dwm::{
            DWMWA_DISALLOW_PEEK, DWMWA_EXCLUDED_FROM_PEEK, DWMWA_FORCE_ICONIC_REPRESENTATION,
            DWMWA_HAS_ICONIC_BITMAP, DwmInvalidateIconicBitmaps, DwmSetIconicThumbnail,
            DwmSetWindowAttribute,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Shell::{
                DefSubclassProc, GetWindowSubclass, ITaskbarList3, RemoveWindowSubclass,
                SetWindowSubclass, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL,
                TBPF_PAUSED, TBPFLAG, TaskbarList,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CS_NOCLOSE, CreateWindowExW, DefWindowProcW, DestroyWindow,
                FLASHW_STOP, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GWLP_USERDATA,
                GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, RegisterClassW,
                RegisterWindowMessageW, SC_CLOSE, SC_RESTORE, SW_SHOWMINNOACTIVE,
                SetWindowLongPtrW, SetWindowTextW, ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
                WM_DWMSENDICONICLIVEPREVIEWBITMAP, WM_DWMSENDICONICTHUMBNAIL, WM_GETICON,
                WM_NCCREATE, WM_NCDESTROY, WM_QUERYOPEN, WM_SYSCOMMAND, WNDCLASSW, WS_CAPTION,
                WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MINIMIZEBOX, WS_OVERLAPPED,
                WS_POPUP, WS_SYSMENU,
            },
        },
    },
    core::{BOOL, Error, HRESULT, PCWSTR, Result, w},
};

const SUBCLASS_ID: usize = 0x4154;
const SHELL_WATCH_ID: usize = 0x4155;
const CLASS_NAME: PCWSTR = w!("AnyRemote.LauncherPreview");
const ANCHOR_CLASS_NAME: PCWSTR = w!("AnyRemote.TaskbarAnchor");
type Activate = Rc<dyn Fn(String, Arc<AtomicBool>)>;

thread_local! {
    static ANCHOR_HWND: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static ANCHOR_TASKBAR: RefCell<Option<ITaskbarList3>> = const { RefCell::new(None) };
    static ATTENTION_WINDOWS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static ANCHOR_FLASHING: Cell<bool> = const { Cell::new(false) };
    static UNMAPPED_PROGRESS: RefCell<HashMap<String, TaskbarProgress>> = RefCell::new(HashMap::new());
}

fn clear_anchor_status_state() {
    ANCHOR_TASKBAR.take();
    ATTENTION_WINDOWS.with_borrow_mut(|set| set.clear());
    UNMAPPED_PROGRESS.with_borrow_mut(|map| map.clear());
    ANCHOR_FLASHING.set(false);
}

fn is_window_attention(window_id: &str) -> bool {
    ATTENTION_WINDOWS.with_borrow(|set| set.contains(window_id))
}

fn window_progress(window_id: &str) -> Option<TaskbarProgress> {
    UNMAPPED_PROGRESS.with_borrow(|map| map.get(window_id).copied())
}

fn aggregate_anchor_progress(map: &HashMap<String, TaskbarProgress>) -> Option<TaskbarProgress> {
    let rank = |state: TaskbarState| -> u8 {
        match state {
            TaskbarState::Error => 4,
            TaskbarState::Paused => 3,
            TaskbarState::Normal => 2,
            TaskbarState::Indeterminate => 1,
            TaskbarState::None => 0,
        }
    };
    let top_rank = map.values().map(|p| rank(p.state)).max().unwrap_or(0);
    if top_rank == 0 {
        return None;
    }
    let state = match top_rank {
        4 => TaskbarState::Error,
        3 => TaskbarState::Paused,
        2 => TaskbarState::Normal,
        1 => TaskbarState::Indeterminate,
        _ => return None,
    };
    if state == TaskbarState::Indeterminate {
        return Some(TaskbarProgress { state, value: None });
    }
    let mut sum_ratio = 0.0f64;
    let mut count = 0u64;
    for progress in map.values().filter(|p| p.state == state) {
        if let Some(value) = progress
            .value
            .filter(|v| v.total > 0 && v.completed <= v.total)
        {
            sum_ratio += value.completed as f64 / value.total as f64;
            count += 1;
        }
    }
    if count > 0 {
        const SCALE: u64 = 10_000;
        let completed = ((sum_ratio / count as f64) * SCALE as f64)
            .round()
            .clamp(0.0, SCALE as f64) as u64;
        Some(TaskbarProgress {
            state,
            value: Some(TaskbarValue {
                completed,
                total: SCALE,
            }),
        })
    } else if matches!(state, TaskbarState::Error | TaskbarState::Paused) {
        Some(TaskbarProgress {
            state,
            value: Some(TaskbarValue {
                completed: 1,
                total: 1,
            }),
        })
    } else {
        None
    }
}

fn anchor_progress_value(progress: Option<TaskbarProgress>) -> (TBPFLAG, Option<(u64, u64)>) {
    let Some(progress) = progress else {
        return (TBPF_NOPROGRESS, None);
    };
    let state = match progress.state {
        TaskbarState::None => return (TBPF_NOPROGRESS, None),
        TaskbarState::Indeterminate => return (TBPF_INDETERMINATE, None),
        TaskbarState::Normal => TBPF_NORMAL,
        TaskbarState::Paused => TBPF_PAUSED,
        TaskbarState::Error => TBPF_ERROR,
    };
    match progress.value {
        Some(value) if value.total > 0 && value.completed <= value.total => {
            (state, Some((value.completed, value.total)))
        }
        _ => (TBPF_NOPROGRESS, None),
    }
}

fn sync_anchor_progress() {
    let Some(anchor) = anchor_hwnd() else {
        return;
    };
    let aggregated = UNMAPPED_PROGRESS.with_borrow(aggregate_anchor_progress);
    let (flag, fraction) = anchor_progress_value(aggregated);
    let taskbar = ANCHOR_TASKBAR.with_borrow_mut(|slot| {
        if slot.is_none() && flag != TBPF_NOPROGRESS {
            // SAFETY: invoked on the anchor HWND's COM STA.
            if let Ok(list) = unsafe {
                CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                    .and_then(|list| {
                        list.HrInit()?;
                        Ok(list)
                    })
            } {
                *slot = Some(list);
            }
        }
        slot.clone()
    });
    let Some(taskbar) = taskbar else {
        return;
    };
    // SAFETY: anchor belongs to this STA and is confirmed live above.
    unsafe {
        if let Some((done, total)) = fraction {
            let _ = taskbar.SetProgressValue(anchor, done, total);
        }
        let _ = taskbar.SetProgressState(anchor, flag);
    }
}

fn sync_anchor_attention(pulse: bool) {
    let Some(anchor) = anchor_hwnd() else {
        ANCHOR_FLASHING.set(false);
        return;
    };
    let any_active = ATTENTION_WINDOWS.with_borrow(|set| !set.is_empty());
    if any_active {
        if pulse {
            ANCHOR_FLASHING.set(true);
            // SAFETY: anchor is owned by this UI thread and confirmed live above.
            // Flashing 3 times leaves the taskbar button highlighted in amber
            // until the flashing unmapped window is opened or dismissed.
            unsafe {
                let _ = FlashWindowEx(&FLASHWINFO {
                    cbSize: size_of::<FLASHWINFO>() as u32,
                    hwnd: anchor,
                    dwFlags: FLASHW_TRAY,
                    uCount: 3,
                    dwTimeout: 0,
                });
            }
        }
    } else if ANCHOR_FLASHING.replace(false) {
        // SAFETY: anchor is owned by this UI thread and confirmed live above.
        unsafe {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd: anchor,
                dwFlags: FLASHW_STOP,
                uCount: 0,
                dwTimeout: 0,
            });
        }
    }
}

pub(super) fn set_window_progress(window_id: &str, progress: Option<TaskbarProgress>) {
    let normalized = progress.filter(|p| p.state != TaskbarState::None);
    let changed = UNMAPPED_PROGRESS.with_borrow_mut(|map| match normalized {
        Some(value) => map.insert(window_id.to_owned(), value) != Some(value),
        None => map.remove(window_id).is_some(),
    });
    if changed {
        sync_anchor_progress();
    }
}

fn prune_window_statuses(entries: &[Entry]) {
    let live: HashSet<&str> = entries.iter().map(|e| e.window_id.as_str()).collect();
    let attention_changed = ATTENTION_WINDOWS.with_borrow_mut(|set| {
        let before = set.len();
        set.retain(|id| live.contains(id.as_str()));
        set.len() != before
    });
    let progress_changed = UNMAPPED_PROGRESS.with_borrow_mut(|map| {
        let before = map.len();
        map.retain(|id, _| live.contains(id.as_str()));
        map.len() != before
    });
    if attention_changed {
        sync_anchor_attention(false);
    }
    if progress_changed {
        sync_anchor_progress();
    }
}

pub(in crate::shell) fn attention(app: &tauri::AppHandle, key: String) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some((proxy_hwnd, _target)) = artwork::lookup(&handle, &key) else {
            return;
        };
        ATTENTION_WINDOWS.with_borrow_mut(|set| {
            set.insert(key);
        });
        sync_anchor_attention(true);
        // SAFETY: proxy_hwnd belongs to the live UI-thread Group checked above.
        unsafe {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd: proxy_hwnd,
                dwFlags: FLASHW_TRAY,
                uCount: 1,
                dwTimeout: 0,
            });
            let _ = DwmInvalidateIconicBitmaps(proxy_hwnd);
        }
    });
}

struct AnchorData {
    app: tauri::AppHandle,
    _icon: Icon,
}

pub(super) fn anchor_hwnd() -> Option<HWND> {
    let hwnd = ANCHOR_HWND.get();
    // SAFETY: read-only liveness check for our UI-thread-owned taskbar anchor HWND.
    (!hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() }).then_some(hwnd)
}

pub(in crate::shell) fn shutdown() {
    clear_anchor_status_state();
    let hwnd = ANCHOR_HWND.replace(HWND::default());
    // SAFETY: checks liveness and destroys our UI-thread-owned anchor HWND on exit.
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        // SAFETY: hwnd is owned by this UI thread and confirmed live above.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn ensure_anchor(app: &tauri::AppHandle) -> Result<HWND> {
    if let Some(existing) = anchor_hwnd() {
        return Ok(existing);
    }
    let icon = Icon::from_image(&icons::brand())?;
    let title: Vec<_> = "AnyRemote".encode_utf16().chain(Some(0)).collect();
    // SAFETY: registers our private UI-thread class and creates a resident
    // minimized taskbar anchor HWND whose AppUserModelID and iconic thumbnail
    // attributes are installed before showing it without activation.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_NOCLOSE,
            lpfnWndProc: Some(anchor_proc),
            hInstance: instance.into(),
            lpszClassName: ANCHOR_CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let data = Box::new(AnchorData {
            app: app.clone(),
            _icon: icon,
        });
        let raw = Box::into_raw(data);
        let hwnd = match CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOACTIVATE,
            ANCHOR_CLASS_NAME,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            0,
            0,
            640,
            400,
            None,
            None,
            Some(instance.into()),
            Some(raw.cast()),
        ) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                drop(Box::from_raw(raw));
                return Err(error);
            }
        };
        super::windows::install(hwnd, super::LIBRARY_ID, false)?;
        let stored = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AnchorData;
        if !stored.is_null() {
            (*stored)._icon.set_on(hwnd);
        }
        let yes = BOOL(1);
        for attribute in [
            DWMWA_FORCE_ICONIC_REPRESENTATION,
            DWMWA_HAS_ICONIC_BITMAP,
            DWMWA_DISALLOW_PEEK,
            DWMWA_EXCLUDED_FROM_PEEK,
        ] {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&yes as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            );
        }
        ANCHOR_HWND.set(hwnd);
        Ok(hwnd)
    }
}

unsafe extern "system" fn anchor_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE stores our heap-allocated AnchorData in GWLP_USERDATA
    // and WM_NCDESTROY clears the slot before freeing it on this same UI thread.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(long.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AnchorData;
        match message {
            WM_QUERYOPEN => {
                if !data.is_null() {
                    crate::launcher::show_or_report(&(*data).app);
                }
                return LRESULT(0);
            }
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_RESTORE as usize => {
                if !data.is_null() {
                    crate::launcher::show_or_report(&(*data).app);
                }
                return LRESULT(0);
            }
            WM_ACTIVATE if word.0 & 0xffff != WA_INACTIVE as usize => {
                if !IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
                }
                if !data.is_null() {
                    crate::launcher::show_or_report(&(*data).app);
                }
                return LRESULT(0);
            }
            WM_CLOSE => return LRESULT(0),
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_CLOSE as usize => return LRESULT(0),
            WM_DWMSENDICONICTHUMBNAIL => {
                let width = ((long.0 >> 16) & 0xffff) as u32;
                let height = (long.0 & 0xffff) as u32;
                if let Ok(bitmap) = Bitmap::from_icon(&icons::brand(), width, height) {
                    let _ = DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0);
                }
                return LRESULT(0);
            }
            // Keep taskbar thumbnail previews only; suppress desktop Aero Peek
            // floating live-preview frames.
            WM_DWMSENDICONICLIVEPREVIEWBITMAP => return LRESULT(0),
            WM_NCDESTROY => {
                if ANCHOR_HWND.get() == hwnd {
                    ANCHOR_HWND.set(HWND::default());
                    clear_anchor_status_state();
                }
                if !data.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(data));
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    window_id: String,
    title: String,
    application_id: String,
}

fn entries(directory: &Directory) -> Vec<Entry> {
    let online: HashSet<_> = directory
        .backends
        .iter()
        .filter(|backend| backend.status == "online")
        .map(|backend| backend.id.as_str())
        .collect();
    let apps: HashMap<_, _> = directory
        .applications
        .iter()
        .filter(|app| online.contains(app.backend_id.as_str()))
        .map(|app| (app.id.as_str(), app))
        .collect();
    let mapped: HashSet<_> = directory
        .mappings
        .iter()
        .map(|mapping| mapping.window_id.as_str())
        .collect();
    directory
        .windows
        .iter()
        .filter(|window| !mapped.contains(window.id.as_str()))
        .filter_map(|window| {
            let app = apps.get(window.application_id.as_str())?;
            Some(Entry {
                window_id: window.id.clone(),
                title: format!("{} · {}", app.name, window.title),
                application_id: app.id.clone(),
            })
        })
        .collect()
}

struct Target {
    preview_requested: Cell<bool>,
    entry: Entry,
    icon: Icon,
    remote: Option<RemoteArtwork>,
    alive: Arc<AtomicBool>,
    activate: Activate,
}

struct Proxy {
    index: usize,
    hwnd: Cell<HWND>,
    target: Rc<Target>,
    registered: Cell<bool>,
    tabs: Rc<dyn Tabs>,
}

/// Explorer may accept a tab and then refuse to order it. Keep those two
/// operations distinct so partial registrations can always be rolled back.
trait Tabs {
    fn register(&self, hwnd: HWND, parent: HWND) -> Result<()>;
    fn append(&self, hwnd: HWND) -> Result<()>;
    fn remove(&self, hwnd: HWND);
}

impl Tabs for ITaskbarList3 {
    fn register(&self, hwnd: HWND, parent: HWND) -> Result<()> {
        // SAFETY: both handles belong to the launcher STA.
        unsafe { self.RegisterTab(hwnd, parent) }
    }
    fn append(&self, hwnd: HWND) -> Result<()> {
        // SAFETY: the caller registered this proxy with the current button.
        unsafe { self.SetTabOrder(hwnd, HWND::default()) }
    }
    fn remove(&self, hwnd: HWND) {
        // SAFETY: the HWND is still owned by the proxy during cleanup.
        unsafe {
            let _ = self.UnregisterTab(hwnd);
        }
    }
}

#[path = "launcher_artwork.rs"]
mod artwork;
pub(super) use artwork::invalidate;
use artwork::{Reader, RemoteArtwork};

impl Proxy {
    fn retire(&self) {
        self.target.alive.store(false, Ordering::Release);
        let hwnd = self.hwnd.replace(HWND::default());
        if !hwnd.is_invalid() {
            if self.registered.replace(false) {
                self.tabs.remove(hwnd);
            }
            // SAFETY: proxy creation and destruction occur on the owning UI thread.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.retire();
    }
}

struct Group {
    entries: RefCell<Vec<Entry>>,
    parent: HWND,
    proxies: RefCell<Vec<Rc<Proxy>>>,
    alive: Arc<AtomicBool>,
    activate: Activate,
    reader: Option<Reader>,
}

impl Group {
    fn refresh_titles(&self, entries: &[Entry]) -> Result<bool> {
        {
            let current = self.entries.borrow();
            if current.as_slice() == entries {
                return Ok(true);
            }
            if current.len() != entries.len()
                || !current.iter().zip(entries).all(|(a, b)| {
                    a.window_id == b.window_id && a.application_id == b.application_id
                })
            {
                return Ok(false);
            }
        }
        let proxies = self.proxies.borrow().clone();
        for proxy in proxies {
            if !self.alive.load(Ordering::Acquire) {
                break;
            }
            let entry = &entries[proxy.index];
            if self.entries.borrow()[proxy.index].title != entry.title {
                let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
                // SAFETY: this STA owns the HWND. No borrow spans native calls.
                unsafe {
                    SetWindowTextW(proxy.hwnd.get(), PCWSTR(title.as_ptr()))?;
                }
            }
        }
        self.entries.replace(entries.to_vec());
        Ok(true)
    }

    fn can_register(&self) -> bool {
        // SAFETY: a live group owns its parent until WM_NCDESTROY.
        self.alive.load(Ordering::Acquire) && unsafe { IsWindowVisible(self.parent).as_bool() }
    }

    fn register(&self) -> Result<()> {
        if !self.can_register() {
            return Ok(());
        }
        if self.entries.borrow().is_empty() {
            diagnostic!("Launcher taskbar previews ready: 0 of 0");
            return Ok(());
        }
        // SAFETY: this is the parent window's initialized COM STA.
        let tabs: ITaskbarList3 =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)? };
        // SAFETY: a fresh taskbar interface is initialized before registration.
        unsafe { tabs.HrInit()? };
        self.populate(|| self.can_register(), Rc::new(tabs));
        Ok(())
    }

    /// Called on a new projection, in catalog order. Only accepted targets
    /// retain HWNDs. Explorer chooses the available capacity for this button.
    fn populate(&self, available: impl Fn() -> bool, tabs: Rc<dyn Tabs>) {
        let entries = self.entries.borrow().clone();
        let count = entries.len();
        let current = || self.alive.load(Ordering::Acquire) && available();
        let mut invalid_slot = None;
        for (index, entry) in entries.into_iter().enumerate() {
            if !current() {
                return;
            }
            let proxy = match self.create_proxy(index, entry, tabs.clone()) {
                Ok(proxy) => Rc::new(proxy),
                Err(error) => {
                    diagnostic!(
                        "Cannot create launcher preview {} of {count}: {error}",
                        index + 1
                    );
                    if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
                        break;
                    }
                    continue;
                }
            };
            if !current() {
                return;
            }
            if let Err(error) = tabs.register(proxy.hwnd.get(), self.parent) {
                diagnostic!(
                    "Cannot register launcher preview {} of {count}: {error}",
                    index + 1
                );
                if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) {
                    break;
                }
                continue;
            }
            proxy.registered.set(true);
            if !current() {
                return;
            }
            if let Err(error) = tabs.append(proxy.hwnd.get()) {
                diagnostic!(
                    "Cannot order launcher preview {} of {count}: {error}",
                    index + 1
                );
                // E_INVALIDARG can also concern an individual tab. Let another
                // valid HWND try that slot before treating it as exhausted.
                let slot = self.proxies.borrow().len();
                if error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
                    || (error.code() == E_INVALIDARG && invalid_slot.replace(slot) == Some(slot))
                {
                    break;
                }
                continue;
            }
            if !current() {
                return;
            }
            let target = proxy.target.clone();
            self.proxies.borrow_mut().push(proxy);
            target.alive.store(true, Ordering::Release);
            if let Some(remote) = &target.remote {
                remote.admitted(&target);
            }
        }
        diagnostic!(
            "Launcher taskbar previews ready: {} of {count}",
            self.proxies.borrow().len()
        );
    }

    fn stop(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        let proxies = self.proxies.take();
        for proxy in &proxies {
            proxy.target.alive.store(false, Ordering::Release);
        }
        for proxy in proxies {
            proxy.retire();
        }
    }

    fn create_proxy(&self, index: usize, entry: Entry, tabs: Rc<dyn Tabs>) -> Result<Proxy> {
        let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
        let target = Rc::new(Target {
            preview_requested: Cell::new(false),
            icon: Icon::from_image(&icons::application(&entry.application_id))?,
            remote: self.reader.clone().map(RemoteArtwork::new),
            entry,
            alive: Arc::new(AtomicBool::new(false)),
            activate: self.activate.clone(),
        });
        // SAFETY: the registered window class is STA-owned. WM_NCCREATE
        // retains its own Rc. The proxy owns the HWND before any fallible setup.
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS_NAME,
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_CAPTION,
                0,
                0,
                640,
                400,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                Some((&target as *const Rc<Target>).cast()),
            )?;
            let proxy = Proxy {
                index,
                hwnd: Cell::new(hwnd),
                target: target.clone(),
                registered: Cell::new(false),
                tabs,
            };
            super::windows::install(hwnd, super::LIBRARY_ID, false)?;
            target.icon.set_on(hwnd);
            let yes = BOOL(1);
            for attribute in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
                DwmSetWindowAttribute(
                    hwnd,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                )?;
            }
            // Disable desktop Aero Peek floating frames while preserving the
            // taskbar thumbnail strip.
            for attribute in [DWMWA_DISALLOW_PEEK, DWMWA_EXCLUDED_FROM_PEEK] {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                );
            }
            Ok(proxy)
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum WatchState {
    WaitingForButton,
    Ready,
    Refreshing { pending_replay: Option<bool> },
    Retired,
}

struct ShellWatch {
    created_message: u32,
    state: Cell<WatchState>,
    project: Box<dyn Fn(HWND, bool) -> std::result::Result<(), String>>,
}

impl ShellWatch {
    fn update(&self, parent: HWND, mut button_created: bool) {
        match self.state.get() {
            WatchState::WaitingForButton if !button_created => return,
            WatchState::Retired => return,
            WatchState::Refreshing { pending_replay } => {
                // COM may dispatch a new directory or button notification while
                // admitting tabs. Re-read the latest directory once it returns.
                self.state.set(WatchState::Refreshing {
                    pending_replay: Some(button_created || pending_replay == Some(true)),
                });
                return;
            }
            _ => {}
        }
        loop {
            self.state.set(WatchState::Refreshing {
                pending_replay: None,
            });
            let result = (self.project)(parent, button_created);
            let ready = result.is_ok();
            if let Err(error) = result {
                diagnostic!("Launcher taskbar previews unavailable: {error}");
            }
            match self.state.get() {
                WatchState::Retired => return,
                WatchState::Refreshing {
                    pending_replay: Some(replay),
                } if ready || replay => {
                    button_created = replay;
                }
                _ => {
                    self.state.set(if ready {
                        WatchState::Ready
                    } else {
                        WatchState::WaitingForButton
                    });
                    return;
                }
            }
        }
    }
}

/// Keep AnyRemote resident on the Windows taskbar via a dedicated minimized
/// anchor HWND so hovering AnyRemote always shows remote app preview thumbnails
/// even while the floating search palette is dismissed.
pub(super) fn watch(window: &WebviewWindow) -> std::result::Result<(), String> {
    let app = window.app_handle().clone();
    let hwnd = ensure_anchor(&app).map_err(|e| e.to_string())?;
    let activation_app = app.clone();
    let reader = Reader::new(app.clone());
    let activate: Activate = Rc::new(move |window_id, alive| {
        let app = activation_app.clone();
        let origin = crate::launcher::foreground();
        tauri::async_runtime::spawn(async move {
            if let Err(error) =
                crate::host::open_taskbar_window(app, window_id, alive, origin).await
            {
                diagnostic!("Cannot open taskbar target: {error}");
            }
        });
    });
    // SAFETY: setup runs on the launcher's owning thread before showing anchor.
    unsafe {
        if GetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, None).as_bool() {
            return Ok(());
        }
        let created_message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if created_message == 0 {
            return Err(Error::from_thread().to_string());
        }
        let watch = Rc::new(ShellWatch {
            created_message,
            state: Cell::new(WatchState::WaitingForButton),
            project: Box::new(move |parent, replay| {
                let directory = app.state::<Host>().snapshot()?;
                let reader = (directory.mode == "remote").then(|| reader.clone());
                install_group(
                    parent,
                    entries(&directory),
                    activate.clone(),
                    replay,
                    reader,
                )
                .map_err(|e| e.to_string())
            }),
        });
        let data = Rc::into_raw(watch);
        if !SetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, data as usize).as_bool() {
            drop(Rc::from_raw(data));
            return Err("Cannot monitor the launcher taskbar button".into());
        }
        let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        Ok(())
    }
}

pub(super) fn refresh(window: &WebviewWindow) -> std::result::Result<(), String> {
    let hwnd = match anchor_hwnd() {
        Some(anchor) => anchor,
        None => window.hwnd().map_err(|e| e.to_string())?,
    };
    let mut data = 0;
    // SAFETY: the subclass owns a strong count. Retain another across COM calls
    // that can synchronously reenter User32 and destroy the parent window.
    unsafe {
        if GetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, Some(&mut data)).as_bool() {
            let ptr = data as *const ShellWatch;
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, false);
        }
    }
    Ok(())
}

unsafe extern "system" fn shell_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: watch installs one strong count on this HWND. Borrow a separate
    // count while updating, since the Shell can pump messages during COM calls.
    unsafe {
        let ptr = data as *const ShellWatch;
        if message == WM_NCDESTROY {
            (*ptr).state.set(WatchState::Retired);
            let _ = RemoveWindowSubclass(hwnd, Some(shell_proc), id);
            drop(Rc::from_raw(ptr));
        } else if message == (*ptr).created_message {
            ANCHOR_TASKBAR.take();
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, true);
            sync_anchor_progress();
            if ATTENTION_WINDOWS.with_borrow(|set| !set.is_empty()) {
                sync_anchor_attention(true);
            }
        }
        DefSubclassProc(hwnd, message, word, long)
    }
}

fn install_group(
    parent: HWND,
    entries: Vec<Entry>,
    activate: Activate,
    replay: bool,
    reader: Option<Reader>,
) -> Result<()> {
    prune_window_statuses(&entries);
    // SAFETY: this function runs on the parent HWND's COM/UI thread. Every raw
    // reference is owned by its HWND/subclass and removed at WM_NCDESTROY.
    unsafe {
        // Compare the current projection on the owning UI thread. Lifetime
        // tokens cancel pending clicks before retiring the previous proxies.
        let mut data = 0;
        if GetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, Some(&mut data)).as_bool() {
            let old = Rc::clone(&*(data as *const Rc<Group>));
            // A hidden launcher's late Shell message has no new button to bind.
            if (!replay || !old.can_register()) && old.refresh_titles(&entries)? {
                return Ok(());
            }
            if !RemoveWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID).as_bool() {
                return Err(Error::new(E_FAIL, "Cannot replace launcher previews"));
            }
            let old = Box::from_raw(data as *mut Rc<Group>);
            old.stop();
        }
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_NOCLOSE,
            lpfnWndProc: Some(proxy_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let group = Rc::new(Group {
            entries: RefCell::new(entries),
            parent,
            proxies: RefCell::default(),
            alive: Arc::new(AtomicBool::new(true)),
            activate,
            reader,
        });
        let data = Box::into_raw(Box::new(group.clone()));
        if !SetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(Error::new(
                E_FAIL,
                "Cannot install launcher taskbar previews",
            ));
        }
        // The taskbar button may already exist when discovery changes.
        group.register()
    }
}

unsafe extern "system" fn parent_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: this subclass owns the Rc until WM_NCDESTROY. Clone to survive
    // synchronous reentry while registering or unregistering taskbar entries.
    let group = unsafe { Rc::clone(&*(data as *const Rc<Group>)) };
    if message == WM_NCDESTROY {
        group.stop();
        // SAFETY: remove the exact subclass before releasing its owning Rc.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID);
            drop(Box::from_raw(data as *mut Rc<Group>));
        }
    }
    // SAFETY: continue the original parent's message chain unchanged.
    unsafe { DefSubclassProc(hwnd, message, word, long) }
}

unsafe extern "system" fn proxy_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    // SAFETY: creation passes a live Rc<Target>; subsequent messages retrieve
    // the window-owned clone. WM_NCDESTROY clears the slot before releasing it.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(long.0 as *const CREATESTRUCTW);
            let target = Rc::clone(&*(create.lpCreateParams as *const Rc<Target>));
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                Box::into_raw(Box::new(target)) as isize,
            );
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rc<Target>;
        if data.is_null() {
            return DefWindowProcW(hwnd, message, word, long);
        }
        let target = Rc::clone(&*data);
        match message {
            WM_GETICON => {
                if let Some(remote) = &target.remote {
                    remote.request(&target, WindowAssetKind::Icon);
                }
            }
            WM_ACTIVATE if word.0 & 0xffff != WA_INACTIVE as usize => {
                let cleared =
                    ATTENTION_WINDOWS.with_borrow_mut(|set| set.remove(&target.entry.window_id));
                if cleared {
                    sync_anchor_attention(false);
                    let _ = DwmInvalidateIconicBitmaps(hwnd);
                }
                if target.alive.load(Ordering::Acquire) {
                    (target.activate)(target.entry.window_id.clone(), target.alive.clone());
                }
                return LRESULT(0);
            }
            // These are launch entries; closing one must never close a remote
            // application or destroy its independent mapped window.
            WM_CLOSE => return LRESULT(0),
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_CLOSE as usize => return LRESULT(0),
            WM_DWMSENDICONICTHUMBNAIL => {
                if let Some(remote) = &target.remote {
                    remote.request(&target, WindowAssetKind::Icon);
                    remote.request(&target, WindowAssetKind::Thumbnail);
                    remote.request(&target, WindowAssetKind::TaskbarProgress);
                }
                if !target.preview_requested.replace(true) {
                    diagnostic!("Launcher preview requested: {}", target.entry.window_id);
                }
                let width = ((long.0 >> 16) & 0xffff) as u32;
                let height = (long.0 & 0xffff) as u32;
                let attention = is_window_attention(&target.entry.window_id);
                let progress = window_progress(&target.entry.window_id);
                let result = (|| {
                    let base = if let Some(remote) = &target.remote {
                        if let Some(bitmap) = remote.thumbnail(width, height)? {
                            bitmap
                        } else if let Some(image) = remote.icon_image() {
                            Rc::new(Bitmap::from_icon(&image, width, height)?)
                        } else {
                            Rc::new(Bitmap::from_icon(
                                &icons::application(&target.entry.application_id),
                                width,
                                height,
                            )?)
                        }
                    } else {
                        Rc::new(Bitmap::from_icon(
                            &icons::application(&target.entry.application_id),
                            width,
                            height,
                        )?)
                    };
                    if attention || progress.is_some() {
                        let mut decorated = base.clone_bitmap()?;
                        decorated.apply_status_overlays(attention, progress);
                        Ok(Rc::new(decorated))
                    } else {
                        Ok(base)
                    }
                })()
                .and_then(|bitmap| DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0));
                if let Err(error) = result {
                    diagnostic!("Cannot render launcher preview: {error}");
                }
                return LRESULT(0);
            }
            // Keep taskbar thumbnails only; suppress desktop Aero Peek live preview.
            WM_DWMSENDICONICLIVEPREVIEWBITMAP => return LRESULT(0),
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(data));
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

#[cfg(test)]
#[path = "launcher_previews_tests.rs"]
mod tests;
