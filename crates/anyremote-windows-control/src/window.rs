//! One identity registry shared by observation and native control.

use crate::{Error, geometry::Rect, watch::Observer};
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_INVALID_WINDOW_HANDLE,
            FILETIME, GetLastError, HANDLE, HWND, LPARAM, SetLastError, WAIT_OBJECT_0,
            WAIT_TIMEOUT, WIN32_ERROR, WPARAM,
        },
        System::{
            StationsAndDesktops::*,
            Threading::{
                CreateEventW, CreateMutexW, GetCurrentThreadId, GetProcessTimes, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SetEvent,
                WaitForSingleObject,
            },
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                SetThreadDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
const MAX_TRACKED_WINDOWS: usize = 4096;

/// An opaque window lifetime, unique across trackers in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(u64);

impl WindowId {
    /// Numeric identity for correlation; it cannot reconstruct a control target.
    pub fn value(self) -> u64 {
        self.0
    }
}

fn next_id() -> Result<u64, Error> {
    #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
    NEXT_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map_err(|_| Error::ObservationLost)
}

/// A freshly validated snapshot. Coordinates use physical screen pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSnapshot {
    /// Lifetime identity; reusing an HWND never restores an old identity.
    pub id: WindowId,
    /// Native handle for interoperability, not an independent control token.
    pub hwnd: HWND,
    /// Source process identifier, backed by the retained process handle.
    pub pid: u32,
    /// Native UI thread identifier.
    pub thread_id: u32,
    /// Explicit native owner, if present; this does not decide APP membership.
    pub owner: Option<HWND>,
    /// Outer rectangle in physical screen coordinates.
    pub window: Rect,
    /// Client rectangle in physical screen coordinates.
    pub client: Rect,
    /// Native window DPI.
    pub dpi: u32,
    /// Native visibility, independent of occlusion by other windows.
    pub visible: bool,
    /// Whether Windows permits interaction with the window.
    pub enabled: bool,
    /// Whether the window is minimized.
    pub minimized: bool,
    /// Whether the window is maximized.
    pub maximized: bool,
    /// Whether this exact top-level window is foreground.
    pub foreground: bool,
    /// Tracker change sequence when this snapshot was produced.
    pub revision: u64,
    /// Sequence of observed screen-position changes.
    pub position_revision: u64,
    /// Sequence of observed size, client-inset or DPI changes.
    /// Use `input_revision` as well: intervening native events may occur between snapshots.
    pub layout_revision: u64,
    /// Input invalidation sequence, including every delivered relevant native event.
    /// Unlike a rectangle comparison, this rejects an observed A-to-B-to-A change.
    /// Capture ownership changes only wake the tracker; input checks ownership live.
    pub input_revision: u64,
}

impl WindowSnapshot {
    /// Whether two observations agree on lifetime and observed image layout.
    /// Pure translation does not change layout. This does not prove image freshness:
    /// input must separately compare `input_revision` to reject intervening events.
    pub fn layout_matches(&self, other: &Self) -> bool {
        self.id == other.id
            && self.layout_revision == other.layout_revision
            && Shape::from(self) == Shape::from(other)
    }

    pub(crate) fn same_captured_placement(&self, other: &Self, allow_return: bool) -> bool {
        let eligible =
            |s: &Self| s.foreground && s.visible && s.enabled && !s.minimized && !s.maximized;
        eligible(self)
            && eligible(other)
            && self.hwnd == other.hwnd
            && self.pid == other.pid
            && self.thread_id == other.thread_id
            && self.owner == other.owner
            && self.layout_matches(other)
            && self.window == other.window
            && self.client == other.client
            && (self.position_revision == other.position_revision
                || allow_return
                    && other
                        .position_revision
                        .checked_sub(self.position_revision)
                        .is_some_and(|steps| steps >= 2))
            && self.input_revision < other.input_revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Shape {
    size: (u32, u32),
    client_size: (u32, u32),
    inset: (i64, i64),
    dpi: u32,
}

impl From<&WindowSnapshot> for Shape {
    fn from(value: &WindowSnapshot) -> Self {
        Self {
            size: (value.window.width(), value.window.height()),
            client_size: (value.client.width(), value.client.height()),
            inset: (
                i64::from(value.client.left) - i64::from(value.window.left),
                i64::from(value.client.top) - i64::from(value.window.top),
            ),
            dpi: value.dpi,
        }
    }
}

pub(crate) struct OwnedHandle(pub(crate) HANDLE);

// SAFETY: This owns a kernel handle; querying/waiting and closing do not require
// thread affinity, and ownership ensures CloseHandle runs exactly once.
unsafe impl Send for OwnedHandle {}
// SAFETY: All operations sharing this immutable handle are native read/wait calls.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: The handle is owned by this wrapper and is no longer borrowed.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub(crate) struct Desktop(pub(crate) HDESK);

// SAFETY: Desktop handles support use from other threads. Only the new observer
// thread attaches itself; the Arc is kept until that thread has exited.
unsafe impl Send for Desktop {}
// SAFETY: Sharing only reads/enumerates the desktop; it never changes another thread.
unsafe impl Sync for Desktop {}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: The opened desktop is owned, and the observer has exited first.
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}

pub(crate) struct Observation {
    capture_floor: u64,
    pub(crate) revision: u64,
    pub(crate) closed: bool,
    pub(crate) lost: bool,
    windows: HashMap<usize, Registration>,
}

struct Registration {
    lease: Weak<Lease>,
    events: Arc<AtomicU64>,
    // Latest input stamp that was neither a root location hint nor a measured translation.
    location_floor: u64,
}

impl Registration {
    fn only_location_events(
        &self,
        from: u64,
        through: u64,
        capture_floor: u64,
    ) -> Result<bool, Error> {
        if self.events.load(Ordering::Acquire) != through {
            return Err(Error::StateChanged);
        }
        Ok(from < through && self.location_floor.max(capture_floor) <= from)
    }
}

impl Observation {
    pub(crate) fn active_tracked_keys(&self) -> std::collections::HashSet<usize> {
        self.windows
            .iter()
            .filter_map(|(&key, entry)| (entry.lease.strong_count() > 0).then_some(key))
            .collect()
    }

    fn record_sample(
        &mut self,
        snapshot: &mut WindowSnapshot,
        previous: Option<&WindowSnapshot>,
        events: &AtomicU64,
    ) -> Result<bool, Error> {
        let mut moved = false;
        let mut other_change = false;
        if let Some(previous) = previous {
            snapshot.position_revision = previous.position_revision;
            snapshot.layout_revision = previous.layout_revision;
            if (
                snapshot.window.left,
                snapshot.window.top,
                snapshot.client.left,
                snapshot.client.top,
            ) != (
                previous.window.left,
                previous.window.top,
                previous.client.left,
                previous.client.top,
            ) {
                snapshot.position_revision = snapshot
                    .position_revision
                    .checked_add(1)
                    .ok_or(Error::ObservationLost)?;
                moved = true;
            }
            if Shape::from(&*snapshot) != Shape::from(previous) {
                snapshot.layout_revision = snapshot
                    .layout_revision
                    .checked_add(1)
                    .ok_or(Error::ObservationLost)?;
                other_change = true;
            }
            other_change |= (
                snapshot.visible,
                snapshot.enabled,
                snapshot.minimized,
                snapshot.maximized,
                snapshot.foreground,
                snapshot.owner,
            ) != (
                previous.visible,
                previous.enabled,
                previous.minimized,
                previous.maximized,
                previous.foreground,
                previous.owner,
            );
        }
        if moved || other_change {
            self.revision = self.revision.checked_add(1).ok_or(Error::ObservationLost)?;
            events.store(self.revision, Ordering::Release);
            let revision = self.revision;
            if other_change && let Some(entry) = self.windows.get_mut(&(snapshot.hwnd.0 as usize)) {
                entry.location_floor = revision;
            }
        }
        snapshot.input_revision = events.load(Ordering::Acquire);
        snapshot.revision = self.revision;
        Ok(moved || other_change)
    }

    fn wake_cleanup(&mut self) {
        match self.revision.checked_add(1) {
            Some(next) => self.revision = next,
            None => self.lost = true,
        }
    }

    fn observe_event(&mut self, hwnd: usize, global: bool, kind: u32) {
        if self.closed {
            return;
        }
        let Some(next) = self.revision.checked_add(1) else {
            self.lost = true;
            return;
        };
        self.revision = next;
        if global {
            for registration in self.windows.values_mut() {
                registration.events.store(next, Ordering::Release);
                registration.location_floor = next;
            }
        } else if let Some(registration) = self.windows.get_mut(&hwnd) {
            registration.events.store(next, Ordering::Release);
            if kind != EVENT_OBJECT_LOCATIONCHANGE {
                registration.location_floor = next;
            }
        } else if hwnd == 0 && kind != 0 {
            // Menu and capture transitions normally only wake observers. They
            // also break continuity for a MOVE relying on an earlier capture.
            self.capture_floor = next;
        }
    }

    #[cfg(test)]
    fn observe(&mut self, hwnd: usize, global: bool) {
        self.observe_event(hwnd, global, 0);
    }
}

struct CaptureSlots {
    in_use: Vec<bool>,
    names: Vec<Arc<[u16]>>,
}

pub(crate) struct CaptureMarkerSlot {
    shared: Arc<Shared>,
    slot: usize,
    pub(crate) property: Arc<[u16]>,
    pub(crate) cookie: usize,
}

impl Drop for CaptureMarkerSlot {
    fn drop(&mut self) {
        let mut pool = self
            .shared
            .capture_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = pool.in_use.get_mut(self.slot) {
            *slot = false;
        }
    }
}

fn acquire_tracker_slot() -> (u32, Option<OwnedHandle>) {
    for slot in 0..64u32 {
        let name: Vec<u16> = format!("Local\\AnyRemote.WindowsControl.Slot.{slot}\0")
            .encode_utf16()
            .collect();
        // SAFETY: NUL-terminated local kernel mutex name; handle is closed immediately on
        // contention or retained by Shared so the OS releases it even on abnormal exit.
        unsafe {
            SetLastError(WIN32_ERROR(0));
            if let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) {
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return (slot, Some(OwnedHandle(handle)));
                }
                let _ = CloseHandle(handle);
            }
        }
    }
    (64 + (std::process::id() % 64), None)
}

fn random_cookie_salt() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    let h1 = RandomState::new().hash_one((std::process::id(), NEXT_ID.load(Ordering::Relaxed)));
    let h2 = RandomState::new().hash_one(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    h1 ^ h2.rotate_left(31)
}

fn cookie_for(salt: u64, id: u64) -> Result<usize, Error> {
    // Strictly odd, non-zero, bijective across the 63-bit ID space on 64-bit
    // Windows, and unpredictable across process restarts.
    let encoded = (id.wrapping_shl(1) | 1) ^ (salt & !1);
    let value = encoded as usize;
    if value == 0 {
        return Err(Error::ObservationLost);
    }
    Ok(value)
}

pub(crate) struct Shared {
    pub(crate) submitted_hooks_changed: OwnedHandle,
    pub(crate) drag: crate::input::system_drag::witness::Registry,
    pub(crate) drag_visual: crate::input::system_drag::witness::Registry,
    drag_interest: crate::input::system_drag::interest::Registry,
    pub(crate) state: Mutex<Observation>,
    pub(crate) changed: Condvar,
    changed_event: OwnedHandle,
    pub(crate) desktop: Arc<Desktop>,
    pub(crate) input_desktop: crate::desktop::Desktop,
    slot: u32,
    _slot_mutex: Option<OwnedHandle>,
    cookie_salt: u64,
    property: Arc<[u16]>,
    capture_slots: Mutex<CaptureSlots>,
    registration: Mutex<()>,
}

impl Shared {
    fn notify(&self) {
        self.changed.notify_all();
        // SAFETY: Shared retains this event for every observer and waiter.
        // Signaling is nonblocking and invokes no application callbacks.
        unsafe {
            let _ = SetEvent(self.changed_event.0);
        }
    }
    pub(crate) fn check(&self) -> Result<(), Error> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        check_state(&state)
    }

    pub(crate) fn finish(&self, lost: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.lost |= lost;
        state.revision = state.revision.saturating_add(1);
        self.notify();
    }

    /// Signaling the event is nonblocking; no user callbacks run under the lock.
    pub(crate) fn observe(&self, hwnd: usize, global: bool) {
        self.observe_event(hwnd, global, 0);
    }

    pub(crate) fn has_tracked(&self, hwnd: usize) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .windows
            .get(&hwnd)
            .and_then(|entry| entry.lease.upgrade())
            .is_some_and(|lease| !lease.retired.load(Ordering::Acquire))
    }

    pub(crate) fn observe_event(&self, hwnd: usize, global: bool, kind: u32) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.observe_event(hwnd, global, kind);
        self.notify();
    }
}

fn check_state(state: &Observation) -> Result<(), Error> {
    if state.lost {
        Err(Error::ObservationLost)
    } else if state.closed {
        Err(Error::Closed)
    } else {
        Ok(())
    }
}

/// Event-driven observation on the desktop of the thread calling `new`.
/// Dropping the tracker stops its observer and invalidates surviving window clones.
pub struct WindowTracker {
    shared: Arc<Shared>,
    observer: Option<Observer>,
    discovered: Mutex<HashMap<usize, TrackedWindow>>,
    /// Negative cache of `(pid, thread_id)` for elevated/UIPI/system HWNDs
    /// whose `OpenProcess` or `SetPropW` returned `ERROR_ACCESS_DENIED`.
    /// Pruned against live enumerated handles and invalidated on PID/TID reuse.
    inaccessible: Mutex<HashMap<usize, (u32, u32)>>,
}

impl WindowTracker {
    /// Open the calling thread's desktop and start a dedicated WinEvent message thread.
    pub fn new() -> Result<Self, Error> {
        let input_desktop = crate::desktop::Desktop::observe()?;
        // SAFETY: The current thread ID is live and GetThreadDesktop returns a borrowed handle.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
            .map_err(|e| Error::native("read calling thread desktop", e))?;
        let name = desktop_name(current)?;
        // SAFETY: Name is NUL terminated. The returned desktop handle is owned.
        let desktop = unsafe {
            OpenDesktopW(
                PCWSTR(name.as_ptr()),
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_HOOKCONTROL.0,
            )
        }
        .map_err(|e| Error::native("open observer desktop", e))?;
        let desktop = Arc::new(Desktop(desktop));
        let (slot, slot_mutex) = acquire_tracker_slot();
        let cookie_salt = random_cookie_salt();
        // Reuse a single bounded slot property name per live tracker instead of
        // minting a unique string per `(pid, nonce, window_id)`. Windows stores
        // every distinct SetPropW string in the 16,384-entry session Global Atom
        // Table, so unbounded per-window names exhaust the session table.
        let property: Arc<[u16]> = format!("AnyRemote.WindowsControl.v2.{slot}\0")
            .encode_utf16()
            .collect::<Vec<_>>()
            .into();
        let shared = Arc::new(Shared {
            // SAFETY: An unnamed auto-reset event shared only with our observer.
            submitted_hooks_changed: OwnedHandle(
                unsafe { CreateEventW(None, false, false, None) }
                    .map_err(|e| Error::native("create drag observation wake event", e))?,
            ),
            drag: Default::default(),
            drag_visual: Default::default(),
            drag_interest: Default::default(),
            state: Mutex::new(Observation {
                capture_floor: 1,
                revision: 1,
                closed: false,
                lost: false,
                windows: HashMap::new(),
            }),
            changed: Condvar::new(),
            // SAFETY: An unnamed auto-reset event with no borrowed security data.
            changed_event: OwnedHandle(
                unsafe { CreateEventW(None, false, false, None) }
                    .map_err(|error| Error::native("create window change event", error))?,
            ),
            desktop,
            input_desktop,
            slot,
            _slot_mutex: slot_mutex,
            cookie_salt,
            property,
            capture_slots: Mutex::new(CaptureSlots {
                in_use: Vec::new(),
                names: Vec::new(),
            }),
            registration: Mutex::new(()),
        });
        let observer = Observer::start(shared.clone())?;
        Ok(Self {
            shared,
            observer: Some(observer),
            discovered: Mutex::new(HashMap::new()),
            inaccessible: Mutex::new(HashMap::new()),
        })
    }

    /// Bind a native window on this desktop. Repeated live bindings share one lifetime.
    /// A private window property is required; access denial is never downgraded.
    pub fn track(&self, hwnd: HWND) -> Result<TrackedWindow, Error> {
        Self::track_shared(&self.shared, hwnd)
    }

    /// Observe a native window's lifetime and physical geometry without writing
    /// a private `SetPropW` window property.
    ///
    /// Use this in lower-integrity capture or thumbnail helper processes that
    /// observe higher-integrity windows across UIPI when a supervisor already
    /// owns the authoritative marked lease. Read-only leases retain the target
    /// process handle, thread ID, desktop containment, and `WinEvent` tracking,
    /// and are rejected if passed to [`crate::InputController`] or input capture.
    pub fn track_read_only(&self, hwnd: HWND) -> Result<TrackedWindow, Error> {
        Self::track_shared_mode(&self.shared, hwnd, false, false)
    }

    /// Enumerate top-level windows on the original desktop, without APP filtering.
    ///
    /// Successful entries retain the same strong identities as [`Self::track`].
    /// The tracker keeps discovered leases until a later enumeration removes them
    /// or the tracker is dropped. Per-window access and observation failures are
    /// returned in `unavailable`; they never become weaker control identities.
    /// Call once initially, then after the existing revision/event notification.
    pub fn discover(&self) -> Result<crate::DesktopSnapshot, Error> {
        let mut retained = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
        let mut inaccessible = self.inaccessible.lock().unwrap_or_else(|e| e.into_inner());
        crate::discovery::discover(self, &self.shared, &mut retained, &mut inaccessible, false)
    }

    /// Enumerate visible top-level windows on the original desktop along with
    /// any previously retained or explicitly tracked leases (including
    /// minimized or newly hidden windows), skipping untracked permanently
    /// invisible background windows.
    ///
    /// Preserves native desktop `z_order` indices and strong lifetime
    /// identities while avoiding unnecessary `OpenProcess`/`SetPropW`/metadata
    /// scans across hundreds of hidden helper windows during repeated sweeps.
    pub fn discover_visible(&self) -> Result<crate::DesktopSnapshot, Error> {
        let mut retained = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
        let mut inaccessible = self.inaccessible.lock().unwrap_or_else(|e| e.into_inner());
        crate::discovery::discover(self, &self.shared, &mut retained, &mut inaccessible, true)
    }

    /// Look up an already-tracked, live marked window lease without enumerating
    /// the desktop, opening processes, or writing window properties.
    ///
    /// Returns `Ok(None)` when `hwnd` is not currently tracked by this tracker
    /// (including inaccessible or foreign-tracker handles).
    pub fn existing(&self, hwnd: HWND) -> Result<Option<TrackedWindow>, Error> {
        self.shared.check()?;
        if hwnd.0.is_null() {
            return Ok(None);
        }
        let existing = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows
            .get(&(hwnd.0 as usize))
            .and_then(|entry| entry.lease.upgrade());
        Ok(existing
            .filter(|lease| lease.marked && !lease.retired.load(Ordering::Acquire))
            .map(TrackedWindow))
    }

    /// Fast-path lookup for a handle just enumerated from `self.shared.desktop`:
    /// skips the redundant `O(N)` `EnumDesktopWindows` containment check and
    /// defers validation of already-cached leases to the caller's `snapshot()`.
    pub(crate) fn track_discovered(&self, hwnd: HWND) -> Result<TrackedWindow, Error> {
        let existing = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows
            .get(&(hwnd.0 as usize))
            .and_then(|entry| entry.lease.upgrade());
        if let Some(lease) = existing
            && lease.marked
            && !lease.retired.load(Ordering::Acquire)
        {
            return Ok(TrackedWindow(lease));
        }
        Self::track_shared_mode(&self.shared, hwnd, true, true)
    }

    pub(crate) fn track_discovered_fresh(&self, hwnd: HWND) -> Result<TrackedWindow, Error> {
        Self::track_shared_mode(&self.shared, hwnd, true, true)
    }

    pub(crate) fn is_access_denied_error(error: &Error) -> bool {
        let denied = ERROR_ACCESS_DENIED.to_hresult();
        matches!(error, Error::Native { source, .. } if source.code() == denied)
    }

    pub(crate) fn input_registry(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    pub(crate) fn track_shared(shared: &Arc<Shared>, hwnd: HWND) -> Result<TrackedWindow, Error> {
        Self::track_shared_mode(shared, hwnd, true, false)
    }

    fn track_shared_mode(
        shared: &Arc<Shared>,
        hwnd: HWND,
        marked: bool,
        already_on_desktop: bool,
    ) -> Result<TrackedWindow, Error> {
        let _registration = shared
            .registration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shared.check()?;
        if hwnd.0.is_null() {
            return Err(Error::InvalidTarget("null window"));
        }
        let existing = shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows
            .get(&(hwnd.0 as usize))
            .and_then(|entry| entry.lease.upgrade());
        if let Some(lease) = existing
            && (!marked || lease.marked)
        {
            let existing = TrackedWindow(lease);
            if existing.validate().is_ok() {
                return Ok(existing);
            }
        }
        if !already_on_desktop && !desktop_contains(shared.desktop.0, hwnd)? {
            return Err(Error::InvalidTarget(
                "window is not a top-level window on this desktop",
            ));
        }
        let mut pid = 0;
        // SAFETY: Querying a possibly stale HWND is supported; zero is checked below.
        let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || thread_id == 0 {
            return Err(Error::StaleTarget);
        }
        // SAFETY: Opens one process with only query and synchronization rights.
        let process = OwnedHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .map_err(|e| Error::native("retain window process", e))?,
        );
        let id = WindowId(next_id()?);
        let cookie = cookie_for(shared.cookie_salt, id.0)?;
        let revision = shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision;
        let lease = Arc::new(Lease {
            shared: shared.clone(),
            hwnd: hwnd.0 as usize,
            pid,
            thread_id,
            process,
            process_start_time: OnceLock::new(),
            id,
            cookie,
            property: Arc::clone(&shared.property),
            marked,
            retired: AtomicBool::new(false),
            escape_cancel_posted: AtomicBool::new(false),
            events: Arc::new(AtomicU64::new(revision)),
            geometry: Mutex::new(None),
        });
        lease.validate_native(false)?;
        if marked {
            // SAFETY: Property name is NUL terminated. Cookie is an opaque nonzero value, not a pointer to dereference.
            unsafe {
                SetPropW(
                    hwnd,
                    PCWSTR(lease.property.as_ptr()),
                    Some(HANDLE(cookie as *mut _)),
                )
            }
            .map_err(|e| Error::native("mark controlled window lifetime", e))?;
            lease.validate_native(true)?;
        }
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            check_state(&state)?;
            state
                .windows
                .retain(|_, entry| entry.lease.strong_count() > 0);
            if state.windows.len() >= MAX_TRACKED_WINDOWS
                && !state.windows.contains_key(&(hwnd.0 as usize))
            {
                return Err(Error::InvalidTarget("tracked-window capacity reached"));
            }
            state.windows.insert(
                hwnd.0 as usize,
                Registration {
                    lease: Arc::downgrade(&lease),
                    events: lease.events.clone(),
                    location_floor: revision,
                },
            );
        }
        Ok(TrackedWindow(lease))
    }

    /// Current change sequence. Use `wait_for_change` to also detect observer failure.
    pub fn revision(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    /// Borrow an auto-reset notification event for a native message/wait loop.
    ///
    /// Changes may coalesce; after waking, inspect snapshots or `wait_for_change`
    /// to determine the current revision and whether observation failed. Exactly
    /// one native waiter should consume this event. Do not close/reset the handle,
    /// or retain/use it after this tracker is dropped. This event and the
    /// condition-variable API observe the same registry without an extra thread.
    pub fn change_event(&self) -> HANDLE {
        self.shared.changed_event.0
    }

    /// Wait without polling until the sequence changes, the deadline expires, or observation stops.
    /// A timeout returns the unchanged sequence. Notifications arriving before the wait are retained.
    pub fn wait_for_change(&self, after: u64, timeout: Option<Duration>) -> Result<u64, Error> {
        let deadline = timeout
            .map(|duration| {
                Instant::now()
                    .checked_add(duration)
                    .ok_or(Error::InvalidTarget(
                        "timeout exceeds monotonic clock range",
                    ))
            })
            .transpose()?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            check_state(&state)?;
            if state.revision != after {
                return Ok(state.revision);
            }
            match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(state.revision);
                    }
                    state = self
                        .shared
                        .changed
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                None => {
                    state = self
                        .shared
                        .changed
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner())
                }
            }
        }
    }
}

impl Drop for WindowTracker {
    fn drop(&mut self) {
        self.shared.drag_interest.close();
        self.shared.finish(false);
        if let Some(observer) = self.observer.take() {
            drop(observer);
        }
    }
}

/// A cloneable reference to one registered native window lifetime.
/// Keeping this handle does not keep its `WindowTracker` alive.
#[derive(Clone)]
pub struct TrackedWindow(Arc<Lease>);

impl TrackedWindow {
    pub(crate) fn only_location_events(&self, from: u64, through: u64) -> Result<bool, Error> {
        let state = self
            .0
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        check_state(&state)?;
        let registration = state.windows.get(&self.0.hwnd).ok_or(Error::StaleTarget)?;
        if !Arc::ptr_eq(&registration.events, &self.0.events) {
            return Err(Error::StaleTarget);
        }
        registration.only_location_events(from, through, state.capture_floor)
    }
    pub(crate) fn observe_drag_actions(
        &self,
        desktop: &crate::desktop::Desktop,
    ) -> Option<crate::input::system_drag::interest::Lease> {
        if self.0.shared.input_desktop != *desktop {
            return None;
        }
        self.0.shared.drag_interest.select(self.clone()).ok()
    }

    pub(crate) fn drag_witness_registry(&self) -> &crate::input::system_drag::witness::Registry {
        &self.0.shared.drag
    }

    pub(crate) fn refresh_submitted_hooks(&self) {
        // SAFETY: The tracked window retains the shared observer event.
        let _ = unsafe { SetEvent(self.0.shared.submitted_hooks_changed.0) };
    }

    pub(crate) fn visual_witness_registry(&self) -> &crate::input::system_drag::witness::Registry {
        &self.0.shared.drag_visual
    }

    /// A completed cleanup message is a scheduling hint, not a geometry change.
    /// Retained input may need this wake after the ordinary observer has stopped.
    pub(crate) fn wake_cleanup(&self) {
        let shared = &self.0.shared;
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.wake_cleanup();
        shared.notify();
    }

    pub(crate) fn ensure_marked(&self) -> Result<(), Error> {
        if self.0.marked {
            Ok(())
        } else {
            Err(Error::InvalidTarget(
                "read-only window lease cannot authorize input",
            ))
        }
    }

    // Capture-only input provenance is prepared while the ordinary window is
    // valid, then retains this process/desktop even if that HWND is destroyed.
    pub(crate) fn pointer_origin_identity(&self) -> Result<(u32, u32, Arc<Desktop>), Error> {
        self.ensure_marked()?;
        self.validate()?;
        Ok((self.0.pid, self.0.thread_id, self.0.shared.desktop.clone()))
    }

    pub(crate) fn capture_marker(&self) -> Result<CaptureMarkerSlot, Error> {
        self.ensure_marked()?;
        let id = next_id()?;
        let cookie = cookie_for(self.0.shared.cookie_salt, id)?;
        let mut pool = self
            .0
            .shared
            .capture_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = if let Some(idx) = pool.in_use.iter().position(|used| !*used) {
            pool.in_use[idx] = true;
            idx
        } else {
            let idx = pool.in_use.len();
            pool.in_use.push(true);
            let name: Arc<[u16]> = format!(
                "AnyRemote.WindowsControl.v2.{}.capture.{idx}\0",
                self.0.shared.slot
            )
            .encode_utf16()
            .collect::<Vec<_>>()
            .into();
            pool.names.push(name);
            idx
        };
        let property = Arc::clone(&pool.names[slot]);
        drop(pool);
        Ok(CaptureMarkerSlot {
            shared: Arc::clone(&self.0.shared),
            slot,
            property,
            cookie,
        })
    }

    pub(crate) fn same_tracker(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.shared, &other.0.shared)
    }

    pub(crate) fn validate_cleanup_identity(&self) -> Result<(), Error> {
        self.ensure_marked()?;
        // Unlike cancellation of an ended original target, authorizing the
        // currently observed capture HWND requires a still-live strong identity.
        self.0.validate_native(true)
    }

    /// Returns whether `hwnd` belongs to this tracked window's exact live
    /// process and UI thread on the same desktop (including child windows and
    /// sibling top-level windows such as a torn-off tab), while rejecting
    /// cross-thread `AttachThreadInput` queues, foreign processes, and other
    /// desktops. Requires an input-authorized (marked) `TrackedWindow`.
    pub fn owns_thread_window(&self, hwnd: HWND) -> Result<bool, Error> {
        if hwnd.0.is_null() {
            return Ok(false);
        }

        self.validate_cleanup_identity()?;
        // SAFETY: Read-only native child check on a live candidate handle.
        if hwnd == self.hwnd() || unsafe { IsChild(self.hwnd(), hwnd) }.as_bool() {
            return Ok(true);
        }

        let mut pid = 0;
        // SAFETY: Read-only thread/process and root ancestor queries.
        let (tid, root) = unsafe {
            (
                GetWindowThreadProcessId(hwnd, Some(&mut pid)),
                GetAncestor(hwnd, GA_ROOT),
            )
        };
        if tid != self.0.thread_id || pid != self.0.pid || root.0.is_null() {
            return Ok(false);
        }

        let same_desktop = desktop_contains(self.0.shared.desktop.0, root)?;
        self.validate_cleanup_identity()?;
        Ok(same_desktop)
    }

    pub(crate) fn owns_thread_capture(&self, capture: HWND) -> Result<bool, Error> {
        self.owns_thread_window(capture)
    }

    /// Returns whether the tracked window's retained OS process handle is still
    /// alive (preventing OS PID reuse even after the original HWND has closed).
    pub fn process_alive(&self) -> bool {
        self.0.process_alive()
    }

    /// Cleanup/handoff ownership check that remains valid after the original HWND
    /// closes so long as its retained OS process handle is still alive (preventing
    /// PID reuse) and `hwnd` belongs to the exact same live process, UI thread,
    /// and desktop (for example, a browser tab window destroyed as it merges back
    /// into a sibling window that retains mouse capture on the same GUI thread).
    pub fn owns_cleanup_thread_window(&self, hwnd: HWND) -> Result<bool, Error> {
        if hwnd.0.is_null() {
            return Ok(false);
        }

        self.ensure_marked()?;
        if !self.0.process_alive() {
            return Ok(false);
        }

        if self.0.validate_native(true).is_ok() {
            return self.owns_thread_window(hwnd);
        }

        let mut pid = 0;
        // SAFETY: Read-only thread/process and root ancestor queries; `self.0.process`
        // is retained alive so `self.0.pid` cannot be recycled by the OS.
        let (tid, root) = unsafe {
            (
                GetWindowThreadProcessId(hwnd, Some(&mut pid)),
                GetAncestor(hwnd, GA_ROOT),
            )
        };
        if tid != self.0.thread_id || pid != self.0.pid || root.0.is_null() {
            return Ok(false);
        }

        let same_desktop = desktop_contains(self.0.shared.desktop.0, root)?;
        Ok(same_desktop && self.0.process_alive())
    }

    pub(crate) fn owns_cleanup_thread_capture(&self, capture: HWND) -> Result<bool, Error> {
        self.owns_cleanup_thread_window(capture)
    }

    // Cleanup may outlive the observer, and may outlive a closed origin HWND
    // while the retained original process and UI thread still hold capture on
    // a sibling window on the same desktop.
    pub(crate) fn capture_for_cleanup(&self) -> Result<Option<HWND>, Error> {
        self.ensure_marked()?;
        if !self.0.process_alive() {
            return Ok(None);
        }

        if !self.0.original_ended() {
            self.0.validate_native(true)?;
            let info = crate::input::raw_gui_info(self.0.thread_id)
                .map_err(|e| Error::native("read scoped capture for cleanup", e))?;
            self.0.validate_native(true)?;
            return Ok((!info.hwndCapture.0.is_null()).then_some(info.hwndCapture));
        }

        let Ok(info) = crate::input::raw_gui_info(self.0.thread_id) else {
            return Ok(None);
        };
        let capture = info.hwndCapture;
        if !capture.0.is_null() && self.owns_cleanup_thread_window(capture)? {
            Ok(Some(capture))
        } else {
            Ok(None)
        }
    }

    // Short-lived owner-family members use the same strong lifetime registry.
    pub(crate) fn track_related(&self, hwnd: HWND) -> Result<Self, Error> {
        self.ensure_marked()?;
        self.validate()?;
        WindowTracker::track_shared(&self.0.shared, hwnd)
    }

    /// Opaque lifetime identity shared by all clones.
    pub fn id(&self) -> WindowId {
        self.0.id
    }

    /// Creation time of this window's retained process in Windows FILETIME units
    /// (100 ns since 1601 UTC). Returns `None` if Windows provides no timestamp.
    /// This immutable metadata can correlate independently tracked windows. It
    /// confers no input authority and does not indicate that either window is live.
    pub fn process_start_time(&self) -> Option<u64> {
        *self.0.process_start_time.get_or_init(|| {
            let (mut start, mut end, mut kernel, mut user) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            // SAFETY: the lease retains this process handle with query rights.
            unsafe {
                GetProcessTimes(
                    self.0.process.0,
                    &mut start,
                    &mut end,
                    &mut kernel,
                    &mut user,
                )
            }
            .ok()?;
            let value = (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime);
            (value != 0).then_some(value)
        })
    }

    /// Native handle for interoperability. Revalidate the tracked target before use.
    pub fn hwnd(&self) -> HWND {
        HWND(self.0.hwnd as *mut _)
    }

    /// Reject a stopped observer, exited process, replaced window or missing lifetime marker.
    pub fn validate(&self) -> Result<(), Error> {
        self.0.shared.check()?;
        self.0.validate_native(self.0.marked)?;
        self.0.shared.check()
    }

    /// Cancel native tracking on the currently captured target/descendant or
    /// live same-process, same-thread sibling window.
    /// This cleanup deliberately permits a stopped observer and a closed origin
    /// HWND while the retained process handle is alive. A synchronous cancellation
    /// is not proof that an earlier SendInput DOWN has already been consumed.
    pub(crate) fn cancel_capture(&self) -> Result<(), Error> {
        self.ensure_marked()?;
        if !self.0.process_alive() {
            return Ok(());
        }

        let original_live = !self.0.original_ended();
        if original_live {
            self.0.validate_native(true)?;
        }

        let info = match crate::input::raw_gui_info(self.0.thread_id) {
            Ok(info) => info,
            Err(_) if !original_live => return Ok(()),
            Err(error) => return Err(Error::native("read capture before cancellation", error)),
        };
        let capture = info.hwndCapture;

        if !capture.0.is_null() {
            let owned = if original_live {
                self.owns_thread_capture(capture)?
            } else {
                self.owns_cleanup_thread_window(capture)?
            };
            if !owned {
                if !original_live {
                    return Ok(());
                }
                return Err(Error::InvalidTarget(
                    "native capture belongs to another window",
                ));
            }
        } else if !original_live {
            return Ok(());
        }

        let destination = if capture.0.is_null() {
            self.hwnd()
        } else {
            capture
        };

        if original_live {
            self.0.validate_native(true)?;
        } else if !self.owns_cleanup_thread_window(destination)? {
            return Ok(());
        }

        // SAFETY: The destination was just verified as the original target or
        // a same-process, same-thread, same-desktop capture-owning window.
        // WM_CANCELMODE carries no borrowed payload.
        let (sent, failure) = unsafe {
            SetLastError(WIN32_ERROR(0));
            let sent = SendMessageTimeoutW(
                destination,
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                100,
                None,
            );
            let failure =
                (sent.0 == 0 && GetLastError().0 != 0).then(windows::core::Error::from_thread);
            (sent, failure)
        };

        if !self.0.process_alive() {
            return Ok(());
        }

        if sent.0 == 0 {
            if !original_live
                && crate::input::raw_gui_info(self.0.thread_id)
                    .map_or(true, |info| info.hwndCapture.0.is_null())
            {
                return Ok(());
            }
            return Err(failure.map_or(Error::CleanupPending, |error| {
                Error::native("cancel native mouse capture", error)
            }));
        }

        let still_original = original_live && !self.0.original_ended();
        if still_original {
            self.0.validate_native(true)?;
        }

        let info = match crate::input::raw_gui_info(self.0.thread_id) {
            Ok(info) => info,
            Err(_) if !still_original => return Ok(()),
            Err(error) => {
                return Err(Error::native("confirm native capture cancellation", error));
            }
        };

        if !info.hwndCapture.0.is_null() {
            // Some custom drag loops (such as Chromium TabDragController or
            // modal OLE loops) process WM_CANCELMODE without releasing capture,
            // exiting only on a queued Escape. Post Escape directly to the
            // verified capture HWND at most once and keep returning
            // CleanupPending until capture actually clears.
            if info.hwndCapture == destination
                && !self.0.escape_cancel_posted.swap(true, Ordering::AcqRel)
                && (if still_original {
                    self.owns_thread_capture(destination)?
                } else {
                    self.owns_cleanup_thread_window(destination)?
                })
            {
                // SAFETY: Value-only WM_KEYDOWN/WM_KEYUP Escape posted directly
                // to the revalidated capture HWND after synchronous WM_CANCELMODE.
                unsafe {
                    let _ = PostMessageW(
                        Some(destination),
                        WM_KEYDOWN,
                        WPARAM(0x1b),
                        LPARAM(0x0001_0001_isize),
                    );
                    let _ = PostMessageW(
                        Some(destination),
                        WM_KEYUP,
                        WPARAM(0x1b),
                        LPARAM(0xc001_0001_u32 as isize),
                    );
                }
            }
            return Err(Error::CleanupPending);
        }

        Ok(())
    }

    /// Current per-window native event revision, matching
    /// [`WindowSnapshot::input_revision`] at the moment a snapshot was read.
    ///
    /// Advances on any WinEvent targeting this window, global foreground or
    /// desktop transitions, and observed geometry or state changes.
    pub fn event_revision(&self) -> u64 {
        self.0.events.load(Ordering::Acquire)
    }

    pub(crate) fn event_count(&self) -> u64 {
        self.event_revision()
    }

    /// Read live physical geometry and state, rejecting a concurrent native invalidation.
    /// This performs native queries and does not activate or move the window.
    pub fn snapshot(&self) -> Result<WindowSnapshot, Error> {
        let _context = enter_physical_dpi()?;
        self.snapshot_physical()
    }

    /// Same as [`Self::snapshot`], assuming the calling thread is already in
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` (used by batched discovery).
    pub(crate) fn snapshot_physical(&self) -> Result<WindowSnapshot, Error> {
        self.validate()?;
        let before = self.0.events.load(Ordering::Acquire);
        let mut snapshot = self.read_snapshot_physical()?;
        self.validate()?;
        let mut previous = self.0.geometry.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self
            .0
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        check_state(&state)?;
        if before != self.0.events.load(Ordering::Acquire) {
            return Err(Error::StateChanged);
        }
        if state.record_sample(&mut snapshot, previous.as_ref(), &self.0.events)? {
            self.0.shared.notify();
        }
        *previous = Some(snapshot.clone());
        Ok(snapshot)
    }

    /// Read live physical geometry and state, retrying briefly if an unrelated
    /// native WinEvent (such as a hover tooltip or toast popup) lands during
    /// the short query window (`Error::StateChanged`).
    pub fn snapshot_settled(&self) -> Result<WindowSnapshot, Error> {
        for attempt in 0..4 {
            match self.snapshot() {
                Err(Error::StateChanged) if attempt < 3 => continue,
                other => return other,
            }
        }
        unreachable!()
    }

    fn read_snapshot_physical(&self) -> Result<WindowSnapshot, Error> {
        let hwnd = self.hwnd();
        let mut info = WINDOWINFO {
            cbSize: std::mem::size_of::<WINDOWINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Output storage is correctly sized; the caller checks the HWND
        // identity around these queries.
        unsafe {
            // USER32 returns both rectangles in screen coordinates. Reading
            // them separately can combine opposite sides of a native move and
            // permanently advance the layout revision for a pure translation.
            GetWindowInfo(hwnd, &mut info).map_err(|e| {
                if e.code() == ERROR_INVALID_WINDOW_HANDLE.to_hresult() {
                    Error::StaleTarget
                } else {
                    Error::native("read window and client rectangles", e)
                }
            })?;
            let owner = GetWindow(hwnd, GW_OWNER)
                .ok()
                .filter(|owner| !owner.0.is_null());
            let dpi = GetDpiForWindow(hwnd);
            if dpi == 0 {
                return Err(Error::StaleTarget);
            }
            Ok(WindowSnapshot {
                id: self.id(),
                hwnd,
                pid: self.0.pid,
                thread_id: self.0.thread_id,
                owner,
                window: info.rcWindow.into(),
                client: info.rcClient.into(),
                dpi,
                visible: IsWindowVisible(hwnd).as_bool(),
                enabled: IsWindowEnabled(hwnd).as_bool(),
                minimized: IsIconic(hwnd).as_bool(),
                maximized: IsZoomed(hwnd).as_bool(),
                foreground: GetForegroundWindow() == hwnd,
                revision: 0,
                position_revision: 1,
                layout_revision: 1,
                input_revision: 0,
            })
        }
    }
}

pub(crate) struct DpiContext(DPI_AWARENESS_CONTEXT);
impl Drop for DpiContext {
    fn drop(&mut self) {
        // SAFETY: Restores the context saved on this same thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

pub(crate) fn enter_physical_dpi() -> Result<DpiContext, Error> {
    // SAFETY: Changes only this thread's DPI context and restores it on drop.
    let context =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if context.0.is_null() {
        return Err(Error::native(
            "enter physical geometry DPI context",
            windows::core::Error::from_thread(),
        ));
    }
    Ok(DpiContext(context))
}

struct Lease {
    shared: Arc<Shared>,
    hwnd: usize,
    pid: u32,
    thread_id: u32,
    process: OwnedHandle,
    process_start_time: OnceLock<Option<u64>>,
    id: WindowId,
    cookie: usize,
    property: Arc<[u16]>,
    marked: bool,
    retired: AtomicBool,
    escape_cancel_posted: AtomicBool,
    events: Arc<AtomicU64>,
    geometry: Mutex<Option<WindowSnapshot>>,
}

// SAFETY: The snapshot's HWNDs are only numeric identities. All native access is
// revalidated, geometry is mutex-protected, and thread DPI changes are scoped.
unsafe impl Send for Lease {}
// SAFETY: Registry and snapshot mutations are synchronized; cookies are immutable.
unsafe impl Sync for Lease {}

impl Lease {
    fn process_alive(&self) -> bool {
        // SAFETY: Retained process handle remains valid for the lifetime of Lease.
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }

    fn original_ended(&self) -> bool {
        // SAFETY: Process handle is retained and querying a stale HWND is supported.
        unsafe {
            WaitForSingleObject(self.process.0, 0) == WAIT_OBJECT_0
                || !IsWindow(Some(HWND(self.hwnd as *mut _))).as_bool()
        }
    }

    fn validate_native(&self, marker: bool) -> Result<(), Error> {
        check_identity(&self.retired, self.identity_matches(marker))
    }

    fn identity_matches(&self, marker: bool) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        let mut pid = 0;
        // SAFETY: The retained process handle remains owned by self; HWND queries tolerate destruction.
        unsafe {
            if WaitForSingleObject(self.process.0, 0) != WAIT_TIMEOUT
                || !IsWindow(Some(hwnd)).as_bool()
                || GetWindowThreadProcessId(hwnd, Some(&mut pid)) != self.thread_id
                || pid != self.pid
                || (marker
                    && GetPropW(hwnd, PCWSTR(self.property.as_ptr())).0 as usize != self.cookie)
            {
                return false;
            }
        }
        true
    }

    fn remove_marker(&self) {
        if !self.marked || !self.identity_matches(true) {
            return;
        }
        // SAFETY: The exact owned marker was just checked; another window's different marker is never intentionally removed.
        unsafe {
            let _ = RemovePropW(HWND(self.hwnd as *mut _), PCWSTR(self.property.as_ptr()));
        }
    }
}

fn check_identity(retired: &AtomicBool, matches: bool) -> Result<(), Error> {
    if !matches {
        retired.store(true, Ordering::Release);
    }
    if retired.load(Ordering::Acquire) {
        Err(Error::StaleTarget)
    } else {
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.remove_marker();
    }
}

fn desktop_name(desktop: HDESK) -> Result<Vec<u16>, Error> {
    let mut needed = 0;
    // SAFETY: This size-only query writes only to needed; insufficient-buffer failure is expected.
    unsafe {
        let _ = GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, None, 0, Some(&mut needed));
    }
    if needed == 0 {
        return Err(Error::native(
            "query desktop name size",
            windows::core::Error::from_thread(),
        ));
    }
    let mut name = vec![0u16; (needed as usize).div_ceil(2)];
    // SAFETY: The buffer owns at least needed bytes and survives the synchronous call.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            needed,
            None,
        )
    }
    .map_err(|e| Error::native("read desktop name", e))?;
    if name.last() != Some(&0) {
        return Err(Error::InvalidTarget("desktop name is not terminated"));
    }
    Ok(name)
}

pub(crate) fn same_thread_desktop(desktop: HDESK) -> Result<bool, Error> {
    // SAFETY: GetThreadDesktop returns a borrowed handle owned by this thread.
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .map_err(|e| Error::native("read caller thread desktop", e))?;
    Ok(desktop_name(current)? == desktop_name(desktop)?)
}

fn desktop_contains(desktop: HDESK, target: HWND) -> Result<bool, Error> {
    // When inspecting the calling thread's own desktop (the common host path),
    // direct top-level membership can be proved in O(1) without enumerating
    // every desktop window, and also covers immersive/system-broker Z-order
    // bands omitted by `EnumDesktopWindows`.
    if same_thread_desktop(desktop)? {
        // SAFETY: Read-only ancestor and style queries on the attached desktop.
        let (desktop_root, parent, root, style) = unsafe {
            SetLastError(WIN32_ERROR(0));
            let style = GetWindowLongPtrW(target, GWL_STYLE);
            if style == 0 && GetLastError().0 != 0 {
                return Ok(false);
            }
            (
                GetDesktopWindow(),
                GetAncestor(target, GA_PARENT),
                GetAncestor(target, GA_ROOT),
                style as u32,
            )
        };
        if !desktop_root.0.is_null()
            && parent == desktop_root
            && root == target
            && (style & WS_CHILD.0 == 0)
        {
            return Ok(true);
        }
    }
    struct Search {
        target: HWND,
        found: bool,
    }
    unsafe extern "system" fn visit(hwnd: HWND, parameter: LPARAM) -> BOOL {
        // SAFETY: EnumDesktopWindows calls synchronously with the live Search pointer.
        let search = unsafe { &mut *(parameter.0 as *mut Search) };
        if hwnd == search.target {
            search.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search {
        target,
        found: false,
    };
    // SAFETY: Callback and Search stay valid throughout the synchronous enumeration.
    let result = unsafe {
        SetLastError(WIN32_ERROR(0));
        EnumDesktopWindows(
            Some(desktop),
            Some(visit),
            LPARAM((&mut search as *mut Search) as isize),
        )
    };
    if search.found {
        return Ok(true);
    }
    if result.as_ref().is_err_and(|error| error.code().0 == 0) {
        return Ok(false);
    }
    result.map_err(|e| Error::native("enumerate observer desktop", e))?;
    Ok(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn observation() -> (Observation, Arc<AtomicU64>, Arc<AtomicU64>) {
        let first = Arc::new(AtomicU64::new(1));
        let second = Arc::new(AtomicU64::new(1));
        let windows = [(10, first.clone()), (20, second.clone())]
            .into_iter()
            .map(|(hwnd, events)| {
                (
                    hwnd,
                    Registration {
                        lease: Weak::new(),
                        events,
                        location_floor: 1,
                    },
                )
            })
            .collect();
        (
            Observation {
                capture_floor: 1,
                revision: 1,
                closed: false,
                lost: false,
                windows,
            },
            first,
            second,
        )
    }

    #[test]
    fn coalesced_geometry_events_preserve_aba_input_invalidation() {
        let (mut state, first, second) = observation();
        state.observe(10, false);
        state.observe(10, false);
        assert_eq!(state.revision, 3);
        assert_eq!(first.load(Ordering::Acquire), 3);
        assert_eq!(second.load(Ordering::Acquire), 1);
        // An unrelated stale HWND does not change either tracked target's stamp.
        state.observe(99, false);
        assert_eq!(first.load(Ordering::Acquire), 3);
        assert_eq!(second.load(Ordering::Acquire), 1);
    }

    #[test]
    fn only_location_hints_on_the_retained_root_bridge_a_frame_during_translation() {
        for barrier in [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_CAPTUREEND,
            EVENT_SYSTEM_MENUSTART,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_NAMECHANGE,
            EVENT_SYSTEM_MOVESIZEEND,
        ] {
            let (mut state, _, _) = observation();
            let emit = |state: &mut Observation, kind, hwnd| {
                let (target, global) =
                    crate::watch::event_scope(kind, hwnd, OBJID_WINDOW.0, 0).unwrap();
                state.observe_event(target, global, kind);
                state.revision
            };
            let first = emit(&mut state, EVENT_OBJECT_LOCATIONCHANGE, 10);
            emit(&mut state, EVENT_OBJECT_LOCATIONCHANGE, 20);
            let second = emit(&mut state, EVENT_OBJECT_LOCATIONCHANGE, 10);
            assert!(
                state.windows[&10]
                    .only_location_events(1, second, state.capture_floor)
                    .unwrap()
            );
            assert!(matches!(
                state.windows[&10].only_location_events(1, first, state.capture_floor),
                Err(Error::StateChanged)
            ));
            emit(&mut state, barrier, 10);
            let next = emit(&mut state, EVENT_OBJECT_LOCATIONCHANGE, 10);
            assert!(
                !state.windows[&10]
                    .only_location_events(second, next, state.capture_floor)
                    .unwrap(),
                "event {barrier}"
            );
            let later = emit(&mut state, EVENT_OBJECT_LOCATIONCHANGE, 10);
            assert!(
                state.windows[&10]
                    .only_location_events(next, later, state.capture_floor)
                    .unwrap()
            );
        }
    }

    #[test]
    fn foreground_and_desktop_changes_invalidate_all_targets() {
        let (mut state, first, second) = observation();
        for event in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH] {
            let (target, global) = crate::watch::event_scope(event, 10, OBJID_WINDOW.0, 0).unwrap();
            state.observe(target, global);
        }
        assert_eq!(first.load(Ordering::Acquire), 3);
        assert_eq!(second.load(Ordering::Acquire), 3);
        state.closed = true;
        state.observe(0, true);
        assert_eq!(state.revision, 3);
        assert!(matches!(check_state(&state), Err(Error::Closed)));
    }

    #[test]
    fn capture_and_menu_hints_wake_without_expiring_the_gesture_geometry() {
        let (mut state, first, second) = observation();
        for event in [
            EVENT_SYSTEM_CAPTURESTART,
            EVENT_SYSTEM_CAPTUREEND,
            EVENT_SYSTEM_MENUSTART,
            EVENT_SYSTEM_MENUEND,
            EVENT_SYSTEM_MENUPOPUPSTART,
            EVENT_SYSTEM_MENUPOPUPEND,
        ] {
            let (target, global) = crate::watch::event_scope(event, 10, OBJID_WINDOW.0, 0).unwrap();
            state.observe(target, global);
        }
        assert_eq!(state.revision, 7);
        assert_eq!(first.load(Ordering::Acquire), 1);
        assert_eq!(second.load(Ordering::Acquire), 1);

        // Actual geometry, enabled-state and visibility changes still invalidate
        // the targeted window, including while its pointer gesture is active.
        for event in [
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_PARENTCHANGE,
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
        ] {
            let (target, global) = crate::watch::event_scope(event, 10, OBJID_WINDOW.0, 0).unwrap();
            state.observe(target, global);
            assert_eq!(first.load(Ordering::Acquire), state.revision);
            assert_eq!(second.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn cleanup_completion_wakes_after_observer_stop_without_invalidating_input() {
        let (mut state, first, second) = observation();
        state.wake_cleanup();
        assert_eq!(state.revision, 2);
        state.closed = true;
        state.wake_cleanup();
        assert_eq!(state.revision, 3);
        assert_eq!(first.load(Ordering::Acquire), 1);
        assert_eq!(second.load(Ordering::Acquire), 1);
        assert!(matches!(check_state(&state), Err(Error::Closed)));
        state.revision = u64::MAX;
        state.wake_cleanup();
        assert_eq!(state.revision, u64::MAX);
        assert!(matches!(check_state(&state), Err(Error::ObservationLost)));
    }

    #[test]
    fn exhausted_observation_cannot_silently_reuse_a_version() {
        let (mut state, first, _) = observation();
        state.revision = u64::MAX;
        state.observe(10, false);
        assert!(matches!(check_state(&state), Err(Error::ObservationLost)));
        assert_eq!(first.load(Ordering::Acquire), 1);
    }

    #[test]
    fn missing_cookie_permanently_retires_old_identity() {
        let retired = AtomicBool::new(false);
        assert!(check_identity(&retired, true).is_ok());
        assert!(matches!(
            check_identity(&retired, false),
            Err(Error::StaleTarget)
        ));
        assert!(matches!(
            check_identity(&retired, true),
            Err(Error::StaleTarget)
        ));
        assert!(check_identity(&AtomicBool::new(false), true).is_ok());
    }

    #[test]
    fn ended_origin_cleanup_does_not_authorize_a_reused_capture_handle() {
        let tracker = WindowTracker::new().unwrap();
        // A signaled waitable handle deterministically models an exited process.
        // No window is created or touched: both identity paths stop at the wait.
        // SAFETY: This test owns the unnamed kernel event until Lease drop.
        let ended = OwnedHandle(unsafe { CreateEventW(None, true, true, None) }.unwrap());
        let target = TrackedWindow(Arc::new(Lease {
            shared: tracker.shared.clone(),
            hwnd: 1,
            pid: 1,
            thread_id: 1,
            process: ended,
            process_start_time: OnceLock::new(),
            id: WindowId(1),
            cookie: 1,
            property: Arc::from([0u16]),
            marked: true,
            retired: AtomicBool::new(false),
            escape_cancel_posted: AtomicBool::new(false),
            events: Arc::new(AtomicU64::new(1)),
            geometry: Mutex::new(None),
        }));
        drop(tracker);
        assert!(target.cancel_capture().is_ok());
        assert!(target.capture_for_cleanup().unwrap().is_none());
        assert!(matches!(
            target.validate_cleanup_identity(),
            Err(Error::StaleTarget)
        ));
    }

    #[test]
    fn read_only_lease_observes_without_property_and_cannot_authorize_input() {
        let tracker = WindowTracker::new().unwrap();
        // SAFETY: hidden top-level STATIC window owned and destroyed by this test thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                windows::core::w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                40,
                40,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let ro = tracker.track_read_only(hwnd).unwrap();
        assert!(ro.validate().is_ok());
        // SAFETY: read property on owned test HWND.
        let prop = unsafe { GetPropW(hwnd, PCWSTR(ro.0.property.as_ptr())) };
        assert!(prop.0.is_null());
        assert!(matches!(ro.ensure_marked(), Err(Error::InvalidTarget(_))));
        assert!(matches!(ro.capture_marker(), Err(Error::InvalidTarget(_))));

        // Upgrading to a full control lease installs the private property marker.
        let full = tracker.track(hwnd).unwrap();
        assert_ne!(full.id(), ro.id());
        assert!(full.ensure_marked().is_ok());
        assert!(full.validate().is_ok());
        drop(full);
        drop(ro);
        drop(tracker);
        // SAFETY: destroy owned test HWND.
        unsafe {
            DestroyWindow(hwnd).unwrap();
        }
    }

    pub(crate) fn snapshot() -> WindowSnapshot {
        WindowSnapshot {
            id: WindowId(1),
            hwnd: HWND::default(),
            pid: 1,
            thread_id: 1,
            owner: None,
            window: Rect {
                left: 0,
                top: 0,
                right: 120,
                bottom: 140,
            },
            client: Rect {
                left: 10,
                top: 30,
                right: 110,
                bottom: 130,
            },
            dpi: 96,
            visible: true,
            enabled: true,
            minimized: false,
            maximized: false,
            foreground: false,
            revision: 1,
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
        }
    }

    pub(crate) fn window_id(value: u64) -> WindowId {
        WindowId(value)
    }

    #[test]
    fn layout_equivalence_does_not_stamp_old_input_as_current() {
        let original = snapshot();
        let mut moved = original.clone();
        moved.window.left += 50;
        moved.window.right += 50;
        moved.client.left += 50;
        moved.client.right += 50;
        moved.position_revision = 2;
        moved.input_revision = 3;
        assert!(original.layout_matches(&moved));
        assert_ne!(original.input_revision, moved.input_revision);
        moved.client.right += 1;
        assert!(!original.layout_matches(&moved));
        moved = original.clone();
        moved.id = WindowId(2);
        assert!(!original.layout_matches(&moved));
    }

    #[test]
    fn captured_translation_requires_the_exact_intermediate_placement() {
        let mut frame = snapshot();
        frame.foreground = true;
        frame.position_revision = 7;
        frame.input_revision = 224;
        let mut live = frame.clone();
        live.input_revision = 225;
        assert!(frame.same_captured_placement(&live, false));
        assert!(!live.same_captured_placement(&frame, false));
        for change in [
            |s: &mut WindowSnapshot| s.position_revision += 2,
            |s: &mut WindowSnapshot| s.layout_revision += 2,
            |s: &mut WindowSnapshot| s.client.top += 1,
            |s: &mut WindowSnapshot| s.window.right += 1,
            |s: &mut WindowSnapshot| s.foreground = false,
            |s: &mut WindowSnapshot| s.owner = Some(HWND(2 as _)),
            |s: &mut WindowSnapshot| s.id = WindowId(2),
        ] {
            let mut changed = live.clone();
            change(&mut changed);
            assert!(!frame.same_captured_placement(&changed, false));
        }
    }

    #[test]
    fn revisiting_a_position_requires_this_press_and_only_translations_since_the_frame() {
        let changes: &[fn(&mut WindowSnapshot)] = &[
            |_| {},
            |s| s.enabled = false,
            |s| s.foreground = false,
            |s| s.owner = Some(HWND(20 as _)),
            |s| s.visible = false,
            |s| s.minimized = true,
            |s| s.maximized = true,
            |s| s.dpi = 144,
            |s| s.client.bottom -= 1,
        ];
        for (i, change) in changes.iter().enumerate() {
            let (mut state, events, _) = observation();
            let mut frame = snapshot();
            frame.hwnd = HWND(10 as _);
            frame.foreground = true;
            state.observe_event(10, false, EVENT_OBJECT_LOCATIONCHANGE);
            state.record_sample(&mut frame, None, &events).unwrap();
            let mut away = frame.clone();
            for r in [&mut away.client, &mut away.window] {
                r.left += 48;
                r.right += 48;
            }
            change(&mut away);
            assert!(
                state
                    .record_sample(&mut away, Some(&frame), &events)
                    .unwrap()
            );
            let mut returned = frame.clone();
            assert!(
                state
                    .record_sample(&mut returned, Some(&away), &events)
                    .unwrap()
            );
            assert_eq!(returned.position_revision, frame.position_revision + 2);
            assert!(!frame.same_captured_placement(&returned, false));
            let only_translation = state.windows[&10]
                .only_location_events(
                    frame.input_revision,
                    returned.input_revision,
                    state.capture_floor,
                )
                .unwrap();
            assert_eq!(only_translation, i == 0);
            assert_eq!(
                frame.same_captured_placement(&returned, true) && only_translation,
                i == 0
            );
            // Ordinary input still sees the intervening native changes even on a pure round trip.
            assert!(returned.input_revision > frame.input_revision);
        }
    }

    #[test]
    fn thread_capture_ownership_admits_same_thread_siblings_and_rejects_other_threads() {
        use crate::WindowTracker;
        use windows::{
            Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            core::w,
        };

        // SAFETY: Hidden HWNDs created and destroyed on their own test threads.
        let (first, sibling) = unsafe {
            let first = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("capture source"),
                WS_POPUP,
                10,
                10,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let sibling = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("torn-off sibling"),
                WS_POPUP,
                40,
                40,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            (first, sibling)
        };

        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(first).unwrap();
        assert!(!tracked.owns_thread_capture(HWND::default()).unwrap());
        assert!(tracked.owns_thread_capture(first).unwrap());
        assert!(tracked.owns_thread_capture(sibling).unwrap());

        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: Hidden HWND owned by this dedicated worker thread.
            let other = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("other thread window"),
                    WS_POPUP,
                    20,
                    20,
                    80,
                    60,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            tx.send(other.0 as usize).unwrap();
            done_rx.recv().unwrap();
            // SAFETY: Destroys the test window created on this worker thread.
            unsafe {
                let _ = DestroyWindow(other);
            }
        });
        let other_hwnd = HWND(rx.recv().unwrap() as *mut _);
        assert!(!tracked.owns_thread_capture(other_hwnd).unwrap());
        done_tx.send(()).unwrap();
        worker.join().unwrap();

        // SAFETY: SetCapture on our own thread's sibling HWND, cancelled by cancel_capture.
        unsafe {
            SetCapture(sibling);
        }
        assert_eq!(tracked.capture_for_cleanup().unwrap(), Some(sibling));
        tracked.cancel_capture().unwrap();
        assert_eq!(tracked.capture_for_cleanup().unwrap(), None);
        // SAFETY: Releases capture and destroys both test windows created on this thread.
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(sibling);
            let _ = DestroyWindow(first);
        }
    }

    #[test]
    fn destroyed_origin_still_cancels_live_same_thread_sibling_capture() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        use windows::core::w;

        // Models a browser tab window (`origin`, e.g. torn-off Chrome window)
        // being destroyed while dragging back into a same-thread `sibling`
        // window that immediately takes mouse capture on the still-live process.
        // SAFETY: Hidden top-level windows created and destroyed on this test thread.
        let (origin, sibling) = unsafe {
            let origin = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("torn-off origin"),
                WS_POPUP,
                10,
                10,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let sibling = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("merge target sibling"),
                WS_POPUP,
                40,
                40,
                80,
                60,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            (origin, sibling)
        };

        let tracker = WindowTracker::new().unwrap();
        let tracked = tracker.track(origin).unwrap();

        // SAFETY: Destroy origin while same-thread sibling holds capture.
        unsafe {
            SetCapture(sibling);
            let _ = DestroyWindow(origin);
        }

        let observed = tracked.capture_for_cleanup().unwrap();
        let cancelled = tracked.cancel_capture();
        // SAFETY: Pure query of the current thread ID.
        let current_tid = unsafe { GetCurrentThreadId() };
        let remaining = crate::input::raw_gui_info(current_tid).unwrap().hwndCapture;

        // SAFETY: Always clean up native state before asserting so a failing test never leaks capture.
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(sibling);
        }

        assert_eq!(
            observed,
            Some(sibling),
            "destroyed origin must still observe live same-thread sibling capture"
        );
        cancelled.expect("destroyed origin must cancel live same-thread sibling capture");
        assert!(
            remaining.0.is_null(),
            "sibling capture must be cleared after WM_CANCELMODE"
        );
    }

    #[test]
    fn tracker_reuses_single_property_atom_per_slot_and_isolates_concurrent_trackers() {
        // SAFETY: hidden top-level STATIC windows owned and destroyed by this test thread.
        let (h1, h2) = unsafe {
            let h1 = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                40,
                40,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let h2 = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                40,
                40,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            (h1, h2)
        };

        let tracker_a = WindowTracker::new().unwrap();
        let tracker_b = WindowTracker::new().unwrap();
        let w1_a = tracker_a.track(h1).unwrap();
        let w2_a = tracker_a.track(h2).unwrap();
        let w1_b = tracker_b.track(h1).unwrap();

        // Within one tracker, all windows share the exact same single property
        // name while keeping distinct odd nonzero cookies.
        assert_eq!(w1_a.0.property.as_ref(), w2_a.0.property.as_ref());
        assert_ne!(w1_a.0.cookie, w2_a.0.cookie);
        // Concurrent trackers allocate distinct slot names and never clobber
        // each other's markers on the same HWND.
        assert_ne!(w1_a.0.property.as_ref(), w1_b.0.property.as_ref());
        assert!(w1_a.validate().is_ok());
        assert!(w2_a.validate().is_ok());
        assert!(w1_b.validate().is_ok());

        let slot_a = tracker_a.shared.slot;
        drop(w1_a);
        drop(w2_a);
        drop(tracker_a);
        // Dropping tracker_a releases its slot mutex immediately so the slot
        // can be reclaimed without growing the Global Atom Table across runs.
        let slot_name: Vec<u16> = format!("Local\\AnyRemote.WindowsControl.Slot.{slot_a}\0")
            .encode_utf16()
            .collect();
        // SAFETY: probe that the released slot mutex is no longer held.
        unsafe {
            SetLastError(WIN32_ERROR(0));
            let probe = CreateMutexW(None, false, PCWSTR(slot_name.as_ptr())).unwrap();
            let already_held = GetLastError() == ERROR_ALREADY_EXISTS;
            let _ = CloseHandle(probe);
            assert!(
                !already_held,
                "slot {slot_a} mutex remained held after WindowTracker drop"
            );
        }
        let tracker_c = WindowTracker::new().unwrap();
        assert!(tracker_c.shared.slot < 64);

        drop(w1_b);
        drop(tracker_b);
        drop(tracker_c);
        // SAFETY: destroy test-owned windows.
        unsafe {
            let _ = DestroyWindow(h1);
            let _ = DestroyWindow(h2);
        }
    }
}
