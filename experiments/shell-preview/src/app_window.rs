//! One real APP window, with event-driven pixels and verified native activation.

use std::{
    cell::RefCell,
    collections::HashMap,
    io::Write,
    mem::size_of,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use anyremote_windows_capture::{Capture, ErrorKind, Frame, Options, Target};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Dwm::*,
        System::{LibraryLoader::GetModuleHandleW, Threading::*},
        UI::{
            Accessibility::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, w},
};

use crate::{AppView, WindowInfo};

thread_local! {
    static EVENT_TARGETS: RefCell<HashMap<usize, Weak<Events>>> = RefCell::new(HashMap::new());
}
static NEXT_NEUTRAL: AtomicU64 = AtomicU64::new(1);

struct Events {
    target: usize,
    destroyed: AtomicBool,
    wake: Arc<dyn Fn() + Send + Sync>,
}

unsafe extern "system" fn window_event(
    hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    // Out-of-context hooks run on their registering, message-pumped thread.
    // Release the registry borrow before waking a possibly reentrant owner.
    let events = EVENT_TARGETS.with(|targets| {
        targets
            .borrow()
            .get(&(hook.0 as usize))
            .and_then(Weak::upgrade)
    });
    if let Some(events) = events {
        let own_window = hwnd.0 as usize == events.target;
        if event == EVENT_SYSTEM_FOREGROUND
            || (own_window && (object == OBJID_WINDOW.0 || event < EVENT_OBJECT_CREATE))
            // This hook is PID-filtered. A hidden tab proxy becoming visible
            // or disappearing can settle foreground without another switch.
            || (object == OBJID_WINDOW.0
                && matches!(event, EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY))
        {
            if own_window && event == EVENT_OBJECT_DESTROY {
                events.destroyed.store(true, Ordering::Release);
            }
            (events.wake)();
        }
    }
}

struct Hooks {
    handles: Vec<HWINEVENTHOOK>,
    events: Arc<Events>,
}

impl Hooks {
    fn new(hwnd: HWND, pid: u32, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let mut hooks = Self {
            handles: Vec::new(),
            events: Arc::new(Events {
                target: hwnd.0 as usize,
                destroyed: AtomicBool::new(false),
                wake,
            }),
        };
        for (first, last, process) in [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_NAMECHANGE, pid),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, pid),
        ] {
            let hook = unsafe {
                SetWinEventHook(
                    first,
                    last,
                    None,
                    Some(window_event),
                    process,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            ensure!(!hook.0.is_null(), "register APP window event hook");
            EVENT_TARGETS.with(|targets| {
                targets
                    .borrow_mut()
                    .insert(hook.0 as usize, Arc::downgrade(&hooks.events));
            });
            hooks.handles.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.handles.drain(..) {
            EVENT_TARGETS.with(|targets| {
                targets.borrow_mut().remove(&(hook.0 as usize));
            });
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The sink is activatable but outside the virtual desktop and absent from the
/// taskbar. Keeping it alive while active prevents Windows from immediately
/// reactivating the source after a successful remote blur.
struct NeutralWindow {
    hwnd: HWND,
    instance: HINSTANCE,
    class: HSTRING,
}

unsafe extern "system" fn neutral_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, w, l) }
}

impl NeutralWindow {
    fn new() -> Result<Self> {
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = HSTRING::from(format!(
                "AnyRemoteAppFocusSink{}",
                NEXT_NEUTRAL.fetch_add(1, Ordering::Relaxed)
            ));
            let definition = WNDCLASSW {
                hInstance: instance,
                lpszClassName: windows::core::PCWSTR(class.as_ptr()),
                lpfnWndProc: Some(neutral_proc),
                ..Default::default()
            };
            ensure!(RegisterClassW(&definition) != 0, "register focus sink");
            let hwnd = match CreateWindowExW(
                WS_EX_TOOLWINDOW,
                &class,
                w!("AnyRemote focus sink"),
                WS_POPUP,
                GetSystemMetrics(SM_XVIRTUALSCREEN).saturating_sub(32),
                GetSystemMetrics(SM_YVIRTUALSCREEN).saturating_sub(32),
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            ) {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = UnregisterClassW(&class, Some(instance));
                    return Err(error.into());
                }
            };
            Ok(Self {
                hwnd,
                instance,
                class,
            })
        }
    }

    fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for NeutralWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(&self.class, Some(self.instance));
        }
    }
}

#[derive(Clone, Copy)]
struct Press {
    generation: u64,
    origin: [i32; 2],
}

#[derive(PartialEq, Eq)]
struct FrameGeometry {
    frame: [u32; 2],
    visible: [i32; 4],
    native: Option<[i32; 4]>,
    dpi: u32,
    minimized: bool,
}

/// At most one unpublished frame survives an ordering race between WGC and
/// DWM geometry events. Published frames are never reused after invalidation.
struct UnpublishedFrame<T> {
    value: T,
    size: [u32; 2],
    dpi: u32,
}

fn take_matching_frame<T>(
    pending: &mut Option<UnpublishedFrame<T>>,
    size: [u32; 2],
    dpi: u32,
    minimized: bool,
) -> Option<T> {
    if minimized || pending.as_ref().is_some_and(|frame| frame.dpi != dpi) {
        *pending = None;
        return None;
    }
    if pending.as_ref().is_some_and(|frame| frame.size == size) {
        pending.take().map(|frame| frame.value)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct FocusTransition {
    request: u64,
    active: bool,
    target: HWND,
    previous: HWND,
}

#[derive(Debug, PartialEq, Eq)]
enum PreviewForeground {
    Pending,
    Borrowed,
    Finished,
}

/// One validated Shell press may transfer focus after its UP has been sent.
/// This identity never makes Shell part of the APP's input window family.
struct PreviewFocus {
    hwnd: HWND,
    identity: (u32, u32),
    observed: bool,
}

impl PreviewFocus {
    fn observe(
        &mut self,
        current_identity: (u32, u32),
        matches: bool,
        visible: bool,
    ) -> PreviewForeground {
        if current_identity != self.identity {
            PreviewForeground::Finished
        } else if matches {
            self.observed = true;
            PreviewForeground::Borrowed
        } else if self.observed || !visible {
            PreviewForeground::Finished
        } else {
            // SendInput only queues the edge. A still-active APP immediately
            // after DOWN is not evidence that Shell's handoff has completed.
            PreviewForeground::Pending
        }
    }
}

fn foreground_in_transition(
    missing: bool,
    belongs: bool,
    same_process: bool,
    visible: bool,
    minimized: bool,
) -> bool {
    !minimized && (missing || (!belongs && same_process && !visible))
}

/// The external APP client owns pixels, pointer input, geometry and DPI.
/// This adapter still observes the same HWND and coordinates native focus.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Captured,
    External,
}

/// Thread-bound observation, focus and optional capture for one HWND incarnation.
pub struct AppWindow {
    mode: AppMode,
    hwnd: HWND,
    pid: u32,
    thread: u32,
    process: Process,
    hooks: Hooks,
    capture: Option<Capture>,
    neutral: NeutralWindow,
    deactivated: Option<HWND>,
    view: AppView,
    dirty: bool,
    pressed: Option<Press>,
    restoration_complete: bool,
    last_frame_geometry: Option<FrameGeometry>,
    last_empty_generation: Option<u64>,
    geometry_log: Option<std::fs::File>,
    unpublished: Option<UnpublishedFrame<Frame>>,
    pending_focus: Option<FocusTransition>,
    preview_focus: Option<PreviewFocus>,
    last_focus_request: u64,
}

impl AppWindow {
    pub fn new(
        hwnd: u64,
        pid: u32,
        mode: AppMode,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(hwnd != 0 && pid != 0, "APP target requires an HWND and PID");
        let hwnd = HWND(hwnd as usize as *mut _);
        let process = Process(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .context("open APP lifetime handle")?,
        );
        ensure!(
            unsafe { WaitForSingleObject(process.0, 0) } == WAIT_TIMEOUT,
            "APP process already exited"
        );
        let (thread, actual_pid) = identity(hwnd);
        ensure!(
            actual_pid == pid && thread != 0 && unsafe { IsWindow(Some(hwnd)).as_bool() },
            "APP HWND does not belong to requested PID"
        );
        ensure!(
            unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd,
            "APP observation requires a top-level window"
        );
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let hooks = Hooks::new(hwnd, pid, wake.clone())?;
        let capture = match mode {
            AppMode::Captured => Some(Capture::start(
                Target::Window(hwnd),
                Options::default(),
                move || wake(),
            )?),
            AppMode::External => None,
        };
        let neutral = NeutralWindow::new()?;
        let geometry_log = std::env::var_os("ANYREMOTE_APP_GEOMETRY_LOG")
            .map(|path| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
            })
            .transpose()
            .context("open optional APP geometry diagnostic log")?;
        Ok(Self {
            mode,
            hwnd,
            pid,
            thread,
            process,
            hooks,
            capture,
            neutral,
            deactivated: None,
            view: AppView {
                info: WindowInfo {
                    hwnd: hwnd.0 as u64,
                    pid,
                    generation: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            dirty: true,
            pressed: None,
            restoration_complete: true,
            last_frame_geometry: None,
            last_empty_generation: None,
            geometry_log,
            unpublished: None,
            pending_focus: None,
            preview_focus: None,
            last_focus_request: 0,
        })
    }

    fn alive(&self) -> bool {
        !self.view.info.closed
            && !self.hooks.events.destroyed.load(Ordering::Acquire)
            && unsafe { WaitForSingleObject(self.process.0, 0) } == WAIT_TIMEOUT
            && identity(self.hwnd) == (self.thread, self.pid)
            && unsafe { IsWindow(Some(self.hwnd)).as_bool() }
            && !self.capture.as_ref().is_some_and(Capture::is_closed)
    }

    /// Only explicit child/owner relationships enroll a window. A browser's
    /// unrelated top-level window can share the same process without belonging.
    fn belongs(&self, candidate: HWND) -> bool {
        if candidate.0.is_null() || identity(candidate).1 != self.pid {
            return false;
        }
        let mut current = unsafe { GetAncestor(candidate, GA_ROOT) };
        for _ in 0..64 {
            if current == self.hwnd {
                return true;
            }
            if current.0.is_null() || identity(current).1 != self.pid {
                return false;
            }
            let Ok(owner) = (unsafe { GetWindow(current, GW_OWNER) }) else {
                return false;
            };
            if owner == current {
                return false;
            }
            current = owner;
        }
        false
    }

    fn clear_pixels(&mut self) {
        self.view.width = 0;
        self.view.height = 0;
        self.view.bgra.clear();
        self.view.capture_timestamp_100ns = 0;
    }

    fn record_geometry(&mut self, value: serde_json::Value) -> Result<()> {
        eprintln!("{value}");
        if let Some(log) = &mut self.geometry_log {
            writeln!(log, "{value}")?;
            log.flush()?;
        }
        Ok(())
    }

    fn observe(&mut self) -> Result<()> {
        let previous = self.view.info.clone();
        let mut cancel = false;
        if !self.alive() {
            self.view.info.closed = true;
            self.view.info.active = false;
            self.view.info.focus_transition = false;
            self.preview_focus = None;
            self.capture = None;
            self.unpublished = None;
            self.clear_pixels();
            cancel = true;
        } else {
            self.view.info.title = window_title(self.hwnd);
            self.view.info.minimized = unsafe { IsIconic(self.hwnd).as_bool() };
            let foreground = unsafe { GetForegroundWindow() };
            self.view.info.active = self.belongs(foreground);
            let preview_foreground = self.observe_preview_focus(foreground);
            self.view.info.focus_transition = foreground_in_transition(
                foreground.0.is_null(),
                self.view.info.active,
                identity(foreground).1 == self.pid,
                unsafe { IsWindowVisible(foreground).as_bool() },
                self.view.info.minimized,
            ) || (!self.view.info.minimized
                && preview_foreground);
            if previous.active != self.view.info.active
                || previous.focus_transition != self.view.info.focus_transition
            {
                self.record_geometry(serde_json::json!({
                    "event":"app_focus_observed", "foreground":foreground.0 as u64,
                    "foreground_pid":identity(foreground).1,
                    "foreground_visible":unsafe { IsWindowVisible(foreground).as_bool() },
                    "active":self.view.info.active,
                    "transition":self.view.info.focus_transition,
                    "managed_preview":preview_foreground,
                }))?;
            }
            let bounds = window_rect(self.hwnd)?;
            self.view.info.rect = [bounds.left, bounds.top, bounds.right, bounds.bottom];
            self.view.info.dpi = unsafe { GetDpiForWindow(self.hwnd) };
            if previous.rect != self.view.info.rect || previous.dpi != self.view.info.dpi {
                self.view.info.generation += 1;
                if extent(previous.rect) != extent(self.view.info.rect)
                    || previous.dpi != self.view.info.dpi
                {
                    self.record_geometry(serde_json::json!({
                        "event":"app_pixels_invalidated", "hwnd":self.view.info.hwnd,
                        "before_rect":previous.rect, "rect":self.view.info.rect,
                        "before_dpi":previous.dpi, "dpi":self.view.info.dpi,
                        "cached_size":[self.view.width,self.view.height],
                        "cached_timestamp":self.view.capture_timestamp_100ns,
                        "generation":self.view.info.generation,
                    }))?;
                    // A position-only move changes input coordinates but not
                    // captured pixels. Resizes/DPI changes need a matching frame.
                    self.clear_pixels();
                    cancel = true;
                }
            }
            if self.view.info.minimized {
                self.clear_pixels();
                cancel = true;
            }
            if previous.active && !self.view.info.active {
                cancel = true;
            }
        }
        if previous.active != self.view.info.active {
            self.view.info.focus_revision += 1;
        }
        self.reconcile_focus()?;
        self.dirty |= previous != self.view.info;
        if cancel {
            self.cancel_pointer()?;
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Option<AppView>> {
        self.observe()?;
        if let Some(capture) = self.capture.as_mut() {
            match capture.try_frame() {
                Ok(Some(frame)) => {
                    let size = frame.size();
                    let mut native = RECT::default();
                    let native = unsafe { GetWindowRect(self.hwnd, &mut native) }
                        .ok()
                        .map(|()| [native.left, native.top, native.right, native.bottom]);
                    let geometry = FrameGeometry {
                        frame: size,
                        visible: self.view.info.rect,
                        native,
                        dpi: self.view.info.dpi,
                        minimized: self.view.info.minimized,
                    };
                    if self.last_frame_geometry.as_ref() != Some(&geometry) {
                        self.record_geometry(serde_json::json!({
                                "event":"app_frame_geometry", "hwnd":self.view.info.hwnd,
                                "frame_size":size, "dwm_rect":geometry.visible,
                                "native_rect":geometry.native, "dpi":geometry.dpi,
                                "minimized":geometry.minimized,
                                "accepted":!geometry.minimized && size == extent(geometry.visible),
                                "timestamp":frame.timestamp_100ns(), "generation":self.view.info.generation,
                            }))?;
                        self.last_frame_geometry = Some(geometry);
                    }
                    self.unpublished = Some(UnpublishedFrame {
                        value: frame,
                        size,
                        dpi: self.view.info.dpi,
                    });
                }
                Ok(None) => {
                    if self.view.width == 0
                        && self.last_empty_generation != Some(self.view.info.generation)
                    {
                        self.last_empty_generation = Some(self.view.info.generation);
                        self.record_geometry(serde_json::json!({
                                "event":"app_frame_pending", "hwnd":self.view.info.hwnd,
                                "rect":self.view.info.rect, "dpi":self.view.info.dpi,
                                "minimized":self.view.info.minimized, "generation":self.view.info.generation,
                            }))?;
                    }
                }
                Err(error) if error.kind() == ErrorKind::SourceClosed => {
                    self.observe()?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(frame) = take_matching_frame(
            &mut self.unpublished,
            extent(self.view.info.rect),
            self.view.info.dpi,
            self.view.info.minimized,
        ) {
            let size = frame.size();
            self.view.bgra = frame.read_bgra()?;
            self.view.width = size[0];
            self.view.height = size[1];
            self.view.capture_timestamp_100ns = frame.timestamp_100ns();
            self.dirty = true;
        }
        if std::mem::take(&mut self.dirty) {
            Ok(Some(self.view.clone()))
        } else {
            Ok(None)
        }
    }

    pub fn focus(&mut self, active: bool, request: u64) -> Result<()> {
        // A focus boundary always terminates this adapter's previous gesture,
        // even if the target is already active or the request is a replay.
        let release = self.cancel_pointer();
        self.preview_focus = None;
        // Remember attempted requests even when the OS rejects activation.
        // Replayed/older requests must not undo a more recent local blur.
        if request <= self.last_focus_request && request != 0 {
            return release;
        }
        self.last_focus_request = self.last_focus_request.max(request);
        let had_pending = self.pending_focus.take().is_some();
        let result = release.and_then(|()| self.begin_focus(active, request, had_pending));
        if result.is_err() {
            // Explicit failure settles this request too. Accepted but pending
            // requests keep the old public ack until actual foreground changes.
            self.pending_focus = None;
            acknowledge_focus(&mut self.view.info, request);
            self.dirty = true;
            if unsafe { GetForegroundWindow() } != self.neutral.hwnd {
                self.neutral.hide();
            }
        }
        result
    }

    fn begin_focus(&mut self, active: bool, request: u64, had_pending: bool) -> Result<()> {
        self.observe()?;
        ensure!(self.alive(), "APP window closed");
        self.restoration_complete = false;
        let foreground = unsafe { GetForegroundWindow() };
        let already_active = self.belongs(foreground);
        if !self.view.info.focus_transition
            && ((!had_pending && active == already_active)
                || (!active && !already_active && foreground != self.neutral.hwnd))
        {
            acknowledge_focus(&mut self.view.info, request);
            self.dirty = true;
            return Ok(());
        }
        if active {
            ensure!(
                unsafe { IsWindowEnabled(self.hwnd).as_bool() },
                "APP root disabled by a modal window"
            );
            unsafe {
                if IsIconic(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                }
            }
        } else {
            if already_active {
                self.deactivated = Some(foreground);
            }
            unsafe {
                // Reposition after topology changes so this never covers UI.
                SetWindowPos(
                    self.neutral.hwnd,
                    None,
                    GetSystemMetrics(SM_XVIRTUALSCREEN).saturating_sub(32),
                    GetSystemMetrics(SM_YVIRTUALSCREEN).saturating_sub(32),
                    1,
                    1,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
                let _ = ShowWindow(self.neutral.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        let target = if active { self.hwnd } else { self.neutral.hwnd };
        self.pending_focus = Some(FocusTransition {
            request,
            active,
            target,
            previous: foreground,
        });
        let caller_thread = unsafe { GetCurrentThreadId() };
        let target_thread = identity(target).0;
        let accepted = unsafe { SetForegroundWindow(target).as_bool() };
        let immediate = unsafe { GetForegroundWindow() };
        // Cross-queue activation completes asynchronously. This bounded no-op
        // is a completion diagnostic, not a pacing delay or input attachment.
        // The neutral window uses our own queue and must keep pumping normally.
        let responsive = if accepted && immediate != target && target_thread != caller_thread {
            Some(
                unsafe {
                    SendMessageTimeoutW(
                        target,
                        WM_NULL,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        200,
                        None,
                    )
                }
                .0 != 0,
            )
        } else {
            None
        };
        let after = unsafe { GetForegroundWindow() };
        self.record_geometry(serde_json::json!({
            "event":"app_focus_native", "request":request, "active":active,
            "accepted":accepted, "caller_thread":caller_thread, "target_thread":target_thread,
            "target":target.0 as u64, "before":foreground.0 as u64,
            "immediate":immediate.0 as u64, "after":after.0 as u64,
            "responsive":responsive,
        }))?;
        self.observe()?;
        ensure!(
            accepted || (!self.view.info.focus_transition && self.view.info.active == active),
            "Windows rejected APP foreground {} (before={}, after={})",
            if active { "activation" } else { "deactivation" },
            foreground.0 as u64,
            after.0 as u64
        );
        Ok(())
    }

    fn reconcile_focus(&mut self) -> Result<()> {
        // Do not acknowledge a transient NULL/hidden proxy as a user-visible
        // focus decision. Raw active still blocks input until the family owns it.
        if self.view.info.focus_transition {
            return Ok(());
        }
        let Some(pending) = self.pending_focus else {
            return Ok(());
        };
        let foreground = unsafe { GetForegroundWindow() };
        let confirmed = if pending.active {
            self.view.info.active
        } else {
            !self.view.info.active && !foreground.0.is_null()
        };
        let superseded = self.view.info.closed
            || (!foreground.0.is_null()
                && foreground != pending.previous
                && foreground != pending.target
                && foreground != self.neutral.hwnd
                && !self.belongs(foreground));
        if !confirmed && !superseded {
            return Ok(());
        }
        self.pending_focus = None;
        acknowledge_focus(&mut self.view.info, pending.request);
        self.dirty = true;
        self.record_geometry(serde_json::json!({
            "event":"app_focus_settled", "request":pending.request,
            "requested_active":pending.active, "actual_active":self.view.info.active,
            "confirmed":confirmed, "foreground":foreground.0 as u64,
            "focus_revision":self.view.info.focus_revision,
            "focus_ack_revision":self.view.info.focus_ack_revision,
        }))?;
        if foreground != self.neutral.hwnd {
            // Keep an accepted pending sink visible until actual completion;
            // hiding it immediately would revoke its asynchronous activation.
            self.neutral.hide();
            self.deactivated = None;
        }
        Ok(())
    }

    pub fn pointer(&mut self, generation: u64, x: i32, y: i32, down: Option<bool>) -> Result<()> {
        ensure!(
            self.mode == AppMode::Captured,
            "APP pointer input is owned by the external APP client"
        );
        let result = self.pointer_inner(generation, x, y, down);
        if result.is_err() {
            // The caller's preview gesture has separate ownership. Never rely
            // on its cleanup to release this APP gesture after a rejected edge.
            self.cancel_pointer()?;
        }
        result
    }

    fn pointer_inner(&mut self, generation: u64, x: i32, y: i32, down: Option<bool>) -> Result<()> {
        self.observe()?;
        ensure!(self.alive(), "APP window closed");
        if down == Some(false) && self.pressed.is_none() {
            return Ok(());
        }
        let press = self.pressed;
        if let Some(press) = press {
            ensure!(
                (press.generation..=self.view.info.generation).contains(&generation),
                "stale APP drag generation"
            );
        } else {
            ensure!(
                generation == self.view.info.generation,
                "stale APP frame generation"
            );
            ensure!(
                self.view.width > 0 && self.view.height > 0 && !self.view.info.minimized,
                "APP frame is not ready"
            );
            ensure!(
                x >= 0 && y >= 0 && x < self.view.width as i32 && y < self.view.height as i32,
                "APP point outside displayed pixels"
            );
        }
        ensure!(self.view.info.active, "APP is not the foreground window");
        let origin = press
            .map(|press| press.origin)
            .unwrap_or([self.view.info.rect[0], self.view.info.rect[1]]);
        let point = screen_point(origin, x, y)?;
        if press.is_none() {
            let hit = unsafe { WindowFromPoint(point) };
            ensure!(
                hit == self.hwnd || unsafe { IsChild(self.hwnd, hit).as_bool() },
                "APP point is obscured by another window"
            );
            ensure!(
                identity(hit).1 == self.pid,
                "APP hit target changed process"
            );
        }
        if down == Some(true) {
            ensure!(
                press.is_none() && unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0,
                "left button already held"
            );
        }
        move_to(point)?;
        if let Some(down) = down {
            mouse_button(down)?;
            self.pressed = down.then_some(Press { generation, origin });
            if down {
                self.restoration_complete = false;
            }
        }
        Ok(())
    }

    pub fn cancel_pointer(&mut self) -> Result<()> {
        if self.pressed.is_none() {
            return Ok(());
        }
        let mut cancellation_error = None;
        if !self.hooks.events.destroyed.load(Ordering::Acquire)
            && unsafe { WaitForSingleObject(self.process.0, 0) } == WAIT_TIMEOUT
            && identity(self.hwnd) == (self.thread, self.pid)
            && unsafe { IsWindow(Some(self.hwnd)).as_bool() }
        {
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetGUIThreadInfo(self.thread, &mut gui) }.is_ok()
                && self.belongs(gui.hwndCapture)
                && gui.hwndCapture != self.hwnd
            {
                cancellation_error = cancel_mode(gui.hwndCapture).err();
            }
            if let Err(error) = cancel_mode(self.hwnd) {
                cancellation_error = Some(error);
            }
        }
        // WM_CANCELMODE cancels native button/menu/move loops before the paired
        // UP; don't invent Escape or release a button this adapter never pressed.
        mouse_button(false)?;
        self.pressed = None;
        cancellation_error.map_or(Ok(()), Err)
    }

    pub fn set_dpi_request(&mut self, dpi: u32, error: Option<String>) {
        if self.view.info.requested_dpi != dpi || self.view.info.dpi_error != error {
            self.view.info.requested_dpi = dpi;
            self.view.info.dpi_error = error;
            self.dirty = true;
        }
    }

    /// Called only after a validated preview DOWN was accepted by SendInput.
    pub fn begin_preview_focus(&mut self, hwnd: HWND, thread: u32, pid: u32) {
        self.preview_focus = Some(PreviewFocus {
            hwnd,
            identity: (thread, pid),
            observed: false,
        });
        self.restoration_complete = false;
    }

    fn observe_preview_focus(&mut self, foreground: HWND) -> bool {
        let Some(mut preview) = self.preview_focus.take() else {
            return false;
        };
        let matches =
            foreground == preview.hwnd || unsafe { IsChild(preview.hwnd, foreground).as_bool() };
        let state = preview.observe(identity(preview.hwnd), matches, unsafe {
            IsWindowVisible(preview.hwnd).as_bool()
        });
        if state != PreviewForeground::Finished {
            self.preview_focus = Some(preview);
        }
        state == PreviewForeground::Borrowed
    }

    /// Local retirement may precede Shell consuming DOWN/UP and native hide.
    /// Wait for that actual hide or a completed borrowed foreground handoff.
    /// A hidden panel still holding foreground remains a transition until leave.
    pub fn retire_preview_focus(&mut self) {
        self.observe_preview_focus(unsafe { GetForegroundWindow() });
    }

    pub fn restore(&mut self) -> Result<()> {
        self.preview_focus = None;
        if self.restoration_complete {
            return Ok(());
        }
        let release = self.cancel_pointer();
        let pending = self.pending_focus.take();
        let foreground = unsafe { GetForegroundWindow() };
        if foreground == self.neutral.hwnd
            || (pending.is_some_and(|pending| pending.target == self.neutral.hwnd)
                && self.belongs(foreground))
        {
            let target = self
                .deactivated
                .filter(|target| self.alive() && self.belongs(*target))
                .unwrap_or(self.hwnd);
            if self.alive()
                && unsafe { IsWindowVisible(target).as_bool() && IsWindowEnabled(target).as_bool() }
            {
                unsafe {
                    let _ = SetForegroundWindow(target);
                    if GetForegroundWindow() == self.neutral.hwnd
                        && identity(target).0 != GetCurrentThreadId()
                    {
                        let _ = SendMessageTimeoutW(
                            target,
                            WM_NULL,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG | SMTO_BLOCK,
                            200,
                            None,
                        );
                    }
                }
                ensure!(
                    unsafe { GetForegroundWindow() } != self.neutral.hwnd,
                    "could not release owned foreground sink"
                );
            }
        }
        self.neutral.hide();
        self.deactivated = None;
        release?;
        ensure!(
            unsafe { GetForegroundWindow() } != self.neutral.hwnd,
            "foreground sink remains active after restore"
        );
        // The restore itself can change native foreground. Publish that final
        // revision as part of settling the old lease, before a new client starts.
        self.observe()?;
        acknowledge_focus(&mut self.view.info, self.last_focus_request);
        self.dirty = true;
        self.restoration_complete = true;
        Ok(())
    }
}

fn acknowledge_focus(info: &mut WindowInfo, request: u64) {
    if request >= info.focus_ack {
        info.focus_ack = request;
        info.focus_ack_revision = info.focus_revision;
    }
}

impl Drop for AppWindow {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn identity(hwnd: HWND) -> (u32, u32) {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread, pid)
}

fn window_title(hwnd: HWND) -> String {
    let mut title = [0u16; 4096];
    let count = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
    String::from_utf16_lossy(&title[..count])
}

fn window_rect(hwnd: HWND) -> Result<RECT> {
    let mut rect = RECT::default();
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .is_err()
    {
        unsafe {
            GetWindowRect(hwnd, &mut rect)?;
        }
    }
    Ok(rect)
}

fn extent(rect: [i32; 4]) -> [u32; 2] {
    [
        rect[2].saturating_sub(rect[0]).max(0) as u32,
        rect[3].saturating_sub(rect[1]).max(0) as u32,
    ]
}

fn screen_point(origin: [i32; 2], x: i32, y: i32) -> Result<POINT> {
    Ok(POINT {
        x: origin[0].checked_add(x).context("APP screen x overflow")?,
        y: origin[1].checked_add(y).context("APP screen y overflow")?,
    })
}

fn inject(input: INPUT) -> Result<()> {
    ensure!(
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1,
        "APP SendInput was rejected"
    );
    Ok(())
}

fn move_to(point: POINT) -> Result<()> {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let dx = i64::from(point.x) - i64::from(left);
    let dy = i64::from(point.y) - i64::from(top);
    ensure!(
        width > 1
            && height > 1
            && (0..i64::from(width)).contains(&dx)
            && (0..i64::from(height)).contains(&dy),
        "APP point outside virtual screen"
    );
    inject(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: (dx * 65535 / i64::from(width - 1)) as i32,
                dy: (dy * 65535 / i64::from(height - 1)) as i32,
                dwFlags: MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_MOVE_NOCOALESCE,
                ..Default::default()
            },
        },
    })
}

fn mouse_button(down: bool) -> Result<()> {
    inject(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: if down {
                    MOUSEEVENTF_LEFTDOWN
                } else {
                    MOUSEEVENTF_LEFTUP
                },
                ..Default::default()
            },
        },
    })
}

fn cancel_mode(hwnd: HWND) -> Result<()> {
    // An unresponsive source must not block the capture/input owner forever.
    let result = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_CANCELMODE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            200,
            None,
        )
    };
    ensure!(
        result.0 != 0,
        "APP did not acknowledge cancellation within 200 ms"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_focus() -> PreviewFocus {
        PreviewFocus {
            hwnd: HWND(42_usize as *mut _),
            identity: (70, 80),
            observed: false,
        }
    }

    #[test]
    fn managed_shell_handoff_survives_up_and_retirement_until_foreground_leaves() {
        let mut preview = preview_focus();
        // Queued DOWN has not reached Shell yet. Keep the identity armed without
        // classifying the currently focused APP or an external window as Shell.
        assert_eq!(
            preview.observe((70, 80), false, true),
            PreviewForeground::Pending
        );
        assert_eq!(
            preview.observe((70, 80), true, true),
            PreviewForeground::Borrowed
        );
        // Native hide/normal Blur can arrive after UP but before APP activation.
        assert_eq!(
            preview.observe((70, 80), true, false),
            PreviewForeground::Borrowed
        );
        assert_eq!(
            preview.observe((70, 80), false, false),
            PreviewForeground::Finished
        );
    }

    #[test]
    fn other_windows_in_explorer_are_not_managed_foreground() {
        let mut preview = preview_focus();
        assert_eq!(
            preview.observe((70, 80), false, true),
            PreviewForeground::Pending
        );
        assert_eq!(
            preview.observe((70, 80), false, false),
            PreviewForeground::Finished
        );

        let mut preview = preview_focus();
        assert_eq!(
            preview.observe((70, 80), true, true),
            PreviewForeground::Borrowed
        );
        // Same process identity does not enroll an unrelated foreground HWND.
        assert_eq!(
            preview.observe((70, 80), false, true),
            PreviewForeground::Finished
        );
    }

    #[test]
    fn managed_shell_identity_changes_end_the_handoff_even_at_the_same_hwnd() {
        for identity in [(0, 0), (71, 80), (70, 81)] {
            let mut preview = preview_focus();
            assert_eq!(
                preview.observe(identity, true, true),
                PreviewForeground::Finished
            );
        }
    }

    #[test]
    fn queued_down_up_blur_does_not_end_shell_handoff_before_native_input_runs() {
        let mut preview = preview_focus();
        // DOWN and UP were accepted, followed by ordinary Blur in one source
        // command drain. Retiring capture cannot establish native completion.
        for _ in 0..3 {
            assert_eq!(
                preview.observe((70, 80), false, true),
                PreviewForeground::Pending
            );
        }
        // Explorer consumes that already-queued click after retirement.
        assert_eq!(
            preview.observe((70, 80), true, true),
            PreviewForeground::Borrowed
        );
        assert_eq!(
            preview.observe((70, 80), true, false),
            PreviewForeground::Borrowed
        );
        assert_eq!(
            preview.observe((70, 80), false, false),
            PreviewForeground::Finished
        );
    }

    #[test]
    fn hidden_tab_handoff_does_not_enroll_unrelated_visible_windows() {
        assert!(foreground_in_transition(false, false, true, false, false));
        assert!(foreground_in_transition(true, false, false, false, false));
        assert!(!foreground_in_transition(false, false, true, true, false));
        assert!(!foreground_in_transition(false, false, false, false, false));
        assert!(!foreground_in_transition(false, true, true, true, false));
        assert!(!foreground_in_transition(false, false, true, false, true));
    }

    #[test]
    fn settled_focus_keeps_its_revision_when_later_native_focus_changes() {
        let mut info = WindowInfo {
            focus_revision: 11,
            ..Default::default()
        };
        acknowledge_focus(&mut info, 5);
        info.focus_revision = 12;
        acknowledge_focus(&mut info, 4);
        assert_eq!((info.focus_ack, info.focus_ack_revision), (5, 11));
        // Cancelling/restoring the current lease deliberately advances its
        // baseline after observing the resulting native foreground.
        acknowledge_focus(&mut info, 5);
        assert_eq!((info.focus_ack, info.focus_ack_revision), (5, 12));
    }

    #[test]
    fn pointer_origin_preserves_negative_desktop_coordinates() {
        let point = screen_point([-1920, -200], 150, -25).unwrap();
        assert_eq!([point.x, point.y], [-1770, -225]);
        assert!(screen_point([i32::MAX, 0], 1, 0).is_err());
    }

    #[test]
    fn position_changes_do_not_change_capture_extent() {
        assert_eq!(extent([-800, -400, 200, 300]), extent([20, 30, 1020, 730]));
        assert_eq!(extent([0, 0, 800, 500]), [800, 500]);
    }

    #[test]
    fn unpublished_frame_survives_late_geometry_without_another_capture_event() {
        let mut pending = Some(UnpublishedFrame {
            value: "192-DPI frame",
            size: [1138, 629],
            dpi: 192,
        });
        assert!(take_matching_frame(&mut pending, [1146, 633], 192, false).is_none());
        assert!(pending.is_some());
        assert_eq!(
            take_matching_frame(&mut pending, [1138, 629], 192, false),
            Some("192-DPI frame")
        );
        // Once published, it cannot be recycled into a later incarnation.
        assert!(take_matching_frame(&mut pending, [1138, 629], 192, false).is_none());
    }

    #[test]
    fn geometry_before_frame_and_dpi_change_have_distinct_lifetimes() {
        let mut pending = None;
        assert!(take_matching_frame::<&str>(&mut pending, [1138, 629], 192, false).is_none());
        pending = Some(UnpublishedFrame {
            value: "new",
            size: [1138, 629],
            dpi: 192,
        });
        assert_eq!(
            take_matching_frame(&mut pending, [1138, 629], 192, false),
            Some("new")
        );
        pending = Some(UnpublishedFrame {
            value: "old",
            size: [566, 313],
            dpi: 96,
        });
        assert!(take_matching_frame(&mut pending, [1138, 629], 192, false).is_none());
        assert!(pending.is_none());
        assert!(take_matching_frame(&mut pending, [566, 313], 96, false).is_none());
    }
}
