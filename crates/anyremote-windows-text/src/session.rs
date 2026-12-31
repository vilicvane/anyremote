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
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
}
impl Shared {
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
    uia: &'a UiaClient,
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
        uia,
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
    let (ctx, _) = probe_unicode_context(target, uia, epoch);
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
            enrich_context(target, pid, uia, &mut snap_reply.context);
            let observed = geometry(target, before, &mut snap_reply.context);
            let after_ctx = snap_reply.context.clone();
            shared.emit(Event::Completed {
                request,
                reply: snap_reply,
                geometry: observed,
            });
            return Some(after_ctx);
        }
    }
    let (after_ctx, after_geo) = probe_unicode_context(target, uia, epoch);
    shared.emit(Event::Completed {
        request,
        reply: Reply::accepted(after_ctx.clone()),
        geometry: after_geo,
    });
    Some(after_ctx)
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

fn geometry(
    target: &TrackedWindow,
    before: Option<WindowSnapshot>,
    context: &mut Context,
) -> Option<WindowSnapshot> {
    let after = target.snapshot().ok();
    let stable = before
        .zip(after)
        .filter(|(a, b)| {
            a.id == b.id
                && a.position_revision == b.position_revision
                && a.layout_revision == b.layout_revision
                && a.input_revision == b.input_revision
                && a.window == b.window
                && a.client == b.client
                && a.dpi == b.dpi
        })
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

static ACTIVE_PROFILE_LEASES: AtomicUsize = AtomicUsize::new(0);
static PROFILE_LOCK: Mutex<()> = Mutex::new(());

/// Session-scoped lease that keeps the hidden TSF TIP profile transiently
/// enabled for a single registered language across individual window text
/// sessions, avoiding per-window `EnableLanguageProfile` registry/broadcast
/// churn while keeping the workstation's local input switcher clean whenever
/// no remote session is active.
pub struct TransientProfileLease {
    guard: Option<TransientProfileGuard>,
}

impl TransientProfileLease {
    /// Enable registered user languages of our hidden TIP for window-mode
    /// remote text sessions. Dropping the last lease disables all enabled
    /// languages of our hidden TIP and switches away if it was active.
    pub fn acquire_for_thread(tid: u32) -> Self {
        let _lock = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let guard = if ACTIVE_PROFILE_LEASES.load(Ordering::Acquire) == 0 {
            TransientProfileGuard::acquire_inner(tid)
        } else {
            TransientProfileGuard {
                disable_langs: Vec::new(),
            }
        };
        ACTIVE_PROFILE_LEASES.fetch_add(1, Ordering::AcqRel);
        Self { guard: Some(guard) }
    }

    /// Cleanly disable every enabled language profile of our hidden TIP for
    /// the current user when no active lease is held (for example on host
    /// startup after a prior ungraceful exit, or on entering Full Desktop mode
    /// where the remote desktop uses its own native IMEs).
    pub fn disable_all_for_current_user() {
        let _lock = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if ACTIVE_PROFILE_LEASES.load(Ordering::Acquire) == 0 {
            let _ = TransientProfileGuard::run_sta(|| {
                TransientProfileGuard::try_disable_all(Vec::new())
            });
        }
    }
}

impl Drop for TransientProfileLease {
    fn drop(&mut self) {
        let _lock = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let remaining = ACTIVE_PROFILE_LEASES.fetch_sub(1, Ordering::AcqRel) - 1;
        drop(self.guard.take());
        if remaining == 0 {
            // Release any idle cached legacy Global Atoms held for pre-upgrade
            // TIP DLL compatibility when the last remote session ends.
            crate::bridge::release_cached_atoms();
            // Ensure no stale enabled language profile (e.g. from an earlier
            // ungraceful restart) lingers in the user's Win+Space switcher.
            let _ = TransientProfileGuard::run_sta(|| {
                TransientProfileGuard::try_disable_all(Vec::new())
            });
        }
    }
}

/// Transiently enables our hidden TSF TIP profile for the user's already-loaded
/// keyboard languages during an active remote text session, and disables only
/// the exact languages it enabled on drop so the workstation's local `Win+Space`
/// input switcher stays uncluttered while idle or after control returns.
///
/// Never adds languages the user does not already have installed. If a
/// process-level `TransientProfileLease` is already active, this guard is a no-op.
struct TransientProfileGuard {
    disable_langs: Vec<u16>,
}

impl TransientProfileGuard {
    fn acquire_for_thread(tid: u32) -> Self {
        if ACTIVE_PROFILE_LEASES.load(Ordering::Acquire) > 0 {
            return Self {
                disable_langs: Vec::new(),
            };
        }
        let _lock = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if ACTIVE_PROFILE_LEASES.load(Ordering::Acquire) > 0 {
            return Self {
                disable_langs: Vec::new(),
            };
        }
        Self::acquire_inner(tid)
    }

    fn acquire_inner(tid: u32) -> Self {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetKeyboardLayout, GetKeyboardLayoutList, HKL,
        };
        // SAFETY: read-only keyboard layout queries for the target thread and user session.
        let (thread_lang, user_langs) = unsafe {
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
        };
        let disable_langs =
            Self::run_sta(move || Self::try_enable_user_languages(thread_lang, user_langs))
                .unwrap_or_default();
        Self { disable_langs }
    }

    fn run_sta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        std::thread::Builder::new()
            .name("anyremote-tsf-profile".into())
            .spawn(move || {
                use windows::Win32::System::Com::{
                    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
                };
                // SAFETY: fresh short-lived STA thread balanced with CoUninitialize.
                let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                let out = f();
                if init.is_ok() {
                    // SAFETY: balances the successful CoInitializeEx above.
                    unsafe {
                        CoUninitialize();
                    }
                }
                out
            })
            .ok()?
            .join()
            .ok()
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
        let langs = std::mem::take(&mut self.disable_langs);
        if !langs.is_empty() {
            let _ = Self::run_sta(move || Self::try_disable_all(langs));
        }
    }
}

enum Backend {
    Tip {
        bridge: Option<Bridge>,
        options: Options,
        profile_guard: TransientProfileGuard,
        last_tsf_supported: bool,
        last_tsf_can_insert: bool,
        last_epoch: u64,
    },
    Unicode {
        epoch: u64,
        last_ctx: Context,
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
    let uia = UiaClient::new();
    let before = target.snapshot().ok();
    let target_pid = before.as_ref().map_or(0, |snap| snap.pid);
    let mut focus_hooks = FocusHooks::install(target.hwnd(), target_pid);

    let mut backend = match options {
        Some(options) => {
            let initial_dispatch_tid = before.as_ref().map_or(0, |snap| {
                crate::bridge::resolve_dispatch_target(target.hwnd(), snap.pid, snap.thread_id).2
            });
            let profile_guard = TransientProfileGuard::acquire_for_thread(initial_dispatch_tid);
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
                            let deadline = Instant::now() + options.deadline;
                            let detach = bridge.detach();
                            drop(bridge);
                            let wait = if detach.is_err() {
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
                                drop(profile_guard);
                                return cleanup_result(&shared, detach, false);
                            }
                            if shared.revoked.load(Ordering::Acquire)
                                || !wait_revocable(&shared, 100)
                            {
                                drop(profile_guard);
                                return Cleanup::Complete;
                            }
                            shared.released.reset();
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
                    if !shared.revoked.load(Ordering::Acquire) {
                        enrich_context(&target, target_pid, &uia, &mut reply.context);
                        let observed = geometry(&target, ready_before, &mut reply.context);
                        shared.emit(Event::Ready {
                            context: reply.context,
                            geometry: observed,
                        });
                    }
                    Backend::Tip {
                        bridge: Some(bridge),
                        options,
                        profile_guard,
                        last_tsf_supported,
                        last_tsf_can_insert,
                        last_epoch,
                    }
                }
                Ok((bridge, reply)) => {
                    if can_fallback_from_reply(&reply) {
                        let reason = reply.detail;
                        drop(bridge);
                        drop(profile_guard);
                        let (mut last_ctx, initial_geo) = probe_unicode_context(&target, &uia, 1);
                        if !reason.is_empty() && last_ctx.can_insert {
                            last_ctx.detail =
                                format!("{} (TIP fallback: {reason})", last_ctx.detail);
                        }
                        if !shared.revoked.load(Ordering::Acquire) {
                            shared.emit(Event::Ready {
                                context: last_ctx.clone(),
                                geometry: initial_geo,
                            });
                        }
                        Backend::Unicode { epoch: 1, last_ctx }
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
                        let (mut last_ctx, initial_geo) = probe_unicode_context(&target, &uia, 1);
                        if last_ctx.can_insert {
                            last_ctx.detail =
                                format!("{} (TIP attach skipped: {error:#})", last_ctx.detail);
                        }
                        if !shared.revoked.load(Ordering::Acquire) {
                            shared.emit(Event::Ready {
                                context: last_ctx.clone(),
                                geometry: initial_geo,
                            });
                        }
                        Backend::Unicode { epoch: 1, last_ctx }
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
            let (last_ctx, initial_geo) = probe_unicode_context(&target, &uia, 1);
            if !shared.revoked.load(Ordering::Acquire) {
                shared.emit(Event::Ready {
                    context: last_ctx.clone(),
                    geometry: initial_geo,
                });
            }
            Backend::Unicode { epoch: 1, last_ctx }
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
                        let (ctx, geo) = probe_unicode_context(&target, &uia, *epoch);
                        *last_ctx = ctx.clone();
                        shared.emit(Event::Completed {
                            request,
                            reply: Reply::accepted(ctx),
                            geometry: geo,
                        });
                    }
                    Operation::Insert { ref text, .. } => {
                        if let Some(next_ctx) = execute_unicode_insert(
                            UnicodeInsertTarget {
                                shared: &shared,
                                target: &target,
                                uia: &uia,
                                bridge: None,
                            },
                            request,
                            text,
                            *epoch,
                            last_ctx,
                        ) {
                            *last_ctx = next_ctx;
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
                                last_ctx.clone(),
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
                    ..
                } => {
                    let before = target.snapshot().ok();
                    let current_pid = before.as_ref().map_or(target_pid, |snap| snap.pid);
                    if let Operation::Insert { ref text, .. } = operation
                        && !*last_tsf_supported
                        && !*last_tsf_can_insert
                    {
                        let _ = execute_unicode_insert(
                            UnicodeInsertTarget {
                                shared: &shared,
                                target: &target,
                                uia: &uia,
                                bridge: bridge.as_ref(),
                            },
                            request,
                            text,
                            *last_epoch,
                            &Context::default(),
                        );
                    } else if let Some(active_bridge) = bridge.as_ref() {
                        match active_bridge.invoke(operation) {
                            Ok(mut reply) => {
                                *last_tsf_supported = reply.context.supported;
                                *last_tsf_can_insert = reply.context.can_insert;
                                if reply.context.epoch != 0 {
                                    *last_epoch = reply.context.epoch;
                                }
                                enrich_context(&target, current_pid, &uia, &mut reply.context);
                                let observed = geometry(&target, before, &mut reply.context);
                                let unknown = reply.failure.as_ref().is_some_and(|failure| {
                                    matches!(
                                        failure.kind,
                                        FailureKind::OutcomeUnknown | FailureKind::CleanupPending
                                    )
                                });
                                shared.emit(Event::Completed {
                                    request,
                                    reply,
                                    geometry: observed,
                                });
                                if unknown {
                                    shared.revoke();
                                    break;
                                }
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
                    let (mut ctx, geo) = probe_unicode_context(&target, &uia, *epoch);
                    let identity_changed = ctx.hwnd != last_ctx.hwnd
                        || ctx.can_insert != last_ctx.can_insert
                        || ctx.sensitive != last_ctx.sensitive
                        || ctx.read_only != last_ctx.read_only;
                    if identity_changed {
                        *epoch = epoch.saturating_add(1);
                        ctx.epoch = *epoch;
                    }
                    if identity_changed
                        || ctx.caret != last_ctx.caret
                        || ctx.clipped != last_ctx.clipped
                    {
                        *last_ctx = ctx.clone();
                        shared.emit(Event::Context {
                            context: ctx,
                            geometry: geo,
                        });
                    }
                }
                Backend::Tip {
                    bridge,
                    options,
                    last_tsf_supported,
                    last_tsf_can_insert,
                    last_epoch,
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
                        let old_bridge = bridge.take().expect("checked active bridge");
                        let deadline = Instant::now() + options.deadline;
                        let detach = old_bridge.detach();
                        // Drop old_bridge BEFORE reattaching so its Drop unhooks
                        // and removes the previous target marker cleanly first.
                        drop(old_bridge);
                        let wait = if detach.is_err() {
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
                            early_cleanup = Some(cleanup_result(&shared, detach, false));
                        } else if shared.revoked.load(Ordering::Acquire) {
                            early_cleanup = Some(Cleanup::Complete);
                        } else {
                            shared.released.reset();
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
                                    *bridge = Some(next_bridge);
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
                        let before = target.snapshot().ok();
                        let current_pid = before.as_ref().map_or(target_pid, |snap| snap.pid);
                        match active_bridge.invoke(Operation::Snapshot) {
                            Ok(mut reply) => {
                                *last_tsf_supported = reply.context.supported;
                                *last_tsf_can_insert = reply.context.can_insert;
                                if reply.context.epoch != 0 {
                                    *last_epoch = reply.context.epoch;
                                }
                                enrich_context(&target, current_pid, &uia, &mut reply.context);
                                let observed = geometry(&target, before, &mut reply.context);
                                if !emit_observation(&shared, reply, observed) {
                                    break;
                                }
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
                drop(backend);
                return cleanup;
            }
            if let Some(next_epoch) = transition_to_unicode {
                drop(backend);
                let (last_ctx, geo) = probe_unicode_context(&target, &uia, next_epoch);
                shared.emit(Event::Context {
                    context: last_ctx.clone(),
                    geometry: geo,
                });
                backend = Backend::Unicode {
                    epoch: next_epoch,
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
            ..
        } => {
            let deadline = Instant::now() + options.deadline;
            let result = bridge.detach();
            drop(bridge);
            let wait = if result.as_ref().is_err() {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32
            } else {
                0
            };
            let released = shared.observe_release(wait);
            drop(profile_guard);
            cleanup_result(&shared, result, released)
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
) -> Cleanup {
    if result
        .as_ref()
        .is_ok_and(|reply| reply.accepted && reply.context.composition.is_none())
        || release_confirmed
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
            cleanup_result(&session.shared, Err(denied.into()), false),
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
                false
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
            cleanup_result(&session.shared, Err(anyhow::anyhow!("target exited")), true),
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
}
