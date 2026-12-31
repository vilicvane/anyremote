//! Non-invasive Windows 11 notification-area (system tray) observation and
//! opt-in icon activation.
//!
//! Design invariants:
//! - Zero DLL injection into `explorer.exe` or third-party applications.
//! - Discovers both already-running and newly added tray icons in the current
//!   interactive session by joining `HKCU\Control Panel\NotifyIconSettings`
//!   (where Windows 11 `explorer.exe` persists `ExecutablePath`, `UID` /
//!   `IconGuid`, `InitialTooltip`, and PNG `IconSnapshot`) with live
//!   `Shell_NotifyIconGetRect` verification and `Shell_TrayWnd` UIA tooltips.
//! - Never modifies `IsPromoted` for unselected icons. Only icons explicitly
//!   watched by an authorized connection are temporarily promoted onto
//!   `Shell_TrayWnd`, and their original `IsPromoted` state is restored
//!   immediately upon unwatch, authority loss, disconnect, or host shutdown.

use crate::{
    app_identity::{executable_friendly_name, process_aumid, sanitize_app_name, taskbar_group_id},
    tray_wgc::{self, TaskbarFrameStrip, TaskbarWatcher},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{RequestId, TrayIconAction, TrayIconInfo};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    ffi::OsStr,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FILETIME, HANDLE, HWND, LPARAM, POINT,
            RECT, WAIT_OBJECT_0,
        },
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, SelectObject,
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_ENUMERATE_SUB_KEYS, KEY_NOTIFY, KEY_QUERY_VALUE,
                KEY_SET_VALUE, REG_BINARY, REG_DWORD, REG_NOTIFY_CHANGE_LAST_SET,
                REG_NOTIFY_CHANGE_NAME, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegDeleteValueW,
                RegEnumKeyExW, RegNotifyChangeKeyValue, RegOpenKeyExW, RegQueryValueExW,
                RegSetValueExW,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                CreateEventW, GetCurrentProcessId, GetProcessTimes, INFINITE, OpenProcess,
                PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
                SetEvent, WaitForMultipleObjects,
            },
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
                TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_InvokePatternId,
            },
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
                MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
            },
            Shell::{
                KF_FLAG_DEFAULT, NOTIFYICONIDENTIFIER, SHGetKnownFolderPath,
                Shell_NotifyIconGetRect,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, EnumWindows, FindWindowExW, FindWindowW,
                GA_ROOT, GWL_STYLE, GetAncestor, GetCursorPos, GetDesktopWindow, GetShellWindow,
                GetSystemMetrics, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
                HWND_MESSAGE, IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetCursorPos, SetForegroundWindow,
                WS_CAPTION, WindowFromPoint,
            },
        },
    },
    core::{BOOL, BSTR, GUID, PCWSTR, PWSTR, w},
};

const NOTIFY_ICON_SETTINGS_SUBKEY: &str = r"Control Panel\NotifyIconSettings";
/// Windows 11 Explorer's internal overflow/system pseudo-GUID entry.
const EXPLORER_CHEVRON_GUID: &str = "{7820AE78-23E3-4229-82C1-E41CB67D5B9C}";
const MAX_TRAY_ICONS: usize = 64;
const MAX_PNG_BYTES: usize = 65_536;
/// Fallback liveness/artwork refresh interval when watched tray icons cannot
/// use event-driven borderless WGC (e.g. Windows 10 builds < 20348). On Windows
/// 11+, promoted tray icon visuals and `NIM_DELETE` are event-driven via WGC.
const WATCHED_FALLBACK_POLL_INTERVAL_MS: u32 = 5_000;
/// Maximum cached distinct live artwork frames kept per tray icon for
/// content-addressed frame deduplication (covers blank-blink, two-frame swaps,
/// and multi-frame animated spinners without re-encoding or re-sending PNGs).
const TRAY_FRAME_CACHE_PER_ICON: usize = 8;
/// Coarse background safety check when a client is connected but has zero
/// tray icons mapped (explicit `ListTrayIcons`, `RegNotifyChangeKeyValue`, and
/// debounced window open/close activity still refresh promptly); disconnected
/// sessions wait with `INFINITE`.
const IDLE_CONNECTED_POLL_INTERVAL_MS: u32 = 15_000;
/// Periodic safety interval for a full `NotifyIconSettings` + session-window
/// rescan in case a silent `NIM_ADD` reuses an existing registry subkey without
/// triggering `RegNotifyChangeKeyValue` or opening a window. Routine 5 s / 15 s
/// polls verify only already-known live icons directly.
const FULL_RESCAN_INTERVAL: Duration = Duration::from_secs(60);
/// Minimum interval between activity-triggered tray scans during bursts of
/// window open/close events.
const ACTIVITY_COALESCE: Duration = Duration::from_millis(750);
const ACTIVITY_DEBOUNCE: Duration = Duration::from_millis(250);
/// Maximum time the event-driven WGC taskbar watcher may remain unresponsive to
/// a watched-rect change before it is detached and tray observation falls back
/// to borderless `PrintWindow` polling.
const WGC_WATCHER_UNRESPONSIVE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct TrayActivation {
    pub icon_id: String,
    pub action: TrayIconAction,
    pub click_anchor: Option<[i32; 2]>,
    pub owner_pids: Vec<u32>,
    pub pre_existing_hwnds: Vec<isize>,
    pub click_ms: u64,
    pub dismiss_wait_ms: u64,
    pub fast_path: bool,
}

pub(crate) enum TrayOutcome {
    Listed {
        connection: u64,
        request_id: RequestId,
        icons: Vec<TrayIconInfo>,
    },
    Changed {
        icons: Vec<TrayIconInfo>,
    },
    Activated {
        connection: u64,
        request_id: RequestId,
        result: Result<TrayActivation>,
    },
}

enum WorkerCommand {
    SetAllowed(bool),
    Connect(u64),
    Disconnect(u64),
    NotifyActivity,
    List {
        connection: u64,
        request_id: RequestId,
    },
    SetWatch {
        connection: u64,
        request_id: RequestId,
        icon_ids: Vec<String>,
    },
    Shutdown,
}

#[derive(Default)]
pub(crate) struct TrayClickSignal(OnceLock<Option<[i32; 2]>>);

impl TrayClickSignal {
    pub(crate) fn mark_started(&self, anchor: Option<[i32; 2]>) {
        let _ = self.0.set(anchor);
    }

    pub(crate) fn is_started(&self) -> bool {
        self.0.get().is_some()
    }

    pub(crate) fn anchor(&self) -> Option<[i32; 2]> {
        self.0.get().copied().flatten()
    }
}

enum ActivateCommand {
    Activate {
        connection: u64,
        request_id: RequestId,
        icon_id: String,
        action: TrayIconAction,
        dismissing_hwnds: Vec<isize>,
        click_signal: Option<Arc<TrayClickSignal>>,
    },
    HoverLeave {
        connection: u64,
        request_id: RequestId,
        icon_id: String,
        avoid_rects: Vec<[i32; 4]>,
    },
    ActivateInternal {
        icon_id: String,
        action: TrayIconAction,
    },
    Shutdown,
}

#[derive(Default)]
struct PromotionState {
    /// Original `IsPromoted` value before AnyRemote promoted an opted-in icon.
    original_promoted: HashMap<String, Option<u32>>,
    /// Temporarily promoted icons awaiting delayed `IsPromoted` restoration
    /// after a context-menu click so Explorer does not rearrange `Shell_TrayWnd`
    /// while the remote application is opening its popup menu.
    deferred_unpromote: HashMap<String, (Option<u32>, Instant)>,
}

struct Shared {
    inbox: VecDeque<WorkerCommand>,
    activate_inbox: VecDeque<ActivateCommand>,
    outbox: VecDeque<TrayOutcome>,
    last_icons: Vec<TrayIconInfo>,
    allowed: bool,
    watched_by_conn: HashMap<u64, BTreeSet<String>>,
    live_pids: HashMap<String, u32>,
    live_owner_pids: HashMap<String, Vec<u32>>,
    known_live_by_id: HashMap<String, LiveIcon>,
}

pub(crate) struct TrayHost {
    shared: Arc<Mutex<Shared>>,
    wake_event: Option<Arc<OwnedHandle>>,
    activate_wake_event: Option<Arc<OwnedHandle>>,
    reply_event: OwnedHandle,
    activator: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
    last_allowed: bool,
}

impl TrayHost {
    pub(crate) fn new(initial_allowed: bool) -> Result<Self> {
        let reply_event = create_auto_event()?;
        let wake_event = Arc::new(create_auto_event()?);
        let activate_wake_event = Arc::new(create_auto_event()?);
        let promotions = Arc::new(Mutex::new(PromotionState::default()));
        let shared = Arc::new(Mutex::new(Shared {
            inbox: VecDeque::new(),
            activate_inbox: VecDeque::new(),
            outbox: VecDeque::new(),
            last_icons: Vec::new(),
            allowed: initial_allowed,
            watched_by_conn: HashMap::new(),
            live_pids: HashMap::new(),
            live_owner_pids: HashMap::new(),
            known_live_by_id: HashMap::new(),
        }));

        let worker_shared = Arc::clone(&shared);
        let worker_promos = Arc::clone(&promotions);
        let worker_wake = Arc::clone(&wake_event);
        let reply_dup = duplicate_or_new_event(&reply_event)?;
        let worker = thread::Builder::new()
            .name("anyremote-tray-observer".into())
            .spawn(move || {
                run_worker(
                    worker_shared,
                    worker_promos,
                    worker_wake,
                    reply_dup,
                    initial_allowed,
                )
            })
            .context("spawn tray observer thread")?;

        let act_shared = Arc::clone(&shared);
        let act_promos = Arc::clone(&promotions);
        let act_wake = Arc::clone(&activate_wake_event);
        let act_observer_wake = Arc::clone(&wake_event);
        let act_reply_dup = duplicate_or_new_event(&reply_event)?;
        let activator = thread::Builder::new()
            .name("anyremote-tray-activator".into())
            .spawn(move || {
                run_activator(
                    act_shared,
                    act_promos,
                    act_wake,
                    act_observer_wake,
                    act_reply_dup,
                )
            })
            .context("spawn tray activator thread")?;

        Ok(Self {
            shared,
            wake_event: Some(wake_event),
            activate_wake_event: Some(activate_wake_event),
            reply_event,
            activator: Some(activator),
            worker: Some(worker),
            last_allowed: initial_allowed,
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled() -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared {
                inbox: VecDeque::new(),
                activate_inbox: VecDeque::new(),
                outbox: VecDeque::new(),
                last_icons: Vec::new(),
                allowed: false,
                watched_by_conn: HashMap::new(),
                live_pids: HashMap::new(),
                live_owner_pids: HashMap::new(),
                known_live_by_id: HashMap::new(),
            })),
            wake_event: None,
            activate_wake_event: None,
            reply_event: create_auto_event()?,
            activator: None,
            worker: None,
            last_allowed: false,
        })
    }

    pub(crate) fn event(&self) -> HANDLE {
        HANDLE(self.reply_event.as_raw_handle())
    }

    pub(crate) fn sync_allowed(&mut self, allowed: bool) {
        if self.last_allowed != allowed {
            self.last_allowed = allowed;
            {
                let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.allowed = allowed;
            }
            self.send(WorkerCommand::SetAllowed(allowed));
        }
    }

    pub(crate) fn connect(&self, connection: u64) {
        self.send(WorkerCommand::Connect(connection));
    }

    pub(crate) fn disconnect(&self, connection: u64) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.watched_by_conn.remove(&connection);
        }
        self.send(WorkerCommand::Disconnect(connection));
    }

    pub(crate) fn notify_activity(&self) {
        self.send(WorkerCommand::NotifyActivity);
    }

    pub(crate) fn list(&self, connection: u64, request_id: RequestId) {
        self.send(WorkerCommand::List {
            connection,
            request_id,
        });
    }

    pub(crate) fn set_watch(&self, connection: u64, request_id: RequestId, icon_ids: Vec<String>) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if icon_ids.is_empty() {
                guard.watched_by_conn.remove(&connection);
            } else {
                guard
                    .watched_by_conn
                    .insert(connection, icon_ids.iter().cloned().collect());
            }
        }
        self.send(WorkerCommand::SetWatch {
            connection,
            request_id,
            icon_ids,
        });
    }

    /// Returns the verified owning root PID for `icon_id` only when tray
    /// observation is allowed, `connection` is actively watching `icon_id`,
    /// and the tray icon is currently live.
    pub(crate) fn watched_icon_pid(&self, connection: u64, icon_id: &str) -> Option<u32> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.allowed {
            return None;
        }
        let watched = guard.watched_by_conn.get(&connection)?;
        if !watched.contains(icon_id) {
            return None;
        }
        guard.live_pids.get(icon_id).copied()
    }

    /// Returns all known owning process IDs for `icon_id` from the latest tray
    /// scan so the host runtime can arm transient popup matching BEFORE the
    /// tray worker thread injects `SendInput(RIGHTDOWN/RIGHTUP)`.
    pub(crate) fn icon_owner_pids(&self, icon_id: &str) -> Vec<u32> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pids) = guard.live_owner_pids.get(icon_id) {
            return pids.clone();
        }
        guard.live_pids.get(icon_id).copied().into_iter().collect()
    }

    pub(crate) fn activate(
        &self,
        connection: u64,
        request_id: RequestId,
        icon_id: String,
        action: TrayIconAction,
        dismissing_hwnds: Vec<isize>,
        click_signal: Option<Arc<TrayClickSignal>>,
    ) {
        self.send_activate(ActivateCommand::Activate {
            connection,
            request_id,
            icon_id,
            action,
            dismissing_hwnds,
            click_signal,
        });
    }

    pub(crate) fn hover_leave(
        &self,
        connection: u64,
        request_id: RequestId,
        icon_id: String,
        avoid_rects: Vec<[i32; 4]>,
    ) {
        self.send_activate(ActivateCommand::HoverLeave {
            connection,
            request_id,
            icon_id,
            avoid_rects,
        });
    }

    pub(crate) fn activate_internal(&self, icon_id: String, action: TrayIconAction) {
        self.send_activate(ActivateCommand::ActivateInternal { icon_id, action });
    }

    pub(crate) fn find_matching_icon(
        &self,
        app_group_id: Option<&str>,
        app_name: Option<&str>,
        fallback_token: Option<&str>,
    ) -> Option<String> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = app_group_id
            && let Some(icon) = guard
                .last_icons
                .iter()
                .find(|i| i.app_group_id.as_deref() == Some(group))
        {
            return Some(icon.icon_id.clone());
        }
        if let Some(name) = app_name.filter(|s| !s.is_empty())
            && let Some(icon) = guard.last_icons.iter().find(|i| {
                i.app_name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    || i.title.eq_ignore_ascii_case(name)
            })
        {
            return Some(icon.icon_id.clone());
        }
        if let Some(token) = fallback_token.filter(|s| !s.is_empty())
            && let Some(icon) = guard.last_icons.iter().find(|i| {
                i.app_name
                    .as_deref()
                    .is_some_and(|n| crate::runtime::normalized_app_token_matches(token, n))
                    || crate::runtime::normalized_app_token_matches(token, &i.title)
            })
        {
            return Some(icon.icon_id.clone());
        }
        None
    }

    pub(crate) fn drain(&self) -> Vec<TrayOutcome> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.outbox.drain(..).collect()
    }

    fn send(&self, cmd: WorkerCommand) {
        let Some(wake) = &self.wake_event else {
            return;
        };
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(cmd, WorkerCommand::NotifyActivity)
                && guard
                    .inbox
                    .iter()
                    .any(|item| matches!(item, WorkerCommand::NotifyActivity))
            {
                return;
            }
            guard.inbox.push_back(cmd);
        }
        // SAFETY: wake_event is a valid live auto-reset event handle.
        unsafe {
            let _ = SetEvent(HANDLE(wake.as_raw_handle()));
        }
    }
    fn send_activate(&self, cmd: ActivateCommand) {
        let Some(wake) = &self.activate_wake_event else {
            return;
        };
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.activate_inbox.push_back(cmd);
        }
        // SAFETY: activate_wake_event is a valid live auto-reset event handle.
        unsafe {
            let _ = SetEvent(HANDLE(wake.as_raw_handle()));
        }
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        // Stop the activator first so no temporary promotion writes can race
        // with the observer's final `restore_all_promotions()` on exit.
        self.send_activate(ActivateCommand::Shutdown);
        if let Some(activator) = self.activator.take() {
            let _ = activator.join();
        }
        self.send(WorkerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct SendableEvent(OwnedHandle);
// SAFETY: Win32 kernel event handles are thread-safe kernel objects.
unsafe impl Send for SendableEvent {}
// SAFETY: Win32 kernel event handles synchronize atomically in the kernel.
unsafe impl Sync for SendableEvent {}

fn create_auto_event() -> Result<OwnedHandle> {
    // SAFETY: create unnamed auto-reset Win32 event handle.
    let raw = unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW")?;
    // SAFETY: CreateEventW transferred ownership of raw handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

fn duplicate_or_new_event(source: &OwnedHandle) -> Result<SendableEvent> {
    use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut dup = HANDLE::default();
    // SAFETY: duplicate our own event handle within the current process.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            HANDLE(source.as_raw_handle()),
            GetCurrentProcess(),
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .context("DuplicateHandle(tray event)")?;
    // SAFETY: DuplicateHandle created a new owned event handle.
    Ok(SendableEvent(unsafe {
        OwnedHandle::from_raw_handle(dup.0)
    }))
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: balances CoInitializeEx on this worker thread.
        unsafe {
            CoUninitialize();
        }
    }
}

struct RegKey(HKEY);
impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: close owned registry key handle.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LiveTrayKey {
    Guid(u128),
    HwndUid(isize, u32),
}

#[derive(Clone, Copy)]
enum LiveTrayProbe {
    Guid(GUID),
    HwndUid(isize, u32),
}

#[derive(Clone)]
struct LiveIcon {
    info: TrayIconInfo,
    /// Pristine `IconSnapshot` PNG from `HKCU\Control Panel\NotifyIconSettings`
    /// kept as the alpha prior for live `PrintWindow(Shell_TrayWnd)` matting.
    snapshot_png: Option<Vec<u8>>,
    rect: RECT,
    /// Matching UIA `NotifyItemIcon` button tile on `Shell_TrayWnd` when promoted.
    tile_rect: Option<RECT>,
    is_promoted: Option<u32>,
    owner_pids: Vec<u32>,
    probe: LiveTrayProbe,
    initial_tip: Option<String>,
}

struct CachedVisualFrame {
    key: u64,
    icon_px: usize,
    rgba: Vec<u8>,
    png: Vec<u8>,
}

fn frame_key_for_png(png: &[u8]) -> u64 {
    let digest = Sha256::digest(png);
    let raw = u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    raw | 1
}

/// Touches `key` in a bounded MRU queue (`back` = newest). Returns `true` if
/// `key` was already present in the cache.
fn lru_touch_key(cache: &mut VecDeque<u64>, key: u64, cap: usize) -> bool {
    if let Some(pos) = cache.iter().position(|&k| k == key) {
        cache.remove(pos);
        cache.push_back(key);
        return true;
    }
    if cache.len() >= cap {
        cache.pop_front();
    }
    cache.push_back(key);
    false
}

struct WorkerState {
    session_id: u32,
    allowed: bool,
    connected: BTreeSet<u64>,
    watched_by_conn: HashMap<u64, BTreeSet<String>>,
    promotions: Arc<Mutex<PromotionState>>,
    friendly_name_cache: HashMap<String, Option<String>>,
    /// Last verified `(hwnd, uid)` per non-GUID `icon_id` so full rescans probe
    /// the live HWND first instead of fanning out across every `HWND_MESSAGE`.
    known_hwnds: HashMap<String, (isize, u32)>,
    /// Bounded per-icon cache of recently matted live frames so cycling
    /// animations and taskbar acrylic micro-drift avoid re-encoding PNGs.
    live_icon_frames: HashMap<String, VecDeque<CachedVisualFrame>>,
    /// Frame keys already transmitted to currently connected clients (per icon,
    /// LRU-bounded to `TRAY_FRAME_CACHE_PER_ICON`) so repeating frames omit PNG
    /// bytes on the wire.
    sent_frame_keys: HashMap<String, VecDeque<u64>>,
    /// Event-driven WGC taskbar watcher (Windows 11+, alive only while watched
    /// tray icons are active).
    wgc_watcher: Option<TaskbarWatcher>,
    /// Set once a WGC worker wedges inside WinRT/DWM ALPC so the observer stays
    /// on the borderless `PrintWindow` fallback instead of spawning more stuck
    /// threads.
    wgc_wedged: bool,
    /// Live icons discovered by the most recent scan, reused by periodic
    /// liveness/tooltip polls to avoid full registry + window enumeration.
    known_live: Vec<LiveIcon>,
    last_published: Option<Vec<TrayIconInfo>>,
    uia: Option<IUIAutomation>,
}

impl Drop for WorkerState {
    fn drop(&mut self) {
        self.restore_all_promotions();
    }
}

impl WorkerState {
    fn active_watch_union(&self) -> BTreeSet<String> {
        if !self.allowed {
            return BTreeSet::new();
        }
        let mut set = BTreeSet::new();
        for ids in self.watched_by_conn.values() {
            for id in ids {
                set.insert(id.clone());
            }
        }
        set
    }

    fn reconcile_promotions(&mut self) {
        let desired = self.active_watch_union();
        let mut promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<String> = promos
            .original_promoted
            .keys()
            .filter(|id| !desired.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some(orig) = promos.original_promoted.remove(&id) {
                let _ = write_is_promoted(&id, orig);
            }
        }
        for id in desired {
            if promos.original_promoted.contains_key(&id) {
                promos.deferred_unpromote.remove(&id);
                continue;
            }
            if let Some((orig, _)) = promos.deferred_unpromote.remove(&id) {
                promos.original_promoted.insert(id, orig);
                continue;
            }
            if let Ok(current) = read_is_promoted(&id)
                && current != Some(1)
                && write_is_promoted(&id, Some(1)).is_ok()
            {
                promos.original_promoted.insert(id, current);
            }
        }
    }

    fn flush_deferred_unpromotions(&mut self, now: Instant) {
        let watched = self.active_watch_union();
        let mut promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
        let due: Vec<String> = promos
            .deferred_unpromote
            .iter()
            .filter(|(_, (_, deadline))| now >= *deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if let Some((orig, _)) = promos.deferred_unpromote.remove(&id)
                && !watched.contains(&id)
                && !promos.original_promoted.contains_key(&id)
            {
                let _ = write_is_promoted(&id, orig);
            }
        }
    }

    fn next_deferred_unpromote(&self) -> Option<Instant> {
        let promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
        promos
            .deferred_unpromote
            .values()
            .map(|(_, deadline)| *deadline)
            .min()
    }

    fn sync_wgc_watcher(&mut self, observer_wake: &Arc<OwnedHandle>) {
        if self
            .wgc_watcher
            .as_ref()
            .is_some_and(|w| w.is_wedged(Instant::now(), WGC_WATCHER_UNRESPONSIVE_TIMEOUT))
        {
            eprintln!(
                "[anyremote-tray] WGC taskbar watcher unresponsive; detaching and falling back to PrintWindow polling"
            );
            self.wgc_watcher = None;
            self.wgc_wedged = true;
            return;
        }
        if self.wgc_wedged {
            self.wgc_watcher = None;
            return;
        }
        let watched = self.active_watch_union();
        let want = !self.connected.is_empty()
            && !watched.is_empty()
            && tray_wgc::supports_borderless_wgc();
        if !want {
            // Keep the idle worker thread alive with an empty watch list rather
            // than tearing down and respawning threads on every reconnect;
            // clearing `watched_rects` still releases the active WGC capture.
            if let Some(watcher) = self.wgc_watcher.as_ref() {
                watcher.set_watched_rects(Vec::new());
            }
            return;
        }
        if self.wgc_watcher.is_none() {
            self.wgc_watcher = TaskbarWatcher::start(Arc::clone(observer_wake)).ok();
        }
        if let Some(watcher) = self.wgc_watcher.as_ref() {
            let chevron = explorer_chevron_rect();
            let rects: Vec<RECT> = self
                .known_live
                .iter()
                .filter(|icon| {
                    watched.contains(&icon.info.icon_id)
                        && icon.is_promoted == Some(1)
                        && is_distinct_tray_rect(icon.rect, chevron)
                })
                .map(|icon| icon.tile_rect.unwrap_or(icon.rect))
                .collect();
            watcher.set_watched_rects(rects);
        }
    }

    fn has_dirty_wgc_strip(&self) -> bool {
        self.wgc_watcher
            .as_ref()
            .is_some_and(TaskbarWatcher::has_dirty)
    }

    fn take_dirty_wgc_strip(&self) -> Option<TaskbarFrameStrip> {
        self.wgc_watcher
            .as_ref()
            .and_then(TaskbarWatcher::take_dirty)
    }

    /// Applies an event-driven WGC taskbar frame strip directly to `known_live`
    /// without full registry/window enumeration or `PrintWindow`.
    fn apply_wgc_strip(&mut self, strip: &TaskbarFrameStrip) -> (Vec<LiveIcon>, bool) {
        if self.known_live.is_empty() {
            return (Vec::new(), false);
        }
        let watched = self.active_watch_union();
        let mut geometry_changed = false;
        let mut next = Vec::with_capacity(self.known_live.len());
        for mut icon in self.known_live.iter().cloned() {
            if watched.contains(&icon.info.icon_id) && icon.is_promoted == Some(1) {
                let Some(rect) = probe_live_icon_rect(icon.probe) else {
                    self.known_hwnds.remove(&icon.info.icon_id);
                    geometry_changed = true;
                    continue;
                };
                if rect != icon.rect {
                    let dx = rect.left - icon.rect.left;
                    let dy = rect.top - icon.rect.top;
                    icon.rect = rect;
                    if let Some(tile) = icon.tile_rect.as_mut() {
                        tile.left += dx;
                        tile.right += dx;
                        tile.top += dy;
                        tile.bottom += dy;
                    }
                    geometry_changed = true;
                }
            }
            next.push(icon);
        }
        self.apply_live_taskbar_strip(&mut next, strip, true);
        self.known_live = next.clone();
        (next, geometry_changed)
    }

    fn restore_all_promotions(&mut self) {
        let mut promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
        for (id, orig) in std::mem::take(&mut promos.original_promoted) {
            let _ = write_is_promoted(&id, orig);
        }
        for (id, (orig, _)) in std::mem::take(&mut promos.deferred_unpromote) {
            let _ = write_is_promoted(&id, orig);
        }
    }

    fn scan(&mut self, include_uia_tooltips: bool) -> Vec<LiveIcon> {
        let mut live = scan_live_icons(
            self.session_id,
            include_uia_tooltips.then_some(self.uia.as_ref()).flatten(),
            &mut self.friendly_name_cache,
            &mut self.known_hwnds,
        );
        if include_uia_tooltips {
            self.apply_live_taskbar_icons(&mut live);
        }
        self.known_live = live.clone();
        live
    }

    fn refresh_live_icons(&mut self, include_uia_tooltips: bool) -> Vec<LiveIcon> {
        if self.known_live.is_empty() {
            return Vec::new();
        }
        let chevron = explorer_chevron_rect();
        let need_uia = include_uia_tooltips
            && self
                .known_live
                .iter()
                .any(|icon| icon.is_promoted == Some(1));
        let uia_tooltips = need_uia
            .then_some(self.uia.as_ref())
            .flatten()
            .map(read_promoted_tray_tooltips)
            .unwrap_or_default();

        let mut next = Vec::with_capacity(self.known_live.len());
        for mut icon in self.known_live.iter().cloned() {
            let live_rect = probe_live_icon_rect(icon.probe);
            let Some(rect) = live_rect else {
                self.known_hwnds.remove(&icon.info.icon_id);
                continue;
            };
            icon.rect = rect;
            if need_uia && icon.is_promoted == Some(1) && is_distinct_tray_rect(rect, chevron) {
                let cx = (rect.left + rect.right) / 2;
                let cy = (rect.top + rect.bottom) / 2;
                let matched = uia_tooltips
                    .iter()
                    .find(|(r, _)| cx >= r.left && cx < r.right && cy >= r.top && cy < r.bottom);
                icon.tile_rect = matched.map(|(r, _)| *r);
                let uia_tip = matched
                    .and_then(|(_, raw)| clean_uia_tooltip(raw, icon.initial_tip.as_deref()));
                icon.info.title = uia_tip
                    .or_else(|| icon.initial_tip.clone())
                    .or_else(|| icon.info.app_name.clone())
                    .unwrap_or_else(|| format!("托盘图标 {}", icon.info.icon_id));
            } else {
                icon.tile_rect = None;
            }
            next.push(icon);
        }
        next.sort_by(|a, b| {
            b.is_promoted
                .unwrap_or(0)
                .cmp(&a.is_promoted.unwrap_or(0))
                .then_with(|| a.info.title.cmp(&b.info.title))
                .then_with(|| a.info.icon_id.cmp(&b.info.icon_id))
        });
        if include_uia_tooltips {
            self.apply_live_taskbar_icons(&mut next);
        } else {
            for icon in &mut next {
                icon.info.icon_blank = false;
            }
        }
        self.known_live = next.clone();
        next
    }

    fn apply_live_taskbar_icons(&mut self, icons: &mut [LiveIcon]) {
        if let Some(watcher) = self.wgc_watcher.as_ref() {
            if let Some(strip) = watcher.peek_latest() {
                self.apply_live_taskbar_strip(icons, &strip, true);
            } else {
                // Watcher just started and has not received WGC frame #1 yet;
                // retain cached artwork until the first event-driven frame arrives.
                self.retain_live_caches(icons);
            }
            return;
        }
        let chevron = explorer_chevron_rect();
        if !icons
            .iter()
            .any(|i| i.is_promoted == Some(1) && is_distinct_tray_rect(i.rect, chevron))
        {
            self.retain_live_caches(icons);
            for icon in icons.iter_mut() {
                icon.info.icon_blank = false;
            }
            return;
        }
        let Some(capture) = TaskbarCapture::capture() else {
            self.retain_live_caches(icons);
            return;
        };
        let strip = TaskbarFrameStrip {
            rect: capture.rect,
            dpi: capture.dpi,
            width: capture.width,
            height: capture.height,
            bgra: capture.bgra,
        };
        // Non-WGC PrintWindow fallback (e.g. Win10) does not observe real-time
        // blink edges, so never publish blank frames that could linger between polls.
        self.apply_live_taskbar_strip(icons, &strip, false);
    }

    fn retain_live_caches(&mut self, icons: &[LiveIcon]) {
        let live_ids: BTreeSet<&str> = icons.iter().map(|i| i.info.icon_id.as_str()).collect();
        self.live_icon_frames
            .retain(|id, _| live_ids.contains(id.as_str()));
        self.sent_frame_keys
            .retain(|id, _| live_ids.contains(id.as_str()));
    }

    fn apply_live_taskbar_strip(
        &mut self,
        icons: &mut [LiveIcon],
        strip: &TaskbarFrameStrip,
        allow_blank_frame: bool,
    ) {
        self.retain_live_caches(icons);
        let chevron = explorer_chevron_rect();
        let icon_px = ((16 * strip.dpi) / 96).clamp(16, 64) as usize;

        for icon in icons.iter_mut() {
            if icon.is_promoted != Some(1) || !is_distinct_tray_rect(icon.rect, chevron) {
                icon.info.icon_blank = false;
                continue;
            }
            let tile = icon.tile_rect.unwrap_or(icon.rect);
            let tx = tile.left - strip.rect.left;
            let ty = tile.top - strip.rect.top;
            let tw = tile.right - tile.left;
            let th = tile.bottom - tile.top;
            if tx < 0
                || ty < 0
                || tw <= 0
                || th <= 0
                || (tx + tw) as u32 > strip.width
                || (ty + th) as u32 > strip.height
            {
                if let Some(latest) = self
                    .live_icon_frames
                    .get(&icon.info.icon_id)
                    .and_then(VecDeque::back)
                {
                    icon.info.icon_png = Some(latest.png.clone());
                    icon.info.icon_frame_key = Some(latest.key);
                }
                continue;
            }
            let snapshot = icon.snapshot_png.as_deref().and_then(decode_rgba_png);
            let sample = extract_live_icon_rgba(
                &strip.bgra,
                strip.width as usize,
                strip.height as usize,
                [tx as usize, ty as usize, tw as usize, th as usize],
                icon_px,
                snapshot.as_ref().map(|(w, h, px)| (*w, *h, px.as_slice())),
            );
            match sample {
                LiveIconSample::Skip => {
                    // Hover pill or transient taskbar animation: keep current artwork.
                }
                LiveIconSample::Blank => {
                    // Preserve non-blank visible artwork for UI lists; mirror
                    // blank state natively only on the event-driven WGC path.
                    if icon.info.icon_png.is_none() {
                        icon.info.icon_png = icon.snapshot_png.clone();
                        icon.info.icon_frame_key =
                            icon.snapshot_png.as_deref().map(frame_key_for_png);
                    }
                    icon.info.icon_blank = allow_blank_frame;
                }
                LiveIconSample::Unchanged => {
                    icon.info.icon_blank = false;
                    icon.info.icon_png = icon.snapshot_png.clone();
                    icon.info.icon_frame_key = icon.snapshot_png.as_deref().map(frame_key_for_png);
                }
                LiveIconSample::Updated(rgba) => {
                    icon.info.icon_blank = false;
                    let cache = self
                        .live_icon_frames
                        .entry(icon.info.icon_id.clone())
                        .or_default();
                    if let Some(pos) = cache.iter().position(|entry| {
                        entry.icon_px == icon_px && rgba_materially_same(&entry.rgba, &rgba)
                    }) {
                        let entry = cache.remove(pos).expect("matched cache index");
                        icon.info.icon_png = Some(entry.png.clone());
                        icon.info.icon_frame_key = Some(entry.key);
                        cache.push_back(entry);
                    } else if let Some(png_bytes) = encode_rgba_png(icon_px as u32, &rgba) {
                        let key = frame_key_for_png(&png_bytes);
                        if cache.len() >= TRAY_FRAME_CACHE_PER_ICON {
                            cache.pop_front();
                        }
                        cache.push_back(CachedVisualFrame {
                            key,
                            icon_px,
                            rgba,
                            png: png_bytes.clone(),
                        });
                        icon.info.icon_png = Some(png_bytes);
                        icon.info.icon_frame_key = Some(key);
                    }
                }
            }
        }
    }
}

struct ActivatorState {
    session_id: u32,
    shared: Arc<Mutex<Shared>>,
    promotions: Arc<Mutex<PromotionState>>,
    observer_wake: Arc<OwnedHandle>,
    friendly_name_cache: HashMap<String, Option<String>>,
    known_hwnds: HashMap<String, (isize, u32)>,
    uia: Option<IUIAutomation>,
    com_ok: bool,
}

impl ActivatorState {
    fn ensure_uia(&mut self) -> Option<&IUIAutomation> {
        if self.uia.is_none() && self.com_ok {
            // SAFETY: standard COM instantiation of Windows UIAutomation client
            // on the activator thread's initialized STA apartment.
            self.uia = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
        }
        self.uia.as_ref()
    }

    fn hover_leave(&self, icon_id: &str, avoid_rects: &[[i32; 4]]) -> Result<TrayActivation> {
        let started = Instant::now();
        let (allowed, cached_live) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (guard.allowed, guard.known_live_by_id.get(icon_id).cloned())
        };
        ensure!(
            allowed,
            "remote session does not currently allow tray interaction"
        );
        let owner_pids = cached_live
            .as_ref()
            .map(|c| c.owner_pids.as_slice())
            .unwrap_or(&[]);
        leave_tray_rect(avoid_rects, owner_pids);
        Ok(TrayActivation {
            icon_id: icon_id.to_owned(),
            action: TrayIconAction::HoverLeave,
            click_anchor: None,
            owner_pids: cached_live.map(|c| c.owner_pids).unwrap_or_default(),
            pre_existing_hwnds: Vec::new(),
            click_ms: started.elapsed().as_millis() as u64,
            dismiss_wait_ms: 0,
            fast_path: true,
        })
    }

    fn activate_icon(
        &mut self,
        icon_id: &str,
        action: TrayIconAction,
        dismissing_hwnds: &[isize],
        click_signal: Option<&Arc<TrayClickSignal>>,
    ) -> Result<TrayActivation> {
        if action == TrayIconAction::HoverLeave {
            return self.hover_leave(icon_id, &[]);
        }
        let started = Instant::now();
        let (allowed, cached_live) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (guard.allowed, guard.known_live_by_id.get(icon_id).cloned())
        };
        ensure!(
            allowed,
            "remote session does not currently allow tray interaction"
        );

        let temp_promoted = {
            let mut promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
            if promos.original_promoted.contains_key(icon_id) {
                None
            } else if let Some((orig, _)) = promos.deferred_unpromote.remove(icon_id) {
                Some(orig)
            } else if cached_live
                .as_ref()
                .is_some_and(|i| i.is_promoted == Some(1))
            {
                None
            } else {
                let cur = read_is_promoted(icon_id)?;
                if cur != Some(1) {
                    write_is_promoted(icon_id, Some(1))?;
                    Some(cur)
                } else {
                    None
                }
            }
        };

        let result = (|| -> Result<TrayActivation> {
            let chevron = explorer_chevron_rect();
            let mut fast_path = false;
            let (click_rect, owner_pids) = if temp_promoted.is_none()
                && let Some(cached) = &cached_live
                && let Some(rect) = probe_live_icon_rect(cached.probe)
                && is_distinct_tray_rect(rect, chevron)
            {
                fast_path = true;
                (
                    resolve_click_rect(rect, cached.tile_rect),
                    cached.owner_pids.clone(),
                )
            } else {
                // Wait up to 400ms if we just promoted the icon onto Shell_TrayWnd,
                // ensuring Shell_NotifyIconGetRect no longer points at the overflow
                // chevron before injecting mouse input.
                let deadline = Instant::now()
                    + Duration::from_millis(if temp_promoted.is_some() { 400 } else { 120 });
                let live = loop {
                    let icons = scan_live_icons(
                        self.session_id,
                        None,
                        &mut self.friendly_name_cache,
                        &mut self.known_hwnds,
                    );
                    if let Some(found) = icons.into_iter().find(|i| i.info.icon_id == icon_id) {
                        if is_distinct_tray_rect(found.rect, chevron) || Instant::now() >= deadline
                        {
                            break found;
                        }
                    } else if Instant::now() >= deadline {
                        bail!("remote tray icon is no longer active");
                    }
                    thread::sleep(Duration::from_millis(35));
                };
                ensure!(
                    is_distinct_tray_rect(live.rect, chevron),
                    "remote tray icon is still collapsed in the overflow chevron"
                );
                let cached_tile = cached_live.as_ref().and_then(|c| c.tile_rect);
                (resolve_click_rect(live.rect, cached_tile), live.owner_pids)
            };

            let click_anchor = Some([
                (click_rect.left + click_rect.right) / 2,
                (click_rect.top + click_rect.bottom) / 2,
            ]);

            // Wait briefly for any previously dismissed transient popup menu to
            // finish hiding so Windows' modal menu loop cannot swallow this click.
            let dismiss_wait_ms =
                wait_for_dismissed_popups(dismissing_hwnds, Duration::from_millis(120));

            let pre_existing_hwnds =
                if matches!(action, TrayIconAction::ContextClick | TrayIconAction::Hover) {
                    snapshot_visible_top_level_hwnds()
                } else {
                    Vec::new()
                };
            if let Some(signal) = click_signal {
                signal.mark_started(click_anchor);
            }

            match action {
                TrayIconAction::PrimaryClick => {
                    if let Some(uia) = self.ensure_uia()
                        && invoke_tray_button_via_uia(uia, click_rect)
                    {
                        return Ok(TrayActivation {
                            icon_id: icon_id.to_owned(),
                            action,
                            click_anchor,
                            owner_pids,
                            pre_existing_hwnds,
                            click_ms: started.elapsed().as_millis() as u64,
                            dismiss_wait_ms,
                            fast_path,
                        });
                    }
                    click_tray_rect(click_rect, TrayIconAction::PrimaryClick)?;
                }
                TrayIconAction::DoubleClick => {
                    click_tray_rect(click_rect, TrayIconAction::DoubleClick)?;
                }
                TrayIconAction::ContextClick => {
                    click_tray_rect(click_rect, TrayIconAction::ContextClick)?;
                }
                TrayIconAction::Hover => {
                    hover_tray_rect(click_rect)?;
                }
                TrayIconAction::HoverLeave => unreachable!("handled above"),
            }
            Ok(TrayActivation {
                icon_id: icon_id.to_owned(),
                action,
                click_anchor,
                owner_pids,
                pre_existing_hwnds,
                click_ms: started.elapsed().as_millis() as u64,
                dismiss_wait_ms,
                fast_path,
            })
        })();

        if let Some(orig) = temp_promoted {
            if matches!(action, TrayIconAction::ContextClick | TrayIconAction::Hover)
                && result.is_ok()
            {
                {
                    let mut promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
                    promos.deferred_unpromote.insert(
                        icon_id.to_owned(),
                        (orig, Instant::now() + Duration::from_millis(1_200)),
                    );
                }
                // SAFETY: wake observer so its timeout covers the new deferred unpromotion.
                unsafe {
                    let _ = SetEvent(HANDLE(self.observer_wake.as_raw_handle()));
                }
            } else {
                let _promos = self.promotions.lock().unwrap_or_else(|e| e.into_inner());
                let _ = write_is_promoted(icon_id, orig);
            }
        }
        result
    }
}

fn run_activator(
    shared: Arc<Mutex<Shared>>,
    promotions: Arc<Mutex<PromotionState>>,
    wake_event: Arc<OwnedHandle>,
    observer_wake: Arc<OwnedHandle>,
    reply_event: SendableEvent,
) {
    let _dpi = crate::native::PhysicalPixels::new().ok();
    // SAFETY: initialize apartment-threaded COM on dedicated tray activator thread.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let _com = com_ok.then_some(ComGuard);

    let mut session_id = 0u32;
    // SAFETY: read-only session query for current host process.
    let _ = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };

    let mut state = ActivatorState {
        session_id,
        shared: Arc::clone(&shared),
        promotions,
        observer_wake,
        friendly_name_cache: HashMap::new(),
        known_hwnds: HashMap::new(),
        uia: None,
        com_ok,
    };

    loop {
        let commands: Vec<ActivateCommand> = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.activate_inbox.drain(..).collect()
        };

        for cmd in commands {
            match cmd {
                ActivateCommand::Shutdown => return,
                ActivateCommand::Activate {
                    connection,
                    request_id,
                    icon_id,
                    action,
                    dismissing_hwnds,
                    click_signal,
                } => {
                    let res = state.activate_icon(
                        &icon_id,
                        action,
                        &dismissing_hwnds,
                        click_signal.as_ref(),
                    );
                    {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard.outbox.push_back(TrayOutcome::Activated {
                            connection,
                            request_id,
                            result: res,
                        });
                    }
                    // SAFETY: signal live host runtime event handle immediately.
                    unsafe {
                        let _ = SetEvent(HANDLE(reply_event.0.as_raw_handle()));
                    }
                }
                ActivateCommand::HoverLeave {
                    connection,
                    request_id,
                    icon_id,
                    avoid_rects,
                } => {
                    let res = state.hover_leave(&icon_id, &avoid_rects);
                    {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard.outbox.push_back(TrayOutcome::Activated {
                            connection,
                            request_id,
                            result: res,
                        });
                    }
                    // SAFETY: signal live host runtime event handle immediately.
                    unsafe {
                        let _ = SetEvent(HANDLE(reply_event.0.as_raw_handle()));
                    }
                }
                ActivateCommand::ActivateInternal { icon_id, action } => {
                    let _ = state.activate_icon(&icon_id, action, &[], None);
                }
            }
        }

        {
            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.activate_inbox.is_empty() {
                continue;
            }
        }

        let handles = [HANDLE(wake_event.as_raw_handle())];
        // SAFETY: wait on live activator wake event handle.
        let _ = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
    }
}

fn run_worker(
    shared: Arc<Mutex<Shared>>,
    promotions: Arc<Mutex<PromotionState>>,
    wake_event: Arc<OwnedHandle>,
    reply_event: SendableEvent,
    initial_allowed: bool,
) {
    // Keep this worker in Per-Monitor-V2 physical pixels so GetSystemMetrics,
    // GetWindowRect(Shell_TrayWnd), UIA rects, and SendInput normalization
    // match Shell_NotifyIconGetRect on high-DPI and mixed-DPI desktops.
    let _dpi = crate::native::PhysicalPixels::new().ok();

    // SAFETY: initialize apartment-threaded COM on dedicated tray worker thread.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let _com = com_ok.then_some(ComGuard);

    let uia: Option<IUIAutomation> = if com_ok {
        // SAFETY: standard COM instantiation of Windows UIAutomation client.
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()
    } else {
        None
    };

    let mut session_id = 0u32;
    // SAFETY: read-only session query for current host process.
    let _ = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };

    let mut state = WorkerState {
        session_id,
        allowed: initial_allowed,
        connected: BTreeSet::new(),
        watched_by_conn: HashMap::new(),
        promotions,
        friendly_name_cache: HashMap::new(),
        known_hwnds: HashMap::new(),
        live_icon_frames: HashMap::new(),
        sent_frame_keys: HashMap::new(),
        wgc_watcher: None,
        wgc_wedged: false,
        known_live: Vec::new(),
        last_published: None,
        uia,
    };

    let reg_event = create_auto_event().ok();
    let mut reg_key =
        open_notify_settings_key(KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE).ok();
    if let (Some(k), Some(ev)) = (&reg_key, &reg_event) {
        arm_reg_notify(k.0, HANDLE(ev.as_raw_handle()));
    }

    let push_outcomes =
        |items: Vec<TrayOutcome>, latest_icons: Option<&[TrayIconInfo]>, live: &[LiveIcon]| {
            {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(icons) = latest_icons {
                    guard.last_icons = icons.to_vec();
                    guard.live_pids = icons
                        .iter()
                        .filter_map(|i| i.process_id.map(|pid| (i.icon_id.clone(), pid)))
                        .collect();
                }
                if !live.is_empty() {
                    guard.live_owner_pids = live
                        .iter()
                        .map(|i| (i.info.icon_id.clone(), i.owner_pids.clone()))
                        .collect();
                    guard.known_live_by_id = live
                        .iter()
                        .map(|i| (i.info.icon_id.clone(), i.clone()))
                        .collect();
                }
            }
            if items.is_empty() {
                return;
            }
            {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.outbox.extend(items);
            }
            // SAFETY: signal live host runtime event handle.
            unsafe {
                let _ = SetEvent(HANDLE(reply_event.0.as_raw_handle()));
            }
        };

    let mut last_scan_at: Option<Instant> = None;
    let mut last_full_scan_at: Option<Instant> = None;
    let mut pending_activity_at: Option<Instant> = None;

    loop {
        let commands: Vec<WorkerCommand> = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.inbox.drain(..).collect()
        };

        let mut need_scan = false;
        let mut outcomes = Vec::new();
        for cmd in commands {
            match cmd {
                WorkerCommand::Shutdown => return,
                WorkerCommand::SetAllowed(allowed) => {
                    state.allowed = allowed;
                    state.reconcile_promotions();
                    if allowed {
                        need_scan = true;
                    }
                }
                WorkerCommand::Connect(conn) => {
                    state.connected.insert(conn);
                    state.sent_frame_keys.clear();
                    need_scan = true;
                }
                WorkerCommand::Disconnect(conn) => {
                    state.connected.remove(&conn);
                    if state.watched_by_conn.remove(&conn).is_some() {
                        state.reconcile_promotions();
                    }
                    if state.connected.is_empty() {
                        pending_activity_at = None;
                        state.sent_frame_keys.clear();
                    }
                }
                WorkerCommand::NotifyActivity => {
                    if !state.connected.is_empty() && state.allowed {
                        let now = Instant::now();
                        let due = last_scan_at.map_or(now + ACTIVITY_DEBOUNCE, |last| {
                            (last + ACTIVITY_COALESCE).max(now + ACTIVITY_DEBOUNCE)
                        });
                        pending_activity_at.get_or_insert(due);
                    }
                }
                WorkerCommand::List {
                    connection,
                    request_id,
                } => {
                    let icons: Vec<TrayIconInfo> =
                        state.scan(true).into_iter().map(|i| i.info).collect();
                    let now = Instant::now();
                    last_scan_at = Some(now);
                    last_full_scan_at = Some(now);
                    pending_activity_at = None;
                    record_listed_frame_keys(&mut state.sent_frame_keys, &icons);
                    state.last_published = Some(icons.clone());
                    outcomes.push(TrayOutcome::Listed {
                        connection,
                        request_id,
                        icons,
                    });
                }
                WorkerCommand::SetWatch {
                    connection,
                    request_id,
                    icon_ids,
                } => {
                    let set: BTreeSet<String> = icon_ids.into_iter().collect();
                    if set.is_empty() {
                        state.watched_by_conn.remove(&connection);
                    } else {
                        state.watched_by_conn.insert(connection, set);
                    }
                    state.reconcile_promotions();
                    let icons: Vec<TrayIconInfo> =
                        state.scan(true).into_iter().map(|i| i.info).collect();
                    let now = Instant::now();
                    last_scan_at = Some(now);
                    last_full_scan_at = Some(now);
                    pending_activity_at = None;
                    let delta = diff_tray_icons_for_broadcast(
                        state.last_published.as_deref(),
                        &icons,
                        &mut state.sent_frame_keys,
                    );
                    record_listed_frame_keys(&mut state.sent_frame_keys, &icons);
                    state.last_published = Some(icons.clone());
                    outcomes.push(TrayOutcome::Listed {
                        connection,
                        request_id,
                        icons,
                    });
                    if let Some(delta_icons) = delta {
                        outcomes.push(TrayOutcome::Changed { icons: delta_icons });
                    }
                }
            }
        }

        state.flush_deferred_unpromotions(Instant::now());

        if !need_scan && pending_activity_at.is_some_and(|due| Instant::now() >= due) {
            need_scan = true;
        }

        let has_watched = !state.active_watch_union().is_empty();
        if need_scan && !state.connected.is_empty() {
            let icons: Vec<TrayIconInfo> = state
                .scan(has_watched)
                .into_iter()
                .map(|i| i.info)
                .collect();
            let now = Instant::now();
            last_scan_at = Some(now);
            last_full_scan_at = Some(now);
            pending_activity_at = None;
            if let Some(delta_icons) = diff_tray_icons_for_broadcast(
                state.last_published.as_deref(),
                &icons,
                &mut state.sent_frame_keys,
            ) {
                state.last_published = Some(icons);
                outcomes.push(TrayOutcome::Changed { icons: delta_icons });
            }
        } else if !state.connected.is_empty()
            && let Some(strip) = state.take_dirty_wgc_strip()
        {
            let (live, geometry_changed) = state.apply_wgc_strip(&strip);
            let icons: Vec<TrayIconInfo> = live.into_iter().map(|i| i.info).collect();
            if geometry_changed {
                state.sync_wgc_watcher(&wake_event);
            }
            if let Some(delta_icons) = diff_tray_icons_for_broadcast(
                state.last_published.as_deref(),
                &icons,
                &mut state.sent_frame_keys,
            ) {
                state.last_published = Some(icons);
                outcomes.push(TrayOutcome::Changed { icons: delta_icons });
            }
        }
        state.sync_wgc_watcher(&wake_event);
        push_outcomes(outcomes, state.last_published.as_deref(), &state.known_live);

        {
            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.inbox.is_empty() || state.has_dirty_wgc_strip() {
                continue;
            }
        }

        let now = Instant::now();
        let next_deferred = state.next_deferred_unpromote();
        let timeout = if state.connected.is_empty() {
            next_deferred.map_or(INFINITE, |due| {
                due.saturating_duration_since(now)
                    .as_millis()
                    .min(u128::from(u32::MAX - 1))
                    .max(1) as u32
            })
        } else {
            let poll_ms = if has_watched && state.wgc_watcher.is_none() {
                WATCHED_FALLBACK_POLL_INTERVAL_MS
            } else {
                IDLE_CONNECTED_POLL_INTERVAL_MS
            };
            let earliest = [pending_activity_at, next_deferred]
                .into_iter()
                .flatten()
                .min();
            if let Some(due) = earliest {
                let rem_ms = due
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(u128::from(poll_ms)) as u32;
                rem_ms.max(1)
            } else {
                poll_ms
            }
        };
        let mut handles = vec![HANDLE(wake_event.as_raw_handle())];
        if let Some(ev) = &reg_event {
            handles.push(HANDLE(ev.as_raw_handle()));
        }
        // SAFETY: wait on live worker wake event and optional registry notification event.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            if reg_key.is_none() {
                reg_key =
                    open_notify_settings_key(KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE)
                        .ok();
            }
            if let (Some(k), Some(ev)) = (&reg_key, &reg_event) {
                arm_reg_notify(k.0, HANDLE(ev.as_raw_handle()));
            }
            if !state.connected.is_empty() {
                let has_watched = !state.active_watch_union().is_empty();
                let icons: Vec<TrayIconInfo> = state
                    .scan(has_watched)
                    .into_iter()
                    .map(|i| i.info)
                    .collect();
                let now = Instant::now();
                last_scan_at = Some(now);
                last_full_scan_at = Some(now);
                pending_activity_at = None;
                state.sync_wgc_watcher(&wake_event);
                if let Some(delta_icons) = diff_tray_icons_for_broadcast(
                    state.last_published.as_deref(),
                    &icons,
                    &mut state.sent_frame_keys,
                ) {
                    state.last_published = Some(icons);
                    push_outcomes(
                        vec![TrayOutcome::Changed { icons: delta_icons }],
                        state.last_published.as_deref(),
                        &state.known_live,
                    );
                }
            }
        } else if wait.0 != WAIT_OBJECT_0.0 && !state.connected.is_empty() {
            // Coalesced activity scan or periodic active-connection liveness check.
            let now = Instant::now();
            let has_watched = !state.active_watch_union().is_empty();
            let full = should_run_full_periodic_scan(now, last_full_scan_at, pending_activity_at);
            let icons: Vec<TrayIconInfo> = if full {
                last_full_scan_at = Some(now);
                pending_activity_at = None;
                state.scan(has_watched)
            } else {
                state.refresh_live_icons(has_watched)
            }
            .into_iter()
            .map(|i| i.info)
            .collect();
            last_scan_at = Some(now);
            state.sync_wgc_watcher(&wake_event);
            if let Some(delta_icons) = diff_tray_icons_for_broadcast(
                state.last_published.as_deref(),
                &icons,
                &mut state.sent_frame_keys,
            ) {
                state.last_published = Some(icons);
                push_outcomes(
                    vec![TrayOutcome::Changed { icons: delta_icons }],
                    state.last_published.as_deref(),
                    &state.known_live,
                );
            }
        }
    }
}

fn select_root_process_id(owner_pids: &[u32]) -> Option<u32> {
    if owner_pids.is_empty() {
        return None;
    }
    if owner_pids.len() == 1 {
        return Some(owner_pids[0]);
    }
    // For multi-process Chromium/Electron apps (e.g. QQ Music, Discord, Spotify),
    // pick the earliest-created process among the owning executable's PIDs so
    // WASAPI `Source::ProcessTree(root_pid)` captures the entire process tree.
    let mut best = (u64::MAX, owner_pids[0]);
    for &pid in owner_pids {
        // SAFETY: read-only process creation timestamp query with immediate CloseHandle.
        let created = unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let ok =
                GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();
            let _ = CloseHandle(handle);
            if ok {
                (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
            } else {
                u64::MAX
            }
        };
        if created < best.0 {
            best = (created, pid);
        }
    }
    Some(best.1)
}

fn record_listed_frame_keys(
    sent_frame_keys: &mut HashMap<String, VecDeque<u64>>,
    icons: &[TrayIconInfo],
) {
    for icon in icons {
        if let Some(key) = icon.icon_frame_key
            && icon.icon_png.is_some()
        {
            lru_touch_key(
                sent_frame_keys.entry(icon.icon_id.clone()).or_default(),
                key,
                TRAY_FRAME_CACHE_PER_ICON,
            );
        }
    }
}

fn diff_tray_icons_for_broadcast(
    previous: Option<&[TrayIconInfo]>,
    current: &[TrayIconInfo],
    sent_frame_keys: &mut HashMap<String, VecDeque<u64>>,
) -> Option<Vec<TrayIconInfo>> {
    if previous == Some(current) {
        return None;
    }
    let Some(prev) = previous else {
        record_listed_frame_keys(sent_frame_keys, current);
        return Some(current.to_vec());
    };
    let prev_png: HashMap<&str, &[u8]> = prev
        .iter()
        .filter_map(|icon| {
            icon.icon_png
                .as_deref()
                .map(|bytes| (icon.icon_id.as_str(), bytes))
        })
        .collect();
    let delta = current
        .iter()
        .map(|icon| {
            let mut item = icon.clone();
            if icon.icon_blank {
                item.icon_png = None;
                item.icon_png_unchanged = true;
            } else if let Some(key) = icon.icon_frame_key {
                if icon.icon_png.is_some()
                    && lru_touch_key(
                        sent_frame_keys.entry(icon.icon_id.clone()).or_default(),
                        key,
                        TRAY_FRAME_CACHE_PER_ICON,
                    )
                {
                    item.icon_png = None;
                    item.icon_png_unchanged = true;
                }
            } else if let Some(cur_png) = icon.icon_png.as_deref()
                && prev_png.get(icon.icon_id.as_str()).copied() == Some(cur_png)
            {
                item.icon_png = None;
                item.icon_png_unchanged = true;
            }
            item
        })
        .collect();
    Some(delta)
}

fn open_notify_settings_key(
    sam: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<RegKey> {
    let subkey = wide(NOTIFY_ICON_SETTINGS_SUBKEY);
    let mut hkey = HKEY::default();
    // SAFETY: open HKCU\Control Panel\NotifyIconSettings with bounded access flags.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            sam,
            &mut hkey,
        )
    };
    ensure!(
        status == ERROR_SUCCESS,
        "RegOpenKeyExW failed: {:?}",
        status
    );
    Ok(RegKey(hkey))
}

fn arm_reg_notify(hkey: HKEY, event: HANDLE) {
    // SAFETY: arm asynchronous change notification on live HKCU key and owned event handle.
    unsafe {
        let _ = RegNotifyChangeKeyValue(
            hkey,
            true,
            REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
            Some(event),
            true,
        );
    }
}

fn read_is_promoted(icon_id: &str) -> Result<Option<u32>> {
    let path = format!("{NOTIFY_ICON_SETTINGS_SUBKEY}\\{icon_id}");
    let path_w = wide(&path);
    let mut hkey = HKEY::default();
    // SAFETY: open specific NotifyIconSettings subkey for read.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path_w.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    ensure!(status == ERROR_SUCCESS, "subkey {icon_id} unavailable");
    let _guard = RegKey(hkey);
    Ok(query_reg_dword(hkey, "IsPromoted"))
}

fn write_is_promoted(icon_id: &str, value: Option<u32>) -> Result<()> {
    let path = format!("{NOTIFY_ICON_SETTINGS_SUBKEY}\\{icon_id}");
    let path_w = wide(&path);
    let mut hkey = HKEY::default();
    // SAFETY: open specific NotifyIconSettings subkey for write.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path_w.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return Ok(());
    }
    let _guard = RegKey(hkey);
    let name_w = wide("IsPromoted");
    match value {
        Some(v) => {
            let bytes = v.to_le_bytes();
            // SAFETY: write 4-byte REG_DWORD IsPromoted value.
            let st = unsafe {
                RegSetValueExW(
                    hkey,
                    PCWSTR(name_w.as_ptr()),
                    Some(0),
                    REG_DWORD,
                    Some(&bytes),
                )
            };
            ensure!(st == ERROR_SUCCESS, "RegSetValueExW(IsPromoted) failed");
        }
        None => {
            // SAFETY: delete IsPromoted value if it did not exist originally.
            unsafe {
                let _ = RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr()));
            }
        }
    }
    Ok(())
}

fn should_run_full_periodic_scan(
    now: Instant,
    last_full_scan_at: Option<Instant>,
    pending_activity_at: Option<Instant>,
) -> bool {
    if pending_activity_at.is_some_and(|due| now >= due) {
        return true;
    }
    last_full_scan_at.is_none_or(|last| now.saturating_duration_since(last) >= FULL_RESCAN_INTERVAL)
}

fn scan_live_icons(
    session_id: u32,
    uia: Option<&IUIAutomation>,
    friendly_cache: &mut HashMap<String, Option<String>>,
    known_hwnds: &mut HashMap<String, (isize, u32)>,
) -> Vec<LiveIcon> {
    let Ok(root) = open_notify_settings_key(KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE) else {
        return Vec::new();
    };

    let session_windows = collect_session_windows_by_exe(session_id);
    let uia_tooltips = uia.map(read_promoted_tray_tooltips).unwrap_or_default();

    let mut subkeys = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name_buf = [0u16; 128];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: enumerate subkey names into bounded stack buffer.
        let st = unsafe {
            RegEnumKeyExW(
                root.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if st == ERROR_NO_MORE_ITEMS {
            break;
        }
        if st != ERROR_SUCCESS {
            break;
        }
        index += 1;
        let key_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if is_valid_icon_id(&key_name) {
            subkeys.push(key_name);
        }
        if subkeys.len() >= 256 {
            break;
        }
    }

    let chevron = explorer_chevron_rect();
    let mut pid_aumid_cache: HashMap<u32, Option<String>> = HashMap::new();
    let mut discovered: BTreeMap<LiveTrayKey, LiveIcon> = BTreeMap::new();
    let mut next_known_hwnds: HashMap<String, (isize, u32)> = HashMap::new();
    for key_name in subkeys {
        if discovered.len() >= MAX_TRAY_ICONS {
            break;
        }
        let sub_w = wide(&key_name);
        let mut sub_hkey = HKEY::default();
        // SAFETY: open child subkey of NotifyIconSettings for read-only inspection.
        if unsafe {
            RegOpenKeyExW(
                root.0,
                PCWSTR(sub_w.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut sub_hkey,
            )
        } != ERROR_SUCCESS
        {
            continue;
        }
        let _sub_guard = RegKey(sub_hkey);

        let raw_exe = query_reg_sz(sub_hkey, "ExecutablePath");
        let guid_str = query_reg_sz(sub_hkey, "IconGuid");
        if guid_str
            .as_deref()
            .is_some_and(|g| g.eq_ignore_ascii_case(EXPLORER_CHEVRON_GUID))
        {
            continue;
        }

        let resolved_exe = raw_exe.as_deref().map(resolve_known_folder_path);
        let uid = query_reg_dword(sub_hkey, "UID").unwrap_or(0);
        let is_promoted = query_reg_dword(sub_hkey, "IsPromoted");

        let live_match = if let Some(gs) = guid_str.as_deref()
            && let Some(guid) = parse_braced_guid(gs)
        {
            notify_icon_rect(HWND::default(), 0, guid).map(|rect| {
                (
                    LiveTrayKey::Guid(guid.to_u128()),
                    LiveTrayProbe::Guid(guid),
                    rect,
                )
            })
        } else if let Some(exe) = resolved_exe.as_deref() {
            let cached = known_hwnds
                .get(&key_name)
                .copied()
                .filter(|&(_, cached_uid)| cached_uid == uid);
            let cached_hit = cached.and_then(|(hw, _)| {
                let hwnd = HWND(hw as *mut _);
                // SAFETY: read-only validity check on previously matched tray callback HWND.
                if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                    notify_icon_rect(hwnd, uid, GUID::zeroed()).map(|rect| {
                        (
                            LiveTrayKey::HwndUid(hw, uid),
                            LiveTrayProbe::HwndUid(hw, uid),
                            rect,
                        )
                    })
                } else {
                    None
                }
            });
            cached_hit.or_else(|| {
                let lower = exe.to_ascii_lowercase();
                let skip_hw = cached.map(|(hw, _)| hw);
                session_windows.get(&lower).and_then(|hwnds| {
                    hwnds.iter().find_map(|&hw| {
                        let raw_hw = hw.0 as isize;
                        if skip_hw == Some(raw_hw) {
                            return None;
                        }
                        notify_icon_rect(hw, uid, GUID::zeroed()).map(|rect| {
                            (
                                LiveTrayKey::HwndUid(raw_hw, uid),
                                LiveTrayProbe::HwndUid(raw_hw, uid),
                                rect,
                            )
                        })
                    })
                })
            })
        } else {
            None
        };

        let Some((live_key, probe, rect)) = live_match else {
            continue;
        };
        if let LiveTrayProbe::HwndUid(hw, matched_uid) = probe {
            next_known_hwnds.insert(key_name.clone(), (hw, matched_uid));
        }

        let app_name = resolved_exe.as_deref().and_then(|exe| {
            let lower = exe.to_ascii_lowercase();
            friendly_cache
                .entry(lower)
                .or_insert_with(|| executable_friendly_name(Path::new(exe)))
                .clone()
        });
        let initial_tip =
            query_reg_sz(sub_hkey, "InitialTooltip").and_then(|s| sanitize_tooltip(&s));

        // Match promoted UIA tooltip and button tile by overlapping tray button center when promoted.
        let (tile_rect, uia_tip) = if is_promoted == Some(1) && is_distinct_tray_rect(rect, chevron)
        {
            let cx = (rect.left + rect.right) / 2;
            let cy = (rect.top + rect.bottom) / 2;
            let matched = uia_tooltips
                .iter()
                .find(|(r, _)| cx >= r.left && cx < r.right && cy >= r.top && cy < r.bottom);
            (
                matched.map(|(r, _)| *r),
                matched.and_then(|(_, raw)| clean_uia_tooltip(raw, initial_tip.as_deref())),
            )
        } else {
            (None, None)
        };

        let title = uia_tip
            .or_else(|| initial_tip.clone())
            .or_else(|| app_name.clone())
            .unwrap_or_else(|| format!("托盘图标 {key_name}"));

        let icon_png = query_reg_binary(sub_hkey, "IconSnapshot", MAX_PNG_BYTES)
            .filter(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let mut owner_pids = Vec::new();
        if let LiveTrayKey::HwndUid(hw, _) = live_key {
            let mut pid = 0u32;
            // SAFETY: read-only PID lookup for the verified tray icon HWND.
            unsafe {
                GetWindowThreadProcessId(HWND(hw as *mut _), Some(&mut pid));
            }
            if pid != 0 {
                owner_pids.push(pid);
            }
        }
        if let Some(exe) = resolved_exe.as_deref()
            && let Some(hwnds) = session_windows.get(&exe.to_ascii_lowercase())
        {
            for &hw in hwnds {
                let mut pid = 0u32;
                // SAFETY: read-only PID lookup for an enumerated session HWND.
                unsafe {
                    GetWindowThreadProcessId(hw, Some(&mut pid));
                }
                if pid != 0 && !owner_pids.contains(&pid) {
                    owner_pids.push(pid);
                }
            }
        }

        let owner_aumid = owner_pids.iter().find_map(|&pid| {
            pid_aumid_cache
                .entry(pid)
                .or_insert_with(|| {
                    // SAFETY: read-only process handle queried for packaged AUMID and immediately closed.
                    unsafe {
                        let handle =
                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
                        let aumid = process_aumid(handle);
                        let _ = CloseHandle(handle);
                        aumid
                    }
                })
                .clone()
        });
        let app_group_id = taskbar_group_id(
            None,
            owner_aumid.as_deref(),
            resolved_exe.as_deref().map(Path::new),
        );

        let process_id = select_root_process_id(&owner_pids);

        let snapshot_key = icon_png.as_deref().map(frame_key_for_png);
        let candidate = LiveIcon {
            snapshot_png: icon_png.clone(),
            info: TrayIconInfo {
                icon_id: key_name,
                title,
                app_name,
                app_group_id,
                process_id,
                icon_png,
                icon_png_unchanged: false,
                icon_frame_key: snapshot_key,
                icon_blank: false,
            },
            rect,
            tile_rect,
            is_promoted,
            owner_pids,
            probe,
            initial_tip,
        };
        let replace = match discovered.get(&live_key) {
            None => true,
            Some(existing) => {
                (
                    candidate.is_promoted == Some(1),
                    candidate.info.icon_png.is_some(),
                ) > (
                    existing.is_promoted == Some(1),
                    existing.info.icon_png.is_some(),
                )
            }
        };
        if replace {
            discovered.insert(live_key, candidate);
        }
    }
    *known_hwnds = next_known_hwnds;

    let mut list: Vec<LiveIcon> = discovered.into_values().collect();
    list.sort_by(|a, b| {
        b.is_promoted
            .unwrap_or(0)
            .cmp(&a.is_promoted.unwrap_or(0))
            .then_with(|| a.info.title.cmp(&b.info.title))
            .then_with(|| a.info.icon_id.cmp(&b.info.icon_id))
    });
    list
}

fn probe_live_icon_rect(probe: LiveTrayProbe) -> Option<RECT> {
    match probe {
        LiveTrayProbe::Guid(guid) => notify_icon_rect(HWND::default(), 0, guid),
        LiveTrayProbe::HwndUid(hw, uid) => {
            let hwnd = HWND(hw as *mut _);
            // SAFETY: read-only HWND validity probe before querying Explorer.
            if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                notify_icon_rect(hwnd, uid, GUID::zeroed())
            } else {
                None
            }
        }
    }
}

fn resolve_click_rect(icon_rect: RECT, cached_tile: Option<RECT>) -> RECT {
    let cx = (icon_rect.left + icon_rect.right) / 2;
    let cy = (icon_rect.top + icon_rect.bottom) / 2;
    cached_tile
        .filter(|tile| point_in_rect(cx, cy, *tile))
        .unwrap_or(icon_rect)
}

fn wait_for_dismissed_popups(hwnds: &[isize], max_wait: Duration) -> u64 {
    if hwnds.is_empty() {
        return 0;
    }
    let started = Instant::now();
    let deadline = started + max_wait;
    loop {
        let any_visible = hwnds.iter().any(|&raw| {
            if raw == 0 {
                return false;
            }
            let hwnd = HWND(raw as *mut _);
            // SAFETY: read-only validity and visibility checks on prior popup HWNDs.
            unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
        });
        if !any_visible || Instant::now() >= deadline {
            return started.elapsed().as_millis() as u64;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn notify_icon_rect(hwnd: HWND, uid: u32, guid: GUID) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: uid,
        guidItem: guid,
    };
    // SAFETY: query Shell_NotifyIconGetRect with properly sized NOTIFYICONIDENTIFIER.
    unsafe { Shell_NotifyIconGetRect(&id) }.ok()
}

fn explorer_chevron_rect() -> Option<RECT> {
    parse_braced_guid(EXPLORER_CHEVRON_GUID)
        .and_then(|guid| notify_icon_rect(HWND::default(), 0, guid))
}

fn rects_close(a: RECT, b: RECT, tolerance: i32) -> bool {
    (a.left - b.left).abs() <= tolerance
        && (a.top - b.top).abs() <= tolerance
        && (a.right - b.right).abs() <= tolerance
        && (a.bottom - b.bottom).abs() <= tolerance
}

fn is_distinct_tray_rect(rect: RECT, chevron: Option<RECT>) -> bool {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    w > 4 && h > 4 && !chevron.is_some_and(|c| rects_close(rect, c, 4))
}

fn point_in_rect(x: i32, y: i32, rect: RECT) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn normalize_virtual_desktop_point(
    cx: i32,
    cy: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let denom_x = i64::from((vw - 1).max(1));
    let denom_y = i64::from((vh - 1).max(1));
    let ax = (i64::from(cx - vx) * 65535 / denom_x).clamp(0, 65535) as i32;
    let ay = (i64::from(cy - vy) * 65535 / denom_y).clamp(0, 65535) as i32;
    (ax, ay)
}

pub(crate) fn snapshot_visible_top_level_hwnds() -> Vec<isize> {
    let mut visible: Vec<isize> = Vec::with_capacity(128);

    unsafe extern "system" fn enum_visible(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to stack-allocated Vec<isize> for EnumWindows duration.
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let out = &mut *(lparam.0 as *mut Vec<isize>);
                if out.len() < 2048 {
                    out.push(hwnd.0 as isize);
                }
            }
        }
        BOOL(1)
    }

    // SAFETY: synchronous top-level HWND enumeration on current desktop.
    unsafe {
        let _ = EnumWindows(Some(enum_visible), LPARAM(&mut visible as *mut _ as isize));
    }
    visible
}

fn collect_session_windows_by_exe(session_id: u32) -> HashMap<String, Vec<HWND>> {
    let mut raw_hwnds: Vec<HWND> = Vec::with_capacity(256);

    unsafe extern "system" fn enum_top(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to stack-allocated Vec<HWND> for the duration of EnumWindows.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        if out.len() < 2048 {
            out.push(hwnd);
        }
        BOOL(1)
    }

    // SAFETY: synchronous top-level window enumeration on current desktop.
    let _ = unsafe { EnumWindows(Some(enum_top), LPARAM((&raw mut raw_hwnds) as isize)) };

    // Many tray apps (WinForms NotifyIcon, Electron, Qt, background helpers)
    // bind their notification callback to a message-only window (`HWND_MESSAGE`).
    let mut cur = HWND::default();
    for _ in 0..2048 {
        // SAFETY: iterate message-only child windows of HWND_MESSAGE.
        let Ok(next) = (unsafe { FindWindowExW(Some(HWND_MESSAGE), Some(cur), None, None) }) else {
            break;
        };
        if next.0.is_null() {
            break;
        }
        raw_hwnds.push(next);
        cur = next;
    }

    let mut pid_exe_cache: HashMap<u32, Option<String>> = HashMap::new();
    let mut by_exe: HashMap<String, Vec<HWND>> = HashMap::new();

    for hwnd in raw_hwnds {
        let mut pid = 0u32;
        // SAFETY: read-only PID query for enumerated HWND.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            continue;
        }
        let exe_opt = pid_exe_cache
            .entry(pid)
            .or_insert_with(|| query_pid_exe_in_session(pid, session_id))
            .clone();
        if let Some(lower_exe) = exe_opt {
            let list = by_exe.entry(lower_exe).or_default();
            if !list.contains(&hwnd) {
                list.push(hwnd);
            }
        }
    }
    by_exe
}

fn query_pid_exe_in_session(pid: u32, expected_session: u32) -> Option<String> {
    let mut sid = 0u32;
    // SAFETY: read-only WTS session ID lookup for PID.
    if unsafe { ProcessIdToSessionId(pid, &mut sid) }.is_err() || sid != expected_session {
        return None;
    }
    // SAFETY: query-limited process handle open.
    let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: query Win32 image path into stack UTF-16 buffer, then close process handle.
    let ok = unsafe {
        let res =
            QueryFullProcessImageNameW(proc, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(proc);
        res.is_ok()
    };
    if !ok || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase())
}

fn read_promoted_tray_tooltips(uia: &IUIAutomation) -> Vec<(RECT, String)> {
    // SAFETY: find taskbar window on current desktop.
    let Ok(tray_hwnd) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
        return Vec::new();
    };
    if tray_hwnd.0.is_null() {
        return Vec::new();
    }
    // SAFETY: wrap Shell_TrayWnd into UIA element and query NotifyItemIcon descendants.
    unsafe {
        let Ok(root) = uia.ElementFromHandle(tray_hwnd) else {
            return Vec::new();
        };
        let prop_val = VARIANT::from(BSTR::from("NotifyItemIcon"));
        let Ok(cond) = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &prop_val) else {
            return Vec::new();
        };
        let Ok(nodes) = root.FindAll(TreeScope_Descendants, &cond) else {
            return Vec::new();
        };
        let count = nodes.Length().unwrap_or(0).clamp(0, 64);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(el) = nodes.GetElement(i) else {
                continue;
            };
            let Ok(rect) = el.CurrentBoundingRectangle() else {
                continue;
            };
            let Ok(name) = el.CurrentName() else {
                continue;
            };
            let text = name.to_string();
            if !text.trim().is_empty() {
                out.push((rect, text));
            }
        }
        out
    }
}

fn invoke_tray_button_via_uia(uia: &IUIAutomation, target_rect: RECT) -> bool {
    // SAFETY: locate matching NotifyItemIcon on Shell_TrayWnd and invoke its InvokePattern.
    unsafe {
        let Ok(tray_hwnd) = FindWindowW(w!("Shell_TrayWnd"), None) else {
            return false;
        };
        if tray_hwnd.0.is_null() {
            return false;
        }
        let Ok(root) = uia.ElementFromHandle(tray_hwnd) else {
            return false;
        };
        let prop_val = VARIANT::from(BSTR::from("NotifyItemIcon"));
        let Ok(cond) = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &prop_val) else {
            return false;
        };
        let Ok(nodes) = root.FindAll(TreeScope_Descendants, &cond) else {
            return false;
        };
        let cx = (target_rect.left + target_rect.right) / 2;
        let cy = (target_rect.top + target_rect.bottom) / 2;
        let count = nodes.Length().unwrap_or(0).clamp(0, 64);
        for i in 0..count {
            let Ok(el): windows::core::Result<IUIAutomationElement> = nodes.GetElement(i) else {
                continue;
            };
            let Ok(r) = el.CurrentBoundingRectangle() else {
                continue;
            };
            if cx >= r.left
                && cx < r.right
                && cy >= r.top
                && cy < r.bottom
                && let Ok(pat) =
                    el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                && pat.Invoke().is_ok()
            {
                return true;
            }
        }
        false
    }
}

fn click_tray_rect(rect: RECT, action: TrayIconAction) -> Result<()> {
    let right_button = matches!(action, TrayIconAction::ContextClick);
    let _dpi = crate::native::PhysicalPixels::new().ok();
    let cx = (rect.left + rect.right) / 2;
    let cy = (rect.top + rect.bottom) / 2;
    // SAFETY: verify target point lies inside Shell_TrayWnd in physical pixels
    // before injecting mouse input so we can never click the desktop background.
    let (tray_hwnd, vx, vy, vw, vh, saved_cursor) = unsafe {
        let tray_hwnd = FindWindowW(w!("Shell_TrayWnd"), None)?;
        ensure!(!tray_hwnd.0.is_null(), "Shell_TrayWnd not found");
        let mut tray_rect = RECT::default();
        GetWindowRect(tray_hwnd, &mut tray_rect).context("query Shell_TrayWnd bounds")?;
        ensure!(
            point_in_rect(cx, cy, tray_rect),
            "tray icon center ({cx}, {cy}) lies outside Shell_TrayWnd ({},{})..({},{})",
            tray_rect.left,
            tray_rect.top,
            tray_rect.right,
            tray_rect.bottom
        );
        let mut pt = POINT::default();
        let saved = GetCursorPos(&mut pt).is_ok().then_some(pt);
        (
            tray_hwnd,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            saved,
        )
    };
    let (ax, ay) = normalize_virtual_desktop_point(cx, cy, vx, vy, vw, vh);

    // SAFETY: permit foreground handoff and activate Shell_TrayWnd so any
    // context menu or activated window receives foreground permission cleanly.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(tray_hwnd);
    }

    let (down_flag, up_flag) = if right_button {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    };
    let send_mouse = |flags: MOUSE_EVENT_FLAGS| -> u32 {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        // SAFETY: inject single mouse input packet on authorized ordinary desktop.
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }
    };

    ensure!(send_mouse(MOUSEEVENTF_MOVE) == 1, "SendInput(MOVE) failed");
    thread::sleep(Duration::from_millis(20));
    ensure!(send_mouse(down_flag) == 1, "SendInput(DOWN) failed");
    thread::sleep(Duration::from_millis(20));
    ensure!(send_mouse(up_flag) == 1, "SendInput(UP) failed");

    if matches!(action, TrayIconAction::DoubleClick) {
        thread::sleep(Duration::from_millis(45));
        ensure!(send_mouse(down_flag) == 1, "SendInput(DBL_DOWN) failed");
        thread::sleep(Duration::from_millis(20));
        ensure!(send_mouse(up_flag) == 1, "SendInput(DBL_UP) failed");
    }

    if !right_button && let Some(pt) = saved_cursor {
        // SAFETY: restore cursor after primary/double click so remote pointer doesn't jump to taskbar.
        unsafe {
            let _ = SetCursorPos(pt.x, pt.y);
        }
    }
    Ok(())
}

/// Moves the host pointer onto a promoted tray icon tile without clicking or
/// stealing foreground so apps that display hover flyouts (e.g. WeChat/QQ
/// unread previews) trigger their native mouse-hover popup.
fn hover_tray_rect(rect: RECT) -> Result<()> {
    let _dpi = crate::native::PhysicalPixels::new().ok();
    let cx = (rect.left + rect.right) / 2;
    let cy = (rect.top + rect.bottom) / 2;
    // SAFETY: verify target lies inside Shell_TrayWnd before injecting pointer motion.
    let (vx, vy, vw, vh) = unsafe {
        let tray_hwnd = FindWindowW(w!("Shell_TrayWnd"), None)?;
        ensure!(!tray_hwnd.0.is_null(), "Shell_TrayWnd not found");
        let mut tray_rect = RECT::default();
        GetWindowRect(tray_hwnd, &mut tray_rect).context("query Shell_TrayWnd bounds")?;
        ensure!(
            point_in_rect(cx, cy, tray_rect),
            "tray icon center ({cx}, {cy}) lies outside Shell_TrayWnd"
        );
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    };
    let send_move = |x: i32, y: i32| -> Result<()> {
        let (ax, ay) = normalize_virtual_desktop_point(x, y, vx, vy, vw, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        // SAFETY: inject absolute pointer move onto the tray icon tile.
        let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        ensure!(sent == 1, "SendInput(HOVER_MOVE) failed");
        Ok(())
    };
    // Deliver a short entry + settle motion across the tile center so Windows 11
    // XAML SystemTray always dispatches fresh WM_MOUSEMOVE hover callbacks even
    // when the host pointer was already parked at (cx, cy).
    let x_enter = (cx - 4).clamp(rect.left + 1, rect.right.saturating_sub(1));
    let x_settle = (cx + 2).clamp(rect.left + 1, rect.right.saturating_sub(1));
    send_move(x_enter, cy)?;
    thread::sleep(Duration::from_millis(25));
    send_move(cx, cy)?;
    if x_settle != cx {
        thread::sleep(Duration::from_millis(25));
        send_move(x_settle, cy)?;
    }
    Ok(())
}

fn point_in_padded_bounds(pt: [i32; 2], rect: [i32; 4], pad: i32) -> bool {
    rect[2] > rect[0]
        && rect[3] > rect[1]
        && pt[0] >= rect[0].saturating_sub(pad)
        && pt[0] < rect[2].saturating_add(pad)
        && pt[1] >= rect[1].saturating_sub(pad)
        && pt[1] < rect[3].saturating_add(pad)
}

/// Computes a safe neutral pointer destination inside `work_rect` strictly
/// outside all visible tray surfaces (`tray_rects`) and active hover popups
/// (`avoid_rects`). Returns `None` if `cursor` is already outside all of them
/// (preventing any cursor yank when the user moved directly into another remote window).
fn choose_hover_leave_point(
    cursor: [i32; 2],
    tray_rects: &[[i32; 4]],
    avoid_rects: &[[i32; 4]],
    work_rect: [i32; 4],
) -> Option<[i32; 2]> {
    const ACTIVE_PAD: i32 = 4;
    const SAFE_PAD: i32 = 12;
    const STEP: i32 = 48;

    let on_tray = tray_rects
        .iter()
        .any(|r| point_in_padded_bounds(cursor, *r, ACTIVE_PAD));
    let on_popup = avoid_rects
        .iter()
        .any(|r| point_in_padded_bounds(cursor, *r, ACTIVE_PAD));
    if !on_tray && !on_popup {
        return None;
    }

    let [wl, wt, wr, wb] = work_rect;
    if wr <= wl || wb <= wt {
        return None;
    }
    let inset_x = ((wr - wl) / 4).clamp(1, 16);
    let inset_y = ((wb - wt) / 4).clamp(1, 16);
    let safe_min_x = wl.saturating_add(inset_x);
    let safe_max_x = wr.saturating_sub(inset_x).max(safe_min_x);
    let safe_min_y = wt.saturating_add(inset_y);
    let safe_max_y = wb.saturating_sub(inset_y).max(safe_min_y);

    let mut popup_union: Option<[i32; 4]> = None;
    for &r in avoid_rects {
        if r[2] <= r[0] || r[3] <= r[1] {
            continue;
        }
        popup_union = Some(match popup_union {
            Some([l, t, ri, b]) => [l.min(r[0]), t.min(r[1]), ri.max(r[2]), b.max(r[3])],
            None => r,
        });
    }
    let anchor_box = popup_union.unwrap_or([cursor[0], cursor[1], cursor[0], cursor[1]]);
    let clamped_x = cursor[0].clamp(safe_min_x, safe_max_x);
    let clamped_y = cursor[1].clamp(safe_min_y, safe_max_y);

    let candidates = [
        [anchor_box[0].saturating_sub(STEP), clamped_y],
        [anchor_box[2].saturating_add(STEP), clamped_y],
        [clamped_x, anchor_box[1].saturating_sub(STEP)],
        [clamped_x, anchor_box[3].saturating_add(STEP)],
        [safe_min_x, safe_min_y],
        [safe_max_x, safe_min_y],
        [safe_min_x, safe_max_y],
        [safe_max_x, safe_max_y],
        [(safe_min_x + safe_max_x) / 2, safe_min_y],
    ];

    let is_safe = |pt: [i32; 2], pad: i32| -> bool {
        pt[0] >= wl
            && pt[0] < wr
            && pt[1] >= wt
            && pt[1] < wb
            && !tray_rects
                .iter()
                .any(|r| point_in_padded_bounds(pt, *r, pad))
            && !avoid_rects
                .iter()
                .any(|r| point_in_padded_bounds(pt, *r, pad))
    };

    candidates
        .into_iter()
        .find(|&pt| is_safe(pt, SAFE_PAD))
        .or_else(|| candidates.into_iter().find(|&pt| is_safe(pt, 1)))
}

/// Moves the host pointer to a neutral safe point strictly outside all visible
/// taskbar/overflow tray surfaces and active hover popups ONLY when it is still
/// resting on one of them. This triggers native `WM_MOUSELEAVE` and out-of-bounds
/// `GetCursorPos()` dismissal generically across Qt, Electron, Win32, WPF, and
/// WinUI flyouts without yanking the cursor if the user already moved elsewhere.
fn leave_tray_rect(avoid_rects: &[[i32; 4]], owner_pids: &[u32]) {
    let _dpi = crate::native::PhysicalPixels::new().ok();
    // SAFETY: read-only taskbar, overflow, monitor, window, and cursor queries
    // plus a single absolute pointer move only when still on a tray/hover surface.
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return;
        }
        let shell_tray = FindWindowW(w!("Shell_TrayWnd"), None).ok();
        let mut shell_pid = 0u32;
        if let Some(tray_hwnd) = shell_tray
            && !tray_hwnd.0.is_null()
        {
            GetWindowThreadProcessId(tray_hwnd, Some(&mut shell_pid));
        }

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (work_rect, monitor_rect) = if GetMonitorInfoW(monitor, &mut info).as_bool()
            && info.rcWork.right > info.rcWork.left
            && info.rcWork.bottom > info.rcWork.top
        {
            (
                [
                    info.rcWork.left,
                    info.rcWork.top,
                    info.rcWork.right,
                    info.rcWork.bottom,
                ],
                [
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ],
            )
        } else {
            let v = [vx, vy, vx + vw, vy + vh];
            (v, v)
        };

        let mut tray_rects = Vec::with_capacity(2);
        if let Some(tray_hwnd) = shell_tray
            && !tray_hwnd.0.is_null()
            && IsWindowVisible(tray_hwnd).as_bool()
        {
            let mut r = RECT::default();
            if GetWindowRect(tray_hwnd, &mut r).is_ok() && r.right > r.left && r.bottom > r.top {
                tray_rects.push([r.left, r.top, r.right, r.bottom]);
            }
        }

        // Generalize across primary/secondary taskbars and Win10/Win11+ tray
        // overflow surfaces without class-name whitelists: any captionless
        // non-desktop top-level window owned by the Shell process directly
        // under the cursor is treated as a tray surface to exit.
        let hit = WindowFromPoint(pt);
        let under_cursor = (!hit.0.is_null()).then(|| {
            let root = GetAncestor(hit, GA_ROOT);
            if root.0.is_null() { hit } else { root }
        });
        if let Some(check) = under_cursor
            && shell_pid != 0
            && check != GetShellWindow()
            && check != GetDesktopWindow()
        {
            let mut pid = 0u32;
            GetWindowThreadProcessId(check, Some(&mut pid));
            let style = GetWindowLongW(check, GWL_STYLE) as u32;
            let mut r = RECT::default();
            if pid == shell_pid
                && (style & WS_CAPTION.0) != WS_CAPTION.0
                && GetWindowRect(check, &mut r).is_ok()
                && r.right > r.left
                && r.bottom > r.top
            {
                let mon_w = monitor_rect[2] - monitor_rect[0];
                let mon_h = monitor_rect[3] - monitor_rect[1];
                if r.right - r.left < mon_w || r.bottom - r.top < mon_h {
                    let rect = [r.left, r.top, r.right, r.bottom];
                    if !tray_rects.contains(&rect) {
                        tray_rects.push(rect);
                    }
                }
            }
        }

        let mut all_avoid = avoid_rects.to_vec();
        // If no hover popup entered the catalog yet, fall back to a freshly
        // opened window directly under the pointer owned by this tray icon's
        // PID (bounded strictly smaller than work area so full/maximized main
        // windows are never treated as hover flyouts).
        if all_avoid.is_empty()
            && !owner_pids.is_empty()
            && let Some(check) = under_cursor
        {
            let mut pid = 0u32;
            GetWindowThreadProcessId(check, Some(&mut pid));
            if pid != 0 && owner_pids.contains(&pid) {
                let mut r = RECT::default();
                if GetWindowRect(check, &mut r).is_ok() {
                    let work_w = work_rect[2] - work_rect[0];
                    let work_h = work_rect[3] - work_rect[1];
                    if r.right - r.left < work_w && r.bottom - r.top < work_h {
                        all_avoid.push([r.left, r.top, r.right, r.bottom]);
                    }
                }
            }
        }

        let Some([target_x, target_y]) =
            choose_hover_leave_point([pt.x, pt.y], &tray_rects, &all_avoid, work_rect)
        else {
            return;
        };

        let (ax, ay) = normalize_virtual_desktop_point(target_x, target_y, vx, vy, vw, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        let _ = SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

fn resolve_known_folder_path(raw: &str) -> String {
    if !raw.starts_with('{') {
        return raw.to_owned();
    }
    let Some(end) = raw.find('}') else {
        return raw.to_owned();
    };
    let Some(guid) = parse_braced_guid(&raw[..=end]) else {
        return raw.to_owned();
    };
    // SAFETY: SHGetKnownFolderPath allocates CoTaskMem UTF-16 string freed immediately below.
    let Ok(ptr) = (unsafe { SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None) }) else {
        return raw.to_owned();
    };
    // SAFETY: ptr is a valid NUL-terminated UTF-16 allocation from SHGetKnownFolderPath.
    let prefix = unsafe {
        let s = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        s
    };
    match prefix {
        Some(p) => format!("{p}{}", &raw[end + 1..]),
        None => raw.to_owned(),
    }
}

fn parse_braced_guid(s: &str) -> Option<GUID> {
    let trimmed = s.trim().strip_prefix('{')?.strip_suffix('}')?;
    GUID::try_from(trimmed).ok()
}

fn is_valid_icon_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn sanitize_tooltip(raw: &str) -> Option<String> {
    let normalized = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    sanitize_app_name(&normalized)
}

fn clean_uia_tooltip(uia_raw: &str, initial_tip: Option<&str>) -> Option<String> {
    let mut text = uia_raw.trim();
    if let Some(init) = initial_tip
        && !init.is_empty()
        && let Some(rest) = text.strip_prefix(init)
        && rest.starts_with(char::is_whitespace)
    {
        let trimmed_rest = rest.trim();
        if !trimmed_rest.is_empty() {
            text = trimmed_rest;
        }
    }
    sanitize_tooltip(text)
}

fn query_reg_dword(hkey: HKEY, name: &str) -> Option<u32> {
    let name_w = wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut buf = [0u8; 4];
    let mut len = 4u32;
    // SAFETY: query 4-byte REG_DWORD into stack buffer.
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    (st == ERROR_SUCCESS && kind == REG_DWORD && len == 4).then(|| u32::from_le_bytes(buf))
}

fn query_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
    let name_w = wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut bytes = 0u32;
    // SAFETY: probe byte size of REG_SZ value.
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes),
        )
    };
    if st != ERROR_SUCCESS || kind != REG_SZ || !(2..=4096).contains(&bytes) {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut actual = (buf.len() * 2) as u32;
    // SAFETY: read REG_SZ UTF-16 bytes into bounded buffer.
    let st2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual),
        )
    };
    if st2 != ERROR_SUCCESS || kind != REG_SZ {
        return None;
    }
    let units = (actual as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn query_reg_binary(hkey: HKEY, name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let name_w = wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut bytes = 0u32;
    // SAFETY: probe byte size of REG_BINARY value.
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes),
        )
    };
    if st != ERROR_SUCCESS || kind != REG_BINARY || bytes == 0 || (bytes as usize) > max_bytes {
        return None;
    }
    let mut buf = vec![0u8; bytes as usize];
    let mut actual = bytes;
    // SAFETY: read REG_BINARY payload into exact-capacity buffer.
    let st2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut actual),
        )
    };
    if st2 != ERROR_SUCCESS || kind != REG_BINARY {
        return None;
    }
    buf.truncate(actual as usize);
    Some(buf)
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const MAX_RING_SPREAD: u8 = 24;
const SNAPSHOT_MATCH_TOLERANCE: i16 = 18;
const SNAPSHOT_STRONG_DIFF: i16 = 28;
const BG_CLEAR_TOLERANCE: i16 = 10;

struct TaskbarCapture {
    rect: RECT,
    dpi: u32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl TaskbarCapture {
    fn capture() -> Option<Self> {
        struct OwnedDc(HDC);
        impl Drop for OwnedDc {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    // SAFETY: destroys the private memory DC owned by this guard.
                    let _ = unsafe { DeleteDC(self.0) };
                }
            }
        }
        struct OwnedBitmap(HBITMAP);
        impl Drop for OwnedBitmap {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    // SAFETY: destroys the private DIB section owned by this guard.
                    let _ = unsafe { DeleteObject(self.0.into()) };
                }
            }
        }
        struct SelectedObj(HDC, HGDIOBJ);
        impl Drop for SelectedObj {
            fn drop(&mut self) {
                if !self.0.is_invalid() && !self.1.is_invalid() {
                    // SAFETY: restores the prior GDI object before deleting the DIB/DC.
                    let _ = unsafe { SelectObject(self.0, self.1) };
                }
            }
        }

        let _dpi = crate::native::PhysicalPixels::new().ok();
        // SAFETY: synchronous PrintWindow capture of Shell_TrayWnd into a private DIB section.
        unsafe {
            let hwnd = FindWindowW(w!("Shell_TrayWnd"), None).ok()?;
            if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
                return None;
            }
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).ok()?;
            let width = u32::try_from(rect.right - rect.left).ok()?;
            let height = u32::try_from(rect.bottom - rect.top).ok()?;
            if width == 0 || height == 0 || width > 16_384 || height > 1_024 {
                return None;
            }
            let dpi = GetDpiForWindow(hwnd).max(96);
            let dc = OwnedDc(CreateCompatibleDC(None));
            if dc.0.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = OwnedBitmap(
                CreateDIBSection(Some(dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?,
            );
            if bmp.0.is_invalid() || bits.is_null() {
                return None;
            }
            let _sel = SelectedObj(dc.0, SelectObject(dc.0, bmp.0.into()));
            if !PrintWindow(hwnd, dc.0, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() {
                return None;
            }
            let len = (width as usize)
                .checked_mul(height as usize)?
                .checked_mul(4)?;
            let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec();
            Some(Self {
                rect,
                dpi,
                width,
                height,
                bgra,
            })
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LiveIconSample {
    /// Tile background is non-uniform (hover pill / press / animation) or invalid.
    Skip,
    /// Tile is clean uniform taskbar background over an icon with visible prior
    /// artwork (e.g. WeChat/QQ blinking via a transparent blank `HICON`).
    Blank,
    /// Live taskbar pixels match `IconSnapshot`; keep the pristine snapshot PNG.
    Unchanged,
    /// Live taskbar icon diverged (unread red dot, badge, status dot, swapped icon).
    Updated(Vec<u8>),
}

fn decode_rgba_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 256 || info.height > 256 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let out = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..out.buffer_size()];
    let rgba = match out.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut dst = Vec::with_capacity((out.width * out.height * 4) as usize);
            for &[r, g, b] in raw.as_chunks::<3>().0 {
                dst.extend_from_slice(&[r, g, b, 255]);
            }
            dst
        }
        png::ColorType::GrayscaleAlpha => {
            let mut dst = Vec::with_capacity((out.width * out.height * 4) as usize);
            for &[g, a] in raw.as_chunks::<2>().0 {
                dst.extend_from_slice(&[g, g, g, a]);
            }
            dst
        }
        png::ColorType::Grayscale => {
            let mut dst = Vec::with_capacity((out.width * out.height * 4) as usize);
            for &g in raw {
                dst.extend_from_slice(&[g, g, g, 255]);
            }
            dst
        }
        png::ColorType::Indexed => return None,
    };
    Some((out.width, out.height, rgba))
}

fn encode_rgba_png(size: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    (out.len() <= MAX_PNG_BYTES).then_some(out)
}

fn resample_rgba_premultiplied(src_w: u32, src_h: u32, src: &[u8], dst_px: usize) -> Vec<u8> {
    if src_w as usize == dst_px && src_h as usize == dst_px {
        return src.to_vec();
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let mut out = vec![0u8; dst_px * dst_px * 4];
    for dy in 0..dst_px {
        let fy = ((dy as f32 + 0.5) * sh as f32 / dst_px as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        for dx in 0..dst_px {
            let fx =
                ((dx as f32 + 0.5) * sw as f32 / dst_px as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let weights = [
                (x0, y0, (1.0 - wx) * (1.0 - wy)),
                (x1, y0, wx * (1.0 - wy)),
                (x0, y1, (1.0 - wx) * wy),
                (x1, y1, wx * wy),
            ];
            let (mut pr, mut pg, mut pb, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (sx, sy, w) in weights {
                let idx = (sy * sw + sx) * 4;
                let sa = f32::from(src[idx + 3]) / 255.0;
                pr += f32::from(src[idx]) * sa * w;
                pg += f32::from(src[idx + 1]) * sa * w;
                pb += f32::from(src[idx + 2]) * sa * w;
                a += sa * w;
            }
            let dst_idx = (dy * dst_px + dx) * 4;
            let alpha_u8 = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            if alpha_u8 > 0 && a > 0.0 {
                out[dst_idx] = (pr / a).round().clamp(0.0, 255.0) as u8;
                out[dst_idx + 1] = (pg / a).round().clamp(0.0, 255.0) as u8;
                out[dst_idx + 2] = (pb / a).round().clamp(0.0, 255.0) as u8;
                out[dst_idx + 3] = alpha_u8;
            }
        }
    }
    out
}

fn unpremultiply_against_bg(live: [u8; 3], bg: [u8; 3], min_alpha: u8) -> [u8; 4] {
    let mut a = f32::from(min_alpha) / 255.0;
    for ch in 0..3 {
        let c = f32::from(live[ch]);
        let b = f32::from(bg[ch]);
        let needed = if c > b && b < 255.0 {
            (c - b) / (255.0 - b)
        } else if c < b && b > 0.0 {
            (b - c) / b
        } else {
            0.0
        };
        if needed > a {
            a = needed;
        }
    }
    let alpha_u8 = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
    if alpha_u8 == 0 {
        return [0, 0, 0, 0];
    }
    let a_eff = f32::from(alpha_u8) / 255.0;
    let mut out = [0u8; 4];
    for ch in 0..3 {
        let c = f32::from(live[ch]);
        let b = f32::from(bg[ch]);
        out[ch] = ((c - (1.0 - a_eff) * b) / a_eff).round().clamp(0.0, 255.0) as u8;
    }
    out[3] = alpha_u8;
    out
}

fn rgba_materially_same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut strong_diffs = 0usize;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        let diff = (0..4)
            .map(|c| (i16::from(pa[c]) - i16::from(pb[c])).abs())
            .max()
            .unwrap_or(0);
        if diff > 16 {
            strong_diffs += 1;
            if strong_diffs >= 4 {
                return false;
            }
        }
    }
    true
}

/// Extract clean 32bpp RGBA pixels for a promoted taskbar icon from a
/// `PrintWindow(Shell_TrayWnd)` BGRA capture using the tile's surrounding ring
/// backdrop and optional `IconSnapshot` alpha prior.
fn extract_live_icon_rgba(
    bgra: &[u8],
    img_w: usize,
    img_h: usize,
    tile: [usize; 4],
    icon_px: usize,
    snapshot: Option<(u32, u32, &[u8])>,
) -> LiveIconSample {
    let [tx, ty, tw, th] = tile;
    if icon_px == 0
        || tw < icon_px + 6
        || th < icon_px + 6
        || tx + tw > img_w
        || ty + th > img_h
        || bgra.len() < img_w * img_h * 4
    {
        return LiveIconSample::Skip;
    }
    let ix = tx + (tw - icon_px) / 2;
    let iy = ty + (th - icon_px) / 2;
    let edge_y = (th / 12).min(4);
    let pad = 2usize;

    let mut min_rgb = [u8::MAX; 3];
    let mut max_rgb = [0u8; 3];
    let mut sum_rgb = [0u64; 3];
    let mut ring_count = 0u64;
    for y in (ty + edge_y)..(ty + th - edge_y) {
        for x in tx..(tx + tw) {
            let inside_padded_icon = x >= ix.saturating_sub(pad)
                && x < ix + icon_px + pad
                && y >= iy.saturating_sub(pad)
                && y < iy + icon_px + pad;
            if inside_padded_icon {
                continue;
            }
            let off = (y * img_w + x) * 4;
            let rgb = [bgra[off + 2], bgra[off + 1], bgra[off]];
            for ch in 0..3 {
                min_rgb[ch] = min_rgb[ch].min(rgb[ch]);
                max_rgb[ch] = max_rgb[ch].max(rgb[ch]);
                sum_rgb[ch] += u64::from(rgb[ch]);
            }
            ring_count += 1;
        }
    }
    if ring_count < 16 {
        return LiveIconSample::Skip;
    }
    let spread = (0..3)
        .map(|ch| max_rgb[ch].saturating_sub(min_rgb[ch]))
        .max()
        .unwrap_or(0);
    if spread > MAX_RING_SPREAD {
        return LiveIconSample::Skip;
    }
    let bg = [
        (sum_rgb[0] / ring_count) as u8,
        (sum_rgb[1] / ring_count) as u8,
        (sum_rgb[2] / ring_count) as u8,
    ];

    let prior = snapshot.map(|(sw, sh, px)| resample_rgba_premultiplied(sw, sh, px, icon_px));
    let prior_has_art = prior.as_ref().is_some_and(|px| {
        px.as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 16)
            .take(4)
            .count()
            >= 4
    });
    let mut out = vec![0u8; icon_px * icon_px * 4];
    let mut strong_diffs = 0usize;
    let mut non_bg_pixels = 0usize;

    for y in 0..icon_px {
        for x in 0..icon_px {
            let src_off = ((iy + y) * img_w + (ix + x)) * 4;
            let live = [bgra[src_off + 2], bgra[src_off + 1], bgra[src_off]];
            let dst_off = (y * icon_px + x) * 4;
            let diff_bg = (0..3)
                .map(|ch| (i16::from(live[ch]) - i16::from(bg[ch])).abs())
                .max()
                .unwrap_or(0);
            if diff_bg > BG_CLEAR_TOLERANCE {
                non_bg_pixels += 1;
            }
            let pixel = if let Some(prior_px) = &prior {
                let s = [
                    prior_px[dst_off],
                    prior_px[dst_off + 1],
                    prior_px[dst_off + 2],
                    prior_px[dst_off + 3],
                ];
                let sa = u16::from(s[3]);
                let expected = [
                    ((sa * u16::from(s[0]) + (255 - sa) * u16::from(bg[0]) + 127) / 255) as u8,
                    ((sa * u16::from(s[1]) + (255 - sa) * u16::from(bg[1]) + 127) / 255) as u8,
                    ((sa * u16::from(s[2]) + (255 - sa) * u16::from(bg[2]) + 127) / 255) as u8,
                ];
                let diff_exp = (0..3)
                    .map(|ch| (i16::from(live[ch]) - i16::from(expected[ch])).abs())
                    .max()
                    .unwrap_or(0);
                if diff_exp <= SNAPSHOT_MATCH_TOLERANCE {
                    s
                } else {
                    if diff_exp > SNAPSHOT_STRONG_DIFF {
                        strong_diffs += 1;
                    }
                    if diff_bg <= BG_CLEAR_TOLERANCE {
                        [0, 0, 0, 0]
                    } else {
                        let min_alpha = if s[3] >= 200 { s[3] } else { 0 };
                        unpremultiply_against_bg(live, bg, min_alpha)
                    }
                }
            } else if diff_bg <= BG_CLEAR_TOLERANCE {
                [0, 0, 0, 0]
            } else {
                strong_diffs += 1;
                unpremultiply_against_bg(live, bg, 0)
            };
            out[dst_off..dst_off + 4].copy_from_slice(&pixel);
        }
    }

    if non_bg_pixels < 4 {
        return if prior_has_art {
            LiveIconSample::Blank
        } else {
            LiveIconSample::Skip
        };
    }

    if prior.is_some() {
        if strong_diffs < 4 {
            LiveIconSample::Unchanged
        } else {
            LiveIconSample::Updated(out)
        }
    } else {
        LiveIconSample::Updated(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_uia_tooltip_strips_duplicated_initial_prefix_and_normalizes_multiline() {
        assert_eq!(
            clean_uia_tooltip(
                "AnyRemote 探针A AnyRemote 探针B_已更新",
                Some("AnyRemote 探针A")
            ),
            Some("AnyRemote 探针B_已更新".into())
        );
        assert_eq!(
            clean_uia_tooltip(" OneDrive - Personal\r\nNot signed in ", Some("")),
            Some("OneDrive - Personal · Not signed in".into())
        );
        assert_eq!(
            clean_uia_tooltip("AnyRemote 探针A", Some("AnyRemote 探针A")),
            Some("AnyRemote 探针A".into())
        );
    }

    #[test]
    fn parse_braced_guid_and_known_folder_resolution() {
        let g = parse_braced_guid("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}").unwrap();
        assert_ne!(g, GUID::zeroed());
        let resolved = resolve_known_folder_path(
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\SecurityHealthSystray.exe",
        );
        assert!(
            resolved
                .to_ascii_lowercase()
                .ends_with(r"\system32\securityhealthsystray.exe"),
            "unexpected resolved path: {resolved}"
        );
    }

    #[test]
    fn tray_rect_validation_rejects_overflow_chevron_and_normalizes_hidpi_virtual_screen() {
        let chevron = RECT {
            left: 2876,
            top: 2064,
            right: 2940,
            bottom: 2160,
        };
        let promoted = RECT {
            left: 2940,
            top: 2064,
            right: 3004,
            bottom: 2160,
        };
        assert!(!is_distinct_tray_rect(chevron, Some(chevron)));
        assert!(is_distinct_tray_rect(promoted, Some(chevron)));
        assert!(!is_distinct_tray_rect(
            RECT {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2,
            },
            Some(chevron)
        ));

        // Dual 4K (200% DPI) virtual desktop: 7680x2610, taskbar icon center at (2972, 2112).
        let (ax, ay) = normalize_virtual_desktop_point(2972, 2112, 0, 0, 7680, 2610);
        assert_eq!(ax, ((2972_i64 * 65535) / 7679) as i32);
        assert_eq!(ay, ((2112_i64 * 65535) / 2609) as i32);
        // Negative virtual origin (monitor to the left of primary).
        let (ax_neg, ay_neg) = normalize_virtual_desktop_point(-1000, 100, -1920, 0, 3840, 1080);
        assert_eq!(ax_neg, ((920_i64 * 65535) / 3839) as i32);
        assert_eq!(ay_neg, ((100_i64 * 65535) / 1079) as i32);

        let tray = RECT {
            left: 0,
            top: 2064,
            right: 3840,
            bottom: 2160,
        };
        assert!(point_in_rect(2972, 2112, tray));
        assert!(!point_in_rect(5800, 2610, tray));
    }

    #[test]
    fn periodic_tray_poll_uses_incremental_refresh_between_full_rescans() {
        let t0 = Instant::now();
        assert!(should_run_full_periodic_scan(t0, None, None));
        assert!(!should_run_full_periodic_scan(
            t0 + Duration::from_secs(5),
            Some(t0),
            None,
        ));
        assert!(should_run_full_periodic_scan(
            t0 + Duration::from_secs(5),
            Some(t0),
            Some(t0 + Duration::from_secs(4)),
        ));
        assert!(!should_run_full_periodic_scan(
            t0 + Duration::from_secs(5),
            Some(t0),
            Some(t0 + Duration::from_secs(6)),
        ));
        assert!(should_run_full_periodic_scan(
            t0 + FULL_RESCAN_INTERVAL,
            Some(t0),
            None,
        ));
    }

    fn render_synthetic_tile(
        tile_w: usize,
        tile_h: usize,
        icon_px: usize,
        bg: [u8; 3],
        icon_rgba: &[u8],
    ) -> Vec<u8> {
        let mut bgra = vec![0u8; tile_w * tile_h * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = bg[2];
            px[1] = bg[1];
            px[2] = bg[0];
            px[3] = 255;
        }
        let ix = (tile_w - icon_px) / 2;
        let iy = (tile_h - icon_px) / 2;
        for y in 0..icon_px {
            for x in 0..icon_px {
                let s = &icon_rgba[(y * icon_px + x) * 4..][..4];
                let a = u16::from(s[3]);
                let blend = |fg: u8, b: u8| {
                    ((a * u16::from(fg) + (255 - a) * u16::from(b) + 127) / 255) as u8
                };
                let dst = ((iy + y) * tile_w + (ix + x)) * 4;
                bgra[dst] = blend(s[2], bg[2]);
                bgra[dst + 1] = blend(s[1], bg[1]);
                bgra[dst + 2] = blend(s[0], bg[0]);
                bgra[dst + 3] = 255;
            }
        }
        bgra
    }

    #[test]
    fn live_tray_icon_matting_preserves_unchanged_snapshot_and_extracts_red_dot_badges() {
        let icon_px = 32usize;
        let mut snap = vec![0u8; icon_px * icon_px * 4];
        // Blue central circle (like Telegram) with transparent corners.
        for y in 8..24 {
            for x in 8..24 {
                let idx = (y * icon_px + x) * 4;
                snap[idx..idx + 4].copy_from_slice(&[42, 160, 235, 255]);
            }
        }

        for bg in [[34u8, 34, 34], [240u8, 240, 240]] {
            // 1. Unchanged icon (with slight +/-3 acrylic noise) stays Unchanged.
            let mut tile_same = render_synthetic_tile(64, 96, icon_px, bg, &snap);
            for (i, px) in tile_same.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if i % 3 == 0 {
                    px[0] = px[0].saturating_add(2);
                    px[2] = px[2].saturating_sub(2);
                }
            }
            assert_eq!(
                extract_live_icon_rgba(
                    &tile_same,
                    64,
                    96,
                    [0, 0, 64, 96],
                    icon_px,
                    Some((32, 32, &snap)),
                ),
                LiveIconSample::Unchanged
            );

            // 2. Adding a red unread dot in the bottom-right corner extracts crisp red pixels
            //    while keeping the untouched background 100% transparent.
            let mut live_with_dot = snap.clone();
            for y in 22..30 {
                for x in 22..30 {
                    let idx = (y * icon_px + x) * 4;
                    live_with_dot[idx..idx + 4].copy_from_slice(&[235, 55, 55, 255]);
                }
            }
            let tile_dot = render_synthetic_tile(64, 96, icon_px, bg, &live_with_dot);
            let LiveIconSample::Updated(extracted) = extract_live_icon_rgba(
                &tile_dot,
                64,
                96,
                [0, 0, 64, 96],
                icon_px,
                Some((32, 32, &snap)),
            ) else {
                panic!("expected Updated sample for unread red dot on bg={bg:?}");
            };
            // Top-left transparent corner stays alpha=0.
            assert_eq!(&extracted[0..4], &[0, 0, 0, 0]);
            // Red dot interior pixel is strongly red, high-alpha, and recomposites back to live.
            let dot_px = &extracted[(25 * icon_px + 25) * 4..][..4];
            assert!(
                dot_px[0] >= 220 && dot_px[1] <= 80 && dot_px[3] >= 180,
                "dot_px={dot_px:?}"
            );
            let a = u16::from(dot_px[3]);
            for (ch, expected) in [235u8, 55, 55].into_iter().enumerate() {
                let recomp = ((a * u16::from(dot_px[ch]) + (255 - a) * u16::from(bg[ch]) + 127)
                    / 255) as i16;
                assert!((recomp - i16::from(expected)).abs() <= 2);
            }
            // Encoded PNG roundtrips cleanly.
            let png = encode_rgba_png(icon_px as u32, &extracted).expect("encode live icon png");
            let (dw, dh, decoded) = decode_rgba_png(&png).expect("decode live icon png");
            assert_eq!((dw, dh), (32, 32));
            assert_eq!(decoded, extracted);
        }
    }

    #[test]
    fn live_tray_icon_matting_skips_hover_pill_clears_removed_pixels_and_suppresses_drift() {
        let icon_px = 32usize;
        let mut snap = vec![0u8; icon_px * icon_px * 4];
        for y in 8..24 {
            for x in 8..24 {
                let idx = (y * icon_px + x) * 4;
                snap[idx..idx + 4].copy_from_slice(&[220, 220, 220, 255]);
            }
        }
        let bg = [34u8, 34, 34];

        // Hover pill creates a >24 spread across the ring -> Skip instead of corrupting icon.
        let mut hovered = render_synthetic_tile(64, 96, icon_px, bg, &snap);
        for y in 12..84 {
            for x in 8..56 {
                let off = (y * 64 + x) * 4;
                hovered[off] = 72;
                hovered[off + 1] = 72;
                hovered[off + 2] = 72;
            }
        }
        assert_eq!(
            extract_live_icon_rgba(
                &hovered,
                64,
                96,
                [0, 0, 64, 96],
                icon_px,
                Some((32, 32, &snap)),
            ),
            LiveIconSample::Skip
        );

        // If a previously opaque region returns to taskbar background, matting clears it to alpha=0.
        let mut smaller = vec![0u8; icon_px * icon_px * 4];
        for y in 12..20 {
            for x in 12..20 {
                let idx = (y * icon_px + x) * 4;
                smaller[idx..idx + 4].copy_from_slice(&[220, 220, 220, 255]);
            }
        }
        let tile_smaller = render_synthetic_tile(64, 96, icon_px, bg, &smaller);
        let LiveIconSample::Updated(cleared) = extract_live_icon_rgba(
            &tile_smaller,
            64,
            96,
            [0, 0, 64, 96],
            icon_px,
            Some((32, 32, &snap)),
        ) else {
            panic!("expected Updated sample when opaque pixels were removed");
        };
        assert_eq!(&cleared[(9 * icon_px + 9) * 4..][..4], &[0, 0, 0, 0]);

        // Minor +/-4 channel drift across polls is suppressed, whereas a new 4x4 badge triggers update.
        let mut drifted = cleared.clone();
        for ch in &mut drifted {
            *ch = ch.saturating_add(3);
        }
        assert!(rgba_materially_same(&cleared, &drifted));
        let mut badged = cleared.clone();
        for y in 24..28 {
            for x in 24..28 {
                let idx = (y * icon_px + x) * 4;
                badged[idx..idx + 4].copy_from_slice(&[240, 40, 40, 255]);
            }
        }
        assert!(!rgba_materially_same(&cleared, &badged));
    }

    #[test]
    fn resolve_click_rect_uses_cached_tile_only_when_it_contains_icon_center() {
        let icon = RECT {
            left: 1000,
            top: 1044,
            right: 1024,
            bottom: 1068,
        };
        let matching_tile = RECT {
            left: 992,
            top: 1032,
            right: 1032,
            bottom: 1080,
        };
        let shifted_tile = RECT {
            left: 940,
            top: 1032,
            right: 980,
            bottom: 1080,
        };

        assert_eq!(resolve_click_rect(icon, Some(matching_tile)), matching_tile);
        assert_eq!(resolve_click_rect(icon, Some(shifted_tile)), icon);
        assert_eq!(resolve_click_rect(icon, None), icon);
    }

    #[test]
    fn wait_for_dismissed_popups_returns_immediately_for_empty_or_invalid_hwnds() {
        assert_eq!(
            wait_for_dismissed_popups(&[], Duration::from_millis(120)),
            0
        );
        let elapsed = wait_for_dismissed_popups(&[0], Duration::from_millis(120));
        assert!(elapsed < 50, "unexpected wait for null HWND: {elapsed}ms");
    }

    #[test]
    fn live_tray_icon_detects_blank_blink_frame_without_emitting_transparent_png() {
        let icon_px = 32usize;
        let mut snap = vec![0u8; icon_px * icon_px * 4];
        for y in 6..26 {
            for x in 6..26 {
                let idx = (y * icon_px + x) * 4;
                snap[idx..idx + 4].copy_from_slice(&[7, 193, 96, 255]);
            }
        }
        let blank_rgba = vec![0u8; icon_px * icon_px * 4];

        for bg in [[34u8, 34, 34], [240u8, 240, 240]] {
            let tile_blank = render_synthetic_tile(64, 96, icon_px, bg, &blank_rgba);
            assert_eq!(
                extract_live_icon_rgba(
                    &tile_blank,
                    64,
                    96,
                    [0, 0, 64, 96],
                    icon_px,
                    Some((32, 32, &snap)),
                ),
                LiveIconSample::Blank,
                "blank blink frame must classify as Blank, never Updated(all-zeros)"
            );
            // Without visible prior art, a blank tile stays Skip rather than false-flashing.
            assert_eq!(
                extract_live_icon_rgba(&tile_blank, 64, 96, [0, 0, 64, 96], icon_px, None),
                LiveIconSample::Skip
            );
        }
    }

    #[test]
    fn content_addressed_tray_diff_omits_png_on_cached_frame_revisits_and_blank_frames() {
        let png_a = vec![1u8, 2, 3, 4];
        let png_b = vec![5u8, 6, 7, 8];
        let key_a = frame_key_for_png(&png_a);
        let key_b = frame_key_for_png(&png_b);
        assert_ne!(key_a, key_b);

        let make = |png: &[u8], key: u64, blank: bool| TrayIconInfo {
            icon_id: "wechat".into(),
            title: "WeChat".into(),
            app_name: Some("WeChat".into()),
            app_group_id: None,
            process_id: Some(100),
            icon_png: Some(png.to_vec()),
            icon_png_unchanged: false,
            icon_frame_key: Some(key),
            icon_blank: blank,
        };

        let mut sent = HashMap::new();
        // 1. Initial publish sends full PNG for frame A and records key_a.
        let s0 = vec![make(&png_a, key_a, false)];
        let d0 = diff_tray_icons_for_broadcast(None, &s0, &mut sent).unwrap();
        assert_eq!(d0[0].icon_png.as_deref(), Some(png_a.as_slice()));
        assert!(!d0[0].icon_blank);

        // 2. Blank half-cycle sends icon_blank=true with ZERO PNG bytes.
        let s1 = vec![make(&png_a, key_a, true)];
        let d1 = diff_tray_icons_for_broadcast(Some(&s0), &s1, &mut sent).unwrap();
        assert!(d1[0].icon_blank);
        assert!(d1[0].icon_png.is_none());
        assert!(d1[0].icon_png_unchanged);

        // 3. Return to visible frame A hits cache -> ZERO PNG bytes on wire!
        let s2 = vec![make(&png_a, key_a, false)];
        let d2 = diff_tray_icons_for_broadcast(Some(&s1), &s2, &mut sent).unwrap();
        assert!(!d2[0].icon_blank);
        assert_eq!(d2[0].icon_frame_key, Some(key_a));
        assert!(d2[0].icon_png.is_none());
        assert!(d2[0].icon_png_unchanged);

        // 4. First appearance of alternate frame B sends PNG once.
        let s3 = vec![make(&png_b, key_b, false)];
        let d3 = diff_tray_icons_for_broadcast(Some(&s2), &s3, &mut sent).unwrap();
        assert_eq!(d3[0].icon_frame_key, Some(key_b));
        assert_eq!(d3[0].icon_png.as_deref(), Some(png_b.as_slice()));
        assert!(!d3[0].icon_png_unchanged);

        // 5. Alternating back to A and then back to B both send ZERO PNG bytes!
        let d4 = diff_tray_icons_for_broadcast(Some(&s3), &s2, &mut sent).unwrap();
        assert_eq!(d4[0].icon_frame_key, Some(key_a));
        assert!(d4[0].icon_png.is_none());
        let d5 = diff_tray_icons_for_broadcast(Some(&s2), &s3, &mut sent).unwrap();
        assert_eq!(d5[0].icon_frame_key, Some(key_b));
        assert!(d5[0].icon_png.is_none());

        // 6. Identical consecutive state emits no broadcast at all.
        assert!(diff_tray_icons_for_broadcast(Some(&s3), &s3, &mut sent).is_none());
    }

    #[test]
    fn choose_hover_leave_point_clears_both_taskbar_overflow_and_active_hover_popup() {
        let work = [0, 0, 2880, 1824];
        let tray = [0, 1824, 2880, 1920];
        let overflow = [1900, 1680, 2120, 1810];
        let wechat_popup = [1800, 1400, 2380, 1816];

        // 1. Cursor resting on taskbar with popup open directly above it must
        // NOT move upward into the popup; it must clear both tray and popup.
        let from_tray = choose_hover_leave_point([2076, 1872], &[tray], &[wechat_popup], work)
            .expect("must exit tray");
        assert!(!point_in_padded_bounds(from_tray, tray, 0));
        assert!(!point_in_padded_bounds(from_tray, wechat_popup, 0));
        assert!(point_in_padded_bounds(from_tray, work, 0));

        // 2. Cursor inside the hover popup itself must move strictly outside
        // both the popup and the taskbar so native WM_MOUSELEAVE fires.
        let from_popup = choose_hover_leave_point([2050, 1600], &[tray], &[wechat_popup], work)
            .expect("must exit popup");
        assert!(!point_in_padded_bounds(from_popup, tray, 0));
        assert!(!point_in_padded_bounds(from_popup, wechat_popup, 0));
        assert!(point_in_padded_bounds(from_popup, work, 0));

        // 3. Cursor inside an overflow tray window also exits cleanly.
        let from_overflow = choose_hover_leave_point([2000, 1740], &[tray, overflow], &[], work)
            .expect("must exit overflow flyout");
        assert!(!point_in_padded_bounds(from_overflow, tray, 0));
        assert!(!point_in_padded_bounds(from_overflow, overflow, 0));
        assert!(point_in_padded_bounds(from_overflow, work, 0));

        // 4. Cursor already on another remote window far outside both tray and
        // popup returns None so the user's cursor is never yanked.
        assert_eq!(
            choose_hover_leave_point([500, 500], &[tray], &[wechat_popup], work),
            None
        );

        // 5. Cursor on taskbar with no popup open exits cleanly into work area.
        let no_popup =
            choose_hover_leave_point([1948, 1872], &[tray], &[], work).expect("must exit tray");
        assert!(!point_in_padded_bounds(no_popup, tray, 0));
        assert!(point_in_padded_bounds(no_popup, work, 0));
    }

    #[test]
    fn tray_click_signal_publishes_anchor_before_marking_started() {
        let signal = TrayClickSignal::default();
        assert!(!signal.is_started());
        assert_eq!(signal.anchor(), None);

        signal.mark_started(Some([2076, 1872]));
        assert!(signal.is_started());
        assert_eq!(signal.anchor(), Some([2076, 1872]));
    }
}
