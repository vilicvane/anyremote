//! Nonblocking owner of one target-thread text lease.
use crate::{
    bridge::{Bridge, unique},
    ipc::wide,
    uia::{FocusEditability, UiaClient},
};
use anyremote_text::{Context, Failure, FailureKind, Operation, Reply};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use std::{
    cell::Cell,
    collections::VecDeque,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{StationsAndDesktops::*, Threading::*},
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::*,
        },
    },
    core::PCWSTR,
};

/// Options for a matching, explicitly installed TIP.
#[derive(Clone, Debug)]
pub struct Options {
    /// Absolute path of the deployment package's text service DLL.
    pub tip_dll: PathBuf,
    /// Total deadline for one dispatch plus its edit grant; at most 30 seconds.
    pub deadline: Duration,
}
/// Error before asynchronous native execution begins.
#[derive(Debug)]
pub enum Error {
    /// The session has been revoked or stopped.
    Closed,
    /// Bounded pending work or results have not been consumed.
    QueueFull,
    /// Invalid text transaction.
    InvalidRequest(anyremote_text::Error),
    /// Target or installation failed local validation.
    InvalidTarget(String),
    /// Windows failure with its original HRESULT.
    Native {
        /// Operation that failed.
        operation: &'static str,
        /// Original Windows error.
        source: windows::core::Error,
    },
    /// Worker startup or filesystem failure.
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Original system error.
        source: std::io::Error,
    },
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("text session closed"),
            Self::QueueFull => f.write_str("text session queue full"),
            Self::InvalidRequest(error) => error.fmt(f),
            Self::InvalidTarget(detail) => detail.fmt(f),
            Self::Native { operation, source } => write!(f, "{operation}: {source}"),
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidRequest(error) => Some(error),
            Self::Native { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
/// Whether the TIP confirmed relinquishing native text ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cleanup {
    /// Composition ended and profile restored, or the original process exited.
    Complete,
    /// No safe acknowledgement; a new owner must not assume cleanup.
    Pending,
}
/// An asynchronous session event. Terminal requests are never coalesced.
#[derive(Debug)]
pub enum Event {
    /// The TIP accepted this lease.
    Ready {
        /// Initial context.
        context: Context,
        /// Matching before/after source geometry, if available.
        geometry: Option<WindowSnapshot>,
    },
    /// Latest context observation; consecutive unconsumed observations coalesce.
    Context {
        /// Current native text state.
        context: Context,
        /// Matching before/after source geometry.
        geometry: Option<WindowSnapshot>,
    },
    /// The single terminal result for an accepted request ID.
    Completed {
        /// Caller request ID.
        request: u64,
        /// Native outcome and state after the operation.
        reply: Reply,
        /// Matching before/after source geometry.
        geometry: Option<WindowSnapshot>,
    },
    /// The lease accepts no new work. Pending may be followed by Complete
    /// when the retained original process exits or its TIP confirms cleanup.
    Closed {
        /// Confirmed or unresolved cleanup.
        cleanup: Cleanup,
    },
    /// Opening or background observation failed; the session is being revoked.
    Failed {
        /// Typed cause.
        failure: Failure,
        /// Additional diagnostics, without document text.
        detail: String,
    },
}
// SAFETY: WindowSnapshot contains immutable measurements and borrowed HWND
// values, not COM objects. Consumers must validate their retained target lease.
unsafe impl Send for Event {}

struct Signal(HANDLE);
// SAFETY: Win32 event handles support cross-thread wait/set and outlive users.
unsafe impl Send for Signal {}
// SAFETY: kernel event operations are thread safe and closing is exclusive Drop.
unsafe impl Sync for Signal {}
impl Signal {
    fn new(name: Option<&str>, manual: bool) -> Result<Self, Error> {
        let name = name.map(wide);
        // SAFETY: optional name storage is live, security attributes default.
        let handle = unsafe {
            CreateEventW(
                None,
                manual,
                false,
                name.as_ref()
                    .map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr())),
            )
        }
        .map_err(|source| Error::Native {
            operation: "create text event",
            source,
        })?;
        // SAFETY: read immediately after CreateEventW.
        if name.is_some() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: discard only the duplicate handle acquired above.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(Error::InvalidTarget("text lease event collision".into()));
        }
        Ok(Self(handle))
    }
    fn set(&self) {
        // SAFETY: this event is retained by self.
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
    fn reset(&self) {
        // SAFETY: this event is retained by self.
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }
}
impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: exactly one owned handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
#[derive(Default)]
struct Queue {
    commands: VecDeque<(u64, Operation)>,
    events: VecDeque<Event>,
    context: Option<Event>,
    refresh: bool,
    highest: u64,
    outstanding: usize,
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionStage {
    Opening = 0,
    ProfileEnable = 1,
    Attach = 2,
    InitialSnapshot = 3,
    RetryDetach = 4,
    RetryAttach = 5,
    Idle = 6,
    Invoke = 7,
    RebindDetach = 8,
    RebindAttach = 9,
    RefreshSnapshot = 10,
    UnicodeProbe = 11,
    UnicodeInsert = 12,
    Detach = 13,
    DropBridge = 14,
    ObserveRelease = 15,
    Finished = 16,
}

impl SessionStage {
    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Opening,
            1 => Self::ProfileEnable,
            2 => Self::Attach,
            3 => Self::InitialSnapshot,
            4 => Self::RetryDetach,
            5 => Self::RetryAttach,
            6 => Self::Idle,
            7 => Self::Invoke,
            8 => Self::RebindDetach,
            9 => Self::RebindAttach,
            10 => Self::RefreshSnapshot,
            11 => Self::UnicodeProbe,
            12 => Self::UnicodeInsert,
            13 => Self::Detach,
            14 => Self::DropBridge,
            15 => Self::ObserveRelease,
            _ => Self::Finished,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::ProfileEnable => "profile_enable",
            Self::Attach => "attach",
            Self::InitialSnapshot => "initial_snapshot",
            Self::RetryDetach => "retry_detach",
            Self::RetryAttach => "retry_attach",
            Self::Idle => "idle",
            Self::Invoke => "invoke",
            Self::RebindDetach => "rebind_detach",
            Self::RebindAttach => "rebind_attach",
            Self::RefreshSnapshot => "refresh_snapshot",
            Self::UnicodeProbe => "unicode_probe",
            Self::UnicodeInsert => "unicode_insert",
            Self::Detach => "detach",
            Self::DropBridge => "drop_bridge",
            Self::ObserveRelease => "observe_release",
            Self::Finished => "finished",
        }
    }
}

pub(crate) struct Shared {
    queue: Mutex<Queue>,
    changed: Signal,
    request: Signal,
    revoke: Signal,
    notice: Signal,
    released: Signal,
    disposed: Signal,
    target_process: OwnedHandle,
    target_thread: Mutex<Option<Arc<OwnedHandle>>>,
    revoked: AtomicBool,
    closed: AtomicBool,
    stage: AtomicU8,
}
impl Shared {
    fn set_stage(&self, stage: SessionStage) {
        self.stage.store(stage as u8, Ordering::Release);
    }
    pub(crate) fn stage_name(&self) -> &'static str {
        SessionStage::from_u8(self.stage.load(Ordering::Acquire)).as_str()
    }
    pub(crate) fn target_process(&self) -> HANDLE {
        HANDLE(self.target_process.as_raw_handle())
    }
    pub(crate) fn set_target_thread(&self, thread: Option<OwnedHandle>) {
        *self
            .target_thread
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = thread.map(Arc::new);
    }
    pub(crate) fn revoke_event(&self) -> HANDLE {
        self.revoke.0
    }
    // Root destruction, revocation and timeouts cannot confirm profile restore.
    // The target can confirm independently of its root HWND. Because TSF state
    // is strictly thread-local, exit of the hooked target UI thread also proves
    // complete cleanup (for example multi-window single-process Win11 Notepad).
    // Session Drop stops observation without turning abandonment into release.
    fn observe_release(&self, timeout: u32) -> bool {
        let thread = self
            .target_thread
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // SAFETY: this worker retains every waited handle throughout this wait.
        let observed = unsafe {
            if let Some(thread) = &thread {
                WaitForMultipleObjects(
                    &[
                        self.disposed.0,
                        self.released.0,
                        self.target_process(),
                        HANDLE(thread.as_raw_handle()),
                    ],
                    false,
                    timeout,
                )
            } else {
                WaitForMultipleObjects(
                    &[self.disposed.0, self.released.0, self.target_process()],
                    false,
                    timeout,
                )
            }
        };
        observed == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
            || observed == WAIT_EVENT(WAIT_OBJECT_0.0 + 2)
            || (thread.is_some() && observed == WAIT_EVENT(WAIT_OBJECT_0.0 + 3))
    }
    fn emit(&self, event: Event) {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(event, Event::Context { .. }) {
            queue.context = Some(event);
        } else {
            queue.context = None;
            queue.events.push_back(event);
        }
        drop(queue);
        self.changed.set();
    }
    fn emit_probe_context(
        &self,
        expected_gen: u64,
        active_gen: &AtomicU64,
        context: Context,
        geometry: Option<WindowSnapshot>,
    ) {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if self.revoked.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
            || active_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }
        queue.context = Some(Event::Context { context, geometry });
        drop(queue);
        self.changed.set();
    }
    fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        self.revoke.set();
        self.request.set();
    }
}
/// One explicitly authorized target's UI-thread subtree.
///
/// All native waits occur on one bounded worker. Drop revokes immediately and
/// never joins it. Retain the session and drain `Closed` to observe cleanup.
/// A failed/unknown operation must not be retried on a new session.
pub struct Session {
    shared: Arc<Shared>,
}
struct Desktop(HDESK);
// SAFETY: the owned desktop is used only by the fresh worker, then closed there.
unsafe impl Send for Desktop {}
impl Drop for Desktop {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("text desktop handle cleanup failed: {error}");
        }
    }
}
impl Desktop {
    fn close(&mut self) -> windows::core::Result<()> {
        if !self.0.is_invalid() {
            // SAFETY: this is the owned OpenDesktopW handle, never the borrowed
            // initial desktop. A worker must restore its initial desktop first.
            unsafe {
                CloseDesktop(self.0)?;
            }
            self.0 = HDESK::default();
        }
        Ok(())
    }
    fn current() -> Result<Self, Error> {
        let native = |source| Error::Native {
            operation: "capture calling desktop",
            source,
        };
        // SAFETY: querying our thread's borrowed desktop; the fixed-size output
        // is bounded by Win32 desktop name limits and checked for termination.
        unsafe {
            let borrowed = GetThreadDesktop(GetCurrentThreadId()).map_err(native)?;
            let mut name = [0u16; 256];
            GetUserObjectInformationW(
                HANDLE(borrowed.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of_val(&name) as u32,
                None,
            )
            .map_err(native)?;
            if !name.contains(&0) {
                return Err(Error::InvalidTarget("desktop name exceeds bound".into()));
            }
            // Request MAXIMUM_ALLOWED so the worker retains every desktop right
            // held by the caller (including DESKTOP_JOURNALPLAYBACK required by
            // SendInput in commit-only Unicode fallback mode) without failing on
            // restricted desktops.
            const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
            OpenDesktopW(
                PCWSTR(name.as_ptr()),
                DESKTOP_CONTROL_FLAGS(0),
                false,
                MAXIMUM_ALLOWED,
            )
            .map(Self)
            .map_err(native)
        }
    }
}
impl Session {
    /// Start asynchronous attach. Returning success does not mean the TIP is ready.
    pub fn open(target: TrackedWindow, options: Options) -> Result<Self, Error> {
        Self::open_inner(target, Some(options.tip_dll), options.deadline)
    }

    /// Start an out-of-process, commit-only Unicode text session that requires
    /// no installed machine-wide TSF TIP. Uses UI Automation and Win32 caret
    /// inspection to guard password/read-only controls and commits finalized
    /// UTF-16 strings via `SendInput(KEYEVENTF_UNICODE)`.
    pub fn open_unicode_fallback(target: TrackedWindow, deadline: Duration) -> Result<Self, Error> {
        Self::open_inner(target, None, deadline)
    }

    fn open_inner(
        target: TrackedWindow,
        tip_dll: Option<PathBuf>,
        deadline: Duration,
    ) -> Result<Self, Error> {
        let snapshot = target
            .snapshot()
            .map_err(|error| Error::InvalidTarget(error.to_string()))?;
        // SAFETY: OpenProcess returns an owned kernel handle. The second target
        // validation prevents a recycled PID from becoming our cleanup witness.
        let target_process = unsafe {
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                snapshot.pid,
            )
            .map_err(|source| Error::Native {
                operation: "retain text target process",
                source,
            })?;
            OwnedHandle::from_raw_handle(handle.0)
        };
        target
            .validate()
            .map_err(|error| Error::InvalidTarget(error.to_string()))?;
        let desktop = Desktop::current()?;
        if deadline.is_zero() || deadline > Duration::from_secs(30) {
            return Err(Error::InvalidTarget("deadline must be in (0,30s]".into()));
        }
        let lease = unique().map_err(|error| Error::InvalidTarget(error.to_string()))?;
        let notice = format!(
            "Local\\AnyRemote.Text.{}.{:016x}{:016x}.notice",
            std::process::id(),
            lease[0],
            lease[1]
        );
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            changed: Signal::new(None, false)?,
            request: Signal::new(None, false)?,
            revoke: Signal::new(Some(&notice.replace(".notice", ".gone")), true)?,
            notice: Signal::new(Some(&notice), false)?,
            released: Signal::new(Some(&notice.replace(".notice", ".released")), true)?,
            disposed: Signal::new(None, true)?,
            target_process,
            target_thread: Mutex::new(None),
            revoked: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stage: AtomicU8::new(SessionStage::Opening as u8),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("anyremote-text".into())
            .spawn(move || {
                run_worker(
                    worker,
                    desktop,
                    target,
                    tip_dll.map(|tip_dll| Options { tip_dll, deadline }),
                    lease,
                    notice,
                )
            })
            .map_err(|source| Error::Io {
                operation: "start text worker",
                source,
            })?;
        Ok(Self { shared })
    }
    /// Queue one operation. IDs must strictly increase; accepted work has one result.
    pub fn submit(&self, request: u64, operation: Operation) -> Result<(), Error> {
        operation.validate().map_err(Error::InvalidRequest)?;
        let mut queue = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.shared.revoked.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
        {
            return Err(Error::Closed);
        }
        if request == 0 || request <= queue.highest {
            return Err(Error::InvalidTarget(
                "text request IDs must increase".into(),
            ));
        }
        if queue.outstanding == 16 {
            return Err(Error::QueueFull);
        }
        queue.highest = request;
        queue.outstanding += 1;
        queue.commands.push_back((request, operation));
        drop(queue);
        self.shared.request.set();
        Ok(())
    }
    /// Coalesce an asynchronous context refresh with any existing request.
    pub fn refresh(&self) -> Result<(), Error> {
        if self.shared.revoked.load(Ordering::Acquire) || self.shared.closed.load(Ordering::Acquire)
        {
            return Err(Error::Closed);
        }
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .refresh = true;
        self.shared.request.set();
        Ok(())
    }
    /// Revoke editing immediately, including edit sessions still awaiting a grant.
    pub fn revoke(&self) {
        self.shared.revoke();
    }
    /// Begin asynchronous cleanup. Drain `Closed` to establish its outcome.
    pub fn close(&self) {
        self.revoke();
    }
    /// Borrowed auto-reset event, valid until this Session is dropped.
    pub fn event(&self) -> HANDLE {
        self.shared.changed.0
    }
    /// Latest atomic lifecycle stage of the background worker for diagnostics.
    pub fn stage_name(&self) -> &'static str {
        self.shared.stage_name()
    }
    /// Consume a result without waiting; pending events re-signal the handle.
    pub fn try_recv(&self) -> Result<Option<Event>, Error> {
        let mut queue = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let event = queue.events.pop_front().or_else(|| queue.context.take());
        if matches!(event, Some(Event::Completed { .. })) {
            queue.outstanding -= 1;
        }
        if !queue.events.is_empty() || queue.context.is_some() {
            self.shared.changed.set();
        }
        Ok(event)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.revoke();
        self.shared.disposed.set();
    }
}

fn native_failure(shared: &Shared, operation: &str, error: windows::core::Error) {
    let detail = format!("{operation}: {error}");
    shared.emit(Event::Failed {
        failure: Failure::new(
            FailureKind::Native {
                hresult: Some(error.code().0),
            },
            detail.clone(),
        ),
        detail,
    });
}
fn win32_focus_and_caret(root: HWND) -> (Option<HWND>, Option<[i32; 4]>, bool) {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    // SAFETY: read-only Win32 focus/caret/style inspection on live window handles.
    unsafe {
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut gui).is_err() {
            return (None, None, false);
        }
        let focus = (!gui.hwndFocus.0.is_null() && GetAncestor(gui.hwndFocus, GA_ROOT) == root)
            .then_some(gui.hwndFocus);
        let password_edit = focus.is_some_and(|hwnd| {
            let mut cls = [0u16; 32];
            let len = GetClassNameW(hwnd, &mut cls);
            if len <= 0 {
                return false;
            }
            let lower = String::from_utf16_lossy(&cls[..len as usize]).to_ascii_lowercase();
            // ES_PASSWORD == 0x0020 on classic Win32 Edit controls.
            lower == "edit" && (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & 0x0020) != 0
        });
        let caret = if !gui.hwndCaret.0.is_null()
            && GetAncestor(gui.hwndCaret, GA_ROOT) == root
            && gui.rcCaret.bottom > gui.rcCaret.top
        {
            let mut tl = POINT {
                x: gui.rcCaret.left,
                y: gui.rcCaret.top,
            };
            let mut br = POINT {
                x: gui.rcCaret.right.max(gui.rcCaret.left + 2),
                y: gui.rcCaret.bottom,
            };
            if ClientToScreen(gui.hwndCaret, &mut tl).as_bool()
                && ClientToScreen(gui.hwndCaret, &mut br).as_bool()
                && br.x > tl.x
                && br.y > tl.y
            {
                // Frameworks such as Qt 5 create an invisible 2x2 dummy Win32
                // caret to trigger touch keyboards; expand sub-6px heights to
                // a DPI-scaled line height so cLineHeight/candidate bounds stay valid.
                if br.y.saturating_sub(tl.y) < 6 {
                    let dpi =
                        windows::Win32::UI::HiDpi::GetDpiForWindow(gui.hwndCaret).max(96) as i32;
                    let line_h = ((dpi * 20) / 96).max(16);
                    br.y = tl.y.saturating_add(line_h);
                }
                Some([tl.x, tl.y, br.x, br.y])
            } else {
                None
            }
        } else {
            None
        };
        (focus, caret, password_edit)
    }
}

fn apply_instant_win32_context(target: &TrackedWindow, context: &mut Context) {
    let (_, win32_caret, win32_password) = win32_focus_and_caret(target.hwnd());
    if win32_password {
        context.sensitive = true;
        context.can_insert = false;
        context.supported = false;
        context.caret = None;
        context.clipped = true;
        context.detail = "protected input".into();
        return;
    }
    if !context.read_only
        && !context.sensitive
        && (context.supported || context.can_insert)
        && context.caret.filter(|_| !context.clipped).is_none()
        && let Some(rect) = win32_caret
    {
        context.caret = Some(rect);
        context.clipped = false;
    }
}

fn needs_async_accessibility_probe(context: &Context) -> bool {
    if context.read_only || context.sensitive {
        return false;
    }
    let has_valid_caret = context.caret.is_some() && !context.clipped;
    !((context.supported || context.can_insert) && has_valid_caret)
}

fn instant_unicode_baseline(
    target: &TrackedWindow,
    epoch: u64,
) -> (Context, Option<WindowSnapshot>) {
    let before = target.snapshot().ok();
    let (focus_hwnd, win32_caret, win32_password) = win32_focus_and_caret(target.hwnd());
    let focus = crate::bridge::focused_dispatch_target(target.hwnd())
        .map(|(hwnd, _, _)| hwnd)
        .or(focus_hwnd);
    let mut ctx = Context {
        epoch,
        hwnd: focus.map_or(target.hwnd().0 as u64, |h| h.0 as u64),
        supported: false,
        can_insert: false,
        sensitive: false,
        read_only: false,
        clipped: true,
        ..Context::default()
    };
    if win32_password {
        ctx.sensitive = true;
        ctx.detail = "protected input".into();
    } else if let Some(caret) = win32_caret {
        ctx.can_insert = true;
        ctx.caret = Some(caret);
        ctx.clipped = false;
        ctx.detail = "Unicode input available; native composition unavailable".into();
    } else {
        ctx.detail = "accessibility probe pending".into();
    }
    let observed = geometry(target, before, &mut ctx);
    (ctx, observed)
}

fn enrich_context(target: &TrackedWindow, target_pid: u32, uia: &UiaClient, context: &mut Context) {
    if target_pid == 0 {
        return;
    }
    let (focus_hwnd, win32_caret, win32_password) = win32_focus_and_caret(target.hwnd());
    if win32_password {
        context.sensitive = true;
        context.can_insert = false;
        context.supported = false;
        context.caret = None;
        context.clipped = true;
        context.detail = "protected input".into();
        return;
    }
    let focus = crate::bridge::focused_dispatch_target(target.hwnd())
        .map(|(hwnd, _, _)| hwnd)
        .or(focus_hwnd);
    uia.augment_context(target.hwnd(), target_pid, focus, win32_caret, context);
}

enum ProbeKind {
    AugmentTip {
        target: TrackedWindow,
        target_pid: u32,
        base_context: Box<Context>,
    },
    Unicode {
        target: TrackedWindow,
        epoch: u64,
        fallback_suffix: Option<String>,
        baseline: Option<Box<Context>>,
        last_unicode_ctx: Option<Arc<Mutex<Context>>>,
        refresh_epoch: Option<Arc<AtomicU64>>,
        emit_unchanged: bool,
    },
}

struct ProbeOutcome {
    context: Context,
    geometry: Option<WindowSnapshot>,
    changed: bool,
}

// SAFETY: WindowSnapshot contains immutable measurements and borrowed HWND
// values, not COM objects (matching `unsafe impl Send for Event`).
unsafe impl Send for ProbeOutcome {}

struct ProbeReply {
    done: Signal,
    result: Mutex<Option<ProbeOutcome>>,
}

struct ProbeJob {
    generation: u64,
    kind: ProbeKind,
    reply: Option<Arc<ProbeReply>>,
}

struct UnicodeProbeRequest {
    generation: u64,
    target: TrackedWindow,
    epoch: u64,
    fallback_suffix: Option<String>,
    baseline: Context,
    last_unicode_ctx: Arc<Mutex<Context>>,
    refresh_epoch: Option<Arc<AtomicU64>>,
    emit_unchanged: bool,
}

struct ProbeMailbox {
    pending: Option<ProbeJob>,
    stop: bool,
}

type ProbeExecutor = Box<dyn FnMut(ProbeKind) -> ProbeOutcome + Send>;

/// Per-session abandonable single-slot background accessibility prober.
///
/// Out-of-process MSAA (`ObjectFromLresult` / `IAccessible::get_accState` /
/// `accLocation`) and UIA queries can block indefinitely if the target STA UI
/// thread stops pumping COM calls. Running them off the main text worker lets
/// `Event::Ready` / `Event::Completed` / `Event::Closed` and `Bridge::drop`
/// stay strictly bounded and revocable: on revoke or session close, `Drop`
/// signals stop and abandons a wedged probe thread without joining it.
struct AsyncProber {
    shared: Arc<Shared>,
    generation: Arc<AtomicU64>,
    mailbox: Arc<(Mutex<ProbeMailbox>, Condvar)>,
    started: bool,
    custom_executor: Option<ProbeExecutor>,
}

impl AsyncProber {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            generation: Arc::new(AtomicU64::new(0)),
            mailbox: Arc::new((
                Mutex::new(ProbeMailbox {
                    pending: None,
                    stop: false,
                }),
                Condvar::new(),
            )),
            started: false,
            custom_executor: None,
        }
    }

    #[cfg(test)]
    fn with_executor(shared: Arc<Shared>, executor: ProbeExecutor) -> Self {
        let mut this = Self::new(shared);
        this.custom_executor = Some(executor);
        this
    }

    fn advance_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn ensure_started(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        let shared = self.shared.clone();
        let generation = self.generation.clone();
        let mailbox = self.mailbox.clone();
        let desktop = Desktop::current().ok();
        let mut custom = self.custom_executor.take();
        let _ = std::thread::Builder::new()
            .name("anyremote-text-probe".into())
            .spawn(move || {
                let _dpi = PhysicalDpiScope::enter();
                // SAFETY: fresh probe thread with no windows or hooks; restores
                // its initial borrowed desktop before closing the owned handle.
                let initial_desktop = desktop.as_ref().and_then(|d| unsafe {
                    let prev = GetThreadDesktop(GetCurrentThreadId()).ok()?;
                    SetThreadDesktop(d.0).ok()?;
                    Some(prev)
                });
                let mut uia = if custom.is_none() {
                    Some(UiaClient::new())
                } else {
                    None
                };
                loop {
                    let job = {
                        let (lock, cvar) = &*mailbox;
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !state.stop && state.pending.is_none() {
                            state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                        if state.stop {
                            if let Some(pending) = state.pending.take()
                                && let Some(reply) = pending.reply
                            {
                                reply.done.set();
                            }
                            break;
                        }
                        state.pending.take().expect("checked pending")
                    };
                    if shared.revoked.load(Ordering::Acquire)
                        || generation.load(Ordering::Acquire) != job.generation
                    {
                        if let Some(reply) = job.reply {
                            reply.done.set();
                        }
                        continue;
                    }
                    let outcome = if let Some(exec) = custom.as_mut() {
                        exec(job.kind)
                    } else {
                        let uia = uia.as_ref().expect("production prober owns UiaClient");
                        execute_probe_job(uia, job.kind)
                    };
                    if let Some(reply) = job.reply {
                        *reply.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                        reply.done.set();
                    } else if outcome.changed {
                        shared.emit_probe_context(
                            job.generation,
                            &generation,
                            outcome.context,
                            outcome.geometry,
                        );
                    }
                }
                drop(uia.take());
                drop(custom);
                if let Some(prev) = initial_desktop {
                    // SAFETY: restores this thread's initial borrowed desktop.
                    unsafe {
                        let _ = SetThreadDesktop(prev);
                    }
                }
                if let Some(mut d) = desktop {
                    let _ = d.close();
                }
            });
    }

    fn enqueue(&mut self, job: ProbeJob) {
        self.ensure_started();
        let (lock, cvar) = &*self.mailbox;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            if let Some(reply) = job.reply {
                reply.done.set();
            }
            return;
        }
        if let Some(replaced) = state.pending.replace(job)
            && let Some(reply) = replaced.reply
        {
            reply.done.set();
        }
        cvar.notify_one();
    }

    fn submit_augment_tip(
        &mut self,
        generation: u64,
        target: TrackedWindow,
        target_pid: u32,
        base_context: Context,
    ) {
        if target_pid == 0
            || !needs_async_accessibility_probe(&base_context)
            || self.shared.revoked.load(Ordering::Acquire)
        {
            return;
        }
        self.enqueue(ProbeJob {
            generation,
            kind: ProbeKind::AugmentTip {
                target,
                target_pid,
                base_context: Box::new(base_context),
            },
            reply: None,
        });
    }

    fn submit_unicode_async(&mut self, req: UnicodeProbeRequest) {
        if self.shared.revoked.load(Ordering::Acquire) {
            return;
        }
        self.enqueue(ProbeJob {
            generation: req.generation,
            kind: ProbeKind::Unicode {
                target: req.target,
                epoch: req.epoch,
                fallback_suffix: req.fallback_suffix,
                baseline: Some(Box::new(req.baseline)),
                last_unicode_ctx: Some(req.last_unicode_ctx),
                refresh_epoch: req.refresh_epoch,
                emit_unchanged: req.emit_unchanged,
            },
            reply: None,
        });
    }

    /// Runs a Unicode accessibility probe on the background probe thread and
    /// waits purely on `{shared.revoke, reply.done}` with no magic timeout so
    /// slow UIA trees never drop user input while revoke wakes immediately.
    fn probe_unicode_revocable(
        &mut self,
        generation: u64,
        target: TrackedWindow,
        epoch: u64,
    ) -> Option<ProbeOutcome> {
        if self.shared.revoked.load(Ordering::Acquire) {
            return None;
        }
        let done = Signal::new(None, true).ok()?;
        let reply = Arc::new(ProbeReply {
            done,
            result: Mutex::new(None),
        });
        self.enqueue(ProbeJob {
            generation,
            kind: ProbeKind::Unicode {
                target,
                epoch,
                fallback_suffix: None,
                baseline: None,
                last_unicode_ctx: None,
                refresh_epoch: None,
                emit_unchanged: false,
            },
            reply: Some(reply.clone()),
        });
        let handles = [self.shared.revoke.0, reply.done.0];
        // SAFETY: both event handles remain live and owned throughout the wait.
        let status = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if status == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            return reply
                .result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        None
    }
}

impl Drop for AsyncProber {
    fn drop(&mut self) {
        // Invalidate any in-flight probe and signal exit without joining: if
        // the probe thread is wedged inside an out-of-proc MSAA/UIA call, the
        // text worker must abandon it immediately so Bridge::drop and Closed
        // never stall.
        self.advance_generation();
        let (lock, cvar) = &*self.mailbox;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.stop = true;
        if let Some(pending) = state.pending.take()
            && let Some(reply) = pending.reply
        {
            reply.done.set();
        }
        cvar.notify_one();
    }
}

fn execute_probe_job(uia: &UiaClient, kind: ProbeKind) -> ProbeOutcome {
    match kind {
        ProbeKind::AugmentTip {
            target,
            target_pid,
            base_context,
        } => {
            let mut base_context = *base_context;
            let original = base_context.clone();
            let before = target.snapshot().ok();
            enrich_context(&target, target_pid, uia, &mut base_context);
            let observed = geometry(&target, before, &mut base_context);
            let changed = base_context != original;
            ProbeOutcome {
                context: base_context,
                geometry: observed,
                changed,
            }
        }
        ProbeKind::Unicode {
            target,
            epoch,
            fallback_suffix,
            baseline,
            last_unicode_ctx,
            refresh_epoch,
            emit_unchanged,
        } => {
            let (mut context, geo) = probe_unicode_context(&target, uia, epoch);
            if let Some(suffix) = fallback_suffix
                && context.can_insert
            {
                context.detail = format!("{} ({suffix})", context.detail);
            }
            if let (Some(epoch_counter), Some(prev)) = (&refresh_epoch, &baseline) {
                let identity_changed = context.hwnd != prev.hwnd
                    || context.can_insert != prev.can_insert
                    || context.sensitive != prev.sensitive
                    || context.read_only != prev.read_only;
                if identity_changed {
                    context.epoch = epoch_counter.fetch_add(1, Ordering::AcqRel) + 1;
                }
            }
            if let Some(shared_last) = last_unicode_ctx {
                *shared_last.lock().unwrap_or_else(|e| e.into_inner()) = context.clone();
            }
            let changed = emit_unchanged || baseline.is_none_or(|prev| *prev != context);
            ProbeOutcome {
                context,
                geometry: geo,
                changed,
            }
        }
    }
}

fn probe_unicode_context(
    target: &TrackedWindow,
    uia: &UiaClient,
    epoch: u64,
) -> (Context, Option<WindowSnapshot>) {
    let before = target.snapshot().ok();
    let target_pid = before.as_ref().map_or(0, |snap| snap.pid);
    let (focus_hwnd, win32_caret, win32_password) = win32_focus_and_caret(target.hwnd());
    let focus = crate::bridge::focused_dispatch_target(target.hwnd())
        .map(|(hwnd, _, _)| hwnd)
        .or(focus_hwnd);
    let mut ctx = Context {
        epoch,
        hwnd: focus.map_or(target.hwnd().0 as u64, |h| h.0 as u64),
        supported: false,
        can_insert: false,
        sensitive: false,
        read_only: false,
        clipped: true,
        ..Context::default()
    };
    if win32_password {
        ctx.sensitive = true;
        ctx.detail = "protected input".into();
    } else if target_pid != 0 {
        let probe = uia.probe_focused(target.hwnd(), target_pid, focus, win32_caret);
        match probe.editability {
            FocusEditability::Sensitive => {
                ctx.sensitive = true;
                ctx.detail = "protected input".into();
            }
            FocusEditability::ReadOnly => {
                ctx.read_only = true;
                ctx.detail = "read-only control".into();
            }
            FocusEditability::Editable | FocusEditability::CustomCanvas => {
                ctx.can_insert = true;
                ctx.caret = probe.caret;
                ctx.clipped = ctx.caret.is_none();
                ctx.detail = "Unicode input available; native composition unavailable".into();
            }
            FocusEditability::NotEditable => {
                if let Some(caret) = win32_caret {
                    ctx.can_insert = true;
                    ctx.caret = Some(caret);
                    ctx.clipped = false;
                    ctx.detail = "Unicode input available; native composition unavailable".into();
                } else {
                    ctx.detail = "focused element is not editable".into();
                }
            }
        }
    }
    let observed = geometry(target, before, &mut ctx);
    (ctx, observed)
}

fn send_unicode_units(units: &[u16]) -> Result<(), Error> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    };
    if units.is_empty() {
        return Ok(());
    }
    let normalized: Vec<u16> = anyremote_text::text_store_newlines(units)
        .into_iter()
        .map(|unit| if unit == 10 { 13 } else { unit })
        .collect();
    let mut batch = Vec::with_capacity(normalized.len() * 2);
    for &unit in &normalized {
        batch.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    ..Default::default()
                },
            },
        });
        batch.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    }
    // SAFETY: contiguous array of initialized Win32 keyboard INPUT entries.
    let sent = unsafe { SendInput(&batch, size_of::<INPUT>() as i32) };
    if sent as usize != batch.len() {
        return Err(Error::Native {
            operation: "send unicode text input",
            source: windows::core::Error::from_thread(),
        });
    }
    Ok(())
}

struct UnicodeInsertTarget<'a> {
    shared: &'a Shared,
    target: &'a TrackedWindow,
    prober: &'a mut AsyncProber,
    bridge: Option<&'a Bridge>,
}

fn execute_unicode_insert(
    dst: UnicodeInsertTarget<'_>,
    request: u64,
    text: &[u16],
    epoch: u64,
    fallback_ctx: &Context,
) -> Option<Context> {
    let UnicodeInsertTarget {
        shared,
        target,
        prober,
        bridge,
    } = dst;
    let live = target.snapshot().ok();
    let eligible = live
        .as_ref()
        .is_some_and(|s| s.foreground && s.visible && s.enabled && !s.minimized);
    if !eligible {
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(
                Failure::new(
                    FailureKind::FocusLost,
                    "target window lost foreground before text commit",
                ),
                fallback_ctx.clone(),
            ),
            geometry: None,
        });
        return None;
    }
    let probe_gen = prober.advance_generation();
    let Some(probed) = prober.probe_unicode_revocable(probe_gen, target.clone(), epoch) else {
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(
                Failure::new(FailureKind::Cancelled, "lease revoked during text probe"),
                fallback_ctx.clone(),
            ),
            geometry: None,
        });
        return None;
    };
    let ctx = probed.context;
    if ctx.sensitive || ctx.read_only || !ctx.can_insert {
        let (kind, msg) = if ctx.sensitive {
            (FailureKind::Sensitive, "protected input")
        } else if ctx.read_only {
            (FailureKind::ReadOnly, "read-only control")
        } else {
            (FailureKind::StaleContext, "focused element is not editable")
        };
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(Failure::new(kind, msg), ctx.clone()),
            geometry: None,
        });
        return Some(ctx);
    }
    if let Err(error) = send_unicode_units(text) {
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(
                Failure::new(FailureKind::Native { hresult: None }, error.to_string()),
                ctx.clone(),
            ),
            geometry: None,
        });
        return Some(ctx);
    }
    if let Some(active_bridge) = bridge {
        let before = target.snapshot().ok();
        let pid = before.as_ref().map_or(0, |snap| snap.pid);
        if let Ok(mut snap_reply) = active_bridge.invoke(Operation::Snapshot)
            && snap_reply.accepted
        {
            apply_instant_win32_context(target, &mut snap_reply.context);
            let observed = geometry(target, before, &mut snap_reply.context);
            let after_ctx = snap_reply.context.clone();
            let probe_gen = prober.advance_generation();
            shared.emit(Event::Completed {
                request,
                reply: snap_reply,
                geometry: observed,
            });
            prober.submit_augment_tip(probe_gen, target.clone(), pid, after_ctx.clone());
            return Some(after_ctx);
        }
    }
    let after_gen = prober.advance_generation();
    let Some(after) = prober.probe_unicode_revocable(after_gen, target.clone(), epoch) else {
        shared.emit(Event::Completed {
            request,
            reply: Reply::accepted(ctx.clone()),
            geometry: None,
        });
        return Some(ctx);
    };
    shared.emit(Event::Completed {
        request,
        reply: Reply::accepted(after.context.clone()),
        geometry: after.geometry,
    });
    Some(after.context)
}

struct PhysicalDpiScope(DPI_AWARENESS_CONTEXT);

impl PhysicalDpiScope {
    fn enter() -> Self {
        // SAFETY: Sets thread-local DPI awareness to PMv2 for the lifetime of
        // this dedicated text worker thread so GetGUIThreadInfo, ClientToScreen,
        // GetWindowRect, MSAA accLocation, and UIA queries all return physical
        // pixels matching WindowSnapshot; Drop restores the prior context.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self(previous)
    }
}

impl Drop for PhysicalDpiScope {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: restores this worker thread's previous DPI awareness context.
            unsafe {
                let _ = SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

fn run_worker(
    shared: Arc<Shared>,
    mut desktop: Desktop,
    target: TrackedWindow,
    options: Option<Options>,
    lease: [u64; 2],
    notice: String,
) {
    let _dpi = PhysicalDpiScope::enter();
    let had_tip = options.is_some();
    // SAFETY: this is a fresh worker with no windows/hooks. The initial handle
    // is borrowed and remains valid for the thread's lifetime; never close it.
    let initial = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let cleanup = match initial {
        Ok(initial) => {
            // SAFETY: the fresh worker owns no USER objects and desktop is live.
            match unsafe { SetThreadDesktop(desktop.0) } {
                Ok(()) => {
                    let cleanup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_session(shared.clone(), target, options, lease, notice)
                    }))
                    .unwrap_or_else(|_| {
                        shared.revoke();
                        let detail = "text worker panicked; native outcome is unknown".to_owned();
                        shared.emit(Event::Failed {
                            failure: Failure::new(FailureKind::OutcomeUnknown, detail.clone()),
                            detail,
                        });
                        if had_tip {
                            Cleanup::Pending
                        } else {
                            Cleanup::Complete
                        }
                    });
                    // All Bridge hooks/modules have dropped before returning
                    // from run_session (also during unwind), so switching back is legal.
                    // SAFETY: initial is this worker's original borrowed desktop.
                    if let Err(error) = unsafe { SetThreadDesktop(initial) } {
                        native_failure(&shared, "restore text worker desktop", error);
                    }
                    cleanup
                }
                Err(error) => {
                    native_failure(&shared, "bind text worker desktop", error);
                    Cleanup::Complete
                }
            }
        }
        Err(error) => {
            native_failure(&shared, "read initial text worker desktop", error);
            Cleanup::Complete
        }
    };
    if let Err(error) = desktop.close() {
        native_failure(&shared, "close text worker desktop", error);
    }
    finish(&shared, cleanup);
    // No hook, target desktop or edit operation is retained here. A late
    // acknowledgement can discharge this same quarantined lease after its
    // bounded request deadline. Only a retained Session observes the result.
    if cleanup == Cleanup::Pending && shared.observe_release(INFINITE) {
        shared.emit(Event::Closed {
            cleanup: Cleanup::Complete,
        });
    }
}

fn snapshots_geometry_stable(before: &WindowSnapshot, after: &WindowSnapshot) -> bool {
    // Non-geometric `input_revision` advances continuously on focus, caret,
    // accessibility, and title WinEvents while window bounds and DPI stay
    // fixed; match client `Ime::placement_in_image` and gate caret validity
    // strictly on geometric fields.
    before.id == after.id
        && before.position_revision == after.position_revision
        && before.layout_revision == after.layout_revision
        && before.window == after.window
        && before.client == after.client
        && before.dpi == after.dpi
}

fn geometry(
    target: &TrackedWindow,
    before: Option<WindowSnapshot>,
    context: &mut Context,
) -> Option<WindowSnapshot> {
    let after = target.snapshot().ok();
    let stable = before
        .zip(after)
        .filter(|(a, b)| snapshots_geometry_stable(a, b))
        .map(|(_, after)| after);
    if stable.is_none() {
        context.caret = None;
        context.clipped = true;
    }
    stable
}

thread_local! {
    static FOCUS_EVENT_PENDING: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn focus_or_caret_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if event == EVENT_OBJECT_FOCUS || id_object == OBJID_CARET.0 {
        FOCUS_EVENT_PENDING.set(true);
    }
}

struct PidWinEventHooks {
    focus: HWINEVENTHOOK,
    caret: HWINEVENTHOOK,
}

impl PidWinEventHooks {
    fn install(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        // SAFETY: WINEVENT_OUTOFCONTEXT invokes our callback on this worker
        // thread while it pumps messages; Drop unhooks before thread exit.
        unsafe {
            let focus = SetWinEventHook(
                EVENT_OBJECT_FOCUS,
                EVENT_OBJECT_FOCUS,
                None,
                Some(focus_or_caret_win_event),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            let caret = SetWinEventHook(
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(focus_or_caret_win_event),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if focus.0.is_null() && caret.0.is_null() {
                None
            } else {
                Some(Self { focus, caret })
            }
        }
    }
}

impl Drop for PidWinEventHooks {
    fn drop(&mut self) {
        // SAFETY: unhooks handles created on this same worker thread.
        unsafe {
            if !self.focus.0.is_null() {
                let _ = UnhookWinEvent(self.focus);
            }
            if !self.caret.0.is_null() {
                let _ = UnhookWinEvent(self.caret);
            }
        }
    }
}

/// Tracks focus and `OBJID_CARET` WinEvents for both the top-level window's PID
/// and any focused cross-process child window's PID (for example WebView2
/// `msedgewebview2.exe` embedded inside New Outlook `olk.exe`).
struct FocusHooks {
    primary_pid: u32,
    _primary: Option<PidWinEventHooks>,
    child: Option<(u32, PidWinEventHooks)>,
}

impl FocusHooks {
    fn install(root: HWND, primary_pid: u32) -> Self {
        FOCUS_EVENT_PENDING.set(false);
        let mut this = Self {
            primary_pid,
            _primary: PidWinEventHooks::install(primary_pid),
            child: None,
        };
        this.sync_child(root);
        this
    }

    fn sync_child(&mut self, root: HWND) {
        let child_pid = crate::bridge::focused_dispatch_target(root)
            .map(|(_, pid, _)| pid)
            .filter(|&pid| pid != 0 && pid != self.primary_pid);
        if self.child.as_ref().map(|(pid, _)| *pid) == child_pid {
            return;
        }
        self.child = child_pid.and_then(|pid| Some((pid, PidWinEventHooks::install(pid)?)));
    }
}

fn pump_focus_events() -> bool {
    let mut message = MSG::default();
    // SAFETY: drains bounded thread-local WinEvent callbacks on this worker thread.
    unsafe {
        for _ in 0..64 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
    FOCUS_EVENT_PENDING.replace(false)
}

static ACTIVE_PROFILE_REFS: AtomicUsize = AtomicUsize::new(0);

enum ProfileOp {
    Enable {
        thread_lang: u16,
        user_langs: Vec<u16>,
        done: Option<Arc<Signal>>,
    },
    DisableAll {
        langs: Vec<u16>,
    },
}

fn query_user_keyboard_languages(tid: u32) -> (u16, Vec<u16>) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, GetKeyboardLayoutList, HKL,
    };
    // SAFETY: read-only keyboard layout queries for the target thread and user session.
    unsafe {
        let layout = GetKeyboardLayout(tid);
        let layout = if layout.0.is_null() {
            GetKeyboardLayout(0)
        } else {
            layout
        };
        let thread_lang = (layout.0 as usize & 0xffff) as u16;
        let mut list = [HKL::default(); 32];
        let count = GetKeyboardLayoutList(Some(&mut list));
        let mut langs = Vec::with_capacity(8);
        if thread_lang != 0 {
            langs.push(thread_lang);
        }
        if count > 0 {
            for hkl in &list[..(count as usize).min(list.len())] {
                let lang = (hkl.0 as usize & 0xffff) as u16;
                if lang != 0 && !langs.contains(&lang) {
                    langs.push(lang);
                }
            }
        }
        (thread_lang, langs)
    }
}

fn profile_worker() -> &'static mpsc::Sender<ProfileOp> {
    static TX: OnceLock<mpsc::Sender<ProfileOp>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ProfileOp>();
        let _ = std::thread::Builder::new()
            .name("anyremote-tsf-profile".into())
            .spawn(move || {
                use windows::Win32::System::Com::{
                    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
                };
                // SAFETY: dedicated serialized STA thread balanced on exit.
                let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                while let Ok(op) = rx.recv() {
                    match op {
                        ProfileOp::Enable {
                            thread_lang,
                            user_langs,
                            done,
                        } => {
                            if ACTIVE_PROFILE_REFS.load(Ordering::Acquire) > 0 {
                                let _ = TransientProfileGuard::try_enable_user_languages(
                                    thread_lang,
                                    user_langs,
                                );
                            }
                            if let Some(done) = done {
                                done.set();
                            }
                        }
                        ProfileOp::DisableAll { langs } => {
                            if ACTIVE_PROFILE_REFS.load(Ordering::Acquire) == 0 {
                                TransientProfileGuard::try_disable_all(langs);
                            }
                        }
                    }
                }
                if init.is_ok() {
                    // SAFETY: balances the successful CoInitializeEx above.
                    unsafe {
                        CoUninitialize();
                    }
                }
            });
        tx
    })
}

/// Session-scoped lease that keeps the hidden TSF TIP profile transiently
/// enabled across individual window text sessions while executing all TSF COM
/// STA mutations off the host coordinator thread on a single serialized worker.
pub struct TransientProfileLease {
    _private: (),
}

impl TransientProfileLease {
    /// Asynchronously enable registered user languages of our hidden TIP for
    /// window-mode remote text sessions without blocking the caller.
    pub fn acquire_for_thread(tid: u32) -> Self {
        let (thread_lang, user_langs) = query_user_keyboard_languages(tid);
        let prev = ACTIVE_PROFILE_REFS.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            let _ = profile_worker().send(ProfileOp::Enable {
                thread_lang,
                user_langs,
                done: None,
            });
        }
        Self { _private: () }
    }

    /// Asynchronously disable every enabled language profile of our hidden TIP
    /// for the current user when no active lease or guard is held.
    pub fn disable_all_for_current_user() {
        if ACTIVE_PROFILE_REFS.load(Ordering::Acquire) == 0 {
            let _ = profile_worker().send(ProfileOp::DisableAll { langs: Vec::new() });
        }
    }
}

impl Drop for TransientProfileLease {
    fn drop(&mut self) {
        let prev = ACTIVE_PROFILE_REFS.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _ = profile_worker().send(ProfileOp::DisableAll { langs: Vec::new() });
        }
    }
}

/// Per-session guard held on the `anyremote-text` worker thread. Shares the
/// serialized STA `profile_worker()` with `TransientProfileLease` so profile
/// enablement completes (bounded and revocable) before `Bridge::attach` while
/// drop never blocks worker teardown.
struct TransientProfileGuard {
    _private: (),
}

impl TransientProfileGuard {
    fn acquire_for_thread(tid: u32, revoke_event: HANDLE, budget: Duration) -> Self {
        let prev = ACTIVE_PROFILE_REFS.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            let (thread_lang, user_langs) = query_user_keyboard_languages(tid);
            let done = Signal::new(None, true).ok().map(Arc::new);
            let sent = profile_worker()
                .send(ProfileOp::Enable {
                    thread_lang,
                    user_langs,
                    done: done.clone(),
                })
                .is_ok();
            if sent && let Some(done) = done {
                let wait_ms = budget
                    .min(Duration::from_secs(2))
                    .as_millis()
                    .clamp(1, u128::from(u32::MAX - 1)) as u32;
                let handles = [revoke_event, done.0];
                // SAFETY: both event handles remain owned and live for the wait.
                unsafe {
                    let _ = WaitForMultipleObjects(&handles, false, wait_ms);
                }
            }
        }
        Self { _private: () }
    }

    fn try_enable_user_languages(thread_lang: u16, mut candidates: Vec<u16>) -> Vec<u16> {
        use crate::service_support::{CLSID, PROFILE};
        use windows::Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            UI::{
                Input::KeyboardAndMouse::HKL,
                TextServices::{
                    CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfileMgr,
                    ITfInputProcessorProfiles, TF_INPUTPROCESSORPROFILE,
                    TF_PROFILETYPE_INPUTPROCESSOR,
                },
            },
        };
        use windows::core::Interface;
        // SAFETY: STA COM calls scoped to this helper thread.
        unsafe {
            let Ok(mgr) = CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
                &CLSID_TF_InputProcessorProfiles,
                None,
                CLSCTX_INPROC_SERVER,
            ) else {
                return Vec::new();
            };
            let Ok(profiles) = mgr.cast::<ITfInputProcessorProfiles>() else {
                return Vec::new();
            };
            if thread_lang != 0 && !candidates.contains(&thread_lang) {
                candidates.insert(0, thread_lang);
            }
            if let Ok(cur) = profiles.GetCurrentLanguage()
                && cur != 0
                && !candidates.contains(&cur)
            {
                candidates.push(cur);
            }
            if candidates.is_empty() {
                candidates.push(0x0409);
            }
            let mut enabled_by_us = Vec::new();
            for lang in candidates.into_iter().take(8) {
                let mut profile = TF_INPUTPROCESSORPROFILE::default();
                if mgr
                    .GetProfile(
                        TF_PROFILETYPE_INPUTPROCESSOR,
                        lang,
                        &CLSID,
                        &PROFILE,
                        HKL::default(),
                        &mut profile,
                    )
                    .is_ok()
                {
                    let already_enabled = profiles
                        .IsEnabledLanguageProfile(&CLSID, lang, &PROFILE)
                        .is_ok_and(|yes| yes.as_bool());
                    if already_enabled
                        || profiles
                            .EnableLanguageProfile(&CLSID, lang, &PROFILE, true)
                            .is_ok()
                    {
                        enabled_by_us.push(lang);
                    }
                }
            }
            enabled_by_us
        }
    }

    fn try_disable_all(mut langs: Vec<u16>) {
        use crate::service_support::{CLSID, PROFILE};
        use windows::Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
            UI::{
                Input::KeyboardAndMouse::{GetKeyboardLayoutList, HKL},
                TextServices::{
                    CLSID_TF_InputProcessorProfiles, GUID_TFCAT_TIP_KEYBOARD,
                    ITfInputProcessorProfileMgr, ITfInputProcessorProfiles,
                    TF_INPUTPROCESSORPROFILE, TF_IPP_FLAG_ENABLED,
                    TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE, TF_IPPMF_FORSESSION,
                },
            },
        };
        use windows::core::Interface;
        // SAFETY: STA COM calls scoped to this helper thread; disables only
        // our own hidden `(CLSID, PROFILE)` entries and switches away first if
        // our TIP happens to be the session's active keyboard profile.
        unsafe {
            let Ok(mgr) = CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
                &CLSID_TF_InputProcessorProfiles,
                None,
                CLSCTX_INPROC_SERVER,
            ) else {
                return;
            };
            let Ok(profiles) = mgr.cast::<ITfInputProcessorProfiles>() else {
                return;
            };

            let mut active = TF_INPUTPROCESSORPROFILE::default();
            if mgr
                .GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut active)
                .is_ok()
                && active.clsid == CLSID
            {
                let mut fallback: Option<TF_INPUTPROCESSORPROFILE> = None;
                let mut same_lang_fallback: Option<TF_INPUTPROCESSORPROFILE> = None;
                if let Ok(enumerator) = mgr.EnumProfiles(0) {
                    for _ in 0..512 {
                        let mut items = [TF_INPUTPROCESSORPROFILE::default()];
                        let mut fetched = 0u32;
                        if enumerator.Next(&mut items, &mut fetched).is_err() || fetched == 0 {
                            break;
                        }
                        let item = items[0];
                        if item.clsid == CLSID
                            || item.catid != GUID_TFCAT_TIP_KEYBOARD
                            || (item.dwFlags & TF_IPP_FLAG_ENABLED) == 0
                        {
                            continue;
                        }
                        if item.langid == active.langid && same_lang_fallback.is_none() {
                            same_lang_fallback = Some(item);
                            break;
                        }
                        if fallback.is_none() {
                            fallback = Some(item);
                        }
                    }
                }
                if let Some(target) = same_lang_fallback.or(fallback) {
                    let _ = (mgr.vtable().ActivateProfile)(
                        mgr.as_raw(),
                        target.dwProfileType,
                        target.langid,
                        &target.clsid,
                        &target.guidProfile,
                        target.hkl,
                        TF_IPPMF_FORSESSION | TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE,
                    );
                }
            }

            // Merge every registered/loaded language so stale Enable=1 entries
            // from any prior ungraceful host exit are also cleaned up.
            let mut ptr = std::ptr::null_mut();
            let mut count = 0u32;
            if profiles.GetLanguageList(&mut ptr, &mut count).is_ok() {
                if !ptr.is_null() && count > 0 {
                    let slice = std::slice::from_raw_parts(ptr, (count as usize).min(64));
                    for &lang in slice {
                        if lang != 0 && !langs.contains(&lang) {
                            langs.push(lang);
                        }
                    }
                }
                CoTaskMemFree(Some(ptr.cast()));
            }
            let mut hkls = [HKL::default(); 32];
            let hkl_count = GetKeyboardLayoutList(Some(&mut hkls));
            if hkl_count > 0 {
                for hkl in &hkls[..(hkl_count as usize).min(hkls.len())] {
                    let lang = (hkl.0 as usize & 0xffff) as u16;
                    if lang != 0 && !langs.contains(&lang) {
                        langs.push(lang);
                    }
                }
            }
            if let Ok(cur) = profiles.GetCurrentLanguage()
                && cur != 0
                && !langs.contains(&cur)
            {
                langs.push(cur);
            }

            for lang in langs {
                if profiles
                    .IsEnabledLanguageProfile(&CLSID, lang, &PROFILE)
                    .is_ok_and(|yes| yes.as_bool())
                {
                    let _ = profiles.EnableLanguageProfile(&CLSID, lang, &PROFILE, false);
                }
            }
        }
    }
}

impl Drop for TransientProfileGuard {
    fn drop(&mut self) {
        let prev = ACTIVE_PROFILE_REFS.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _ = profile_worker().send(ProfileOp::DisableAll { langs: Vec::new() });
        }
    }
}

const CLEAN_DETACH_TIMEOUT: Duration = Duration::from_millis(250);

/// Tracks whether the in-proc TIP lease is provably free of any live TSF
/// composition or in-flight/uncertain document mutation.
///
/// Only when [`Self::is_clean`] holds can an unresponsive `Bridge::detach()`
/// be discharged as [`Cleanup::Complete`] after `.gone` is signaled and the
/// hook bridge is dropped, letting the target thread self-restore its TSF
/// profile on its next message pump without quarantining unrelated windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NativeCleanState {
    had_uncertain_mutation: bool,
    in_flight_mutation: bool,
    composition_active: bool,
}

impl NativeCleanState {
    fn from_context(context: &Context) -> Self {
        Self {
            had_uncertain_mutation: false,
            in_flight_mutation: false,
            composition_active: context.composition.is_some(),
        }
    }

    fn is_clean(self) -> bool {
        !self.had_uncertain_mutation && !self.in_flight_mutation && !self.composition_active
    }

    fn observe_context(&mut self, context: &Context) {
        self.composition_active = context.composition.is_some();
    }

    fn begin_operation(&mut self, operation: &Operation) {
        if !matches!(operation, Operation::Snapshot) {
            self.in_flight_mutation = true;
        }
    }

    fn finish_operation(&mut self, operation: &Operation, reply: &Reply) {
        let mutating = !matches!(operation, Operation::Snapshot);
        let uncertain = reply.failure.as_ref().is_some_and(|failure| {
            matches!(
                failure.kind,
                FailureKind::OutcomeUnknown | FailureKind::CleanupPending | FailureKind::Cancelled
            )
        });
        if mutating {
            self.in_flight_mutation = false;
            if uncertain {
                self.had_uncertain_mutation = true;
            }
        }
        self.composition_active = reply.context.composition.is_some();
    }
}

enum Backend {
    Tip {
        bridge: Option<Box<Bridge>>,
        options: Options,
        profile_guard: TransientProfileGuard,
        last_tsf_supported: bool,
        last_tsf_can_insert: bool,
        last_epoch: u64,
        native_clean: NativeCleanState,
    },
    Unicode {
        epoch: Arc<AtomicU64>,
        last_ctx: Arc<Mutex<Context>>,
    },
}

fn can_fallback_from_reply(reply: &Reply) -> bool {
    reply.failure.as_ref().is_none_or(|failure| {
        matches!(
            failure.kind,
            FailureKind::Unavailable | FailureKind::Native { .. }
        )
    })
}

fn is_retryable_observer_detail(detail: &str) -> bool {
    detail.contains("(TSF unavailable:")
        && !detail.contains("target process retains another cached TIP DLL instance")
}

fn is_still_observer_detail(detail: &str) -> bool {
    detail.starts_with("in-process IMM32/caret observation active")
        && !detail.contains("target process retains another cached TIP DLL instance")
}

fn wait_revocable(shared: &Shared, delay_ms: u32) -> bool {
    // SAFETY: shared retains revoke.0 for this worker's lifetime.
    unsafe { WaitForSingleObject(shared.revoke.0, delay_ms) != WAIT_OBJECT_0 }
}

fn run_session(
    shared: Arc<Shared>,
    target: TrackedWindow,
    options: Option<Options>,
    lease: [u64; 2],
    notice: String,
) -> Cleanup {
    let prober = AsyncProber::new(shared.clone());
    run_session_with_prober(shared, target, options, lease, notice, prober)
}

fn run_session_with_prober(
    shared: Arc<Shared>,
    target: TrackedWindow,
    options: Option<Options>,
    lease: [u64; 2],
    notice: String,
    mut prober: AsyncProber,
) -> Cleanup {
    shared.set_stage(SessionStage::Opening);
    let before = target.snapshot().ok();
    let target_pid = before.as_ref().map_or(0, |snap| snap.pid);
    let mut focus_hooks = FocusHooks::install(target.hwnd(), target_pid);

    let mut backend = match options {
        Some(options) => {
            let initial_dispatch_tid = before.as_ref().map_or(0, |snap| {
                crate::bridge::resolve_dispatch_target(target.hwnd(), snap.pid, snap.thread_id).2
            });
            shared.set_stage(SessionStage::ProfileEnable);
            let profile_guard = TransientProfileGuard::acquire_for_thread(
                initial_dispatch_tid,
                shared.revoke.0,
                options.deadline,
            );
            if shared.revoked.load(Ordering::Acquire) {
                drop(profile_guard);
                return Cleanup::Complete;
            }
            shared.set_stage(SessionStage::Attach);
            let dispatched = AtomicBool::new(false);
            match Bridge::attach(
                target.clone(),
                &options.tip_dll,
                lease,
                &notice,
                &shared,
                options.deadline,
                &dispatched,
            ) {
                Ok((mut bridge, mut reply)) if reply.accepted => {
                    let mut ready_before = before;
                    let initial_retryable = is_retryable_observer_detail(&reply.context.detail);
                    if initial_retryable
                        && !shared.revoked.load(Ordering::Acquire)
                        && wait_revocable(&shared, 60)
                    {
                        shared.set_stage(SessionStage::InitialSnapshot);
                        let snap_before = target.snapshot().ok();
                        if let Ok(snap_reply) = bridge.invoke(Operation::Snapshot)
                            && snap_reply.accepted
                        {
                            reply = snap_reply;
                            if snap_before.is_some() {
                                ready_before = snap_before;
                            }
                        }
                        if is_still_observer_detail(&reply.context.detail)
                            && !shared.revoked.load(Ordering::Acquire)
                        {
                            // Either ctfmon needed another beat or the target
                            // process still has a pre-upgrade DLL loaded whose
                            // Snapshot does not retry TSF activation in-place.
                            // Cleanly detach and re-attach once while keeping
                            // the transient profile guard live.
                            shared.set_stage(SessionStage::RetryDetach);
                            let retry_clean = reply.context.composition.is_none();
                            let retry_timeout = if retry_clean {
                                options.deadline.min(CLEAN_DETACH_TIMEOUT)
                            } else {
                                options.deadline
                            };
                            let deadline = Instant::now() + retry_timeout;
                            let detach = bridge.detach_with_timeout(retry_timeout);
                            drop(bridge);
                            let wait = if detach.is_err() && !retry_clean {
                                deadline
                                    .saturating_duration_since(Instant::now())
                                    .as_millis() as u32
                            } else {
                                0
                            };
                            let released = detach
                                .as_ref()
                                .is_ok_and(|r| r.accepted && r.context.composition.is_none())
                                || shared.observe_release(wait);
                            if !released {
                                if retry_clean && detach.is_err() {
                                    shared.revoke();
                                }
                                drop(profile_guard);
                                return cleanup_result(&shared, detach, false, retry_clean);
                            }
                            if shared.revoked.load(Ordering::Acquire)
                                || !wait_revocable(&shared, 100)
                            {
                                drop(profile_guard);
                                return Cleanup::Complete;
                            }
                            shared.released.reset();
                            shared.set_stage(SessionStage::RetryAttach);
                            let retry_dispatched = AtomicBool::new(false);
                            match Bridge::attach(
                                target.clone(),
                                &options.tip_dll,
                                lease,
                                &notice,
                                &shared,
                                options.deadline,
                                &retry_dispatched,
                            ) {
                                Ok((next_bridge, next_reply)) if next_reply.accepted => {
                                    bridge = next_bridge;
                                    reply = next_reply;
                                    shared.set_stage(SessionStage::InitialSnapshot);
                                    let snap_before = target.snapshot().ok();
                                    if let Ok(snap_reply) = bridge.invoke(Operation::Snapshot)
                                        && snap_reply.accepted
                                    {
                                        reply = snap_reply;
                                        if snap_before.is_some() {
                                            ready_before = snap_before;
                                        }
                                    }
                                }
                                Ok((next_bridge, next_reply)) => {
                                    drop(next_bridge);
                                    let cleanup = if next_reply.failure.as_ref().is_some_and(|f| {
                                        matches!(
                                            f.kind,
                                            FailureKind::CleanupPending
                                                | FailureKind::OutcomeUnknown
                                        )
                                    }) {
                                        Cleanup::Pending
                                    } else {
                                        Cleanup::Complete
                                    };
                                    shared.emit(Event::Failed {
                                        failure: next_reply.failure.unwrap_or_else(|| {
                                            Failure::new(
                                                FailureKind::Unavailable,
                                                "retry attach rejected",
                                            )
                                        }),
                                        detail: next_reply.detail,
                                    });
                                    shared.revoke();
                                    drop(profile_guard);
                                    return cleanup;
                                }
                                Err(error) => {
                                    let uncertain = retry_dispatched.load(Ordering::Acquire);
                                    let detail = format!("text retry attach: {error:#}");
                                    shared.emit(Event::Failed {
                                        failure: Failure::new(
                                            if uncertain {
                                                FailureKind::OutcomeUnknown
                                            } else {
                                                FailureKind::Unavailable
                                            },
                                            detail.clone(),
                                        ),
                                        detail,
                                    });
                                    shared.revoke();
                                    drop(profile_guard);
                                    return if uncertain {
                                        Cleanup::Pending
                                    } else {
                                        Cleanup::Complete
                                    };
                                }
                            }
                        }
                    } else if !shared.revoked.load(Ordering::Acquire) {
                        shared.set_stage(SessionStage::InitialSnapshot);
                        let snap_before = target.snapshot().ok();
                        if let Ok(snap_reply) = bridge.invoke(Operation::Snapshot)
                            && snap_reply.accepted
                        {
                            reply = snap_reply;
                            if snap_before.is_some() {
                                ready_before = snap_before;
                            }
                        }
                    }
                    let last_tsf_supported = reply.context.supported;
                    let last_tsf_can_insert = reply.context.can_insert;
                    let last_epoch = reply.context.epoch.max(1);
                    let native_clean = NativeCleanState::from_context(&reply.context);
                    if !shared.revoked.load(Ordering::Acquire) {
                        apply_instant_win32_context(&target, &mut reply.context);
                        let observed = geometry(&target, ready_before, &mut reply.context);
                        let ready_ctx = reply.context.clone();
                        let probe_gen = prober.advance_generation();
                        shared.emit(Event::Ready {
                            context: reply.context,
                            geometry: observed,
                        });
                        prober.submit_augment_tip(probe_gen, target.clone(), target_pid, ready_ctx);
                    }
                    Backend::Tip {
                        bridge: Some(Box::new(bridge)),
                        options,
                        profile_guard,
                        last_tsf_supported,
                        last_tsf_can_insert,
                        last_epoch,
                        native_clean,
                    }
                }
                Ok((bridge, reply)) => {
                    if can_fallback_from_reply(&reply) {
                        let reason = reply.detail;
                        drop(bridge);
                        drop(profile_guard);
                        shared.set_stage(SessionStage::UnicodeProbe);
                        let (mut baseline, initial_geo) = instant_unicode_baseline(&target, 1);
                        let suffix =
                            (!reason.is_empty()).then(|| format!("TIP fallback: {reason}"));
                        if let Some(ref s) = suffix
                            && baseline.can_insert
                        {
                            baseline.detail = format!("{} ({s})", baseline.detail);
                        }
                        let last_ctx = Arc::new(Mutex::new(baseline.clone()));
                        let probe_gen = prober.advance_generation();
                        if !shared.revoked.load(Ordering::Acquire) {
                            shared.emit(Event::Ready {
                                context: baseline.clone(),
                                geometry: initial_geo,
                            });
                            prober.submit_unicode_async(UnicodeProbeRequest {
                                generation: probe_gen,
                                target: target.clone(),
                                epoch: 1,
                                fallback_suffix: suffix,
                                baseline,
                                last_unicode_ctx: last_ctx.clone(),
                                refresh_epoch: None,
                                emit_unchanged: false,
                            });
                        }
                        Backend::Unicode {
                            epoch: Arc::new(AtomicU64::new(1)),
                            last_ctx,
                        }
                    } else {
                        shared.emit(Event::Failed {
                            failure: reply.failure.clone().unwrap_or_else(|| {
                                Failure::new(FailureKind::Unavailable, "attach rejected")
                            }),
                            detail: reply.detail,
                        });
                        let cleanup = if reply.failure.as_ref().is_some_and(|failure| {
                            matches!(
                                failure.kind,
                                FailureKind::CleanupPending | FailureKind::OutcomeUnknown
                            )
                        }) {
                            Cleanup::Pending
                        } else {
                            Cleanup::Complete
                        };
                        shared.revoke();
                        drop(bridge);
                        drop(profile_guard);
                        return cleanup;
                    }
                }
                Err(error) => {
                    let uncertain = dispatched.load(Ordering::Acquire);
                    drop(profile_guard);
                    if !uncertain {
                        shared.set_stage(SessionStage::UnicodeProbe);
                        let (mut baseline, initial_geo) = instant_unicode_baseline(&target, 1);
                        let suffix = Some(format!("TIP attach skipped: {error:#}"));
                        if let Some(ref s) = suffix
                            && baseline.can_insert
                        {
                            baseline.detail = format!("{} ({s})", baseline.detail);
                        }
                        let last_ctx = Arc::new(Mutex::new(baseline.clone()));
                        let probe_gen = prober.advance_generation();
                        if !shared.revoked.load(Ordering::Acquire) {
                            shared.emit(Event::Ready {
                                context: baseline.clone(),
                                geometry: initial_geo,
                            });
                            prober.submit_unicode_async(UnicodeProbeRequest {
                                generation: probe_gen,
                                target: target.clone(),
                                epoch: 1,
                                fallback_suffix: suffix,
                                baseline,
                                last_unicode_ctx: last_ctx.clone(),
                                refresh_epoch: None,
                                emit_unchanged: false,
                            });
                        }
                        Backend::Unicode {
                            epoch: Arc::new(AtomicU64::new(1)),
                            last_ctx,
                        }
                    } else {
                        let detail = format!("text attach: {error:#}");
                        shared.emit(Event::Failed {
                            failure: Failure::new(FailureKind::OutcomeUnknown, detail.clone()),
                            detail,
                        });
                        return Cleanup::Pending;
                    }
                }
            }
        }
        None => {
            shared.set_stage(SessionStage::UnicodeProbe);
            let (baseline, initial_geo) = instant_unicode_baseline(&target, 1);
            let last_ctx = Arc::new(Mutex::new(baseline.clone()));
            let probe_gen = prober.advance_generation();
            if !shared.revoked.load(Ordering::Acquire) {
                shared.emit(Event::Ready {
                    context: baseline.clone(),
                    geometry: initial_geo,
                });
                prober.submit_unicode_async(UnicodeProbeRequest {
                    generation: probe_gen,
                    target: target.clone(),
                    epoch: 1,
                    fallback_suffix: None,
                    baseline,
                    last_unicode_ctx: last_ctx.clone(),
                    refresh_epoch: None,
                    emit_unchanged: false,
                });
            }
            Backend::Unicode {
                epoch: Arc::new(AtomicU64::new(1)),
                last_ctx,
            }
        }
    };

    loop {
        if shared.revoked.load(Ordering::Acquire) {
            break;
        }
        focus_hooks.sync_child(target.hwnd());
        let (command, refresh) = {
            let mut queue = shared
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                queue.commands.pop_front(),
                std::mem::take(&mut queue.refresh),
            )
        };

        if let Some((request, operation)) = command {
            match &mut backend {
                Backend::Unicode { epoch, last_ctx } => match operation {
                    Operation::Snapshot => {
                        shared.set_stage(SessionStage::UnicodeProbe);
                        let probe_gen = prober.advance_generation();
                        let cur_epoch = epoch.load(Ordering::Acquire);
                        if let Some(outcome) =
                            prober.probe_unicode_revocable(probe_gen, target.clone(), cur_epoch)
                        {
                            *last_ctx.lock().unwrap_or_else(|e| e.into_inner()) =
                                outcome.context.clone();
                            shared.emit(Event::Completed {
                                request,
                                reply: Reply::accepted(outcome.context),
                                geometry: outcome.geometry,
                            });
                        } else {
                            shared.emit(Event::Completed {
                                request,
                                reply: Reply::rejected(
                                    Failure::new(
                                        FailureKind::Cancelled,
                                        "lease revoked during text snapshot",
                                    ),
                                    last_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                                ),
                                geometry: None,
                            });
                        }
                    }
                    Operation::Insert { ref text, .. } => {
                        shared.set_stage(SessionStage::UnicodeInsert);
                        let fallback = last_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        let cur_epoch = epoch.load(Ordering::Acquire);
                        if let Some(next_ctx) = execute_unicode_insert(
                            UnicodeInsertTarget {
                                shared: &shared,
                                target: &target,
                                prober: &mut prober,
                                bridge: None,
                            },
                            request,
                            text,
                            cur_epoch,
                            &fallback,
                        ) {
                            *last_ctx.lock().unwrap_or_else(|e| e.into_inner()) = next_ctx;
                        }
                    }
                    _ => {
                        shared.emit(Event::Completed {
                            request,
                            reply: Reply::rejected(
                                Failure::new(
                                    FailureKind::Unavailable,
                                    "native composition requires installed text service",
                                ),
                                last_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                            ),
                            geometry: None,
                        });
                    }
                },
                Backend::Tip {
                    bridge,
                    last_tsf_supported,
                    last_tsf_can_insert,
                    last_epoch,
                    native_clean,
                    ..
                } => {
                    let before = target.snapshot().ok();
                    let current_pid = before.as_ref().map_or(target_pid, |snap| snap.pid);
                    if let Operation::Insert { ref text, .. } = operation
                        && !*last_tsf_supported
                        && !*last_tsf_can_insert
                    {
                        shared.set_stage(SessionStage::UnicodeInsert);
                        let _ = execute_unicode_insert(
                            UnicodeInsertTarget {
                                shared: &shared,
                                target: &target,
                                prober: &mut prober,
                                bridge: bridge.as_deref(),
                            },
                            request,
                            text,
                            *last_epoch,
                            &Context::default(),
                        );
                    } else if let Some(active_bridge) = bridge.as_ref() {
                        shared.set_stage(SessionStage::Invoke);
                        native_clean.begin_operation(&operation);
                        match active_bridge.invoke(operation.clone()) {
                            Ok(mut reply) => {
                                native_clean.finish_operation(&operation, &reply);
                                *last_tsf_supported = reply.context.supported;
                                *last_tsf_can_insert = reply.context.can_insert;
                                if reply.context.epoch != 0 {
                                    *last_epoch = reply.context.epoch;
                                }
                                apply_instant_win32_context(&target, &mut reply.context);
                                let observed = geometry(&target, before, &mut reply.context);
                                let unknown = reply.failure.as_ref().is_some_and(|failure| {
                                    matches!(
                                        failure.kind,
                                        FailureKind::OutcomeUnknown | FailureKind::CleanupPending
                                    )
                                });
                                let follow_ctx = reply.context.clone();
                                let probe_gen = prober.advance_generation();
                                shared.emit(Event::Completed {
                                    request,
                                    reply,
                                    geometry: observed,
                                });
                                if unknown {
                                    shared.revoke();
                                    break;
                                }
                                prober.submit_augment_tip(
                                    probe_gen,
                                    target.clone(),
                                    current_pid,
                                    follow_ctx,
                                );
                            }
                            Err(error) => {
                                fail_request(&shared, request, &error);
                                break;
                            }
                        }
                    }
                }
            }
            if refresh {
                shared
                    .queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .refresh = true;
            }
            continue;
        }

        if refresh {
            let mut transition_to_unicode: Option<u64> = None;
            let mut early_cleanup: Option<Cleanup> = None;
            match &mut backend {
                Backend::Unicode { epoch, last_ctx } => {
                    shared.set_stage(SessionStage::UnicodeProbe);
                    let prev = last_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let cur_epoch = epoch.load(Ordering::Acquire);
                    let probe_gen = prober.advance_generation();
                    prober.submit_unicode_async(UnicodeProbeRequest {
                        generation: probe_gen,
                        target: target.clone(),
                        epoch: cur_epoch,
                        fallback_suffix: None,
                        baseline: prev,
                        last_unicode_ctx: last_ctx.clone(),
                        refresh_epoch: Some(epoch.clone()),
                        emit_unchanged: true,
                    });
                }
                Backend::Tip {
                    bridge,
                    options,
                    last_tsf_supported,
                    last_tsf_can_insert,
                    last_epoch,
                    native_clean,
                    ..
                } => {
                    // In multi-threaded or multi-process apps (Win11 Notepad's
                    // RichEditD2DPT or New Outlook's WebView2 msedgewebview2.exe),
                    // switching focus moves to another UI thread inside the same
                    // top-level window. Cleanly rebind to it while keeping the
                    // single transient profile guard alive across the switch.
                    if let Ok(snap) = target.snapshot()
                        && let (_, _, next_tid) = crate::bridge::resolve_dispatch_target(
                            target.hwnd(),
                            snap.pid,
                            snap.thread_id,
                        )
                        && bridge
                            .as_ref()
                            .is_some_and(|active| next_tid != active.dispatch_thread())
                    {
                        prober.advance_generation();
                        shared.set_stage(SessionStage::RebindDetach);
                        let old_bridge = bridge.take().expect("checked active bridge");
                        let rebind_clean = native_clean.is_clean();
                        let rebind_timeout = if rebind_clean {
                            options.deadline.min(CLEAN_DETACH_TIMEOUT)
                        } else {
                            options.deadline
                        };
                        let deadline = Instant::now() + rebind_timeout;
                        let detach = old_bridge.detach_with_timeout(rebind_timeout);
                        // Drop old_bridge BEFORE reattaching so its Drop unhooks
                        // and removes the previous target marker cleanly first.
                        drop(old_bridge);
                        let wait = if detach.is_err() && !rebind_clean {
                            deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis() as u32
                        } else {
                            0
                        };
                        let released = detach
                            .as_ref()
                            .is_ok_and(|r| r.accepted && r.context.composition.is_none())
                            || shared.observe_release(wait);
                        if !released {
                            if rebind_clean && detach.is_err() {
                                shared.revoke();
                            }
                            early_cleanup =
                                Some(cleanup_result(&shared, detach, false, rebind_clean));
                        } else if shared.revoked.load(Ordering::Acquire) {
                            early_cleanup = Some(Cleanup::Complete);
                        } else {
                            shared.released.reset();
                            shared.set_stage(SessionStage::RebindAttach);
                            let switch_dispatched = AtomicBool::new(false);
                            match Bridge::attach(
                                target.clone(),
                                &options.tip_dll,
                                lease,
                                &notice,
                                &shared,
                                options.deadline,
                                &switch_dispatched,
                            ) {
                                Ok((next_bridge, next_reply)) if next_reply.accepted => {
                                    *bridge = Some(Box::new(next_bridge));
                                    *native_clean =
                                        NativeCleanState::from_context(&next_reply.context);
                                    if next_reply.context.epoch != 0 {
                                        *last_epoch = next_reply.context.epoch;
                                    }
                                }
                                Ok((next_bridge, next_reply)) => {
                                    let fallback = can_fallback_from_reply(&next_reply);
                                    drop(next_bridge);
                                    if fallback {
                                        transition_to_unicode = Some(last_epoch.saturating_add(1));
                                    } else {
                                        let failure = next_reply.failure.unwrap_or_else(|| {
                                            Failure::new(
                                                FailureKind::Unavailable,
                                                "rebind attach rejected",
                                            )
                                        });
                                        shared.emit(Event::Failed {
                                            detail: next_reply.detail,
                                            failure,
                                        });
                                        shared.revoke();
                                        early_cleanup = Some(Cleanup::Complete);
                                    }
                                }
                                Err(error) => {
                                    let uncertain = switch_dispatched.load(Ordering::Acquire);
                                    if !uncertain {
                                        transition_to_unicode = Some(last_epoch.saturating_add(1));
                                    } else {
                                        let detail = format!("text rebind attach: {error:#}");
                                        shared.emit(Event::Failed {
                                            failure: Failure::new(
                                                FailureKind::OutcomeUnknown,
                                                detail.clone(),
                                            ),
                                            detail,
                                        });
                                        early_cleanup = Some(Cleanup::Pending);
                                    }
                                }
                            }
                        }
                    }

                    if early_cleanup.is_none()
                        && transition_to_unicode.is_none()
                        && let Some(active_bridge) = bridge.as_ref()
                    {
                        shared.set_stage(SessionStage::RefreshSnapshot);
                        let before = target.snapshot().ok();
                        let current_pid = before.as_ref().map_or(target_pid, |snap| snap.pid);
                        match active_bridge.invoke(Operation::Snapshot) {
                            Ok(mut reply) => {
                                native_clean.observe_context(&reply.context);
                                *last_tsf_supported = reply.context.supported;
                                *last_tsf_can_insert = reply.context.can_insert;
                                if reply.context.epoch != 0 {
                                    *last_epoch = reply.context.epoch;
                                }
                                apply_instant_win32_context(&target, &mut reply.context);
                                let observed = geometry(&target, before, &mut reply.context);
                                let follow_ctx = reply.context.clone();
                                let probe_gen = prober.advance_generation();
                                if !emit_observation(&shared, reply, observed) {
                                    break;
                                }
                                prober.submit_augment_tip(
                                    probe_gen,
                                    target.clone(),
                                    current_pid,
                                    follow_ctx,
                                );
                            }
                            Err(error) => {
                                fail_observation(&shared, &error);
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(cleanup) = early_cleanup {
                drop(prober);
                drop(backend);
                return cleanup;
            }
            if let Some(next_epoch) = transition_to_unicode {
                drop(backend);
                shared.set_stage(SessionStage::UnicodeProbe);
                let (baseline, geo) = instant_unicode_baseline(&target, next_epoch);
                let last_ctx = Arc::new(Mutex::new(baseline.clone()));
                let probe_gen = prober.advance_generation();
                if !shared.revoked.load(Ordering::Acquire) {
                    shared.emit(Event::Context {
                        context: baseline.clone(),
                        geometry: geo,
                    });
                    prober.submit_unicode_async(UnicodeProbeRequest {
                        generation: probe_gen,
                        target: target.clone(),
                        epoch: next_epoch,
                        fallback_suffix: None,
                        baseline,
                        last_unicode_ctx: last_ctx.clone(),
                        refresh_epoch: None,
                        emit_unchanged: false,
                    });
                }
                backend = Backend::Unicode {
                    epoch: Arc::new(AtomicU64::new(next_epoch)),
                    last_ctx,
                };
            }
        }

        if pump_focus_events() {
            shared
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .refresh = true;
            continue;
        }

        shared.set_stage(SessionStage::Idle);
        let has_notice = matches!(backend, Backend::Tip { .. });
        let handles_tip = [shared.revoke.0, shared.request.0, shared.notice.0];
        let handles_uni = [shared.revoke.0, shared.request.0];
        let handles: &[HANDLE] = if has_notice {
            &handles_tip
        } else {
            &handles_uni
        };
        // SAFETY: shared retains each event until the worker has stopped.
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(Some(handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        let msg_index = WAIT_OBJECT_0.0 + handles.len() as u32;
        if has_notice && wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 2) {
            shared
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .refresh = true;
        } else if wait == WAIT_EVENT(msg_index) {
            if pump_focus_events() {
                shared
                    .queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .refresh = true;
            }
        } else if wait != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            shared.revoke();
            break;
        }
    }

    // Abandon any wedged accessibility probe thread immediately before detaching.
    drop(prober);
    shared.revoke();
    let pending = {
        let mut queue = shared
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        queue.commands.drain(..).collect::<Vec<_>>()
    };
    for (request, _) in pending {
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(
                Failure::new(FailureKind::Cancelled, "lease revoked before execution"),
                Context::default(),
            ),
            geometry: None,
        });
    }

    match backend {
        Backend::Tip {
            bridge: Some(bridge),
            options,
            profile_guard,
            native_clean,
            ..
        } => {
            shared.set_stage(SessionStage::Detach);
            let clean = native_clean.is_clean();
            let timeout = if clean {
                options.deadline.min(CLEAN_DETACH_TIMEOUT)
            } else {
                options.deadline
            };
            let deadline = Instant::now() + timeout;
            let result = bridge.detach_with_timeout(timeout);
            shared.set_stage(SessionStage::DropBridge);
            drop(bridge);
            shared.set_stage(SessionStage::ObserveRelease);
            let wait = if result.as_ref().is_err() && !clean {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32
            } else {
                0
            };
            let released = shared.observe_release(wait);
            drop(profile_guard);
            cleanup_result(&shared, result, released, clean)
        }
        Backend::Tip {
            bridge: None,
            profile_guard,
            ..
        } => {
            drop(profile_guard);
            Cleanup::Complete
        }
        Backend::Unicode { .. } => Cleanup::Complete,
    }
}
fn emit_observation(shared: &Shared, reply: Reply, geometry: Option<WindowSnapshot>) -> bool {
    if !reply.accepted {
        let failure = reply.failure.unwrap_or_else(|| {
            Failure::new(
                FailureKind::InvalidRequest,
                "background observation returned an invalid rejection",
            )
        });
        shared.revoke();
        shared.emit(Event::Failed {
            failure,
            detail: reply.detail,
        });
        return false;
    }
    shared.emit(Event::Context {
        context: reply.context,
        geometry,
    });
    true
}
fn fail_request(shared: &Shared, request: u64, error: &anyhow::Error) {
    // Dispatch may already have reached a write edit. Cancelling its wait does
    // not prove that the document was untouched, so this must never be replayed.
    shared.emit(Event::Completed {
        request,
        reply: Reply::rejected(
            Failure::new(
                FailureKind::OutcomeUnknown,
                format!("text request: {error:#}"),
            ),
            Context::default(),
        ),
        geometry: None,
    });
    shared.revoke();
}
fn fail_observation(shared: &Shared, error: &anyhow::Error) {
    use crate::ipc::WaitError;
    let wait = error.downcast_ref::<WaitError>();
    if matches!(wait, Some(WaitError::Cancelled)) && shared.revoked.load(Ordering::Acquire) {
        // A revoked read has no new result to publish. The caller still exits
        // through detach and cannot report Closed until native cleanup finishes.
        return;
    }
    let kind = match wait {
        Some(WaitError::Cancelled) => FailureKind::Cancelled,
        Some(WaitError::Native(error)) => FailureKind::Native {
            hresult: Some(error.code().0),
        },
        Some(WaitError::Deadline) | None => error.downcast_ref::<windows::core::Error>().map_or(
            FailureKind::OutcomeUnknown,
            |error| FailureKind::Native {
                hresult: Some(error.code().0),
            },
        ),
    };
    let detail = format!("text observation: {error:#}");
    shared.emit(Event::Failed {
        failure: Failure::new(kind, detail.clone()),
        detail,
    });
    shared.revoke();
}
fn cleanup_result(
    shared: &Shared,
    result: anyhow::Result<Reply>,
    release_confirmed: bool,
    native_clean: bool,
) -> Cleanup {
    if result
        .as_ref()
        .is_ok_and(|reply| reply.accepted && reply.context.composition.is_none())
        || release_confirmed
        || (native_clean && result.is_err())
    {
        return Cleanup::Complete;
    }
    let failure = match result {
        Ok(reply) => reply.failure.unwrap_or_else(|| {
            Failure::new(
                FailureKind::CleanupPending,
                format!(
                    "detach did not release native composition: {}",
                    reply.detail
                ),
            )
        }),
        Err(error) => {
            let native = match error.downcast_ref::<crate::ipc::WaitError>() {
                Some(crate::ipc::WaitError::Native(error)) => Some(error),
                _ => error.downcast_ref::<windows::core::Error>(),
            };
            Failure::new(
                native.map_or(FailureKind::OutcomeUnknown, |error| FailureKind::Native {
                    hresult: Some(error.code().0),
                }),
                format!("text detach: {error:#}"),
            )
        }
    };
    shared.emit(Event::Failed {
        detail: failure.message.clone(),
        failure,
    });
    Cleanup::Pending
}
fn finish(shared: &Shared, cleanup: Cleanup) {
    shared.revoke();
    let pending = {
        let mut queue = shared
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        queue.commands.drain(..).collect::<Vec<_>>()
    };
    for (request, _) in pending {
        shared.emit(Event::Completed {
            request,
            reply: Reply::rejected(
                Failure::new(FailureKind::Cancelled, "lease ended before execution"),
                Context::default(),
            ),
            geometry: None,
        });
    }
    shared.set_stage(SessionStage::Finished);
    shared.closed.store(true, Ordering::Release);
    shared.emit(Event::Closed { cleanup });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revoked_background_snapshot_still_requires_cleanup_without_false_failure() {
        let session = session();
        let name = format!(
            "Local\\AnyRemote.Text.Test.{:?}",
            crate::bridge::unique().unwrap()
        );
        let mapping = crate::ipc::Mapping::create(
            &name,
            std::process::id(),
            // SAFETY: reads only this test thread's identity.
            unsafe { GetCurrentThreadId() },
            &crate::ipc::Command::Invoke {
                lease: [1, 2],
                operation: Operation::Snapshot,
            },
        )
        .unwrap();
        session.revoke();
        let error = mapping
            .wait_or_stop(Some(session.shared.revoke.0), Duration::ZERO)
            .unwrap_err();
        fail_observation(&session.shared, &error);
        assert!(session.try_recv().unwrap().is_none());
        assert!(!session.shared.closed.load(Ordering::Acquire));
        let cleanup = cleanup_result(
            &session.shared,
            Ok(Reply::accepted(Context::default())),
            false,
            false,
        );
        finish(&session.shared, cleanup);
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Closed {
                cleanup: Cleanup::Complete
            })
        ));
        assert!(session.try_recv().unwrap().is_none());
    }
    #[test]
    fn observation_timeout_or_native_failure_is_never_hidden_by_revocation() {
        for revoked in [false, true] {
            for (error, expected) in [
                (crate::ipc::WaitError::Deadline, FailureKind::OutcomeUnknown),
                (
                    crate::ipc::WaitError::Native(windows::core::Error::from_hresult(
                        ERROR_INVALID_HANDLE.to_hresult(),
                    )),
                    FailureKind::Native {
                        hresult: Some(ERROR_INVALID_HANDLE.to_hresult().0),
                    },
                ),
            ] {
                let session = session();
                if revoked {
                    session.revoke();
                }
                fail_observation(&session.shared, &error.into());
                assert!(matches!(
                    session.try_recv().unwrap(),
                    Some(Event::Failed { failure, .. }) if failure.kind == expected
                ));
                assert!(session.shared.revoked.load(Ordering::Acquire));
            }
        }
    }
    #[test]
    fn cancellation_of_a_dispatched_write_does_not_claim_document_unchanged() {
        let session = session();
        session
            .submit(
                1,
                Operation::Commit {
                    composition: 1,
                    serial: 1,
                    text: vec![b'a' as u16],
                },
            )
            .unwrap();
        session
            .shared
            .queue
            .lock()
            .unwrap()
            .commands
            .pop_front()
            .unwrap();
        session.revoke();
        fail_request(&session.shared, 1, &crate::ipc::WaitError::Cancelled.into());
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Completed { request: 1, reply, .. })
                if reply.failure.as_ref().unwrap().kind == FailureKind::OutcomeUnknown
        ));
    }
    #[test]
    fn late_cleanup_requires_the_same_lease_or_its_original_process() {
        let former = session();
        let current = session();
        former.shared.released.set();
        current.revoke();
        assert!(former.shared.observe_release(0));
        assert!(!current.shared.observe_release(0));
        // SAFETY: the fixture uses a private event as a retained process handle.
        unsafe { SetEvent(current.shared.target_process()).unwrap() };
        assert!(current.shared.observe_release(0));
        let waiting = session();
        let worker = waiting.shared.clone();
        let wait = std::thread::spawn(move || worker.observe_release(INFINITE));
        drop(waiting);
        assert!(!wait.join().unwrap());
    }

    #[test]
    fn cleanup_failure_preserves_native_and_domain_diagnostics_before_closed() {
        let session = session();
        let denied =
            windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0005_u32 as i32));
        assert_eq!(
            cleanup_result(&session.shared, Err(denied.into()), false, false),
            Cleanup::Pending
        );
        finish(&session.shared, Cleanup::Pending);
        let Some(Event::Failed { failure, detail }) = session.try_recv().unwrap() else {
            panic!("missing native detail")
        };
        assert_eq!(
            failure.kind,
            FailureKind::Native {
                hresult: Some(0x8007_0005_u32 as i32)
            }
        );
        assert!(detail.starts_with("text detach:"));
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Closed {
                cleanup: Cleanup::Pending
            })
        ));

        let session = self::session();
        let failure = Failure::new(FailureKind::FocusLost, "native owner was retired");
        assert_eq!(
            cleanup_result(
                &session.shared,
                Ok(Reply::rejected(failure.clone(), Context::default())),
                false,
                false,
            ),
            Cleanup::Pending
        );
        let Some(Event::Failed {
            failure: actual, ..
        }) = session.try_recv().unwrap()
        else {
            panic!("missing typed rejection")
        };
        assert_eq!(actual, failure);
        assert_eq!(
            cleanup_result(
                &session.shared,
                Err(anyhow::anyhow!("target exited")),
                true,
                false,
            ),
            Cleanup::Complete
        );
        assert!(session.try_recv().unwrap().is_none());
    }
    #[test]
    fn worker_restores_borrowed_desktop_before_closing_owned_handle() {
        let mut desktop = Desktop::current().unwrap();
        std::thread::spawn(move || {
            // SAFETY: the fresh test worker has no windows, hooks or native
            // input. It only changes its own desktop association temporarily.
            unsafe {
                let initial = GetThreadDesktop(GetCurrentThreadId()).unwrap();
                SetThreadDesktop(desktop.0).unwrap();
                assert_eq!(GetThreadDesktop(GetCurrentThreadId()).unwrap(), desktop.0);
                SetThreadDesktop(initial).unwrap();
                desktop.close().unwrap();
                assert!(desktop.0.is_invalid());
                assert_eq!(GetThreadDesktop(GetCurrentThreadId()).unwrap(), initial);
                // The borrowed handle was not closed as part of owned cleanup.
                let mut flags = USEROBJECTFLAGS::default();
                GetUserObjectInformationW(
                    HANDLE(initial.0),
                    UOI_FLAGS,
                    Some((&mut flags as *mut USEROBJECTFLAGS).cast()),
                    size_of::<USEROBJECTFLAGS>() as u32,
                    None,
                )
                .unwrap();
            }
        })
        .join()
        .unwrap();
    }
    fn session() -> Session {
        Session {
            shared: Arc::new(Shared {
                queue: Mutex::default(),
                changed: Signal::new(None, false).unwrap(),
                request: Signal::new(None, false).unwrap(),
                revoke: Signal::new(None, true).unwrap(),
                notice: Signal::new(None, false).unwrap(),
                released: Signal::new(None, true).unwrap(),
                disposed: Signal::new(None, true).unwrap(),
                // SAFETY: this test owns a fresh non-signaled waitable object
                // standing in for the exact live process of a native lease.
                target_process: unsafe {
                    OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).unwrap().0)
                },
                target_thread: Mutex::new(None),
                revoked: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                stage: AtomicU8::new(SessionStage::Opening as u8),
            }),
        }
    }
    #[test]
    fn opening_failure_completes_every_accepted_request_and_releases_capacity() {
        let session = session();
        for request in 1..=16 {
            session.submit(request, Operation::Snapshot).unwrap();
        }
        assert!(matches!(
            session.submit(17, Operation::Snapshot),
            Err(Error::QueueFull)
        ));
        finish(&session.shared, Cleanup::Complete);
        for expected in 1..=16 {
            match session.try_recv().unwrap().unwrap() {
                Event::Completed { request, reply, .. } => {
                    assert_eq!(request, expected);
                    assert_eq!(reply.failure.unwrap().kind, FailureKind::Cancelled);
                }
                event => panic!("unexpected {event:?}"),
            }
        }
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Closed {
                cleanup: Cleanup::Complete
            })
        ));
        assert!(session.try_recv().unwrap().is_none());
        assert_eq!(session.shared.queue.lock().unwrap().outstanding, 0);
        assert!(matches!(
            session.submit(18, Operation::Snapshot),
            Err(Error::Closed)
        ));
    }

    #[test]
    fn target_thread_exit_confirms_release_while_process_stays_alive() {
        let session = session();
        // SAFETY: fresh non-signaled event standing in for a live target UI thread.
        let thread_event = unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).unwrap().0)
        };
        let raw_thread = HANDLE(thread_event.as_raw_handle());
        session.shared.set_target_thread(Some(thread_event));
        assert!(!session.shared.observe_release(0));
        // Signaling the hooked target thread (without exiting target_process)
        // proves thread-local TSF ownership has ended cleanly.
        // SAFETY: raw_thread is retained inside session.shared.target_thread.
        unsafe { SetEvent(raw_thread).unwrap() };
        assert!(session.shared.observe_release(0));
    }
    #[test]
    fn terminal_result_removes_older_coalesced_context() {
        let session = session();
        session.submit(1, Operation::Snapshot).unwrap();
        session.shared.emit(Event::Context {
            context: Context {
                revision: 1,
                ..Default::default()
            },
            geometry: None,
        });
        session.shared.emit(Event::Completed {
            request: 1,
            reply: Reply::accepted(Context {
                revision: 2,
                ..Default::default()
            }),
            geometry: None,
        });
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Completed { .. })
        ));
        assert!(session.try_recv().unwrap().is_none());
        session.shared.emit(Event::Context {
            context: Context {
                revision: 3,
                ..Default::default()
            },
            geometry: None,
        });
        assert!(matches!(
            session.try_recv().unwrap(),
            Some(Event::Context {
                context: Context { revision: 3, .. },
                ..
            })
        ));
    }
    #[test]
    fn rejected_background_observation_preserves_failure_and_revokes() {
        for kind in [
            FailureKind::FocusLost,
            FailureKind::StaleContext,
            FailureKind::Unavailable,
            FailureKind::CleanupPending,
            FailureKind::OutcomeUnknown,
        ] {
            let session = session();
            session.shared.emit(Event::Context {
                context: Context::default(),
                geometry: None,
            });
            assert!(!emit_observation(
                &session.shared,
                Reply::rejected(Failure::new(kind, "denied"), Context::default()),
                None
            ));
            assert!(session.shared.revoked.load(Ordering::Acquire));
            match session.try_recv().unwrap().unwrap() {
                Event::Failed { failure, .. } => assert_eq!(failure.kind, kind),
                event => panic!("unexpected {event:?}"),
            }
            assert!(session.try_recv().unwrap().is_none());
            assert!(matches!(
                session.submit(1, Operation::Snapshot),
                Err(Error::Closed)
            ));
        }
    }

    #[test]
    fn retryable_observer_detail_distinguishes_transient_race_from_cached_dll() {
        assert!(is_retryable_observer_detail(
            "in-process IMM32/caret observation active (TSF unavailable: ActivateProfile did not confirm success (0x00000001))"
        ));
        assert!(is_retryable_observer_detail(
            "in-process IMM32/caret observation active (TSF unavailable: text profile must be explicitly enabled for this user)"
        ));
        assert!(!is_retryable_observer_detail(
            "in-process IMM32/caret observation active (TSF unavailable: target process retains another cached TIP DLL instance)"
        ));
        assert!(!is_retryable_observer_detail("TSF native composition"));
        assert!(!is_retryable_observer_detail("attached"));

        assert!(is_still_observer_detail(
            "in-process IMM32/caret observation active; committed Unicode input"
        ));
        assert!(is_still_observer_detail(
            "in-process IMM32/caret observation active (TSF unavailable: ActivateProfile S_FALSE)"
        ));
        assert!(!is_still_observer_detail(
            "in-process IMM32/caret observation active (TSF unavailable: target process retains another cached TIP DLL instance)"
        ));
        assert!(!is_still_observer_detail("TSF native composition"));
    }

    #[test]
    fn blocking_accessibility_prober_never_stalls_ready_or_revoke_cleanup() {
        use anyremote_windows_control::WindowTracker;
        use windows::core::w;

        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                // SAFETY: destroys the private test window owned by this guard.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // SAFETY: private hidden window for testing session probe decoupling.
        let window = HiddenWindow(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();

        // 1. Verify AsyncProber abandons a permanently-blocking TIP probe
        //    without hanging drop and never emits stale Context after unblock.
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let tip_session = session();
        {
            let entered_probe = entered.clone();
            let gate_probe = gate.clone();
            let mut prober = AsyncProber::with_executor(
                tip_session.shared.clone(),
                Box::new(move |_| {
                    {
                        let (lock, cv) = &*entered_probe;
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    let (lock, cv) = &*gate_probe;
                    let mut release = lock.lock().unwrap();
                    while !*release {
                        release = cv.wait(release).unwrap();
                    }
                    ProbeOutcome {
                        context: Context {
                            can_insert: true,
                            caret: Some([10, 20, 12, 40]),
                            clipped: false,
                            ..Context::default()
                        },
                        geometry: None,
                        changed: true,
                    }
                }),
            );
            let probe_gen = prober.advance_generation();
            let start = Instant::now();
            prober.submit_augment_tip(
                probe_gen,
                target.clone(),
                std::process::id(),
                Context::default(),
            );
            assert!(start.elapsed() < Duration::from_millis(100));

            let (lock, cv) = &*entered;
            let mut started = lock.lock().unwrap();
            let (guard, timeout) = cv
                .wait_timeout_while(started, Duration::from_secs(2), |s| !*s)
                .unwrap();
            started = guard;
            assert!(!timeout.timed_out() && *started);

            // Drop prober while the background probe is wedged; must return immediately.
            let drop_start = Instant::now();
            drop(prober);
            assert!(drop_start.elapsed() < Duration::from_millis(100));
        }
        // Even after unblocking the abandoned probe thread, stale Context must not publish.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(tip_session.try_recv().unwrap().is_none());

        // 2. Verify full `run_session_with_prober` emits Ready promptly, revokes
        //    cleanly into `Closed(Complete)` while the accessibility probe stays
        //    permanently blocked, and records `finished` stage.
        let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
        let uni_session = session();
        let worker_shared = uni_session.shared.clone();
        let worker_target = target.clone();
        let gate2_probe = gate2.clone();
        let worker = std::thread::spawn(move || {
            let prober = AsyncProber::with_executor(
                worker_shared.clone(),
                Box::new(move |_| {
                    let (lock, cv) = &*gate2_probe;
                    let mut release = lock.lock().unwrap();
                    while !*release {
                        release = cv.wait(release).unwrap();
                    }
                    ProbeOutcome {
                        context: Context::default(),
                        geometry: None,
                        changed: true,
                    }
                }),
            );
            let cleanup = run_session_with_prober(
                worker_shared.clone(),
                worker_target,
                None,
                [1, 2],
                "test".into(),
                prober,
            );
            finish(&worker_shared, cleanup);
        });

        // Ready must arrive immediately from instant Win32 baseline while the
        // async accessibility probe stays wedged (zero magic timers).
        let open_start = Instant::now();
        // SAFETY: uni_session retains its event handle for this wait.
        let ready_wait = unsafe { WaitForSingleObject(uni_session.event(), 1_000) };
        assert_eq!(ready_wait, WAIT_OBJECT_0);
        assert!(open_start.elapsed() < Duration::from_millis(200));
        assert!(matches!(
            uni_session.try_recv().unwrap(),
            Some(Event::Ready { .. })
        ));

        // Submit a synchronous Operation::Snapshot while the probe thread is
        // wedged: revoking must interrupt the pure event-driven wait immediately
        // and emit Completed(Cancelled) followed by Closed(Complete).
        uni_session.submit(1, Operation::Snapshot).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let revoke_start = Instant::now();
        uni_session.revoke();
        let mut saw_completed = false;
        let mut saw_closed = false;
        while !(saw_completed && saw_closed) {
            // SAFETY: uni_session retains its event handle for this wait.
            let wait = unsafe { WaitForSingleObject(uni_session.event(), 1_000) };
            assert_eq!(wait, WAIT_OBJECT_0);
            while let Some(ev) = uni_session.try_recv().unwrap() {
                match ev {
                    Event::Completed {
                        request: 1, reply, ..
                    } => {
                        assert_eq!(reply.failure.unwrap().kind, FailureKind::Cancelled);
                        saw_completed = true;
                    }
                    Event::Closed {
                        cleanup: Cleanup::Complete,
                    } => {
                        saw_closed = true;
                    }
                    other => panic!("unexpected event during revoke: {other:?}"),
                }
            }
        }
        assert!(revoke_start.elapsed() < Duration::from_millis(250));
        assert_eq!(uni_session.stage_name(), "finished");
        worker.join().unwrap();

        // Release the test probe thread cleanly.
        {
            let (lock, cv) = &*gate2;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
    }

    #[test]
    fn needs_async_accessibility_probe_skips_sensitive_readonly_and_valid_caret() {
        let valid_tsf = Context {
            supported: true,
            caret: Some([10, 20, 12, 40]),
            clipped: false,
            ..Context::default()
        };
        assert!(!needs_async_accessibility_probe(&valid_tsf));

        let missing_caret_tsf = Context {
            supported: true,
            caret: None,
            clipped: true,
            ..Context::default()
        };
        assert!(needs_async_accessibility_probe(&missing_caret_tsf));

        let readonly = Context {
            read_only: true,
            ..Context::default()
        };
        assert!(!needs_async_accessibility_probe(&readonly));

        let sensitive = Context {
            sensitive: true,
            ..Context::default()
        };
        assert!(!needs_async_accessibility_probe(&sensitive));
    }

    #[test]
    fn native_clean_state_tracks_mutations_and_composition_conservatively() {
        let mut clean = NativeCleanState::from_context(&Context::default());
        assert!(clean.is_clean());

        // Read-only snapshots never taint native cleanliness.
        clean.begin_operation(&Operation::Snapshot);
        assert!(clean.is_clean());
        clean.finish_operation(&Operation::Snapshot, &Reply::accepted(Context::default()));
        assert!(clean.is_clean());

        // In-flight mutating operations mark state dirty until confirmed.
        let begin = Operation::Begin {
            context: 1,
            composition: 1,
        };
        clean.begin_operation(&begin);
        assert!(!clean.is_clean());
        let composing_ctx = Context {
            composition: Some(1),
            ..Context::default()
        };
        clean.finish_operation(&begin, &Reply::accepted(composing_ctx));
        assert!(
            !clean.is_clean(),
            "active composition must keep native state dirty"
        );

        // Committing and clearing composition restores clean state if no uncertain failure occurred.
        let commit = Operation::Commit {
            composition: 1,
            serial: 1,
            text: vec![b'a' as u16],
        };
        clean.begin_operation(&commit);
        assert!(!clean.is_clean());
        clean.finish_operation(&commit, &Reply::accepted(Context::default()));
        assert!(clean.is_clean());

        // OutcomeUnknown / CleanupPending permanently taints the lease until clean detach.
        let insert = Operation::Insert {
            context: 1,
            transaction: 2,
            text: vec![b'x' as u16],
        };
        clean.begin_operation(&insert);
        clean.finish_operation(
            &insert,
            &Reply::rejected(
                Failure::new(FailureKind::OutcomeUnknown, "timed out"),
                Context::default(),
            ),
        );
        assert!(!clean.is_clean());
    }

    #[test]
    fn clean_detach_timeout_completes_without_quarantine_while_dirty_or_rejected_quarantines() {
        // 1. Clean idle lease timing out during detach completes immediately without OutcomeUnknown.
        let clean_session = session();
        let timeout = crate::ipc::WaitError::Deadline;
        assert_eq!(
            cleanup_result(&clean_session.shared, Err(timeout.into()), false, true),
            Cleanup::Complete
        );
        assert!(clean_session.try_recv().unwrap().is_none());

        // 2. Dirty lease (in-flight/uncertain mutation or composition) timing out still quarantines.
        let dirty_session = session();
        assert_eq!(
            cleanup_result(
                &dirty_session.shared,
                Err(crate::ipc::WaitError::Deadline.into()),
                false,
                false,
            ),
            Cleanup::Pending
        );
        assert!(matches!(
            dirty_session.try_recv().unwrap(),
            Some(Event::Failed { failure, .. }) if failure.kind == FailureKind::OutcomeUnknown
        ));

        // 3. Even if host thought native_clean == true, an explicit TIP rejection or surviving
        //    composition strictly quarantines the lease.
        let active_comp_session = session();
        let active_comp_ctx = Context {
            composition: Some(7),
            ..Context::default()
        };
        assert_eq!(
            cleanup_result(
                &active_comp_session.shared,
                Ok(Reply::accepted(active_comp_ctx)),
                false,
                true,
            ),
            Cleanup::Pending
        );
        assert!(matches!(
            active_comp_session.try_recv().unwrap(),
            Some(Event::Failed { failure, .. }) if failure.kind == FailureKind::CleanupPending
        ));
    }

    #[test]
    fn snapshots_geometry_stable_ignores_input_revision_and_enforces_bounds_and_dpi() {
        use anyremote_windows_control::WindowTracker;
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
            },
            core::w,
        };

        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                // SAFETY: destroys the private hidden window owned by this test.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        // SAFETY: hidden STATIC window with no visibility or activation.
        let window = HiddenWindow(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();
        let base = loop {
            match target.snapshot() {
                Ok(snap) => break snap,
                Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
                Err(err) => panic!("unexpected snapshot error: {err:?}"),
            }
        };

        let mut input_changed = base.clone();
        input_changed.input_revision += 3;
        assert!(snapshots_geometry_stable(&base, &input_changed));

        let mut pos_changed = base.clone();
        pos_changed.position_revision += 1;
        assert!(!snapshots_geometry_stable(&base, &pos_changed));

        let mut layout_changed = base.clone();
        layout_changed.layout_revision += 1;
        assert!(!snapshots_geometry_stable(&base, &layout_changed));

        let mut dpi_changed = base.clone();
        dpi_changed.dpi = base.dpi.saturating_add(48);
        assert!(!snapshots_geometry_stable(&base, &dpi_changed));

        let mut bounds_changed = base.clone();
        bounds_changed.window.right += 10;
        assert!(!snapshots_geometry_stable(&base, &bounds_changed));
    }
}
