use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_capture::{Capture, Options, Target};
use anyremote_windows_graphics::{Device, DevicePolicy};
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
        },
        Graphics::Gdi::*,
        System::{
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            RemoteDesktop::ProcessIdToSessionId,
            Threading::GetCurrentThreadId,
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::w,
};

const CLOSE_SOURCE: u32 = WM_APP + 1;
const CAPTURE_WAKE: u32 = WM_APP + 2;

#[path = "native.rs"]
mod native;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseOrder {
    Library,
    SessionFirst,
    PoolFirst,
    ItemFirst,
}

impl CloseOrder {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "library" => Ok(Self::Library),
            "session-first" => Ok(Self::SessionFirst),
            "pool-first" => Ok(Self::PoolFirst),
            "item-first" => Ok(Self::ItemFirst),
            _ => bail!("unknown close order: {value}"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::SessionFirst => "session-first",
            Self::PoolFirst => "pool-first",
            Self::ItemFirst => "item-first",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    LiveStop,
    SourceCloseDrop,
    ClosedEventDrop,
    ConcurrentClose,
}

impl Mode {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "live-stop" => Ok(Self::LiveStop),
            "source-close-drop" => Ok(Self::SourceCloseDrop),
            "closed-event-drop" => Ok(Self::ClosedEventDrop),
            "concurrent-close" => Ok(Self::ConcurrentClose),
            _ => bail!("unknown close mode: {value}"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::LiveStop => "live-stop",
            Self::SourceCloseDrop => "source-close-drop",
            Self::ClosedEventDrop => "closed-event-drop",
            Self::ConcurrentClose => "concurrent-close",
        }
    }
}

struct Arguments {
    mode: Mode,
    iterations: u32,
    software: bool,
    timeout: Duration,
    close_order: CloseOrder,
}

impl Arguments {
    fn parse() -> Result<Self> {
        let mut values = std::env::args().skip(1);
        let mut mode = None;
        let mut iterations = 1;
        let mut software = false;
        let mut timeout_ms = 10_000;
        let mut close_order = CloseOrder::Library;
        while let Some(value) = values.next() {
            match value.as_str() {
                "--mode" => {
                    mode = Some(Mode::parse(
                        &values.next().context("--mode needs a value")?,
                    )?)
                }
                "--iterations" => {
                    iterations = values
                        .next()
                        .context("--iterations needs a value")?
                        .parse()?
                }
                "--software" => software = true,
                "--close-order" => {
                    close_order =
                        CloseOrder::parse(&values.next().context("--close-order needs a value")?)?
                }
                "--timeout-ms" => {
                    timeout_ms = values
                        .next()
                        .context("--timeout-ms needs a value")?
                        .parse()?
                }
                _ => bail!(
                    "usage: close_race --mode MODE [--iterations N] [--software] [--timeout-ms N] [--close-order library|session-first|pool-first|item-first]"
                ),
            }
        }
        ensure!(
            (1..=100_000).contains(&iterations),
            "iterations must be 1..=100000"
        );
        ensure!(
            (1..=60_000).contains(&timeout_ms),
            "timeout-ms must be 1..=60000"
        );
        Ok(Self {
            mode: mode.context("--mode is required")?,
            iterations,
            software,
            timeout: Duration::from_millis(timeout_ms),
            close_order,
        })
    }
}

#[derive(Clone, Copy)]
struct Trace {
    mode: Mode,
    iteration: u32,
    window: usize,
    frequency: i64,
    close_order: CloseOrder,
}

impl Trace {
    fn stage(self, stage: &str, detail: Value) -> Result<()> {
        let mut qpc = 0;
        // SAFETY: QPC writes to live local storage; the thread ID needs no ownership.
        let thread_id = unsafe {
            QueryPerformanceCounter(&mut qpc)?;
            GetCurrentThreadId()
        };
        let event = json!({
            "stage": stage, "mode": self.mode.name(), "iteration": self.iteration,
            "window": self.window, "pid": std::process::id(), "tid": thread_id,
            "qpc": qpc, "qpc_frequency": self.frequency, "detail": detail,
            "close_order": self.close_order.name(),
        });
        let mut output = std::io::stdout().lock();
        serde_json::to_writer(&mut output, &event)?;
        output.write_all(b"\n")?;
        output.flush()?;
        Ok(())
    }
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: the probe owns this thread's MTA initialization and balanced teardown.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: all capture objects have been destroyed on this same initialized thread.
        unsafe { RoUninitialize() };
    }
}

struct Dpi(DPI_AWARENESS_CONTEXT);
impl Dpi {
    fn new() -> Result<Self> {
        // SAFETY: changes only this probe-owned thread and is restored on that thread.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(!previous.0.is_null(), "SetThreadDpiAwarenessContext failed");
        Ok(Self(previous))
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        // SAFETY: restores the context saved on this thread before any owned window existed.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_PAINT {
        // SAFETY: only our class uses this proc; paint and brush lifetimes are paired.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let brush = CreateSolidBrush(COLORREF(0x003366cc));
            FillRect(dc, &paint.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    if message == WM_DESTROY {
        // SAFETY: quit applies only to the source's own UI thread.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // SAFETY: forward Windows-owned parameters unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct OwnedWindow {
    hwnd: HWND,
}
impl OwnedWindow {
    fn new() -> Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("AnyRemoteCaptureCloseRace"),
            ..Default::default()
        };
        // SAFETY: the class and window stay on this dedicated UI thread. The static
        // proc remains valid through DestroyWindow and UnregisterClassW.
        unsafe {
            ensure!(
                RegisterClassW(&class) != 0,
                "register source class: {}",
                windows::core::Error::from_thread()
            );
            let mut owned = Self {
                hwnd: HWND::default(),
            };
            owned.hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                class.lpszClassName,
                w!("AnyRemote capture close-race probe"),
                WS_OVERLAPPEDWINDOW,
                40,
                40,
                420,
                260,
                None,
                None,
                Some(HINSTANCE::default()),
                None,
            )?;
            SetWindowPos(
                owned.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            let _ = UpdateWindow(owned.hwnd);
            Ok(owned)
        }
    }

    fn destroy(&mut self, trace: Trace) -> Result<()> {
        if self.hwnd.0.is_null() {
            return Ok(());
        }
        trace.stage("source_destroy_begin", json!({}))?;
        // SAFETY: this is our window and its creating UI thread; no external HWND is accepted.
        unsafe { DestroyWindow(self.hwnd)? };
        self.hwnd = HWND::default();
        trace.stage("source_destroy_end", json!({}))
    }
}
impl Drop for OwnedWindow {
    fn drop(&mut self) {
        // SAFETY: cleanup stays on the window's owner thread and touches only its class/HWND.
        unsafe {
            if !self.hwnd.0.is_null() && IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
            let _ = UnregisterClassW(w!("AnyRemoteCaptureCloseRace"), Some(HINSTANCE::default()));
        }
    }
}

struct UiChannels {
    ready: SyncSender<(usize, u32)>,
    closed: SyncSender<()>,
    barrier_ready: SyncSender<()>,
    barrier_go: Receiver<()>,
}

fn source_thread(trace: Trace, channels: UiChannels, timeout: Duration) -> Result<()> {
    let _dpi = Dpi::new()?;
    let mut window = OwnedWindow::new()?;
    let trace = Trace {
        window: window.hwnd.0 as usize,
        ..trace
    };
    // SAFETY: the owned source thread has a queue after CreateWindowExW.
    let thread_id = unsafe { GetCurrentThreadId() };
    trace.stage("source_created", json!({}))?;
    channels.ready.send((trace.window, thread_id))?;
    let mut message = MSG::default();
    loop {
        // SAFETY: only this thread's own messages are received and dispatched.
        let status = unsafe { GetMessageW(&mut message, None, 0, 0).0 };
        ensure!(
            status != -1,
            "GetMessageW: {}",
            windows::core::Error::from_thread()
        );
        if status == 0 {
            // The fixture also cleans up if its own title-bar close was used in the VM.
            window.hwnd = HWND::default();
            break;
        }
        if message.message == CLOSE_SOURCE && message.hwnd.0.is_null() {
            if message.wParam.0 == 1 {
                trace.stage("source_barrier_ready", json!({}))?;
                channels.barrier_ready.send(())?;
                channels
                    .barrier_go
                    .recv_timeout(timeout)
                    .context("source barrier deadline")?;
            }
            window.destroy(trace)?;
            break;
        }
        // SAFETY: message belongs to this source thread and borrows no probe pointers.
        unsafe { DispatchMessageW(&message) };
    }
    // This acknowledgment is strictly after DestroyWindow returns. It is not an
    // acknowledgment of WGC's Closed callback or CaptureService's own cleanup.
    channels.closed.send(())?;
    drop(window);
    trace.stage("source_thread_exit", json!({}))
}

struct Source {
    trace: Trace,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    closed: Receiver<()>,
    barrier_ready: Receiver<()>,
    barrier_go: SyncSender<()>,
    finished: Receiver<Result<(), String>>,
    close_requested: bool,
    timeout: Duration,
}

impl Source {
    fn new(trace: Trace, timeout: Duration) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (closed_tx, closed_rx) = mpsc::sync_channel(1);
        let (barrier_tx, barrier_rx) = mpsc::sync_channel(1);
        let (go_tx, go_rx) = mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("capture-probe-source".into())
            .spawn(move || {
                let result = source_thread(
                    trace,
                    UiChannels {
                        ready: ready_tx,
                        closed: closed_tx,
                        barrier_ready: barrier_tx,
                        barrier_go: go_rx,
                    },
                    timeout,
                )
                .map_err(|error| format!("{error:#}"));
                let _ = finished_tx.send(result);
            })?;
        let (window, thread_id) = match ready_rx.recv_timeout(timeout) {
            Ok(ready) => ready,
            Err(error) => {
                // An error before the ready notification has already dropped the
                // window on its owner thread; never block on an unresponsive OS call.
                let reason = finished_rx.recv_timeout(timeout);
                bail!("source setup failed: {error}; source result: {reason:?}");
            }
        };
        Ok(Self {
            trace: Trace { window, ..trace },
            thread_id,
            thread: Some(thread),
            closed: closed_rx,
            barrier_ready: barrier_rx,
            barrier_go: go_tx,
            finished: finished_rx,
            close_requested: false,
            timeout,
        })
    }

    fn request_close(&mut self, concurrent: bool) -> Result<()> {
        // SAFETY: this command is pointer-free and sent only to our live source thread.
        unsafe {
            PostThreadMessageW(
                self.thread_id,
                CLOSE_SOURCE,
                WPARAM(usize::from(concurrent)),
                LPARAM(0),
            )?
        };
        self.close_requested = true;
        Ok(())
    }

    fn wait_closed_without_pumping(&self) -> Result<()> {
        self.closed
            .recv_timeout(self.timeout)
            .context("source destruction deadline")?;
        self.trace.stage(
            "source_destroy_ack",
            json!({"capture_messages_pumped": false}),
        )
    }

    fn release_concurrent(&mut self) -> Result<()> {
        self.request_close(true)?;
        self.barrier_ready
            .recv_timeout(self.timeout)
            .context("source ready deadline")?;
        self.trace.stage("concurrent_barrier_release", json!({}))?;
        self.barrier_go.send(()).context("release source barrier")
    }

    fn shutdown(&mut self) -> Result<()> {
        if self.thread.is_none() {
            return Ok(());
        }
        // Unblock the UI barrier on an error path; the capacity-one command is
        // idempotent and try_send never waits if the release was already queued.
        let _ = self.barrier_go.try_send(());
        if !self.close_requested {
            self.request_close(false)?;
        }
        let outcome = self
            .finished
            .recv_timeout(self.timeout)
            .context("source shutdown deadline")?;
        let thread = self.thread.take().expect("live source thread");
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("source thread panicked"))?;
        outcome.map_err(anyhow::Error::msg)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            let _ = self.trace.stage(
                "source_cleanup_failed",
                json!({"error": format!("{error:#}")}),
            );
        }
    }
}

fn wait_messages(deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "capture notification deadline");
    // SAFETY: wait and dispatch only on the capture-owning MTA thread. No kernel
    // handles or external window pointers are borrowed across the wait.
    unsafe {
        let result = MsgWaitForMultipleObjectsEx(
            None,
            remaining.as_millis().max(1) as u32,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        ensure!(result != WAIT_TIMEOUT, "capture notification deadline");
        ensure!(
            result != WAIT_FAILED,
            "message wait: {}",
            windows::core::Error::from_thread()
        );
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            ensure!(
                message.message != WM_QUIT,
                "capture thread received WM_QUIT"
            );
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

enum ProbeCapture {
    Library(Box<Capture>),
    Experimental(Box<native::NativeCapture>),
}

impl ProbeCapture {
    fn is_closed(&self) -> bool {
        match self {
            Self::Library(capture) => capture.is_closed(),
            Self::Experimental(capture) => capture.is_closed(),
        }
    }

    fn try_frame(&mut self) -> Result<Option<([u32; 2], i64)>> {
        match self {
            Self::Library(capture) => Ok(capture
                .try_frame()?
                .map(|frame| (frame.size(), frame.timestamp_100ns()))),
            Self::Experimental(capture) => capture.try_frame(),
        }
    }

    fn close(self) -> Result<()> {
        match self {
            Self::Library(capture) => {
                drop(capture);
                Ok(())
            }
            Self::Experimental(mut capture) => capture.close(),
        }
    }
}

fn prepare_drop(capture: &mut ProbeCapture, source: &mut Source, args: &Arguments) -> Result<()> {
    let deadline = Instant::now() + args.timeout;
    loop {
        if let Some((size, timestamp)) = capture.try_frame()? {
            source.trace.stage(
                "first_frame",
                json!({"size":size, "timestamp_100ns":timestamp}),
            )?;
            break;
        }
        wait_messages(deadline)?;
    }
    match args.mode {
        Mode::LiveStop => {}
        Mode::SourceCloseDrop => {
            source.request_close(false)?;
            // Deliberately no message pump between native destruction and Drop.
            source.wait_closed_without_pumping()?;
        }
        Mode::ClosedEventDrop => {
            source.request_close(false)?;
            let deadline = Instant::now() + args.timeout;
            while !capture.is_closed() {
                wait_messages(deadline)?;
            }
            source.trace.stage("capture_closed_observed", json!({}))?;
            source.wait_closed_without_pumping()?;
        }
        Mode::ConcurrentClose => source.release_concurrent()?,
    }
    Ok(())
}

fn iteration(args: &Arguments, trace: Trace, capture_thread_id: u32) -> Result<()> {
    let mut source = Source::new(trace, args.timeout)?;
    let trace = source.trace;
    trace.stage("capture_start_begin", json!({"software":args.software}))?;
    let policy = if args.software {
        DevicePolicy::Warp
    } else {
        DevicePolicy::Hardware
    };
    let device = Device::new(policy)?;
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        // SAFETY: this owner queue exists before capture starts and outlives
        // capture teardown; the callback only sends a pointer-free wakeup.
        unsafe {
            let _ = PostThreadMessageW(capture_thread_id, CAPTURE_WAKE, WPARAM(0), LPARAM(0));
        }
    });
    let mut capture = if args.close_order == CloseOrder::Library {
        ProbeCapture::Library(Box::new(Capture::start_with_device(
            device,
            Target::Window(HWND(trace.window as *mut _)),
            Options {
                allow_software: args.software,
                ..Default::default()
            },
            move || wake(),
        )?))
    } else {
        ProbeCapture::Experimental(Box::new(native::NativeCapture::start(device, trace, wake)?))
    };
    trace.stage("capture_start_end", json!({"software":args.software}))?;
    let outcome = prepare_drop(&mut capture, &mut source, args);
    let pre = trace.stage("capture_drop_begin", json!({
        "is_closed":capture.is_closed(), "preparation_error":outcome.as_ref().err().map(|error|format!("{error:#}")),
    }));
    // Intentionally synchronous: an external watchdog can capture both this
    // process and CaptureService while this call is blocked in native teardown.
    let closed = capture.close();
    let post = trace.stage(
        "capture_drop_end",
        json!({"error":closed.as_ref().err().map(|error|format!("{error:#}"))}),
    );
    let cleanup = source.shutdown();
    pre?;
    post?;
    closed?;
    outcome?;
    cleanup?;
    trace.stage("iteration_complete", json!({}))
}

pub fn run() -> Result<()> {
    let args = Arguments::parse()?;
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "this probe only runs on ANYREMOTE-LAB"
    );
    let mut session_id = 0;
    let mut frequency = 0;
    // SAFETY: IDs belong to this process and output buffers are live locals.
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session_id)?;
        QueryPerformanceFrequency(&mut frequency)?;
    }
    ensure!(
        session_id != 0,
        "run in the VM's interactive session, not session zero"
    );
    let _apartment = Apartment::new()?;
    let _dpi = Dpi::new()?;
    // SAFETY: create the owner queue before any capture callback can post to it.
    let thread_id = unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let trace = Trace {
        mode: args.mode,
        iteration: 0,
        window: 0,
        frequency,
        close_order: args.close_order,
    };
    trace.stage("probe_start", json!({"iterations":args.iterations,"session_id":session_id,"software":args.software,"timeout_ms":args.timeout.as_millis()}))?;
    for count in 1..=args.iterations {
        let trace = Trace {
            iteration: count,
            ..trace
        };
        if let Err(error) = iteration(&args, trace, thread_id) {
            trace.stage("probe_failed", json!({"error":format!("{error:#}")}))?;
            return Err(error);
        }
    }
    trace.stage("probe_complete", json!({"iterations":args.iterations}))
}
