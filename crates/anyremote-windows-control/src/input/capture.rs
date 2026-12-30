//! Capture-only identities anchored to an accepted gesture's original UI thread.
//!
//! These are deliberately not tracked windows: they grant no discovery,
//! geometry, keyboard-focus or standalone pointer-input authority.

use crate::{
    Error, TrackedWindow,
    window::{CaptureMarkerSlot, Desktop, OwnedHandle},
};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use windows::{
    Win32::{
        Foundation::{CompareObjectHandles, HANDLE, HWND, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            StationsAndDesktops::GetThreadDesktop,
            Threading::{
                GetProcessIdOfThread, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE,
                WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{
            GA_ROOT, GA_ROOTOWNER, GetAncestor, GetPropW, GetWindowThreadProcessId, IsWindow,
            RemovePropW, SetPropW,
        },
    },
    core::PCWSTR,
};

#[derive(Clone)]
pub(super) struct PointerOrigin(Arc<Origin>);

struct Origin {
    window: TrackedWindow,
    process: OwnedHandle,
    thread: OwnedHandle,
    desktop: Arc<Desktop>,
    pid: u32,
    thread_id: u32,
    hit: WindowMarker,
}

impl PointerOrigin {
    // Prepare before DOWN. Opening the thread after the origin HWND disappears
    // could accidentally bind a reused numeric thread identifier.
    #[cfg(test)]
    pub(super) fn new(window: TrackedWindow) -> Result<Self, Error> {
        let hit = window.hwnd();
        Self::from_hit(window, hit)
    }

    pub(super) fn from_hit(window: TrackedWindow, hit: HWND) -> Result<Self, Error> {
        let (_, _, desktop) = window.pointer_origin_identity()?;
        validate_descendant(&window, hit)?;
        let mut pid = 0;
        // SAFETY: Read-only identity query; the observed HWND is checked again
        // after retaining its exact process/thread and installing its marker.
        let thread_id = unsafe { GetWindowThreadProcessId(hit, Some(&mut pid)) };
        if thread_id == 0 || pid == 0 {
            return Err(Error::StaleTarget);
        }
        // SAFETY: Only query/wait access is requested for the hit's process.
        let process = OwnedHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .map_err(|error| Error::native("retain pointer origin process", error))?,
        );
        // SAFETY: Opens only the observed thread with query/wait access; the
        // original strong window identity is checked again before returning.
        let thread = OwnedHandle(
            unsafe {
                OpenThread(
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE,
                    false,
                    thread_id,
                )
            }
            .map_err(|error| Error::native("retain pointer origin thread", error))?,
        );
        // SAFETY: The query handle is retained by thread, and no mutation occurs.
        let thread_pid = unsafe { GetProcessIdOfThread(thread.0) };
        if thread_pid == 0 {
            return Err(Error::native(
                "query retained pointer thread process",
                windows::core::Error::from_thread(),
            ));
        }
        if thread_pid != pid {
            return Err(Error::StaleTarget);
        }
        let mut origin = Origin {
            hit: WindowMarker::new(&window, hit)?,
            window,
            process,
            thread,
            desktop,
            pid,
            thread_id,
        };
        if !origin.alive()? || !origin.owns_window(hit) {
            return Err(Error::StaleTarget);
        }
        origin.hit.install()?;
        let origin = Self(Arc::new(origin));
        origin.validate_hit()?;
        Ok(origin)
    }

    // Root authorization and the exact child relationship are needed for DOWN,
    // but not for observing the accepted gesture after either HWND disappears.
    pub(super) fn validate_hit(&self) -> Result<HWND, Error> {
        let hit = self.cleanup_hit()?.ok_or(Error::StaleTarget)?;
        validate_descendant(self.window(), hit)?;
        if !self.0.hit.validate(&self.0)? {
            return Err(Error::StaleTarget);
        }
        Ok(hit)
    }

    pub(super) fn cleanup_hit(&self) -> Result<Option<HWND>, Error> {
        Ok(self.0.hit.exists(&self.0)?.then(|| self.0.hit.hwnd()))
    }

    pub(super) fn window(&self) -> &TrackedWindow {
        &self.0.window
    }

    pub(super) fn thread_id(&self) -> u32 {
        self.0.thread_id
    }

    pub(super) fn same_thread(&self, other: &Self) -> bool {
        // SAFETY: Both origins retain their exact kernel thread objects, even
        // after exit. Numeric TID reuse cannot make different objects equal.
        unsafe { CompareObjectHandles(self.0.thread.0, other.0.thread.0) }.as_bool()
    }

    pub(super) fn wake_cleanup(&self) {
        self.window().wake_cleanup();
    }

    // Cleanup queries deliberately do not depend on the original HWND or
    // observer continuing to exist. The retained process/thread/desktop do.
    pub(super) fn capture(&self) -> Result<Option<HWND>, Error> {
        self.validate_observed_capture(self.0.query_capture()?)
    }

    /// When this origin's retained thread shares an attached input queue with
    /// another thread inside the exact same authorized top-level window (for
    /// example an out-of-process WebView2 child embedded inside a Tauri root),
    /// returns that capture HWND for cleanup cancellation only.
    ///
    /// Never grants routing authority or replaces [`Self::capture`] /
    /// [`Self::bind_capture`], which keep rejecting foreign-thread captures.
    pub(super) fn attached_root_capture(&self) -> Result<Option<HWND>, Error> {
        let Some(hwnd) = self.0.query_capture()? else {
            return Ok(None);
        };
        if self.0.owns_window(hwnd) {
            return Ok(None);
        }
        if self.window().validate_cleanup_identity().is_err() {
            return Ok(None);
        }
        let root = self.window().hwnd();
        let in_root = super::belongs(root, hwnd)
            // SAFETY: read-only root-owner query on the observed capture HWND.
            || unsafe { GetAncestor(hwnd, GA_ROOTOWNER) == root };
        if !in_root {
            return Ok(None);
        }
        if self.0.query_capture()? == Some(hwnd) {
            Ok(Some(hwnd))
        } else {
            Ok(None)
        }
    }

    fn validate_observed_capture(&self, observed: Option<HWND>) -> Result<Option<HWND>, Error> {
        let Some(hwnd) = observed else {
            return Ok(None);
        };
        if self.0.owns_window(hwnd) {
            return Ok(Some(hwnd));
        }
        // Destruction can race the ownership query. Only a second observation
        // of this exact retained thread can prove capture ended: a dead old HWND
        // says nothing about a live successor. Attached queues may also expose
        // another thread's capture, which grants no authority to this origin.
        match self.0.query_capture()? {
            None => Ok(None),
            Some(current) if current != hwnd || self.0.owns_window(current) => {
                Err(Error::StateChanged)
            }
            Some(_) => Err(Error::CleanupPending),
        }
    }

    pub(super) fn bind_capture(&self, hwnd: HWND) -> Result<CaptureLease, Error> {
        if hwnd.0.is_null() || self.capture()? != Some(hwnd) {
            return Err(Error::StateChanged);
        }
        let mut capture = Capture {
            origin: self.clone(),
            marker: WindowMarker::new(self.window(), hwnd)?,
        };
        capture.marker.install()?;
        let lease = CaptureLease(Arc::new(capture));
        if !lease.validate_current()? {
            return Err(Error::StateChanged);
        }
        Ok(lease)
    }
}

impl Origin {
    fn query_capture(&self) -> Result<Option<HWND>, Error> {
        if !self.alive()? {
            return Ok(None);
        }
        let observed = super::raw_gui_info(self.thread_id);
        if !self.alive()? {
            return Ok(None);
        }
        let info =
            observed.map_err(|error| Error::native("read retained thread capture", error))?;
        Ok((!info.hwndCapture.0.is_null()).then_some(info.hwndCapture))
    }

    fn alive(&self) -> Result<bool, Error> {
        if !handle_alive(self.process.0, "query pointer origin process lifetime")?
            || !self.thread_alive()?
        {
            return Ok(false);
        }
        // SAFETY: The retained live thread supplies the desktop; both handles
        // are queried only. The original opened desktop is retained separately.
        let current = unsafe { GetThreadDesktop(self.thread_id) };
        if !self.thread_alive()? {
            return Ok(false);
        }
        let current =
            current.map_err(|error| Error::native("read pointer origin desktop", error))?;
        // SAFETY: Both handles identify desktop kernel objects. Compare the
        // objects rather than desktop names or potentially different handles.
        if !unsafe { CompareObjectHandles(HANDLE(self.desktop.0.0), HANDLE(current.0)) }.as_bool() {
            return Err(Error::WrongDesktop);
        }
        Ok(true)
    }

    fn thread_alive(&self) -> Result<bool, Error> {
        handle_alive(self.thread.0, "query pointer origin thread lifetime")
    }

    fn owns_window(&self, hwnd: HWND) -> bool {
        let mut pid = 0;
        // SAFETY: A possibly destroyed HWND is a supported query input.
        (unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) }) == self.thread_id
            && pid == self.pid
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.hit.remove(self);
    }
}

fn validate_descendant(window: &TrackedWindow, hit: HWND) -> Result<(), Error> {
    window.validate()?;
    // SAFETY: A native root/child relationship is read, never modified. This
    // retains the ordinary desktop root grant without registering child HWNDs.
    if hit.0.is_null() || unsafe { GetAncestor(hit, GA_ROOT) } != window.hwnd() {
        return Err(Error::OutsideTarget);
    }
    Ok(())
}

fn handle_alive(handle: HANDLE, operation: &'static str) -> Result<bool, Error> {
    // SAFETY: The caller retains this exact query/synchronize handle.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(Error::native(
            operation,
            windows::core::Error::from_thread(),
        )),
    }
}

const LIVE: u8 = 0;
const ENDED: u8 = 1;
const STALE: u8 = 2;

#[derive(Clone)]
pub(super) struct CaptureLease(Arc<Capture>);

struct Capture {
    origin: PointerOrigin,
    marker: WindowMarker,
}

// Source and capture markers have identical lifetime rules. Only the retained
// source thread can authorize capture; neither marker grants standalone input.
struct WindowMarker {
    hwnd: usize,
    property: Arc<[u16]>,
    cookie: usize,
    _slot: CaptureMarkerSlot,
    marked: bool,
    state: AtomicU8,
}

impl CaptureLease {
    pub(super) fn hwnd(&self) -> HWND {
        self.0.marker.hwnd()
    }

    pub(super) fn thread_id(&self) -> u32 {
        self.0.origin.thread_id()
    }

    // An accepted asynchronous cancellation can outlive capture. Its original
    // recipient must finish processing or end before a new gesture is admitted.
    pub(super) fn exists(&self) -> Result<bool, Error> {
        self.0.marker.exists(&self.0.origin.0)
    }

    // A normal ended thread/window or capture handoff returns false. Observed
    // marker/identity loss is an error and cannot become valid again on reuse.
    pub(super) fn validate_current(&self) -> Result<bool, Error> {
        if !self.0.marker.validate(&self.0.origin.0)? {
            return Ok(false);
        }
        let capture = self.0.origin.capture()?;
        Ok(self.0.marker.validate(&self.0.origin.0)? && capture == Some(self.hwnd()))
    }
}

impl WindowMarker {
    fn new(window: &TrackedWindow, hwnd: HWND) -> Result<Self, Error> {
        let slot = window.capture_marker()?;
        Ok(Self {
            hwnd: hwnd.0 as usize,
            property: Arc::clone(&slot.property),
            cookie: slot.cookie,
            _slot: slot,
            marked: false,
            state: AtomicU8::new(LIVE),
        })
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as _)
    }

    fn install(&mut self) -> Result<(), Error> {
        // SAFETY: The source/capture HWND was just observed on the retained
        // thread. Our tracker owns this slot mutex exclusively across the
        // session and recycles capture indices across live markers, so any
        // prior property on this slot name belongs to an exited process and
        // is safely replaced by this fresh opaque nonzero cookie.
        unsafe {
            SetPropW(
                self.hwnd(),
                PCWSTR(self.property.as_ptr()),
                Some(HANDLE(self.cookie as _)),
            )
            .map_err(|error| Error::native("mark pointer window lifetime", error))?;
        }
        self.marked = true;
        Ok(())
    }

    // This is a completion check for already admitted messages, not renewed
    // authority. Even a stale marker can have a definitively ended recipient.
    // A live or reused HWND still goes through sticky identity validation.
    fn exists(&self, origin: &Origin) -> Result<bool, Error> {
        if !origin.alive()? {
            return Ok(false);
        }
        // SAFETY: IsWindow tolerates a destroyed HWND and does not send messages.
        if !unsafe { IsWindow(Some(self.hwnd())) }.as_bool() {
            self.state.fetch_max(ENDED, Ordering::AcqRel);
            return Ok(false);
        }
        self.validate(origin)
    }

    fn validate(&self, origin: &Origin) -> Result<bool, Error> {
        if !origin.alive()? {
            return Ok(false);
        }
        match self.state.load(Ordering::Acquire) {
            STALE => return Err(Error::StaleTarget),
            ENDED => return Ok(false),
            _ => {}
        }
        let hwnd = HWND(self.hwnd as _);
        // SAFETY: Read-only validity query tolerates a destroyed native window.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            self.state.fetch_max(ENDED, Ordering::AcqRel);
        } else if !self.matches(origin) {
            // A normal destruction can race the marker query. Only an HWND
            // that still exists with a mismatched identity is a stale lease.
            // SAFETY: A second read-only validity query tolerates destruction.
            if !origin.alive()? || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                self.state.fetch_max(ENDED, Ordering::AcqRel);
            } else {
                self.state.store(STALE, Ordering::Release);
            }
        }
        match self.state.load(Ordering::Acquire) {
            STALE => Err(Error::StaleTarget),
            ENDED => Ok(false),
            _ => Ok(true),
        }
    }

    fn matches(&self, origin: &Origin) -> bool {
        let hwnd = HWND(self.hwnd as _);
        origin.owns_window(hwnd)
            // SAFETY: The immutable property name is NUL terminated. Reading
            // an unknown/destroyed HWND cannot dereference our opaque cookie.
            && unsafe { GetPropW(hwnd, PCWSTR(self.property.as_ptr())).0 as usize == self.cookie }
    }
    fn remove(&self, origin: &Origin) {
        if !self.marked
            || self.state.load(Ordering::Acquire) != LIVE
            || !matches!(origin.alive(), Ok(true))
            || !self.matches(origin)
        {
            return;
        }
        // SAFETY: Remove only this lease's still-matching marker on the exact
        // retained process/thread lifetime. Clones share this final destructor.
        unsafe {
            let _ = RemovePropW(HWND(self.hwnd as _), PCWSTR(self.property.as_ptr()));
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.marker.remove(&self.origin.0);
    }
}

#[cfg(test)]
mod tests;
