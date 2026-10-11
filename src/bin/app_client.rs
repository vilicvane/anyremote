#![windows_subsystem = "windows"]
#![recursion_limit = "512"]

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    fs,
    io::Write,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::mpsc;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, ClientToScreen, CreateFontIndirectW, CreateSolidBrush, DeleteObject,
            EndPaint, FillRect, GetDC, GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST,
            MONITORINFO, MonitorFromWindow, PAINTSTRUCT, ReleaseDC, ScreenToClient, SelectObject,
            SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
        },
        System::{
            DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW,
            Threading::GetCurrentThreadId,
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                SetProcessDpiAwarenessContext,
            },
            Input::{
                Ime::*,
                KeyboardAndMouse::{
                    GetAsyncKeyState, GetCapture, GetFocus, ReleaseCapture, SetCapture, SetFocus,
                    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
                },
            },
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, PCWSTR, w},
};

#[path = "../audio_capture.rs"]
mod audio_capture;
#[path = "../audio_codec.rs"]
mod audio_codec;
#[path = "../audio_stream.rs"]
mod audio_stream;
#[path = "../audio_wire.rs"]
mod audio_wire;
#[path = "../client_compositor.rs"]
mod client_compositor;
#[path = "../client_frame.rs"]
mod client_frame;
#[path = "../client_keyboard.rs"]
mod client_keyboard;
#[path = "../ime_composition.rs"]
mod ime_composition;
#[path = "../ime_document.rs"]
mod ime_document;
#[path = "../ime_scope.rs"]
mod ime_scope;
#[path = "../lab_ime.rs"]
mod lab_ime;
#[path = "../lab_ime_recorder.rs"]
mod lab_ime_recorder;
#[path = "../microphone.rs"]
mod microphone;
#[path = "../paint_buffer.rs"]
mod paint_buffer;
#[path = "../passkey.rs"]
mod passkey;
#[path = "../passkey_pipe.rs"]
mod passkey_pipe;
#[path = "../passkey_stream.rs"]
mod passkey_stream;
#[path = "../rdpewa.rs"]
mod rdpewa;
#[path = "../remote_wire.rs"]
mod remote_wire;
#[path = "../system_passkey.rs"]
mod system_passkey;
use anyremote_probe::{
    demo_transport::Stream as DemoStream, hyperv_socket::HyperVStream, quic_transport,
};
use remote_wire::{
    CaretRect, CursorInfo, CursorShape, InputEvent, Request, Response, ResponseKind,
    SourceGeometry, TextStyle, ViewportSpec, WindowInfo, WindowMode,
};

const STRIP_HEIGHT: i32 = 78;
const STALE_AFTER: Duration = Duration::from_secs(2);
const MAX_QUEUED_INPUTS: usize = 256;
const NORMAL_QUEUE_LIMIT: usize = MAX_QUEUED_INPUTS - 2;
const WM_MOUSELEAVE_MESSAGE: u32 = 0x02a3;
#[path = "../client_ime.rs"]
mod client_ime;
const WM_APP_UPDATE: u32 = WM_APP + 1;
const WM_APP_DISPLAY_FEEDBACK: u32 = WM_APP + 2;
const DIAGNOSTIC_COPYDATA: usize = 0x41524337;

#[path = "../shell_preview.rs"]
mod shell_preview;

#[derive(Clone, Parser)]
struct Arguments {
    /// Attach the Shell preview to this existing client window (lab run record).
    #[arg(long, conflicts_with_all = ["self_test", "exercise_file", "ime_style_preview", "lab_ime_record"])]
    shell_preview_record: Option<PathBuf>,
    /// Maximum remote capture frames per second, per window; 0 is unlimited.
    #[arg(long, default_value_t = anyremote_probe::frame_pacing::DEFAULT_MAX_FPS, value_parser = clap::value_parser!(u16).range(0..=240))]
    max_fps: u16,
    #[arg(long,value_enum,default_value_t=anyremote_probe::video_wire::Mode::H264)]
    video_codec: anyremote_probe::video_wire::Mode,
    #[arg(long,default_value_t=12_000_000,value_parser=clap::value_parser!(u32).range(100_000..=100_000_000))]
    video_bitrate: u32,
    #[arg(long)]
    software_video: bool,
    /// Disable D3D11 decoding for comparisons or a driver compatibility issue.
    #[arg(long)]
    software_decode: bool,
    /// Explicit local capture endpoint; otherwise uses the communications microphone.
    #[arg(long)]
    microphone_device: Option<String>,
    /// Deterministic diagnostic source; never captures ambient microphone audio.
    #[arg(long, hide = true, conflicts_with = "microphone_device")]
    microphone_test_process: Option<u32>,
    /// Unattended diagnostics must never open an authenticator prompt.
    #[arg(long, hide = true)]
    passkey_capabilities_only: bool,
    /// Another connection owns the session-wide Windows authentication channel.
    #[arg(long)]
    no_passkey: bool,
    /// Enable explicit clipboard and file exchange (never automatic clipboard reads).
    #[arg(long)]
    exchange: bool,
    /// Override the frame window. Default: 2 locally, RTT-adaptive (2..16) on QUIC.
    #[arg(long,value_parser=clap::value_parser!(u8).range(1..=16))]
    video_in_flight: Option<u8>,
    /// 0 uses bitrate; 16..51 uses quality VBR. Default: QUIC 0, Hyper-V 18.
    #[arg(long)]
    video_qp: Option<u8>,
    #[arg(long, required_unless_present_any = ["ime_style_preview", "connect"], conflicts_with = "connect")]
    vm: Option<String>,
    #[arg(long, required_unless_present_any = ["ime_style_preview", "connect"], conflicts_with = "connect")]
    service: Option<String>,
    /// Network endpoint, e.g. 192.168.1.10:47990.
    #[arg(long, requires = "server_cert")]
    connect: Option<std::net::SocketAddr>,
    #[arg(long, value_enum, default_value = "cubic")]
    quic_congestion: quic_transport::Congestion,
    /// Paired server certificate (DER). Normal TLS name/signature checks apply.
    #[arg(long, requires = "connect")]
    server_cert: Option<PathBuf>,
    #[arg(long, required_unless_present = "ime_style_preview")]
    token_file: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 3600)]
    seconds: u64,
    #[arg(long, default_value = "AnyRemote — App Demo")]
    window_title: String,
    /// Hide the local caption, retaining the native border, shadow and resize edges.
    #[arg(long)]
    frameless: bool,
    /// VM-only input test: sender and receiver share a desktop. Ignore the
    /// resulting local focus/capture transfers, which do not occur across PCs.
    #[arg(long, hide = true)]
    lab_loopback_input: bool,
    /// VM-only: record real local IME output against a deterministic document.
    /// This mode does not open a network connection and is not a remote APP test.
    #[arg(long, hide = true)]
    lab_ime_record: bool,
    /// APP content scale; 100 requests 96 DPI and starts at 800x500 physical pixels.
    /// Omit to follow the local monitor. Window chrome keeps the monitor's DPI.
    #[arg(long, value_parser = clap::value_parser!(u32).range(50..=800))]
    content_scale_percent: Option<u32>,
    /// Send a click, F24 and Unicode 'a', then verify captured fixture pixel counters.
    #[arg(long)]
    self_test: bool,
    /// Send a bounded JSON list of input events and save acknowledgments and pixels.
    #[arg(long, conflicts_with = "self_test")]
    exercise_file: Option<PathBuf>,
    /// Pause after each explicit exercise event, for observing native pressed states.
    #[arg(long, default_value_t = 0, requires = "exercise_file", value_parser = clap::value_parser!(u64).range(0..=2000))]
    exercise_pause_ms: u64,
    /// Render synthetic preedit samples locally; this does not exercise a real IME.
    #[arg(long, conflicts_with_all = ["self_test", "exercise_file"])]
    ime_style_preview: bool,
    /// Explicit local benchmark endpoint; commits still require exact remote PID/HWND.
    #[arg(long)]
    enable_diagnostic_commit: bool,
    /// Latency fixture: record nine center pixels instead of writing entire images.
    #[arg(long, requires = "enable_diagnostic_commit")]
    diagnostic_pixel_samples: bool,
}

fn parse_guid(value: &str) -> Result<GUID> {
    let digits: String = value
        .chars()
        .filter(|c| !matches!(c, '-' | '{' | '}'))
        .collect();
    ensure!(digits.len() == 32, "Expected GUID in --vm or --service");
    Ok(GUID::from_u128(u128::from_str_radix(&digits, 16)?))
}

struct Frame {
    response: Response,
    bgra: anyremote_probe::gpu_video::Pixels,
    received: Instant,
    round_trip_ms: f64,
}

impl Frame {
    fn identity(&self) -> FrameIdentity {
        FrameIdentity {
            surface: self.response.surface,
            width: self.response.width,
            height: self.response.height,
            pid: self.response.source_pid,
            hwnd: self.response.source_hwnd,
            geometry_generation: self
                .response
                .geometry
                .as_ref()
                .map_or(0, |geometry| geometry.generation),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FrameIdentity {
    surface: Option<remote_wire::SurfaceKey>,
    width: u32,
    height: u32,
    pid: u32,
    hwnd: u64,
    geometry_generation: u64,
}

struct Connection {
    stream: DemoStream,
    seq: u64,
    source: Option<(u32, u64)>,
    pending_update: Option<Frame>,
}

impl Connection {
    fn connect(args: &Arguments) -> Result<Self> {
        // Pixel-exact diagnostic exercises use lossless images.
        Self::connect_session(args, None, Default::default())
    }
    fn connect_session(
        args: &Arguments,
        audio_session: Option<String>,
        video: anyremote_probe::video_wire::Config,
    ) -> Result<Self> {
        let network = Self::network(args)?;
        Self::connect_channels(
            args,
            audio_session,
            video,
            false,
            false,
            false,
            network.as_ref(),
            true,
        )
    }
    fn network(args: &Arguments) -> Result<Option<quic_transport::Client>> {
        args.connect
            .map(|address| {
                quic_transport::Client::connect_with_congestion(
                    address,
                    args.server_cert
                        .as_deref()
                        .context("Missing --server-cert")?,
                    Duration::from_secs(5),
                    args.quic_congestion,
                )
                .context("Connect authenticated QUIC endpoint")
            })
            .transpose()
    }
    #[allow(clippy::too_many_arguments)]
    fn connect_channels(
        args: &Arguments,
        audio_session: Option<String>,
        mut video: anyremote_probe::video_wire::Config,
        microphone: bool,
        passkey: bool,
        exchange: bool,
        network: Option<&quic_transport::Client>,
        main: bool,
    ) -> Result<Self> {
        video.max_fps = args.max_fps;
        let token = fs::read_to_string(args.token_file.as_ref().context("Missing --token-file")?)
            .context("Read session token file")?;
        let mut stream = if let Some(network) = network {
            DemoStream::Quic(network.open(main, if main { 0 } else { 10 })?)
        } else {
            DemoStream::HyperV(
                HyperVStream::connect(
                    parse_guid(args.vm.as_deref().context("Missing --vm")?)?,
                    parse_guid(args.service.as_deref().context("Missing --service")?)?,
                    Duration::from_secs(5),
                )
                .context("Connect to VM app host")?,
            )
        };
        stream.set_timeouts(Duration::from_secs(3))?;
        remote_wire::write_capabilities_hello(
            &mut stream,
            token.trim(),
            audio_session,
            video,
            microphone,
            passkey,
            exchange,
        )?;
        if !main {
            remote_wire::read_pairing_ready(&mut stream)?;
        }
        Ok(Self {
            stream,
            seq: 0,
            source: None,
            pending_update: None,
        })
    }

    /// Empty calls await server pushes; they never send a polling request.
    /// Explicit input returns its ACK, independently of any pushed frame.
    fn poll(&mut self, events: Vec<InputEvent>) -> Result<Frame> {
        let awaiting_update = events.is_empty();
        if awaiting_update && let Some(frame) = self.pending_update.take() {
            return Ok(frame);
        }
        let started = Instant::now();
        let event_count = events.len();
        if !awaiting_update {
            self.seq += 1;
            remote_wire::write_request(
                &mut self.stream,
                &Request {
                    seq: self.seq,
                    events,
                },
            )?;
        }
        loop {
            let (response, bgra) = remote_wire::read_response(&mut self.stream)?;
            if response.surface.is_some() {
                continue;
            }
            let source = (response.source_pid, response.source_hwnd);
            ensure!(
                self.source.is_none_or(|expected| expected == source),
                "Remote app identity changed; connection stopped"
            );
            self.source = Some(source);
            ensure!(
                bgra.len() == response.width as usize * response.height as usize * 4,
                "Frame pixel length mismatch"
            );
            let frame = Frame {
                response,
                bgra: bgra.into(),
                received: Instant::now(),
                round_trip_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
            match frame.response.kind {
                ResponseKind::Update if awaiting_update => return Ok(frame),
                ResponseKind::Update => self.pending_update = Some(frame),
                ResponseKind::Ack => {
                    ensure!(
                        !awaiting_update && frame.response.seq == self.seq,
                        "Unexpected input acknowledgment sequence"
                    );
                    ensure!(
                        frame.response.input_results.len() == event_count,
                        "Input acknowledgment count mismatch"
                    );
                    return Ok(frame);
                }
            }
        }
    }
}

#[derive(Clone)]
struct QueuedInput {
    event: InputEvent,
    identity: FrameIdentity,
    created: Instant,
}

#[derive(Default)]
struct InputQueue {
    shell_boundary: bool,
    shell_boundary_acquired: bool,
    shell_boundary_failed: bool,
    shell_deferred_viewport: Option<ViewportSpec>,
    shell_defer_input: bool,
    shell_deferred_input: VecDeque<DeferredShellInput>,
    ime_failed: Option<u64>,
    surface_frames: HashMap<u64, FrameIdentity>,
    request_targets: Vec<Option<remote_wire::SurfaceKey>>,
    ordered: VecDeque<QueuedInput>,
    latest_move: Option<QueuedInput>,
    keyboard: client_keyboard::Keyboard,
    keyboard_identity: Option<FrameIdentity>,
    reset_discarded_events: u64,
    in_flight: Option<SentBatch>,
    current_frame: Option<FrameIdentity>,
    pointer_owned: bool,
    closed: bool,
    commit_tags: HashMap<Instant, String>,
    request_commit_ids: Vec<String>,
    last_ack_seq: u64,
    reset_suspended: bool,
    latest_viewport: Option<ViewportSpec>,
    viewport_waiting: bool,
}

enum DeferredShellInput {
    Event(QueuedInput),
    Key(client_keyboard::RawKey, Option<FrameIdentity>, bool),
}

struct SentBatch {
    seq: u64,
    flight: client_keyboard::Flight,
    events: Vec<InputEvent>,
    commits: Vec<String>,
    sent: Instant,
}

#[derive(Default)]
struct InputSignal {
    queue: Mutex<InputQueue>,
    ready: Condvar,
}
struct QueueGuard<'a> {
    guard: MutexGuard<'a, InputQueue>,
    ready: &'a Condvar,
}
impl Deref for QueueGuard<'_> {
    type Target = InputQueue;
    fn deref(&self) -> &InputQueue {
        &self.guard
    }
}
impl DerefMut for QueueGuard<'_> {
    fn deref_mut(&mut self) -> &mut InputQueue {
        &mut self.guard
    }
}
impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        self.ready.notify_all();
    }
}
impl InputSignal {
    fn lock(&self) -> Result<QueueGuard<'_>, &'static str> {
        self.queue
            .lock()
            .map(|guard| QueueGuard {
                guard,
                ready: &self.ready,
            })
            .map_err(|_| "input queue poisoned")
    }
}

impl InputQueue {
    /// A separate Shell controller may start only after this connection has
    /// acknowledged release of its pointer, keyboard and remote composition.
    fn begin_shell_boundary(&mut self, identity: FrameIdentity) {
        self.shell_boundary = true;
        self.shell_boundary_acquired = false;
        self.shell_boundary_failed = false;
        self.reset_keyboard("taskbar preview takes remote input");
        self.ordered.clear();
        self.latest_move = None;
        self.ordered.push_back(QueuedInput {
            event: InputEvent::CancelPointer,
            identity,
            created: Instant::now(),
        });
    }

    fn shell_boundary_ready(&self) -> bool {
        self.shell_boundary
            && !self.shell_boundary_failed
            && !self.closed
            && self.in_flight.is_none()
            && self.ordered.is_empty()
            && self.latest_move.is_none()
            && self.latest_viewport.is_none()
            && !self.keyboard.reset_pending
            && self.keyboard.synchronized
            && !self.keyboard.has_ownership()
            && !self.pointer_owned
    }

    fn end_shell_boundary(&mut self) {
        self.shell_boundary = false;
        self.shell_boundary_acquired = false;
        if let Some(spec) = self.shell_deferred_viewport.take() {
            self.set_viewport(spec);
        }
        let deferred = std::mem::take(&mut self.shell_deferred_input);
        self.shell_defer_input = false;
        for input in deferred {
            match input {
                DeferredShellInput::Event(input) => { self.push(input); }
                DeferredShellInput::Key(key, identity, local) => { self.raw_key(key, identity, local); }
            }
        }
    }

    fn set_shell_admission(&mut self, defer_input: bool) {
        self.shell_defer_input = defer_input;
        if !defer_input { self.discard_shell_deferred_input(); }
    }

    fn observe_discarded_shell_input(&mut self, input: DeferredShellInput) {
        if let DeferredShellInput::Key(key, _, _) = input {
            // Discard remote intent, never the physical release. Otherwise a
            // reset blocker can survive an UP cancelled by a later hover/blur.
            let _ = self.keyboard.observe(key, false);
        }
    }

    fn discard_shell_deferred_input(&mut self) {
        while let Some(input) = self.shell_deferred_input.pop_front() {
            self.observe_discarded_shell_input(input);
        }
    }

    fn defer_shell_input(&mut self, input: DeferredShellInput) -> bool {
        if self.shell_deferred_input.len() >= NORMAL_QUEUE_LIMIT {
            self.shell_boundary_failed = true;
            self.discard_shell_deferred_input();
            self.observe_discarded_shell_input(input);
            return false;
        }
        self.shell_deferred_input.push_back(input);
        true
    }

    fn push(&mut self, input: QueuedInput) -> bool {
        if self.shell_boundary_acquired && matches!(input.event, InputEvent::CancelPointer) {
            // This connection's previous pointer was already released and ACKed.
            // Do not enqueue another cancellation behind a Shell-owned gesture.
            return true;
        }
        if self.shell_boundary
            && !matches!(input.event, InputEvent::CancelPointer)
        {
            // The UI still observes physical key releases below, but cannot
            // inject new APP input while Shell owns the remote pointer.
            return self.shell_defer_input && self.defer_shell_input(DeferredShellInput::Event(input));
        }
        if matches!(input.event, InputEvent::CancelPointer) {
            if self.keyboard.has_ownership()
                || self
                    .ordered
                    .iter()
                    .any(|input| is_keyboard_event(&input.event))
            {
                self.reset_keyboard("pointer/focus cancellation discarded pending input");
            }
            self.ordered.clear();
            self.latest_move = None;
            self.ordered.push_back(input);
            true
        } else if matches!(
            input.event,
            InputEvent::Move { .. } | InputEvent::PointerMotion { .. }
        ) {
            self.latest_move = Some(input);
            true
        } else {
            let release = matches!(
                input.event,
                InputEvent::PointerButton { down: false, .. } | InputEvent::PointerFinish { .. }
            );
            if matches!(
                input.event,
                InputEvent::PointerBegin { .. } | InputEvent::Click { .. }
            ) {
                // Down/click already carries its position. An earlier rejected
                // hover must not prevent this click from activating a moved app.
                self.latest_move = None;
            }
            let barrier = release
                || matches!(
                    input.event,
                    InputEvent::PointerButton { .. } | InputEvent::Wheel { .. }
                );
            let needed = 1 + usize::from(barrier && self.latest_move.is_some());
            let limit = if release {
                MAX_QUEUED_INPUTS
            } else {
                NORMAL_QUEUE_LIMIT
            };
            if self.ordered.len() + needed > limit {
                if release {
                    // Release cannot be dropped, even if callers violate the one-drag invariant.
                    self.reset_keyboard("pointer release overflow discarded pending input");
                    self.ordered.clear();
                    self.latest_move = None;
                    self.ordered.push_back(QueuedInput {
                        event: InputEvent::CancelPointer,
                        ..input
                    });
                    return true;
                }
                return false;
            }
            if barrier && let Some(movement) = self.latest_move.take() {
                self.ordered.push_back(movement);
            }
            self.ordered.push_back(input);
            true
        }
    }
    #[cfg(test)]
    fn push_text(&mut self, text: &[u16], identity: FrameIdentity) -> bool {
        self.push_text_at(text, identity, Instant::now())
    }
    fn push_text_at(&mut self, text: &[u16], identity: FrameIdentity, created: Instant) -> bool {
        if self.shell_boundary && self.shell_defer_input {
            if text.len() > NORMAL_QUEUE_LIMIT.saturating_sub(self.shell_deferred_input.len()) {
                self.shell_boundary_failed = true;
                self.discard_shell_deferred_input();
                return false;
            }
            for utf16 in text {
                self.shell_deferred_input.push_back(DeferredShellInput::Event(QueuedInput {
                    event: InputEvent::Text { utf16: *utf16 }, identity, created,
                }));
            }
            return true;
        }
        if self.reset_suspended || self.shell_boundary {
            return false;
        }
        if text.len() > NORMAL_QUEUE_LIMIT.saturating_sub(self.ordered.len()) {
            self.reset_keyboard("IME text queue overflow");
            return false;
        }
        self.ordered.extend(text.iter().map(|utf16| QueuedInput {
            event: InputEvent::Text { utf16: *utf16 },
            identity,
            created,
        }));
        true
    }
    fn take_batch(&mut self) -> Vec<QueuedInput> {
        let mut batch = Vec::new();
        let mut pointer_boundary = false;
        while batch.len() < 32
            && let Some(input) = self.ordered.pop_front()
        {
            pointer_boundary = matches!(
                input.event,
                InputEvent::Ime { .. }
                    | InputEvent::PointerBegin { .. }
                    | InputEvent::PointerButton { .. }
                    | InputEvent::PointerFinish { .. }
                    | InputEvent::CancelPointer
            );
            batch.push(input);
            if pointer_boundary {
                break;
            }
        }
        if !pointer_boundary
            && self.ordered.is_empty()
            && let Some(input) = self.latest_move.take()
        {
            batch.push(input);
        }
        batch
    }

    fn reset_keyboard(&mut self, reason: &str) {
        self.reset_suspended = false;
        self.keyboard.reset(reason);
        self.keyboard_identity = None;
        let before = self.ordered.len();
        self.ordered
            .retain(|input| !is_keyboard_event(&input.event));
        self.reset_discarded_events += (before - self.ordered.len()) as u64;
        self.commit_tags.clear();
    }

    fn raw_key(
        &mut self,
        key: client_keyboard::RawKey,
        identity: Option<FrameIdentity>,
        local: bool,
    ) -> bool {
        if self.shell_boundary && self.shell_defer_input {
            return self.defer_shell_input(DeferredShellInput::Key(key, identity, local));
        }
        let local = local || self.shell_boundary;
        if local && self.keyboard.synchronized && self.keyboard.has_ownership() {
            self.reset_keyboard("local IME took an owned keyboard");
        }
        let suppressed = self.keyboard.suppressed_remote_downs;
        let result = self.keyboard.observe(key, !local && identity.is_some());
        match result {
            Ok(Some(event)) => {
                let identity = identity.unwrap();
                self.keyboard_identity = Some(identity);
                if self.push(QueuedInput {
                    event,
                    identity,
                    created: Instant::now(),
                }) {
                    true
                } else {
                    self.reset_keyboard("keyboard queue overflow");
                    false
                }
            }
            Ok(None) => self.keyboard.suppressed_remote_downs == suppressed,
            Err(reason) => {
                self.reset_keyboard(reason);
                false
            }
        }
    }

    fn set_viewport(&mut self, spec: ViewportSpec) {
        if self.shell_boundary {
            self.shell_deferred_viewport = Some(spec);
            return;
        }
        // A live resize may publish many specs. Cancel the old input context once
        // and replace only the not-yet-sent viewport, without a debounce timer.
        if !self.viewport_waiting && !self.keyboard.reset_pending {
            self.reset_keyboard("viewer viewport changed");
        }
        self.viewport_waiting = true;
        self.current_frame = None;
        self.latest_viewport = Some(spec);
        self.latest_move = None;
        self.ordered.retain(|input| {
            matches!(
                input.event,
                InputEvent::CancelPointer
                    | InputEvent::PointerButton { down: false, .. }
                    | InputEvent::PointerFinish { .. }
            )
        });
    }

    fn diagnostic_clear(&mut self, identity: FrameIdentity, id: &str) -> bool {
        if !self.keyboard.idle_for_diagnostic()
            || self.in_flight.is_some()
            || !self.ordered.is_empty()
            || self.latest_move.is_some()
            || self.pointer_owned
        {
            return false;
        }
        let created = Instant::now();
        for (virtual_key, scan_code, down) in [
            (0xa2, 0x1d, true),
            (0x41, 0x1e, true),
            (0x41, 0x1e, false),
            (0xa2, 0x1d, false),
            (0x08, 0x0e, true),
            (0x08, 0x0e, false),
        ] {
            let raw = client_keyboard::RawKey {
                key: remote_wire::KeyIdentity {
                    virtual_key,
                    scan_code,
                    extended: false,
                },
                down,
                repeat: false,
                repeat_count: 1,
                system: false,
            };
            let Ok(Some(event)) = self.keyboard.observe(raw, true) else {
                self.reset_keyboard("diagnostic clear could not own keyboard");
                return false;
            };
            self.ordered.push_back(QueuedInput {
                event,
                identity,
                created,
            });
        }
        self.keyboard_identity = Some(identity);
        self.commit_tags.insert(created, id.into());
        true
    }

    fn accept_ack(&mut self, response: &Response) -> Result<(SentBatch, Option<String>)> {
        ensure!(
            response.kind == ResponseKind::Ack,
            "An update cannot acknowledge input"
        );
        let sent = self
            .in_flight
            .take()
            .context("Unexpected input acknowledgment")?;
        ensure!(
            response.seq == sent.seq,
            "Input acknowledgment sequence mismatch"
        );
        ensure!(
            response.input_results.len() == sent.events.len(),
            "Input acknowledgment count mismatch"
        );
        let mut error = response
            .input_results
            .iter()
            .find(|ack| !ack.accepted)
            .map(|ack| ack.detail.clone());
        let shell_cleanup = self.shell_boundary
            && sent.flight.epoch == self.keyboard.epoch
            && sent.events.iter().any(|event| matches!(event,
                InputEvent::CancelPointer | InputEvent::KeyboardReset { .. }));
        if sent.flight.epoch == self.keyboard.epoch {
            self.last_ack_seq = response.seq;
        }
        if let Err(reason) =
            self.keyboard
                .acknowledge(&sent.flight, &response.keyboard_state, error.is_none())
        {
            error.get_or_insert_with(|| reason.into());
            self.reset_keyboard(reason);
            if sent
                .events
                .iter()
                .any(|event| matches!(event, InputEvent::KeyboardReset { .. }))
            {
                // Locked/unavailable desktops may reject reset. Wait for an actual
                // recovery/focus event instead of creating an ACK/reset busy loop.
                self.keyboard.reset_pending = false;
                self.reset_suspended = true;
            }
        }
        self.pointer_owned = response.pointer_state.held;
        if shell_cleanup && error.is_some() {
            self.shell_boundary_failed = true;
        }
        Ok((sent, error))
    }

    fn observe_update(&mut self, response: &Response, current: Option<FrameIdentity>) {
        if let Some(key) = response.surface {
            if let Some(frame) = current {
                self.surface_frames.insert(key.id, frame);
            } else {
                self.surface_frames.remove(&key.id);
            }
        }
        let relevant = self
            .keyboard_identity
            .is_none_or(|bound| bound.surface.map(|s| s.id) == response.surface.map(|s| s.id));
        if self
            .keyboard_identity
            .is_some_and(|bound| relevant && Some(bound) != current)
        {
            self.reset_keyboard("keyboard target unavailable or resized");
        } else if self.reset_suspended && self.current_frame.is_none() && current.is_some() {
            self.reset_suspended = false;
            self.keyboard.reset_pending = true;
        } else if self.keyboard.synchronized
            && response.keyboard_state.epoch == self.keyboard.epoch
            && response.seq >= self.last_ack_seq
            && !response.keyboard_state.synchronized
        {
            // A push can report failure, but only an ACK can confirm ownership
            // or release a reset barrier. Ignore stale pushes from older epochs.
            self.reset_keyboard("host reported keyboard ownership loss");
        }
        if response.surface.is_none() {
            self.current_frame = current;
        }
        if response.surface.is_none() && current.is_some() {
            self.viewport_waiting = false;
        }
    }

    fn frame_is_current(&self, identity: FrameIdentity, root: Option<FrameIdentity>) -> bool {
        match identity.surface {
            Some(key) => self.surface_frames.get(&key.id) == Some(&identity),
            None => root == Some(identity),
        }
    }
    fn next_request(
        &mut self,
        previous: Option<FrameIdentity>,
    ) -> (Vec<InputEvent>, client_keyboard::Flight, u64) {
        self.request_commit_ids.clear();
        self.request_targets.clear();
        if self.keyboard.reset_pending {
            self.keyboard.reset_pending = false;
            let events = vec![InputEvent::KeyboardReset {
                epoch: self.keyboard.epoch,
            }];
            let flight = self.keyboard.flight(&events);
            return (events, flight, 0);
        }
        if self.latest_viewport.is_some() && self.ordered.is_empty() {
            let events = vec![InputEvent::Viewport {
                spec: self.latest_viewport.take().unwrap(),
            }];
            let flight = self.keyboard.flight(&events);
            return (events, flight, 0);
        }
        let batch = self.take_batch();
        let stale_keyboard = batch.iter().any(|input| {
            is_keyboard_event(&input.event)
                && (!self.frame_is_current(input.identity, previous)
                    || input.created.elapsed() > STALE_AFTER)
        });
        if stale_keyboard {
            let dropped = batch.len() as u64;
            self.reset_keyboard("keyboard queue became stale");
            // A reset is higher priority than all remaining input. Preserve a
            // pointer release/cancel from this discarded batch as well.
            for input in batch.into_iter().filter(|input| {
                matches!(
                    input.event,
                    InputEvent::PointerButton { down: false, .. }
                        | InputEvent::PointerFinish { .. }
                        | InputEvent::CancelPointer
                )
            }) {
                self.ordered.push_front(input);
            }
            let (events, flight, _) = self.next_request(previous);
            return (events, flight, dropped);
        }
        let mut dropped = 0;
        for input in &batch {
            if let Some(id) = self.commit_tags.get(&input.created)
                && !self.request_commit_ids.contains(id)
            {
                self.request_commit_ids.push(id.clone());
            }
        }
        self.commit_tags
            .retain(|created, _| self.ordered.iter().any(|input| input.created == *created));
        let events = batch
            .into_iter()
            .filter_map(|input| {
                if matches!(
                    input.event,
                    InputEvent::PointerButton { down: false, .. }
                        | InputEvent::PointerFinish { .. }
                        | InputEvent::PointerMotion { .. }
                        | InputEvent::CancelPointer
                ) || (self.frame_is_current(input.identity, previous)
                    && input.created.elapsed() <= STALE_AFTER)
                {
                    self.request_targets.push(input.identity.surface);
                    Some(input.event)
                } else {
                    dropped += 1;
                    None
                }
            })
            .collect::<Vec<_>>();
        let flight = self.keyboard.flight(&events);
        (events, flight, dropped)
    }
}

fn is_keyboard_event(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::KeyEvent { .. }
            | InputEvent::KeyboardReset { .. }
            | InputEvent::Key { .. }
            | InputEvent::Text { .. }
            | InputEvent::Ime { .. }
    )
}

#[derive(Default)]
struct ImeEchoGuard {
    chars: VecDeque<u16>,
    ime_chars: VecDeque<u16>,
}

impl ImeEchoGuard {
    fn committed(&mut self, text: &[u16]) {
        self.chars = text.iter().copied().collect();
        self.ime_chars = self.chars.clone();
    }
    fn new_key(&mut self) {
        self.chars.clear();
        self.ime_chars.clear();
    }
    fn forwarded_ime_char(&mut self, unit: u16) {
        // This is an independently delivered result character, not an echo of
        // GCS_RESULTSTR. Do not suppress the next identical WM_IME_CHAR.
        if self.chars.len() == MAX_QUEUED_INPUTS {
            self.chars.pop_front();
        }
        self.chars.push_back(unit);
    }
    fn consume(&mut self, value: u16, ime_char: bool) -> bool {
        let expected = if ime_char {
            &mut self.ime_chars
        } else {
            &mut self.chars
        };
        if expected.front().copied() == Some(value) {
            expected.pop_front();
            true
        } else {
            expected.clear();
            false
        }
    }
}

fn composition_default_flags(flags: isize) -> isize {
    // Microsoft TSF sample: forwarding result flags to DefWindowProc produces
    // WM_IME_CHAR/WM_CHAR again. Retain only preedit metadata flags for our renderer.
    flags
        & !((GCS_RESULTSTR.0 | GCS_RESULTREADSTR.0 | GCS_RESULTCLAUSE.0 | GCS_RESULTREADCLAUSE.0)
            as isize)
}

fn composition_context_flags(flags: isize) -> isize {
    // Own only the inline preedit. All system candidate-window flags are preserved.
    flags & !(ISC_SHOWUICOMPOSITIONWINDOW as isize)
}

fn preedit_flags(flags: isize) -> bool {
    flags
        & ((GCS_COMPSTR.0 | GCS_COMPATTR.0 | GCS_COMPCLAUSE.0 | GCS_CURSORPOS.0 | GCS_DELTASTART.0)
            as isize)
        != 0
}

#[derive(Clone)]
struct Shared {
    clock: anyremote_probe::frame_latency::ClockEstimate,
    submission_latency: Option<anyremote_probe::frame_latency::FrameLatency>,
    frame_latency: Option<anyremote_probe::frame_latency::DisplayLatency>,
    frame_latency_status: String,
    last_displayed_frame: Option<u64>,
    last_submission: Option<(u64, i64, u64)>,
    video: serde_json::Value,
    transport: serde_json::Value,
    video_label: String,
    audio: Arc<audio_stream::Playback>,
    microphone: Arc<microphone::Control>,
    exchange: Arc<anyremote_probe::exchange_stream::Controller>,
    ime: Option<anyremote_ime_bridge::model::Context>,
    surfaces: Vec<remote_wire::SurfaceInfo>,
    window: Option<WindowInfo>,
    frame: Option<Arc<Frame>>,
    received: u64,
    accepted: u64,
    rejected: u64,
    dropped: u64,
    message: String,
    connected: bool,
    last_live_response: Option<Instant>,
    cursor: Option<CursorInfo>,
    caret: Option<CaretRect>,
    ime_starts: u64,
    ime_commits: u64,
    ime_units: u64,
    ime_echoes_suppressed: u64,
    ime_composing: bool,
    ime_remote_rendering: bool,
    ime_anchor: Option<[i32; 4]>,
    ime_anchor_source: &'static str,
    pointer_release: Option<String>,
    pointer_state: remote_wire::PointerState,
    text_style: Option<TextStyle>,
    ime_font_status: serde_json::Value,
    preedit_units: usize,
    keyboard_state: serde_json::Value,
    keyboard_client: serde_json::Value,
    keyboard_release: Option<String>,
    last_input_error: Option<String>,
    input_rtt_ms: Option<f64>,
    geometry: Option<SourceGeometry>,
    viewport: Option<ViewportSpec>,
    viewport_failed_generation: Option<u64>,
}

fn geometry_ready(
    frame: &Frame,
    geometry: Option<&SourceGeometry>,
    viewport: Option<&ViewportSpec>,
) -> bool {
    let Some(image) = frame.response.geometry.as_ref() else {
        return false;
    };
    let Some(latest) = geometry else {
        return false;
    };
    !latest.pending_frame
        && !image.pending_frame
        && latest.generation == image.generation
        && image.physical_width == frame.response.width
        && image.physical_height == frame.response.height
        && viewport.is_none_or(|requested| {
            latest.applied_viewport_request_generation == requested.request_generation
                && image.applied_viewport_request_generation == requested.request_generation
        })
}

impl Shared {
    fn display_feedback(&mut self, feedback: anyremote_probe::presentation_feedback::Feedback) {
        use anyremote_probe::presentation_feedback::Feedback;
        match feedback {
            Feedback::Displayed {
                submission,
                display_us,
                ..
            } => {
                if self
                    .last_displayed_frame
                    .is_some_and(|id| id >= submission.frame_id)
                {
                    return;
                }
                self.last_displayed_frame = Some(submission.frame_id);
                self.frame_latency = submission.source_us.and_then(|source| {
                    self.clock.display(
                        submission.frame_id,
                        source,
                        submission.submit_us,
                        display_us,
                    )
                });
                self.frame_latency_status = if self.frame_latency.is_some() {
                    "WGC compositor timestamp to DXGI display refresh"
                } else {
                    "source timestamp or clock estimate unavailable"
                }
                .into();
            }
            Feedback::Unavailable(reason) => {
                self.frame_latency = None;
                self.frame_latency_status = reason.into();
            }
        }
    }
    fn record_submission(&mut self, frame: &Frame, submit_us: u64) {
        if self
            .last_submission
            .is_none_or(|(id, _, _)| id != frame.response.frame_id)
        {
            self.submission_latency = None;
            self.last_submission = frame
                .response
                .host_timing
                .as_ref()
                .and_then(|t| t.capture_started_us)
                .and_then(|time| i64::try_from(time).ok())
                .map(|source| (frame.response.frame_id, source, submit_us));
        }
        if let Some((id, source, submit)) = self.last_submission
            && self.submission_latency.is_none()
        {
            self.submission_latency = self.clock.frame(id, source, submit);
        }
    }
    fn frame_latency_label(&self) -> String {
        if !self.connected {
            return "Frame: unavailable".into();
        }
        self.frame_latency.as_ref().map_or_else(
            || "Frame: unavailable".into(),
            |s| {
                format!(
                    "Frame ~{:.1} ms (clock +/-{:.1})",
                    s.source_to_display_ms, s.clock_uncertainty_ms
                )
            },
        )
    }
    fn pending_viewport(&self) -> Option<&ViewportSpec> {
        self.viewport
            .as_ref()
            .filter(|spec| self.viewport_failed_generation != Some(spec.request_generation))
    }
    fn reject_viewport(&mut self, generation: u64) -> bool {
        if self
            .viewport
            .is_some_and(|spec| spec.request_generation == generation)
        {
            self.viewport_failed_generation = Some(generation);
            true
        } else {
            false
        }
    }
    fn usable_frame(&self) -> Option<Arc<Frame>> {
        // A static app can be silent indefinitely. EOF/transport failure or an
        // explicit unavailable update invalidates it, never pixel age alone.
        self.frame
            .as_ref()
            .filter(|frame| {
                self.connected
                    && geometry_ready(frame, self.geometry.as_ref(), self.pending_viewport())
            })
            .cloned()
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            clock: Default::default(),
            submission_latency: None,
            frame_latency: None,
            frame_latency_status: "awaiting display feedback".into(),
            last_displayed_frame: None,
            last_submission: None,
            video: serde_json::Value::Null,
            transport: serde_json::Value::Null,
            video_label: "Video: connecting".into(),
            audio: Arc::default(),
            microphone: Arc::new(microphone::Control::new().expect("microphone control event")),
            exchange: Arc::default(),
            surfaces: vec![],
            window: None,
            frame: None,
            received: 0,
            accepted: 0,
            rejected: 0,
            dropped: 0,
            message: "Connecting to remote app...".into(),
            connected: false,
            last_live_response: None,
            cursor: None,
            caret: None,
            ime_starts: 0,
            ime_commits: 0,
            ime_units: 0,
            ime_echoes_suppressed: 0,
            ime_composing: false,
            ime_remote_rendering: false,
            ime_anchor: None,
            ime_anchor_source: "unavailable",
            pointer_release: None,
            pointer_state: Default::default(),
            text_style: None,
            ime: None,
            ime_font_status: serde_json::Value::Null,
            preedit_units: 0,
            keyboard_state: serde_json::Value::Null,
            keyboard_client: serde_json::Value::Null,
            keyboard_release: None,
            last_input_error: None,
            input_rtt_ms: None,
            geometry: None,
            viewport: None,
            viewport_failed_generation: None,
        }
    }
}

struct FrameStatus {
    response: Response,
    received: Instant,
}
struct StatusSnapshot {
    shared: Shared,
    frame: Option<FrameStatus>,
    running: bool,
    viewport_ready: bool,
}
fn status_snapshot(snapshot: &StatusSnapshot) -> serde_json::Value {
    let shared = &snapshot.shared;
    let running = snapshot.running;
    let frame = snapshot.frame.as_ref();
    // The synchronous IME cache needs nearby text, but diagnostics do not.
    let ime = shared.ime.as_ref().map(|context| context.diagnostic());
    json!({
        "audio": shared.audio.snapshot(),
        "microphone": shared.microphone.snapshot(),
        "video": shared.video,
        "transport": shared.transport,
        "frame_latency": shared.frame_latency,
        "frame_latency_status": shared.frame_latency_status,
        "submission_latency": shared.submission_latency,
        "schema_version": 1, "surfaces":shared.surfaces, "running": running, "connected": shared.connected,
        "client_pid": std::process::id(), "frames_received": shared.received,
        "input_accepted": shared.accepted, "input_rejected": shared.rejected,
        "input_dropped": shared.dropped, "message": shared.message,
        "last_input_error":shared.last_input_error,
        "window":shared.window,"geometry":shared.geometry,"viewport":shared.viewport,"viewport_failed_generation":shared.viewport_failed_generation,"viewport_ready":snapshot.viewport_ready,
        "source_pid": frame.map(|f| f.response.source_pid),
        "source_hwnd": frame.map(|f| f.response.source_hwnd),
        "frame_id": frame.map(|f| f.response.frame_id),
        "width": frame.map(|f| f.response.width), "height": frame.map(|f| f.response.height),
        "round_trip_ms": shared.input_rtt_ms,
        "image_age_ms": frame.map(|f| f.received.elapsed().as_millis()),
        "last_live_response_age_ms": shared.last_live_response.map(|at| at.elapsed().as_millis()),
        "cursor": shared.cursor, "caret": shared.caret, "exchange":shared.exchange.status(),
        "text_style":shared.text_style,
        "remote_ime":ime,
        "pointer_release":shared.pointer_release,"pointer_state":shared.pointer_state,
        "keyboard_state":shared.keyboard_state,"keyboard_client":shared.keyboard_client,
        "keyboard_release":shared.keyboard_release,
        "local_ime": {"starts":shared.ime_starts,"commits":shared.ime_commits,
            "committed_utf16_units":shared.ime_units,"echoes_suppressed":shared.ime_echoes_suppressed,
            "composing":shared.ime_composing,"anchor_client_rect":shared.ime_anchor,"anchor_source":shared.ime_anchor_source,
            "font":shared.ime_font_status,"preedit_utf16_units":shared.preedit_units,"preedit_rendering":if shared.ime_remote_rendering {"remote APP composition"} else {"local inline overlay"}},
    })
}

struct DiagnosticRecord {
    value: serde_json::Value,
    frame: Option<Arc<Frame>>,
}
#[derive(Default)]
struct DiagnosticQueue {
    traces: VecDeque<DiagnosticRecord>,
    latest_status: Option<Box<StatusSnapshot>>,
}
struct Telemetry {
    started: Instant,
    queue: Mutex<DiagnosticQueue>,
    ready: Condvar,
    dropped: AtomicU64,
    status_coalesced: AtomicU64,
    stopping: AtomicBool,
    capture_paints: bool,
    pixel_samples: bool,
    images_pending: AtomicU64,
}
impl Telemetry {
    fn new(
        out: PathBuf,
        capture_paints: bool,
        pixel_samples: bool,
    ) -> Result<(Arc<Self>, thread::JoinHandle<()>)> {
        let trace = fs::File::create(out.join("client-trace.jsonl"))?;
        let this = Arc::new(Self {
            started: Instant::now(),
            queue: Mutex::new(DiagnosticQueue::default()),
            ready: Condvar::new(),
            dropped: AtomicU64::new(0),
            status_coalesced: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            capture_paints,
            pixel_samples,
            images_pending: AtomicU64::new(0),
        });
        let control = this.clone();
        let handle = thread::spawn(move || {
            let mut trace = std::io::BufWriter::new(trace);
            loop {
                let (records, status) = {
                    let mut queue = control.queue.lock().unwrap();
                    while queue.traces.is_empty()
                        && queue.latest_status.is_none()
                        && !control.stopping.load(Ordering::Acquire)
                    {
                        queue = control.ready.wait(queue).unwrap();
                    }
                    if queue.traces.is_empty()
                        && queue.latest_status.is_none()
                        && control.stopping.load(Ordering::Acquire)
                    {
                        break;
                    }
                    (
                        std::mem::take(&mut queue.traces),
                        queue.latest_status.take(),
                    )
                };
                for mut record in records {
                    if let Some(frame) = record.frame.take() {
                        record.value["width"] = json!(frame.response.width);
                        record.value["height"] = json!(frame.response.height);
                        let name = format!(
                            "paint-{}-{}.bgra",
                            frame.response.frame_id,
                            record.value["t_us"].as_u64().unwrap_or_default()
                        );
                        // Raw diagnostic pixels avoid PNG compression delaying
                        // subsequent evidence. The offline reporter may encode PNG.
                        let saved = frame.bgra.read().and_then(|pixels| {
                            fs::write(out.join(&name), &pixels).map_err(Into::into)
                        });
                        match saved {
                            Ok(()) => {
                                record.value["image"] = json!(name);
                                record.value["image_format"] = json!("bgra8");
                            }
                            Err(error) => {
                                control.dropped.fetch_add(1, Ordering::Relaxed);
                                record.value["image_error"] = json!(format!("{error:#}"));
                            }
                        }
                        control.images_pending.fetch_sub(1, Ordering::Relaxed);
                    }
                    if serde_json::to_writer(&mut trace, &record.value).is_err()
                        || trace.write_all(b"\n").is_err()
                    {
                        control.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if trace.flush().is_err() {
                    control.dropped.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(snapshot) = status {
                    let mut value = status_snapshot(&snapshot);
                    value["diagnostic_records_dropped"] =
                        json!(control.dropped.load(Ordering::Relaxed));
                    value["diagnostic_status_coalesced"] =
                        json!(control.status_coalesced.load(Ordering::Relaxed));
                    if let Err(error) = serde_json::to_vec_pretty(&value)
                        .map_err(std::io::Error::other)
                        .and_then(|bytes| {
                            let pending = out.join("client-status.pending");
                            fs::write(&pending, bytes)?;
                            fs::rename(pending, out.join("client-status.json"))
                        })
                    {
                        let _ = writeln!(
                            trace,
                            "{}",
                            json!({"event":"status_write_error","error":error.to_string()})
                        );
                        let _ = trace.flush();
                    }
                }
            }
        });
        Ok((this, handle))
    }
    fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }
    fn evidence_dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
    fn offer(&self, mut record: DiagnosticRecord) {
        if !self.capture_paints || record.value["commit_id"].as_str().is_none() {
            record.frame = None;
        }
        if self.pixel_samples
            && let Some(frame) = record.frame.take()
        {
            // Sample the owned image actually submitted by the compositor. Nine
            // pixels fit the bounded trace queue; retaining a whole image here
            // would needlessly consume the independent full-image budget.
            let w = frame.response.width as usize;
            let h = frame.response.height as usize;
            record.value["width"] = json!(w);
            record.value["height"] = json!(h);
            if w >= 17
                && h >= 17
                && frame.bgra.len() == w * h * 4
                && let Ok(sampled) = frame.bgra.region(
                    [w as u32, h as u32],
                    [(w / 2 - 8) as u32, (h / 2 - 8) as u32],
                    [17, 17],
                )
            {
                let mut points = Vec::with_capacity(9);
                for dy in [-8isize, 0, 8] {
                    for dx in [-8isize, 0, 8] {
                        let x = (w / 2).checked_add_signed(dx).unwrap();
                        let y = (h / 2).checked_add_signed(dy).unwrap();
                        let at = ((dy + 8) as usize * 17 + (dx + 8) as usize) * 4;
                        points.push(json!({"x":x,"y":y,"bgra":&sampled[at..at+4]}));
                    }
                }
                record.value["pixel_samples"] = json!(points);
            } else {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                record.value["image_error"] = json!("Invalid sampled image size");
            }
        }
        // Explicit diagnostic evidence is bounded independently of status.
        // A latest-status replacement can never consume a trace/image slot.
        if record.frame.is_some() && self.images_pending.fetch_add(1, Ordering::Relaxed) >= 2 {
            self.images_pending.fetch_sub(1, Ordering::Relaxed);
            record.frame = None;
            record.value["image_dropped"] = json!(true);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        let mut queue = self.queue.lock().unwrap();
        record.value["evidence_dropped_before"] = json!(self.evidence_dropped());
        if queue.traces.len() >= 64 {
            if record.frame.is_some() {
                self.images_pending.fetch_sub(1, Ordering::Relaxed);
            }
            self.dropped.fetch_add(1, Ordering::Relaxed);
        } else {
            queue.traces.push_back(record);
            self.ready.notify_one();
        }
    }
    fn trace(&self, event: &str, mut value: serde_json::Value) {
        value["event"] = json!(event);
        value["t_us"] = json!(self.now_us());
        self.offer(DiagnosticRecord { value, frame: None });
    }
    fn status(&self, shared: &Shared, running: bool) {
        let viewport_ready = shared.usable_frame().is_some();
        let mut snapshot = shared.clone();
        let frame = snapshot.frame.take().map(|frame| FrameStatus {
            response: frame.response.clone(),
            received: frame.received,
        });
        let mut queue = self.queue.lock().unwrap();
        if queue
            .latest_status
            .replace(Box::new(StatusSnapshot {
                shared: snapshot,
                frame,
                running,
                viewport_ready,
            }))
            .is_some()
        {
            self.status_coalesced.fetch_add(1, Ordering::Relaxed);
        }
        self.ready.notify_one();
    }
    fn stop(&self) {
        let _queue = self.queue.lock().unwrap();
        self.stopping.store(true, Ordering::Release);
        self.ready.notify_one();
    }
}

struct TelemetryCleanup {
    telemetry: Arc<Telemetry>,
    handle: Option<thread::JoinHandle<()>>,
}
impl Drop for TelemetryCleanup {
    fn drop(&mut self) {
        self.telemetry.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn post_ui_update(hwnd: usize, pending: &AtomicBool) {
    if !pending.swap(true, Ordering::AcqRel) {
        unsafe {
            if PostMessageW(
                Some(HWND(hwnd as *mut _)),
                WM_APP_UPDATE,
                WPARAM(0),
                LPARAM(0),
            )
            .is_err()
            {
                pending.store(false, Ordering::Release);
            }
        }
    }
}

fn retain_unchanged_image(response: &Response, previous: Option<FrameIdentity>) -> bool {
    response.width == 0
        && response.height == 0
        && matches!(
            response.status.as_str(),
            "waiting for a new WGC frame" | "streaming"
        )
        && previous.is_some_and(|image| {
            image.pid == response.source_pid && image.hwnd == response.source_hwnd
        })
}

#[allow(clippy::too_many_arguments)]
fn worker(
    args: Arguments,
    shared: Arc<Mutex<Shared>>,
    events: Arc<InputSignal>,
    stop: Arc<AtomicBool>,
    hwnd: usize,
    notification: Arc<AtomicBool>,
    telemetry: Arc<Telemetry>,
    scene: Arc<Mutex<ClientScene>>,
) {
    let result = (|| -> Result<()> {
        let nonce = unsafe { windows::Win32::System::Com::CoCreateGuid()? };
        let nonce = format!("{:032x}", nonce.to_u128());
        let video = anyremote_probe::video_wire::Config {
            max_fps: args.max_fps,
            max_in_flight: args.video_in_flight.unwrap_or(2),
            adaptive_in_flight: args.connect.is_some() && args.video_in_flight.is_none(),
            qp: args
                .video_qp
                .unwrap_or(if args.connect.is_some() { 0 } else { 18 }),
            mode: args.video_codec,
            bitrate: args.video_bitrate,
            software: args.software_video,
            diagnostic_pixels: args.diagnostic_pixel_samples,
        };
        let network = Connection::network(&args)?;
        let mut stream = Connection::connect_channels(
            &args,
            Some(nonce.clone()),
            video,
            true,
            !args.no_passkey,
            args.exchange,
            network.as_ref(),
            true,
        )?
        .stream;
        let mut accepted = [0];
        std::io::Read::read_exact(&mut stream, &mut accepted)?;
        ensure!(accepted == *b"A", "Audio pairing was not acknowledged");
        let audio_stream = Connection::connect_channels(
            &args,
            Some(nonce.clone()),
            Default::default(),
            false,
            false,
            false,
            network.as_ref(),
            false,
        )?
        .stream;
        let playback = shared.lock().unwrap().audio.clone();
        let audio_notification = notification.clone();
        let audio_shared = shared.clone();
        let audio_telemetry = telemetry.clone();
        let _audio = audio_stream::client(
            audio_stream,
            playback.clone(),
            Arc::new(move || {
                audio_telemetry.status(&audio_shared.lock().unwrap(), true);
                post_ui_update(hwnd, &audio_notification);
            }),
        )?;
        std::io::Read::read_exact(&mut stream, &mut accepted)?;
        ensure!(accepted == *b"M", "Microphone pairing was not acknowledged");
        let microphone_stream = Connection::connect_channels(
            &args,
            Some(nonce.clone()),
            Default::default(),
            true,
            false,
            false,
            network.as_ref(),
            false,
        )?
        .stream;
        let mic_control = shared.lock().unwrap().microphone.clone();
        let mic_shared = shared.clone();
        let mic_telemetry = telemetry.clone();
        let mic_notification = notification.clone();
        let _microphone = microphone::send(
            microphone_stream,
            mic_control,
            args.microphone_test_process
                .map(microphone::Source::ProcessLoopback)
                .unwrap_or_else(|| microphone::Source::Device(args.microphone_device.clone())),
            Arc::new(move || {
                mic_telemetry.status(&mic_shared.lock().unwrap(), true);
                post_ui_update(hwnd, &mic_notification);
            }),
        )?;
        let _passkeys = if args.no_passkey {
            None
        } else {
            std::io::Read::read_exact(&mut stream, &mut accepted)?;
            ensure!(accepted == *b"P", "Passkey pairing was not acknowledged");
            let passkey_socket = Connection::connect_channels(
                &args,
                Some(nonce.clone()),
                Default::default(),
                false,
                true,
                false,
                network.as_ref(),
                false,
            )?
            .stream;
            let passkey_telemetry = telemetry.clone();
            Some(system_passkey::client(
                passkey_socket,
                hwnd,
                args.passkey_capabilities_only,
                Arc::new(move |phase, id| {
                    passkey_telemetry.trace("passkey", json!({"phase":phase,"request_id":id}));
                }),
            )?)
        };
        let _exchange = if args.exchange {
            std::io::Read::read_exact(&mut stream, &mut accepted)?;
            ensure!(accepted == *b"X", "Clipboard pairing was not acknowledged");
            let socket = Connection::connect_channels(
                &args,
                Some(nonce),
                Default::default(),
                false,
                false,
                true,
                network.as_ref(),
                false,
            )?
            .stream;
            let control = shared.lock().unwrap().exchange.clone();
            let report = shared.clone();
            let metrics = telemetry.clone();
            let pending = notification.clone();
            Some(anyremote_probe::exchange_stream::client(
                socket,
                control,
                Arc::new(move || {
                    metrics.status(&report.lock().unwrap(), true);
                    post_ui_update(hwnd, &pending);
                }),
            )?)
        } else {
            None
        };
        stream.set_read_timeout(None)?;
        let control = stream.control_handle();
        let (mut reader, writer) = stream.split();
        let writer = Arc::new(Mutex::new(writer));
        let frame_ack_writer = writer.clone();
        events.lock().unwrap().reset_keyboard("new connection");
        let deadline_done = Arc::new((Mutex::new(false), Condvar::new()));
        let deadline_signal = deadline_done.clone();
        let deadline_control = control.control_handle();
        let deadline_stop = stop.clone();
        let deadline_events = events.clone();
        // One absolute experiment deadline. No periodic UI/transport timer.
        let deadline = thread::spawn(move || {
            let (lock, ready) = &*deadline_signal;
            let (_deadline_guard, wait) = ready
                .wait_timeout_while(
                    lock.lock().unwrap(),
                    Duration::from_secs(args.seconds),
                    |done| !*done,
                )
                .unwrap();
            if wait.timed_out() {
                deadline_stop.store(true, Ordering::Release);
                let _ = deadline_control.shutdown();
                deadline_events.ready.notify_all();
            }
        });
        let reader_scene = scene.clone();
        let reader_shared = shared.clone();
        let reader_events = events.clone();
        let reader_stop = stop.clone();
        let reader_control = control.control_handle();
        let reader_notification = notification.clone();
        let reader_telemetry = telemetry.clone();
        let hardware_decode = !args.software_decode;
        let read_handle = thread::spawn(move || -> Result<()> {
            let result = (|| -> Result<()> {
                let mut video_decoder =
                    anyremote_probe::video_wire::Reader::with_hardware(hardware_decode);
                let mut video_started = None;
                let mut video_bytes = 0u64;
                let mut video_frames = 0u64;
                let mut source = None;
                loop {
                    let (mut response, bgra, video, header_received) =
                        remote_wire::read_video_response_timed(&mut video_decoder, &mut reader)?;
                    let received = Instant::now();
                    reader_shared.lock().unwrap().transport = reader_control.stats();
                    if let Some(timing) = &response.host_timing
                        && let Some(reply) = timing.clock_reply
                    {
                        reader_shared.lock().unwrap().clock.observe(
                            reply,
                            timing.write_started_us,
                            header_received
                                .saturating_duration_since(reader_telemetry.started)
                                .as_micros() as u64,
                        );
                    }
                    if response.surface.is_none() && !bgra.is_empty() {
                        // Share only the byte writer with input. No input-state
                        // lock is held while returning a decoded-frame credit.
                        remote_wire::write_frame_ack(
                            &mut *frame_ack_writer.lock().unwrap(),
                            response.frame_id,
                            reader_telemetry.now_us(),
                        )?;
                        let start = *video_started.get_or_insert(received);
                        video_bytes += video.wire_bytes as u64;
                        video_frames += 1;
                        let seconds = received.duration_since(start).as_secs_f64();
                        let rate = if seconds > 0.05 {
                            video_bytes as f64 * 8.0 / seconds / 1_000_000.0
                        } else {
                            0.0
                        };
                        let mut state = reader_shared.lock().unwrap();
                        let fallback = args.video_codec == anyremote_probe::video_wire::Mode::H264
                            && video.codec != "h264";
                        state.video_label = if video.codec == "h264" {
                            format!(
                                "H.264 {} / decode {}  |  avg {:.1} Mbps  |  {}",
                                if video.backend.starts_with("hardware:") {
                                    "HW"
                                } else {
                                    "SW"
                                },
                                if video.decoder_backend.starts_with("d3d11:") {
                                    "GPU"
                                } else {
                                    "CPU"
                                },
                                rate,
                                if video.qp > 0 {
                                    format!("Quality QP {}", video.qp)
                                } else {
                                    format!(
                                        "target {:.1} Mbps",
                                        video.target_bitrate as f64 / 1_000_000.0
                                    )
                                }
                            )
                        } else {
                            format!(
                                "{}{}  |  {:.1} Mbps",
                                video.codec.to_uppercase(),
                                if fallback { " (H.264 unavailable)" } else { "" },
                                rate
                            )
                        };
                        state.video_label.push_str(&if args.max_fps == 0 {
                            "  |  Uncapped".into()
                        } else {
                            format!("  |  Max {} fps", args.max_fps)
                        });
                        if let Some(rtt) = reader_control.rtt() {
                            state.video_label.push_str(&format!(
                                "  |  QUIC {:.1} ms",
                                rtt.as_secs_f64() * 1000.0
                            ));
                        }
                        state.video = json!({"frame":video,"bytes":video_bytes,"frames":video_frames,"elapsed_seconds":seconds,"mbps":rate,"fps":if seconds>0.05 {video_frames as f64/seconds}else{0.0},"requested_codec":args.video_codec,"requested_max_fps":args.max_fps,"max_in_flight":args.video_in_flight.unwrap_or(2),"adaptive_in_flight":args.connect.is_some() && args.video_in_flight.is_none(),"fallback":fallback});
                    }
                    let identity = (response.source_pid, response.source_hwnd);
                    playback.validate_source(identity)?;
                    ensure!(
                        source.is_none_or(|known| known == identity),
                        "Remote app identity changed"
                    );
                    source = Some(identity);
                    let target_shared = {
                        let mut scene = reader_scene.lock().unwrap();
                        if response.kind == ResponseKind::Update {
                            scene.observe_roster(&response, &mut reader_events.lock().unwrap());
                        }
                        if let Some(key) = response.surface {
                            let Some(info) =
                                scene.roster.iter().find(|info| info.key == key).cloned()
                            else {
                                continue;
                            };
                            response.source_pid = info.pid;
                            response.source_hwnd = info.hwnd;
                            scene
                                .states
                                .entry(key.id)
                                .or_insert_with(|| Arc::new(Mutex::new(Shared::default())))
                                .clone()
                        } else {
                            reader_shared.clone()
                        }
                    };
                    match response.kind {
                        ResponseKind::Ack => {
                            let (sent, keyboard_client, last_error) = {
                                let mut queue = reader_events.lock().unwrap();
                                let (sent, error) = queue.accept_ack(&response)?;
                                for (event, ack) in sent.events.iter().zip(&response.input_results)
                                {
                                    let event = match event {
                                        InputEvent::Surface { event, .. } => event.as_ref(),
                                        event => event,
                                    };
                                    if !ack.accepted
                                        && let InputEvent::Ime { operation } = event
                                    {
                                        use anyremote_ime_bridge::model::Operation;
                                        queue.ime_failed = match operation {
                                            Operation::Begin { composition, .. }
                                            | Operation::Update { composition, .. }
                                            | Operation::Commit { composition, .. }
                                            | Operation::Cancel { composition, .. }
                                            | Operation::Abort { composition } => {
                                                Some(*composition)
                                            }
                                            Operation::Snapshot => None,
                                        };
                                    }
                                }
                                let mut evidence = queue.keyboard.evidence();
                                evidence["reset_discarded_events"] =
                                    json!(queue.reset_discarded_events);
                                (sent, evidence, error)
                            };
                            reader_telemetry.trace("input_ack",json!({"seq":response.seq,"commit_ids":sent.commits,"accepted":response.input_results,"keyboard_state":response.keyboard_state,"host_timing":response.host_timing,"round_trip_us":received.duration_since(sent.sent).as_micros()}));
                            let failed_viewport =
                                sent.events.iter().zip(&response.input_results).find_map(
                                    |(event, ack)| match event {
                                        InputEvent::Viewport { spec } if !ack.accepted => {
                                            Some(spec.request_generation)
                                        }
                                        _ => None,
                                    },
                                );
                            let mut queue = reader_events.lock().unwrap();
                            let mut state = reader_shared.lock().unwrap();
                            if let Some(timing) = &response.host_timing
                                && let Some(server_receive_us) = timing.request_received_us
                            {
                                state.clock.observe(
                                    anyremote_probe::frame_latency::ClockReply {
                                        client_send_us: sent
                                            .sent
                                            .saturating_duration_since(reader_telemetry.started)
                                            .as_micros()
                                            as u64,
                                        server_receive_us,
                                    },
                                    timing.write_started_us,
                                    header_received
                                        .saturating_duration_since(reader_telemetry.started)
                                        .as_micros() as u64,
                                );
                            }
                            if let Some(generation) = failed_viewport
                                && state.reject_viewport(generation)
                            {
                                queue.current_frame =
                                    state.usable_frame().map(|frame| frame.identity());
                                queue.viewport_waiting = queue.current_frame.is_none();
                            }
                            state.connected = true;
                            state.last_live_response = Some(received);
                            state.accepted += response
                                .input_results
                                .iter()
                                .filter(|ack| ack.accepted)
                                .count() as u64;
                            state.rejected += response
                                .input_results
                                .iter()
                                .filter(|ack| !ack.accepted)
                                .count() as u64;
                            state.input_rtt_ms =
                                Some(received.duration_since(sent.sent).as_secs_f64() * 1000.0);
                            state.keyboard_state = json!(response.keyboard_state);
                            state.pointer_state = response.pointer_state;
                            state.keyboard_client = keyboard_client;
                            if let Some(error) = last_error {
                                state.last_input_error = Some(error);
                            }
                            reader_telemetry.status(&state, true);
                        }
                        ResponseKind::Update => {
                            ensure!(
                                bgra.len()
                                    == response.width as usize * response.height as usize * 4,
                                "Frame byte count mismatch"
                            );
                            reader_telemetry.trace("frame_received",json!({"frame_id":response.frame_id,"seq":response.seq,"width":response.width,"height":response.height,"timestamp_100ns":response.timestamp_100ns,"source_pid":response.source_pid,"source_hwnd":response.source_hwnd,"host_timing":response.host_timing,"status":response.status,"video":video}));
                            let frame_response = response.clone();
                            let frame = Arc::new(Frame {
                                response,
                                bgra,
                                received,
                                round_trip_ms: 0.0,
                            });
                            let current = {
                                let mut state = target_shared.lock().unwrap();
                                let retain = retain_unchanged_image(
                                    &frame.response,
                                    state.frame.as_ref().map(|frame| frame.identity()),
                                );
                                state.connected = true;
                                state.last_live_response = Some(received);
                                state.message = frame.response.status.clone();
                                state.cursor = frame.response.cursor;
                                state.caret = frame.response.caret;
                                state.text_style = frame.response.text_style.clone();
                                state.ime = frame.response.ime.clone();
                                state.geometry = frame.response.geometry.clone();
                                state.window = frame.response.window.clone();
                                state.surfaces = frame.response.surfaces.clone();
                                state.pointer_state = frame.response.pointer_state;
                                if frame.response.width > 0 {
                                    state.received += 1;
                                    state.frame = Some(frame);
                                } else if !retain {
                                    state.frame = None;
                                    state.cursor = None;
                                    state.caret = None;
                                    state.text_style = None;
                                    state.ime = None;
                                }
                                let current = state.usable_frame().map(|frame| frame.identity());
                                if frame_response.surface.is_none() {
                                    reader_telemetry.status(&state, true);
                                }
                                current
                            };
                            reader_events
                                .lock()
                                .unwrap()
                                .observe_update(&frame_response, current);
                        }
                    }
                    post_ui_update(hwnd, &reader_notification);
                    if reader_stop.load(Ordering::Acquire) {
                        break;
                    }
                }
                Ok(())
            })();
            let expected_shutdown = reader_stop.swap(true, Ordering::AcqRel);
            reader_events.lock().unwrap().closed = true;
            let _ = reader_control.shutdown();
            if expected_shutdown { Ok(()) } else { result }
        });
        let mut sequence = 0_u64;
        let mut last_sent = Instant::now();
        let send_result = (|| -> Result<()> {
            loop {
                let (request, dropped, commits) = {
                    let mut queue = events.queue.lock().unwrap();
                    loop {
                        if stop.load(Ordering::Acquire) || queue.closed {
                            return Ok(());
                        }
                        if let Some(sent) = queue.in_flight.as_ref() {
                            let remaining = Duration::from_secs(5)
                                .checked_sub(sent.sent.elapsed())
                                .context("Input acknowledgment timed out")?;
                            queue = events.ready.wait_timeout(queue, remaining).unwrap().0;
                            continue;
                        }
                        if queue.shell_boundary_acquired {
                            queue = events.ready.wait(queue).unwrap();
                            continue;
                        }
                        let queued = queue.keyboard.reset_pending
                            || !queue.ordered.is_empty()
                            || queue.latest_move.is_some()
                            || queue.latest_viewport.is_some();
                        let owned = queue.keyboard.has_ownership() || queue.pointer_owned;
                        let heartbeat = owned && last_sent.elapsed() >= Duration::from_secs(1);
                        if queued || heartbeat {
                            break;
                        }
                        queue = if owned {
                            let remaining =
                                Duration::from_secs(1).saturating_sub(last_sent.elapsed());
                            events.ready.wait_timeout(queue, remaining).unwrap().0
                        } else {
                            events.ready.wait(queue).unwrap()
                        };
                    }
                    let current = queue.current_frame;
                    let (pending, flight, dropped) = queue.next_request(current);
                    let commits = std::mem::take(&mut queue.request_commit_ids);
                    sequence += 1;
                    let request = Request {
                        seq: sequence,
                        events: pending,
                    };
                    queue.in_flight = Some(SentBatch {
                        seq: sequence,
                        flight,
                        events: request.events.clone(),
                        commits: commits.clone(),
                        sent: Instant::now(),
                    });
                    let mut request = request;
                    for (event, target) in request.events.iter_mut().zip(&queue.request_targets) {
                        if let Some(key) = target {
                            *event = InputEvent::Surface {
                                key: *key,
                                event: Box::new(event.clone()),
                            };
                        }
                    }
                    (request, dropped, commits)
                };
                if dropped > 0 {
                    shared.lock().unwrap().dropped += dropped;
                }
                telemetry.trace("input_send_started",json!({"seq":request.seq,"commit_ids":commits,"input_count":request.events.len()}));
                remote_wire::write_request(&mut *writer.lock().unwrap(), &request)?;
                last_sent = Instant::now();
                telemetry.trace("input_send_completed", json!({"seq":request.seq}));
            }
        })();
        stop.store(true, Ordering::Release);
        events.lock().unwrap().closed = true;
        let _ = control.shutdown();
        let read_result = read_handle
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Frame reader panicked")));
        {
            let (lock, ready) = &*deadline_done;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
        let _ = deadline.join();
        send_result?;
        read_result?;
        Ok(())
    })();
    stop.store(true, Ordering::Release);
    events.lock().unwrap().closed = true;
    {
        let mut scene = scene.lock().unwrap();
        scene.roster.clear();
        scene.states.clear();
    }
    let mut state = shared.lock().unwrap();
    state.connected = false;
    state.frame = None;
    state.last_live_response = None;
    state.cursor = None;
    state.caret = None;
    state.text_style = None;
    state.ime = None;
    state.geometry = None;
    state.message = match result {
        Ok(()) => "Connection closed. The host releases this connection's owned input.".into(),
        Err(error) => format!("Connection stopped: {error:#}"),
    };
    telemetry.status(&state, false);
    drop(state);
    post_ui_update(hwnd, &notification);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ViewRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn scale_dip(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi.max(48)) + 48) / 96) as i32
}
fn content_dpi(window_dpi: u32, scale_percent: Option<u32>) -> u32 {
    scale_percent.map_or(window_dpi, |percent| (percent * 96 + 50) / 100)
}
fn strip_height(dpi: u32) -> i32 {
    scale_dip(STRIP_HEIGHT, dpi)
}
fn viewport_dimensions(client_width: i32, client_height: i32, dpi: u32) -> Option<(u32, u32)> {
    let height = client_height - strip_height(dpi);
    (client_width > 0 && height > 0).then_some((client_width as u32, height as u32))
}
fn letterbox(
    client_width: i32,
    client_height: i32,
    width: u32,
    height: u32,
    dpi: u32,
) -> Option<ViewRect> {
    let available_height = client_height - strip_height(dpi);
    if client_width <= 0 || available_height <= 0 || width == 0 || height == 0 {
        return None;
    }
    // Fill the limiting axis exactly. Floating point division/multiplication
    // can otherwise turn an exact edge into n-1 before floor().
    let (w, h) = if i64::from(client_width) * i64::from(height)
        <= i64::from(available_height) * i64::from(width)
    {
        (
            client_width,
            (i64::from(client_width) * i64::from(height) / i64::from(width)).max(1) as i32,
        )
    } else {
        (
            (i64::from(available_height) * i64::from(width) / i64::from(height)).max(1) as i32,
            available_height,
        )
    };
    Some(ViewRect {
        x: (client_width - w) / 2,
        y: (available_height - h) / 2,
        width: w,
        height: h,
    })
}

fn map_point(view: ViewRect, x: i32, y: i32, width: u32, height: u32) -> Option<(u32, u32)> {
    if x < view.x
        || y < view.y
        || x >= view.x + view.width
        || y >= view.y + view.height
        || view.width <= 0
        || view.height <= 0
        || width == 0
        || height == 0
    {
        return None;
    }
    Some((
        ((x - view.x) as u64 * width as u64 / view.width as u64) as u32,
        ((y - view.y) as u64 * height as u64 / view.height as u64) as u32,
    ))
}

fn map_clamped_point(
    view: ViewRect,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Option<(u32, u32)> {
    if view.width <= 0 || view.height <= 0 {
        return None;
    }
    map_point(
        view,
        x.clamp(view.x, view.x + view.width - 1),
        y.clamp(view.y, view.y + view.height - 1),
        width,
        height,
    )
}

fn display_status(raw: &str) -> String {
    match raw {
        "streaming" | "waiting for a new WGC frame" => "Streaming".into(),
        _ => raw.into(),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PaintSnapshot {
    image: Option<(u64, u32, u32, u64)>,
    received: u64,
    accepted: u64,
    latency_ms: u64,
    message: String,
    connected: bool,
}

fn paint_status(state: &Shared) -> String {
    let exchange = state.exchange.status();
    if exchange.busy {
        return format!("Transfer: {} bytes — {}", exchange.bytes, exchange.detail);
    }
    if !matches!(
        exchange.detail.as_str(),
        "Clipboard exchange disabled" | "Clipboard exchange ready"
    ) {
        return exchange.detail;
    }
    if let Some(error) = &state.last_input_error {
        return format!("Last input error: {error}");
    }
    if let Some(spec) = &state.viewport {
        if state.usable_frame().is_none() && state.connected {
            return format!(
                "Resizing app to {} × {} at {} DPI...",
                spec.physical_width, spec.physical_height, spec.client_dpi
            );
        }
        if let Some(geometry) = &state.geometry {
            if geometry.constrained {
                return format!(
                    "Streaming — app size limited: {} × {}",
                    geometry.physical_width, geometry.physical_height
                );
            }
            if geometry.dpi_mismatch {
                return format!(
                    "Streaming — host {} DPI; view {} DPI",
                    geometry.actual_dpi, spec.client_dpi
                );
            }
        }
    }
    display_status(&state.message)
}

impl PaintSnapshot {
    fn new(state: &Shared) -> Self {
        Self {
            image: state.frame.as_ref().map(|f| {
                (
                    f.response.frame_id,
                    f.response.width,
                    f.response.height,
                    f.identity().geometry_generation,
                )
            }),
            received: state.received,
            accepted: state.accepted,
            latency_ms: state.input_rtt_ms.unwrap_or_default().round() as u64,
            message: paint_status(state),
            connected: state.connected,
        }
    }
}

struct DiagnosticRun {
    id: String,
    started: Instant,
    paints: u32,
}
#[derive(Default)]
struct DiagnosticCapture {
    active: Option<DiagnosticRun>,
    finished: Option<String>,
}
impl DiagnosticCapture {
    fn begin(&mut self, id: String, now: Instant) {
        self.active = Some(DiagnosticRun {
            id,
            started: now,
            paints: 0,
        });
    }
    fn finish(&mut self, id: &str) -> bool {
        if self.active.as_ref().is_some_and(|run| run.id == id) {
            self.finished = self.active.take().map(|run| run.id);
            true
        } else {
            self.finished.as_deref() == Some(id)
        }
    }
    fn expire(&mut self, now: Instant) -> Option<String> {
        let run = self.active.as_ref()?;
        if now.saturating_duration_since(run.started) <= Duration::from_secs(5) && run.paints < 128
        {
            return None;
        }
        let id = run.id.clone();
        self.finish(&id);
        Some(id)
    }
    fn paint_id(&mut self) -> Option<String> {
        let run = self.active.as_mut()?;
        run.paints += 1;
        Some(run.id.clone())
    }
}

#[derive(Clone, Copy)]
struct LocalGesture {
    id: u64,
    screen: [i32; 2],
    window: [i32; 4],
    scale: [f64; 2],
    native: bool,
    offset: [i32; 2],
}
thread_local! { static NATIVE_DRAG_UI: Cell<*const Ui> = const {Cell::new(std::ptr::null())}; }
unsafe extern "system" fn drag_keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let down = lp.0 & (1 << 31) == 0;
            let message = if down { WM_KEYDOWN } else { WM_KEYUP };
            NATIVE_DRAG_UI.with(|slot| {
                let ui = slot.get();
                if !ui.is_null() {
                    let raw = key_route(message, wp.0 as u16, lp.0, false).key();
                    (*ui).events.lock().unwrap().raw_key(raw, None, true);
                    if down && wp.0 == 0x1b {
                        (*ui).drag_cancelled.set(true);
                    }
                }
            });
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
#[derive(Default)]
struct ClientScene {
    revision: u64,
    roster: Vec<remote_wire::SurfaceInfo>,
    states: HashMap<u64, Arc<Mutex<Shared>>>,
}
impl ClientScene {
    fn observe_roster(&mut self, response: &Response, queue: &mut InputQueue) {
        if response.scene_revision < self.revision {
            return;
        }

        self.revision = response.scene_revision;
        self.roster = response.surfaces.clone();
        let live = self.roster.iter().map(|s| s.key.id).collect::<Vec<_>>();
        self.states.retain(|id, _| live.contains(id));
        for info in &self.roster {
            if let Some(state) = self.states.get(&info.key.id) {
                let mut state = state.lock().unwrap();
                if !info.ready
                    || state
                        .frame
                        .as_ref()
                        .is_some_and(|f| f.response.surface != Some(info.key))
                {
                    state.frame = None;
                    state.geometry = None;
                    state.caret = None;
                    state.text_style = None;
                    state.ime = None;
                }
            }
        }

        queue.surface_frames.retain(|_, frame| {
            self.roster
                .iter()
                .any(|info| Some(info.key) == frame.surface && info.ready)
        });
        if queue
            .keyboard_identity
            .and_then(|f| f.surface)
            .is_some_and(|s| !self.roster.iter().any(|info| info.key == s && info.ready))
        {
            queue.reset_keyboard("keyboard window closed");
        }
    }
}

struct AuxiliaryWindow {
    hwnd: HWND,
    ui: Box<Ui>,
}
struct Ui {
    shell_preview: RefCell<Option<shell_preview::Integration>>,
    surface_id: Option<u64>,
    passive: Cell<bool>,
    scene: Arc<Mutex<ClientScene>>,
    children: RefCell<Vec<AuxiliaryWindow>>,
    paint_buffer: RefCell<Option<paint_buffer::LayeredBuffer>>,
    compositor: RefCell<Option<client_compositor::Compositor>>,
    layered_buffer: RefCell<Option<paint_buffer::LayeredBuffer>>,

    lab_loopback_input: bool,
    remote_title: RefCell<String>,
    frame_hidden: Cell<bool>,
    native_size_move: Cell<bool>,
    gesture: Cell<Option<LocalGesture>>,
    next_gesture: Arc<std::sync::atomic::AtomicU64>,
    drag_cancelled: Cell<bool>,
    shared: Arc<Mutex<Shared>>,
    events: Arc<InputSignal>,
    stop: Arc<AtomicBool>,
    mouse_down: Cell<Option<FrameIdentity>>,
    mouse_buttons: Cell<anyremote_probe::pointer_model::Buttons>,
    mouse_tracking: Cell<bool>,
    composition_caret: Cell<Option<CaretRect>>,
    composition_font: RefCell<Option<ime_composition::FontStyle>>,
    composing: Cell<bool>,
    ime_echo: RefCell<ImeEchoGuard>,
    ime_position: Cell<Option<[i32; 4]>>,
    last_paint: RefCell<Option<PaintSnapshot>>,
    preedit: RefCell<ime_composition::Composition>,
    ime_font: RefCell<Option<ime_composition::FontStyle>>,
    remote_ime: RefCell<client_ime::Session>,
    ime_scopes: RefCell<Vec<i32>>,
    next_composition: Arc<std::sync::atomic::AtomicU64>,
    ime_target: Cell<Option<FrameIdentity>>,
    ime_canceling: Cell<bool>,
    ime_accepting: Cell<bool>,
    dispatched_key: RefCell<Option<KeyRoute>>,
    local_keyboard: Cell<bool>,
    notification_pending: Arc<AtomicBool>,
    telemetry: Arc<Telemetry>,
    diagnostic_enabled: bool,
    requested_commit_id: RefCell<Option<String>>,
    diagnostic_capture: RefCell<DiagnosticCapture>,
    next_commit_id: Cell<u64>,
    dpi: Cell<u32>,
    content_scale_percent: Option<u32>,
    dpi_changing: Cell<bool>,
    initializing: Cell<bool>,
}

impl Ui {
    fn strip_height(&self) -> i32 {
        if self.surface_id.is_some() {
            0
        } else {
            strip_height(self.dpi.get())
        }
    }
    fn image_view(&self, w: i32, h: i32, fw: u32, fh: u32) -> Option<ViewRect> {
        letterbox(
            w,
            h + if self.surface_id.is_some() {
                strip_height(self.dpi.get())
            } else {
                0
            },
            fw,
            fh,
            self.dpi.get(),
        )
    }
    fn auxiliary(&self, id: u64, passive: bool, shared: Arc<Mutex<Shared>>) -> Box<Self> {
        Box::new(Ui {
            shell_preview: RefCell::new(None),
            surface_id: Some(id),
            passive: Cell::new(passive),
            scene: self.scene.clone(),
            children: RefCell::new(vec![]),
            paint_buffer: RefCell::new(None),
            compositor: RefCell::new(None),
            layered_buffer: RefCell::new(None),
            lab_loopback_input: self.lab_loopback_input,
            remote_title: RefCell::new(String::new()),
            frame_hidden: Cell::new(true),
            native_size_move: Cell::new(false),
            gesture: Cell::new(None),
            next_gesture: self.next_gesture.clone(),
            drag_cancelled: Cell::new(false),
            shared: shared.clone(),
            events: self.events.clone(),
            stop: self.stop.clone(),
            mouse_down: Cell::new(None),
            mouse_buttons: Cell::new(Default::default()),
            mouse_tracking: Cell::new(false),
            composition_caret: Cell::new(None),
            composition_font: RefCell::new(None),
            composing: Cell::new(false),
            ime_echo: RefCell::new(ImeEchoGuard::default()),
            ime_position: Cell::new(None),
            last_paint: RefCell::new(None),
            preedit: RefCell::new(ime_composition::Composition::default()),
            ime_font: RefCell::new(None),
            remote_ime: RefCell::new(client_ime::Session::default()),
            ime_scopes: RefCell::new(vec![]),
            next_composition: self.next_composition.clone(),
            ime_target: Cell::new(None),
            ime_canceling: Cell::new(false),
            ime_accepting: Cell::new(true),
            dispatched_key: RefCell::new(None),
            local_keyboard: Cell::new(false),
            notification_pending: Arc::new(AtomicBool::new(false)),
            telemetry: self.telemetry.clone(),
            diagnostic_enabled: false,
            requested_commit_id: RefCell::new(None),
            diagnostic_capture: RefCell::new(DiagnosticCapture::default()),
            next_commit_id: Cell::new(0),
            dpi: Cell::new(self.dpi.get()),
            content_scale_percent: self.content_scale_percent,
            dpi_changing: Cell::new(false),
            initializing: Cell::new(false),
        })
    }
    fn queue(&self, event: InputEvent, identity: FrameIdentity) -> bool {
        let accepted = self.events.lock().unwrap().push(QueuedInput {
            event,
            identity,
            created: Instant::now(),
        });
        if !accepted {
            let mut state = self.shared.lock().unwrap();
            state.dropped += 1;
            state.message = "Input queue full; event dropped.".into();
        }
        accepted
    }
    fn queue_text(&self, text: &[u16], identity: FrameIdentity) -> bool {
        let entry_us = self.telemetry.now_us();
        let evidence_dropped_start = self.telemetry.evidence_dropped();
        let id = self
            .requested_commit_id
            .borrow_mut()
            .take()
            .unwrap_or_else(|| {
                let next = self.next_commit_id.get() + 1;
                self.next_commit_id.set(next);
                format!("ime-{next}")
            });
        let created = Instant::now();
        let accepted = {
            let mut queue = self.events.lock().unwrap();
            let accepted = queue.push_text_at(text, identity, created);
            if accepted {
                queue.commit_tags.insert(created, id.clone());
            }
            accepted
        };
        self.telemetry.trace("commit_enqueue",json!({"action":"commit","commit_id":id,"entry_us":entry_us,"evidence_dropped_start":evidence_dropped_start,"utf16_units":text.len(),"accepted":accepted,"source_pid":identity.pid,"source_hwnd":identity.hwnd}));
        if !accepted {
            let mut state = self.shared.lock().unwrap();
            state.dropped += text.len() as u64;
            state.message = "Input queue full; complete text commit refused.".into();
        }
        accepted
    }
    fn start_remote_ime(&self, identity: FrameIdentity) -> bool {
        let context = self.shared.lock().unwrap().ime.clone();
        let Some(context) = context.filter(|c| c.supported) else {
            return false;
        };
        let id = self.next_composition.fetch_add(1, Ordering::Relaxed);
        let mut next = self.remote_ime.borrow().clone();
        let operation = next.start(&context, id);
        if operation.is_some_and(|operation| self.queue(InputEvent::Ime { operation }, identity)) {
            self.remote_ime.replace(next);
            self.shared.lock().unwrap().ime_remote_rendering = true;
            true
        } else {
            false
        }
    }
    fn update_remote_ime(
        &self,
        composition: &ime_composition::Composition,
        identity: FrameIdentity,
    ) -> bool {
        if !self.remote_ime.borrow().remote {
            return true;
        }
        if self.remote_ime.borrow().active.is_none() && !self.start_remote_ime(identity) {
            return false;
        }
        let preedit = anyremote_ime_bridge::model::Preedit {
            text: composition.text.clone(),
            cursor: composition.cursor.unwrap_or(composition.text.len()) as u32,
            attributes: composition.attributes.clone(),
        };
        let mut next = self.remote_ime.borrow().clone();
        let operation = next.update(preedit);
        if operation.is_some_and(|operation| self.queue(InputEvent::Ime { operation }, identity)) {
            self.remote_ime.replace(next);
            true
        } else {
            false
        }
    }
    fn commit_ime(&self, text: &[u16], identity: FrameIdentity) -> bool {
        if !self.remote_ime.borrow().remote {
            return self.queue_text(text, identity);
        }
        if self.remote_ime.borrow().active.is_none() && !self.start_remote_ime(identity) {
            return false;
        }
        let mut next = self.remote_ime.borrow().clone();
        let operation = next.commit(text.to_vec());
        if operation.is_some_and(|operation| self.queue(InputEvent::Ime { operation }, identity)) {
            self.remote_ime.replace(next);
            true
        } else {
            false
        }
    }
    fn finish_diagnostic(&self, id: &str) -> bool {
        let finished = self.diagnostic_capture.borrow_mut().finish(id);
        if finished {
            self.telemetry
                .trace("diagnostic_capture_finished", json!({"commit_id":id}));
        }
        finished
    }
    fn expire_diagnostic(&self) {
        let expired = self.diagnostic_capture.borrow_mut().expire(Instant::now());
        if let Some(id) = expired {
            self.telemetry
                .trace("diagnostic_capture_expired", json!({"commit_id":id}));
        }
    }
    fn diagnostic_paint_id(&self) -> Option<String> {
        self.expire_diagnostic();
        self.diagnostic_capture.borrow_mut().paint_id()
    }
    fn current(&self) -> Option<Arc<Frame>> {
        self.shared.lock().unwrap().usable_frame()
    }
    fn consume_ime_echo(&self, value: u16, ime_char: bool) -> bool {
        let consumed = self.ime_echo.borrow_mut().consume(value, ime_char);
        if consumed {
            self.shared.lock().unwrap().ime_echoes_suppressed += 1;
        }
        consumed
    }
}

fn map_remote_rect(view: ViewRect, caret: CaretRect, width: u32, height: u32) -> Option<[i32; 4]> {
    if width == 0
        || height == 0
        || caret.x < 0
        || caret.y < 0
        || caret.x as u32 >= width
        || caret.y as u32 >= height
    {
        return None;
    }
    let x = view.x + (i64::from(caret.x) * i64::from(view.width) / i64::from(width)) as i32;
    let y = view.y + (i64::from(caret.y) * i64::from(view.height) / i64::from(height)) as i32;
    let w = (u64::from(caret.width.max(1)) * view.width as u64 / u64::from(width)).max(1) as i32;
    let h = (u64::from(caret.height.max(1)) * view.height as u64 / u64::from(height)).max(1) as i32;
    Some([
        x,
        y,
        (x + w).min(view.x + view.width),
        (y + h).min(view.y + view.height),
    ])
}

fn next_viewport(
    previous: Option<ViewportSpec>,
    width: i32,
    height: i32,
    dpi: u32,
    scale_percent: Option<u32>,
) -> Option<ViewportSpec> {
    let (physical_width, physical_height) = viewport_dimensions(width, height, dpi)?;
    let dpi = content_dpi(dpi, scale_percent);
    if physical_width > 16384 || physical_height > 16384 {
        return None;
    }
    if previous.is_some_and(|old| {
        old.physical_width == physical_width
            && old.physical_height == physical_height
            && old.client_dpi == dpi
    }) {
        return None;
    }
    Some(ViewportSpec {
        window_mode: WindowMode::Normal,
        physical_width,
        physical_height,
        client_dpi: dpi,
        request_generation: previous.map_or(1, |old| old.request_generation + 1),
    })
}

unsafe fn publish_viewport(hwnd: HWND, ui: &Ui) {
    if ui.surface_id.is_some() {
        return;
    }
    if ui.gesture.get().is_some_and(|g| g.native) {
        return;
    }
    if ui.initializing.get() {
        return;
    }
    let mut client = RECT::default();
    unsafe {
        if GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
    }
    let spec = {
        let mut shared = ui.shared.lock().unwrap();
        let mode = unsafe { local_window_mode(hwnd) };
        let previous = shared.viewport;
        let sized = if mode == WindowMode::Minimized {
            None
        } else {
            next_viewport(
                shared.viewport,
                client.right,
                client.bottom,
                ui.dpi.get(),
                ui.content_scale_percent,
            )
        };
        let Some(mut spec) = sized.or_else(|| {
            previous
                .filter(|old| old.window_mode != mode)
                .map(|old| ViewportSpec {
                    request_generation: old.request_generation + 1,
                    ..old
                })
        }) else {
            return;
        };
        spec.window_mode = mode;
        shared.viewport = Some(spec);
        shared.viewport_failed_generation = None;
        spec
    };
    // Stop a drag and preedit at the old insertion point before requesting a
    // new remote layout. ReleaseCapture may synchronously reenter this window.
    let entering_pending = !ui.events.lock().unwrap().viewport_waiting;
    if entering_pending {
        unsafe {
            clear_preedit(hwnd, ui, true);
            cancel_capture(hwnd, ui, true);
        }
    }
    ui.events.lock().unwrap().set_viewport(spec);
    ui.ime_position.set(None);
    ui.ime_font.replace(None);
    ui.telemetry
        .trace("viewport_requested", json!({"viewport":spec}));
    ui.telemetry.status(&ui.shared.lock().unwrap(), true);
}

unsafe fn local_window_mode(hwnd: HWND) -> WindowMode {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            WindowMode::Minimized
        } else if IsZoomed(hwnd).as_bool() {
            WindowMode::Maximized
        } else {
            WindowMode::Normal
        }
    }
}

unsafe fn sync_remote_window(hwnd: HWND, ui: &Ui) {
    if ui.surface_id.is_some() {
        return;
    }
    let (info, requested) = {
        let shared = ui.shared.lock().unwrap();
        (shared.window.clone(), shared.pending_viewport().copied())
    };
    let Some(info) = info else { return };
    unsafe {
        {
            let _ = client_frame::capabilities(
                hwnd,
                ui.frame_hidden.get(),
                info.can_minimize,
                info.can_maximize,
                info.resizable,
            );
        }
        if info.system_caption && *ui.remote_title.borrow() != info.title {
            let title: Vec<u16> = info.title.encode_utf16().chain(Some(0)).collect();
            let _ = SetWindowTextW(hwnd, PCWSTR(title.as_ptr()));
            *ui.remote_title.borrow_mut() = info.title.clone();
        }
        // Old server notifications must not undo a newer local maximize/restore.
        // A rejected request no longer owns the layout: its unreachable generation
        // must not block later APP-originated minimize/maximize notifications.
        if requested.is_some_and(|v| info.applied_layout_generation < v.request_generation) {
            return;
        }
        if local_window_mode(hwnd) != info.mode
            && ui.gesture.get().is_none()
            && !ui.native_size_move.get()
        {
            ui.telemetry.trace(
                "remote_window_mode_applied",
                json!({"mode":info.mode,
                "applied_layout_generation":info.applied_layout_generation}),
            );
            clear_preedit(hwnd, ui, true);
            cancel_capture(hwnd, ui, true);
            let cmd = match info.mode {
                WindowMode::Normal => SW_SHOWNORMAL,
                WindowMode::Maximized => SW_MAXIMIZE,
                WindowMode::Minimized => SW_MINIMIZE,
            };
            let _ = ShowWindow(hwnd, cmd);
            // WM_SIZE can be suppressed by Windows for an unchanged client rectangle.
            publish_viewport(hwnd, ui);
        }
    }
}

unsafe fn remote_point(hwnd: HWND, ui: &Ui, x: i32, y: i32) -> Option<(u32, u32, FrameIdentity)> {
    let enabled = if let Some(id) = ui.surface_id {
        ui.scene
            .lock()
            .unwrap()
            .roster
            .iter()
            .any(|s| s.key.id == id && s.enabled)
    } else {
        ui.shared
            .lock()
            .unwrap()
            .window
            .as_ref()
            .is_none_or(|w| w.enabled)
    };
    if !enabled {
        return None;
    }
    let frame = ui.current()?;
    let mut rect = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rect).ok()?;
    }
    let view = ui.image_view(
        rect.right,
        rect.bottom,
        frame.response.width,
        frame.response.height,
    )?;
    let (x, y) = map_point(view, x, y, frame.response.width, frame.response.height)?;
    Some((x, y, frame.identity()))
}

unsafe fn captured_point(
    hwnd: HWND,
    ui: &Ui,
    identity: FrameIdentity,
    x: i32,
    y: i32,
) -> Option<(u32, u32)> {
    let frame = ui.current().filter(|frame| frame.identity() == identity)?;
    let mut rect = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rect).ok()?;
    }
    let view = ui.image_view(
        rect.right,
        rect.bottom,
        frame.response.width,
        frame.response.height,
    )?;
    map_clamped_point(view, x, y, identity.width, identity.height)
}

unsafe fn is_family_carrier(hwnd: HWND, ui: &Ui) -> bool {
    unsafe {
        if hwnd.0.is_null() || GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId() {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class);
        if String::from_utf16_lossy(&class[..n.max(0) as usize]) != "AnyRemoteAppClient" {
            return false;
        }
        let other = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Ui;
        !other.is_null() && Arc::ptr_eq(&(*other).events, &ui.events)
    }
}

unsafe fn cancel_capture(hwnd: HWND, ui: &Ui, force: bool) {
    if ui.gesture.get().is_some_and(|g| g.native) {
        if !force {
            return;
        }
        ui.drag_cancelled.set(true);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
        }
    }
    ui.gesture.set(None);
    ui.mouse_buttons.set(Default::default());
    // Clear first: ReleaseCapture can synchronously reenter WM_CAPTURECHANGED.
    let identity = ui.mouse_down.take().or_else(|| {
        force.then(|| {
            ui.current()
                .map(|frame| frame.identity())
                .unwrap_or(FrameIdentity {
                    surface: None,
                    width: 0,
                    height: 0,
                    pid: 0,
                    hwnd: 0,
                    geometry_generation: 0,
                })
        })
    });
    if let Some(identity) = identity {
        ui.queue(InputEvent::CancelPointer, identity);
    }
    unsafe {
        // The native move/size loop also owns mouse capture. A layout change
        // during drag-to-restore must release remote input without cancelling
        // Windows' local drag. WM_CANCELMODE handles an explicit cancellation.
        if GetCapture() == hwnd && !ui.native_size_move.get() {
            let _ = ReleaseCapture();
        }
    }
}

unsafe fn sync_pointer_window(hwnd: HWND, ui: &Ui) {
    if ui.surface_id.is_some() {
        return;
    }
    unsafe {
        let Some(mut gesture) = ui.gesture.get() else {
            return;
        };
        let remote = ui.shared.lock().unwrap().pointer_state;
        if remote.gesture_id != gesture.id {
            return;
        }
        if gesture.native {
            if !ui.shared.lock().unwrap().connected {
                ui.drag_cancelled.set(true);
                let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            }
            return;
        }
        if let Some(hit) = remote.system_hit
            && remote.held
            && ui.mouse_buttons.get().bits() == remote_wire::MouseButton::Left.bit()
            && ui.mouse_down.get().is_some()
            && GetAsyncKeyState(1) < 0
            && GetCapture() == hwnd
            && GetForegroundWindow() == hwnd
        {
            let Ok(hook) = SetWindowsHookExW(
                WH_KEYBOARD,
                Some(drag_keyboard_hook),
                None,
                GetCurrentThreadId(),
            ) else {
                ui.telemetry.trace(
                    "local_window_drag_unavailable",
                    json!({"reason":"keyboard hook installation failed"}),
                );
                cancel_capture(hwnd, ui, true);
                return;
            };
            let mut cursor = POINT::default();
            if GetCursorPos(&mut cursor).is_err() {
                let _ = UnhookWindowsHookEx(hook);
                return;
            }
            // Do not accumulate coordinates from either moving window.
            let x = gesture.window[0] + cursor.x - gesture.screen[0];
            let y = gesture.window[1] + cursor.y - gesture.screen[1];
            if hit == HTCAPTION as i32 && !IsZoomed(hwnd).as_bool() {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            gesture.native = true;
            ui.gesture.set(Some(gesture));
            ui.drag_cancelled.set(false);
            ui.events.lock().unwrap().latest_move = None;
            ui.events
                .lock()
                .unwrap()
                .reset_keyboard("local window move owns the keyboard");
            // Ownership transfers now. Finish the remote native loop before
            // the local loop begins, so a stationary local drag never leaves a
            // remote button held or needs periodic liveness messages.
            if let Some(identity) = ui.mouse_down.take() {
                ui.mouse_buttons.set(Default::default());
                ui.queue(
                    InputEvent::PointerFinish {
                        gesture_id: gesture.id,
                        cancel: false,
                    },
                    identity,
                );
            }
            let _ = ReleaseCapture();
            NATIVE_DRAG_UI.set(ui as *const Ui);
            ui.telemetry.trace(
                "local_window_drag_started",
                json!({"gesture_id":gesture.id,"hit":hit,"remote_offset":remote.offset}),
            );
            DefWindowProcW(
                hwnd,
                WM_NCLBUTTONDOWN,
                WPARAM(hit as usize),
                LPARAM(((cursor.x as u16 as u32) | ((cursor.y as u16 as u32) << 16)) as isize),
            );
            let _ = UnhookWindowsHookEx(hook);
            NATIVE_DRAG_UI.set(std::ptr::null());
            let cancelled = ui.drag_cancelled.get();
            if cancelled && IsWindow(Some(hwnd)).as_bool() {
                let r = gesture.window;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r[0],
                    r[1],
                    r[2] - r[0],
                    r[3] - r[1],
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(identity) = ui.mouse_down.take() {
                ui.queue(
                    InputEvent::PointerFinish {
                        gesture_id: gesture.id,
                        cancel: cancelled,
                    },
                    identity,
                );
            }
            ui.gesture.set(None);
            ui.telemetry.trace(
                "local_window_drag_ended",
                json!({"gesture_id":gesture.id,"cancelled":cancelled}),
            );
            if IsWindow(Some(hwnd)).as_bool() {
                publish_viewport(hwnd, ui);
            }
        } else if remote.system_hit.is_none()
            && remote.offset != gesture.offset
            && ui
                .shared
                .lock()
                .unwrap()
                .window
                .as_ref()
                .is_none_or(|info| info.mode == local_window_mode(hwnd))
        {
            // An APP-managed move keeps receiving raw motion. Mirror only actual
            // translations; no guessed title region or client-side capture takeover.
            gesture.offset = remote.offset;
            ui.gesture.set(Some(gesture));
            let x =
                gesture.window[0] + (f64::from(remote.offset[0]) / gesture.scale[0]).round() as i32;
            let y =
                gesture.window[1] + (f64::from(remote.offset[1]) / gesture.scale[1]).round() as i32;
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            ui.telemetry.trace(
                "app_window_translation",
                json!({"gesture_id":gesture.id,"remote_offset":remote.offset,"local_origin":[x,y]}),
            );
        }
        // A completed click used to remain in `gesture` indefinitely, blocking
        // remote maximize/minimize until an unrelated focus/capture event.
        // Retain it only through the final remote translation acknowledgement.
        if !remote.held && ui.mouse_down.get().is_none() {
            ui.gesture.set(None);
        }
    }
}

unsafe fn invalidate_changed_content(hwnd: HWND, ui: &Ui) {
    let next = PaintSnapshot::new(&ui.shared.lock().unwrap());
    let last = ui.last_paint.borrow();
    if last.as_ref() == Some(&next) {
        return;
    }
    // Auxiliary carriers have no status strip. Input acknowledgements and
    // geometry-only updates must not copy/present their entire BGRA image.
    if ui.surface_id.is_some() && last.as_ref().is_some_and(|last| last.image == next.image) {
        return;
    }
    unsafe {
        if last.as_ref().is_some_and(|last| last.image == next.image) {
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                rect.top = (rect.bottom - ui.strip_height()).max(0);
                let _ = InvalidateRect(Some(hwnd), Some(&rect), false);
            }
        } else {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

unsafe fn update_cursor(hwnd: HWND, ui: &Ui) {
    unsafe {
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_err() || !ScreenToClient(hwnd, &mut point).as_bool() {
            return;
        }
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err()
            || point.x < client.left
            || point.y < client.top
            || point.x >= client.right
            || point.y >= client.bottom
        {
            // Nonclient borders keep the system's resize/move cursor.
            return;
        }
        // Do not replace another application's pointer when a metadata notification arrives in background.
        let mut screen = POINT::default();
        if GetCursorPos(&mut screen).is_err() || WindowFromPoint(screen) != hwnd {
            return;
        }
        let shape = if remote_point(hwnd, ui, point.x, point.y).is_some() {
            ui.shared
                .lock()
                .unwrap()
                .cursor
                .map(|c| c.shape)
                .unwrap_or(CursorShape::Arrow)
        } else {
            CursorShape::Arrow
        };
        let resource = match shape {
            CursorShape::Arrow | CursorShape::Custom => IDC_ARROW,
            CursorShape::IBeam => IDC_IBEAM,
            CursorShape::Hand => IDC_HAND,
            CursorShape::SizeAll => IDC_SIZEALL,
            CursorShape::SizeNs => IDC_SIZENS,
            CursorShape::SizeWe => IDC_SIZEWE,
            CursorShape::SizeNwSe => IDC_SIZENWSE,
            CursorShape::SizeNeSw => IDC_SIZENESW,
            CursorShape::Wait => IDC_WAIT,
            CursorShape::AppStarting => IDC_APPSTARTING,
            CursorShape::No => IDC_NO,
        };
        if let Ok(cursor) = LoadCursorW(None, resource) {
            SetCursor(Some(cursor));
        }
    }
}

struct OverlayPlacement {
    anchor: [i32; 4],
    anchor_source: &'static str,
    clip: RECT,
    style: ime_composition::FontStyle,
}

unsafe fn overlay_placement(hwnd: HWND, ui: &Ui) -> Option<OverlayPlacement> {
    let frame = ui.current()?;
    let mut client = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut client).ok()?;
    }
    let view = ui.image_view(
        client.right,
        client.bottom,
        frame.response.width,
        frame.response.height,
    )?;
    let (caret, remote_style) = {
        let state = ui.shared.lock().unwrap();
        (state.caret, state.text_style.clone())
    };
    // Retain the last known insertion point only while metadata is unknown.
    // Fresh remote carets still win, including after a partial IME commit that
    // starts another segment without WM_IME_ENDCOMPOSITION.
    let caret = if ui.composing.get() {
        let captured = caret.or(ui.composition_caret.get());
        ui.composition_caret.set(captured);
        captured
    } else {
        caret
    };
    let anchor_source = if caret.is_some() {
        "remote_caret"
    } else {
        "fallback_no_caret"
    };
    // A click in blank textarea space need not move its insertion point there.
    // Missing caret data must never be replaced by the mouse click position.
    let caret = caret.unwrap_or(CaretRect {
        x: 8,
        y: 8,
        width: 1,
        height: 20,
    });
    let anchor = map_remote_rect(view, caret, frame.response.width, frame.response.height)?;
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let style = ime_composition::FontStyle::resolve(
        remote_style.as_ref(),
        view.height as f32 / frame.response.height as f32,
        (16 * dpi / 96) as i32,
    );
    let style = if ui.composing.get() {
        let mut captured = ui.composition_font.borrow_mut();
        if remote_style.is_some() {
            *captured = Some(style.clone());
        }
        // A metadata refresh must not briefly replace a known font with the
        // fallback font and move the preedit caret/candidate exclusion area.
        captured.clone().unwrap_or(style)
    } else {
        style
    };
    Some(OverlayPlacement {
        anchor,
        anchor_source,
        style,
        clip: RECT {
            left: view.x,
            top: view.y,
            right: view.x + view.width,
            bottom: view.y + view.height,
        },
    })
}

unsafe fn invalidate_preedit(hwnd: HWND, ui: &Ui) {
    ui.last_paint.replace(None);
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn clear_preedit(hwnd: HWND, ui: &Ui, cancel_system: bool) {
    let abort = ui.remote_ime.borrow_mut().end();
    if let Some(operation) = abort
        && let Some(identity) = ui.ime_target.get()
    {
        let mut queue = ui.events.lock().unwrap();
        let input = QueuedInput {
            event: InputEvent::Ime { operation },
            identity,
            created: Instant::now(),
        };
        if !queue.push(input.clone()) {
            // Reserve cancellation even when updates have filled the queue.
            // Reset drops unsent IME edits and releases remote keyboard ownership.
            queue.reset_keyboard("IME cancellation reserved queue capacity");
            queue.ordered.clear();
            queue.ordered.push_back(input);
        }
    }
    ui.composing.set(false);
    ui.ime_target.set(None);
    ui.composition_caret.set(None);
    ui.composition_font.borrow_mut().take();
    ui.preedit.replace(ime_composition::Composition::default());
    if cancel_system {
        ui.ime_accepting.set(false);
        ui.ime_echo.borrow_mut().new_key();
    }
    {
        let mut state = ui.shared.lock().unwrap();
        state.ime_composing = false;
        state.ime_remote_rendering = false;
        state.preedit_units = 0;
    }
    unsafe {
        invalidate_preedit(hwnd, ui);
    }
    if cancel_system && !ui.ime_canceling.replace(true) {
        unsafe {
            let context = ImmGetContext(hwnd);
            if !context.0.is_null() {
                let _ = ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                let _ = ImmReleaseContext(hwnd, context);
            }
        }
        ui.ime_canceling.set(false);
    }
}

unsafe fn update_ime_position(hwnd: HWND, ui: &Ui, force: bool) {
    let Some(placement) = (unsafe { overlay_placement(hwnd, ui) }) else {
        return;
    };
    let mut anchor = placement.anchor;
    let font_changed = ui.ime_font.borrow().as_ref() != Some(&placement.style);
    if font_changed {
        ui.ime_font.replace(Some(placement.style.clone()));
        unsafe {
            invalidate_preedit(hwnd, ui);
        }
    }
    let mut font_info = json!({"requested_family":placement.style.family,"em_height_px":placement.style.em_pixels,
        "weight":placement.style.weight,"italic":placement.style.italic,"approximate":placement.style.approximate,
        "baseline":"estimated from local font ascent; remote baseline unavailable"});
    if !font_changed {
        let state = ui.shared.lock().unwrap();
        for key in ["imm_font_applied", "imm_logfont"] {
            if let Some(value) = state.ime_font_status.get(key) {
                font_info[key] = value.clone();
            }
        }
    }
    if !ui.remote_ime.borrow().remote && !ui.preedit.borrow().text.is_empty() {
        unsafe {
            let dc = GetDC(Some(hwnd));
            if !dc.0.is_null() {
                let layout = ime_composition::measure(
                    dc,
                    &placement.style,
                    &ui.preedit.borrow(),
                    placement.anchor,
                    placement.clip,
                );
                let _ = ReleaseDC(Some(hwnd), dc);
                if let Ok(layout) = layout {
                    if let Some(caret) = layout.caret {
                        anchor = caret;
                    }
                    font_info["actual_family"] = json!(layout.actual_font);
                    font_info["font_substituted"] = json!(layout.font_substituted);
                    font_info["approximate"] =
                        json!(placement.style.approximate || layout.font_substituted);
                    font_info["ascent_px"] = json!(layout.ascent);
                }
            }
        }
    }
    ui.shared.lock().unwrap().ime_font_status = font_info;
    if !force && !font_changed && ui.ime_position.get() == Some(anchor) {
        return;
    }
    // Cache before IMM calls, which can synchronously notify this window again.
    ui.ime_position.set(Some(anchor));
    {
        let mut state = ui.shared.lock().unwrap();
        state.ime_anchor = Some(anchor);
        state.ime_anchor_source = placement.anchor_source;
    }
    unsafe {
        let context = ImmGetContext(hwnd);
        if context.0.is_null() {
            return;
        }
        if force || font_changed {
            let applied = ImmSetCompositionFontW(context, &placement.style.logfont()).as_bool();
            let mut readback = placement.style.logfont();
            let read_back = ImmGetCompositionFontW(context, &mut readback).as_bool();
            let mut state = ui.shared.lock().unwrap();
            state.ime_font_status["imm_font_applied"] = json!(applied);
            state.ime_font_status["imm_logfont"] = if read_back {
                json!({"family":String::from_utf16_lossy(&readback.lfFaceName).trim_end_matches('\0'),
                    "height":readback.lfHeight,"weight":readback.lfWeight,"italic":readback.lfItalic!=0})
            } else {
                serde_json::Value::Null
            };
        }
        let position = POINT {
            x: anchor[0],
            y: anchor[1],
        };
        let _ = ImmSetCompositionWindow(
            context,
            &COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: position,
                ..Default::default()
            },
        );
        for index in 0..4 {
            let _ = ImmSetCandidateWindow(
                context,
                &CANDIDATEFORM {
                    dwIndex: index,
                    dwStyle: CFS_EXCLUDE,
                    ptCurrentPos: position,
                    rcArea: RECT {
                        left: anchor[0],
                        top: anchor[1],
                        right: anchor[2],
                        bottom: anchor[3],
                    },
                },
            );
        }
        let _ = ImmReleaseContext(hwnd, context);
    }
}

unsafe fn read_ime_result(hwnd: HWND) -> Result<Vec<u16>> {
    unsafe {
        let context = ImmGetContext(hwnd);
        ensure!(!context.0.is_null(), "IME input context unavailable");
        let result = (|| -> Result<Vec<u16>> {
            let bytes = ImmGetCompositionStringW(context, GCS_RESULTSTR, None, 0);
            ensure!(
                bytes >= 0 && bytes % 2 == 0 && bytes as usize <= MAX_QUEUED_INPUTS * 2,
                "IME result has invalid or excessive byte length: {bytes}"
            );
            let mut text = vec![0_u16; bytes as usize / 2];
            if bytes > 0 {
                let read = ImmGetCompositionStringW(
                    context,
                    GCS_RESULTSTR,
                    Some(text.as_mut_ptr().cast()),
                    bytes as u32,
                );
                ensure!(read == bytes, "IME result changed during retrieval");
            }
            ensure!(
                text.iter().all(|unit| forwarded_text(usize::from(*unit))),
                "IME result contains unsupported control characters"
            );
            Ok(text)
        })();
        let _ = ImmReleaseContext(hwnd, context);
        result
    }
}

unsafe fn has_ime_composition(hwnd: HWND, ui: &Ui) -> bool {
    if ui.composing.get() {
        return true;
    }
    unsafe {
        let context = ImmGetContext(hwnd);
        if context.0.is_null() {
            return false;
        }
        let bytes = ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0);
        let _ = ImmReleaseContext(hwnd, context);
        bytes > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyRoute {
    LocalIme(client_keyboard::RawKey),
    Raw(client_keyboard::RawKey),
}

impl KeyRoute {
    fn translate(&self) -> bool {
        matches!(self, Self::LocalIme(_))
    }
    fn key(&self) -> client_keyboard::RawKey {
        match self {
            Self::LocalIme(key) | Self::Raw(key) => *key,
        }
    }
}

fn key_route(message: u32, key: u16, flags: isize, composing: bool) -> KeyRoute {
    let raw = client_keyboard::RawKey::from_message(message, key, flags);
    // Conversion and mode keys belong to the client's IME even before its first
    // composition. Forwarding IME_ON / Hangul / Convert to the remote APP leaves
    // Japanese and Korean input modes unable to start locally.
    if composing || matches!(key, 0x15..=0x1a | 0x1c..=0x1f | 0xe5 | 0xe7 | 0xf0..=0xf5) {
        KeyRoute::LocalIme(raw)
    } else {
        KeyRoute::Raw(raw)
    }
}

fn begin_local_keyboard(ui: &Ui) {
    if !ui.local_keyboard.replace(true) {
        ui.events
            .lock()
            .unwrap()
            .reset_keyboard("local IME owns keyboard input");
    }
}

fn forwarded_text(value: usize) -> bool {
    (0x20..=0xffff).contains(&value) && value != 0x7f
}

fn mouse_button(message: u32, wparam: WPARAM) -> remote_wire::MouseButton {
    use remote_wire::MouseButton::*;
    match message {
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK => Right,
        WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => Middle,
        WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK => {
            if (wparam.0 >> 16) as u16 == 1 {
                X1
            } else {
                X2
            }
        }
        _ => Left,
    }
}

unsafe fn sync_auxiliary_windows(root: HWND, ui: &Ui) -> Result<()> {
    unsafe {
        let (roster, states) = {
            let scene = ui.scene.lock().unwrap();
            (scene.roster.clone(), scene.states.clone())
        };
        let frame = ui.current();
        let mut children = ui.children.borrow_mut();
        children.retain(|child| {
            let live = frame.is_some()
                && roster
                    .iter()
                    .any(|info| Some(info.key.id) == child.ui.surface_id);
            if !live {
                let _ = DestroyWindow(child.hwnd);
            }
            live
        });
        let Some(frame) = frame else { return Ok(()) };
        let mut client = RECT::default();
        GetClientRect(root, &mut client)?;
        let Some(view) = ui.image_view(
            client.right,
            client.bottom,
            frame.response.width,
            frame.response.height,
        ) else {
            return Ok(());
        };
        let mut origin = POINT::default();
        ensure!(
            ClientToScreen(root, &mut origin).as_bool(),
            "read main client origin"
        );
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            GetMonitorInfoW(
                MonitorFromWindow(root, MONITOR_DEFAULTTONEAREST),
                &mut monitor
            )
            .as_bool(),
            "read client work area"
        );
        let work = monitor.rcWork;
        let foreground = GetForegroundWindow();
        let local_active = foreground == root || children.iter().any(|c| c.hwnd == foreground);
        // Create back-to-front, then reconcile the whole family's Z order once.
        // Raising each carrier on every metadata update briefly reverses overlaps
        // and can produce mouse-enter/leave feedback even with a stationary mouse.
        let mut desired_order = Vec::new();
        for info in roster.iter().rev() {
            let Some(state) = states.get(&info.key.id) else {
                continue;
            };
            // Placement is not gated by image arrival. Keep the last pixels
            // during reflow; input still requires usable_frame's geometry barrier.
            if state.lock().unwrap().frame.is_none() {
                continue;
            }
            let [x, y, right, bottom] = anyremote_probe::surface_model::local_rect(
                info,
                &roster,
                [
                    origin.x + view.x,
                    origin.y + view.y,
                    origin.x + view.x + view.width,
                    origin.y + view.y + view.height,
                ],
                [frame.response.width, frame.response.height],
                [work.left, work.top, work.right, work.bottom],
            );
            let w = right - x;
            let h = bottom - y;
            let index = if let Some(index) = children
                .iter()
                .position(|c| c.ui.surface_id == Some(info.key.id))
            {
                index
            } else {
                let mut child = ui.auxiliary(info.key.id, info.no_activate, state.clone());
                let title: Vec<_> = format!("AnyRemote - {}", info.title)
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW
                        | WS_EX_LAYERED
                        | if info.no_activate {
                            WS_EX_NOACTIVATE
                        } else {
                            WINDOW_EX_STYLE(0)
                        },
                    w!("AnyRemoteAppClient"),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP,
                    x,
                    y,
                    w,
                    h,
                    Some(root),
                    None,
                    Some(HINSTANCE(GetModuleHandleW(None)?.0)),
                    Some((&mut *child as *mut Ui).cast()),
                )?;
                children.push(AuxiliaryWindow { hwnd, ui: child });
                children.len() - 1
            };
            let child = &children[index];
            child.ui.passive.set(info.no_activate);
            let mut old = RECT::default();
            GetWindowRect(child.hwnd, &mut old)?;
            let same = old.left == x
                && old.top == y
                && old.right - old.left == w
                && old.bottom - old.top == h;
            // Stable metadata must not cause even a no-op window placement.
            // Creation/geometry/visibility and stacking are separate operations.
            if !same || !IsWindowVisible(child.hwnd).as_bool() {
                SetWindowPos(
                    child.hwnd,
                    None,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER | SWP_NOZORDER,
                )?;
            }
            desired_order.push(child.hwnd);
            SendMessageW(child.hwnd, WM_APP_UPDATE, Some(WPARAM(0)), Some(LPARAM(0)));
            if info.focused
                && !info.no_activate
                && local_active
                && GetForegroundWindow() != child.hwnd
            {
                let _ = SetForegroundWindow(child.hwnd);
                let _ = SetFocus(Some(child.hwnd));
            }
        }
        desired_order.reverse();
        reconcile_auxiliary_order(&desired_order, local_active)?;
        Ok(())
    }
}

/// Match front-to-back order without transiently raising every popup. Never
/// reorder a background application above another local application.
unsafe fn reconcile_auxiliary_order(desired: &[HWND], local_active: bool) -> Result<bool> {
    unsafe {
        if !local_active || desired.len() < 2 {
            return Ok(false);
        }
        let mut actual = Vec::new();
        let mut current = GetTopWindow(None).unwrap_or_default();
        // A bounded native walk also avoids looping if windows change meanwhile.
        for _ in 0..8192 {
            if current.0.is_null() {
                break;
            }
            if desired.contains(&current) {
                actual.push(current);
            }
            current = GetWindow(current, GW_HWNDNEXT).unwrap_or_default();
        }
        if actual == desired {
            return Ok(false);
        }
        ensure!(
            actual.len() == desired.len(),
            "auxiliary window disappeared during stacking"
        );
        let mut batch = BeginDeferWindowPos(desired.len() as i32)?;
        let mut previous = HWND_TOP;
        for &hwnd in desired {
            batch = DeferWindowPos(
                batch,
                hwnd,
                Some(previous),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )?;
            previous = hwnd;
        }
        EndDeferWindowPos(batch)?;
        Ok(true)
    }
}

unsafe fn paint_layered(hwnd: HWND, ui: &Ui, size: [i32; 2]) -> Result<()> {
    let paint_started_us = ui.telemetry.now_us();
    let (frame, snapshot) = {
        let state = ui.shared.lock().unwrap();
        (state.frame.clone(), PaintSnapshot::new(&state))
    };
    let Some(frame) = frame else {
        return Ok(());
    };
    let mut buffer = ui.layered_buffer.borrow_mut();
    if buffer.as_ref().is_none_or(|b| b.size != size) {
        *buffer = Some(paint_buffer::LayeredBuffer::new(size)?);
    }
    let buffer = buffer.as_mut().unwrap();
    buffer.update(
        &frame.bgra.read()?,
        [frame.response.width, frame.response.height],
    )?;
    if ui.composing.get()
        && !ui.remote_ime.borrow().remote
        && !ui.preedit.borrow().text.is_empty()
        && let Some(placement) = unsafe { overlay_placement(hwnd, ui) }
    {
        buffer.draw_opaque(|dc| unsafe {
            ime_composition::render(
                dc,
                &placement.style,
                &ui.preedit.borrow(),
                placement.anchor,
                placement.clip,
            )
            .map(|layout| layout.bounds)
        })?;
    }
    buffer.present(hwnd)?;
    let completed = ui.telemetry.now_us();
    ui.telemetry.trace(
        "frame_painted",
        json!({"t_us":completed,"paint_started_us":paint_started_us,
        "paint_duration_us":completed-paint_started_us,"frame_id":frame.response.frame_id,
        "surface":frame.response.surface,"alpha":true,"source_pid":frame.response.source_pid,
        "source_hwnd":frame.response.source_hwnd,"geometry":frame.response.geometry}),
    );
    ui.last_paint.replace(Some(snapshot));
    Ok(())
}

unsafe fn paint(hwnd: HWND, ui: &Ui) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let _target = BeginPaint(hwnd, &mut ps);
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        if rect.right <= 0 || rect.bottom <= 0 {
            let _ = EndPaint(hwnd, &ps);
            return;
        }
        if ui.surface_id.is_some() {
            let result = paint_layered(hwnd, ui, [rect.right, rect.bottom]);
            let _ = EndPaint(hwnd, &ps);
            if let Err(error) = result {
                ui.shared.lock().unwrap().message = format!("Popup display: {error:#}");
                ui.telemetry
                    .trace("surface_paint_error", json!({"error":format!("{error:#}")}));
            } else {
                invalidate_changed_content(hwnd, ui);
            }
            return;
        }
        let paint_started_us = ui.telemetry.now_us();
        let mut buffer = ui.paint_buffer.borrow_mut();
        if buffer
            .as_ref()
            .is_none_or(|b| b.size != [rect.right, rect.bottom])
        {
            match paint_buffer::LayeredBuffer::new([rect.right, rect.bottom]) {
                Ok(new) => *buffer = Some(new),
                Err(error) => {
                    let _ = EndPaint(hwnd, &ps);
                    ui.shared.lock().unwrap().message = format!("Display buffer: {error:#}");
                    return;
                }
            }
        }
        let pixels = buffer.as_mut().unwrap();
        let dc = pixels.dc;
        let (frame, summary, message, connected, snapshot, video_label) = {
            let state = ui.shared.lock().unwrap();
            let latency = state.input_rtt_ms.unwrap_or_default();
            (
                state.frame.clone(),
                state.audio.label(),
                format!(
                    "{}  RTT: {:.0} ms  Frames: {}  Input: {}  {}",
                    state.frame_latency_label(),
                    latency,
                    state.received,
                    state.accepted,
                    paint_status(&state)
                ),
                state.connected,
                PaintSnapshot::new(&state),
                state.video_label.clone(),
            )
        };
        let gpu_paint = frame
            .as_ref()
            .is_some_and(|f| matches!(f.bgra, anyremote_probe::gpu_video::Pixels::Gpu(_)))
            && !(ui.composing.get()
                && !ui.remote_ime.borrow().remote
                && !ui.preedit.borrow().text.is_empty());
        if gpu_paint {
            pixels.fill_rows([0x23, 0x1b, 0x18, 255], rect.bottom - ui.strip_height());
        } else {
            pixels.fill([0x23, 0x1b, 0x18, 255]);
        }
        let painted_frame = frame.clone();
        if let Some(frame) = frame
            && let Some(view) = ui.image_view(
                rect.right,
                rect.bottom,
                frame.response.width,
                frame.response.height,
            )
        {
            if !gpu_paint {
                let result = frame.bgra.read().and_then(|bytes| {
                    pixels.image(
                        &bytes,
                        [frame.response.width, frame.response.height],
                        [view.x, view.y, view.width, view.height],
                    )
                });
                if let Err(e) = result {
                    ui.shared.lock().unwrap().message = format!("Image placement: {e:#}");
                }
            }
            if ui.composing.get()
                && !ui.remote_ime.borrow().remote
                && !ui.preedit.borrow().text.is_empty()
                && let Some(placement) = overlay_placement(hwnd, ui)
            {
                match ime_composition::render(
                    dc,
                    &placement.style,
                    &ui.preedit.borrow(),
                    placement.anchor,
                    placement.clip,
                ) {
                    Ok(layout) => pixels.opaque(layout.bounds),
                    Err(error) => {
                        ui.shared.lock().unwrap().ime_font_status["render_error"] =
                            json!(format!("{error:#}"))
                    }
                }
            }
        }
        if ui.surface_id.is_none() {
            let status_style =
                ime_composition::FontStyle::resolve(None, 1.0, scale_dip(14, ui.dpi.get()));
            let status_font = CreateFontIndirectW(&status_style.logfont());
            let original_font = if status_font.0.is_null() {
                None
            } else {
                Some(SelectObject(dc, status_font.into()))
            };
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(
                dc,
                COLORREF(if connected { 0x00e8e8e8 } else { 0x0099bbff }),
            );
            let summary: Vec<_> = summary.encode_utf16().collect();
            let message: Vec<_> = message.encode_utf16().collect();
            let video_label: Vec<_> = video_label.encode_utf16().collect();
            let _ = TextOutW(
                dc,
                scale_dip(10, ui.dpi.get()),
                (rect.bottom - ui.strip_height() + scale_dip(7, ui.dpi.get())).max(0),
                &video_label,
            );
            let _ = TextOutW(
                dc,
                scale_dip(10, ui.dpi.get()),
                (rect.bottom - ui.strip_height() + scale_dip(31, ui.dpi.get())).max(0),
                &summary,
            );
            let _ = TextOutW(
                dc,
                scale_dip(10, ui.dpi.get()),
                (rect.bottom - ui.strip_height() + scale_dip(53, ui.dpi.get())).max(0),
                &message,
            );
            let button = frame_button(rect, ui.dpi.get());
            let transfer = exchange_button(rect, ui.dpi.get());
            let brush = CreateSolidBrush(COLORREF(0x004b4540));
            FillRect(dc, &transfer, brush);
            let _ = DeleteObject(brush.into());
            let _ = TextOutW(
                dc,
                transfer.left + scale_dip(8, ui.dpi.get()),
                transfer.top + scale_dip(3, ui.dpi.get()),
                &"Transfer".encode_utf16().collect::<Vec<_>>(),
            );
            let brush = CreateSolidBrush(COLORREF(0x004b4540));
            FillRect(dc, &button, brush);
            let _ = DeleteObject(brush.into());
            SetTextColor(dc, COLORREF(0x00ffffff));
            let label: Vec<u16> = if ui.frame_hidden.get() {
                "Show frame"
            } else {
                "Hide frame"
            }
            .encode_utf16()
            .collect();
            let _ = TextOutW(
                dc,
                button.left + scale_dip(8, ui.dpi.get()),
                button.top + scale_dip(3, ui.dpi.get()),
                &label,
            );
            let button = codec_button(rect, ui.dpi.get());
            let brush = CreateSolidBrush(COLORREF(0x004b4540));
            FillRect(dc, &button, brush);
            let _ = DeleteObject(brush.into());
            let label: Vec<u16> = ui
                .shared
                .lock()
                .unwrap()
                .audio
                .profile_label()
                .encode_utf16()
                .collect();
            let _ = TextOutW(
                dc,
                button.left + scale_dip(8, ui.dpi.get()),
                button.top + scale_dip(3, ui.dpi.get()),
                &label,
            );
            let button = audio_button(rect, ui.dpi.get());
            let brush = CreateSolidBrush(COLORREF(0x004b4540));
            FillRect(dc, &button, brush);
            let _ = DeleteObject(brush.into());
            let label: Vec<u16> = if ui.shared.lock().unwrap().audio.muted() {
                "Unmute"
            } else {
                "Mute"
            }
            .encode_utf16()
            .collect();
            let _ = TextOutW(
                dc,
                button.left + scale_dip(8, ui.dpi.get()),
                button.top + scale_dip(3, ui.dpi.get()),
                &label,
            );
            let button = microphone_button(rect, ui.dpi.get());
            let brush = CreateSolidBrush(COLORREF(0x004b4540));
            FillRect(dc, &button, brush);
            let _ = DeleteObject(brush.into());
            let label: Vec<u16> = ui
                .shared
                .lock()
                .unwrap()
                .microphone
                .label()
                .encode_utf16()
                .collect();
            let _ = TextOutW(
                dc,
                button.left + scale_dip(5, ui.dpi.get()),
                button.top + scale_dip(3, ui.dpi.get()),
                &label,
            );
            if let Some(font) = original_font {
                let _ = SelectObject(dc, font);
            }
            if !status_font.0.is_null() {
                let _ = DeleteObject(status_font.into());
            }
        }
        pixels.opaque([0, rect.bottom - ui.strip_height(), rect.right, rect.bottom]);
        let copied = (|| -> Result<()> {
            let mut compositor = ui.compositor.borrow_mut();
            if gpu_paint
                && let Some(frame) = &painted_frame
                && let anyremote_probe::gpu_video::Pixels::Gpu(image) = &frame.bgra
                && let Some(view) = ui.image_view(
                    rect.right,
                    rect.bottom,
                    frame.response.width,
                    frame.response.height,
                )
            {
                if compositor.as_ref().is_none_or(|c| !c.uses(image)) {
                    *compositor = None;
                    *compositor = Some(client_compositor::Compositor::with_device(
                        hwnd,
                        pixels.size,
                        image.device.clone(),
                    )?);
                }
                let strip_y = (rect.bottom - ui.strip_height()).max(0);
                let offset = strip_y as usize * rect.right as usize * 4;
                return compositor.as_mut().unwrap().present_gpu(
                    image,
                    pixels.size,
                    [view.x, view.y, view.width, view.height],
                    strip_y,
                    &pixels.pixels()[offset..],
                );
            }
            if compositor.is_none() {
                *compositor = Some(client_compositor::Compositor::new(hwnd, pixels.size)?);
            }
            let result = compositor
                .as_mut()
                .unwrap()
                .present(pixels.pixels(), pixels.size);
            if result.as_ref().is_err_and(client_compositor::device_lost) {
                // Display/RDP transitions may replace the graphics device. Rebuild
                // once for this image; never start a timer or a repaint retry loop.
                *compositor = None;
                *compositor = Some(client_compositor::Compositor::new(hwnd, pixels.size)?);
                ui.telemetry
                    .trace("composition_device_recreated", json!({}));
                return compositor
                    .as_mut()
                    .unwrap()
                    .present(pixels.pixels(), pixels.size);
            }
            result
        })();
        let paint_completed_us = ui.telemetry.now_us();
        drop(buffer);
        let _ = EndPaint(hwnd, &ps);
        if copied.is_ok() {
            if let Some(frame) = painted_frame {
                let submission_latency = {
                    let mut state = ui.shared.lock().unwrap();
                    state.record_submission(&frame, paint_completed_us);
                    ui.telemetry.status(&state, true);
                    state.submission_latency.clone()
                };
                let shared = ui.shared.clone();
                let telemetry = ui.telemetry.clone();
                let window = hwnd.0 as usize;
                let sink = Arc::new(
                    move |feedback: anyremote_probe::presentation_feedback::Feedback| {
                        let mut state = shared.lock().unwrap();
                        let previous = (
                            state.frame_latency.as_ref().map(|s| s.frame_id),
                            state.frame_latency_status.clone(),
                        );
                        state.display_feedback(feedback);
                        telemetry.status(&state, true);
                        telemetry.trace("display_feedback", json!({
                        "feedback":format!("{feedback:?}"), "frame_latency":state.frame_latency,
                        "status":state.frame_latency_status,
                    }));
                        if previous
                            != (
                                state.frame_latency.as_ref().map(|s| s.frame_id),
                                state.frame_latency_status.clone(),
                            )
                        {
                            let _ = PostMessageW(
                                Some(HWND(window as *mut _)),
                                WM_APP_DISPLAY_FEEDBACK,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    },
                );
                if let Some(compositor) = ui.compositor.borrow_mut().as_mut()
                    && let Err(error) = compositor.observe(
                        anyremote_probe::presentation_feedback::Submission {
                            frame_id: frame.response.frame_id,
                            source_us: frame
                                .response
                                .host_timing
                                .as_ref()
                                .and_then(|t| t.wgc_timestamp_us),
                            submit_us: paint_completed_us,
                        },
                        ui.telemetry.started,
                        sink,
                    )
                {
                    ui.telemetry.trace(
                        "display_feedback_error",
                        json!({"error":format!("{error:#}")}),
                    );
                }
                let diagnostic_id = ui.diagnostic_paint_id();
                let value = json!({"event":"frame_painted","t_us":paint_completed_us,"paint_started_us":paint_started_us,"paint_duration_us":paint_completed_us-paint_started_us,"frame_id":frame.response.frame_id,
                    "submission_latency":submission_latency,"seq":frame.response.seq,"frame_received_us":frame.received.saturating_duration_since(ui.telemetry.started).as_micros(),
                    "commit_id":diagnostic_id,"source_pid":frame.response.source_pid,"source_hwnd":frame.response.source_hwnd,"geometry":frame.response.geometry});
                let save = ui.telemetry.capture_paints && diagnostic_id.is_some();
                ui.telemetry.offer(DiagnosticRecord {
                    value,
                    frame: save.then_some(frame),
                });
            }
            ui.last_paint.replace(Some(snapshot));
            // Schedule a newer frame that arrived during this complete-image paint.
            invalidate_changed_content(hwnd, ui);
        } else if let Err(error) = copied {
            ui.shared.lock().unwrap().message = format!("Client composition: {error:#}");
            ui.telemetry
                .trace("composition_error", json!({"error":format!("{error:#}")}));
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Ui;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let ui = &*pointer;
        if message == WM_ACTIVATE {
            // Record native activation even when an attachment callback has
            // synchronously reentered this WndProc. This distinguishes actual
            // local focus changes from inactive pixels in the remote image.
            ui.telemetry.trace("local_window_activation", json!({
                "hwnd": hwnd.0 as usize,
                "active": wparam.0 & 0xffff != WA_INACTIVE as usize,
                "foreground": GetForegroundWindow().0 as usize,
                "other": lparam.0 as usize,
            }));
        }
        if let Ok(mut shell) = ui.shell_preview.try_borrow_mut()
            && let Some(shell) = shell.as_mut()
        {
            if message == WM_APP_UPDATE {
                shell.refresh(hwnd, ui);
            }
            if let Some(result) = shell.handle_message(message, wparam, lparam) {
                return result;
            }
        }
        match message {
            WM_COMMAND
                if ui.surface_id.is_none() && (0x6d01..=0x6d03).contains(&(wparam.0 as u16)) =>
            {
                use anyremote_probe::exchange_stream::Command;
                let control = ui.shared.lock().unwrap().exchange.clone();
                match wparam.0 as u16 {
                    0x6d01 => {
                        control.submit(Command::SendClipboard);
                    }
                    0x6d02 => {
                        control.submit(Command::GetClipboard);
                    }
                    _ => control.cancel(),
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_DROPFILES if ui.surface_id.is_none() => {
                use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
                let drop = HDROP(wparam.0 as *mut _);
                let result = (|| -> Result<Vec<PathBuf>> {
                    let count = DragQueryFileW(drop, u32::MAX, None);
                    ensure!(
                        (1..=anyremote_probe::data_transfer::MAX_FILES as u32).contains(&count),
                        "Too many dropped files"
                    );
                    let mut paths = vec![];
                    for i in 0..count {
                        let len = DragQueryFileW(drop, i, None) as usize;
                        ensure!((1..=32767).contains(&len), "Invalid dropped path");
                        let mut value = vec![0; len + 1];
                        ensure!(
                            DragQueryFileW(drop, i, Some(&mut value)) as usize == len,
                            "Dropped path changed"
                        );
                        paths.push(PathBuf::from(String::from_utf16(&value[..len])?));
                    }
                    Ok(paths)
                })();
                DragFinish(drop);
                match result {
                    Ok(paths) => {
                        ui.shared
                            .lock()
                            .unwrap()
                            .exchange
                            .submit(anyremote_probe::exchange_stream::Command::Files(paths));
                    }
                    Err(e) => ui.shared.lock().unwrap().message = format!("File drop: {e:#}"),
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_NCCALCSIZE if ui.surface_id.is_none() && ui.frame_hidden.get() => {
                client_frame::nonclient(hwnd, wparam, lparam)
            }
            WM_NCHITTEST if ui.frame_hidden.get() => {
                let mut point = POINT {
                    x: lparam.0 as u16 as i16 as i32,
                    y: (lparam.0 >> 16) as u16 as i16 as i32,
                };
                if ui.surface_id.is_none()
                    && let Some(hit) = client_frame::hit_test(hwnd, point)
                {
                    return hit;
                }
                let mut rect = RECT::default();
                let _ = ScreenToClient(hwnd, &mut point);
                let _ = GetClientRect(hwnd, &mut rect);
                let button = frame_button(rect, ui.dpi.get());
                if point_in_rect(rect, point.x, point.y)
                    && point.y >= rect.bottom - ui.strip_height()
                    && !point_in_rect(button, point.x, point.y)
                    && !point_in_rect(audio_button(rect, ui.dpi.get()), point.x, point.y)
                    && !point_in_rect(microphone_button(rect, ui.dpi.get()), point.x, point.y)
                    && !point_in_rect(codec_button(rect, ui.dpi.get()), point.x, point.y)
                    && !point_in_rect(exchange_button(rect, ui.dpi.get()), point.x, point.y)
                {
                    return LRESULT(HTCAPTION as isize);
                }
                LRESULT(HTCLIENT as isize)
            }
            WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE => {
                ui.native_size_move.set(message == WM_ENTERSIZEMOVE);
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                ui.telemetry.trace("local_native_move_event", json!({"message":message,
                    "gesture_id":ui.gesture.get().map(|g|g.id),"rect":[r.left,r.top,r.right,r.bottom]}));
                if message == WM_EXITSIZEMOVE {
                    publish_viewport(hwnd, ui);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_WINDOWPOSCHANGED if ui.gesture.get().is_some_and(|g| g.native) => {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                ui.telemetry.trace("local_native_move_event", json!({"message":message,
                    "gesture_id":ui.gesture.get().map(|g|g.id),"rect":[r.left,r.top,r.right,r.bottom]}));
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_PAINT => {
                paint(hwnd, ui);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_DPICHANGED => {
                ui.dpi.set((wparam.0 as u32 & 0xffff).max(48));
                ui.dpi_changing.set(true);
                if lparam.0 != 0 {
                    let suggested = *(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                ui.dpi_changing.set(false);
                ui.ime_position.set(None);
                ui.ime_font.replace(None);
                publish_viewport(hwnd, ui);
                if GetFocus() == hwnd || ui.composing.get() {
                    update_ime_position(hwnd, ui, true);
                }
                ui.last_paint.replace(None);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_MOVE if ui.surface_id.is_none() => {
                if GetFocus() == hwnd {
                    update_ime_position(hwnd, ui, true);
                }
                if let Err(error) = sync_auxiliary_windows(hwnd, ui) {
                    ui.shared.lock().unwrap().message = format!("Auxiliary windows: {error:#}");
                }
                LRESULT(0)
            }
            WM_MOUSEACTIVATE if ui.passive.get() => LRESULT(MA_NOACTIVATE as isize),
            WM_APP_DISPLAY_FEEDBACK => {
                // One HUD repaint per feedback. An already confirmed source
                // frame is not observed again, so a static scene cannot loop.
                let mut rect = RECT::default();
                if GetClientRect(hwnd, &mut rect).is_ok() {
                    rect.top = (rect.bottom - ui.strip_height()).max(0);
                    let _ = InvalidateRect(Some(hwnd), Some(&rect), false);
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                if let Some(compositor) = ui.compositor.borrow().as_ref() {
                    compositor.reset_feedback();
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_APP_UPDATE | WM_SIZE => {
                if message == WM_SIZE && !ui.dpi_changing.get() {
                    ui.dpi.set(GetDpiForWindow(hwnd).max(96));
                    publish_viewport(hwnd, ui);
                }
                if message == WM_APP_UPDATE {
                    ui.notification_pending.store(false, Ordering::Release);
                    sync_pointer_window(hwnd, ui);
                    sync_remote_window(hwnd, ui);
                }
                {
                    let current = ui.current().map(|frame| frame.identity());
                    let mut queue = ui.events.lock().unwrap();
                    if queue.keyboard_identity.is_some_and(|identity| {
                        identity.surface.map(|s| s.id) == ui.surface_id && Some(identity) != current
                    }) {
                        queue.reset_keyboard("keyboard target unavailable or resized");
                    }
                }
                if let Some(identity) = ui.mouse_down.get()
                    && ui
                        .current()
                        .is_none_or(|frame| frame.identity() != identity)
                    && !(ui.gesture.get().is_some()
                        && identity.surface.is_some_and(|key| {
                            ui.scene
                                .lock()
                                .unwrap()
                                .roster
                                .iter()
                                .any(|info| info.key.id == key.id && info.enabled)
                        }))
                {
                    cancel_capture(hwnd, ui, false);
                }
                update_cursor(hwnd, ui);
                if let Some(identity) = ui.ime_target.get()
                    && ui
                        .current()
                        .is_none_or(|frame| frame.identity() != identity)
                {
                    clear_preedit(hwnd, ui, true);
                }
                let ime_context = ui.shared.lock().unwrap().ime.clone();
                let invalid_ime = ui.remote_ime.borrow().invalidated(ime_context.as_ref());
                let rejected = ui
                    .remote_ime
                    .borrow()
                    .last_transaction
                    .is_some_and(|id| ui.events.lock().unwrap().ime_failed == Some(id));
                if invalid_ime || rejected {
                    clear_preedit(hwnd, ui, true);
                }
                let scopes = ime_scope::hints(ime_context.as_ref());
                if *ui.ime_scopes.borrow() != scopes {
                    ui.ime_scopes.replace(scopes.clone());
                    let result = ime_scope::apply(hwnd, &scopes);
                    ui.telemetry.trace("ime_scope",json!({"scopes":scopes,"accepted":result.is_ok(),"error":result.err().map(|e|e.to_string())}));
                }
                // IMEs can query/use their cached insertion point before the
                // first STARTCOMPOSITION message. Keep it current while idle,
                // as soon as remote focus/caret metadata reaches this window.
                if GetFocus() == hwnd || ui.composing.get() {
                    update_ime_position(hwnd, ui, message == WM_SIZE);
                }
                if message == WM_SIZE {
                    ui.last_paint.replace(None);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else {
                    invalidate_changed_content(hwnd, ui);
                }
                if ui.surface_id.is_none()
                    && let Err(error) = sync_auxiliary_windows(hwnd, ui)
                {
                    ui.shared.lock().unwrap().message = format!("Auxiliary windows: {error:#}");
                }
                LRESULT(0)
            }
            WM_SETCURSOR if (lparam.0 as u16) == HTCLIENT as u16 => {
                update_cursor(hwnd, ui);
                LRESULT(1)
            }
            WM_COPYDATA => {
                if !ui.diagnostic_enabled || lparam.0 == 0 {
                    return LRESULT(0);
                }
                let data = &*(lparam.0 as *const COPYDATASTRUCT);
                if data.dwData != DIAGNOSTIC_COPYDATA
                    || data.cbData == 0
                    || data.cbData > 16384
                    || data.lpData.is_null()
                {
                    return LRESULT(0);
                }
                let bytes =
                    std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize);
                let Ok(commit) = serde_json::from_slice::<DiagnosticCommit>(bytes) else {
                    return LRESULT(0);
                };
                let Some(frame) = ui.current() else {
                    return LRESULT(0);
                };
                if commit.source_pid != frame.response.source_pid
                    || commit.source_hwnd != frame.response.source_hwnd
                    || commit.commit_id.is_empty()
                    || commit.commit_id.len() > 64
                    || commit.utf16.len() > NORMAL_QUEUE_LIMIT
                    || !commit
                        .utf16
                        .iter()
                        .all(|unit| forwarded_text(usize::from(*unit)))
                {
                    return LRESULT(0);
                }
                ui.expire_diagnostic();
                if commit.action == "ime_position_probe" {
                    // Read on the owning UI thread: HIMC handles are process
                    // local. This endpoint deliberately does not reposition UI.
                    let context = ImmGetContext(hwnd);
                    let mut candidate = CANDIDATEFORM::default();
                    let mut composition = COMPOSITIONFORM::default();
                    let candidate_ok = !context.0.is_null()
                        && ImmGetCandidateWindow(context, 0, &mut candidate).as_bool();
                    let composition_ok = !context.0.is_null()
                        && ImmGetCompositionWindow(context, &mut composition).as_bool();
                    if !context.0.is_null() {
                        let _ = ImmReleaseContext(hwnd, context);
                    }
                    let expected = overlay_placement(hwnd, ui);
                    let mut origin = POINT::default();
                    let _ = ClientToScreen(hwnd, &mut origin);
                    ui.telemetry.trace("ime_position_probe", json!({
                        "commit_id":commit.commit_id,"focused":GetFocus()==hwnd,
                        "composing":ui.composing.get(),"anchor":ui.ime_position.get(),
                        "expected":expected.as_ref().map(|p|p.anchor),
                        "source":expected.as_ref().map(|p|p.anchor_source),
                        "client_origin":[origin.x,origin.y],
                        "candidate_ok":candidate_ok,"candidate_style":candidate.dwStyle,
                        "candidate_point":[candidate.ptCurrentPos.x,candidate.ptCurrentPos.y],
                        "candidate_area":[candidate.rcArea.left,candidate.rcArea.top,candidate.rcArea.right,candidate.rcArea.bottom],
                        "composition_ok":composition_ok,"composition_style":composition.dwStyle,
                        "composition_point":[composition.ptCurrentPos.x,composition.ptCurrentPos.y]
                    }));
                    return LRESULT(1);
                }
                if commit.action.starts_with("system_ime_") {
                    let result = match commit.action.as_str() {
                        "system_ime_activate" => commit
                            .language
                            .ok_or_else(|| anyhow::anyhow!("language missing"))
                            .and_then(|language| lab_ime::activate(hwnd, language)),
                        "system_ime_key" => commit
                            .key
                            .ok_or_else(|| anyhow::anyhow!("key missing"))
                            .and_then(|key| lab_ime::key(hwnd, key))
                            .map(|eaten| format!("key consumed: {eaten}")),
                        "system_ime_finish" => lab_ime::finish(hwnd).map(|_| "restored".into()),
                        "system_ime_open" => lab_ime::open(hwnd),
                        _ => Err(anyhow::anyhow!("unknown system IME test")),
                    };
                    let accepted = result.is_ok();
                    ui.telemetry.trace("system_ime_test",json!({"action":commit.action,"accepted":accepted,"detail":result.unwrap_or_else(|e|format!("{e:#}"))}));
                    return LRESULT(isize::from(accepted));
                }
                if commit.action == "finish" && commit.utf16.is_empty() {
                    return LRESULT(isize::from(ui.finish_diagnostic(&commit.commit_id)));
                }
                if commit.action.starts_with("ime_") {
                    let identity = frame.identity();
                    let accepted = match commit.action.as_str() {
                        "ime_begin" if !ui.composing.get() => {
                            begin_local_keyboard(ui);
                            ui.ime_target.set(Some(identity));
                            ui.composing.set(true);
                            ui.ime_accepting.set(true);
                            ui.start_remote_ime(identity)
                        }
                        "ime_update" if ui.composing.get() => {
                            match ime_composition::Composition::new(
                                commit.utf16,
                                commit.attributes,
                                vec![],
                                commit.cursor.unwrap_or(-1),
                            ) {
                                Ok(c) => {
                                    let accepted = ui.update_remote_ime(&c, identity);
                                    if accepted {
                                        ui.preedit.replace(c);
                                    } else {
                                        clear_preedit(hwnd, ui, true);
                                    }
                                    accepted
                                }
                                Err(_) => false,
                            }
                        }
                        "ime_commit" if ui.composing.get() => {
                            ui.commit_ime(&commit.utf16, identity)
                        }
                        "ime_end" => {
                            clear_preedit(hwnd, ui, false);
                            true
                        }
                        _ => false,
                    };
                    update_ime_position(hwnd, ui, true);
                    invalidate_preedit(hwnd, ui);
                    return LRESULT(isize::from(accepted));
                }
                if ui.diagnostic_capture.borrow().active.is_some() {
                    return LRESULT(0);
                }
                if ui.composing.get() || ui.ime_canceling.get() {
                    return LRESULT(0);
                }
                let accepted = match commit.action.as_str() {
                    "commit" if !commit.utf16.is_empty() => {
                        ui.requested_commit_id
                            .replace(Some(commit.commit_id.clone()));
                        ui.queue_text(&commit.utf16, frame.identity())
                    }
                    "clear" if commit.utf16.is_empty() => {
                        let entry_us = ui.telemetry.now_us();
                        let evidence_dropped_start = ui.telemetry.evidence_dropped();
                        let accepted = ui
                            .events
                            .lock()
                            .unwrap()
                            .diagnostic_clear(frame.identity(), &commit.commit_id);
                        ui.telemetry.trace("commit_enqueue",json!({"action":"clear","commit_id":commit.commit_id,"entry_us":entry_us,"evidence_dropped_start":evidence_dropped_start,"utf16_units":0,"accepted":accepted,"source_pid":commit.source_pid,"source_hwnd":commit.source_hwnd}));
                        accepted
                    }
                    _ => false,
                };
                if accepted {
                    ui.diagnostic_capture
                        .borrow_mut()
                        .begin(commit.commit_id, Instant::now());
                }
                LRESULT(isize::from(accepted))
            }
            WM_MOUSEMOVE => {
                if ui.gesture.get().is_some_and(|g| g.native) {
                    return LRESULT(0);
                }
                if let Some(g) = ui.gesture.get()
                    && let Some(identity) = ui.mouse_down.get()
                {
                    if !g.native {
                        // Preserve this message's position, including captured
                        // coordinates outside the window. A later cursor query
                        // can skip input and is unavailable on an inactive desktop.
                        let mut p = POINT {
                            x: lparam.0 as u16 as i16 as i32,
                            y: (lparam.0 >> 16) as u16 as i16 as i32,
                        };
                        if ClientToScreen(hwnd, &mut p).as_bool() {
                            ui.queue(
                                InputEvent::PointerMotion {
                                    gesture_id: g.id,
                                    dx: (f64::from(p.x - g.screen[0]) * g.scale[0]).round() as i32,
                                    dy: (f64::from(p.y - g.screen[1]) * g.scale[1]).round() as i32,
                                },
                                identity,
                            );
                        }
                    }
                    return LRESULT(0);
                }
                if !ui.mouse_tracking.replace(true) {
                    let mut tracking = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    let _ = TrackMouseEvent(&mut tracking);
                }
                let x = lparam.0 as u16 as i16 as i32;
                let y = (lparam.0 >> 16) as u16 as i16 as i32;
                let mapped = if let Some(identity) = ui.mouse_down.get() {
                    let point =
                        captured_point(hwnd, ui, identity, x, y).map(|(x, y)| (x, y, identity));
                    if point.is_none() {
                        cancel_capture(hwnd, ui, false);
                    }
                    point
                } else {
                    remote_point(hwnd, ui, x, y)
                };
                if let Some((x, y, identity)) = mapped {
                    ui.queue(
                        InputEvent::Move {
                            x,
                            y,
                            width: identity.width,
                            height: identity.height,
                            geometry_generation: identity.geometry_generation,
                        },
                        identity,
                    );
                } else {
                    ui.events.lock().unwrap().latest_move = None;
                }
                update_cursor(hwnd, ui);
                LRESULT(0)
            }
            WM_MOUSELEAVE_MESSAGE => {
                ui.mouse_tracking.set(false);
                if ui.mouse_down.get().is_none() {
                    ui.events.lock().unwrap().latest_move = None;
                }
                update_cursor(hwnd, ui);
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK
            | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                let button = mouse_button(message, wparam);
                if !ui.passive.get() {
                    let _ = SetFocus(Some(hwnd));
                }
                if let Some(identity) = ui.mouse_down.get() {
                    if let Some(g) = ui.gesture.get() {
                        let mut held = ui.mouse_buttons.get();
                        if !held.contains(button)
                            && ui.queue(
                                InputEvent::PointerButton {
                                    gesture_id: g.id,
                                    button,
                                    down: true,
                                },
                                identity,
                            )
                        {
                            held.record(button, true, 1);
                            ui.mouse_buttons.set(held);
                        }
                    }
                    return LRESULT(1);
                }
                let x = lparam.0 as u16 as i16 as i32;
                let y = (lparam.0 >> 16) as u16 as i16 as i32;
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                if ui.surface_id.is_none()
                    && button == remote_wire::MouseButton::Left
                    && point_in_rect(exchange_button(client, ui.dpi.get()), x, y)
                {
                    if let Ok(menu) = CreatePopupMenu() {
                        let _ = AppendMenuW(
                            menu,
                            MF_STRING,
                            0x6d01,
                            w!("Send local clipboard to remote"),
                        );
                        let _ = AppendMenuW(menu, MF_STRING, 0x6d02, w!("Get remote clipboard"));
                        let _ = AppendMenuW(menu, MF_STRING, 0x6d03, w!("Cancel transfer"));
                        let mut p = POINT { x, y };
                        let _ = ClientToScreen(hwnd, &mut p);
                        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN, p.x, p.y, Some(0), hwnd, None);
                        let _ = DestroyMenu(menu);
                    }
                    return LRESULT(0);
                }
                if ui.surface_id.is_none()
                    && button == remote_wire::MouseButton::Left
                    && point_in_rect(microphone_button(client, ui.dpi.get()), x, y)
                {
                    ui.shared.lock().unwrap().microphone.toggle();
                    ui.telemetry.status(&ui.shared.lock().unwrap(), true);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if ui.surface_id.is_none()
                    && button == remote_wire::MouseButton::Left
                    && point_in_rect(codec_button(client, ui.dpi.get()), x, y)
                {
                    ui.shared.lock().unwrap().audio.cycle_profile();
                    ui.telemetry.status(&ui.shared.lock().unwrap(), true);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if ui.surface_id.is_none()
                    && button == remote_wire::MouseButton::Left
                    && point_in_rect(audio_button(client, ui.dpi.get()), x, y)
                {
                    ui.shared.lock().unwrap().audio.toggle_mute();
                    ui.telemetry.status(&ui.shared.lock().unwrap(), true);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                if ui.surface_id.is_none()
                    && button == remote_wire::MouseButton::Left
                    && point_in_rect(frame_button(client, ui.dpi.get()), x, y)
                {
                    clear_preedit(hwnd, ui, true);
                    ui.events
                        .lock()
                        .unwrap()
                        .reset_keyboard("local frame control");
                    let hidden = !ui.frame_hidden.get();
                    ui.frame_hidden.set(hidden);
                    if let Err(error) = client_frame::set_hidden(hwnd, hidden) {
                        ui.frame_hidden.set(!hidden);
                        ui.shared.lock().unwrap().message =
                            format!("Frame change failed: {error:#}");
                    }
                    ui.last_paint.replace(None);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                // A new insertion point inside the same remote HWND is a new target too.
                // Clear the old binding before IMM cancellation can synchronously reenter us.
                if has_ime_composition(hwnd, ui) {
                    clear_preedit(hwnd, ui, true);
                }
                if let Some((rx, ry, identity)) = remote_point(hwnd, ui, x, y) {
                    let mut screen = POINT { x, y };
                    let mut window = RECT::default();
                    // Use this event's position. GetCursorPos can fail on a
                    // non-input desktop and can already refer to a later event.
                    if !ClientToScreen(hwnd, &mut screen).as_bool()
                        || GetWindowRect(hwnd, &mut window).is_err()
                    {
                        return LRESULT(1);
                    }
                    let Some(view) =
                        ui.image_view(client.right, client.bottom, identity.width, identity.height)
                    else {
                        return LRESULT(1);
                    };
                    let id = ui.next_gesture.load(Ordering::Relaxed) + 1;
                    if ui.queue(
                        InputEvent::PointerBegin {
                            button,
                            gesture_id: id,
                            x: rx,
                            y: ry,
                            width: identity.width,
                            height: identity.height,
                            geometry_generation: identity.geometry_generation,
                        },
                        identity,
                    ) {
                        ui.next_gesture.store(id, Ordering::Relaxed);
                        ui.gesture.set(Some(LocalGesture {
                            id,
                            screen: [screen.x, screen.y],
                            window: [window.left, window.top, window.right, window.bottom],
                            scale: [
                                f64::from(identity.width) / f64::from(view.width),
                                f64::from(identity.height) / f64::from(view.height),
                            ],
                            native: false,
                            offset: [0, 0],
                        }));
                        ui.mouse_down.set(Some(identity));
                        let mut buttons = ui.mouse_buttons.get();
                        buttons.record(button, true, 1);
                        ui.mouse_buttons.set(buttons);
                        SetCapture(hwnd);
                    }
                }
                LRESULT(1)
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
                let button = mouse_button(message, wparam);
                let mut buttons = ui.mouse_buttons.get();
                if !buttons.contains(button) {
                    return LRESULT(1);
                }
                if let Some(g) = ui.gesture.get()
                    && !g.native
                    && let Some(identity) = ui.mouse_down.get()
                {
                    ui.queue(
                        InputEvent::PointerButton {
                            gesture_id: g.id,
                            button,
                            down: false,
                        },
                        identity,
                    );
                }
                buttons.record(button, false, 1);
                ui.mouse_buttons.set(buttons);
                if !buttons.any() {
                    ui.mouse_down.set(None);
                    if GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                }
                LRESULT(1)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let mut point = POINT {
                    x: lparam.0 as u16 as i16 as i32,
                    y: (lparam.0 >> 16) as u16 as i16 as i32,
                };
                if ScreenToClient(hwnd, &mut point).as_bool()
                    && let Some((x, y, identity)) = remote_point(hwnd, ui, point.x, point.y)
                {
                    let delta = (wparam.0 >> 16) as u16 as i16;
                    if delta != 0 {
                        ui.queue(
                            InputEvent::Wheel {
                                horizontal: message == WM_MOUSEHWHEEL,
                                delta,
                                x,
                                y,
                                width: identity.width,
                                height: identity.height,
                                geometry_generation: identity.geometry_generation,
                            },
                            identity,
                        );
                    }
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_KILLFOCUS => {
                if ui.lab_loopback_input {
                    return LRESULT(0);
                }
                if message == WM_CAPTURECHANGED && ui.mouse_down.get().is_none() {
                    return LRESULT(0);
                }
                if message == WM_KILLFOCUS && is_family_carrier(HWND(wparam.0 as *mut _), ui) {
                    // Focus between our root and dialog is one keyboard session.
                    // IME composition remains local to its originating text field.
                    if ui.mouse_down.get().is_some() {
                        cancel_capture(hwnd, ui, false);
                    }
                    clear_preedit(hwnd, ui, true);
                    return LRESULT(0);
                }
                cancel_capture(hwnd, ui, message == WM_KILLFOCUS);
                if message == WM_KILLFOCUS {
                    ui.events.lock().unwrap().latest_move = None;
                    ui.events
                        .lock()
                        .unwrap()
                        .reset_keyboard("viewer lost keyboard focus");
                    clear_preedit(hwnd, ui, true);
                }
                LRESULT(0)
            }
            WM_SETFOCUS => {
                // Only forget reset blockers released while another window had
                // focus. Raw event-time state still comes exclusively from lParam.
                ui.events
                    .lock()
                    .unwrap()
                    .keyboard
                    .forget_released_blockers(|key| {
                        GetAsyncKeyState(i32::from(key.virtual_key)) < 0
                    });
                // A key pressed before this window gained focus has no remote
                // DOWN. Record it only as a blocker; never synthesize its press.
                let held = (1_u16..=0xfe)
                    .filter_map(|virtual_key| {
                        if matches!(virtual_key, 0x10..=0x12)
                            || GetAsyncKeyState(i32::from(virtual_key)) >= 0
                        {
                            return None;
                        }
                        let key = remote_wire::KeyIdentity {
                            virtual_key,
                            scan_code: 0,
                            extended: false,
                        };
                        remote_wire::validate_key_identity(key)
                            .ok()
                            .map(|_| virtual_key)
                    })
                    .collect::<Vec<_>>();
                ui.events
                    .lock()
                    .unwrap()
                    .keyboard
                    .block_unobserved_held(held);
                update_ime_position(hwnd, ui, true);
                LRESULT(0)
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let dispatched = ui.dispatched_key.borrow_mut().take();
                let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
                if dispatched.is_none() && down {
                    // Direct/synchronous key messages bypass the main loop.
                    if !ui.ime_canceling.get() {
                        ui.ime_accepting.set(true);
                    }
                    ui.ime_echo.borrow_mut().new_key();
                }
                let route = dispatched.unwrap_or_else(|| {
                    key_route(
                        message,
                        wparam.0 as u16,
                        lparam.0,
                        has_ime_composition(hwnd, ui),
                    )
                });
                match route {
                    KeyRoute::LocalIme(key) => {
                        begin_local_keyboard(ui);
                        let identity = ui.current().map(|frame| frame.identity());
                        ui.events.lock().unwrap().raw_key(key, identity, true);
                        return DefWindowProcW(hwnd, message, wparam, lparam);
                    }
                    KeyRoute::Raw(key) => {
                        if key.down {
                            ui.local_keyboard.set(false);
                        }
                        let identity = (GetFocus() == hwnd)
                            .then(|| ui.current())
                            .flatten()
                            .map(|frame| frame.identity());
                        let accepted = ui.events.lock().unwrap().raw_key(key, identity, false);
                        if !accepted {
                            let mut state = ui.shared.lock().unwrap();
                            state.dropped += 1;
                            state.message =
                                "Keyboard reset required; release held keys and press again."
                                    .into();
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CHAR => {
                if wparam.0 <= 0xffff && ui.consume_ime_echo(wparam.0 as u16, false) {
                    return LRESULT(0);
                }
                if !ui.composing.get()
                    && ui.ime_accepting.get()
                    && !ui.ime_canceling.get()
                    && GetFocus() == hwnd
                    && ui.local_keyboard.get()
                    && forwarded_text(wparam.0)
                    && let Some(frame) = ui.current()
                {
                    ui.queue(
                        InputEvent::Text {
                            utf16: wparam.0 as u16,
                        },
                        frame.identity(),
                    );
                }
                LRESULT(0)
            }
            WM_IME_STARTCOMPOSITION => {
                if ui.ime_canceling.get() || GetFocus() != hwnd {
                    return LRESULT(0);
                }
                let Some(frame) = ui.current() else {
                    clear_preedit(hwnd, ui, true);
                    return LRESULT(0);
                };
                begin_local_keyboard(ui);
                ui.ime_accepting.set(true);
                ui.ime_target.set(Some(frame.identity()));
                ui.composing.set(true);
                ui.composition_caret.set(None);
                ui.composition_font.borrow_mut().take();
                ui.preedit.replace(ime_composition::Composition::default());
                ui.ime_echo.borrow_mut().new_key();
                ui.start_remote_ime(frame.identity());
                {
                    let mut state = ui.shared.lock().unwrap();
                    state.ime_starts += 1;
                    state.ime_composing = true;
                }
                update_ime_position(hwnd, ui, true);
                LRESULT(0)
            }
            WM_IME_COMPOSITION => {
                let valid = !ui.ime_canceling.get()
                    && ui.ime_accepting.get()
                    && GetFocus() == hwnd
                    && ui
                        .current()
                        .is_some_and(|frame| ui.ime_target.get() == Some(frame.identity()));
                if !valid {
                    clear_preedit(hwnd, ui, true);
                    return LRESULT(0);
                }
                let identity = ui.ime_target.get().unwrap();
                let flags = lparam.0;
                let has_result = flags & GCS_RESULTSTR.0 as isize != 0;
                if has_result {
                    // Read the committed result before repositioning IME UI, which can reenter IMM.
                    match read_ime_result(hwnd) {
                        Ok(text) => {
                            let delivered = ui.ime_target.get() == Some(identity)
                                && ui.current().is_some_and(|frame| {
                                    frame.identity() == identity && ui.commit_ime(&text, identity)
                                });
                            if delivered {
                                let mut state = ui.shared.lock().unwrap();
                                state.ime_commits += 1;
                                state.ime_units += text.len() as u64;
                            } else {
                                clear_preedit(hwnd, ui, true);
                            }
                            ui.ime_echo.borrow_mut().committed(&text);
                        }
                        Err(error) => {
                            ui.shared.lock().unwrap().message =
                                format!("IME commit refused: {error:#}")
                        }
                    }
                }
                // RESULTSTR and a new COMPSTR can arrive together. Attribute/cursor-only
                // updates also need a complete IMM snapshot; offsets remain UTF-16 units.
                if preedit_flags(composition_default_flags(flags)) {
                    match ime_composition::read(hwnd) {
                        Ok(composition) => {
                            ui.shared.lock().unwrap().preedit_units = composition.text.len();
                            if ui.update_remote_ime(&composition, identity) {
                                ui.preedit.replace(composition);
                            } else {
                                clear_preedit(hwnd, ui, true);
                            }
                        }
                        Err(error) => {
                            ui.preedit.replace(ime_composition::Composition::default());
                            let mut state = ui.shared.lock().unwrap();
                            state.preedit_units = 0;
                            state.message = format!("IME preedit unavailable: {error:#}");
                        }
                    }
                } else if has_result || flags == 0 {
                    ui.preedit.replace(ime_composition::Composition::default());
                    ui.shared.lock().unwrap().preedit_units = 0;
                }
                if flags == 0 {
                    clear_preedit(hwnd, ui, false);
                }
                invalidate_preedit(hwnd, ui);
                update_ime_position(hwnd, ui, false);
                // The application owns preedit and committed text; default processing
                // would generate extra characters or the default composition window.
                LRESULT(0)
            }
            WM_IME_ENDCOMPOSITION => {
                clear_preedit(hwnd, ui, false);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_IME_CHAR => {
                if wparam.0 <= 0xffff
                    && !ui.consume_ime_echo(wparam.0 as u16, true)
                    && ui.ime_accepting.get()
                    && !ui.ime_canceling.get()
                    && GetFocus() == hwnd
                    && forwarded_text(wparam.0)
                    && let Some(frame) = ui.current()
                {
                    let unit = [wparam.0 as u16];
                    let _ = ui.queue_text(&unit, frame.identity());
                    ui.ime_echo.borrow_mut().forwarded_ime_char(unit[0]);
                }
                // We handle this text here; default processing would produce WM_CHAR again.
                LRESULT(0)
            }
            WM_IME_SETCONTEXT => {
                if wparam.0 == 0 {
                    clear_preedit(hwnd, ui, true);
                }
                let result = DefWindowProcW(
                    hwnd,
                    message,
                    wparam,
                    LPARAM(composition_context_flags(lparam.0)),
                );
                if wparam.0 != 0 {
                    update_ime_position(hwnd, ui, true);
                }
                result
            }
            WM_IME_NOTIFY => {
                if wparam.0 == IMN_OPENCANDIDATE as usize {
                    update_ime_position(hwnd, ui, true);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_IME_REQUEST if wparam.0 == IMR_DOCUMENTFEED as usize => {
                let state = ui.shared.lock().unwrap();
                let context = state.ime.as_ref().filter(|c| c.supported && !c.sensitive);
                LRESULT(
                    context
                        .and_then(|c| c.surrounding.as_ref())
                        .map_or(0, |text| ime_document::write_feed(text, lparam.0)),
                )
            }
            WM_IME_REQUEST if wparam.0 == IMR_QUERYCHARPOSITION as usize => {
                if lparam.0 == 0 {
                    return LRESULT(0);
                }
                let query = &mut *(lparam.0 as *mut IMECHARPOSITION);
                let position = ui.preedit.borrow().cursor.unwrap_or(0) as u32;
                if query.dwSize < size_of::<IMECHARPOSITION>() as u32 || query.dwCharPos != position
                {
                    return LRESULT(0);
                }
                let Some(placement) =
                    overlay_placement(hwnd, ui).filter(|p| p.anchor_source == "remote_caret")
                else {
                    return LRESULT(0);
                };
                let [left, top, _, bottom] = placement.anchor;
                let mut point = POINT { x: left, y: top };
                if !ClientToScreen(hwnd, &mut point).as_bool() {
                    return LRESULT(0);
                }
                let mut a = POINT {
                    x: placement.clip.left,
                    y: placement.clip.top,
                };
                let mut b = POINT {
                    x: placement.clip.right,
                    y: placement.clip.bottom,
                };
                if !ClientToScreen(hwnd, &mut a).as_bool()
                    || !ClientToScreen(hwnd, &mut b).as_bool()
                {
                    return LRESULT(0);
                }
                query.pt = point;
                query.cLineHeight = (bottom - top).max(1) as u32;
                query.rcDocument = RECT {
                    left: a.x,
                    top: a.y,
                    right: b.x,
                    bottom: b.y,
                };
                LRESULT(1)
            }
            WM_IME_REQUEST
                if matches!(
                    wparam.0 as u32,
                    IMR_RECONVERTSTRING | IMR_CONFIRMRECONVERTSTRING
                ) =>
            {
                // Reconversion requires a revision-checked remote selection edit.
                // Returning zero is an explicit capability refusal, never guessed text.
                LRESULT(0)
            }
            WM_CLOSE if ui.surface_id.is_some() => {
                if let Some(frame) = ui.current() {
                    ui.queue(InputEvent::Key { virtual_key: 0x1b }, frame.identity());
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                ui.events.lock().unwrap().reset_keyboard("viewer closing");
                clear_preedit(hwnd, ui, true);
                if std::env::args().any(|v| v == "--lab-ime-record") {
                    let _ = lab_ime::finish(hwnd);
                }
                cancel_capture(hwnd, ui, true);
                ui.stop.store(true, Ordering::Relaxed);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                ui.compositor.borrow_mut().take();
                let _ = ime_scope::apply(hwnd, &[0]);
                clear_preedit(hwnd, ui, true);
                cancel_capture(hwnd, ui, ui.surface_id.is_none());
                if ui.surface_id.is_none() {
                    ui.stop.store(true, Ordering::Relaxed);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticCommit {
    #[serde(default = "diagnostic_commit_action")]
    action: String,
    commit_id: String,
    source_pid: u32,
    source_hwnd: u64,
    #[serde(default)]
    utf16: Vec<u16>,
    #[serde(default)]
    attributes: Vec<u8>,
    #[serde(default)]
    cursor: Option<i32>,
    #[serde(default)]
    language: Option<u16>,
    #[serde(default)]
    key: Option<u16>,
}
fn diagnostic_commit_action() -> String {
    "commit".into()
}

fn initial_client_size(dpi: u32, scale_percent: Option<u32>) -> [i32; 2] {
    let content_dpi = content_dpi(dpi, scale_percent);
    [
        scale_dip(800, content_dpi),
        scale_dip(500, content_dpi) + strip_height(dpi),
    ]
}
fn frame_button(client: RECT, dpi: u32) -> RECT {
    RECT {
        left: (client.right - scale_dip(116, dpi)).max(0),
        top: (client.bottom - scale_dip(49, dpi)).max(0),
        right: (client.right - scale_dip(6, dpi)).max(0),
        bottom: (client.bottom - scale_dip(25, dpi)).max(0),
    }
}
fn audio_button(client: RECT, dpi: u32) -> RECT {
    let mut rect = frame_button(client, dpi);
    let offset = scale_dip(116, dpi);
    rect.right = rect.left - scale_dip(6, dpi);
    rect.left = (rect.left - offset).max(0);
    rect
}
fn codec_button(client: RECT, dpi: u32) -> RECT {
    let mut rect = audio_button(client, dpi);
    let offset = scale_dip(116, dpi);
    rect.right = rect.left - scale_dip(6, dpi);
    rect.left = (rect.left - offset).max(0);
    rect
}
fn microphone_button(client: RECT, dpi: u32) -> RECT {
    let mut rect = codec_button(client, dpi);
    rect.right = rect.left - scale_dip(6, dpi);
    rect.left = (rect.left - scale_dip(116, dpi)).max(0);
    rect
}
fn point_in_rect(rect: RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}
fn exchange_button(client: RECT, dpi: u32) -> RECT {
    let mut r = microphone_button(client, dpi);
    r.right = r.left - scale_dip(6, dpi);
    r.left = (r.left - scale_dip(116, dpi)).max(0);
    r
}
fn fit_initial_outer(current: RECT, work: RECT, desired: [i32; 2]) -> Option<RECT> {
    let available_width = work.right.checked_sub(work.left)?;
    let available_height = work.bottom.checked_sub(work.top)?;
    if available_width <= 0 || available_height <= 0 || desired.iter().any(|size| *size <= 0) {
        return None;
    }
    let width = desired[0].min(available_width);
    let height = desired[1].min(available_height);
    let left = current.left.clamp(work.left, work.right - width);
    let top = current.top.clamp(work.top, work.bottom - height);
    Some(RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    })
}
unsafe fn size_initial_window(hwnd: HWND, ui: &Ui) -> Result<()> {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        ensure!(dpi > 0, "read initial window DPI");
        ui.dpi.set(dpi);
        let [width, height] = initial_client_size(dpi, ui.content_scale_percent);
        let mut desired = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        client_frame::adjust_rect(
            &mut desired,
            client_frame::style(ui.frame_hidden.get()),
            WINDOW_EX_STYLE::default(),
            dpi,
            ui.frame_hidden.get(),
        )
        .context("measure initial window frame")?;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            GetMonitorInfoW(monitor, &mut info).as_bool(),
            "read initial monitor work area"
        );
        let mut current = RECT::default();
        GetWindowRect(hwnd, &mut current)?;
        let fitted = fit_initial_outer(
            current,
            info.rcWork,
            [desired.right - desired.left, desired.bottom - desired.top],
        )
        .context("invalid initial monitor bounds")?;
        // Only the hidden, newly created window receives this preferred DIP size.
        // Later WM_SIZE/WM_DPICHANGED events keep the user's chosen size.
        SetWindowPos(
            hwnd,
            None,
            fitted.left,
            fitted.top,
            fitted.right - fitted.left,
            fitted.bottom - fitted.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .context("size initial viewer to monitor work area")?;
        ui.dpi.set(GetDpiForWindow(hwnd).max(96));
        let mut actual = RECT::default();
        GetClientRect(hwnd, &mut actual)?;
        ui.telemetry.trace("initial_window_sized",json!({"dpi":ui.dpi.get(),
            "content_scale_percent":ui.content_scale_percent,"content_dpi":content_dpi(ui.dpi.get(),ui.content_scale_percent),
            "preferred_app_dip":[800,500],"actual_app_physical":viewport_dimensions(actual.right,actual.bottom,ui.dpi.get()),
            "work_area":[info.rcWork.left,info.rcWork.top,info.rcWork.right,info.rcWork.bottom],
            "requested_outer":[fitted.left,fitted.top,fitted.right,fitted.bottom]}));
        Ok(())
    }
}

fn viewer(args: Arguments) -> Result<()> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let scene = Arc::new(Mutex::new(ClientScene::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let events = Arc::new(InputSignal::default());
    let notification = Arc::new(AtomicBool::new(false));
    let (telemetry, diagnostic_writer) = Telemetry::new(
        args.out.clone(),
        args.enable_diagnostic_commit,
        args.diagnostic_pixel_samples,
    )?;
    let _diagnostic_cleanup = TelemetryCleanup {
        telemetry: telemetry.clone(),
        handle: Some(diagnostic_writer),
    };
    let mut ui = Box::new(Ui {
        shell_preview: RefCell::new(None),
        surface_id: None,
        passive: Cell::new(false),
        scene: scene.clone(),
        children: RefCell::new(vec![]),
        paint_buffer: RefCell::new(None),
        compositor: RefCell::new(None),
        layered_buffer: RefCell::new(None),
        lab_loopback_input: args.lab_loopback_input,
        remote_title: RefCell::new(String::new()),
        frame_hidden: Cell::new(args.frameless),
        native_size_move: Cell::new(false),
        gesture: Cell::new(None),
        next_gesture: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        drag_cancelled: Cell::new(false),
        shared: shared.clone(),
        events: events.clone(),
        stop: stop.clone(),
        mouse_down: Cell::new(None),
        mouse_buttons: Cell::new(Default::default()),
        mouse_tracking: Cell::new(false),
        composition_caret: Cell::new(None),
        composition_font: RefCell::new(None),
        composing: Cell::new(false),
        ime_echo: RefCell::new(ImeEchoGuard::default()),
        ime_position: Cell::new(None),
        last_paint: RefCell::new(None),
        preedit: RefCell::new(ime_composition::Composition::default()),
        ime_font: RefCell::new(None),
        remote_ime: RefCell::new(client_ime::Session::default()),
        ime_scopes: RefCell::new(vec![]),
        next_composition: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        ime_target: Cell::new(None),
        ime_canceling: Cell::new(false),
        ime_accepting: Cell::new(true),
        dispatched_key: RefCell::new(None),
        local_keyboard: Cell::new(false),
        notification_pending: notification.clone(),
        telemetry: telemetry.clone(),
        diagnostic_enabled: args.enable_diagnostic_commit,
        requested_commit_id: RefCell::new(None),
        diagnostic_capture: RefCell::new(DiagnosticCapture::default()),
        next_commit_id: Cell::new(0),
        dpi: Cell::new(96),
        content_scale_percent: args.content_scale_percent,
        dpi_changing: Cell::new(false),
        initializing: Cell::new(true),
    });
    // Keep UI creation failures from leaving an unattended transport worker behind.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let shell_app_id = format!("AnyRemote.Lab.AppClient.{}", std::process::id());
        if args.shell_preview_record.is_some() {
            windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                &windows::core::HSTRING::from(&shell_app_id),
            )?;
        }
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AnyRemoteAppClient"),
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "Register app client window class failed"
        );
        let title: Vec<u16> = args.window_title.encode_utf16().chain(Some(0)).collect();
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            w!("AnyRemoteAppClient"),
            PCWSTR(title.as_ptr()),
            client_frame::style(ui.frame_hidden.get()),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            800,
            600,
            None,
            None,
            Some(instance),
            Some((&mut *ui as *mut Ui).cast()),
        )?;
        client_frame::configure(hwnd);
        if let Err(error) = size_initial_window(hwnd, &ui) {
            let _ = DestroyWindow(hwnd);
            return Err(error);
        }
        ui.initializing.set(false);
        publish_viewport(hwnd, &ui);
        if let Some(record) = args.shell_preview_record.as_ref() {
            match shell_preview::Integration::attach(hwnd, &shell_app_id, &ui, record) {
                Ok(shell) => { ui.shell_preview.replace(Some(shell)); }
                Err(error) => {
                    let _ = DestroyWindow(hwnd);
                    return Err(error.context("attach taskbar preview to APP client"));
                }
            }
        }
        let worker_stop = stop.clone();
        let worker_telemetry = telemetry.clone();
        if args.exchange {
            windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true);
        }
        let hwnd_value = hwnd.0 as usize;
        let handle = thread::spawn(move || {
            if args.lab_ime_record {
                return lab_ime_recorder::record_local_ime(
                    args,
                    shared,
                    events,
                    worker_stop,
                    hwnd_value,
                    notification,
                    worker_telemetry,
                );
            }
            worker(
                args,
                shared,
                events,
                worker_stop,
                hwnd_value,
                notification,
                worker_telemetry,
                scene,
            )
        });
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let mut message = MSG::default();
        let message_result = loop {
            let result = GetMessageW(&mut message, None, 0, 0).0;
            if result <= 0 {
                break result;
            }
            let message_ui = if message.hwnd == hwnd {
                Some(&*ui as *const Ui)
            } else {
                ui.children
                    .borrow()
                    .iter()
                    .find(|child| child.hwnd == message.hwnd)
                    .map(|child| &*child.ui as *const Ui)
            };
            let routed_ui = message_ui.map(|pointer| &*pointer);
            let route = (matches!(
                message.message,
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
            ) && routed_ui.is_some())
            .then(|| {
                key_route(
                    message.message,
                    message.wParam.0 as u16,
                    message.lParam.0,
                    has_ime_composition(message.hwnd, routed_ui.unwrap()),
                )
            });
            let translate = route.as_ref().is_none_or(KeyRoute::translate);
            if let (Some(route), Some(ui)) = (route, routed_ui) {
                if matches!(route, KeyRoute::LocalIme(_)) {
                    begin_local_keyboard(ui);
                }
                if route.key().down {
                    if !ui.ime_canceling.get() {
                        ui.ime_accepting.set(true);
                    }
                    // Clear the previous key's guard before translation. IMM may
                    // commit synchronously during TranslateMessage; preserve the
                    // newly created result guard when this key is dispatched.
                    ui.ime_echo.borrow_mut().new_key();
                    // TranslateMessage may open the IME UI synchronously, before
                    // STARTCOMPOSITION or a queued metadata notification runs.
                    // Read the latest cache before handing it the first key.
                    if translate {
                        update_ime_position(message.hwnd, ui, false);
                    }
                }
            }
            if translate {
                let _ = TranslateMessage(&message);
            }
            // Raw remote keys never enter TranslateMessage, so they cannot
            // enqueue a later WM_CHAR after their modifiers have been released.
            // https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-translatemessage
            // Reuse this routing decision even if TranslateMessage caused the
            // IME to commit/end; that same key must not become a remote Enter.
            if let Some(ui) = routed_ui {
                ui.dispatched_key.replace(route);
            }
            DispatchMessageW(&message);
            if let Some(ui) = routed_ui {
                ui.dispatched_key.borrow_mut().take();
            }
        };
        ui.shell_preview.borrow_mut().take();
        {
            // Publish shutdown under the same mutex used by the sender's wait,
            // so an idle sender cannot miss the final wake and block UI teardown.
            let mut queue = ui.events.lock().unwrap();
            stop.store(true, Ordering::Release);
            queue.closed = true;
        }
        let joined = handle.join();
        ensure!(joined.is_ok(), "Transport worker panicked");
        ensure!(message_result >= 0, "Viewer message loop failed");
    }
    Ok(())
}

fn marker(frame: &Frame, y: u32) -> Option<u32> {
    let bytes = frame.bgra.read().ok()?;
    let pixel = |x: u32, y: u32| -> Option<&[u8]> {
        if x >= frame.response.width || y >= frame.response.height {
            return None;
        }
        let at = (y as usize * frame.response.width as usize + x as usize) * 4;
        bytes.get(at..at + 3)
    };
    let sync = pixel(296, y + 8)?;
    if !(sync[0] > 220 && sync[1] < 35 && sync[2] > 220) {
        return None;
    }
    let mut result = 0;
    for bit in 0..32 {
        let p = pixel(20 + bit * 8, y + 8)?;
        let inverse = pixel(324 + bit * 8, y + 8)?;
        if p.iter().all(|x| *x > 220) && inverse.iter().all(|x| *x < 35) {
            result |= 1 << bit;
        } else if !(p.iter().all(|x| *x < 35) && inverse.iter().all(|x| *x > 220)) {
            return None;
        }
    }
    Some(result)
}

fn save_png(path: &Path, frame: &Frame) -> Result<()> {
    let mut rgba = frame.bgra.read()?.into_owned();
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        p[3] = 255;
    }
    let file = fs::File::create(path)?;
    let mut encoder = png::Encoder::new(file, frame.response.width, frame.response.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(())
}

fn frame_evidence(frame: &Frame) -> serde_json::Value {
    json!({"kind":frame.response.kind,"seq":frame.response.seq,"frame_id":frame.response.frame_id,
        "timestamp_100ns":frame.response.timestamp_100ns,"tick":marker(frame,80),
        "input_count":marker(frame,112),"source_pid":frame.response.source_pid,
        "source_hwnd":frame.response.source_hwnd,"width":frame.response.width,
        "height":frame.response.height,"round_trip_ms":frame.round_trip_ms,
        "cursor":frame.response.cursor,"caret":frame.response.caret,"text_style":frame.response.text_style,
        "keyboard_state":frame.response.keyboard_state,"geometry":frame.response.geometry,
        "status":frame.response.status})
}

fn exercise(args: &Arguments, input_file: &Path) -> Result<()> {
    ensure!(
        fs::metadata(input_file)?.len() <= 64 * 1024,
        "Exercise JSON exceeds 64 KiB"
    );
    let events: Vec<InputEvent> = serde_json::from_slice(&fs::read(input_file)?)?;
    ensure!(
        !events.is_empty() && events.len() <= 128,
        "Exercise requires 1..128 events"
    );
    let mut report = json!({"schema_version":1,"kind":"explicit_input_exercise",
        "success":false,"local_ime_exercised":false,"pause_ms":args.exercise_pause_ms,"events":[]});
    let result = (|| -> Result<()> {
        let mut connection = Connection::connect(args)?;
        let started = Instant::now();
        let mut latest = loop {
            let frame = connection.poll(Vec::new())?;
            if frame.response.width > 0 {
                break frame;
            }
            ensure!(
                started.elapsed() < Duration::from_secs(10),
                "No usable initial exercise frame: {}",
                frame.response.status
            );
        };
        save_png(&args.out.join("exercise-baseline.png"), &latest)?;
        report["baseline"] = frame_evidence(&latest);
        let mut latest_response = frame_evidence(&latest);
        for (index, event) in events.into_iter().enumerate() {
            ensure!(
                started.elapsed() < Duration::from_secs(90),
                "Exercise exceeded 90-second budget"
            );
            if let InputEvent::Click {
                width,
                height,
                geometry_generation,
                ..
            }
            | InputEvent::Move {
                width,
                height,
                geometry_generation,
                ..
            }
            | InputEvent::PointerBegin {
                width,
                height,
                geometry_generation,
                ..
            }
            | InputEvent::Wheel {
                width,
                height,
                geometry_generation,
                ..
            } = &event
            {
                ensure!(
                    *width == latest.response.width
                        && *height == latest.response.height
                        && *geometry_generation == latest.identity().geometry_generation,
                    "Exercise pointer dimensions do not match last received APP image"
                );
            }
            let frame = connection.poll(vec![event.clone()])?;
            let mut evidence = json!({"event":event,"ack":frame.response.input_results,"response":frame_evidence(&frame)});
            if frame.response.width > 0 {
                let filename = format!("event-{:03}.png", index + 1);
                save_png(&args.out.join(&filename), &frame)?;
                evidence["image"] = json!(filename);
            }
            let accepted = frame.response.input_results[0].accepted;
            if let Some(update) = connection.pending_update.take() {
                evidence["pushed_update"] = frame_evidence(&update);
                if update.response.width > 0 {
                    let filename = format!("event-{:03}.png", index + 1);
                    save_png(&args.out.join(&filename), &update)?;
                    evidence["image"] = json!(filename);
                    latest = update;
                }
            }
            report["events"].as_array_mut().unwrap().push(evidence);
            latest_response = frame_evidence(&frame);
            if frame.response.width > 0 {
                latest = frame;
            }
            ensure!(accepted, "Exercise input rejected; inspect exercise.json");
            if args.exercise_pause_ms > 0 {
                thread::sleep(Duration::from_millis(args.exercise_pause_ms));
            }
        }
        // Preserve the image itself; remote EDIT contents are checked separately by the lab controller.
        save_png(&args.out.join("exercise-final.png"), &latest)?;
        report["final_image"] = frame_evidence(&latest);
        report["final"] = latest_response.clone();
        report["final_response"] = latest_response;
        report["success"] = json!(true);
        Ok(())
    })();
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    fs::write(
        args.out.join("exercise.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    result
}

fn self_test(args: &Arguments) -> Result<()> {
    let mut report = json!({"schema_version":1,"kind":"single_app_round_trip",
        "transport":if args.connect.is_some(){"QUIC"}else{"Hyper-V socket"},"capture_source":"remote app client area",
        "success":false,"steps":[]});
    let result = (|| -> Result<()> {
        let mut connection = Connection::connect(args)?;
        let startup = Instant::now();
        let mut saved_first = false;
        let baseline = loop {
            let frame = connection.poll(Vec::new())?;
            if frame.response.width > 0 {
                if !saved_first {
                    save_png(&args.out.join("first-received.png"), &frame)?;
                    report["first_received"] = frame_evidence(&frame);
                    saved_first = true;
                }
                if marker(&frame, 80).is_some() && marker(&frame, 112).is_some() {
                    break frame;
                }
            }
            ensure!(
                startup.elapsed() < Duration::from_secs(10),
                "No complete fixture markers within startup deadline: {}",
                frame.response.status
            );
        };
        // Keep the actual received surface even when marker validation fails.
        save_png(&args.out.join("baseline.png"), &baseline)?;
        report["baseline"] = frame_evidence(&baseline);
        let baseline_input = marker(&baseline, 112)
            .context("Fixture input marker absent from captured client pixels")?;
        let baseline_tick = marker(&baseline, 80).context("Fixture tick marker absent")?;
        let identity = baseline.identity();
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let frame = connection.poll(Vec::new())?;
            ensure!(
                frame.response.width == 0 || frame.identity() == identity,
                "Remote app identity or size changed during self-test"
            );
            if marker(&frame, 80).is_some_and(|tick| tick != baseline_tick)
                && frame.response.timestamp_100ns != baseline.response.timestamp_100ns
            {
                report["live_frame"] = frame_evidence(&frame);
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Remote fixture pixels did not animate"
            );
        }
        let mut previous_input = baseline_input;
        for (index, (name, event)) in [
            (
                "click",
                InputEvent::Click {
                    x: identity.width / 2,
                    y: identity.height / 2,
                    width: identity.width,
                    height: identity.height,
                    geometry_generation: identity.geometry_generation,
                },
            ),
            ("f24", InputEvent::Key { virtual_key: 0x87 }),
            (
                "text-a",
                InputEvent::Text {
                    utf16: u16::from(b'a'),
                },
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let started = Instant::now();
            let ack = connection.poll(vec![event])?;
            if ack.response.width > 0 {
                save_png(&args.out.join(format!("ack-{name}.png")), &ack)?;
            }
            ensure!(
                ack.response.input_results[0].accepted,
                "{name} rejected: {}",
                ack.response.input_results[0].detail
            );
            report["steps"].as_array_mut().unwrap().push(json!({"event":name,"accepted":true,"input_count_before":previous_input,
                "ack_detail":ack.response.input_results[0].detail,"ack_frame":frame_evidence(&ack)}));
            let mut frame = ack;
            loop {
                ensure!(
                    frame.response.width == 0 || frame.identity() == identity,
                    "Remote app identity or size changed during input verification"
                );
                if let Some(input) = marker(&frame, 112)
                    && input.wrapping_sub(previous_input) > 0
                    && input.wrapping_sub(previous_input) < 1024
                {
                    previous_input = input;
                    save_png(&args.out.join(format!("after-{name}.png")), &frame)?;
                    report["steps"][index]["visible_frame"] = frame_evidence(&frame);
                    report["steps"][index]["input_to_pixel_ms"] =
                        json!(started.elapsed().as_secs_f64() * 1000.0);
                    break;
                }
                ensure!(
                    started.elapsed() < Duration::from_secs(6),
                    "{name} acknowledged but not visible in captured input marker"
                );
                frame = connection.poll(Vec::new())?;
            }
        }
        report["success"] = json!(true);
        Ok(())
    })();
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    fs::write(
        args.out.join("self-test.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    result
}

fn main() {
    let args = Arguments::parse();
    let result = (|| -> Result<()> {
        ensure!(
            !args.lab_ime_record || std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "IME recorder is restricted to the lab VM"
        );
        ensure!(
            !args.lab_loopback_input
                || (std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB")
                    && args.vm.as_deref().is_some_and(
                        |vm| vm.eq_ignore_ascii_case("e0e16197-dd56-4a10-9195-5ee7a155a838")
                    )),
            "--lab-loopback-input is restricted to the dedicated VM's loopback transport"
        );
        ensure!(
            args.seconds > 0 && args.seconds <= 24 * 60 * 60,
            "--seconds must be between 1 and 86400"
        );
        fs::create_dir_all(&args.out)?;
        if args.ime_style_preview {
            ime_composition::write_preview(&args.out)
        } else if let Some(path) = &args.exercise_file {
            exercise(&args, path)
        } else if args.self_test {
            self_test(&args)
        } else {
            viewer(args.clone())
        }
    })();
    if let Err(error) = result {
        let _ = fs::write(
            args.out.join("client-error.json"),
            serde_json::to_vec_pretty(&json!({"error":format!("{error:#}")})).unwrap(),
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ime_diagnostics_do_not_copy_document_text() {
        let shared = Shared {
            ime: Some(anyremote_ime_bridge::model::Context {
                surrounding: Some(anyremote_ime_bridge::model::Surrounding {
                    text: "private text".encode_utf16().collect(),
                    selection: [4, 0],
                    composition: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let snapshot = StatusSnapshot {
            shared,
            frame: None,
            running: true,
            viewport_ready: false,
        };
        let status = status_snapshot(&snapshot);
        assert_eq!(status["remote_ime"]["surrounding"]["utf16_units"], 12);
        assert!(status["remote_ime"]["surrounding"].get("text").is_none());
        assert_eq!(
            snapshot.shared.ime.unwrap().surrounding.unwrap().text.len(),
            12
        );
    }
    #[test]
    fn letterbox_excludes_status_and_maps_corner_pixels() {
        let view = letterbox(800, 600 + strip_height(96), 640, 400, 96).unwrap();
        assert_eq!(
            view,
            ViewRect {
                x: 0,
                y: 50,
                width: 800,
                height: 500
            }
        );
        assert_eq!(map_point(view, 0, 50, 640, 400), Some((0, 0)));
        assert_eq!(map_point(view, 799, 549, 640, 400), Some((639, 399)));
        assert_eq!(map_point(view, 400, 300, 640, 400), Some((320, 200)));
        assert_eq!(map_point(view, 0, 49, 640, 400), None);
        assert_eq!(map_point(view, 799, 550, 640, 400), None);
        assert_eq!(map_point(view, 800, 549, 640, 400), None);
    }
    #[test]
    fn fitting_axis_never_loses_a_pixel_to_floating_point_rounding() {
        for (source, width) in [(300, 1001), (302, 1599), (305, 800)] {
            let v = letterbox(width, width + strip_height(96), source, source, 96).unwrap();
            assert_eq!([v.x, v.y, v.width, v.height], [0, 0, width, width]);
            assert_eq!(
                map_point(v, width - 1, width - 1, source, source),
                Some((source - 1, source - 1))
            );
        }
    }
    #[test]
    fn narrow_view_maps_horizontal_letterboxing_without_overflow() {
        let view = letterbox(801, 400 + strip_height(96), 400, 800, 96).unwrap();
        assert_eq!(
            view,
            ViewRect {
                x: 300,
                y: 0,
                width: 200,
                height: 400
            }
        );
        assert_eq!(map_point(view, 499, 399, 400, 800), Some((398, 798)));
        assert_eq!(map_point(view, 299, 0, 400, 800), None);
        assert_eq!(letterbox(0, 500, 640, 400, 96), None);
        assert_eq!(letterbox(800, STRIP_HEIGHT, 640, 400, 96), None);
    }
    #[test]
    fn ordinary_and_system_keys_are_raw_and_never_translated_to_duplicate_text() {
        for message in [WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP] {
            for key in [0x41, 0x56, 0x09, 0x0d, 0x1b, 0x11, 0x12, 0x5b, 0x70, 0x87] {
                let route = key_route(message, key, 1 | (0x1e << 16), false);
                assert!(matches!(route, KeyRoute::Raw(_)));
                assert!(!route.translate());
            }
        }
    }
    #[test]
    fn local_ime_owns_composition_keys_and_preserves_translation() {
        for key in [0x41, 0x25, 0x0d, 0x08, 0x1b] {
            assert!(key_route(WM_KEYDOWN, key, 1, true).translate());
        }
        for key in [
            0x15, 0x16, 0x19, 0x1a, 0x1c, 0x1d, 0x1f, 0xe5, 0xe7, 0xf0, 0xf5,
        ] {
            assert!(key_route(WM_KEYDOWN, key, 1, false).translate());
        }
    }

    #[test]
    fn text_excludes_control_characters_and_preserves_unicode_units() {
        for value in 0..0x20 {
            assert!(!forwarded_text(value));
        }
        for value in [0x7f, 0x10000, usize::MAX] {
            assert!(!forwarded_text(value));
        }
        for value in [0x20, 0x61, 0x4e2d, 0xd83d, 0xde42] {
            assert!(forwarded_text(value));
        }
    }

    #[test]
    fn unchanged_image_requires_exact_healthy_status_and_same_source() {
        let previous = Some(FrameIdentity {
            surface: None,
            width: 624,
            height: 361,
            pid: 123,
            hwnd: 456,
            geometry_generation: 1,
        });
        let mut response = Response {
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            window: None,
            pointer_state: Default::default(),
            kind: ResponseKind::Update,
            host_timing: None,
            geometry: None,
            seq: 5,
            frame_id: 4,
            width: 0,
            height: 0,
            timestamp_100ns: 0,
            source_pid: 123,
            source_hwnd: 456,
            status: "waiting for a new WGC frame".into(),
            input_results: Vec::new(),
            cursor: None,
            caret: None,
            text_style: None,
            ime: None,
            keyboard_state: remote_wire::KeyboardState::default(),
        };
        assert!(retain_unchanged_image(&response, previous));
        assert!(!retain_unchanged_image(&response, None));
        response.source_hwnd = 789;
        assert!(!retain_unchanged_image(&response, previous));
        response.source_hwnd = 456;
        response.source_pid = 789;
        assert!(!retain_unchanged_image(&response, previous));
        response.source_pid = 123;
        for status in ["capture paused: locked", "disconnected", "waiting", ""] {
            response.status = status.into();
            assert!(!retain_unchanged_image(&response, previous));
        }
    }

    fn test_identity() -> FrameIdentity {
        FrameIdentity {
            surface: None,
            width: 624,
            height: 361,
            pid: 123,
            hwnd: 456,
            geometry_generation: 1,
        }
    }

    #[test]
    fn mouse_motion_coalesces_without_dropping_ordered_keys() {
        let identity = test_identity();
        let mut queue = InputQueue::default();
        assert!(queue.push(QueuedInput {
            event: InputEvent::Key { virtual_key: 0x25 },
            identity,
            created: Instant::now()
        }));
        for x in 0..624 {
            assert!(queue.push(QueuedInput {
                event: InputEvent::Move {
                    x,
                    y: 100,
                    width: 624,
                    height: 361,
                    geometry_generation: 1
                },
                identity,
                created: Instant::now()
            }));
        }
        assert!(queue.push(QueuedInput {
            event: InputEvent::Key { virtual_key: 0x27 },
            identity,
            created: Instant::now()
        }));
        let events: Vec<_> = queue
            .take_batch()
            .into_iter()
            .map(|input| input.event)
            .collect();
        assert_eq!(
            events,
            vec![
                InputEvent::Key { virtual_key: 0x25 },
                InputEvent::Key { virtual_key: 0x27 },
                InputEvent::Move {
                    x: 623,
                    y: 100,
                    width: 624,
                    height: 361,
                    geometry_generation: 1
                }
            ]
        );
        assert!(queue.take_batch().is_empty());
    }

    #[test]
    fn text_commit_overflow_cancels_pending_keyboard_input_without_partial_commit() {
        let mut queue = InputQueue::default();
        assert!(queue.push_text(&vec![0x61; NORMAL_QUEUE_LIMIT - 1], test_identity()));
        assert!(!queue.push_text(&[0x4e2d, 0x6587], test_identity()));
        assert!(queue.ordered.is_empty());
        assert!(queue.keyboard.reset_pending);
        assert!(!queue.keyboard.synchronized);
    }

    fn synchronized_queue() -> InputQueue {
        let mut queue = InputQueue::default();
        queue.reset_keyboard("test connection");
        let (_, flight, _) = queue.next_request(None);
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        queue
    }
    fn raw_control(down: bool) -> client_keyboard::RawKey {
        client_keyboard::RawKey::from_message(
            if down { WM_KEYDOWN } else { WM_KEYUP },
            0x11,
            1 | (0x1d << 16),
        )
    }
    #[test]
    fn full_queue_cannot_drop_raw_up_and_leave_a_modifier_owned() {
        let mut queue = synchronized_queue();
        let identity = test_identity();
        assert!(queue.raw_key(raw_control(true), Some(identity), false));
        let (_, flight, _) = queue.next_request(Some(identity));
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![raw_control(true).key],
                },
                true,
            )
            .unwrap();
        assert!(queue.push_text(&vec![0x61; NORMAL_QUEUE_LIMIT], identity));
        assert!(!queue.raw_key(raw_control(false), Some(identity), false));
        let (events, _, _) = queue.next_request(Some(identity));
        assert_eq!(events, vec![InputEvent::KeyboardReset { epoch: 2 }]);
        assert!(!queue.keyboard.synchronized);
    }
    #[test]
    fn stale_raw_up_becomes_reset_before_any_later_input() {
        let mut queue = synchronized_queue();
        let identity = test_identity();
        queue.raw_key(raw_control(true), Some(identity), false);
        let (_, flight, _) = queue.next_request(Some(identity));
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![raw_control(true).key],
                },
                true,
            )
            .unwrap();
        queue.raw_key(raw_control(false), Some(identity), false);
        queue.ordered.front_mut().unwrap().created =
            Instant::now() - STALE_AFTER - Duration::from_secs(1);
        let (events, _, dropped) = queue.next_request(Some(identity));
        assert_eq!(events, vec![InputEvent::KeyboardReset { epoch: 2 }]);
        assert_eq!(dropped, 1);
        assert!(!queue.keyboard.synchronized);
    }
    #[test]
    fn entering_local_ime_releases_remote_control_before_unicode_commit() {
        let mut queue = synchronized_queue();
        let identity = test_identity();
        queue.raw_key(raw_control(true), Some(identity), false);
        let (_, flight, _) = queue.next_request(Some(identity));
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![raw_control(true).key],
                },
                true,
            )
            .unwrap();
        queue.raw_key(
            client_keyboard::RawKey::from_message(WM_KEYDOWN, 0xe5, 1 | (0x1e << 16)),
            Some(identity),
            true,
        );
        assert!(queue.push_text(&[0x4e2d], identity));
        queue.raw_key(
            client_keyboard::RawKey::from_message(WM_KEYUP, 0xe5, 1 | (0x1e << 16)),
            Some(identity),
            true,
        );
        queue.raw_key(
            client_keyboard::RawKey::from_message(WM_KEYDOWN, 0xe5, 1 | (0x30 << 16)),
            Some(identity),
            true,
        );
        assert_eq!(
            queue.keyboard.epoch, 2,
            "local IME events must not supersede their pending reset"
        );
        let (events, flight, _) = queue.next_request(Some(identity));
        assert_eq!(events, vec![InputEvent::KeyboardReset { epoch: 2 }]);
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 2,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        let (events, _, _) = queue.next_request(Some(identity));
        assert_eq!(events, vec![InputEvent::Text { utf16: 0x4e2d }]);
        queue.raw_key(raw_control(false), Some(identity), false);
        assert!(queue.next_request(Some(identity)).0.is_empty());
    }

    #[test]
    fn ime_result_echoes_are_consumed_but_new_typing_is_preserved() {
        let mut guard = ImeEchoGuard::default();
        let text = [0x4e2d, 0x6587, 0xd83d, 0xde42];
        guard.committed(&text);
        for unit in text {
            assert!(guard.consume(unit, true));
        }
        for unit in text {
            assert!(guard.consume(unit, false));
        }
        guard.committed(&text);
        guard.new_key();
        assert!(!guard.consume(0x4e2d, false));
        assert!(!guard.consume(0x4e2d, true));
    }

    #[test]
    fn independent_ime_char_fallback_preserves_repeated_characters() {
        let mut guard = ImeEchoGuard::default();
        for _ in 0..2 {
            assert!(!guard.consume(0x54c8, true));
            guard.forwarded_ime_char(0x54c8);
        }
        assert!(guard.consume(0x54c8, false));
        assert!(guard.consume(0x54c8, false));
        assert!(!guard.consume(0x54c8, false));

        guard.committed(&[0x54c8, 0x54c8]);
        assert!(guard.consume(0x54c8, true));
        assert!(guard.consume(0x54c8, true));
        assert!(!guard.consume(0x54c8, true));
        guard.new_key();
        assert!(!guard.consume(0x54c8, false));
    }

    #[test]
    fn mixed_ime_result_and_preedit_updates_preserve_both_paths() {
        let flags = (GCS_COMPSTR.0
            | GCS_CURSORPOS.0
            | GCS_RESULTSTR.0
            | GCS_RESULTCLAUSE.0
            | GCS_RESULTREADSTR.0
            | GCS_RESULTREADCLAUSE.0) as isize;
        assert_eq!(
            composition_default_flags(flags),
            (GCS_COMPSTR.0 | GCS_CURSORPOS.0) as isize
        );
        assert!(preedit_flags(composition_default_flags(flags)));
        assert!(preedit_flags(GCS_COMPATTR.0 as isize));
        assert!(preedit_flags(GCS_CURSORPOS.0 as isize));
        assert!(!preedit_flags(GCS_RESULTSTR.0 as isize));
    }

    #[test]
    fn own_preedit_hides_only_composition_ui_and_preserves_candidates() {
        let all = 0xffff_ffff_u32 as isize;
        let updated = composition_context_flags(all);
        assert_eq!((all ^ updated) as u32, ISC_SHOWUICOMPOSITIONWINDOW);
        assert_eq!(
            updated & ISC_SHOWUICANDIDATEWINDOW as isize,
            ISC_SHOWUICANDIDATEWINDOW as isize
        );
    }

    #[test]
    fn remote_caret_scales_into_letterboxed_client_coordinates() {
        let view = ViewRect {
            x: 100,
            y: 20,
            width: 800,
            height: 400,
        };
        assert_eq!(
            map_remote_rect(
                view,
                CaretRect {
                    x: 200,
                    y: 20,
                    width: 1,
                    height: 18
                },
                400,
                200
            ),
            Some([500, 60, 502, 96])
        );
        assert_eq!(
            map_remote_rect(
                view,
                CaretRect {
                    x: -1,
                    y: 20,
                    width: 1,
                    height: 18
                },
                400,
                200
            ),
            None
        );
    }

    fn pointer_event(kind: &str, x: u32) -> InputEvent {
        match kind {
            "down" => InputEvent::PointerBegin {
                button: remote_wire::MouseButton::Left,
                gesture_id: 1,
                x,
                y: 100,
                width: 624,
                height: 361,
                geometry_generation: 1,
            },
            "up" => InputEvent::PointerButton {
                gesture_id: 1,
                button: remote_wire::MouseButton::Left,
                down: false,
            },
            _ => InputEvent::Move {
                x,
                y: 100,
                width: 624,
                height: 361,
                geometry_generation: 1,
            },
        }
    }

    fn push_test_event(queue: &mut InputQueue, event: InputEvent) {
        assert!(queue.push(QueuedInput {
            event,
            identity: test_identity(),
            created: Instant::now()
        }));
    }

    fn take_test_events(queue: &mut InputQueue) -> Vec<InputEvent> {
        queue
            .take_batch()
            .into_iter()
            .map(|input| input.event)
            .collect()
    }

    #[test]
    fn pointer_barriers_preserve_hover_drag_and_release_order() {
        let mut queue = InputQueue::default();
        for (kind, x) in [
            ("move", 10),
            ("down", 20),
            ("move", 30),
            ("move", 40),
            ("up", 50),
            ("move", 60),
        ] {
            push_test_event(&mut queue, pointer_event(kind, x));
        }
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("down", 20)]
        );
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("move", 40), pointer_event("up", 50)]
        );
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("move", 60)]
        );
    }

    #[test]
    fn quick_click_down_and_up_require_separate_responses() {
        let mut queue = InputQueue::default();
        push_test_event(&mut queue, pointer_event("down", 10));
        push_test_event(&mut queue, pointer_event("up", 10));
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("down", 10)]
        );
        assert_eq!(take_test_events(&mut queue), vec![pointer_event("up", 10)]);
    }

    #[test]
    fn multiple_buttons_wheel_and_motion_keep_their_native_order() {
        let mut queue = InputQueue::default();
        let right = InputEvent::PointerButton {
            gesture_id: 1,
            button: remote_wire::MouseButton::Right,
            down: true,
        };
        let wheel = InputEvent::Wheel {
            horizontal: true,
            delta: -30,
            geometry_generation: 1,
            x: 20,
            y: 100,
            width: 624,
            height: 361,
        };
        for event in [
            pointer_event("down", 10),
            pointer_event("move", 20),
            right.clone(),
            pointer_event("move", 30),
            wheel.clone(),
            pointer_event("up", 30),
        ] {
            push_test_event(&mut queue, event);
        }
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("down", 10)]
        );
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("move", 20), right]
        );
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("move", 30), wheel, pointer_event("up", 30)]
        );
    }

    #[test]
    fn layout_change_keeps_releases_but_discards_new_button_presses() {
        let mut queue = synchronized_queue();
        let id = test_identity();
        for down in [true, false] {
            push_test_event(
                &mut queue,
                InputEvent::PointerButton {
                    gesture_id: 1,
                    button: remote_wire::MouseButton::X2,
                    down,
                },
            );
        }
        queue.current_frame = None;
        let (events, _, dropped) = queue.next_request(None);
        assert!(events.is_empty());
        assert_eq!(dropped, 1);
        let (events, _, dropped) = queue.next_request(None);
        assert!(matches!(
            events.as_slice(),
            [InputEvent::PointerButton { down: false, .. }]
        ));
        assert_eq!(dropped, 0);
        assert!(!queue.frame_is_current(id, None));
    }

    #[test]
    fn release_has_reserved_capacity_and_cancel_removes_unsent_input() {
        let mut queue = InputQueue::default();
        push_test_event(&mut queue, pointer_event("down", 10));
        assert!(queue.push_text(&vec![0x61; NORMAL_QUEUE_LIMIT - 1], test_identity()));
        push_test_event(&mut queue, pointer_event("move", 20));
        push_test_event(&mut queue, pointer_event("up", 20));
        assert_eq!(queue.ordered.len(), MAX_QUEUED_INPUTS);
        let mut last = None;
        while !queue.ordered.is_empty() {
            last = take_test_events(&mut queue).last().cloned();
        }
        assert_eq!(last, Some(pointer_event("up", 20)));

        push_test_event(&mut queue, pointer_event("down", 10));
        push_test_event(&mut queue, pointer_event("move", 20));
        push_test_event(&mut queue, InputEvent::Text { utf16: 0x61 });
        push_test_event(&mut queue, InputEvent::CancelPointer);
        assert_eq!(
            take_test_events(&mut queue),
            vec![InputEvent::CancelPointer]
        );
        assert!(take_test_events(&mut queue).is_empty());
    }

    #[test]
    fn drag_outside_display_clamps_to_captured_app() {
        let view = ViewRect {
            x: 100,
            y: 20,
            width: 624,
            height: 361,
        };
        assert_eq!(map_clamped_point(view, -100, 10, 624, 361), Some((0, 0)));
        assert_eq!(
            map_clamped_point(view, 999, 999, 624, 361),
            Some((623, 360))
        );
        assert_eq!(map_point(view, 999, 999, 624, 361), None);
    }

    pub(super) fn geometry_for_test(
        generation: u64,
        request_generation: u64,
        width: u32,
        height: u32,
    ) -> SourceGeometry {
        SourceGeometry {
            generation,
            physical_width: width,
            physical_height: height,
            actual_dpi: 96,
            applied_viewport_request_generation: request_generation,
            requested_client_dpi: 96,
            constrained: false,
            dpi_mismatch: false,
            pending_frame: false,
            detail: String::new(),
        }
    }
    fn viewport_for_test(
        request_generation: u64,
        width: u32,
        height: u32,
        dpi: u32,
    ) -> ViewportSpec {
        ViewportSpec {
            window_mode: WindowMode::Normal,
            physical_width: width,
            physical_height: height,
            client_dpi: dpi,
            request_generation,
        }
    }
    fn image_for_geometry(geometry: SourceGeometry) -> Frame {
        let mut response = response_for_test(ResponseKind::Update, 1);
        response.width = geometry.physical_width;
        response.height = geometry.physical_height;
        response.geometry = Some(geometry);
        Frame {
            response,
            bgra: vec![].into(),
            received: Instant::now(),
            round_trip_ms: 0.0,
        }
    }
    #[test]
    fn initial_viewer_prefers_same_app_dips_at_96_and_192_dpi() {
        for dpi in [96, 144, 192] {
            let [width, height] = initial_client_size(dpi, None);
            assert_eq!(
                viewport_dimensions(width, height, dpi),
                Some((scale_dip(800, dpi) as u32, scale_dip(500, dpi) as u32))
            );
        }
        assert_eq!(
            initial_client_size(192, None),
            [1600, 1000 + strip_height(192)]
        );
    }
    #[test]
    fn fixed_content_scale_keeps_800x500_pixels_on_a_200_percent_monitor() {
        let [width, height] = initial_client_size(192, Some(100));
        assert_eq!([width, height], [800, 500 + strip_height(192)]);
        let spec = next_viewport(None, width, height, 192, Some(100)).unwrap();
        assert_eq!(spec, viewport_for_test(1, 800, 500, 96));
        assert!(next_viewport(Some(spec), width, height, 192, Some(100)).is_none());
        // Changing content scale at unchanged window size is a new layout request.
        let follow_monitor = next_viewport(Some(spec), width, height, 192, None).unwrap();
        assert_eq!(follow_monitor, viewport_for_test(2, 800, 500, 192));
        let view = letterbox(width, height, 800, 500, 192).unwrap();
        assert_eq!([view.x, view.y, view.width, view.height], [0, 0, 800, 500]);
        assert_eq!(map_point(view, 799, 499, 800, 500), Some((799, 499)));
        assert_eq!(map_point(view, 799, 500, 800, 500), None);
    }
    #[test]
    fn initial_outer_size_fits_work_area_including_negative_monitor_coordinates() {
        let current = RECT {
            left: -50,
            top: 800,
            right: 750,
            bottom: 1400,
        };
        let work = RECT {
            left: -1920,
            top: 40,
            right: 0,
            bottom: 1080,
        };
        let fitted = fit_initial_outer(current, work, [1626, 1200]).unwrap();
        assert_eq!(
            [fitted.left, fitted.top, fitted.right, fitted.bottom],
            [-1626, 40, 0, 1080]
        );
        let small = fit_initial_outer(current, work, [900, 600]).unwrap();
        assert_eq!(
            [small.left, small.top, small.right, small.bottom],
            [-900, 480, 0, 1080]
        );
        assert!(fit_initial_outer(current, RECT::default(), [900, 600]).is_none());
    }

    #[test]
    fn dpi_viewport_uses_available_pixels_and_duplicate_size_does_not_feedback() {
        let normal = next_viewport(None, 800, 600 + strip_height(96), 96, None).unwrap();
        assert_eq!(normal, viewport_for_test(1, 800, 600, 96));
        assert!(next_viewport(Some(normal), 800, 600 + strip_height(96), 96, None).is_none());
        let larger_dpi =
            next_viewport(Some(normal), 1200, 900 + strip_height(144), 144, None).unwrap();
        assert_eq!(larger_dpi, viewport_for_test(2, 1200, 900, 144));
        // Both viewports describe exactly the same 800x600 DIPs.
        assert_eq!(normal.physical_width * 144, larger_dpi.physical_width * 96);
        assert_eq!(
            normal.physical_height * 144,
            larger_dpi.physical_height * 96
        );
        assert!(
            next_viewport(Some(larger_dpi), 1200, 900 + strip_height(144), 144, None).is_none()
        );
        assert!(next_viewport(Some(larger_dpi), 0, 0, 144, None).is_none());
        let view = letterbox(1200, 900 + strip_height(144), 800, 600, 144).unwrap();
        assert_eq!(
            view,
            ViewRect {
                x: 0,
                y: 0,
                width: 1200,
                height: 900
            }
        );
        assert_eq!(map_point(view, 1199, 899, 800, 600), Some((799, 599)));
        assert!(map_point(view, 1199, 900, 800, 600).is_none());
    }
    #[test]
    fn geometry_metadata_never_relabels_old_pixels_even_after_size_aba() {
        let old = image_for_geometry(geometry_for_test(1, 1, 800, 600));
        let expected = viewport_for_test(2, 800, 600, 96);
        let mut metadata = geometry_for_test(3, 2, 800, 600);
        assert!(!geometry_ready(&old, Some(&metadata), Some(&expected)));
        metadata.pending_frame = true;
        let fresh = image_for_geometry(geometry_for_test(3, 2, 800, 600));
        assert!(!geometry_ready(&fresh, Some(&metadata), Some(&expected)));
        metadata.pending_frame = false;
        assert!(geometry_ready(&fresh, Some(&metadata), Some(&expected)));
        let superseded = viewport_for_test(3, 900, 700, 120);
        assert!(!geometry_ready(&fresh, Some(&metadata), Some(&superseded)));
        let mut constrained = metadata.clone();
        constrained.constrained = true;
        constrained.dpi_mismatch = true;
        // Host constraints are explicit, not permanent pending or invented DPI.
        assert!(geometry_ready(&fresh, Some(&constrained), Some(&expected)));
    }
    #[test]
    fn rejected_viewport_releases_pixel_and_window_state_barriers_without_relabeling_pixels() {
        let image = Arc::new(image_for_geometry(geometry_for_test(1, 1, 800, 600)));
        let mut shared = Shared {
            connected: true,
            geometry: image.response.geometry.clone(),
            frame: Some(image),
            viewport: Some(viewport_for_test(2, 900, 700, 144)),
            ..Shared::default()
        };
        assert!(shared.usable_frame().is_none());
        assert_eq!(shared.pending_viewport().unwrap().request_generation, 2);
        assert!(!shared.reject_viewport(1));
        assert!(shared.usable_frame().is_none());
        assert!(shared.reject_viewport(2));
        assert!(shared.usable_frame().is_some());
        assert!(shared.pending_viewport().is_none()); // An APP-originated mode change can now apply.
        shared.geometry.as_mut().unwrap().generation = 3;
        assert!(shared.usable_frame().is_none()); // Failed request never authorizes mismatched pixels.
        shared.geometry.as_mut().unwrap().generation = 1;
        shared.viewport = Some(viewport_for_test(3, 1000, 700, 144));
        assert!(shared.usable_frame().is_none());
        assert!(!shared.reject_viewport(2));
        assert_eq!(shared.pending_viewport().unwrap().request_generation, 3);
    }

    #[test]
    fn live_resize_coalesces_only_unsent_viewport_after_input_cleanup() {
        let mut queue = synchronized_queue();
        let identity = test_identity();
        assert!(queue.raw_key(raw_control(true), Some(identity), false));
        push_test_event(&mut queue, pointer_event("down", 100));
        push_test_event(&mut queue, InputEvent::CancelPointer);
        queue.set_viewport(viewport_for_test(1, 800, 600, 96));
        let epoch = queue.keyboard.epoch;
        queue.set_viewport(viewport_for_test(2, 900, 700, 120));
        assert_eq!(queue.keyboard.epoch, epoch);
        let (reset, _, _) = queue.next_request(None);
        assert_eq!(reset, vec![InputEvent::KeyboardReset { epoch }]);
        let (cancel, _, _) = queue.next_request(None);
        assert_eq!(cancel, vec![InputEvent::CancelPointer]);
        let (viewport, _, _) = queue.next_request(None);
        assert_eq!(
            viewport,
            vec![InputEvent::Viewport {
                spec: viewport_for_test(2, 900, 700, 120)
            }]
        );
        assert!(queue.latest_viewport.is_none());
        assert!(queue.viewport_waiting);
    }
    #[test]
    fn same_size_new_generation_drops_old_pointer_but_preserves_release() {
        let mut queue = InputQueue::default();
        let mut current = test_identity();
        current.geometry_generation += 1;
        push_test_event(&mut queue, pointer_event("down", 100));
        let (events, _, dropped) = queue.next_request(Some(current));
        assert!(events.is_empty());
        assert_eq!(dropped, 1);
        push_test_event(&mut queue, pointer_event("up", 100));
        let (events, _, dropped) = queue.next_request(Some(current));
        assert_eq!(events, vec![pointer_event("up", 100)]);
        assert_eq!(dropped, 0);
    }

    pub(super) fn response_for_test(kind: ResponseKind, seq: u64) -> Response {
        Response {
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            window: None,
            pointer_state: Default::default(),
            kind,
            seq,
            frame_id: 1,
            width: 0,
            height: 0,
            timestamp_100ns: 0,
            source_pid: 123,
            source_hwnd: 456,
            status: "streaming".into(),
            input_results: vec![],
            keyboard_state: remote_wire::KeyboardState {
                epoch: 1,
                synchronized: true,
                pressed: vec![],
            },
            host_timing: None,
            geometry: None,
            cursor: None,
            caret: None,
            text_style: None,
            ime: None,
        }
    }
    fn stage_request(queue: &mut InputQueue, seq: u64) {
        let (events, flight, _) = queue.next_request(Some(test_identity()));
        queue.in_flight = Some(SentBatch {
            seq,
            events,
            flight,
            commits: vec![],
            sent: Instant::now(),
        });
    }
    fn accept_shell_test_ack(queue: &mut InputQueue, seq: u64, accepted: bool) {
        let mut response = response_for_test(ResponseKind::Ack, seq);
        response.keyboard_state.epoch = queue.keyboard.epoch;
        response.input_results = queue.in_flight.as_ref().unwrap().events.iter().map(|_| {
            remote_wire::InputResult { accepted, detail: if accepted { "released" } else { "denied" }.into() }
        }).collect();
        queue.accept_ack(&response).unwrap();
    }

    #[test]
    fn shell_cannot_take_input_until_old_inflight_and_both_releases_are_acknowledged() {
        let mut queue = synchronized_queue();
        push_test_event(&mut queue, pointer_event("down", 100));
        stage_request(&mut queue, 1);
        queue.begin_shell_boundary(test_identity());
        assert!(!queue.shell_boundary_ready());
        accept_shell_test_ack(&mut queue, 1, true);
        assert!(!queue.shell_boundary_ready());
        stage_request(&mut queue, 2);
        assert!(matches!(queue.in_flight.as_ref().unwrap().events.as_slice(), [InputEvent::KeyboardReset { .. }]));
        accept_shell_test_ack(&mut queue, 2, true);
        assert!(!queue.shell_boundary_ready());
        stage_request(&mut queue, 3);
        assert!(matches!(queue.in_flight.as_ref().unwrap().events.as_slice(), [InputEvent::CancelPointer]));
        assert!(!queue.shell_boundary_ready());
        accept_shell_test_ack(&mut queue, 3, true);
        assert!(queue.shell_boundary_ready());
        assert!(!queue.push_text(&[0x4e2d], test_identity()));
        assert!(!queue.push(QueuedInput { event:pointer_event("down", 40), identity:test_identity(), created:Instant::now() }));
        queue.end_shell_boundary();
        assert!(queue.push_text(&[0x4e2d], test_identity()));
    }

    #[test]
    fn rejected_release_cannot_grant_shell_input_ownership() {
        let mut queue = synchronized_queue();
        queue.begin_shell_boundary(test_identity());
        stage_request(&mut queue, 1);
        accept_shell_test_ack(&mut queue, 1, false);
        assert!(queue.shell_boundary_failed);
        assert!(!queue.shell_boundary_ready());
    }

    #[test]
    fn activating_click_waits_for_focus_handoff_and_later_blur_discards_it() {
        let mut queue = synchronized_queue();
        queue.begin_shell_boundary(test_identity());
        queue.set_shell_admission(true);
        assert!(queue.push(QueuedInput { event:pointer_event("down", 40), identity:test_identity(), created:Instant::now() }));
        assert!(queue.push(QueuedInput { event:pointer_event("up", 40), identity:test_identity(), created:Instant::now() }));
        assert_eq!(queue.shell_deferred_input.len(), 2);
        stage_request(&mut queue, 1);
        accept_shell_test_ack(&mut queue, 1, true);
        stage_request(&mut queue, 2);
        accept_shell_test_ack(&mut queue, 2, true);
        assert!(queue.shell_boundary_ready());
        assert!(queue.ordered.is_empty());
        queue.end_shell_boundary();
        assert_eq!(queue.take_batch()[0].event, pointer_event("down", 40));
        assert_eq!(queue.take_batch()[0].event, pointer_event("up", 40));

        queue.begin_shell_boundary(test_identity());
        queue.set_shell_admission(true);
        assert!(queue.push_text(&[0x4e2d], test_identity()));
        queue.set_shell_admission(false);
        queue.end_shell_boundary();
        assert!(!queue.ordered.iter().any(|input| matches!(input.event, InputEvent::Text { .. })));
    }

    #[test]
    fn discarded_shell_keys_preserve_physical_releases_and_held_blockers() {
        let mut queue = synchronized_queue();
        assert!(queue.raw_key(raw_control(true), Some(test_identity()), false));
        queue.begin_shell_boundary(test_identity());
        queue.set_shell_admission(true);
        assert!(queue.raw_key(raw_control(false), Some(test_identity()), false));
        queue.set_shell_admission(false);
        assert_eq!(queue.keyboard.evidence()["blocked_physical_keys"], 0);
        assert!(!queue.ordered.iter().any(|input| matches!(input.event, InputEvent::KeyEvent { .. })));

        queue.set_shell_admission(true);
        assert!(queue.raw_key(raw_control(true), Some(test_identity()), false));
        queue.set_shell_admission(false);
        assert_eq!(queue.keyboard.evidence()["blocked_physical_keys"], 1);
        queue.raw_key(raw_control(false), Some(test_identity()), false);
        assert_eq!(queue.keyboard.evidence()["blocked_physical_keys"], 0);
    }

    #[test]
    fn overflowing_shell_buffer_still_observes_the_rejected_key_up() {
        let mut queue = synchronized_queue();
        assert!(queue.raw_key(raw_control(true), Some(test_identity()), false));
        queue.begin_shell_boundary(test_identity());
        queue.set_shell_admission(true);
        assert!(queue.push_text(&vec![0x61; NORMAL_QUEUE_LIMIT], test_identity()));
        assert!(!queue.raw_key(raw_control(false), Some(test_identity()), false));
        assert!(queue.shell_boundary_failed);
        assert!(queue.shell_deferred_input.is_empty());
        assert_eq!(queue.keyboard.evidence()["blocked_physical_keys"], 0);
    }

    #[test]
    fn first_shell_boundary_can_verify_identity_before_deferred_viewport_settles() {
        let geometry = geometry_for_test(1, 1, 800, 500);
        let mut shared = Shared {
            connected: true,
            frame: Some(Arc::new(image_for_geometry(geometry.clone()))),
            geometry: Some(geometry),
            viewport: Some(viewport_for_test(2, 1600, 1000, 192)),
            ..Default::default()
        };
        assert!(shared.usable_frame().is_none());
        let verified = Cell::new(false);
        let identity = shell_preview::cleanup_identity(&shared, 456, 123, &verified)
            .unwrap().unwrap();
        assert!(verified.get());
        assert_eq!((identity.hwnd, identity.pid, identity.width, identity.height), (456, 123, 0, 0));
        assert!(shell_preview::cleanup_identity(&shared, 456, 999, &Cell::new(false)).is_err());
        shared.connected = false;
        assert!(shell_preview::cleanup_identity(&shared, 456, 123, &verified).unwrap().is_none());
    }
    #[test]
    fn root_updates_do_not_reset_dialog_keys_and_dialog_epoch_change_does() {
        let mut queue = synchronized_queue();
        let root = test_identity();
        let key = remote_wire::SurfaceKey {
            id: 7,
            generation: 1,
        };
        let auxiliary = FrameIdentity {
            surface: Some(key),
            hwnd: 789,
            ..root
        };
        queue.current_frame = Some(root);
        queue.surface_frames.insert(key.id, auxiliary);
        queue.raw_key(raw_control(true), Some(auxiliary), false);
        assert_eq!(queue.keyboard_identity, Some(auxiliary));
        queue.observe_update(&response_for_test(ResponseKind::Update, 0), Some(root));
        assert!(!queue.keyboard.reset_pending);
        let (events, _, _) = queue.next_request(Some(root));
        assert!(matches!(
            events.as_slice(),
            [InputEvent::KeyEvent { down: true, .. }]
        ));
        assert_eq!(queue.request_targets, [Some(key)]);
        let mut moved = response_for_test(ResponseKind::Update, 0);
        moved.surface = Some(remote_wire::SurfaceKey {
            generation: 2,
            ..key
        });
        queue.observe_update(&moved, None);
        assert!(queue.keyboard.reset_pending);
        assert!(!queue.frame_is_current(auxiliary, Some(root)));
    }

    #[test]
    fn key_release_can_follow_focus_from_root_to_dialog() {
        let mut queue = synchronized_queue();
        let root = test_identity();
        let dialog = FrameIdentity {
            surface: Some(remote_wire::SurfaceKey {
                id: 7,
                generation: 1,
            }),
            hwnd: 789,
            ..root
        };
        queue.surface_frames.insert(7, dialog);
        assert!(queue.raw_key(raw_control(true), Some(root), false));
        assert!(queue.raw_key(raw_control(false), Some(dialog), false));
        assert!(!queue.keyboard.reset_pending);
        let (events, _, dropped) = queue.next_request(Some(root));
        assert_eq!(dropped, 0);
        assert!(matches!(
            events.as_slice(),
            [
                InputEvent::KeyEvent { down: true, .. },
                InputEvent::KeyEvent { down: false, .. }
            ]
        ));
        assert_eq!(queue.request_targets, [None, dialog.surface]);
    }

    #[test]
    fn closing_popup_revokes_pixels_and_input_even_if_native_handle_is_reused() {
        let mut scene = ClientScene::default();
        let mut queue = synchronized_queue();
        let key = remote_wire::SurfaceKey {
            id: 7,
            generation: 1,
        };
        let identity = FrameIdentity {
            surface: Some(key),
            ..test_identity()
        };
        let mut update = response_for_test(ResponseKind::Update, 0);
        update.scene_revision = 1;
        update.surfaces = vec![remote_wire::SurfaceInfo {
            key,
            pid: 123,
            hwnd: 456,
            owner: 111,
            rect: [0, 0, 624, 361],
            dpi: 96,
            title: "Popup".into(),
            enabled: true,
            no_activate: false,
            focused: true,
            ready: true,
            maximized: false,
        }];
        scene.observe_roster(&update, &mut queue);
        scene
            .states
            .insert(7, Arc::new(Mutex::new(Shared::default())));
        queue.surface_frames.insert(7, identity);
        queue.raw_key(raw_control(true), Some(identity), false);
        update.scene_revision = 2;
        update.surfaces[0].key.id = 8; // New lifetime, same HWND and dimensions.
        scene.observe_roster(&update, &mut queue);
        assert!(!scene.states.contains_key(&7));
        assert!(!queue.frame_is_current(identity, Some(test_identity())));
        assert!(queue.keyboard.reset_pending);
        update.scene_revision = 1;
        update.surfaces[0].key = key;
        scene.observe_roster(&update, &mut queue);
        assert_eq!(scene.roster[0].key.id, 8); // Old frame cannot resurrect it.
    }

    #[test]
    fn update_cannot_consume_inflight_and_ack_uses_sent_keyboard_snapshot() {
        let mut queue = synchronized_queue();
        let identity = test_identity();
        queue.raw_key(raw_control(true), Some(identity), false);
        stage_request(&mut queue, 10);
        queue.raw_key(raw_control(false), Some(identity), false);
        let update = response_for_test(ResponseKind::Update, 10);
        assert!(queue.accept_ack(&update).is_err());
        assert!(queue.in_flight.is_some());
        queue.observe_update(&update, Some(identity));
        assert!(queue.in_flight.is_some());
        let mut ack = response_for_test(ResponseKind::Ack, 10);
        ack.keyboard_state.pressed = vec![raw_control(true).key];
        ack.input_results.push(remote_wire::InputResult {
            accepted: true,
            detail: "down".into(),
        });
        let (_, error) = queue.accept_ack(&ack).unwrap();
        assert!(error.is_none());
        assert!(queue.keyboard.synchronized);
        assert_eq!(queue.ordered.len(), 1);
        stage_request(&mut queue, 11);
        ack.seq = 11;
        ack.keyboard_state.pressed.clear();
        queue.accept_ack(&ack).unwrap();
        assert!(!queue.keyboard.has_ownership());
    }
    #[test]
    fn rejected_reset_waits_for_recovery_instead_of_spinning() {
        let mut queue = InputQueue::default();
        queue.reset_keyboard("connect");
        stage_request(&mut queue, 1);
        let mut ack = response_for_test(ResponseKind::Ack, 1);
        ack.keyboard_state.synchronized = false;
        ack.input_results.push(remote_wire::InputResult {
            accepted: false,
            detail: "locked".into(),
        });
        queue.accept_ack(&ack).unwrap();
        assert!(queue.reset_suspended);
        assert!(!queue.keyboard.reset_pending);
        assert!(!queue.push_text(&[0x4e2d], test_identity()));
        queue.observe_update(
            &response_for_test(ResponseKind::Update, 1),
            Some(test_identity()),
        );
        assert!(queue.keyboard.reset_pending);
        assert!(!queue.reset_suspended);
        assert!(!queue.keyboard.synchronized);
    }
    #[test]
    fn stale_push_cannot_reopen_reset_barrier_or_invalidate_newer_ack() {
        let mut queue = synchronized_queue();
        queue.last_ack_seq = 20;
        let mut update = response_for_test(ResponseKind::Update, 19);
        update.keyboard_state.synchronized = false;
        queue.observe_update(&update, Some(test_identity()));
        assert!(queue.keyboard.synchronized);
        update.seq = 20;
        update.keyboard_state.epoch = 0;
        queue.observe_update(&update, Some(test_identity()));
        assert!(queue.keyboard.synchronized);
        update.keyboard_state.epoch = 1;
        queue.observe_update(&update, Some(test_identity()));
        assert!(queue.keyboard.reset_pending);
        assert!(!queue.keyboard.synchronized);
        update.keyboard_state.epoch = 2;
        update.keyboard_state.synchronized = true;
        queue.observe_update(&update, Some(test_identity()));
        assert!(!queue.keyboard.synchronized);
    }
    #[test]
    fn static_frame_does_not_expire_without_network_events() {
        let mut response = response_for_test(ResponseKind::Update, 1);
        response.width = 1;
        response.height = 1;
        response.geometry = Some(geometry_for_test(1, 1, 1, 1));
        let mut state = Shared {
            geometry: response.geometry.clone(),
            connected: true,
            frame: Some(Arc::new(Frame {
                response,
                bgra: vec![0; 4].into(),
                received: Instant::now() - Duration::from_secs(3600),
                round_trip_ms: 0.0,
            })),
            ..Shared::default()
        };
        assert!(state.usable_frame().is_some());
        state.connected = false;
        assert!(state.usable_frame().is_none());
    }
    #[test]
    fn repainting_a_static_frame_does_not_inflate_its_delivery_latency() {
        let mut state = Shared::default();
        state.clock.observe(
            anyremote_probe::frame_latency::ClockReply {
                client_send_us: 0,
                server_receive_us: 100,
            },
            100,
            200,
        );
        let mut response = response_for_test(ResponseKind::Update, 1);
        response.frame_id = 10;
        response.host_timing = Some(remote_wire::HostTiming {
            capture_started_us: Some(1000),
            ..Default::default()
        });
        let mut frame = Frame {
            response,
            bgra: vec![0; 4].into(),
            received: Instant::now(),
            round_trip_ms: 0.0,
        };
        state.record_submission(&frame, 6000);
        assert_eq!(
            state
                .submission_latency
                .as_ref()
                .unwrap()
                .capture_to_submit_ms,
            5.0
        );
        state.record_submission(&frame, 1_000_000);
        assert_eq!(
            state
                .submission_latency
                .as_ref()
                .unwrap()
                .capture_to_submit_ms,
            5.0
        );
        frame.response.frame_id += 1;
        frame
            .response
            .host_timing
            .as_mut()
            .unwrap()
            .capture_started_us = Some(1_000_000);
        state.record_submission(&frame, 1_008_000);
        assert_eq!(
            state
                .submission_latency
                .as_ref()
                .unwrap()
                .capture_to_submit_ms,
            8.0
        );
    }
    #[test]
    fn display_metric_requires_confirmation_and_cannot_fall_back_to_submission() {
        use anyremote_probe::presentation_feedback::{Feedback, Submission};
        let mut state = Shared::default();
        state.clock.observe(
            anyremote_probe::frame_latency::ClockReply {
                client_send_us: 0,
                server_receive_us: 100,
            },
            100,
            200,
        );
        state.display_feedback(Feedback::Displayed {
            submission: Submission {
                frame_id: 10,
                source_us: Some(1000),
                submit_us: 6000,
            },
            display_us: 16000,
            present_count: 1,
        });
        assert_eq!(
            state.frame_latency.as_ref().unwrap().source_to_display_ms,
            15.0
        );
        state.display_feedback(Feedback::Unavailable("display geometry changed"));
        assert!(state.frame_latency.is_none());
        state.display_feedback(Feedback::Displayed {
            submission: Submission {
                frame_id: 10,
                source_us: Some(1000),
                submit_us: 600000,
            },
            display_us: 616000,
            present_count: 1,
        });
        assert!(
            state.frame_latency.is_none(),
            "Device recreation must not resample the same old image"
        );
    }
    #[test]
    fn queued_input_wakes_an_idle_sender_without_polling() {
        let signal = Arc::new(InputSignal::default());
        let worker_signal = signal.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut queue = worker_signal.queue.lock().unwrap();
            ready_tx.send(()).unwrap();
            while queue.ordered.is_empty() {
                let (next, wait) = worker_signal
                    .ready
                    .wait_timeout(queue, Duration::from_secs(2))
                    .unwrap();
                queue = next;
                assert!(
                    !wait.timed_out(),
                    "input mutation failed to wake waiting sender"
                );
            }
            queue.ordered.len()
        });
        ready_rx.recv().unwrap();
        signal
            .lock()
            .unwrap()
            .push_text(&[0x4e2d, 0x6587], test_identity());
        assert_eq!(reader.join().unwrap(), 2);
    }
    #[test]
    fn whole_commit_trace_follows_every_actual_split_batch() {
        let mut queue = synchronized_queue();
        let created = Instant::now();
        assert!(queue.push_text_at(&[0x4e2d; 40], test_identity(), created));
        queue.commit_tags.insert(created, "whole-commit".into());
        let (first, _, _) = queue.next_request(Some(test_identity()));
        assert_eq!(first.len(), 32);
        assert_eq!(queue.request_commit_ids, ["whole-commit"]);
        let (second, _, _) = queue.next_request(Some(test_identity()));
        assert_eq!(second.len(), 8);
        assert_eq!(queue.request_commit_ids, ["whole-commit"]);
        assert!(queue.commit_tags.is_empty());
    }
    #[test]
    fn diagnostic_clear_uses_raw_transitions_and_refuses_held_keys() {
        let mut queue = synchronized_queue();
        assert!(queue.diagnostic_clear(test_identity(), "clear-1"));
        let (events, flight, _) = queue.next_request(Some(test_identity()));
        assert_eq!(events.len(), 6);
        assert_eq!(queue.request_commit_ids, ["clear-1"]);
        assert!(
            events
                .iter()
                .all(|event| matches!(event, InputEvent::KeyEvent { .. }))
        );
        queue
            .keyboard
            .acknowledge(
                &flight,
                &remote_wire::KeyboardState {
                    epoch: 1,
                    synchronized: true,
                    pressed: vec![],
                },
                true,
            )
            .unwrap();
        assert!(queue.keyboard.idle_for_diagnostic());
        queue.raw_key(raw_control(true), Some(test_identity()), false);
        assert!(!queue.diagnostic_clear(test_identity(), "clear-2"));
    }
    #[test]
    fn click_discards_pending_offscreen_hover_but_up_keeps_drag_motion() {
        let mut queue = InputQueue::default();
        push_test_event(&mut queue, pointer_event("move", 623));
        push_test_event(&mut queue, pointer_event("down", 10));
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("down", 10)]
        );
        push_test_event(&mut queue, pointer_event("move", 30));
        push_test_event(&mut queue, pointer_event("up", 40));
        assert_eq!(
            take_test_events(&mut queue),
            vec![pointer_event("move", 30), pointer_event("up", 40)]
        );
    }

    pub(super) fn telemetry_without_writer(capture_paints: bool) -> Telemetry {
        Telemetry {
            started: Instant::now(),
            queue: Mutex::new(DiagnosticQueue::default()),
            ready: Condvar::new(),
            dropped: AtomicU64::new(0),
            status_coalesced: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            capture_paints,
            pixel_samples: false,
            images_pending: AtomicU64::new(0),
        }
    }
    #[test]
    fn status_pressure_cannot_discard_timing_evidence() {
        let telemetry = telemetry_without_writer(false);
        for seq in 0..64 {
            telemetry.trace("test", json!({"seq":seq}));
        }
        for _ in 0..1000 {
            telemetry.status(&Shared::default(), true);
        }
        assert_eq!(telemetry.evidence_dropped(), 0);
        assert_eq!(telemetry.status_coalesced.load(Ordering::Relaxed), 999);
        let queue = telemetry.queue.lock().unwrap();
        assert_eq!(queue.traces.len(), 64);
        assert!(queue.latest_status.is_some());
        assert_eq!(queue.traces.back().unwrap().value["seq"], 63);
        drop(queue);
        telemetry.trace("bounded_overflow", json!({}));
        assert_eq!(telemetry.evidence_dropped(), 1);
    }
    #[test]
    fn diagnostic_capture_requires_a_live_explicit_run_and_finish_is_bound() {
        let mut capture = DiagnosticCapture::default();
        let now = Instant::now();
        assert!(capture.paint_id().is_none());
        capture.begin("one".into(), now);
        assert_eq!(capture.paint_id().as_deref(), Some("one"));
        assert!(!capture.finish("another"));
        assert!(capture.finish("one"));
        assert!(capture.finish("one"));
        assert!(capture.paint_id().is_none());
        capture.begin("two".into(), now);
        assert!(capture.finish("one")); // idempotence must not stop a newer run
        assert_eq!(capture.paint_id().as_deref(), Some("two"));
        assert_eq!(
            capture.expire(now + Duration::from_secs(6)).as_deref(),
            Some("two")
        );
        assert!(capture.paint_id().is_none());
    }
    #[test]
    fn production_never_retains_pixels_and_diagnostic_image_bound_is_honest() {
        let mut response = response_for_test(ResponseKind::Update, 1);
        response.width = 1;
        response.height = 1;
        let frame = Arc::new(Frame {
            response,
            bgra: vec![1, 2, 3, 4].into(),
            received: Instant::now(),
            round_trip_ms: 0.0,
        });
        let production = telemetry_without_writer(false);
        production.offer(DiagnosticRecord {
            value: json!({"commit_id":"explicit"}),
            frame: Some(frame.clone()),
        });
        assert!(production.queue.lock().unwrap().traces[0].frame.is_none());
        let diagnostic = telemetry_without_writer(true);
        for _ in 0..3 {
            diagnostic.offer(DiagnosticRecord {
                value: json!({"commit_id":"explicit"}),
                frame: Some(frame.clone()),
            });
        }
        let queue = diagnostic.queue.lock().unwrap();
        assert_eq!(queue.traces.len(), 3);
        assert!(queue.traces[0].frame.is_some());
        assert!(queue.traces[2].frame.is_none());
        assert_eq!(queue.traces[2].value["image_dropped"], true);
        assert_eq!(queue.traces[2].value["evidence_dropped_before"], 1);
        assert_eq!(diagnostic.images_pending.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn viewer_defaults_do_not_require_an_exercise_file() {
        assert!(Arguments::try_parse_from(["client", "--ime-style-preview", "--out", "o"]).is_ok());
        assert!(Arguments::try_parse_from(["client", "--out", "o"]).is_err());
        assert!(
            Arguments::try_parse_from([
                "client",
                "--vm",
                "a",
                "--service",
                "b",
                "--token-file",
                "t",
                "--out",
                "o"
            ])
            .is_ok()
        );
        assert_eq!(
            display_status("streaming"),
            display_status("waiting for a new WGC frame")
        );
    }
}

#[cfg(test)]
#[path = "../client_surface_tests.rs"]
mod surface_tests;
