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

use crate::app_identity::{
    executable_friendly_name, process_aumid, sanitize_app_name, taskbar_group_id,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{RequestId, TrayIconAction, TrayIconInfo};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    ffi::OsStr,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FILETIME, HANDLE, HWND, LPARAM, POINT,
            RECT, WAIT_OBJECT_0,
        },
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
                EnumWindows, FindWindowExW, FindWindowW, GetCursorPos, GetSystemMetrics,
                GetWindowRect, GetWindowThreadProcessId, HWND_MESSAGE, IsWindow, IsWindowVisible,
                SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
                SetCursorPos, SetForegroundWindow,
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
/// Bounded liveness and promoted-tooltip refresh interval while at least one
/// tray icon is actively watched/mapped by a remote client (`NIM_DELETE` and
/// in-place `NIM_MODIFY` text updates do not always touch
/// `HKCU\Control Panel\NotifyIconSettings`).
const WATCHED_POLL_INTERVAL_MS: u32 = 5_000;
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

pub(crate) struct TrayActivation {
    pub icon_id: String,
    pub action: TrayIconAction,
    pub owner_pids: Vec<u32>,
    pub pre_existing_hwnds: Vec<isize>,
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
    Activate {
        connection: u64,
        request_id: RequestId,
        icon_id: String,
        action: TrayIconAction,
    },
    ActivateInternal {
        icon_id: String,
        action: TrayIconAction,
    },
    Shutdown,
}

struct Shared {
    inbox: VecDeque<WorkerCommand>,
    outbox: VecDeque<TrayOutcome>,
    last_icons: Vec<TrayIconInfo>,
    allowed: bool,
    watched_by_conn: HashMap<u64, BTreeSet<String>>,
    live_pids: HashMap<String, u32>,
    live_owner_pids: HashMap<String, Vec<u32>>,
}

pub(crate) struct TrayHost {
    shared: Arc<Mutex<Shared>>,
    wake_event: Option<Arc<OwnedHandle>>,
    reply_event: OwnedHandle,
    worker: Option<JoinHandle<()>>,
    last_allowed: bool,
}

impl TrayHost {
    pub(crate) fn new(initial_allowed: bool) -> Result<Self> {
        let reply_event = create_auto_event()?;
        let wake_event = Arc::new(create_auto_event()?);
        let shared = Arc::new(Mutex::new(Shared {
            inbox: VecDeque::new(),
            outbox: VecDeque::new(),
            last_icons: Vec::new(),
            allowed: initial_allowed,
            watched_by_conn: HashMap::new(),
            live_pids: HashMap::new(),
            live_owner_pids: HashMap::new(),
        }));

        let worker_shared = Arc::clone(&shared);
        let worker_wake = Arc::clone(&wake_event);
        // SAFETY: duplicate event raw value as sendable usize inside OwnedHandle via Duplicate-free Arc?
        // Even simpler: wrap reply_event in a cloneable Arc<SendEvent> or share one Arc!
        let reply_dup = duplicate_or_new_event(&reply_event)?;
        let worker = thread::Builder::new()
            .name("anyremote-tray-observer".into())
            .spawn(move || run_worker(worker_shared, worker_wake, reply_dup, initial_allowed))
            .context("spawn tray observer thread")?;

        Ok(Self {
            shared,
            wake_event: Some(wake_event),
            reply_event,
            worker: Some(worker),
            last_allowed: initial_allowed,
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled() -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared {
                inbox: VecDeque::new(),
                outbox: VecDeque::new(),
                last_icons: Vec::new(),
                allowed: false,
                watched_by_conn: HashMap::new(),
                live_pids: HashMap::new(),
                live_owner_pids: HashMap::new(),
            })),
            wake_event: None,
            reply_event: create_auto_event()?,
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
    ) {
        self.send(WorkerCommand::Activate {
            connection,
            request_id,
            icon_id,
            action,
        });
    }

    pub(crate) fn activate_internal(&self, icon_id: String, action: TrayIconAction) {
        self.send(WorkerCommand::ActivateInternal { icon_id, action });
    }

    pub(crate) fn find_matching_icon(
        &self,
        app_group_id: Option<&str>,
        app_name: Option<&str>,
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
}

impl Drop for TrayHost {
    fn drop(&mut self) {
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
    rect: RECT,
    is_promoted: Option<u32>,
    owner_pids: Vec<u32>,
    probe: LiveTrayProbe,
    initial_tip: Option<String>,
}

struct WorkerState {
    session_id: u32,
    allowed: bool,
    connected: BTreeSet<u64>,
    watched_by_conn: HashMap<u64, BTreeSet<String>>,
    /// Original `IsPromoted` value before AnyRemote promoted an opted-in icon.
    original_promoted: HashMap<String, Option<u32>>,
    /// Temporarily promoted icons awaiting delayed `IsPromoted` restoration
    /// after a context-menu click so Explorer does not rearrange `Shell_TrayWnd`
    /// while the remote application is opening its popup menu.
    deferred_unpromote: HashMap<String, (Option<u32>, Instant)>,
    friendly_name_cache: HashMap<String, Option<String>>,
    /// Last verified `(hwnd, uid)` per non-GUID `icon_id` so full rescans probe
    /// the live HWND first instead of fanning out across every `HWND_MESSAGE`.
    known_hwnds: HashMap<String, (isize, u32)>,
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
        let stale: Vec<String> = self
            .original_promoted
            .keys()
            .filter(|id| !desired.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some(orig) = self.original_promoted.remove(&id) {
                let _ = write_is_promoted(&id, orig);
            }
        }
        for id in desired {
            if self.original_promoted.contains_key(&id) {
                self.deferred_unpromote.remove(&id);
                continue;
            }
            if let Some((orig, _)) = self.deferred_unpromote.remove(&id) {
                self.original_promoted.insert(id, orig);
                continue;
            }
            if let Ok(current) = read_is_promoted(&id)
                && current != Some(1)
                && write_is_promoted(&id, Some(1)).is_ok()
            {
                self.original_promoted.insert(id, current);
            }
        }
    }

    fn flush_deferred_unpromotions(&mut self, now: Instant) {
        let watched = self.active_watch_union();
        let due: Vec<String> = self
            .deferred_unpromote
            .iter()
            .filter(|(_, (_, deadline))| now >= *deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if let Some((orig, _)) = self.deferred_unpromote.remove(&id)
                && !watched.contains(&id)
                && !self.original_promoted.contains_key(&id)
            {
                let _ = write_is_promoted(&id, orig);
            }
        }
    }

    fn next_deferred_unpromote(&self) -> Option<Instant> {
        self.deferred_unpromote
            .values()
            .map(|(_, deadline)| *deadline)
            .min()
    }

    fn restore_all_promotions(&mut self) {
        for (id, orig) in std::mem::take(&mut self.original_promoted) {
            let _ = write_is_promoted(&id, orig);
        }
        for (id, (orig, _)) in std::mem::take(&mut self.deferred_unpromote) {
            let _ = write_is_promoted(&id, orig);
        }
    }

    fn scan(&mut self, include_uia_tooltips: bool) -> Vec<LiveIcon> {
        let live = scan_live_icons(
            self.session_id,
            include_uia_tooltips.then_some(self.uia.as_ref()).flatten(),
            &mut self.friendly_name_cache,
            &mut self.known_hwnds,
        );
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
            let live_rect = match icon.probe {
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
            };
            let Some(rect) = live_rect else {
                self.known_hwnds.remove(&icon.info.icon_id);
                continue;
            };
            icon.rect = rect;
            if need_uia && icon.is_promoted == Some(1) && is_distinct_tray_rect(rect, chevron) {
                let cx = (rect.left + rect.right) / 2;
                let cy = (rect.top + rect.bottom) / 2;
                let uia_tip = uia_tooltips
                    .iter()
                    .find(|(r, _)| cx >= r.left && cx < r.right && cy >= r.top && cy < r.bottom)
                    .and_then(|(_, raw)| clean_uia_tooltip(raw, icon.initial_tip.as_deref()));
                icon.info.title = uia_tip
                    .or_else(|| icon.initial_tip.clone())
                    .or_else(|| icon.info.app_name.clone())
                    .unwrap_or_else(|| format!("托盘图标 {}", icon.info.icon_id));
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
        self.known_live = next.clone();
        next
    }

    fn activate_icon(&mut self, icon_id: &str, action: TrayIconAction) -> Result<TrayActivation> {
        ensure!(
            self.allowed,
            "remote session does not currently allow tray interaction"
        );
        let temp_promoted = if !self.original_promoted.contains_key(icon_id) {
            if let Some((orig, _)) = self.deferred_unpromote.remove(icon_id) {
                Some(orig)
            } else {
                let cur = read_is_promoted(icon_id)?;
                if cur != Some(1) {
                    write_is_promoted(icon_id, Some(1))?;
                    Some(cur)
                } else {
                    None
                }
            }
        } else {
            None
        };

        let result = (|| -> Result<TrayActivation> {
            // Wait up to 400ms if we just promoted the icon onto Shell_TrayWnd,
            // ensuring Shell_NotifyIconGetRect no longer points at the overflow
            // chevron before injecting mouse input.
            let chevron = explorer_chevron_rect();
            let deadline = Instant::now()
                + Duration::from_millis(if temp_promoted.is_some() { 400 } else { 120 });
            let live = loop {
                let icons = self.scan(false);
                if let Some(found) = icons.into_iter().find(|i| i.info.icon_id == icon_id) {
                    if is_distinct_tray_rect(found.rect, chevron) || Instant::now() >= deadline {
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
            let click_rect = self
                .uia
                .as_ref()
                .and_then(|uia| find_uia_tray_button_rect(uia, live.rect))
                .unwrap_or(live.rect);

            let pre_existing_hwnds = if matches!(action, TrayIconAction::ContextClick) {
                snapshot_visible_top_level_hwnds()
            } else {
                Vec::new()
            };

            match action {
                TrayIconAction::PrimaryClick => {
                    if let Some(uia) = &self.uia
                        && invoke_tray_button_via_uia(uia, click_rect)
                    {
                        return Ok(TrayActivation {
                            icon_id: icon_id.to_owned(),
                            action,
                            owner_pids: live.owner_pids,
                            pre_existing_hwnds,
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
            }
            Ok(TrayActivation {
                icon_id: icon_id.to_owned(),
                action,
                owner_pids: live.owner_pids,
                pre_existing_hwnds,
            })
        })();

        if let Some(orig) = temp_promoted {
            if matches!(action, TrayIconAction::ContextClick) && result.is_ok() {
                self.deferred_unpromote.insert(
                    icon_id.to_owned(),
                    (orig, Instant::now() + Duration::from_millis(1_200)),
                );
            } else {
                let _ = write_is_promoted(icon_id, orig);
            }
        }
        result
    }
}

fn run_worker(
    shared: Arc<Mutex<Shared>>,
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
        original_promoted: HashMap::new(),
        deferred_unpromote: HashMap::new(),
        friendly_name_cache: HashMap::new(),
        known_hwnds: HashMap::new(),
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
                    need_scan = true;
                }
                WorkerCommand::Disconnect(conn) => {
                    state.connected.remove(&conn);
                    if state.watched_by_conn.remove(&conn).is_some() {
                        state.reconcile_promotions();
                    }
                    if state.connected.is_empty() {
                        pending_activity_at = None;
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
                    let delta =
                        diff_tray_icons_for_broadcast(state.last_published.as_deref(), &icons);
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
                WorkerCommand::Activate {
                    connection,
                    request_id,
                    icon_id,
                    action,
                } => {
                    let res = state.activate_icon(&icon_id, action);
                    // Deliver `Activated` immediately instead of stalling the
                    // runtime behind a post-click full tray + UIA rescan.
                    push_outcomes(
                        vec![TrayOutcome::Activated {
                            connection,
                            request_id,
                            result: res,
                        }],
                        None,
                        &state.known_live,
                    );
                    if !state.connected.is_empty() && state.allowed {
                        pending_activity_at.get_or_insert(Instant::now() + ACTIVITY_DEBOUNCE);
                    }
                }
                WorkerCommand::ActivateInternal { icon_id, action } => {
                    let _ = state.activate_icon(&icon_id, action);
                    need_scan = true;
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
            if let Some(delta_icons) =
                diff_tray_icons_for_broadcast(state.last_published.as_deref(), &icons)
            {
                state.last_published = Some(icons);
                outcomes.push(TrayOutcome::Changed { icons: delta_icons });
            }
        }
        push_outcomes(outcomes, state.last_published.as_deref(), &state.known_live);

        {
            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.inbox.is_empty() {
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
            let poll_ms = if has_watched {
                WATCHED_POLL_INTERVAL_MS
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
                if let Some(delta_icons) =
                    diff_tray_icons_for_broadcast(state.last_published.as_deref(), &icons)
                {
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
            if let Some(delta_icons) =
                diff_tray_icons_for_broadcast(state.last_published.as_deref(), &icons)
            {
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

fn diff_tray_icons_for_broadcast(
    previous: Option<&[TrayIconInfo]>,
    current: &[TrayIconInfo],
) -> Option<Vec<TrayIconInfo>> {
    if previous == Some(current) {
        return None;
    }
    let Some(prev) = previous else {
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
            if let Some(cur_png) = icon.icon_png.as_deref()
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

        // Match promoted UIA tooltip by overlapping tray button center when promoted.
        let uia_tip = if is_promoted == Some(1) && is_distinct_tray_rect(rect, chevron) {
            let cx = (rect.left + rect.right) / 2;
            let cy = (rect.top + rect.bottom) / 2;
            uia_tooltips
                .iter()
                .find(|(r, _)| cx >= r.left && cx < r.right && cy >= r.top && cy < r.bottom)
                .and_then(|(_, raw)| clean_uia_tooltip(raw, initial_tip.as_deref()))
        } else {
            None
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

        let candidate = LiveIcon {
            info: TrayIconInfo {
                icon_id: key_name,
                title,
                app_name,
                app_group_id,
                process_id,
                icon_png,
                icon_png_unchanged: false,
            },
            rect,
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

fn find_uia_tray_button_rect(uia: &IUIAutomation, target_rect: RECT) -> Option<RECT> {
    let cx = (target_rect.left + target_rect.right) / 2;
    let cy = (target_rect.top + target_rect.bottom) / 2;
    read_promoted_tray_tooltips(uia)
        .into_iter()
        .find_map(|(r, _)| point_in_rect(cx, cy, r).then_some(r))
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

    // SAFETY: activate Shell_TrayWnd so any context menu or activated window receives foreground permission.
    unsafe {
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
}
