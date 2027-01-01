//! Event-driven hot-refresh watcher for the installed application catalog.
//!
//! Keeps the in-memory `Installed` snapshot fresh across application installs,
//! updates, and uninstalls without polling timers or blocking the host actor:
//! - Watches user & common Start Menu `Programs` trees (`FindFirstChangeNotificationW`).
//! - Watches HKCU & HKLM `App Paths` keys (`RegNotifyChangeKeyValue`) with
//!   zero-polling parent-key auto-upgrade when a per-user key is created later.
//! - Watches the per-user AppModel packaged-apps repository key for MSIX/Store installs.

use super::{Installed, shortcuts};
use crate::{applications::Launcher, native};
use anyhow::Result;
use anyremote_session::LauncherInfo;
use std::{
    collections::HashSet,
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
            FindFirstChangeNotificationW, FindNextChangeNotification,
        },
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, KEY_WOW64_32KEY,
                KEY_WOW64_64KEY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
                REG_NOTIFY_FILTER, REG_SAM_FLAGS, RegCloseKey, RegNotifyChangeKeyValue,
                RegOpenKeyExW,
            },
            Threading::{
                CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

const QUIET_SETTLE: Duration = Duration::from_millis(500);
const MAX_COALESCE: Duration = Duration::from_millis(2_000);
const DEGRADED_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

const DIR_FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
    FILE_NOTIFY_CHANGE_FILE_NAME.0
        | FILE_NOTIFY_CHANGE_DIR_NAME.0
        | FILE_NOTIFY_CHANGE_LAST_WRITE.0,
);
const REG_SUBTREE_FILTER: REG_NOTIFY_FILTER =
    REG_NOTIFY_FILTER(REG_NOTIFY_CHANGE_NAME.0 | REG_NOTIFY_CHANGE_LAST_SET.0);

struct EventHandle(HANDLE);
// SAFETY: Windows event handles have no thread affinity and are uniquely owned here.
unsafe impl Send for EventHandle {}
// SAFETY: `SetEvent` and `WaitFor*` on event handles are thread-safe.
unsafe impl Sync for EventHandle {}
impl EventHandle {
    fn new(manual_reset: bool) -> Result<Self> {
        // SAFETY: creates a private unnamed event handle owned by this wrapper.
        let handle = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null())? };
        Ok(Self(handle))
    }

    fn set(&self) {
        // SAFETY: `self.0` is a live owned event handle.
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}
impl Drop for EventHandle {
    fn drop(&mut self) {
        // SAFETY: uniquely owned event handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct DirWatchHandle(HANDLE);
impl Drop for DirWatchHandle {
    fn drop(&mut self) {
        // SAFETY: directory change notification handles MUST be closed via
        // `FindCloseChangeNotification`, never `CloseHandle`.
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

struct RegKeyHandle(HKEY);
impl Drop for RegKeyHandle {
    fn drop(&mut self) {
        // SAFETY: uniquely owned non-predefined handle returned by `RegOpenKeyExW`.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[derive(Clone)]
pub(super) enum WatchSpec {
    Directory {
        target: PathBuf,
    },
    Registry {
        root: isize,
        subkey: String,
        parent_subkey: Option<String>,
        view: u32,
        subtree: bool,
        filter: u32,
    },
}

enum WatchSlot {
    Directory {
        target: PathBuf,
        parent_fallback: bool,
        handle: DirWatchHandle,
    },
    Registry {
        root: HKEY,
        subkey: Vec<u16>,
        parent_subkey: Option<Vec<u16>>,
        view: REG_SAM_FLAGS,
        subtree: bool,
        filter: REG_NOTIFY_FILTER,
        parent_fallback: bool,
        key: RegKeyHandle,
        event: EventHandle,
    },
}

fn wide_os(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn open_dir_watch(
    path: &Path,
    subtree: bool,
    filter: FILE_NOTIFY_CHANGE,
) -> Option<DirWatchHandle> {
    let w = wide_os(path.as_os_str());
    // SAFETY: valid NUL-terminated UTF-16 path; returned handle owned by `DirWatchHandle`.
    let handle =
        unsafe { FindFirstChangeNotificationW(PCWSTR(w.as_ptr()), subtree, filter) }.ok()?;
    Some(DirWatchHandle(handle))
}

fn open_reg_key(root: HKEY, subkey: &[u16], view: REG_SAM_FLAGS) -> Result<RegKeyHandle, u32> {
    let mut key = HKEY::default();
    // SAFETY: NUL-terminated UTF-16 subkey; handle owned by `RegKeyHandle` on success.
    let status = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_NOTIFY | view,
            &mut key,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(RegKeyHandle(key))
    } else {
        Err(status.0)
    }
}

fn arm_reg_watch(
    key: HKEY,
    subtree: bool,
    filter: REG_NOTIFY_FILTER,
    event: HANDLE,
) -> Result<(), u32> {
    // SAFETY: called exclusively on the persistent watcher thread that owns `key`
    // and outlives every wait on `event`.
    let status = unsafe { RegNotifyChangeKeyValue(key, subtree, filter, Some(event), true) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(status.0)
    }
}

impl WatchSlot {
    fn open(spec: WatchSpec) -> Result<Option<Self>, ()> {
        match spec {
            WatchSpec::Directory { target } => {
                if let Some(handle) = open_dir_watch(&target, true, DIR_FILTER) {
                    return Ok(Some(Self::Directory {
                        target,
                        parent_fallback: false,
                        handle,
                    }));
                }
                if let Some(parent) = target.parent()
                    && let Some(handle) = open_dir_watch(parent, false, FILE_NOTIFY_CHANGE_DIR_NAME)
                {
                    return Ok(Some(Self::Directory {
                        target,
                        parent_fallback: true,
                        handle,
                    }));
                }
                Err(())
            }
            WatchSpec::Registry {
                root,
                subkey,
                parent_subkey,
                view,
                subtree,
                filter,
            } => {
                let root = HKEY(root as *mut _);
                let view = REG_SAM_FLAGS(view);
                let filter = REG_NOTIFY_FILTER(filter);
                let subkey_w = wide_str(&subkey);
                let parent_w = parent_subkey.as_deref().map(wide_str);
                let Ok(event) = EventHandle::new(false) else {
                    return Err(());
                };

                match open_reg_key(root, &subkey_w, view) {
                    Ok(key) => {
                        if arm_reg_watch(key.0, subtree, filter, event.0).is_ok() {
                            return Ok(Some(Self::Registry {
                                root,
                                subkey: subkey_w,
                                parent_subkey: parent_w,
                                view,
                                subtree,
                                filter,
                                parent_fallback: false,
                                key,
                                event,
                            }));
                        }
                        Err(())
                    }
                    Err(code) if code == ERROR_FILE_NOT_FOUND.0 => {
                        let Some(ref parent) = parent_w else {
                            // Optional key with no parent fallback (e.g. WOW64 32-bit key
                            // absent on system): cleanly skip without marking degraded.
                            return Ok(None);
                        };
                        let Ok(key) = open_reg_key(root, parent, view) else {
                            return Err(());
                        };
                        if arm_reg_watch(key.0, false, REG_NOTIFY_CHANGE_NAME, event.0).is_ok() {
                            Ok(Some(Self::Registry {
                                root,
                                subkey: subkey_w,
                                parent_subkey: parent_w,
                                view,
                                subtree,
                                filter,
                                parent_fallback: true,
                                key,
                                event,
                            }))
                        } else {
                            Err(())
                        }
                    }
                    Err(_) => Err(()),
                }
            }
        }
    }

    fn wait_handle(&self) -> HANDLE {
        match self {
            Self::Directory { handle, .. } => handle.0,
            Self::Registry { event, .. } => event.0,
        }
    }

    /// Re-arms ONLY a slot whose kernel handle has already signaled.
    /// Returns `true` if the slot stays active, or `false` if it must be dropped.
    fn rearm(&mut self) -> bool {
        match self {
            Self::Directory {
                target,
                parent_fallback,
                handle,
            } => {
                // SAFETY: `handle.0` was returned by `FindFirstChangeNotificationW` and signaled.
                if unsafe { FindNextChangeNotification(handle.0) }.is_ok() {
                    return true;
                }
                if !*parent_fallback
                    && let Some(parent) = target.parent()
                    && let Some(fallback) =
                        open_dir_watch(parent, false, FILE_NOTIFY_CHANGE_DIR_NAME)
                {
                    *handle = fallback;
                    *parent_fallback = true;
                    return true;
                }
                false
            }
            Self::Registry {
                root,
                parent_subkey,
                view,
                subtree,
                filter,
                parent_fallback,
                key,
                event,
                ..
            } => {
                let (arm_subtree, arm_filter) = if *parent_fallback {
                    (false, REG_NOTIFY_CHANGE_NAME)
                } else {
                    (*subtree, *filter)
                };
                if arm_reg_watch(key.0, arm_subtree, arm_filter, event.0).is_ok() {
                    return true;
                }
                // Key deleted (e.g. `App Paths` removed): downgrade cleanly to parent watch.
                if !*parent_fallback
                    && let Some(parent) = parent_subkey.as_deref()
                    && let Ok(parent_key) = open_reg_key(*root, parent, *view)
                    && arm_reg_watch(parent_key.0, false, REG_NOTIFY_CHANGE_NAME, event.0).is_ok()
                {
                    *key = parent_key;
                    *parent_fallback = true;
                    return true;
                }
                false
            }
        }
    }

    /// Upgrades a parent fallback watch in-place once the target directory or
    /// registry subkey exists, BEFORE starting a scan so concurrent installer
    /// writes inside the newly created target are never missed.
    fn try_upgrade(&mut self) {
        match self {
            Self::Directory {
                target,
                parent_fallback,
                handle,
            } if *parent_fallback => {
                if let Some(direct) = open_dir_watch(target, true, DIR_FILTER) {
                    *handle = direct;
                    *parent_fallback = false;
                }
            }
            Self::Registry {
                root,
                subkey,
                view,
                subtree,
                filter,
                parent_fallback,
                key,
                event,
                ..
            } if *parent_fallback => {
                if let Ok(direct_key) = open_reg_key(*root, subkey, *view) {
                    // Allocate a fresh event so the old parent key's pending
                    // `RegNotifyChangeKeyValue` signal (triggered when `key` drops)
                    // cannot spuriously fire the upgraded watch handle.
                    if let Ok(fresh_event) = EventHandle::new(false)
                        && arm_reg_watch(direct_key.0, *subtree, *filter, fresh_event.0).is_ok()
                    {
                        *key = direct_key;
                        *event = fresh_event;
                        *parent_fallback = false;
                    }
                }
            }
            _ => {}
        }
    }
}

fn default_watch_specs() -> Vec<WatchSpec> {
    let mut specs = Vec::new();
    for dir in shortcuts::known_start_menu_dirs().into_iter().flatten() {
        specs.push(WatchSpec::Directory { target: dir });
    }
    specs.push(WatchSpec::Registry {
        root: HKEY_CURRENT_USER.0 as isize,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\App Paths".into(),
        parent_subkey: Some(r"Software\Microsoft\Windows\CurrentVersion".into()),
        view: 0,
        subtree: true,
        filter: REG_SUBTREE_FILTER.0,
    });
    for view in [KEY_WOW64_64KEY.0, KEY_WOW64_32KEY.0] {
        specs.push(WatchSpec::Registry {
            root: HKEY_LOCAL_MACHINE.0 as isize,
            subkey: r"Software\Microsoft\Windows\CurrentVersion\App Paths".into(),
            parent_subkey: None,
            view,
            subtree: true,
            filter: REG_SUBTREE_FILTER.0,
        });
    }
    specs.push(WatchSpec::Registry {
        root: HKEY_CURRENT_USER.0 as isize,
        subkey: r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages".into(),
        parent_subkey: None,
        view: 0,
        subtree: false,
        filter: REG_NOTIFY_CHANGE_NAME.0,
    });
    specs
}

type ScanFn = Box<dyn Fn(&Arc<AtomicBool>) -> Result<Option<Installed>> + Send>;
type WakeFn = Box<dyn Fn() + Send>;

struct WatchLoopConfig {
    specs: Vec<WatchSpec>,
    quiet_settle: Duration,
    max_coalesce: Duration,
    scan: ScanFn,
    wake: WakeFn,
    shutdown: Arc<EventHandle>,
    manual_refresh: Arc<EventHandle>,
    cancel: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Installed>>>,
    ready: Arc<AtomicBool>,
    degraded: Arc<AtomicBool>,
    armed_tx: Option<mpsc::SyncSender<()>>,
    #[cfg(test)]
    refresh_count: Arc<std::sync::atomic::AtomicU64>,
}

fn drain_and_rearm_signaled(
    slots: &mut Vec<WatchSlot>,
    primary_idx: Option<usize>,
    degraded: &AtomicBool,
) {
    let mut keep = vec![true; slots.len()];
    for (idx, slot) in slots.iter_mut().enumerate() {
        let signaled = primary_idx == Some(idx)
            // SAFETY: non-blocking poll of an owned waitable watch handle.
            || unsafe { WaitForSingleObject(slot.wait_handle(), 0) } == WAIT_OBJECT_0;
        if signaled && !slot.rearm() {
            keep[idx] = false;
            degraded.store(true, Ordering::Release);
        }
    }
    let mut idx = 0;
    slots.retain(|_| {
        let alive = keep[idx];
        idx += 1;
        alive
    });
}

fn run_watch_loop(mut cfg: WatchLoopConfig) {
    let mut slots = Vec::with_capacity(cfg.specs.len());
    for spec in std::mem::take(&mut cfg.specs) {
        match WatchSlot::open(spec) {
            Ok(Some(slot)) => slots.push(slot),
            Ok(None) => {}
            Err(()) => cfg.degraded.store(true, Ordering::Release),
        }
    }
    if slots.is_empty() {
        cfg.degraded.store(true, Ordering::Release);
    }
    if let Some(tx) = cfg.armed_tx.take() {
        let _ = tx.send(());
    }

    let mut handles = Vec::with_capacity(slots.len() + 2);
    loop {
        if cfg.cancel.load(Ordering::Acquire) {
            break;
        }
        handles.clear();
        handles.push(cfg.shutdown.0);
        handles.push(cfg.manual_refresh.0);
        handles.extend(slots.iter().map(WatchSlot::wait_handle));

        // SAFETY: all handles in `handles` stay live for the entire wait (`<= 64`).
        let status = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        let offset = status.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        if offset == 0 || offset >= handles.len() {
            break;
        }

        let is_manual = offset == 1;
        let primary_slot = (!is_manual).then_some(offset - 2);
        drain_and_rearm_signaled(&mut slots, primary_slot, &cfg.degraded);

        // Coalesce bursty installer writes with a 2-stage bounded settle window
        // (quiet settle capped by max burst duration). Manual degraded refreshes
        // execute immediately without extra delay.
        if !is_manual && !cfg.quiet_settle.is_zero() {
            let now = Instant::now();
            let burst_deadline = now + cfg.max_coalesce;
            let mut quiet_deadline = (now + cfg.quiet_settle).min(burst_deadline);
            loop {
                if cfg.cancel.load(Ordering::Acquire) {
                    return;
                }
                let remaining = quiet_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                handles.clear();
                handles.push(cfg.shutdown.0);
                handles.push(cfg.manual_refresh.0);
                handles.extend(slots.iter().map(WatchSlot::wait_handle));

                let wait_ms = remaining.as_millis().min(u128::from(u32::MAX - 1)) as u32;
                // SAFETY: all handles in `handles` stay live for the bounded wait.
                let wait = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
                if wait == WAIT_TIMEOUT {
                    break;
                }
                let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
                if idx == 0 || idx >= handles.len() {
                    return;
                }
                let extra_slot = (idx >= 2).then_some(idx - 2);
                drain_and_rearm_signaled(&mut slots, extra_slot, &cfg.degraded);
                quiet_deadline = (Instant::now() + cfg.quiet_settle).min(burst_deadline);
            }
        }

        if cfg.cancel.load(Ordering::Acquire) {
            break;
        }
        // Upgrade any parent fallback watches BEFORE scanning so installer writes
        // arriving mid-scan into a newly created target are captured cleanly.
        for slot in &mut slots {
            slot.try_upgrade();
        }
        match (cfg.scan)(&cfg.cancel) {
            Ok(Some(fresh)) => {
                if cfg.cancel.load(Ordering::Acquire) {
                    break;
                }
                *cfg.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh);
                cfg.ready.store(true, Ordering::Release);
                #[cfg(test)]
                cfg.refresh_count.fetch_add(1, Ordering::AcqRel);
                (cfg.wake)();
            }
            Ok(None) => break,
            Err(error) => {
                crate::diagnostic!("installed application hot-refresh failed: {error:#}");
            }
        }
    }
}

/// Live installed-application catalog backed by a lock-free main-thread
/// snapshot and an event-driven background watcher thread.
pub(in crate::applications) struct InstalledInventory {
    snapshot: Installed,
    latest: Arc<Mutex<Option<Installed>>>,
    ready: Arc<AtomicBool>,
    degraded: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    shutdown: Arc<EventHandle>,
    manual_refresh: Arc<EventHandle>,
    last_manual_refresh: Option<Instant>,
    #[cfg(test)]
    refresh_count: Arc<std::sync::atomic::AtomicU64>,
    watcher: Option<JoinHandle<()>>,
}

impl InstalledInventory {
    pub(in crate::applications) fn new(
        reserved: HashSet<String>,
        wake_thread: u32,
        wake_message: u32,
    ) -> Result<Self> {
        let initial = Installed::discover(reserved.iter().map(String::as_str))?;
        let scan_reserved = reserved;
        Self::start_with(
            initial,
            default_watch_specs(),
            QUIET_SETTLE,
            MAX_COALESCE,
            Box::new(move |cancel| {
                Installed::discover_cancellable(scan_reserved.clone(), Arc::clone(cancel))
            }),
            Box::new(move || {
                if wake_thread != 0 {
                    native::wake_thread(wake_thread, wake_message);
                }
            }),
        )
    }

    fn start_with(
        initial: Installed,
        specs: Vec<WatchSpec>,
        quiet_settle: Duration,
        max_coalesce: Duration,
        scan: ScanFn,
        wake: WakeFn,
    ) -> Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));
        let degraded = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(EventHandle::new(true)?);
        let manual_refresh = Arc::new(EventHandle::new(false)?);
        let (armed_tx, armed_rx) = mpsc::sync_channel(1);
        #[cfg(test)]
        let refresh_count = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let config = WatchLoopConfig {
            specs,
            quiet_settle,
            max_coalesce,
            scan,
            wake,
            shutdown: Arc::clone(&shutdown),
            manual_refresh: Arc::clone(&manual_refresh),
            cancel: Arc::clone(&cancel),
            latest: Arc::clone(&latest),
            ready: Arc::clone(&ready),
            degraded: Arc::clone(&degraded),
            armed_tx: Some(armed_tx),
            #[cfg(test)]
            refresh_count: Arc::clone(&refresh_count),
        };
        let watcher = std::thread::Builder::new()
            .name("installed-applications-watch".into())
            .spawn(move || run_watch_loop(config))?;
        // Wait until all kernel change-notification handles are opened and armed
        // on the watcher thread so immediate post-start writes are never missed.
        let _ = armed_rx.recv();

        Ok(Self {
            snapshot: initial,
            latest,
            ready,
            degraded,
            cancel,
            shutdown,
            manual_refresh,
            last_manual_refresh: None,
            #[cfg(test)]
            refresh_count,
            watcher: Some(watcher),
        })
    }

    /// Atomically installs any freshly discovered snapshot produced by the
    /// background watcher thread. Lock-free on the common no-change path.
    pub(in crate::applications) fn sync(&mut self) -> bool {
        if !self.ready.swap(false, Ordering::AcqRel) {
            return false;
        }
        let next = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(fresh) = next {
            self.snapshot = fresh;
            true
        } else {
            false
        }
    }

    /// If any kernel watch failed unexpectedly, rate-limits a non-blocking
    /// background refresh on search requests without stalling the actor thread.
    pub(in crate::applications) fn maybe_request_degraded_refresh(&mut self) {
        if !self.degraded.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if self
            .last_manual_refresh
            .is_some_and(|prev| now.saturating_duration_since(prev) < DEGRADED_REFRESH_COOLDOWN)
        {
            return;
        }
        self.last_manual_refresh = Some(now);
        self.manual_refresh.set();
    }

    pub(in crate::applications) fn search(&self, query: &str) -> (Vec<LauncherInfo>, bool) {
        self.snapshot.search(query)
    }

    pub(in crate::applications) fn get(&self, id: &str) -> Option<&Launcher> {
        self.snapshot.get(id)
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        initial: Installed,
        specs: Vec<WatchSpec>,
        quiet_settle: Duration,
        max_coalesce: Duration,
        scan: ScanFn,
        wake: WakeFn,
    ) -> Result<Self> {
        Self::start_with(initial, specs, quiet_settle, max_coalesce, scan, wake)
    }

    #[cfg(test)]
    pub(super) fn refresh_count(&self) -> u64 {
        self.refresh_count.load(Ordering::Acquire)
    }
}

impl Drop for InstalledInventory {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.shutdown.set();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}
