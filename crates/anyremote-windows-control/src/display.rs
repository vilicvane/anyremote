//! Thread-bound monitor identities and event-driven topology invalidation.
use crate::{Error, Rect, desktop::Desktop};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, w},
};

static NEXT_DISPLAY: AtomicU64 = AtomicU64::new(1);
const MAX_DISPLAYS: usize = 64;

/// An opaque monitor lifetime, unique across display trackers in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayId(u64);

impl DisplayId {
    /// Numeric correlation identity; this cannot reconstruct a control target.
    pub fn value(self) -> u64 {
        self.0
    }
}

/// One observed monitor and the physical virtual-screen coordinate system.
///
/// A topology change retires every monitor identity from that topology. Carry
/// the snapshot associated with the displayed image, not a newly read snapshot
/// relabeling an older image. Native observation and injection are not atomic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplaySnapshot {
    /// Strong tracker identity, not a reusable native monitor handle.
    pub id: DisplayId,
    /// Native monitor handle for capture interoperability; revalidate before use.
    pub monitor: HMONITOR,
    /// Half-open monitor bounds in physical screen pixels.
    pub bounds: Rect,
    /// Half-open bounds of the entire physical virtual screen, including gaps.
    pub virtual_bounds: Rect,
    /// Strictly increasing topology revision within the owning tracker.
    pub revision: u64,
    /// Windows display-device name from the observed monitor information.
    pub device_name: String,
    /// Effective horizontal and vertical DPI.
    pub dpi: [u32; 2],
    /// Whether Windows currently designates this monitor as primary.
    pub primary: bool,
}

/// Read-only native monitor facts from one topology observation.
///
/// This has no lifetime identity and cannot authorize input. A monitor handle or
/// device name may be reused after removal; equal observations cannot detect
/// removal and reappearance between queries. Use [`DisplayTracker`] when a
/// delivered topology notification must retire an existing target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayObservation {
    /// Borrowed native monitor handle; re-observe before capture interoperability.
    pub monitor: HMONITOR,
    /// Half-open monitor bounds in physical screen pixels.
    pub bounds: Rect,
    /// Half-open virtual-screen bounds, including gaps between monitors.
    pub virtual_bounds: Rect,
    /// Windows display-device name; this is not a lifetime identity.
    pub device_name: String,
    /// Effective horizontal and vertical DPI.
    pub dpi: [u32; 2],
    /// Whether Windows currently designates this monitor as primary.
    pub primary: bool,
}

/// Read up to 64 monitors without creating a window, thread or notification hook.
///
/// This synchronous read neither grants input nor establishes monitor lifetimes.
/// It is suitable for checking capture-process native facts against an external
/// authority's topology. That authority must still reject obsolete frames using
/// its own [`TrackedDisplay`] identity. Observations and capture are not atomic.
/// An empty topology returns an empty vector. Callers decide when to re-observe;
/// this function performs no polling and receives no topology notifications.
pub fn observe_displays() -> Result<Vec<DisplayObservation>, Error> {
    let native = enumerate()?;
    if native.is_empty() {
        return Ok(Vec::new());
    }
    let virtual_bounds = virtual_bounds(&native)?;
    Ok(native
        .into_iter()
        .map(|display| DisplayObservation {
            monitor: display.monitor,
            bounds: display.bounds,
            virtual_bounds,
            device_name: display.device_name,
            dpi: display.dpi,
            primary: display.primary,
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeDisplay {
    monitor: HMONITOR,
    bounds: Rect,
    device_name: String,
    dpi: [u32; 2],
    primary: bool,
}

#[derive(Default)]
struct Signals {
    changed: Cell<bool>,
    topology_event: Cell<bool>,
}

struct State {
    open: bool,
    revision: u64,
    native: Vec<NativeDisplay>,
    snapshots: Vec<DisplaySnapshot>,
}

struct Shared {
    desktop: Desktop,
    signals: Rc<Signals>,
    state: RefCell<State>,
}

impl Shared {
    fn refresh(&self) -> Result<(), Error> {
        if !self.state.borrow().open {
            return Err(Error::Closed);
        }
        if Desktop::observe()? != self.desktop {
            return Err(Error::WrongDesktop);
        }
        let native = enumerate();
        let force = native.is_ok() && self.signals.topology_event.replace(false);
        let mut state = self.state.borrow_mut();
        let revision = state.revision;
        let result = state.observe(native, force);
        if state.revision != revision {
            self.signals.changed.set(true);
        }
        result
    }
}

impl State {
    fn observe(
        &mut self,
        native: Result<Vec<NativeDisplay>, Error>,
        force: bool,
    ) -> Result<(), Error> {
        if !self.open {
            return Err(Error::Closed);
        }
        if let Err(error) = native.and_then(|native| self.update(native, force)) {
            // Native observation/geometry failures can recover, but must not
            // carry an old display lifetime across the unobserved interval.
            // Only identity or revision exhaustion permanently closes tracking.
            if matches!(error, Error::ObservationLost) {
                self.open = false;
            } else if let Err(exhausted) = self.invalidate() {
                self.open = false;
                return Err(exhausted);
            }
            return Err(error);
        }
        Ok(())
    }

    fn invalidate(&mut self) -> Result<(), Error> {
        if self.snapshots.is_empty() {
            return Ok(());
        }
        self.revision = self.revision.checked_add(1).ok_or(Error::ObservationLost)?;
        self.native.clear();
        self.snapshots.clear();
        Ok(())
    }

    fn update(&mut self, native: Vec<NativeDisplay>, force: bool) -> Result<(), Error> {
        if !force && native == self.native && self.revision != 0 {
            return Ok(());
        }
        let revision = self.revision.checked_add(1).ok_or(Error::ObservationLost)?;
        // A successful empty enumeration is a real, recoverable topology. It
        // has no coordinate system and retires the previous monitor lifetimes.
        if native.is_empty() {
            self.revision = revision;
            self.native = native;
            self.snapshots.clear();
            return Ok(());
        }
        let virtual_bounds = virtual_bounds(&native)?;
        let mut snapshots = Vec::with_capacity(native.len());
        for display in &native {
            #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
            let id = NEXT_DISPLAY
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| Error::ObservationLost)?;
            snapshots.push(DisplaySnapshot {
                id: DisplayId(id),
                monitor: display.monitor,
                bounds: display.bounds,
                virtual_bounds,
                revision,
                device_name: display.device_name.clone(),
                dpi: display.dpi,
                primary: display.primary,
            });
        }
        self.revision = revision;
        self.native = native;
        self.snapshots = snapshots;
        Ok(())
    }
}

/// Monitor observation on the creating thread's desktop.
///
/// A hidden top-level window receives display/settings broadcasts on the
/// caller's message pump. There is no worker or polling timer. Pump messages,
/// then use [`Self::take_changed`] and [`Self::refresh`]. Every snapshot also
/// re-reads topology, so omitted notifications cannot authorize stale geometry.
/// This tracker and its targets are neither `Send` nor `Sync`.
/// A failed native topology read retires previous identities; a later successful
/// refresh produces new targets instead of reviving observations across the gap.
/// A topology with no monitors is an empty directory; later display arrival can
/// be observed by the same tracker.
pub struct DisplayTracker {
    shared: Rc<Shared>,
    _notice: NoticeWindow,
}

impl DisplayTracker {
    /// Observe the calling thread's desktop and create its hidden notice window.
    /// This neither activates a display/window nor grants input permission.
    pub fn new() -> Result<Self, Error> {
        let signals = Rc::new(Signals::default());
        let shared = Rc::new(Shared {
            desktop: Desktop::observe()?,
            signals: signals.clone(),
            state: RefCell::new(State {
                open: true,
                revision: 0,
                native: Vec::new(),
                snapshots: Vec::new(),
            }),
        });
        let notice = NoticeWindow::new(signals)?;
        shared.refresh()?;
        shared.signals.changed.set(false);
        Ok(Self {
            shared,
            _notice: notice,
        })
    }

    /// Consume a coalesced delivered display/settings notification.
    /// This does not consume topology invalidation; refresh remains required.
    pub fn take_changed(&self) -> bool {
        self.shared.signals.changed.replace(false)
    }

    /// Re-read all monitors and return their current strong identities.
    /// All prior identities retire when topology changes or a display-change
    /// broadcast is delivered, even if the observed geometry returns unchanged.
    pub fn refresh(&mut self) -> Result<Vec<TrackedDisplay>, Error> {
        self.shared.refresh()?;
        Ok(self
            .shared
            .state
            .borrow()
            .snapshots
            .iter()
            .map(|snapshot| TrackedDisplay {
                shared: self.shared.clone(),
                id: snapshot.id,
                monitor: snapshot.monitor,
            })
            .collect())
    }

    /// Latest successfully observed topology revision, without querying Windows.
    pub fn revision(&self) -> u64 {
        self.shared.state.borrow().revision
    }
}

impl Drop for DisplayTracker {
    fn drop(&mut self) {
        self.shared.state.borrow_mut().open = false;
    }
}

/// A monitor identity bound to one tracker and one observed topology lifetime.
#[derive(Clone)]
pub struct TrackedDisplay {
    shared: Rc<Shared>,
    id: DisplayId,
    monitor: HMONITOR,
}

impl TrackedDisplay {
    /// Opaque lifetime identity, shared by clones.
    pub fn id(&self) -> DisplayId {
        self.id
    }

    /// Native handle for capture interoperability; revalidate before using it.
    pub fn monitor(&self) -> HMONITOR {
        self.monitor
    }

    /// Re-read topology and return this identity's current snapshot.
    /// A stale identity never becomes valid again after a later topology change.
    pub fn snapshot(&self) -> Result<DisplaySnapshot, Error> {
        self.shared.refresh()?;
        self.shared
            .state
            .borrow()
            .snapshots
            .iter()
            .find(|snapshot| snapshot.id == self.id)
            .cloned()
            .ok_or(Error::StaleTarget)
    }

    /// Revalidate this original monitor identity against current native topology.
    pub fn validate(&self) -> Result<(), Error> {
        self.snapshot().map(|_| ())
    }

    pub(crate) fn desktop(&self) -> &Desktop {
        &self.shared.desktop
    }
}

fn virtual_bounds(displays: &[NativeDisplay]) -> Result<Rect, Error> {
    let first = displays
        .first()
        .ok_or(Error::InvalidTarget("no active monitors"))?;
    let mut result = first.bounds;
    for display in displays {
        if display.bounds.width() == 0 || display.bounds.height() == 0 {
            return Err(Error::InvalidTarget("empty monitor bounds"));
        }
        result.left = result.left.min(display.bounds.left);
        result.top = result.top.min(display.bounds.top);
        result.right = result.right.max(display.bounds.right);
        result.bottom = result.bottom.max(display.bounds.bottom);
    }
    Ok(result)
}

fn enumerate() -> Result<Vec<NativeDisplay>, Error> {
    struct Enumeration {
        handles: Vec<HMONITOR>,
        overflow: bool,
    }
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: EnumDisplayMonitors calls synchronously with our live state.
        let state = unsafe { &mut *(data.0 as *mut Enumeration) };
        if state.handles.len() == MAX_DISPLAYS {
            state.overflow = true;
            return BOOL(0);
        }
        state.handles.push(monitor);
        BOOL(1)
    }
    let _dpi = crate::input::DpiScope::new()?;
    let mut enumeration = Enumeration {
        handles: Vec::new(),
        overflow: false,
    };
    // SAFETY: The callback borrows enumeration only for this synchronous call.
    let result = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&mut enumeration as *mut Enumeration) as isize),
        )
    };
    if enumeration.overflow {
        return Err(Error::InvalidTarget(
            "display enumeration exceeded 64 monitors",
        ));
    }
    result
        .ok()
        .map_err(|e| Error::native("enumerate displays", e))?;
    let mut displays = Vec::with_capacity(enumeration.handles.len());
    for monitor in enumeration.handles {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: The extended structure advertises its complete writable size.
        unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }
            .ok()
            .map_err(|e| Error::native("read display geometry", e))?;
        let end = info
            .szDevice
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(info.szDevice.len());
        let device_name = String::from_utf16(&info.szDevice[..end])
            .map_err(|_| Error::InvalidTarget("invalid display device name"))?;
        let mut dpi = [0; 2];
        // SAFETY: monitor is observed above; both outputs are valid owned integers.
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi[0], &mut dpi[1]) }
            .map_err(|e| Error::native("read display DPI", e))?;
        displays.push(NativeDisplay {
            monitor,
            bounds: info.monitorInfo.rcMonitor.into(),
            device_name,
            dpi,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    displays.sort_by(|a, b| a.device_name.cmp(&b.device_name));
    if displays
        .windows(2)
        .any(|pair| pair[0].device_name == pair[1].device_name)
    {
        return Err(Error::StateChanged);
    }
    Ok(displays)
}

struct NoticeWindow {
    hwnd: HWND,
    // This allocation stays at a fixed address until the native window is gone.
    _signals: Rc<Signals>,
}

impl NoticeWindow {
    fn new(signals: Rc<Signals>) -> Result<Self, Error> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(notice),
            lpszClassName: w!("AnyRemote.WindowsControl.DisplayNotice"),
            ..Default::default()
        };
        // SAFETY: Constant class name and process-lifetime callback. Registration
        // may already exist because another tracker owns a window of this class.
        unsafe { RegisterClassW(&class) };
        // SAFETY: No parent or visible style: this is a hidden top-level window,
        // which receives broadcasts unlike a message-only window. The callback's
        // pointer remains live until DestroyWindow finishes on this same thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class.lpszClassName,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                Some(Rc::as_ptr(&signals).cast()),
            )
        }
        .map_err(|e| Error::native("create display notice window", e))?;
        Ok(Self {
            hwnd,
            _signals: signals,
        })
    }
}

impl Drop for NoticeWindow {
    fn drop(&mut self) {
        // SAFETY: Owned window, creating thread; stop borrowing our allocation
        // even if native destruction fails unexpectedly.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn notice(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: Windows supplies a live CREATESTRUCTW for this message.
        let create = unsafe { &*(l.0 as *const CREATESTRUCTW) };
        // SAFETY: Store an opaque pointer, whose owner outlives the window.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    // SAFETY: GWLP_USERDATA is either zero or the live Rc allocation set above.
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Signals;
    if !pointer.is_null() && matches!(message, WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED)
    {
        // SAFETY: No calls can drop the creating-thread owner during this callback.
        let signals = unsafe { &*pointer };
        signals.changed.set(true);
        if matches!(message, WM_DISPLAYCHANGE | WM_DPICHANGED) {
            signals.topology_event.set(true);
        }
    }
    // SAFETY: All unhandled native messages retain their normal processing.
    unsafe { DefWindowProcW(hwnd, message, w, l) }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn test_snapshot() -> DisplaySnapshot {
    DisplaySnapshot {
        id: DisplayId(1),
        monitor: HMONITOR(std::ptr::dangling_mut()),
        bounds: Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        },
        virtual_bounds: Rect {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        revision: 2,
        device_name: "DISPLAY1".into(),
        dpi: [96; 2],
        primary: false,
    }
}
