use crate::{
    applications::Applications,
    attachment::{ActiveAttachment, DesktopInputOwner, DesktopView, ViewResources, WindowView},
    desktop_stream::DesktopStream,
    family::Catalog,
    fixture::Fixture,
    input_broker::InputBroker,
    media_process::{MediaProcess, Output},
    native,
    text::TextHost,
    window_stream::WindowStream,
    windows_session::Authority,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    ActivationOutcome, CleanupResult, Command, ControlRequest, DisplayInfo, ErrorCode, Failure,
    InputCommand, InputOutcome, InputRequest, LeaseState, RequestId, RetirementReason, ServerEvent,
    SessionState, ViewInfo, ViewTarget, WindowInfo, WindowRole, media::VideoFrame,
};
use anyremote_windows_control::{
    DesktopInputController, DisplayTracker, InputController, TrackedDisplay, TrackedWindow,
    WindowSnapshot, WindowTracker,
};
use anyremote_windows_video::Cancellation;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED},
    System::Threading::{GetCurrentThreadId, INFINITE},
    UI::WindowsAndMessaging::*,
};

const WAKE: u32 = WM_APP + 41;

mod app_integration;
mod audio;
mod catalog_asset_changes;
mod catalog_assets;
mod cleanup;
#[cfg(test)]
pub(crate) use cleanup::tests::native_test_desktop;
mod desktop_access;
mod desktop_integration;
pub(crate) mod desktop_state;
mod exchange;
mod high_input;
mod hit_test;
mod media_routes;
mod microphone;
mod parallel_views;
mod window_mode;
pub(crate) use exchange::Permit as ExchangePermit;
#[cfg(test)]
mod recovery_tests;
mod session_integration;
mod shell_attention;
mod stall_watchdog;
mod text_integration;
mod viewport;
mod viewport_placement;
mod viewport_resize;
use cleanup::CleanupRecovery;

fn probe_host_video_codecs(software: bool) -> Vec<anyremote_session::media::VideoCodec> {
    let mut codecs = Vec::new();
    let hevc_available = !software
        && anyremote_windows_graphics::Device::new(
            anyremote_windows_graphics::DevicePolicy::Hardware,
        )
        .ok()
        .is_some_and(|device| {
            anyremote_windows_video::probe_hardware_encoder(
                device,
                anyremote_windows_video::VideoCodec::Hevc,
            )
        });
    let prefer_hevc = std::env::var_os("ANYREMOTE_PREFER_HEVC").is_some();
    // Benchmarks on RTX hardware Media Foundation MFTs show H.264 High Profile
    // outperforms HEVC MFT on both high-DPI text sharpness (+5.8 to +14 dB)
    // and motion-video rate-distortion. Advertise H.264 first by default while
    // keeping hardware HEVC ready when explicitly preferred.
    if hevc_available && prefer_hevc {
        codecs.push(anyremote_session::media::VideoCodec::Hevc);
    }
    codecs.push(anyremote_session::media::VideoCodec::H264);
    if hevc_available && !prefer_hevc {
        codecs.push(anyremote_session::media::VideoCodec::Hevc);
    }
    crate::diagnostic!("host video codecs advertised: {codecs:?}");
    codecs
}

pub(crate) struct VideoDelivery {
    pub frame: VideoFrame,
    pub high_priority: bool,
}

pub(crate) enum VideoTx {
    Frame(Box<VideoDelivery>),
    Retire(u64),
}

pub(crate) enum Outbound {
    Control(ServerEvent),
    Input(ServerEvent),
}
pub(crate) enum Message {
    CheckExchange {
        connection: u64,
        request: anyremote_session::exchange::Request,
        reply: oneshot::Sender<bool>,
    },
    ResolveDropTarget {
        connection: u64,
        request: anyremote_session::exchange::Request,
        reply: oneshot::Sender<Option<(isize, [i32; 2])>>,
    },
    BeginExchange {
        connection: u64,
        request: anyremote_session::exchange::Request,
        reply: oneshot::Sender<Option<ExchangePermit>>,
    },
    EndExchange {
        connection: u64,
        request: anyremote_session::exchange::Request,
    },
    AuthorizePasskey {
        reply: oneshot::Sender<Option<u64>>,
    },
    Listening,
    Connect {
        peer: String,
        events: crate::network::outbox::Sender,
        media: mpsc::Sender<VideoTx>,
        persistent_video: std::sync::Arc<std::sync::atomic::AtomicBool>,
        audio: mpsc::Sender<crate::audio::Delivery>,
        audio_datagram: Option<anyremote_session::AudioSender>,
        microphone: tokio::sync::watch::Sender<Option<crate::microphone::Route>>,
        cancellation: Cancellation,
        telemetry: Option<std::sync::Arc<crate::network::HostNetTelemetry>>,
        result: oneshot::Sender<(u64, Vec<u64>)>,
    },
    Control {
        connection: u64,
        request: ControlRequest,
    },
    Input {
        connection: u64,
        request: InputRequest,
    },
    Disconnect {
        connection: u64,
    },
    MediaSent {
        connection: u64,
        attachment: u64,
        delivered: bool,
    },
    BitrateScale {
        connection: u64,
        scale_pct: u8,
    },
    Stop,
}

#[derive(Clone)]
pub(crate) struct Bridge {
    sender: mpsc::Sender<Message>,
    thread_id: u32,
    pub(crate) session_id: u64,
    pub(crate) targets: Vec<serde_json::Value>,
    pub(crate) webauthn_pipe: Option<crate::passkey_bridge::PipeEndpoint>,
    pub(crate) uac_target: tokio::sync::watch::Receiver<Option<u64>>,
    pub(crate) clipboard_sync_enabled: bool,
    pub(crate) clipboard_sync_allowed: tokio::sync::watch::Receiver<bool>,
    pub(crate) shutdown_reason: std::sync::Arc<std::sync::Mutex<&'static [u8]>>,
}
impl Bridge {
    pub(crate) async fn stopped(&self) {
        self.sender.closed().await;
    }
    pub(crate) async fn send(&self, message: Message) -> Result<()> {
        self.sender
            .send(message)
            .await
            .context("Windows host has stopped")?;
        native::wake_thread(self.thread_id, WAKE);
        Ok(())
    }
}

pub(crate) struct Settings {
    pub(crate) launch_grants: crate::applications::LaunchGrants,
    pub(crate) windows: Vec<usize>,
    pub(crate) app_windows: Vec<usize>,
    pub(crate) fixture: bool,
    pub(crate) software: bool,
    pub(crate) desktop: bool,
    pub(crate) workspace_drag: bool,
    pub(crate) clipboard_exchange: bool,
    pub(crate) passkey: bool,
    pub(crate) app_audio: bool,
    pub(crate) microphone_endpoint: Option<String>,
    pub(crate) audio_input_pipe: Option<String>,
    pub(crate) text_service: Option<std::path::PathBuf>,
    pub(crate) launchers: Option<std::path::PathBuf>,
    pub(crate) session_control: Option<std::path::PathBuf>,
    pub(crate) input_broker: crate::input_broker::BrokerSlot,
    pub(crate) trust: Option<std::sync::Arc<anyremote_session::ServerTrust>>,
}

struct Client {
    peer: String,
    events: crate::network::outbox::Sender,
    media: mpsc::Sender<VideoTx>,
    persistent_video: std::sync::Arc<std::sync::atomic::AtomicBool>,
    audio: crate::audio::DirectAudioTx,
    microphone: tokio::sync::watch::Sender<Option<crate::microphone::Route>>,
    cancellation: Cancellation,
    telemetry: Option<std::sync::Arc<crate::network::HostNetTelemetry>>,
}
struct Activation {
    connection: u64,
    request: RequestId,
    attachment: u64,
    target: TrackedWindow,
    /// Bounded protocol settle deadline when `SetForegroundWindow` returned
    /// `true` but `GetForegroundWindow()` has not switched cross-process yet.
    /// Woken immediately by `EVENT_SYSTEM_FOREGROUND` WinEvents.
    settle_deadline: Option<Instant>,
    deadline: Instant,
}

const ACTIVATION_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);

fn should_wait_for_activation_settle(
    foreground: bool,
    settle_deadline: Option<Instant>,
    now: Instant,
) -> bool {
    !foreground && settle_deadline.is_some_and(|deadline| now < deadline)
}
struct ObservationRecovery {
    started: Instant,
    next: Instant,
    cleanup_started: bool,
}
impl ObservationRecovery {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            next: now,
            cleanup_started: false,
        }
    }

    fn retry(&mut self, now: Instant) -> bool {
        if now.duration_since(self.started) >= Duration::from_secs(1) {
            return false;
        }
        self.next = (now + Duration::from_millis(10)).min(self.started + Duration::from_secs(1));
        true
    }
}
struct Runtime {
    tracker: WindowTracker,
    catalog: Catalog,
    eligibility_cache: native::desktop_windows::EligibilityCache,
    directory_cache: crate::family::DirectoryInfoCache,
    display_generation: u64,
    observed: u64,
    force_catalog_observe: bool,
    last_observe_at: Option<Instant>,
    deferred_observe_at: Option<Instant>,
    observation_generation: u64,
    observed_desktop_revision: Option<u64>,
    announced: HashMap<u64, WindowInfo>,
    clients: HashMap<u64, Client>,
    state: SessionState,
    active: Option<ActiveAttachment>,
    retained_drag: Option<crate::attachment::RetainedDrag>,
    drag_boosted_attachment: Option<u64>,
    parallel: parallel_views::Views,
    pending_attaches: parallel_views::attach_wait::AttachWait,
    media_routes: media_routes::Routes,
    video_codecs: Vec<anyremote_session::media::VideoCodec>,
    worker: Rc<RefCell<MediaProcess>>,
    worker_error: Option<Failure>,
    diagnostics: bool,
    thread_id: u32,
    failed_clients: Vec<u64>,
    activation: Option<Activation>,
    workspace_launch: Option<app_integration::PendingLaunch>,
    elevating_launches: HashMap<u64, app_integration::ElevatingLaunch>,
    launch_handoffs: HashMap<u64, app_integration::LaunchHandoff>,
    handoff_adopted_apps: std::collections::BTreeMap<u64, anyremote_session::AppInfo>,
    viewport: viewport::Viewports,
    hit_tests: hit_test::Worker,
    input_scene_generation: u64,
    assets: catalog_assets::Assets,
    asset_changes: Option<catalog_asset_changes::Changes>,
    attention: Option<shell_attention::Observer>,
    observation_recovery: Option<ObservationRecovery>,
    catalog_fault: Option<Failure>,
    text: TextHost,
    applications: Applications,
    application_fault: Option<Failure>,
    authority: Authority,
    input_desktop: desktop_state::Observer,
    last_desktop_recheck_at: Option<Instant>,
    desktop_ready_revision: Option<u64>,
    desktop_ready_announced: Option<u64>,
    last_ordinary_owner: Option<u64>,
    uac_target: tokio::sync::watch::Sender<Option<u64>>,
    clipboard_sync_allowed: tokio::sync::watch::Sender<bool>,
    shutdown_reason: std::sync::Arc<std::sync::Mutex<&'static [u8]>>,
    tray: crate::tray::TrayHost,
    notifications: crate::notifications::NotificationHost,
    media_controls: crate::media_controls::MediaControlsHost,
    occluded_attachments: HashSet<u64>,
    last_tray_interaction: Option<TrayInteractionHint>,
    cursor: crate::cursor::Watcher,
    displays: DisplayTracker,
    desktop_authorized: bool,
    workspace_drag: bool,
    clipboard_exchange: exchange::Exchanges,
    allow_passkey: bool,
    app_audio: bool,
    audio: crate::audio::Audio,
    pending_audio_starts: HashMap<(u64, u64), audio::PendingStart>,
    next_tray_audio_attachment: u64,
    microphone: crate::microphone::Microphone,
    microphone_endpoint: Option<String>,
    session_microphone: Option<crate::microphone::SessionMicrophone>,
    display_targets: Vec<TrackedDisplay>,
    announced_displays: Vec<DisplayInfo>,
    display_fault: Option<Failure>,
    display_recovery: Option<ObservationRecovery>,
    cleanup_recovery: Option<CleanupRecovery>,
    input_broker: Option<Rc<RefCell<InputBroker>>>,
    broker_work: Option<high_input::Work>,
    broker_queue: high_input::PendingRequests,
    broker_attempt: u64,
    broker_attach_wait: Option<high_input::AttachWait>,
    last_stall_dump: Option<Instant>,
    last_hover_wheel_reject_log: Option<Instant>,
    watchdog: Option<stall_watchdog::Watchdog>,
    trust: Option<std::sync::Arc<anyremote_session::ServerTrust>>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.clipboard_exchange.cancel();
        if self.diagnostics {
            native::trace("runtime_drop_begin", None);
        }
        for client in self.clients.values() {
            let _ = client.cancellation.cancel();
        }
        for (_, view) in std::mem::take(&mut self.parallel.parked) {
            if let Err(error) = view.retire(&mut self.state) {
                crate::diagnostic!("parallel view teardown: {error:#}");
            }
        }
        if let Some(broker) = &self.input_broker {
            broker.borrow_mut().shutdown();
        }
        if let Some(mut retained) = self.retained_drag.take() {
            if let Err(error) = retained.release_native() {
                crate::diagnostic!("retained drag teardown: {error:#}");
            }
            let _ = self.state.begin_release(retained.origin_attachment);
            let _ = self.state.confirm_released(retained.origin_attachment);
        }
        if let Some(active) = self.active.take() {
            let text = self.text.revoke(active.identity.id);
            match active.retire(&mut self.state, text) {
                Ok(CleanupResult::Complete) => {}
                Ok(CleanupResult::Pending { error }) => {
                    crate::diagnostic!(
                        "native cleanup pending during attachment teardown: {}",
                        error.message
                    );
                }
                Err(error) => crate::diagnostic!("attachment teardown: {error:#}"),
            }
        }
        // Input teardown never waits on capture or GPU resources. Worker shutdown
        // has a process deadline, including synchronous OS/driver calls.
        if self.diagnostics {
            native::trace("media_shutdown_begin", None);
        }
        self.media_routes.shutdown();
        if self.diagnostics {
            native::trace("media_shutdown_end", None);
            native::trace("runtime_drop_end", None);
        }
    }
}
pub(crate) fn run(
    settings: Settings,
    ready: std::sync::mpsc::SyncSender<Result<Bridge>>,
) -> Result<()> {
    let _apartment = native::Apartment::new()?;
    let initialized = (|| -> Result<_> {
        let dpi = native::PhysicalPixels::new()?;
        // SAFETY: initialize this runtime's queue before callbacks or network tasks post wakeups.
        let thread_id = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        let fixture = settings.fixture.then(Fixture::new).transpose()?;
        let authority = Authority::new(settings.session_control.as_deref())?;
        let input_desktop = desktop_state::Observer::new(authority.info().windows_session_id)?;
        ensure!(
            settings
                .input_broker
                .generation()
                .is_none_or(|generation| settings.desktop
                    && authority.allowed()
                    && generation == authority.info().generation),
            "input helper does not match current session authority"
        );
        let pruned_legacy_props = anyremote_windows_control::prune_stale_legacy_properties();
        if pruned_legacy_props > 0 {
            crate::diagnostic!(
                "reclaimed {pruned_legacy_props} stale legacy AnyRemote window properties on startup"
            );
        }
        let tracker = WindowTracker::new()?;
        let mut catalog = Catalog::default();
        let applications = Applications::new(
            settings.launchers.as_deref(),
            thread_id,
            WAKE,
            settings.launch_grants,
        )?;
        let mut handles: Vec<_> = settings
            .app_windows
            .into_iter()
            .map(|h| (h, true))
            .chain(settings.windows.into_iter().map(|h| (h, false)))
            .collect();
        if let Some(fixture) = &fixture {
            handles.extend(fixture.windows().iter().map(|h| (h.0 as usize, true)));
        }
        ensure!(
            !handles.is_empty() || applications.configured() || settings.desktop,
            "provide window, desktop, fixture or application authorization"
        );
        for (hwnd, process_windows) in handles {
            let target = tracker.track(HWND(hwnd as *mut _))?;
            crate::diagnostic!(
                "{}",
                serde_json::json!({"event":"target","window_id":target.id().value(),"hwnd":hwnd})
            );
            catalog.authorize(target, process_windows)?;
        }
        let session_id =
            u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())?.max(1);
        let ready_targets=catalog.members.values().map(|member|serde_json::json!({"window_id":member.target.id().value(),"app_id":member.app_id,"hwnd":member.target.hwnd().0 as usize})).collect();
        let worker = Rc::new(RefCell::new(MediaProcess::new(
            settings.software,
            settings.fixture,
            thread_id,
            WAKE,
        )?));
        let (uac_tx, uac_rx) = tokio::sync::watch::channel(None);
        let clipboard_sync_enabled = settings.clipboard_exchange && !settings.fixture;
        let initial_clipboard_sync_allowed = clipboard_sync_enabled
            && authority.allowed()
            && input_desktop.current().state == anyremote_session::InputDesktopState::DefaultActive;
        let (clipboard_sync_tx, clipboard_sync_rx) =
            tokio::sync::watch::channel(initial_clipboard_sync_allowed);
        let shutdown_reason: std::sync::Arc<std::sync::Mutex<&'static [u8]>> =
            std::sync::Arc::new(std::sync::Mutex::new(b"session closed"));
        let tray = crate::tray::TrayHost::new(settings.desktop && authority.allowed())?;
        let notifications =
            crate::notifications::NotificationHost::new(settings.desktop && authority.allowed())?;
        let media_controls =
            crate::media_controls::MediaControlsHost::new(settings.desktop && authority.allowed())?;
        let mut runtime = Runtime {
            tracker,
            catalog,
            eligibility_cache: Default::default(),
            directory_cache: Default::default(),
            display_generation: 0,
            observed: 0,
            force_catalog_observe: false,
            last_observe_at: None,
            deferred_observe_at: None,
            observation_generation: 0,
            observed_desktop_revision: None,
            announced: HashMap::new(),
            clients: HashMap::new(),
            state: SessionState::new(session_id)?,
            active: None,
            retained_drag: None,
            drag_boosted_attachment: None,
            parallel: Default::default(),
            media_routes: media_routes::Routes::new(
                worker.clone(),
                settings.software,
                settings.fixture,
                thread_id,
            ),
            video_codecs: probe_host_video_codecs(settings.software),
            worker,
            worker_error: None,
            diagnostics: settings.fixture,
            thread_id,
            failed_clients: Vec::new(),
            activation: None,
            workspace_launch: None,
            elevating_launches: HashMap::new(),
            launch_handoffs: HashMap::new(),
            handoff_adopted_apps: std::collections::BTreeMap::new(),
            viewport: viewport::Viewports::default(),
            hit_tests: hit_test::Worker::new(thread_id)?,
            input_scene_generation: 0,
            assets: catalog_assets::Assets::new(settings.software)?,
            asset_changes: match catalog_asset_changes::Changes::new() {
                Ok(changes) => Some(changes),
                Err(error) => {
                    // Optional metadata hints never prevent input cleanup or
                    // explicit, strongly validated asset requests.
                    crate::diagnostic!("catalog asset observer: {error:#}");
                    None
                }
            },
            observation_recovery: None,
            pending_attaches: Default::default(),
            catalog_fault: None,
            text: TextHost::new(settings.text_service),
            applications,
            application_fault: None,
            authority,
            input_desktop,
            last_desktop_recheck_at: None,
            desktop_ready_revision: None,
            desktop_ready_announced: None,
            last_ordinary_owner: None,
            uac_target: uac_tx,
            clipboard_sync_allowed: clipboard_sync_tx,
            shutdown_reason: std::sync::Arc::clone(&shutdown_reason),
            tray,
            notifications,
            media_controls,
            occluded_attachments: HashSet::new(),
            last_tray_interaction: None,
            cursor: crate::cursor::Watcher::default(),
            displays: DisplayTracker::new()?,
            desktop_authorized: settings.desktop,
            workspace_drag: settings.workspace_drag && settings.desktop,
            clipboard_exchange: exchange::Exchanges::new(settings.clipboard_exchange),
            allow_passkey: settings.passkey,
            app_audio: settings.app_audio,
            audio: crate::audio::Audio::new()?,
            pending_audio_starts: HashMap::new(),
            next_tray_audio_attachment: audio::TRAY_AUDIO_ATTACHMENT_BASE,
            microphone: crate::microphone::Microphone::new()?,
            microphone_endpoint: settings.microphone_endpoint,
            session_microphone: settings.audio_input_pipe.as_deref().and_then(|pipe| {
                match crate::microphone::SessionMicrophone::connect(pipe) {
                    Ok(mic) => {
                        crate::diagnostic!("session microphone bridge connected: {pipe}");
                        Some(mic)
                    }
                    Err(error) => {
                        crate::diagnostic!(
                            "session microphone bridge unavailable ({pipe}): {error:#}"
                        );
                        None
                    }
                }
            }),
            display_targets: Vec::new(),
            attention: match shell_attention::Observer::new() {
                Ok(observer) => Some(observer),
                Err(error) => {
                    crate::diagnostic!("Shell attention unavailable: {error:#}");
                    None
                }
            },
            announced_displays: Vec::new(),
            display_fault: None,
            display_recovery: None,
            cleanup_recovery: None,
            input_broker: None,
            broker_work: None,
            broker_queue: high_input::PendingRequests::default(),
            broker_attempt: 1,
            broker_attach_wait: None,
            last_stall_dump: None,
            last_hover_wheel_reject_log: None,
            watchdog: Some(stall_watchdog::Watchdog::start()),
            trust: settings.trust,
        };
        let (sender, receiver) = mpsc::channel(64);
        // The startup slot retains C across every fallible native allocation.
        // Only a completely initialized runtime takes terminal responsibility.
        runtime.input_broker = settings
            .input_broker
            .take()
            .map(|broker| Rc::new(RefCell::new(broker)));
        let webauthn_pipe = settings
            .passkey
            .then(|| runtime.authority.webauthn_pipe())
            .flatten();
        Ok((
            dpi,
            fixture,
            runtime,
            receiver,
            Bridge {
                sender,
                thread_id,
                session_id,
                targets: ready_targets,
                webauthn_pipe,
                uac_target: uac_rx,
                clipboard_sync_enabled,
                clipboard_sync_allowed: clipboard_sync_rx,
                shutdown_reason,
            },
        ))
    })();
    let (_dpi, _fixture, mut runtime, mut receiver, bridge) = match initialized {
        Ok(value) => value,
        Err(error) => {
            let message = format!("{error:#}");
            let _ = ready.send(Err(error));
            anyhow::bail!("{message}");
        }
    };
    let ready_delivered = ready.send(Ok(bridge)).is_ok();
    runtime.observe_displays(true);
    let loop_result = (|| -> Result<()> {
        ensure!(
            ready_delivered,
            "host readiness receiver ended before runtime handoff"
        );
        loop {
            runtime.set_stage(stall_watchdog::Stage::ObserveAuthority, 0);
            runtime.observe_authority()?;
            runtime.set_stage(stall_watchdog::Stage::ObserveInputDesktop, 0);
            runtime.observe_input_desktop(false)?;
            runtime.set_stage(stall_watchdog::Stage::PollBroker, 0);
            runtime.poll_broker();
            if runtime.authority.stopping() || runtime.authority.should_restart_direct_session() {
                if runtime.authority.should_restart_direct_session() {
                    crate::diagnostic!(
                        "DirectDesktop Windows session is active and unlocked again; exiting cleanly for fresh host run"
                    );
                }
                break;
            }
            let mut stop = false;
            let mut boundary_message = false;
            let batch_started = Instant::now();
            for index in 0..64 {
                if index > 0 && batch_started.elapsed() >= Duration::from_millis(16) {
                    // Yield to PeekMessageW, viewport settling, and video
                    // dispatch when a burst of control messages is slow;
                    // `!receiver.is_empty()` below immediately re-enters.
                    break;
                }
                let Ok(message) = receiver.try_recv() else {
                    break;
                };
                if matches!(message, Message::Stop) {
                    stop = true;
                    break;
                }
                if requires_boundary_desktop_observe(&message) {
                    boundary_message = true;
                    runtime.set_stage(stall_watchdog::Stage::ObserveAuthority, 0);
                    runtime.observe_authority()?;
                    runtime.set_stage(stall_watchdog::Stage::ObserveInputDesktop, 0);
                    runtime.observe_input_desktop(false)?;
                }
                if matches!(message, Message::Listening) {
                    runtime.authority.mark_ready()?;
                }
                runtime.message(message);
            }
            if stop {
                break;
            }
            let mut dispatched_non_wake = false;
            runtime.set_stage(stall_watchdog::Stage::DispatchMessage, 0);
            // SAFETY: dispatch only this thread's messages, including native WGC item lifecycle.
            unsafe {
                let mut msg = MSG::default();
                // Keep native cleanup and supervision deadlines reachable even
                // when callbacks continuously enqueue more local messages.
                for _ in 0..64 {
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    if msg.message == WM_QUIT {
                        stop = true;
                        break;
                    }
                    if msg.message != WAKE {
                        dispatched_non_wake = true;
                        DispatchMessageW(&msg);
                    }
                }
            }
            if stop {
                break;
            }
            // Forward ready encoded video frames from `media_worker` to QUIC
            // before running desktop catalog discovery so 60–66 Hz animations
            // never wait behind WinEvent `discover()` scans.
            runtime.set_stage(stall_watchdog::Stage::MainVideo, 0);
            runtime.video();
            if boundary_message || dispatched_non_wake {
                runtime.set_stage(stall_watchdog::Stage::ObserveAuthority, 0);
                runtime.observe_authority()?;
            }
            runtime.set_stage(stall_watchdog::Stage::MainObserveApps, 0);
            runtime.observe_apps(false);
            runtime.set_stage(stall_watchdog::Stage::ObserveInputDesktop, 0);
            const DESKTOP_RECHECK_INTERVAL: Duration = Duration::from_millis(250);
            let recheck_desktop = boundary_message
                || runtime.input_desktop.current().state
                    != anyremote_session::InputDesktopState::DefaultActive
                || runtime
                    .last_desktop_recheck_at
                    .is_none_or(|last| last.elapsed() >= DESKTOP_RECHECK_INTERVAL);
            if recheck_desktop {
                runtime.last_desktop_recheck_at = Some(Instant::now());
            }
            runtime.observe_input_desktop(recheck_desktop)?;
            runtime.set_stage(stall_watchdog::Stage::MainObserveDisplays, 0);
            runtime.observe_displays(false);
            runtime.hit_tests.poll_shield();
            runtime.set_stage(stall_watchdog::Stage::MainObserve, 0);
            runtime.observe_background();
            runtime.set_stage(stall_watchdog::Stage::MainHeldMoves, 0);
            runtime.expire_pending_thread_drag();
            runtime.expire_retained_drag();
            runtime.advance_launch_handoffs();
            runtime.advance_held_moves();
            runtime.announce_attention();
            runtime.set_stage(stall_watchdog::Stage::MainPollText, 0);
            runtime.poll_text();
            runtime.set_stage(stall_watchdog::Stage::MainLayoutAndCleanup, 0);
            let layout_finished = runtime.advance_window_layout();
            runtime.advance_parked_placements(layout_finished);
            runtime.poll_cleanup(layout_finished);
            if runtime.authority.allowed() {
                runtime.restore_workspace_displays().ok();
            }
            runtime.confirm_session_cleanup()?;
            if runtime.authority.should_restart_direct_session() {
                crate::diagnostic!(
                    "DirectDesktop Windows session is active and unlocked again; exiting cleanly for fresh host run"
                );
                break;
            }
            runtime.advance_window_attaches();
            runtime.advance_view_selection();
            runtime.complete_activation();
            runtime.complete_hit_test();
            runtime.complete_assets();
            runtime.set_stage(stall_watchdog::Stage::MainAudio, 0);
            runtime.advance_audio();
            runtime.advance_microphone();
            runtime.confirm_input_desktop();
            runtime.advance_elevating_launches();
            runtime.sync_uac_target();
            runtime.set_stage(stall_watchdog::Stage::MainTrayAndCursor, 0);
            runtime.advance_tray();
            runtime.advance_notifications();
            runtime.advance_media_controls();
            runtime.advance_cursor();
            runtime.announce_asset_changes();
            runtime.set_stage(stall_watchdog::Stage::MainViewport, 0);
            runtime.advance_window_mode();
            runtime.advance_viewport();
            runtime.advance_workspace_launch();
            if runtime.media_routes.has_pending_work() {
                runtime.set_stage(stall_watchdog::Stage::MainVideo, 0);
                runtime.video();
            }
            runtime.set_stage(stall_watchdog::Stage::MainDisconnectFailed, 0);
            for connection in std::mem::take(&mut runtime.failed_clients) {
                runtime.disconnect(connection);
            }
            if !receiver.is_empty() {
                continue;
            }
            let mut events = vec![runtime.tracker.change_event()];
            events.push(runtime.assets.event());
            events.push(runtime.tray.event());
            events.push(runtime.notifications.event());
            events.push(runtime.media_controls.event());
            events.extend(runtime.audio.wait_handles());
            events.extend(runtime.microphone.wait_handles());
            if let Some(session_mic) = &runtime.session_microphone {
                events.push(session_mic.wait_handle());
            }
            events.extend(runtime.text.event());
            events.extend(runtime.authority.handles());
            events.extend(
                runtime
                    .input_broker
                    .as_ref()
                    .map(|broker| broker.borrow().event()),
            );
            runtime.set_stage(stall_watchdog::Stage::IdleWait, 0);
            // SAFETY: tracker and text session retain these borrowed event handles;
            // this actor cannot drop either while waiting. Messages wake input work.
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&events),
                    runtime.wait_timeout(),
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if result == WAIT_FAILED {
                return Err(windows::core::Error::from_thread().into());
            }
        }
        Ok(())
    })();
    if runtime.diagnostics {
        native::trace("native_loop_stopped", None);
    }
    runtime.watchdog.take();
    let retirement = runtime.retire_for_shutdown();
    let connections: Vec<_> = runtime.clients.keys().copied().collect();
    for connection in connections {
        runtime.disconnect(connection);
    }
    // Retire network admission even while coordinated native cleanup waits for
    // late proof or Stop. The runtime retains the independent proof owners.
    drop(receiver);
    if let Some(broker) = &runtime.input_broker {
        broker.borrow_mut().shutdown();
    }
    let cleanup = runtime.finish_cleanup();
    let input_cleanup = InputController::recover_pending().context("final native input cleanup");
    let session_cleanup = runtime.confirm_session_cleanup();
    // Every actor exit, including observer/event failures, reaches the same
    // native teardown. Preserve the triggering error without skipping cleanup.
    loop_result
        .and(retirement)
        .and(cleanup)
        .and(input_cleanup)
        .and(session_cleanup)
}

impl Runtime {
    fn set_stage(&self, stage: stall_watchdog::Stage, detail: u64) {
        if let Some(watchdog) = &self.watchdog {
            watchdog.enter(stage, detail);
        }
    }

    fn wait_timeout(&self) -> u32 {
        self.activation
            .as_ref()
            .map(|a| a.settle_deadline.map_or(a.deadline, |s| s.min(a.deadline)))
            .into_iter()
            .chain(self.observation_recovery.as_ref().map(|r| r.next))
            .chain(self.held_move_deadline())
            .chain(self.pending_thread_drag_deadline())
            .chain(self.retained_drag_deadline())
            .chain(self.display_recovery.as_ref().map(|r| r.next))
            .chain(self.viewport.deadline())
            .chain(self.workspace_launch.as_ref().map(|launch| launch.next))
            .chain(self.launch_handoff_deadline())
            .chain(self.view_selection_deadline())
            .chain(self.window_attach_deadline())
            .chain(self.audio_start_deadline())
            .chain(self.cleanup_recovery.as_ref().and_then(|r| r.next()))
            .chain(self.media_routes.deadline())
            .chain(
                self.input_broker
                    .as_ref()
                    .and_then(|broker| broker.borrow().deadline()),
            )
            .chain(self.broker_attach_wait.as_ref().map(|wait| wait.deadline))
            .chain(self.hit_tests.shield_deadline())
            .chain(self.cursor.deadline())
            .chain(self.deferred_observe_at)
            .min()
            .map_or(INFINITE, |deadline| {
                timeout_ms_until(deadline, Instant::now())
            })
    }
    fn require_observed(&mut self) -> Result<()> {
        for attempt in 0..3 {
            self.observe();
            if self.check_observed().is_ok() {
                return Ok(());
            }
            if attempt == 2 || !self.window_revision_advanced() {
                break;
            }
        }
        self.check_observed()
    }

    fn window_revision_advanced(&self) -> bool {
        self.catalog_fault.is_none()
            && self.observation_recovery.is_none()
            && self.observed_desktop_revision == self.desktop_catalog_revision()
            && self.observed != self.tracker.revision()
    }

    fn finish_key_observation(&mut self, connection: u64, request: u64) -> Result<()> {
        // Focus changes can post a WinEvent just after a complete catalog read.
        // Take one fresh observation before consuming the input sequence. The
        // native receiver still validates the focused window for each key.
        if !self.window_revision_advanced() {
            return self.check_observed();
        }
        let previous = self.observed;
        self.observe();
        let result = self.check_observed();
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event": "keyboard_catalog_refresh", "connection_id": connection, "request_id": request,
                "previous_revision": previous, "observed_revision": self.observed, "ready": result.is_ok(),
            })
        );
        result
    }

    fn check_observed(&self) -> Result<()> {
        if self.catalog_fault.is_some()
            || self.observation_recovery.is_some()
            || self.observed != self.tracker.revision()
            || self.observed_desktop_revision != self.desktop_catalog_revision()
        {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        Ok(())
    }

    fn emit(&mut self, connection: u64, event: Outbound) {
        if let Some(client) = self.clients.get(&connection) {
            match client.events.reserve(event) {
                Ok(permit) => {
                    if let Outbound::Control(control) = permit.event()
                        && let Some(observer) = &mut self.attention
                    {
                        // The reservation guarantees this directory event is
                        // queued, before any later attention hint on this stream.
                        observer.delivered(connection, control);
                    }
                    permit.send();
                }
                Err(err) => {
                    let _ = client.cancellation.cancel();
                    if !self.failed_clients.contains(&connection) {
                        crate::diagnostic!(
                            "client outbox {err:?}; retiring connection={connection}"
                        );
                        self.failed_clients.push(connection);
                    }
                }
            }
        }
    }
    fn control_event(&mut self, connection: u64, event: ServerEvent) {
        self.emit(connection, Outbound::Control(event));
    }
    fn input_event(&mut self, connection: u64, event: ServerEvent) {
        self.emit(connection, Outbound::Input(event));
    }
    fn broadcast(&mut self, event: ServerEvent) {
        for connection in self.clients.keys().copied().collect::<Vec<_>>() {
            let mut update = event.clone();
            if let ServerEvent::WindowChanged {
                window,
                root_translation,
            } = &mut update
            {
                *root_translation = self.directory_translation(connection, window);
            }
            self.control_event(connection, update);
        }
    }
    fn lease_changed(&mut self) {
        if !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            self.cleanup_recovery = None;
        }
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
    }
    fn failure(code: ErrorCode, error: impl std::fmt::Display) -> Failure {
        Failure {
            code,
            message: error.to_string(),
        }
    }

    fn message(&mut self, message: Message) {
        match message {
            Message::CheckExchange {
                connection,
                request,
                reply,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageOther, connection);
                let _ = reply.send(self.exchange_current(connection, request));
            }
            Message::ResolveDropTarget {
                connection,
                request,
                reply,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageOther, connection);
                let _ = reply.send(self.resolve_exchange_drop_target(connection, request));
            }
            Message::BeginExchange {
                connection,
                request,
                reply,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageOther, connection);
                self.begin_exchange(connection, request, reply);
            }
            Message::EndExchange {
                connection,
                request,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageOther, connection);
                self.clipboard_exchange.finish(connection, request);
            }
            Message::AuthorizePasskey { reply } => {
                self.set_stage(stall_watchdog::Stage::MessageOther, 0);
                let authorized = if !self.allow_passkey
                    || !self.authority.allowed()
                    || !self.ordinary_desktop_ready()
                {
                    None
                } else if let Some(active) = &self.active {
                    Some(active.identity.connection_id)
                } else {
                    let mut unique_peer: Option<&str> = None;
                    let mut ambiguous = false;
                    let mut newest_conn: Option<u64> = None;
                    for (&cid, client) in &self.clients {
                        match unique_peer {
                            None => unique_peer = Some(client.peer.as_str()),
                            Some(prev) if prev == client.peer => {}
                            Some(_) => {
                                ambiguous = true;
                                break;
                            }
                        }
                        newest_conn = Some(newest_conn.map_or(cid, |cur| cur.max(cid)));
                    }
                    if ambiguous { None } else { newest_conn }
                };
                let _ = reply.send(authorized);
            }
            Message::Connect {
                peer,
                events,
                media,
                persistent_video,
                audio,
                audio_datagram,
                microphone,
                cancellation,
                telemetry,
                result,
            } => {
                // Evict any half-open zombie connection(s) from the exact same
                // authenticated peer before registering the replacement so its
                // stale views never block reconnect for QUIC's 30 s idle timeout.
                let superseded: Vec<u64> = if peer.is_empty() {
                    Vec::new()
                } else {
                    self.clients
                        .iter()
                        .filter_map(|(&id, client)| (client.peer == peer).then_some(id))
                        .collect()
                };
                for &old_id in &superseded {
                    crate::diagnostic!(
                        "{}",
                        serde_json::json!({
                            "event": "peer_reconnect_evict",
                            "superseded_connection_id": old_id,
                        })
                    );
                    self.disconnect_inner(old_id, true);
                }
                match self.state.connect(peer.clone()) {
                    Ok(connection) => {
                        let direct_datagram = audio_datagram.zip(telemetry.clone());
                        let direct_audio = crate::audio::DirectAudioTx::new(direct_datagram, audio);
                        self.clients.insert(
                            connection,
                            Client {
                                peer,
                                events,
                                media,
                                persistent_video,
                                audio: direct_audio,
                                microphone,
                                cancellation,
                                telemetry,
                            },
                        );
                        if self.clients.len() == 1 {
                            // Reset codec to H.264 until the new peer explicitly
                            // negotiates HEVC via Command::ConfigureVideo.
                            self.media_routes
                                .set_video_codec(anyremote_session::media::VideoCodec::H264);
                        }
                        // Keep already-attached virtual monitors live across
                        // same-peer reconnect instead of unplugging/replugging.
                        self.rebind_workspace_displays(&superseded, connection);
                        let workspace_displays = self.open_workspace_displays(connection);
                        let exclusive_session = self.workspace_drag
                            || self
                                .authority
                                .remote_display_grant()
                                .ok()
                                .flatten()
                                .is_some();
                        self.control_event(
                            connection,
                            ServerEvent::Welcome {
                                version: anyremote_session::PROTOCOL_VERSION,
                                session_id: self.state.session_id(),
                                connection_id: connection,
                                window_close: self.authority.allowed(),
                                window_mode_control: self.authority.allowed(),
                                desktop_text: false,
                                mapped_pointer_gestures: false,
                                mapped_window_layout: self.authority.allowed(),
                                workspace_displays,
                                workspace_launch: workspace_displays,
                                exclusive_session,
                                tray_icons: self.desktop_authorized,
                                hover_pointer: self.authority.allowed(),
                                cursor_shape: self.authority.allowed(),
                                clipboard_exchange: self.clipboard_exchange.enabled,
                                clipboard_sync: self.clipboard_exchange.enabled
                                    && !self.diagnostics,
                                transfer_compression: true,
                                notifications: self.desktop_authorized,
                                media_controls: self.desktop_authorized,
                                window_occlusion: self.authority.allowed(),
                                video_config: self.authority.allowed(),
                                tray_audio: self.app_audio && self.desktop_authorized,
                                pointer_input: self.authority.allowed(),
                                client_telemetry: true,
                                client_identity: true,
                                video_codecs: self.video_codecs.clone(),
                                host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                                host_build: Some(env!("ANYREMOTE_BUILD_ID").to_owned()),
                                app_audio: self.app_audio,
                                app_audio_opus10: self.app_audio,
                                session_audio: self.app_audio && self.desktop_authorized,
                                microphone: self.microphone_endpoint.is_some()
                                    || self.session_microphone.is_some(),
                                microphone_session: self.session_microphone.is_some(),
                            },
                        );
                        if self
                            .session_microphone
                            .as_ref()
                            .is_some_and(|m| m.is_demanded())
                        {
                            self.control_event(
                                connection,
                                ServerEvent::MicrophoneDemand { active: true },
                            );
                        }
                        self.control_event(connection, self.input_desktop_event());
                        if let Some(revision) = self.announced_ready_revision() {
                            self.control_event(
                                connection,
                                ServerEvent::InputDesktopReady { revision },
                            );
                        }
                        if let Some(error) = &self.worker_error {
                            self.control_event(
                                connection,
                                ServerEvent::Fault {
                                    attachment: None,
                                    error: error.clone(),
                                },
                            );
                        }
                        if self.desktop_authorized {
                            self.tray.connect(connection);
                        }
                        self.sync_text_profile_lease();
                        let _ = result.send((connection, superseded));
                        crate::diagnostic!(
                            "{}",
                            serde_json::json!({"event":"connected","connection_id":connection})
                        );
                    }
                    Err(error) => {
                        if !superseded.is_empty()
                            && let Err(restore_error) = self.restore_workspace_displays()
                        {
                            crate::diagnostic!(
                                "workspace display restore after rejected reconnect: {restore_error:#}"
                            );
                        }
                        crate::diagnostic!("connection rejected: {error:#}");
                    }
                }
            }
            Message::Control {
                connection,
                request,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageControl, request.id.get());
                self.maybe_log_video_tx_stall(connection);
                if let Err(error) = self.control(connection, &request) {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: control_error_attachment(&request.command),
                            error: Self::failure(control_error_code(&error), error),
                        },
                    );
                }
            }
            Message::Input {
                connection,
                request,
            } => {
                self.set_stage(stall_watchdog::Stage::MessageInputOther, request.attachment);
                self.maybe_log_video_tx_stall(connection);
                self.input(connection, &request);
            }
            Message::Disconnect { connection } => {
                self.set_stage(stall_watchdog::Stage::MessageDisconnect, connection);
                self.disconnect(connection);
            }
            Message::MediaSent {
                connection,
                attachment,
                delivered,
            } => {
                if let Some(mut active) = self.view_mut(attachment)
                    && active.identity().connection_id == connection
                    && active.identity().id == attachment
                {
                    active.sent(delivered);
                }
            }
            Message::BitrateScale {
                connection,
                scale_pct,
            } => {
                if self.clients.contains_key(&connection) {
                    self.media_routes.set_bitrate_scale(scale_pct);
                }
            }
            Message::Stop | Message::Listening => {}
        }
        self.reconcile_exchange();
    }

    fn info(&self, target: &TrackedWindow, snapshot: &WindowSnapshot) -> Result<WindowInfo> {
        let mut member = self
            .catalog
            .members
            .get(&target.id().value())
            .context("retired window")?
            .clone();
        member.snapshot = snapshot.clone();
        member.info()
    }

    fn prepare_attach(&mut self) -> Result<()> {
        parallel_views::CleanupPending::check(self.advance_parked_placements(true))?;
        ensure!(
            self.worker_error.is_none(),
            "media worker is unavailable; inspect the reported capture failure"
        );
        ensure!(
            self.view_count() == 0,
            "detach the current attachment before selecting another view"
        );
        if matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            parallel_views::CleanupPending::check(self.poll_cleanup(true))?;
        }
        ensure!(
            self.broker_work.is_none()
                && self
                    .input_broker
                    .as_ref()
                    .is_none_or(|broker| broker.borrow().switch_ready()),
            "previous input helper binding has not retired"
        );
        Ok(())
    }

    fn control(&mut self, connection: u64, request: &ControlRequest) -> Result<()> {
        request.validate()?;
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        if self.desktop_blocks(connection, request) {
            return Ok(());
        }
        if self.microphone_control(connection, request)?
            || self.audio_control(connection, request)?
            || self.session_control(connection, request)?
        {
            return Ok(());
        }
        if self.defer_broker_attach(connection, request)? {
            return Ok(());
        }
        if self.app_control(connection, request)? {
            return Ok(());
        }
        if self.desktop_control(connection, request)? {
            if matches!(request.command, Command::AttachDesktop { .. }) {
                self.cancel_window_attaches(
                    connection,
                    Self::failure(ErrorCode::Busy, "a desktop view was requested"),
                );
            }
            return Ok(());
        }
        if let Command::Activate { attachment }
        | Command::Resize { attachment, .. }
        | Command::SetWindowMode { attachment, .. }
        | Command::SetWindowViewport { attachment, .. } = request.command
            && self.view_selection_from(connection, attachment)
        {
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id: request.id,
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::Busy, "view selection is pending"),
                },
            );
            return Ok(());
        }
        if matches!(
            request.command,
            Command::SelectView { .. }
                | Command::Activate { .. }
                | Command::Resize { .. }
                | Command::WindowHitTest { .. }
        ) {
            // These operations consume the APP catalog. Keyframe requests use
            // an already admitted view and remain available during catalog recovery.
            self.require_observed()?;
        }
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        match request.command.clone() {
            Command::StartAppAudio { .. }
            | Command::StartTrayAudio { .. }
            | Command::StopAppAudio { .. }
            | Command::RequestMicrophone { .. }
            | Command::StopMicrophone { .. }
            | Command::StartSessionMicrophone { .. }
            | Command::StopSessionMicrophone { .. } => unreachable!("audio handled above"),
            Command::ReadWindowAsset { window_id, kind } => {
                self.begin_asset(connection, request.id, window_id, kind)?
            }
            Command::ReadLauncherIcon { launcher_id } => {
                self.begin_launcher_icon(connection, request.id, &launcher_id)?
            }
            Command::ListWindows => {
                let mut windows = if self.desktop_authorized {
                    // A new connection needs every previously announced root,
                    // even while another window is changing. Attachment still
                    // requires a fresh observation and a live window identity.
                    self.observe();
                    if self.observed_desktop_revision == self.desktop_catalog_revision() {
                        self.announced.values().cloned().collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    self.catalog
                        .members
                        .values()
                        .map(|member| {
                            let snapshot = member.target.snapshot()?;
                            self.info(&member.target, &snapshot)
                        })
                        .collect::<Result<Vec<_>>>()?
                };
                windows.sort_unstable_by_key(|window| window.window_id);
                self.control_event(
                    connection,
                    ServerEvent::Windows {
                        request_id: request.id,
                        windows,
                    },
                );
            }
            Command::Status => self.control_event(
                connection,
                ServerEvent::Status {
                    request_id: request.id,
                    status: self.state.snapshot(),
                },
            ),
            Command::ListLaunchers
            | Command::SearchApplications { .. }
            | Command::ListApps
            | Command::LaunchApp { .. }
            | Command::LaunchExecutable { .. }
            | Command::CloseApp { .. } => unreachable!("APP commands dispatched above"),
            Command::WindowsSessionStatus | Command::ReturnLocal { .. } => {
                unreachable!("session commands dispatched above")
            }
            Command::ListDisplays | Command::AttachDesktop { .. } => {
                unreachable!("desktop commands dispatched above")
            }
            Command::Attach { window_id } => {
                self.request_window_attach(connection, request.id, window_id)?;
            }
            Command::SelectView { attachment } => {
                self.select_view(connection, request.id, attachment)?;
            }
            Command::Detach { attachment } => {
                let popup_to_dismiss = self
                    .view(attachment)
                    .and_then(|identity| identity.target.window_id())
                    .filter(|&window_id| self.catalog.is_transient_popup(window_id))
                    .and_then(|window_id| {
                        self.catalog.members.get(&window_id).map(|member| {
                            (window_id, member.target.hwnd(), member.snapshot.thread_id)
                        })
                    });
                let cleanup = self.retire(connection, attachment)?;
                if let Some((window_id, hwnd, thread_id)) = popup_to_dismiss {
                    dismiss_transient_popup(hwnd, thread_id);
                    if self.catalog.retire_transient_popup(window_id) {
                        self.observed = 0;
                    }
                }
                let pending_cleanup = !matches!(cleanup, CleanupResult::Complete);
                if pending_cleanup {
                    self.lease_changed();
                }
                self.control_event(
                    connection,
                    ServerEvent::Detached {
                        request_id: request.id,
                        attachment,
                        cleanup,
                    },
                );
                if !pending_cleanup {
                    self.lease_changed();
                }
            }
            Command::Activate { attachment } => {
                if self
                    .clients
                    .get(&connection)
                    .and_then(|c| c.telemetry.as_ref())
                    .and_then(|t| t.ms_since_video_tx())
                    .is_some_and(|ms| ms >= 2000)
                {
                    self.log_pipeline_snapshot(connection, "activate_stale_video", true);
                }
                if self.viewport.mode_request.is_some() {
                    return Err(viewport::ViewportBusy("window mode change in progress").into());
                }
                self.require_selected(connection, attachment)?;
                let active = self
                    .active
                    .as_ref()
                    .context("attachment is no longer active")?;
                let active_window_id = active.window_id()?;
                let members = self.catalog.family(active_window_id)?;
                let selected_member = crate::family::select_activation_target(&members)
                    .context("window family has no activatable surface")?;
                let target = selected_member.target.clone();
                let is_no_activate_overlay = (selected_member.floating_overlay
                    || selected_member.transient_popup)
                    && selected_member.no_activate;
                if self.activation.is_some() {
                    return Err(viewport::ViewportBusy(
                        "another activation is awaiting its observation",
                    )
                    .into());
                }
                if is_no_activate_overlay && let Ok(snapshot) = target.snapshot() {
                    let window = self.info(&target, &snapshot)?;
                    if let Some(member) = self.catalog.members.get_mut(&target.id().value()) {
                        member.snapshot = snapshot;
                    }
                    if let Some(active_mut) = self.active.as_mut() {
                        active_mut.view.refresh_frame();
                    }
                    self.control_event(
                        connection,
                        build_activation_event(request.id, attachment, window),
                    );
                    return Ok(());
                }
                if self.catalog.is_transient_popup(active_window_id)
                    && let Ok(snapshot) = target.snapshot()
                    && crate::family::transient_popup_is_foreground(&snapshot)
                {
                    let window = self.info(&target, &snapshot)?;
                    if let Some(member) = self.catalog.members.get_mut(&target.id().value()) {
                        member.snapshot = snapshot;
                    }
                    self.broadcast(ServerEvent::WindowChanged {
                        root_translation: None,
                        window: window.clone(),
                    });
                    self.control_event(
                        connection,
                        build_activation_event(request.id, attachment, window),
                    );
                    return Ok(());
                }
                let attempt = native::activate(&target, connection, request.id.get())?;
                let now = Instant::now();
                self.activation = Some(Activation {
                    connection,
                    request: request.id,
                    attachment,
                    target,
                    settle_deadline: (attempt == native::ActivationAttempt::Pending)
                        .then_some(now + ACTIVATION_SETTLE_TIMEOUT),
                    deadline: now + Duration::from_secs(3),
                });
            }
            Command::Resize { attachment, size } => {
                self.require_selected(connection, attachment)?;
                ensure!(!self.viewport.busy(), "viewport change in progress");
                if self.viewport.manages_placement() {
                    return self.begin_viewport(connection, request.id, attachment, size, None);
                }
                self.advance_input_scene("window resize started");
                let target = self
                    .active
                    .as_ref()
                    .context("attachment is no longer active")?
                    .view
                    .window()?
                    .target
                    .clone();
                let cleanup = self.release_view();
                ensure!(
                    matches!(cleanup, CleanupResult::Complete),
                    "native input cleanup remains pending: {cleanup:?}"
                );
                let size = native::resize(&target, size)?;
                self.advance_input_scene("window resize completed");
                self.control_event(
                    connection,
                    ServerEvent::Resized {
                        request_id: request.id,
                        attachment,
                        size,
                    },
                );
            }
            Command::SetWindowMode {
                attachment,
                generation,
                action,
            } => {
                self.begin_window_mode(connection, request.id, attachment, generation, action)?;
            }
            Command::SetMappedWindowLayout {
                workspace,
                generation,
                anchor,
                windows,
            } => {
                self.begin_display_window_layout(
                    connection,
                    request.id,
                    generation,
                    anchor,
                    windows,
                    workspace.as_ref(),
                )?;
            }
            Command::SetWindowViewport {
                workspace,
                attachment,
                size,
                dpi,
            } => {
                self.begin_display_viewport(
                    connection,
                    request.id,
                    attachment,
                    size,
                    Some(dpi),
                    workspace,
                )?;
            }
            Command::RequestWindowClose { attachment } => {
                self.close_mapped_root(connection, request.id, attachment)?;
            }
            Command::CloseWindow { window_id } => {
                self.close_catalog_window(connection, request.id, window_id)?;
            }
            Command::WindowHitTest {
                detached_feedback,
                presented_landings,
                layout_generation,
                attachment,
                mapping_id,
                window_id,
                point,
            } => {
                self.begin_hit_test(hit_test::Query {
                    connection,
                    request: request.id,
                    attachment,
                    mapping: mapping_id,
                    window: window_id,
                    point,
                    layout_generation,
                    presented_landings,
                    scene: self.input_scene_generation,
                })?;
                self.media_routes.detached_hit =
                    detached_feedback.then_some((connection, attachment, request.id));
            }
            Command::RequestKeyframe { attachment } => {
                let target = self.state.attachment(connection, attachment)?.target;
                let capturable = match target {
                    ViewTarget::Desktop { .. } => true,
                    ViewTarget::Window { window_id, .. } => {
                        self.catalog.members.get(&window_id).is_some_and(|member| {
                            member.snapshot.visible
                                && !member.snapshot.minimized
                                && crate::media_stream::has_valid_surface_geometry(&member.snapshot)
                        })
                    }
                };
                if capturable {
                    self.log_pipeline_snapshot(connection, "keyframe_req", false);
                }
                self.view_mut(attachment)
                    .context("attachment is no longer active")?
                    .request_keyframe();
                self.control_event(
                    connection,
                    ServerEvent::KeyframeRequested {
                        request_id: request.id,
                        attachment,
                    },
                );
            }
            Command::ListTrayIcons => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "tray observation is unavailable"
                );
                self.tray.list(connection, request.id);
            }
            Command::SetTrayIconWatch { icon_ids } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "tray observation is unavailable"
                );
                self.tray.set_watch(connection, request.id, icon_ids);
            }
            Command::ActivateTrayIcon { icon_id, action } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "tray interaction is unavailable"
                );
                if action == anyremote_session::TrayIconAction::HoverLeave {
                    if self
                        .last_tray_interaction
                        .as_ref()
                        .is_some_and(|hint| hint.action == anyremote_session::TrayIconAction::Hover)
                    {
                        self.last_tray_interaction = None;
                    }
                    self.tray.hover_leave(
                        connection,
                        request.id,
                        icon_id,
                        self.catalog.hover_popup_rects(),
                    );
                    return Ok(());
                }
                // Dismiss any still-open remote transient popup before injecting
                // the new taskbar click/hover so a lingering modal menu loop
                // cannot swallow the incoming interaction.
                let active_popups: Vec<(HWND, u32)> = self
                    .catalog
                    .members
                    .iter()
                    .filter(|(id, _)| self.catalog.is_transient_popup(**id))
                    .map(|(_, member)| (member.target.hwnd(), member.snapshot.thread_id))
                    .collect();
                for (hwnd, thread_id) in active_popups {
                    dismiss_transient_popup(hwnd, thread_id);
                }
                let dismissing_hwnds = self.catalog.transient_popup_hwnds();
                let is_popup_action = matches!(
                    action,
                    anyremote_session::TrayIconAction::ContextClick
                        | anyremote_session::TrayIconAction::Hover
                );
                let click_signal = if is_popup_action {
                    let mut pre_existing: std::collections::HashSet<isize> =
                        crate::tray::snapshot_visible_top_level_hwnds()
                            .into_iter()
                            .collect();
                    for transient_hwnd in &dismissing_hwnds {
                        pre_existing.remove(transient_hwnd);
                    }
                    let owner_pids = self.tray.icon_owner_pids(&icon_id).into_iter().collect();
                    let now = Instant::now();
                    let signal = std::sync::Arc::new(crate::tray::TrayClickSignal::default());
                    self.last_tray_interaction = Some(TrayInteractionHint {
                        connection,
                        request_id: request.id,
                        action,
                        click_signal: std::sync::Arc::clone(&signal),
                        click_completed: false,
                        owner_pids,
                        pre_existing,
                        matched_window_id: None,
                        expires_at: now + TRAY_INTERACTION_HINT_TTL,
                    });
                    Some(signal)
                } else {
                    None
                };
                self.tray.activate(
                    connection,
                    request.id,
                    icon_id,
                    action,
                    dismissing_hwnds,
                    click_signal,
                );
            }
            Command::SetNotificationWatch { enabled } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "system notification observation is unavailable"
                );
                self.notifications
                    .set_watch(connection, request.id, enabled);
            }
            Command::ActivateNotification { notification_id } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "system notification activation is unavailable"
                );
                self.notifications
                    .activate(connection, request.id, notification_id);
            }
            Command::DismissNotification { notification_id } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "system notification dismissal is unavailable"
                );
                self.notifications
                    .dismiss(connection, request.id, notification_id);
            }
            Command::SetMediaControlsWatch { enabled } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "media controls observation is unavailable"
                );
                self.media_controls
                    .set_watch(connection, request.id, enabled);
            }
            Command::InvokeMediaControl { window_id, action } => {
                ensure!(
                    self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready(),
                    "media controls interaction is unavailable"
                );
                self.media_controls
                    .invoke(connection, request.id, window_id, action)?;
            }
            Command::SetCursorWatch { enabled } => {
                ensure!(
                    self.authority.allowed(),
                    "cursor observation is unavailable"
                );
                let shape = self.cursor.set_watch(connection, enabled).unwrap_or(
                    anyremote_session::CursorShape::Standard(
                        anyremote_session::StandardCursor::Arrow,
                    ),
                );
                self.control_event(
                    connection,
                    ServerEvent::CursorChanged {
                        request_id: Some(request.id),
                        shape,
                    },
                );
            }
            Command::SetWindowOcclusion { attachments } => {
                ensure!(
                    self.authority.allowed(),
                    "window occlusion control is unavailable"
                );
                self.apply_window_occlusion(connection, &attachments);
                self.control_event(
                    connection,
                    ServerEvent::WindowOcclusionSet {
                        request_id: request.id,
                    },
                );
            }
            Command::ReportClientDiagnostics { lines } => {
                for line in lines {
                    crate::diagnostic!("[client conn={connection}] {line}");
                }
                self.control_event(
                    connection,
                    ServerEvent::ClientDiagnosticsRecorded {
                        request_id: request.id,
                    },
                );
            }
            Command::IdentifyClient { name } => {
                if let (Some(trust), Some(client)) = (&self.trust, self.clients.get(&connection)) {
                    match trust.record_client_name(&client.peer, &name) {
                        Ok(true) => {
                            crate::diagnostic!(
                                "{}",
                                serde_json::json!({
                                    "event": "client_identified",
                                    "connection_id": connection,
                                    "name": name,
                                })
                            );
                        }
                        Ok(false) => {}
                        Err(error) => {
                            crate::diagnostic!(
                                "failed to persist client identity for conn={connection}: {error:#}"
                            );
                        }
                    }
                }
                self.control_event(
                    connection,
                    ServerEvent::ClientIdentified {
                        request_id: request.id,
                    },
                );
            }
            Command::ConfigureVideo {
                codec,
                persistent_stream,
            } => {
                ensure!(
                    self.authority.allowed(),
                    "video configuration is unavailable"
                );
                let active_codec = if self.video_codecs.contains(&codec) {
                    codec
                } else {
                    anyremote_session::media::VideoCodec::H264
                };
                if let Some(client) = self.clients.get(&connection) {
                    client
                        .persistent_video
                        .store(persistent_stream, std::sync::atomic::Ordering::Release);
                }
                self.media_routes.set_video_codec(active_codec);
                crate::diagnostic!(
                    "video configured: connection={connection} codec={active_codec:?} persistent_stream={persistent_stream}"
                );
                self.control_event(
                    connection,
                    ServerEvent::VideoConfigured {
                        request_id: request.id,
                        codec: active_codec,
                        persistent_stream,
                    },
                );
            }
        }
        Ok(())
    }

    fn advance_cursor(&mut self) {
        if !self.authority.allowed() || !self.ordinary_desktop_ready() {
            return;
        }
        if let Some((connections, shape)) = self.cursor.poll(Instant::now()) {
            for connection in connections {
                self.control_event(
                    connection,
                    ServerEvent::CursorChanged {
                        request_id: None,
                        shape: shape.clone(),
                    },
                );
            }
        }
    }

    fn advance_tray(&mut self) {
        let allowed =
            self.desktop_authorized && self.authority.allowed() && self.ordinary_desktop_ready();
        self.tray.sync_allowed(allowed);
        for outcome in self.tray.drain() {
            match outcome {
                crate::tray::TrayOutcome::Listed {
                    connection,
                    request_id,
                    icons,
                } => {
                    self.control_event(connection, ServerEvent::TrayIcons { request_id, icons });
                }
                crate::tray::TrayOutcome::Changed { icons } => {
                    if allowed {
                        self.broadcast(ServerEvent::TrayIconsChanged { icons });
                    }
                }
                crate::tray::TrayOutcome::Activated {
                    connection,
                    request_id,
                    result,
                } => match result {
                    Ok(activation) => {
                        let is_popup_action = matches!(
                            activation.action,
                            anyremote_session::TrayIconAction::ContextClick
                                | anyremote_session::TrayIconAction::Hover
                        );
                        let mut popup_window_id = None;
                        if is_popup_action {
                            let now = Instant::now();
                            let matched_early = self
                                .last_tray_interaction
                                .as_ref()
                                .filter(|hint| hint.request_id == request_id)
                                .and_then(|hint| hint.matched_window_id);
                            if let Some(early_id) = matched_early {
                                self.last_tray_interaction = None;
                                popup_window_id = Some(early_id);
                                if self.catalog.update_transient_popup_anchor(
                                    early_id,
                                    activation.click_anchor,
                                ) {
                                    self.observed = 0;
                                    self.observe();
                                }
                            } else if let Some(hint) = &mut self.last_tray_interaction
                                && hint.request_id == request_id
                            {
                                hint.click_completed = true;
                                hint.click_signal.mark_started(activation.click_anchor);
                                hint.owner_pids.extend(activation.owner_pids);
                                if !activation.pre_existing_hwnds.is_empty() {
                                    let mut pre_existing: std::collections::HashSet<isize> =
                                        activation.pre_existing_hwnds.into_iter().collect();
                                    for transient_hwnd in self.catalog.transient_popup_hwnds() {
                                        pre_existing.remove(&transient_hwnd);
                                    }
                                    hint.pre_existing = pre_existing;
                                }
                                hint.expires_at = now + TRAY_INTERACTION_HINT_TTL;
                                self.observed = 0;
                                self.observe();
                                if self.last_tray_interaction.is_none() {
                                    popup_window_id = self
                                        .catalog
                                        .members
                                        .iter()
                                        .find_map(|(&id, m)| m.transient_popup.then_some(id));
                                }
                            }
                        }
                        if activation.click_ms >= 200 {
                            crate::diagnostic!(
                                "tray_activate_slow action={:?} icon={} click_ms={} dismiss_wait_ms={} fast_path={}",
                                activation.action,
                                activation.icon_id,
                                activation.click_ms,
                                activation.dismiss_wait_ms,
                                activation.fast_path
                            );
                        }
                        self.control_event(
                            connection,
                            ServerEvent::TrayIconActivated {
                                request_id,
                                icon_id: activation.icon_id,
                                anchor: activation.click_anchor,
                                popup_window_id,
                            },
                        );
                    }
                    Err(error) => {
                        crate::diagnostic!(
                            "tray_activate_err req={} err={error:#}",
                            request_id.get()
                        );
                        if self
                            .last_tray_interaction
                            .as_ref()
                            .is_some_and(|hint| hint.request_id == request_id)
                        {
                            self.last_tray_interaction = None;
                        }
                        self.control_event(
                            connection,
                            ServerEvent::Error {
                                request_id,
                                attachment: None,
                                error: Self::failure(ErrorCode::Unavailable, error),
                            },
                        );
                    }
                },
            }
        }
    }

    fn media_control_candidates(&self) -> Vec<crate::media_controls::WindowMatchCandidate> {
        let mut pid_exes: HashMap<u32, Option<String>> = HashMap::new();
        self.announced
            .values()
            .filter(|w| {
                w.role == WindowRole::Independent && !w.transient_popup && !w.floating_overlay
            })
            .map(|w| {
                let exe_filename = pid_exes
                    .entry(w.process_id)
                    .or_insert_with(|| crate::media_controls::process_exe_filename(w.process_id))
                    .clone();
                crate::media_controls::WindowMatchCandidate {
                    window_id: w.window_id,
                    app_group_id: w.app_group_id.clone(),
                    app_name: w.app_name.clone(),
                    exe_filename,
                }
            })
            .collect()
    }

    fn advance_media_controls(&mut self) {
        let allowed =
            self.desktop_authorized && self.authority.allowed() && self.ordinary_desktop_ready();
        self.media_controls.sync_allowed(allowed);
        let outcomes = self.media_controls.drain();
        let mut catalog_reconcile = !outcomes.is_empty();
        for outcome in outcomes {
            match outcome {
                crate::media_controls::MediaControlsOutcome::WatchSet {
                    connection,
                    request_id,
                    enabled,
                    available,
                    sessions,
                } => {
                    self.media_controls.update_sessions(sessions);
                    let controls = if enabled && allowed {
                        let candidates = self.media_control_candidates();
                        self.media_controls.current_for_windows(&candidates)
                    } else {
                        Vec::new()
                    };
                    self.control_event(
                        connection,
                        ServerEvent::MediaControlsWatchSet {
                            request_id,
                            enabled,
                            available,
                            controls,
                        },
                    );
                    catalog_reconcile = false;
                }
                crate::media_controls::MediaControlsOutcome::SessionsChanged {
                    connections,
                    sessions,
                } => {
                    self.media_controls.update_sessions(sessions);
                    if allowed {
                        let candidates = self.media_control_candidates();
                        if let Some(controls) = self.media_controls.reconcile_windows(&candidates) {
                            for conn in connections {
                                self.control_event(
                                    conn,
                                    ServerEvent::MediaControlsChanged {
                                        controls: controls.clone(),
                                    },
                                );
                            }
                        }
                    }
                    catalog_reconcile = false;
                }
                crate::media_controls::MediaControlsOutcome::Invoked {
                    connection,
                    request_id,
                    window_id,
                    action,
                    error,
                } => {
                    if let Some(err) = error {
                        self.control_event(
                            connection,
                            ServerEvent::Error {
                                request_id,
                                attachment: None,
                                error: Self::failure(ErrorCode::Unavailable, err),
                            },
                        );
                    } else {
                        self.control_event(
                            connection,
                            ServerEvent::MediaControlInvoked {
                                request_id,
                                window_id,
                                action,
                            },
                        );
                    }
                }
            }
        }
        if allowed && self.media_controls.has_watchers() && catalog_reconcile {
            let candidates = self.media_control_candidates();
            if let Some(controls) = self.media_controls.reconcile_windows(&candidates) {
                for conn in self.media_controls.watchers() {
                    self.control_event(
                        conn,
                        ServerEvent::MediaControlsChanged {
                            controls: controls.clone(),
                        },
                    );
                }
            }
        }
    }

    fn advance_notifications(&mut self) {
        let allowed =
            self.desktop_authorized && self.authority.allowed() && self.ordinary_desktop_ready();
        self.notifications.sync_allowed(allowed);
        for outcome in self.notifications.drain() {
            match outcome {
                crate::notifications::NotificationOutcome::WatchSet {
                    connection,
                    request_id,
                    enabled,
                    available,
                } => {
                    self.control_event(
                        connection,
                        ServerEvent::NotificationWatchSet {
                            request_id,
                            enabled,
                            available,
                        },
                    );
                }
                crate::notifications::NotificationOutcome::Posted {
                    connections,
                    notification,
                } => {
                    if allowed {
                        self.tray.notify_activity();
                        for connection in connections {
                            self.control_event(
                                connection,
                                ServerEvent::NotificationPosted {
                                    notification: notification.clone(),
                                },
                            );
                        }
                    }
                }
                crate::notifications::NotificationOutcome::Removed {
                    connections,
                    notification_id,
                } => {
                    if allowed {
                        self.tray.notify_activity();
                        for connection in connections {
                            self.control_event(
                                connection,
                                ServerEvent::NotificationRemoved { notification_id },
                            );
                        }
                    }
                }
                crate::notifications::NotificationOutcome::Activated {
                    connection,
                    request_id,
                    notification_id,
                    meta,
                    activated_by_callback,
                    activated_target_aumid,
                    error,
                } => {
                    if let Some(err) = error {
                        crate::diagnostic!(
                            "Notification activation error: conn={connection} id={notification_id} err={err}"
                        );
                        self.control_event(
                            connection,
                            ServerEvent::Error {
                                request_id,
                                attachment: None,
                                error: Self::failure(ErrorCode::Unavailable, err),
                            },
                        );
                        continue;
                    }
                    let activated_window = if activated_by_callback {
                        self.observed = 0;
                        meta.as_ref().and_then(|m| {
                            self.foreground_window_matching_notification(m, activated_target_aumid)
                                .or_else(|| {
                                    self.raise_matching_notification_window(
                                        connection,
                                        request_id,
                                        m,
                                        activated_target_aumid,
                                    )
                                })
                        })
                    } else {
                        meta.as_ref().and_then(|m| {
                            self.activate_notification_source(connection, request_id, m)
                        })
                    };
                    crate::diagnostic!(
                        "Notification activated: conn={connection} id={notification_id} aumid={} by_callback={activated_by_callback} window_id={activated_window:?}",
                        meta.as_ref()
                            .and_then(|m| m.aumid.as_deref())
                            .unwrap_or("<none>"),
                    );
                    self.control_event(
                        connection,
                        ServerEvent::NotificationActivated {
                            request_id,
                            notification_id,
                            window_id: activated_window,
                        },
                    );
                }
                crate::notifications::NotificationOutcome::Dismissed {
                    connection,
                    request_id,
                    notification_id,
                    error,
                } => {
                    if let Some(err) = error {
                        self.control_event(
                            connection,
                            ServerEvent::Error {
                                request_id,
                                attachment: None,
                                error: Self::failure(ErrorCode::Unavailable, err),
                            },
                        );
                    } else {
                        self.control_event(
                            connection,
                            ServerEvent::NotificationDismissed {
                                request_id,
                                notification_id,
                            },
                        );
                    }
                }
            }
        }
    }

    /// When the target app's own Toast `CustomActivator` (e.g. Chrome's
    /// `notification_helper.exe`) already handled the activation, check whether
    /// the current host foreground window already belongs to that app (e.g. the
    /// browser was already foreground and switched tabs in-place, or raised its
    /// target window synchronously). Returning `None` otherwise lets the client's
    /// activation-intent window pick whichever window the app raises next.
    fn foreground_window_matching_notification(
        &self,
        meta: &crate::notifications::ActivatedNotificationMeta,
        target_aumid: Option<&str>,
    ) -> Option<u64> {
        // SAFETY: read-only Win32 foreground HWND query.
        let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        if fg.0.is_null() {
            return None;
        }
        let aumid_exe = meta.aumid.as_deref().and_then(known_folder_aumid_exe_name);
        let aumid_token = meta.aumid.as_deref().and_then(aumid_fallback_token);
        let target_group_id = target_aumid
            .and_then(|aumid| crate::app_identity::taskbar_group_id(Some(aumid), None, None));
        self.catalog
            .members
            .values()
            .find(|m| {
                m.target.hwnd() == fg
                    && m.role == anyremote_session::WindowRole::Independent
                    && !m.transient_popup
                    && (m.snapshot.visible || m.snapshot.minimized)
                    && m.snapshot.enabled
                    && {
                        let group_match = meta.app_group_id.is_some()
                            && m.app_group_id.as_deref() == meta.app_group_id.as_deref();
                        let target_group_match = target_group_id.is_some()
                            && m.app_group_id.as_deref() == target_group_id.as_deref();
                        let name_match = meta
                            .app_name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .is_some_and(|name| {
                                m.app_name
                                    .as_deref()
                                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                            });
                        let exe_filename = (aumid_exe.is_some() || aumid_token.is_some())
                            .then(|| process_exe_filename(m.snapshot.pid))
                            .flatten();
                        let exe_match = aumid_exe.is_some_and(|exe| {
                            m.app_name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(exe))
                                || exe_filename
                                    .as_deref()
                                    .is_some_and(|file| file.eq_ignore_ascii_case(exe))
                        });
                        let token_match = aumid_token.is_some_and(|token| {
                            m.app_name
                                .as_deref()
                                .is_some_and(|n| normalized_app_token_matches(token, n))
                                || exe_filename
                                    .as_deref()
                                    .and_then(strip_exe_suffix)
                                    .is_some_and(|stem| normalized_app_token_matches(token, stem))
                        });
                        group_match || target_group_match || name_match || exe_match || token_match
                    }
            })
            .map(|m| m.target.id().value())
    }

    fn find_matching_notification_window(
        &self,
        meta: &crate::notifications::ActivatedNotificationMeta,
        target_aumid: Option<&str>,
    ) -> Option<(u64, TrackedWindow)> {
        let aumid_exe = meta.aumid.as_deref().and_then(known_folder_aumid_exe_name);
        let aumid_token = meta.aumid.as_deref().and_then(aumid_fallback_token);
        let target_group_id = target_aumid
            .and_then(|aumid| crate::app_identity::taskbar_group_id(Some(aumid), None, None));
        self.catalog
            .members
            .values()
            .filter(|m| {
                m.role == anyremote_session::WindowRole::Independent
                    && !m.transient_popup
                    && (m.snapshot.visible || m.snapshot.minimized)
                    && m.snapshot.enabled
            })
            .filter_map(|m| {
                let group_match = meta.app_group_id.is_some()
                    && m.app_group_id.as_deref() == meta.app_group_id.as_deref();
                let target_group_match = target_group_id.is_some()
                    && m.app_group_id.as_deref() == target_group_id.as_deref();
                let name_match = meta
                    .app_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_some_and(|name| {
                        m.app_name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    });
                let exe_filename = (aumid_exe.is_some() || aumid_token.is_some())
                    .then(|| process_exe_filename(m.snapshot.pid))
                    .flatten();
                let exe_match = aumid_exe.is_some_and(|exe| {
                    m.app_name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(exe))
                        || exe_filename
                            .as_deref()
                            .is_some_and(|file| file.eq_ignore_ascii_case(exe))
                });
                let token_match = aumid_token.is_some_and(|token| {
                    m.app_name
                        .as_deref()
                        .is_some_and(|n| normalized_app_token_matches(token, n))
                        || exe_filename
                            .as_deref()
                            .and_then(strip_exe_suffix)
                            .is_some_and(|stem| normalized_app_token_matches(token, stem))
                });
                (group_match || target_group_match || name_match || exe_match || token_match)
                    .then_some((
                        (
                            group_match || target_group_match,
                            name_match,
                            exe_match,
                            token_match,
                            !m.snapshot.minimized,
                            m.snapshot.foreground,
                            std::cmp::Reverse(m.z_order),
                            m.target.id().value(),
                        ),
                        m.target.clone(),
                    ))
            })
            .max_by_key(|(rank, _)| *rank)
            .map(|(rank, target)| (rank.7, target))
    }

    fn raise_matching_notification_window(
        &mut self,
        connection: u64,
        request_id: RequestId,
        meta: &crate::notifications::ActivatedNotificationMeta,
        target_aumid: Option<&str>,
    ) -> Option<u64> {
        let (window_id, target) = self.find_matching_notification_window(meta, target_aumid)?;
        // SAFETY: permits foreground handoff for the authorized remote target window.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                windows::Win32::UI::WindowsAndMessaging::ASFW_ANY,
            );
        }
        let _ = crate::native::activate(&target, connection, request_id.get());
        self.observed = 0;
        Some(window_id)
    }

    /// Three-tier activation when the user clicks a mirrored remote Toast:
    /// 1. Restore/focus a live matching independent window in `self.catalog`.
    /// 2. If the app is packaged (`is_packaged_aumid`), activate its AUMID on a
    ///    detached helper thread so `Runtime` never blocks on COM.
    /// 3. If a live tray icon matches (e.g. Win32 app hidden to tray), invoke
    ///    its primary click; otherwise fall back to generic AUMID activation.
    fn activate_notification_source(
        &mut self,
        connection: u64,
        request_id: RequestId,
        meta: &crate::notifications::ActivatedNotificationMeta,
    ) -> Option<u64> {
        if let Some(window_id) =
            self.raise_matching_notification_window(connection, request_id, meta, None)
        {
            return Some(window_id);
        }

        if let Some(aumid) = meta
            .aumid
            .as_deref()
            .filter(|a| crate::app_identity::is_packaged_aumid(a))
        {
            let aumid = aumid.to_owned();
            std::thread::spawn(move || {
                crate::notifications::activate_aumid_in_medium(&aumid);
            });
            return None;
        }

        let aumid_token = meta.aumid.as_deref().and_then(aumid_fallback_token);
        if let Some(icon_id) = self.tray.find_matching_icon(
            meta.app_group_id.as_deref(),
            meta.app_name.as_deref(),
            aumid_token,
        ) {
            self.tray
                .activate_internal(icon_id, anyremote_session::TrayIconAction::PrimaryClick);
            return None;
        }

        // Skip raw KnownFolder-GUID executable paths (`{GUID}\...\foo.exe`)
        // and Windows internal `app:system` toast handler IDs (`Windows.SystemToast.*`)
        // that `IApplicationActivationManager::ActivateApplication` always rejects
        // with E_INVALIDARG (0x80070057) when unregistered in AppsFolder.
        if let Some(aumid) = meta.aumid.as_deref().filter(|s| {
            !s.is_empty()
                && known_folder_aumid_exe_name(s).is_none()
                && !crate::notifications::is_non_activatable_system_toast_aumid(s)
        }) {
            let aumid = aumid.to_owned();
            std::thread::spawn(move || {
                crate::notifications::activate_aumid_in_medium(&aumid);
            });
        }
        None
    }

    /// All non-retiring cleanup (focus loss, resize and explicit release) uses
    /// the same lease transition and publishes its actual post-cleanup state.
    fn release_view(&mut self) -> CleanupResult {
        self.release_view_after(None)
    }

    fn release_view_after(&mut self, native_error: Option<anyhow::Error>) -> CleanupResult {
        if let Some(active) = &mut self.active
            && let ViewResources::Window(view) = &mut active.view
        {
            view.drag_visual_press = None;
            view.pending_thread_drag = None;
            let _ = view.stream.set_allow_translation(false);
        }
        self.cancel_held_moves(None, None, "input ownership is being released");
        // A view release ends every offered, delivered and released gesture
        // bound to it. Queued moves above already received terminal replies;
        // no later request may observe their former press or landing.
        self.hit_tests.invalidate_drag();
        if let Some(a) = &self.active {
            self.cancel_microphone_attachment(a.identity.connection_id, a.identity.id);
        }
        if matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            // Rejected queued input and repeated focus observations do not
            // revoke text or start another native release outside its scheduler.
            return self.poll_cleanup(false);
        }
        let previous_lease = self.state.snapshot().lease;
        let started = Instant::now();
        let observed = self.tracker.revision();
        let broker_notice = self.broker_notice();
        let Some(active) = &mut self.active else {
            if self.retained_drag.is_some() {
                return self.release_retained_drag();
            }
            return CleanupResult::Complete;
        };
        let previous_input = active.input_snapshot();
        let text = self.text.revoke(active.identity.id);
        let text_complete = matches!(text, CleanupResult::Complete);
        let cleanup = active.record_release(&mut self.state, text, native_error);
        if matches!(cleanup, CleanupResult::Pending { .. })
            && self.state.snapshot().lease
                == (LeaseState::Releasing {
                    attachment: active.identity.id,
                })
        {
            let mut recovery = CleanupRecovery::new(
                active.identity.id,
                started,
                observed,
                text_complete,
                broker_notice,
            );
            recovery.pending(Instant::now(), cleanup.clone());
            self.cleanup_recovery = Some(recovery);
        }
        if previous_lease != self.state.snapshot().lease
            || previous_input != active.input_snapshot()
        {
            self.publish_input_cleanup(cleanup.clone());
        }
        cleanup
    }

    /// An explicit Release may reobserve an expired cleanup attempt, without
    /// renewing its fallback budget or resending the original input.
    fn request_input_release(&mut self) -> CleanupResult {
        if let Some(input) = self
            .active
            .as_ref()
            .and_then(ActiveAttachment::broker_input)
            && let Some(broker) = &self.input_broker
            && let Err(error) = broker.borrow_mut().reobserve_cleanup(input.id())
        {
            return crate::input_broker::pending(&format!(
                "input helper cleanup observation failed: {error:#}"
            ));
        }
        if matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            self.poll_cleanup(true)
        } else {
            self.release_view()
        }
    }

    /// Publish the initial release or its eventual completion, never each retry.
    fn publish_input_cleanup(&mut self, cleanup: CleanupResult) {
        let Some(active) = &mut self.active else {
            return;
        };
        let attachment = active.identity.id;
        let connection = active.identity.connection_id;
        let Some(state) = active.input_snapshot() else {
            self.lease_changed();
            return;
        };
        let resume_after_mapping =
            matches!(cleanup, CleanupResult::Complete).then(|| active.view.last_mapping_id());
        active.view.refresh_frame();
        self.input_event(
            connection,
            ServerEvent::InputState {
                attachment,
                state,
                cleanup: Some(cleanup),
                resume_after_mapping,
            },
        );
        self.lease_changed();
    }

    fn retire(&mut self, connection: u64, attachment: u64) -> Result<CleanupResult> {
        self.state.attachment(connection, attachment)?;
        self.occluded_attachments.remove(&attachment);
        let is_parked = self.parallel.parked.contains_key(&attachment);
        if !is_parked || !self.has_active_or_pending_drag() {
            self.advance_input_scene("attachment retired");
        }
        self.cancel_held_moves(Some(connection), Some(attachment), "attachment retired");
        self.retire_view_selection(connection, attachment);
        self.forget_view_input(attachment);
        self.cancel_audio_attachment(connection, attachment);
        self.cancel_microphone_attachment(connection, attachment);
        self.clipboard_exchange.retire(connection, attachment);
        if let Some(view) = self.parallel.parked.remove(&attachment) {
            let result = view.retire(&mut self.state)?;
            let placement = self.retire_parked_placement(attachment);
            self.media_routes.retire(attachment);
            if let Some(client) = self.clients.get(&connection) {
                let _ = client.media.try_send(VideoTx::Retire(attachment));
            }
            return Ok(if result == CleanupResult::Complete {
                placement
            } else {
                result
            });
        }
        ensure!(
            self.active.as_ref().is_some_and(
                |a| a.identity.id == attachment && a.identity.connection_id == connection
            ),
            "attachment is no longer active"
        );
        self.reject_broker_queue(attachment);
        let mut text = self.text.revoke(attachment);
        if self.retire_viewport(connection, attachment)? && matches!(text, CleanupResult::Complete)
        {
            text = viewport::pending_restore();
        }
        if self.parallel.parked.is_empty() && matches!(text, CleanupResult::Complete) {
            text = self.advance_parked_placements(true);
        }
        let result = self
            .active
            .take()
            .expect("attachment checked")
            .retire(&mut self.state, text);
        self.media_routes.retire(attachment);
        if let Some(client) = self.clients.get(&connection) {
            let _ = client.media.try_send(VideoTx::Retire(attachment));
        }
        if self.drag_boosted_attachment == Some(attachment) {
            self.drag_boosted_attachment = None;
        }
        if self.diagnostics {
            native::trace("attachment_drop_end", Some(attachment));
        }
        self.sync_text_profile_lease();
        result
    }

    pub(super) fn is_desktop_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| matches!(active.view, ViewResources::Desktop(_)))
            || matches!(self.broker_work, Some(high_input::Work::Bind { .. }))
    }

    /// Keep the hidden `AnyRemote remote text` TSF TIP profile transiently
    /// enabled ONLY while at least one authorized client is connected in
    /// window mode. Full Desktop mode uses the remote desktop's own native
    /// IMEs, so the TIP must be disabled there (and when idle/disconnected) so
    /// it never clutters the remote `Win+Space` switcher or taskbar language bar.
    pub(super) fn sync_text_profile_lease(&mut self) {
        let should_enable =
            self.authority.allowed() && !self.clients.is_empty() && !self.is_desktop_active();
        if should_enable {
            self.text.acquire_profile_lease();
        } else if !self.text.has_lease() {
            self.text.release_profile_lease();
        }
    }

    fn retire_unsolicited(&mut self, reason: RetirementReason) {
        let Some(active) = &self.active else {
            return;
        };
        let (connection, attachment) = (active.identity.connection_id, active.identity.id);
        match self.retire(connection, attachment) {
            Ok(cleanup) => self.control_event(
                connection,
                ServerEvent::AttachmentRetired {
                    attachment,
                    reason,
                    cleanup,
                    retained_press: None,
                },
            ),
            Err(error) => self.control_event(
                connection,
                ServerEvent::Fault {
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::Platform, error),
                },
            ),
        }
        self.lease_changed();
    }

    fn disconnect(&mut self, connection: u64) {
        self.disconnect_inner(connection, false);
    }

    fn disconnect_inner(&mut self, connection: u64, preserve_twins: bool) {
        if self
            .clients
            .get(&connection)
            .is_some_and(|c| c.telemetry.is_some())
        {
            self.log_pipeline_snapshot(connection, "disconnect", true);
        }
        if self
            .last_tray_interaction
            .as_ref()
            .is_some_and(|hint| hint.connection == connection)
        {
            self.last_tray_interaction = None;
        }
        let had_client = self.clients.contains_key(&connection);
        let had_active = self
            .active
            .as_ref()
            .is_some_and(|active| active.identity.connection_id == connection);
        let had_parallel = self
            .parallel
            .parked
            .values()
            .any(|view| view.identity.connection_id == connection);
        if !had_client
            && !had_active
            && !had_parallel
            && self.last_ordinary_owner != Some(connection)
            && !self
                .workspace_launch
                .as_ref()
                .is_some_and(|p| p.connection == connection)
        {
            // Ignore duplicate disconnect notices after this connection was
            // already retired (e.g. concurrent failed_clients + Message::Disconnect).
            return;
        }
        if self.last_ordinary_owner == Some(connection) {
            self.last_ordinary_owner = None;
        }
        self.advance_input_scene("connection ended");
        if self
            .workspace_launch
            .as_ref()
            .is_some_and(|p| p.connection == connection)
        {
            self.workspace_launch = None;
        }
        self.forget_layout_connection(connection);
        self.drop_window_attaches(connection);
        self.cancel_held_moves(Some(connection), None, "connection ended");
        if let Some(observer) = &mut self.attention {
            observer.disconnect(connection);
        }
        self.assets.cancel(Some(connection), None);
        self.tray.disconnect(connection);
        self.notifications.disconnect(connection);
        self.media_controls.disconnect(connection);
        self.cursor.disconnect(connection);
        self.clear_connection_occlusion(connection);
        self.cancel_audio_connection(connection);
        self.cancel_microphone_connection(connection);
        self.cancel_broker_bind(connection);
        if let Some(client) = self.clients.remove(&connection) {
            let _ = client.cancellation.cancel();
        }
        if self.clients.is_empty() {
            self.media_routes.set_bitrate_scale(100);
        }
        self.retire_parallel(
            Some(connection),
            RetirementReason::Failure(Self::failure(
                ErrorCode::StaleAttachment,
                "connection retired",
            )),
        );
        if self
            .retained_drag
            .as_ref()
            .is_some_and(|r| r.connection_id == connection)
        {
            let _ = self.release_retained_drag();
        }
        if let Some(active) = &self.active
            && active.identity.connection_id == connection
        {
            let attachment = active.identity.id;
            match self.retire(connection, attachment) {
                Ok(CleanupResult::Complete) => {}
                cleanup => crate::diagnostic!(
                    "{}",
                    serde_json::json!({"event":"cleanup_pending","connection_id":connection,"result":format!("{cleanup:?}")})
                ),
            }
        }
        self.state.disconnect(connection);
        self.sync_text_profile_lease();
        if !preserve_twins && let Err(error) = self.restore_workspace_displays() {
            crate::diagnostic!("workspace display restore on disconnect: {error:#}");
        }
        self.sync_uac_target();
        self.lease_changed();
        crate::diagnostic!(
            "{}",
            serde_json::json!({"event":"disconnected","connection_id":connection,"lease":self.state.snapshot().lease})
        );
    }

    /// False is a proven prewrite observation race, with ownership unchanged.
    /// No reply/activity/press transition has been emitted in that case.
    fn input_once(&mut self, connection: u64, request: &InputRequest) -> bool {
        let release_at = self.content_release_endpoint(connection, request);
        self.input_once_at(connection, request, release_at)
    }

    fn input_once_at(
        &mut self,
        connection: u64,
        request: &InputRequest,
        release_at: Option<(
            anyremote_windows_control::WindowId,
            anyremote_windows_control::ScreenPoint,
        )>,
    ) -> bool {
        if let InputCommand::Text { epoch, command } = &request.command {
            self.set_stage(stall_watchdog::Stage::MessageInputText, request.attachment);
            self.text_input(connection, request, *epoch, command);
            return true;
        }
        if let InputCommand::Hover { mapping_id, point } = &request.command {
            self.set_stage(stall_watchdog::Stage::MessageInputHover, request.attachment);
            self.hover_input(connection, request, *mapping_id, *point, None);
            self.cursor.mark_dirty(Instant::now());
            return true;
        }
        if let InputCommand::HoverWheel {
            mapping_id,
            point,
            delta,
            horizontal,
        } = &request.command
        {
            self.set_stage(stall_watchdog::Stage::MessageInputHover, request.attachment);
            self.hover_input(
                connection,
                request,
                *mapping_id,
                *point,
                Some((*delta, *horizontal)),
            );
            self.cursor.mark_dirty(Instant::now());
            return true;
        }
        if matches!(
            request.command,
            InputCommand::PointerMove { .. }
                | InputCommand::Button { .. }
                | InputCommand::Wheel { .. }
                | InputCommand::BeginClick { .. }
                | InputCommand::BeginPointer { .. }
                | InputCommand::PointerFrame { .. }
        ) {
            self.cursor.mark_dirty(Instant::now());
        }
        if self.active.as_ref().is_some_and(|active| {
            active.identity.id == request.attachment
                && active.identity.connection_id == connection
                && active.broker_input().is_some()
        }) {
            self.broker_input_request(connection, request.clone());
            return true;
        }
        let held = if release_at.is_some() {
            self.live_held_scope()
        } else {
            self.held_motion_scope(connection, request)
        };
        let mut cleanup = None;
        let mut button_changed = false;
        let mut delivered = None;
        let mut rejection_code = ErrorCode::InputRejected;
        let previous_lease = self.state.snapshot().lease;
        let layout_up = request.gesture.is_some()
            && self.owns_layout_sample(connection, request)
            && matches!(request.command, InputCommand::Button { down: false, .. });
        // Native cleanup can release the button before the rejection is reported.
        let desktop_left_held = self.active.as_ref().is_some_and(|active| {
            active.identity.connection_id == connection
                && active.identity.id == request.attachment
                && matches!(active.view, ViewResources::Desktop(_))
                && active.view.owns_button(anyremote_input::Button::Left)
        });
        let mut is_retained_drag = self.retained_drag.as_ref().is_some_and(|r| {
            r.connection_id == connection && r.origin_attachment == request.attachment
        });
        let mut retained_up_snapshot: Option<anyremote_session::InputSnapshot> = None;
        let mut retained_up_completed = false;
        self.measure_released_motion(connection, request);
        let mut result = (|| -> Result<Option<u64>> {
            request.validate()?;
            let release_only = matches!(
                request.command,
                InputCommand::Release | InputCommand::Button { down: false, .. }
            ) || matches!(&request.command, InputCommand::Keyboard { events, .. } if events.iter().all(|e| matches!(e, anyremote_session::KeyboardEvent::KeyEvent { down: false, .. })));
            if !release_only {
                ensure!(!self.viewport.busy(), "window viewport is changing");
                ensure!(
                    self.authority.allowed(),
                    "Windows session authority was revoked"
                );
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| matches!(active.view, ViewResources::Desktop(_)))
                {
                    self.observe_displays(false);
                    ensure!(
                        self.display_fault.is_none(),
                        "display observation is unavailable"
                    );
                } else {
                    // During an active or settling same-thread window drag
                    // (primary root translating, sibling tear-out, or a
                    // RetainedDrag after the single-tab origin closed), every
                    // injected move advances desktop WinEvent revisions. The
                    // thread-drag path validates live Win32 state directly
                    // before SendInput, so skip the per-move catalog barrier.
                    let active_thread_drag = is_retained_drag
                        || (matches!(request.command, InputCommand::PointerMove { .. })
                            && self.catalog_fault.is_none()
                            && (self.thread_drag_active() || self.thread_drag_pending()));
                    // Idle pointer move and wheel input validate live Win32
                    // target geometry, foreground, and unobstructed
                    // WindowFromPoint directly before SendInput; skip the
                    // synchronous full-desktop catalog sweep per 120 Hz tick so
                    // high-frequency mouse motion and scrolling never stall on
                    // WinEvent churn.
                    let direct_idle_pointer = matches!(
                        request.command,
                        InputCommand::Wheel { .. } | InputCommand::PointerMove { .. }
                    ) && request.gesture.is_none()
                        && request.observe_root_drag.is_none()
                        && self.catalog_fault.is_none()
                        && self.observed_desktop_revision == self.desktop_catalog_revision()
                        && !self.active.as_ref().is_some_and(|active| {
                            anyremote_input::Button::ALL
                                .into_iter()
                                .any(|button| active.view.owns_button(button))
                        });
                    if !active_thread_drag && !direct_idle_pointer {
                        self.set_stage(
                            stall_watchdog::Stage::MessageInputObserve,
                            request.attachment,
                        );
                        self.observe();
                        if matches!(&request.command, InputCommand::Keyboard { events, .. }
                            if events.iter().all(|event| matches!(event, anyremote_session::KeyboardEvent::KeyEvent { .. })))
                        {
                            if let Err(error) =
                                self.finish_key_observation(connection, request.id.get())
                            {
                                if self.window_revision_advanced() {
                                    rejection_code = ErrorCode::Busy;
                                }
                                return Err(error.context(
                                    "keyboard batch not submitted during window observation",
                                ));
                            }
                        } else {
                            let allow_unrelated_churn = request.gesture.is_none()
                                && (matches!(
                                    &request.command,
                                    InputCommand::BeginClick { .. }
                                        | InputCommand::Button { down: true, .. }
                                ) || matches!(
                                    &request.command,
                                    InputCommand::Keyboard { events, .. }
                                        if matches!(
                                            events.as_slice(),
                                            [anyremote_session::KeyboardEvent::KeyboardReset { .. }]
                                        )
                                ));
                            self.settle_observation_for_input(allow_unrelated_churn)
                                .map_err(|error| {
                                    self.held_observation_error(held.as_ref(), error)
                                })?;
                        }
                    }
                    if let Some(active) = &self.active
                        && let ViewResources::Window(view) = &active.view
                    {
                        ensure!(
                            view.stream.capture_ready(),
                            "waiting for the resized window's first frame"
                        );
                    }
                }
            }
            // `self.observe()` above can discover that a dragged origin window
            // closed and promote it from `self.active` into `self.retained_drag`
            // within this very request; recompute before routing.
            is_retained_drag = self.retained_drag.as_ref().is_some_and(|r| {
                r.connection_id == connection && r.origin_attachment == request.attachment
            });
            if is_retained_drag {
                if matches!(request.command, InputCommand::Release) {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputRelease,
                        request.attachment,
                    );
                    let outcome = self.release_retained_drag();
                    let complete = matches!(outcome, CleanupResult::Complete);
                    cleanup = Some(outcome);
                    ensure!(complete, "native input cleanup remains pending");
                    return Ok(None);
                }
                if matches!(request.command, InputCommand::Button { down: false, .. })
                    && !self.ordinary_desktop_ready()
                {
                    cleanup = Some(self.release_retained_drag());
                    anyhow::bail!("window input authority ended before button release");
                }
                self.state
                    .require_gesture_control(connection, request.attachment)?;
                if let InputCommand::Keyboard { sequence, events } = &request.command {
                    let retained_epoch = self
                        .retained_drag
                        .as_ref()
                        .expect("retained drag checked")
                        .input
                        .keyboard_state()
                        .epoch;
                    let allowed =
                        crate::runtime::hit_test::owned_key_ups(&request.command, retained_epoch)
                            || crate::runtime::hit_test::drag_modifiers(
                                &request.command,
                                retained_epoch,
                            )
                            .is_some();
                    ensure!(
                        allowed,
                        "retained drag accepts only held motion, drag modifiers, owned key-ups, left release, or Release"
                    );
                    let native_events = events.iter().cloned().map(Into::into).collect::<Vec<_>>();
                    let retained = self.retained_drag.as_mut().expect("retained drag checked");
                    retained.input.keyboard(*sequence, &native_events)?;
                    return Ok(Some(*sequence));
                }
                if request.gesture.is_some() && self.layout_control_input(connection, request)? {
                    button_changed =
                        matches!(request.command, InputCommand::Button { down: false, .. });
                    if button_changed {
                        retained_up_snapshot = self
                            .retained_drag
                            .as_ref()
                            .map(crate::attachment::RetainedDrag::input_snapshot);
                        retained_up_completed = true;
                    }
                    return Ok(None);
                }
                if request.observe_root_drag.is_some()
                    && matches!(request.command, InputCommand::PointerMove { .. })
                {
                    self.anchored_drag_motion(connection, request)?;
                    return Ok(None);
                }
                if let InputCommand::Button {
                    epoch,
                    button: anyremote_session::Button::Left,
                    down: false,
                    ..
                } = request.command
                {
                    let dummy_snap = self
                        .active_drag_original()
                        .cloned()
                        .context("retained drag press missing")?;
                    let retained = self.retained_drag.as_mut().expect("retained drag checked");
                    retained.input.button(
                        epoch,
                        &dummy_snap,
                        anyremote_windows_control::ClientPoint { x: 0, y: 0 },
                        anyremote_input::Button::Left,
                        false,
                    )?;
                    button_changed = true;
                    retained_up_snapshot = Some(retained.input_snapshot());
                    retained_up_completed = true;
                    return Ok(None);
                }
                anyhow::bail!(
                    "retained drag accepts only held motion, drag modifiers, owned key-ups, left release, or Release"
                );
            }
            self.state.attachment(connection, request.attachment)?;
            ensure!(
                self.active
                    .as_ref()
                    .is_some_and(|a| a.identity.id == request.attachment
                        && a.identity.connection_id == connection),
                "attachment is not active"
            );
            if matches!(request.command, InputCommand::Release) {
                self.set_stage(
                    stall_watchdog::Stage::MessageInputRelease,
                    request.attachment,
                );
                let outcome = self.request_input_release();
                let complete = matches!(outcome, CleanupResult::Complete);
                cleanup = Some(outcome);
                ensure!(complete, "native input cleanup remains pending");
                return Ok(None);
            }
            if matches!(request.command, InputCommand::Button { down: false, .. })
                && !self.ordinary_desktop_ready()
            {
                // Revocation requests cancellation. A normal UP can commit a drop
                // in the application, even when it uses the previous frame.
                cleanup = Some(self.request_input_release());
                anyhow::bail!("window input authority ended before button release");
            }
            let resetting = matches!(&request.command, InputCommand::Keyboard { events, .. } if matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyboardReset { .. }]))
                || matches!(
                    request.command,
                    InputCommand::BeginClick { .. } | InputCommand::BeginPointer { .. }
                );
            ensure!(
                !resetting || !self.view_selection_from(connection, request.attachment),
                "view selection is pending"
            );
            self.remember_window_input(request)?;
            if resetting {
                // A new keyboard epoch invalidates the old text lease. Release
                // native keys now, then retry reset after the asynchronous text
                // cleanup event; never grant control to a stale composition.
                if self.text.generation(request.attachment).is_some() {
                    self.release_view();
                    anyhow::bail!("remote text cleanup remains pending before keyboard reset");
                }
                // A Releasing controller may have retained former family members
                // for native cleanup. Install the current grant before a new epoch.
                if self.state.snapshot().lease == LeaseState::Available
                    && let Some(active) = self.active.as_mut()
                    && let ViewResources::Window(view) = &mut active.view
                {
                    let root_id = view.target.id();
                    let members = self.catalog.family(root_id.value())?;
                    let targets = interactive_input_targets(root_id, &members);
                    view.input.set_targets(&targets)?;
                }
                self.state.claim_control(connection, request.attachment)?;
            } else {
                self.state.require_control(connection, request.attachment)?;
            }
            if request.gesture.is_some() && self.layout_control_input(connection, request)? {
                button_changed =
                    matches!(request.command, InputCommand::Button { down: false, .. });
                return Ok(None);
            }
            if request.observe_root_drag.is_some()
                && matches!(request.command, InputCommand::PointerMove { .. })
            {
                self.anchored_drag_motion(connection, request)?;
                return Ok(None);
            }
            if request.observe_root_drag.is_some()
                && matches!(
                    request.command,
                    InputCommand::BeginClick { .. } | InputCommand::Button { down: true, .. }
                )
            {
                self.recheck_caption_press(connection, request);
            }
            let drag_press = crate::attachment::DragPress {
                down: request.id,
                detached: request.observe_root_drag.is_some_and(|hit| {
                    self.media_routes.detached_hit == Some((connection, request.attachment, hit))
                }),
            };
            match &request.command {
                InputCommand::Keyboard { sequence, events } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputKeyboard,
                        request.attachment,
                    );
                    let events = events.iter().cloned().map(Into::into).collect::<Vec<_>>();
                    let active = self.active.as_mut().expect("attachment checked");
                    active.view.keyboard(*sequence, &events)?;
                    if resetting {
                        // Advance the presented mapping_id via a lightweight
                        // delta frame on static windows without forcing an IDR.
                        active.view.refresh_frame();
                    }
                    Ok(Some(*sequence))
                }
                InputCommand::BeginClick {
                    sequence,
                    epoch,
                    mapping_id,
                    point,
                    button,
                } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputBeginClick,
                        request.attachment,
                    );
                    let candidate = self.gesture_candidate(connection, request)?;
                    let active = self.active.as_mut().expect("attachment checked");
                    active.begin_click(*sequence, *epoch, *mapping_id, *point, (*button).into())?;
                    active.view.refresh_frame();
                    if let ViewResources::Window(view) = &mut active.view {
                        view.drag_visual_press =
                            (*button == anyremote_session::Button::Left).then_some(drag_press);
                    }
                    if let Some(identity) = candidate {
                        if let Some(press) = self.validate_delivered_press(identity) {
                            delivered = Some(press);
                        } else {
                            cleanup = Some(self.release_view());
                            self.hit_tests.invalidate_drag();
                            anyhow::bail!("input scene changed while delivering the press");
                        }
                    }
                    Ok(Some(*sequence))
                }
                InputCommand::PointerMove {
                    epoch,
                    mapping_id,
                    point,
                } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputPointerMove,
                        request.attachment,
                    );
                    let active = self.active.as_mut().expect("attachment checked");
                    active.move_pointer(*epoch, *mapping_id, *point)?;
                    Ok(None)
                }
                InputCommand::Button {
                    epoch,
                    mapping_id,
                    point,
                    button,
                    down,
                } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputButton,
                        request.attachment,
                    );
                    let active = self.active.as_mut().expect("attachment checked");
                    let was_down = active.view.owns_button((*button).into());
                    button_changed = was_down != *down;
                    if *button == anyremote_session::Button::Left
                        && !down
                        && let ViewResources::Window(view) = &mut active.view
                        && view.input.keyboard_state().epoch == *epoch
                    {
                        view.drag_visual_press = None;
                    }
                    if let Some((root, endpoint)) = release_at {
                        if !active
                            .view
                            .window_mut()?
                            .input
                            .try_release_held_left_at(*epoch, root, endpoint)?
                        {
                            return Err(hit_test::awaiting_drop_target());
                        }
                    } else {
                        let candidate = (*button == anyremote_session::Button::Left && *down)
                            .then(|| self.gesture_candidate(connection, request))
                            .transpose()?
                            .flatten();
                        let active = self.active.as_mut().expect("attachment checked");
                        active.button(*epoch, *mapping_id, *point, (*button).into(), *down)?;
                        if let Some(identity) = candidate {
                            if let Some(press) = self.validate_delivered_press(identity) {
                                delivered = Some(press);
                            } else {
                                cleanup = Some(self.release_view());
                                self.hit_tests.invalidate_drag();
                                anyhow::bail!("input scene changed while delivering the press");
                            }
                        }
                    }
                    if button_changed
                        && *down
                        && *button == anyremote_session::Button::Left
                        && let Some(active) = self.active.as_mut()
                        && let ViewResources::Window(view) = &mut active.view
                    {
                        view.drag_visual_press = Some(drag_press);
                    }
                    Ok(None)
                }
                InputCommand::Wheel {
                    epoch,
                    mapping_id,
                    point,
                    delta,
                    horizontal,
                } => {
                    self.set_stage(stall_watchdog::Stage::MessageInputWheel, request.attachment);
                    let active = self.active.as_mut().expect("attachment checked");
                    active.wheel(*epoch, *mapping_id, *point, *delta, *horizontal)?;
                    Ok(None)
                }
                InputCommand::BeginPointer {
                    sequence,
                    epoch,
                    mapping_id,
                    device,
                    contacts,
                } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputBeginClick,
                        request.attachment,
                    );
                    let active = self.active.as_mut().expect("attachment checked");
                    active.begin_pointer(*sequence, *epoch, *mapping_id, *device, contacts)?;
                    active.view.refresh_frame();
                    Ok(Some(*sequence))
                }
                InputCommand::PointerFrame {
                    epoch,
                    mapping_id,
                    device,
                    contacts,
                } => {
                    self.set_stage(
                        stall_watchdog::Stage::MessageInputPointerMove,
                        request.attachment,
                    );
                    let active = self.active.as_mut().expect("attachment checked");
                    active.pointer_frame(*epoch, *mapping_id, *device, contacts)?;
                    Ok(None)
                }
                InputCommand::Release
                | InputCommand::Text { .. }
                | InputCommand::Hover { .. }
                | InputCommand::HoverWheel { .. } => {
                    unreachable!()
                }
            }
        })();
        if self.held_prewrite_pending(held.as_ref(), &result) {
            if let Err(reason) = &result {
                crate::diagnostic!(
                    "{}",
                    serde_json::json!({
                        "event": "held_input_prewrite_wait", "connection_id": connection,
                        "attachment": request.attachment, "request_id": request.id, "reason": reason.to_string(),
                    })
                );
            }
            return false;
        }
        if let Err(error) = &result {
            self.report_drag_failure(connection, request, error);
        }
        if let Err(failure) = self.record_drag_input(connection, request, result.is_ok(), delivered)
        {
            cleanup = Some(failure.cleanup);
            result = Err(failure.error);
        }
        if let Err(error) = &result
            && desktop_left_held
        {
            let step = match request.command {
                InputCommand::PointerMove { mapping_id, .. } => Some(("move", mapping_id)),
                InputCommand::Button {
                    button: anyremote_session::Button::Left,
                    down: false,
                    mapping_id,
                    ..
                } => Some(("up", mapping_id)),
                _ => None,
            };
            if let Some((step, mapping_id)) = step {
                crate::diagnostic!(
                    "{}",
                    serde_json::json!({
                        "event": "desktop_drag_rejected", "connection_id": connection,
                        "attachment": request.attachment, "request_id": request.id,
                        "step": step, "mapping_id": mapping_id, "error": error.to_string(),
                    })
                );
            }
        }
        // A failed motion must not leave an owned UP able to complete a
        // gesture at a point which the user's pointer already left.
        if result.is_err()
            && (layout_up
                || held
                    .as_ref()
                    .is_some_and(|scope| self.owns_original_press(scope)))
        {
            cleanup = Some(self.release_view());
        }
        if result.is_ok()
            && matches!(
                request.command,
                InputCommand::Button {
                    button: anyremote_session::Button::Left,
                    down: false,
                    ..
                }
            )
        {
            self.publish_released_translation(connection);
        }
        // After a left-click release or key-up reaches the window owning the
        // live text lease, schedule a coalesced caret/editability refresh so
        // IMM32/Qt5/UIA/custom-canvas editors update immediately even when the
        // top-level HWND and TSF document manager did not change.
        if result.is_ok()
            && self.text.owner().is_some_and(|owner| {
                owner.connection_id == connection && owner.id == request.attachment
            })
            && match &request.command {
                InputCommand::Button {
                    button: anyremote_session::Button::Left,
                    down: false,
                    ..
                } => true,
                InputCommand::PointerFrame { contacts, .. } => contacts
                    .iter()
                    .any(|c| c.phase == anyremote_session::PointerPhase::Up),
                InputCommand::Keyboard { events, .. } => events.iter().any(|event| {
                    matches!(
                        event,
                        anyremote_session::KeyboardEvent::KeyEvent { down: false, .. }
                    )
                }),
                _ => false,
            }
        {
            self.text.refresh();
        }
        let user_activity = match &request.command {
            InputCommand::Keyboard { events, .. } => events
                .iter()
                .any(|event| matches!(event, anyremote_session::KeyboardEvent::KeyEvent { .. })),
            InputCommand::BeginClick { .. }
            | InputCommand::BeginPointer { .. }
            | InputCommand::PointerFrame { .. }
            | InputCommand::PointerMove { .. }
            | InputCommand::Wheel { .. } => true,
            InputCommand::Button { .. } => button_changed,
            InputCommand::Release
            | InputCommand::Text { .. }
            | InputCommand::Hover { .. }
            | InputCommand::HoverWheel { .. } => false,
        };
        let record_activity = result.is_ok() && user_activity;
        if result.is_err()
            && cleanup.is_none()
            && self.active.as_ref().is_some_and(|active| {
                active.identity.id == request.attachment
                    && active.identity.connection_id == connection
                    && !active.view.keyboard_state().synchronized
            })
        {
            cleanup = Some(self.release_view());
        }
        if retained_up_completed && result.is_ok() {
            let (native_release, _) = self.finish_retained_drag_after_up();
            if let Err(error) = native_release {
                cleanup = Some(CleanupResult::Pending {
                    error: Self::failure(ErrorCode::CleanupPending, error),
                });
            }
            // Publish the updated foreground sibling state BEFORE emitting the
            // UP reply so the client immediately knows which surviving window
            // owns remote foreground before releasing its local capture carrier.
            self.observe();
        }
        let state = retained_up_snapshot
            .or_else(|| {
                self.active
                    .as_ref()
                    .filter(|active| {
                        active.identity.id == request.attachment
                            && active.identity.connection_id == connection
                    })
                    .and_then(ActiveAttachment::input_snapshot)
            })
            .or_else(|| {
                self.retained_drag
                    .as_ref()
                    .filter(|r| {
                        r.connection_id == connection && r.origin_attachment == request.attachment
                    })
                    .map(crate::attachment::RetainedDrag::input_snapshot)
            });
        if layout_up && let Err(reason) = &result {
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "mapped_release_rejected",
                    "attachment": request.attachment,
                    "connection_id": connection,
                    "press": request.gesture.map(|sample| sample.press),
                    "request_id": request.id,
                    "over": request.gesture.and_then(|sample| sample.over),
                    "reason": reason.to_string(),
                    "cleanup": cleanup,
                    "owns_left_after_cleanup": state.as_ref().map(|input| input.buttons.contains(&anyremote_session::Button::Left)),
                })
            );
        }
        if let Err(error) = &result
            && !matches!(cleanup, Some(CleanupResult::Pending { .. }))
            && let Some((mapping, point)) = viewport::unreachable_press(error, &request.command)
            && let Err(error) =
                self.fit_unreachable_press(connection, request.attachment, mapping, point)
        {
            crate::diagnostic!("offscreen press placement skipped: {error:#}");
        }
        if let Err(error) = &result
            && matches!(
                request.command,
                InputCommand::BeginClick { .. } | InputCommand::Button { .. }
            )
        {
            let kind = match &request.command {
                InputCommand::BeginClick { button, .. } => format!("begin_click:{button:?}"),
                InputCommand::Button { button, down, .. } => {
                    format!("button:{button:?}:{}", if *down { "down" } else { "up" })
                }
                _ => unreachable!(),
            };
            crate::diagnostic!(
                "pointer input rejected: attachment={} request={} kind={} code={:?} error={}",
                request.attachment,
                request.id.get(),
                kind,
                rejection_code,
                error
            );
        }
        let (sequence, outcome) = match result {
            Ok(sequence) => (sequence, InputOutcome::Accepted),
            Err(error) => (
                None,
                InputOutcome::Rejected {
                    error: Self::failure(rejection_code, error),
                },
            ),
        };
        let accepted = matches!(outcome, InputOutcome::Accepted);
        let cleanup_reported = cleanup.is_some();
        self.input_event(
            connection,
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: request.attachment,
                sequence,
                outcome,
                state,
                cleanup,
            },
        );
        // Preserve the applied operation's valid terminal reply and snapshot
        // before a broken activity channel can retire this attachment.
        if record_activity {
            self.record_user_activity();
        }
        // Release publishes its transition itself; rejected queued operations
        // still get their own InputResult without duplicating lease broadcasts.
        if !cleanup_reported && previous_lease != self.state.snapshot().lease {
            self.lease_changed();
        }
        self.expire_retained_drag();
        if button_changed
            && accepted
            && matches!(
                request.command,
                InputCommand::Button {
                    button: anyremote_session::Button::Left,
                    down: false,
                    ..
                }
            )
            && self
                .active
                .as_ref()
                .and_then(|active| active.view.window().ok())
                .is_some_and(|view| {
                    crate::runtime::hit_test::live_snapshot_retry(&view.target).is_ok_and(
                        |snapshot| {
                            (view.family_foreground && !snapshot.foreground)
                                || snapshot.window != view.previous.window
                                || snapshot.maximized != view.previous.maximized
                        },
                    )
                })
        {
            if let Some(active) = &mut self.active
                && let ViewResources::Window(view) = &mut active.view
            {
                let _ = view.stream.set_allow_translation(false);
            }
            self.observe();
        }
        true
    }

    fn hover_input(
        &mut self,
        connection: u64,
        request: &InputRequest,
        mapping_id: u64,
        point: [i32; 2],
        wheel: Option<(i16, bool)>,
    ) {
        let result = (|| -> Result<()> {
            request.validate()?;
            ensure!(!self.viewport.busy(), "window viewport is changing");
            ensure!(
                self.authority.allowed(),
                "Windows session authority was revoked"
            );
            ensure!(
                self.ordinary_desktop_ready(),
                "input desktop is not ready for hover"
            );
            ensure!(self.broker_work.is_none(), "input broker is busy");
            ensure!(
                !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }),
                "input cleanup is pending"
            );
            ensure!(
                !self.active.as_ref().is_some_and(|active| {
                    anyremote_input::Button::ALL
                        .into_iter()
                        .any(|button| active.view.owns_button(button))
                }),
                "hover suppressed while a pointer button is held"
            );
            self.state.attachment(connection, request.attachment)?;
            if let Some(active) = &self.active
                && active.identity.id == request.attachment
                && active.identity.connection_id == connection
            {
                match &active.view {
                    ViewResources::Window(view) => {
                        ensure!(
                            view.stream.capture_ready(),
                            "waiting for the resized window's first frame"
                        );
                        // `hover_pointer` and `hover_wheel` both validate exact
                        // live geometry, visibility, and unobstructed
                        // `WindowFromPoint` while intentionally tolerating
                        // non-geometric `input_revision` drift and unfocused
                        // foreground state.
                        let (snapshot, client_point) =
                            view.stream.wheel_pointer(mapping_id, point)?;
                        let target = self
                            .catalog
                            .members
                            .get(&snapshot.id.value())
                            .map(|member| &member.target)
                            .context("hover target is retired")?;
                        if let Some((delta, horizontal)) = wheel {
                            anyremote_windows_control::hover_wheel(
                                target,
                                &snapshot,
                                client_point,
                                delta,
                                horizontal,
                            )?;
                        } else {
                            anyremote_windows_control::hover_pointer(
                                target,
                                &snapshot,
                                client_point,
                            )?;
                        }
                    }
                    ViewResources::Desktop(view) => {
                        ensure!(
                            matches!(view.input, crate::attachment::DesktopInputOwner::Local(_)),
                            "broker-backed desktop hover is unsupported"
                        );
                        let (display_snap, screen) = view.stream.pointer(mapping_id, point)?;
                        let screen_pt = anyremote_windows_control::ScreenPoint {
                            x: screen[0],
                            y: screen[1],
                        };
                        if let Some((delta, horizontal)) = wheel {
                            anyremote_windows_control::hover_desktop_wheel(
                                &view.target,
                                &display_snap,
                                screen_pt,
                                delta,
                                horizontal,
                            )?;
                        } else {
                            anyremote_windows_control::hover_desktop_pointer(
                                &view.target,
                                &display_snap,
                                screen_pt,
                            )?;
                        }
                    }
                }
            } else if let Some(parked) = self
                .parallel
                .parked
                .get(&request.attachment)
                .filter(|view| view.identity.connection_id == connection)
            {
                ensure!(
                    parked.stream.capture_ready(),
                    "waiting for the parked window's first frame"
                );
                let (snapshot, client_point) = parked.stream.wheel_pointer(mapping_id, point)?;
                let target = self
                    .catalog
                    .members
                    .get(&snapshot.id.value())
                    .map(|member| &member.target)
                    .context("hover target is retired")?;
                if let Some((delta, horizontal)) = wheel {
                    anyremote_windows_control::hover_wheel(
                        target,
                        &snapshot,
                        client_point,
                        delta,
                        horizontal,
                    )?;
                } else {
                    anyremote_windows_control::hover_pointer(target, &snapshot, client_point)?;
                }
            } else {
                anyhow::bail!("hover attachment is neither active nor parked");
            }
            Ok(())
        })();
        let (outcome, state) = match result {
            Ok(()) => (
                InputOutcome::Accepted,
                Some(anyremote_session::InputSnapshot::default()),
            ),
            Err(error) => {
                if wheel.is_some() {
                    let now = Instant::now();
                    if self.last_hover_wheel_reject_log.is_none_or(|last| {
                        now.saturating_duration_since(last) >= Duration::from_secs(2)
                    }) {
                        self.last_hover_wheel_reject_log = Some(now);
                        crate::diagnostic!(
                            "hover_wheel_rejected att={} mapping={} err={error:#}",
                            request.attachment,
                            mapping_id
                        );
                    }
                }
                (
                    InputOutcome::Rejected {
                        error: Self::failure(ErrorCode::InputRejected, error),
                    },
                    None,
                )
            }
        };
        self.input_event(
            connection,
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: request.attachment,
                sequence: None,
                outcome,
                state,
                cleanup: None,
            },
        );
    }

    fn observe(&mut self) {
        self.observe_with(|tracker| Ok(tracker.discover_visible()?));
    }

    fn observe_with(
        &mut self,
        discover: impl FnOnce(&WindowTracker) -> Result<anyremote_windows_control::DesktopSnapshot>,
    ) {
        self.observe_with_gesture(discover, Self::can_preserve_view_during_observation);
    }

    fn can_preserve_view_during_observation(&self, now: Instant) -> bool {
        if self.can_preserve_root_gesture_during_observation(now) {
            return true;
        }
        // When ZERO keys or mouse buttons are held and the active window root
        // is still native foreground, preserve the idle keyboard & TSF text
        // lease across a brief (< 150 ms) transient `StateChanged` WinEvent
        // burst (such as a browser tab hover preview card sliding across tabs).
        // Releasing the view immediately on every hover-card WinEvent tears
        // down TSF 60+ times and drops trailing mouse moves.
        const IDLE_OBSERVATION_GRACE: Duration = Duration::from_millis(150);
        let within_grace = self
            .observation_recovery
            .as_ref()
            .is_some_and(|r| now.saturating_duration_since(r.started) < IDLE_OBSERVATION_GRACE);
        if !within_grace {
            return false;
        }
        let Some(active) = &self.active else {
            return false;
        };
        let Ok(view) = active.view.window() else {
            return false;
        };
        let kb = view.input.keyboard_state();
        if !view.family_foreground
            || !kb.synchronized
            || !kb.pressed.is_empty()
            || anyremote_input::Button::ALL
                .into_iter()
                .any(|button| view.input.owns_button(button))
        {
            return false;
        }
        // SAFETY: read-only foreground query on the active input desktop.
        let fg = unsafe { GetForegroundWindow() };
        !fg.0.is_null()
            && (fg == view.target.hwnd() || view.target.owns_thread_window(fg).unwrap_or(false))
    }

    fn observe_background(&mut self) {
        const BACKGROUND_OBSERVE_COALESCE: Duration = Duration::from_millis(40);
        let desktop_revision = self.desktop_catalog_revision();
        let now = Instant::now();
        if self
            .last_tray_interaction
            .as_ref()
            .is_some_and(|hint| now >= hint.expires_at)
        {
            self.last_tray_interaction = None;
        }
        if self.observed == self.tracker.revision()
            && self.observation_recovery.is_none()
            && self.observed_desktop_revision == desktop_revision
        {
            self.deferred_observe_at = None;
            return;
        }
        if let Some(last) = self.last_observe_at {
            let next_due = last + BACKGROUND_OBSERVE_COALESCE;
            if now < next_due
                && !self.force_catalog_observe
                && self.observation_recovery.is_none()
                && self.observed_desktop_revision == desktop_revision
                && !self.viewport.busy()
                && self.activation.is_none()
                && self.pending_attaches.is_empty()
                && self.pending_audio_starts.is_empty()
                && self.last_tray_interaction.is_none()
                && !self.thread_drag_active()
                && !self.thread_drag_pending()
                && self.retained_drag.is_none()
                && self.active_root_visually_unchanged()
            {
                self.deferred_observe_at = Some(next_due);
                return;
            }
        }
        self.observe();
    }

    fn active_root_visually_unchanged(&self) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        let Ok(view) = active.view.window() else {
            return false;
        };
        let Some(cached) = self.catalog.members.get(&view.target.id().value()) else {
            return false;
        };
        let Ok(live) = view.target.snapshot_settled() else {
            return false;
        };
        cached.snapshot.window == live.window
            && cached.snapshot.client == live.client
            && cached.snapshot.visible == live.visible
            && cached.snapshot.minimized == live.minimized
            && cached.snapshot.maximized == live.maximized
            && cached.snapshot.foreground == live.foreground
            && cached.snapshot.enabled == live.enabled
    }

    pub(in crate::runtime) fn active_family_visually_unchanged(&self) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        let Ok(view) = active.view.window() else {
            return false;
        };
        let Ok(members) = self.catalog.family(view.target.id().value()) else {
            return false;
        };
        for member in &members {
            if !member.snapshot.visible || member.snapshot.minimized {
                continue;
            }
            let Ok(live) = member.target.snapshot_settled() else {
                return false;
            };
            if member.snapshot.window != live.window
                || member.snapshot.client != live.client
                || member.snapshot.visible != live.visible
                || member.snapshot.minimized != live.minimized
                || member.snapshot.maximized != live.maximized
                || member.snapshot.foreground != live.foreground
                || member.snapshot.enabled != live.enabled
            {
                return false;
            }
        }
        true
    }

    fn settle_observation_for_input(&mut self, allow_unrelated_churn: bool) -> Result<()> {
        if self.check_observed().is_ok() {
            return Ok(());
        }
        if self.window_revision_advanced() {
            self.observe();
            if self.check_observed().is_ok() {
                return Ok(());
            }
            // If an unrelated background WinEvent landed during `observe()` while
            // every visible surface of the active window family remained visually
            // unchanged and catalog observation is healthy, let the downstream
            // per-surface live validation (`WindowStream` + `InputController`)
            // decide admission instead of failing with `StateChanged`.
            if allow_unrelated_churn
                && self.window_revision_advanced()
                && self.active_family_visually_unchanged()
            {
                return Ok(());
            }
        }
        self.check_observed()
    }

    fn observe_with_gesture(
        &mut self,
        discover: impl FnOnce(&WindowTracker) -> Result<anyremote_windows_control::DesktopSnapshot>,
        preserve_gesture: impl FnOnce(&Self, Instant) -> bool,
    ) {
        self.deferred_observe_at = None;
        let desktop_revision = self.desktop_catalog_revision();
        if self.desktop_authorized
            && self.authority.allowed()
            && desktop_revision.is_none()
            && matches!(
                self.input_desktop.current().state,
                anyremote_session::InputDesktopState::WinlogonDesktop
                    | anyremote_session::InputDesktopState::OtherDesktop
                    | anyremote_session::InputDesktopState::DefaultActive
            )
        {
            // During a temporary secure-desktop interruption (such as UAC)
            // while session authority remains RemoteAllowed, freeze the
            // Default-desktop catalog instead of publishing synthetic
            // WindowClosed events for every surviving app window. This
            // preserves WindowIds and prevents post-UAC RelatedWindows storms
            // while ListWindows/check_observed still block behind the
            // observed_desktop_revision != desktop_catalog_revision fence.
            return;
        }
        let now = Instant::now();
        if self
            .last_tray_interaction
            .as_ref()
            .is_some_and(|hint| now >= hint.expires_at)
        {
            self.last_tray_interaction = None;
        }
        if self.observed == self.tracker.revision()
            && self.observation_recovery.is_none()
            && self.observed_desktop_revision == desktop_revision
        {
            return;
        }
        let mut published = false;
        let t0 = Instant::now();
        self.force_catalog_observe = false;
        self.last_observe_at = Some(t0);
        let mut t_discover = 0u128;
        let mut t_eligible = 0u128;
        let mut t_catalog = 0u128;
        let mut t_dir = 0u128;
        let mut window_count = 0usize;
        let result = (|| -> Result<()> {
            let desktop = discover(&self.tracker)?;
            window_count = desktop.windows.len();
            let after_discover = Instant::now();
            t_discover = after_discover.saturating_duration_since(t0).as_millis();
            let revision = desktop.revision;
            let mut desktop_grant = desktop_revision
                .map(|_| {
                    native::desktop_windows::eligible_cached(
                        &self.tracker,
                        &desktop,
                        &mut self.eligibility_cache,
                        |id| self.catalog.is_desktop_member(id),
                    )
                })
                .transpose()?;
            let after_eligible = Instant::now();
            t_eligible = after_eligible
                .saturating_duration_since(after_discover)
                .as_millis();
            if self.desktop_catalog_revision() != desktop_revision {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            self.apply_tray_interaction_hint(&desktop, desktop_grant.as_mut());
            let mapped = self
                .active
                .iter()
                .map(|a| &a.identity)
                .chain(self.parallel.parked.values().map(|v| &v.identity))
                .filter_map(|identity| identity.target.window_id())
                .collect();
            let mut observation = self
                .catalog
                .observe(desktop, desktop_grant.as_ref(), &mapped)?;
            let staged_handoffs =
                self.stage_launch_handoffs_in_observation(&mut observation, &mapped)?;
            let after_catalog = Instant::now();
            t_catalog = after_catalog
                .saturating_duration_since(after_eligible)
                .as_millis();
            let directory =
                observation.directory_cached(&mut self.directory_cache, self.display_generation)?;
            let after_dir = Instant::now();
            t_dir = after_dir
                .saturating_duration_since(after_catalog)
                .as_millis();
            if self.desktop_catalog_revision() != desktop_revision {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            // Finish every native metadata read before replacing either the
            // authority graph or the snapshot served to joining connections.
            let replay = self.observed_desktop_revision != desktop_revision;
            let mut media_identity_changed = replay;
            let mut independent_window_opened = false;
            let mut updates: Vec<_> = directory
                .iter()
                .filter_map(|(id, window)| match self.announced.get(id) {
                    None => {
                        independent_window_opened |= is_independent_tray_window(window);
                        media_identity_changed |= is_media_candidate_window(window);
                        Some(ServerEvent::WindowOpened {
                            window: window.clone(),
                        })
                    }
                    Some(_) if replay => {
                        independent_window_opened |= is_independent_tray_window(window);
                        Some(ServerEvent::WindowOpened {
                            window: window.clone(),
                        })
                    }
                    Some(old) if old != window => {
                        if old.role != window.role
                            || old.transient_popup != window.transient_popup
                            || old.floating_overlay != window.floating_overlay
                            || old.process_id != window.process_id
                            || old.app_group_id != window.app_group_id
                            || old.app_name != window.app_name
                        {
                            media_identity_changed = true;
                        }
                        if is_quiet_non_activating_owned_motion(old, window) {
                            None
                        } else {
                            Some(ServerEvent::WindowChanged {
                                root_translation: None,
                                window: window.clone(),
                            })
                        }
                    }
                    Some(_) => None,
                })
                .collect();
            sort_directory_updates(&mut updates);
            // Once the new authority graph is committed, a later failure must
            // not preserve input using the superseded directory.
            published = true;
            self.commit_staged_launch_handoffs(staged_handoffs);
            let changes = self.catalog.apply(observation);
            let independent_window_closed = changes.closed.iter().any(|id| {
                self.announced
                    .get(id)
                    .is_some_and(is_independent_tray_window)
            });
            let media_window_closed = changes.closed.iter().any(|id| {
                self.announced
                    .get(id)
                    .is_some_and(is_media_candidate_window)
            });
            media_identity_changed |= media_window_closed;
            self.announced = directory;
            self.observed_desktop_revision = desktop_revision;
            for window_id in changes.closed {
                let retired: Vec<_> = self
                    .parallel
                    .parked
                    .values()
                    .filter(|view| view.identity.target.window_id() == Some(window_id))
                    .map(|view| view.identity.id)
                    .collect();
                for id in retired {
                    self.retire_view_unsolicited(id, RetirementReason::SourceClosed);
                }
                self.assets.cancel(None, Some(window_id));
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.identity.target.window_id() == Some(window_id))
                {
                    if self.try_retire_active_retaining_drag(window_id) {
                        self.broadcast(ServerEvent::WindowClosed { window_id });
                        continue;
                    }
                    let target = &self
                        .active
                        .as_ref()
                        .expect("active checked")
                        .view
                        .window()?
                        .target;
                    let reason = if target.validate().is_err()
                        || target.snapshot().is_ok_and(|snapshot| !snapshot.visible)
                    {
                        RetirementReason::SourceClosed
                    } else {
                        RetirementReason::Failure(Failure {
                            code: ErrorCode::InvalidRequest,
                            message: "window left the authorized application".into(),
                        })
                    };
                    self.retire_unsolicited(reason);
                }
                self.broadcast(ServerEvent::WindowClosed { window_id });
            }
            for app_id in changes.applications_closed {
                if self.handoff_adopted_apps.remove(&app_id).is_some() {
                    self.broadcast(ServerEvent::AppExited {
                        app_id,
                        exit_code: Some(0),
                    });
                }
                self.broadcast(ServerEvent::AppClosed { app_id });
            }
            if self.desktop_catalog_revision() != desktop_revision {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            // Only notify tray observer when independent top-level app windows
            // actually opened or closed (not transient owned tooltips/hover cards
            // or title/geometry `WindowChanged` churn).
            if (independent_window_opened || independent_window_closed) && self.desktop_authorized {
                self.tray.notify_activity();
            }
            for update in updates {
                self.broadcast(update);
            }
            self.refresh_family()?;
            self.refresh_parallel_families()?;
            self.observe_text();
            self.observed = revision;
            if self.observation_recovery.is_some()
                && let Some(active) = &mut self.active
            {
                active.view.refresh_frame();
            }
            self.observation_recovery = None;
            self.catalog_fault = None;
            // The same tracker revision can seal successfully after a failed read.
            self.observation_generation = self.observation_generation.wrapping_add(1);
            self.refresh_asset_changes();
            self.refresh_attention();
            if media_identity_changed
                && self.desktop_authorized
                && self.authority.allowed()
                && self.ordinary_desktop_ready()
                && self.media_controls.has_watchers()
            {
                let candidates = self.media_control_candidates();
                if let Some(controls) = self.media_controls.reconcile_windows(&candidates) {
                    for conn in self.media_controls.watchers() {
                        self.control_event(
                            conn,
                            ServerEvent::MediaControlsChanged {
                                controls: controls.clone(),
                            },
                        );
                    }
                }
            }
            Ok(())
        })();
        let total_ms = t0.elapsed().as_millis();
        if total_ms >= 500 {
            crate::diagnostic!(
                "observe_slow total={}ms ok={} windows={} discover={}ms eligible={}ms catalog={}ms dir={}ms",
                total_ms,
                result.is_ok(),
                window_count,
                t_discover,
                t_eligible,
                t_catalog,
                t_dir,
            );
        }
        if let Err(error) = result {
            self.clear_asset_changes();
            if matches!(
                error.downcast_ref::<anyremote_windows_control::Error>(),
                Some(
                    anyremote_windows_control::Error::StateChanged
                        | anyremote_windows_control::Error::Closed
                        | anyremote_windows_control::Error::StaleTarget
                )
            ) {
                let now = Instant::now();
                let thread_drag_active = !published
                    && matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::StateChanged)
                    )
                    && (self.thread_drag_active() || self.retained_drag.is_some());
                let recovery = self
                    .observation_recovery
                    .get_or_insert_with(|| ObservationRecovery::new(now));
                if thread_drag_active && !recovery.cleanup_started {
                    // A live dragged window (primary root or same-thread sibling)
                    // legitimately moves across screens for multiple seconds; keep
                    // retrying discovery without escalating continuous motion into
                    // a session fault.
                    recovery.started = now;
                }
                if recovery.retry(now) {
                    let may_preserve = !recovery.cleanup_started && !published;
                    let preserve = may_preserve && preserve_gesture(self, now);
                    // Keep independently authorized roots' icon hints only
                    // while bounded catalog recovery is actually admitted.
                    // A disappearing unrelated member need not erase them.
                    self.suspend_attention();
                    // A partial enumeration need not have a subsequent WinEvent.
                    // Bounded retry is recovery, never normal input batching.
                    // Missing new evidence does not revoke a separately proven
                    // root gesture. Recheck that proof on every failed attempt;
                    // once cleanup starts, recovery cannot revive the gesture.
                    let recovery = self.observation_recovery.as_mut().expect("retry admitted");
                    let release = !preserve && !recovery.cleanup_started;
                    recovery.cleanup_started |= release;
                    if release
                        && self
                            .active
                            .as_ref()
                            .is_some_and(|active| matches!(active.view, ViewResources::Window(_)))
                    {
                        self.release_view();
                    }
                    return;
                }
            }
            self.observation_recovery = None;
            self.clear_attention();
            self.observed = self.tracker.revision();
            crate::diagnostic!("window family observation: {error:#}");
            let failure = Self::failure(ErrorCode::Platform, error);
            self.catalog_fault = Some(failure.clone());
            self.retire_parallel(None, RetirementReason::Failure(failure.clone()));
            self.broadcast(ServerEvent::Fault {
                attachment: None,
                error: failure.clone(),
            });
            if self
                .active
                .as_ref()
                .is_some_and(|active| matches!(active.view, ViewResources::Window(_)))
            {
                self.retire_unsolicited(RetirementReason::Failure(failure));
            }
        }
    }

    pub(in crate::runtime) fn retained_drag_sibling_state(
        retained: &crate::attachment::RetainedDrag,
        original: &anyremote_windows_control::WindowSnapshot,
    ) -> Option<anyremote_windows_control::ThreadDragOwner> {
        match crate::runtime::hit_test::thread_drag_owner_retry(&retained.input, original, original)
        {
            Ok(Some(
                owner @ (anyremote_windows_control::ThreadDragOwner::SiblingActive(_)
                | anyremote_windows_control::ThreadDragOwner::SiblingPending(_)),
            )) => Some(owner),
            Err(anyremote_windows_control::Error::StateChanged) => Some(
                anyremote_windows_control::ThreadDragOwner::SiblingPending(HWND::default()),
            ),
            _ => {
                // SAFETY: read-only foreground query during a bounded capture handoff.
                let fg = unsafe { GetForegroundWindow() };
                if fg.0.is_null()
                    || (fg != retained.target.hwnd()
                        && retained
                            .target
                            .owns_cleanup_thread_window(fg)
                            .unwrap_or(false))
                {
                    Some(anyremote_windows_control::ThreadDragOwner::SiblingPending(
                        fg,
                    ))
                } else {
                    None
                }
            }
        }
    }

    pub(in crate::runtime) fn thread_drag_retained(&self) -> bool {
        if let Some(retained) = &self.retained_drag {
            let now = Instant::now();
            if now < retained.deadline
                && retained.input.owns_button(anyremote_input::Button::Left)
                && let Some(original) = self.active_drag_original()
            {
                return match Self::retained_drag_sibling_state(retained, original) {
                    Some(anyremote_windows_control::ThreadDragOwner::SiblingActive(_)) => true,
                    Some(anyremote_windows_control::ThreadDragOwner::SiblingPending(_)) => {
                        retained.allows_pending_thread_drag(now)
                    }
                    _ => false,
                };
            }
            return false;
        }
        let Some(active) = &self.active else {
            return false;
        };
        let Ok(view) = active.view.window() else {
            return false;
        };
        if !view.family_foreground || !view.input.owns_button(anyremote_input::Button::Left) {
            return false;
        }
        let now = Instant::now();
        let snap = crate::runtime::hit_test::live_snapshot_retry(&view.target).ok();
        let probe = snap.as_ref().unwrap_or(&view.previous);
        let original = self.active_drag_original().unwrap_or(&view.previous);
        let state = crate::runtime::hit_test::thread_drag_owner_retry(&view.input, original, probe)
            .ok()
            .flatten();
        match state {
            Some(
                anyremote_windows_control::ThreadDragOwner::SourceMove { .. }
                | anyremote_windows_control::ThreadDragOwner::SiblingActive(_),
            ) => true,
            Some(
                anyremote_windows_control::ThreadDragOwner::SiblingPending(_)
                | anyremote_windows_control::ThreadDragOwner::SourcePending,
            ) => view.allows_pending_thread_drag(now),
            None => {
                // SAFETY: read-only foreground query during a bounded pending transition.
                unsafe { GetForegroundWindow() }.0.is_null()
                    && view
                        .pending_thread_drag
                        .is_some_and(|pending| now < pending.deadline)
            }
        }
    }

    fn pending_thread_drag_deadline(&self) -> Option<Instant> {
        self.active
            .as_ref()?
            .view
            .window()
            .ok()?
            .pending_thread_drag
            .map(|pending| pending.deadline)
    }

    fn retained_drag_deadline(&self) -> Option<Instant> {
        let retained = self.retained_drag.as_ref()?;
        Some(
            retained
                .pending_thread_drag
                .map_or(retained.deadline, |p| p.deadline.min(retained.deadline)),
        )
    }

    /// Retires a closing dragged origin `WindowView` immediately (freeing its
    /// capture worker, placement lease, and catalog membership) while lifting
    /// its native `InputController` + `TrackedWindow` into `self.retained_drag`
    /// so an ongoing same-thread sibling drag (e.g. a single-tab browser window
    /// merging into a sibling tab strip) continues uninterrupted until UP.
    fn try_retire_active_retaining_drag(&mut self, window_id: u64) -> bool {
        if self.retained_drag.is_some() {
            return false;
        }
        let (connection, attachment, press_id, original) = {
            let Some(active) = self.active.as_ref() else {
                return false;
            };
            if active.identity.target.window_id() != Some(window_id) {
                return false;
            }
            let Ok(view) = active.view.window() else {
                return false;
            };
            if !view.input.owns_button(anyremote_input::Button::Left) {
                return false;
            }
            let Some(press_info) = self.active_drag_press_for_window(
                active.identity.connection_id,
                active.identity.id,
                window_id,
            ) else {
                return false;
            };
            let sibling_owns_drag = matches!(
                crate::runtime::hit_test::thread_drag_owner_retry(
                    &view.input,
                    &press_info.1,
                    &press_info.1,
                ),
                Ok(Some(
                    anyremote_windows_control::ThreadDragOwner::SiblingActive(_)
                        | anyremote_windows_control::ThreadDragOwner::SiblingPending(_)
                ))
            );
            if !sibling_owns_drag {
                return false;
            }
            (
                active.identity.connection_id,
                active.identity.id,
                press_info.0,
                press_info.1,
            )
        };
        if self
            .state
            .detach_retaining_gesture(connection, attachment)
            .is_err()
        {
            return false;
        }
        self.occluded_attachments.remove(&attachment);
        self.retire_view_selection(connection, attachment);
        self.cancel_audio_attachment(connection, attachment);
        self.cancel_microphone_attachment(connection, attachment);
        self.clipboard_exchange.retire(connection, attachment);
        self.reject_broker_queue(attachment);
        let _ = self.text.revoke(attachment);
        self.retire_viewport_for_retained_drag(connection, attachment);
        let active = self.active.take().expect("active checked");
        let ViewResources::Window(window) = active.view else {
            unreachable!("window view checked");
        };
        let crate::attachment::WindowView {
            target,
            input,
            pending_thread_drag,
            stream,
            ..
        } = *window;
        drop(stream);
        self.media_routes.retire(attachment);
        if let Some(client) = self.clients.get(&connection) {
            let _ = client.media.try_send(VideoTx::Retire(attachment));
        }
        let now = Instant::now();
        let mut retained = crate::attachment::RetainedDrag {
            connection_id: connection,
            origin_attachment: attachment,
            press_id,
            target,
            input,
            pending_thread_drag,
            deadline: now + Duration::from_secs(30),
        };
        if !matches!(
            crate::runtime::hit_test::thread_drag_owner_retry(
                &retained.input,
                &original,
                &original,
            ),
            Ok(Some(
                anyremote_windows_control::ThreadDragOwner::SiblingActive(_)
            ))
        ) {
            retained.retain_pending_thread_drag(now);
        }
        self.retained_drag = Some(retained);
        self.sync_drag_video_focus(None);
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event": "drag_origin_retired_retaining_gesture",
                "connection_id": connection,
                "attachment": attachment,
                "window_id": window_id,
                "press_id": press_id,
            })
        );
        self.control_event(
            connection,
            ServerEvent::AttachmentRetired {
                attachment,
                reason: RetirementReason::SourceClosed,
                cleanup: CleanupResult::Complete,
                retained_press: Some(press_id),
            },
        );
        true
    }

    fn finish_retained_drag_after_up(&mut self) -> (Result<()>, CleanupResult) {
        self.release_retained_drag_inner(false)
    }

    pub(super) fn release_retained_drag(&mut self) -> CleanupResult {
        self.release_retained_drag_inner(true).1
    }

    fn release_retained_drag_inner(&mut self, cancel_queues: bool) -> (Result<()>, CleanupResult) {
        let Some(mut retained) = self.retained_drag.take() else {
            return (Ok(()), CleanupResult::Complete);
        };
        let connection = retained.connection_id;
        let attachment = retained.origin_attachment;
        if cancel_queues {
            self.cancel_held_moves(
                Some(connection),
                Some(attachment),
                "retained drag input is being released",
            );
            self.hit_tests.invalidate_drag();
        }
        self.forget_view_input(attachment);
        self.sync_drag_video_focus(None);
        let _ = self.state.begin_release(attachment);
        let native = retained.release_native();
        let text = self.text.cleanup(attachment);
        let text_complete = matches!(text, CleanupResult::Complete);
        if self.viewport.parked_retiring_attachment(attachment) {
            let _ = self.advance_parked_placements(true);
        }
        let placement_pending = self.viewport.parked_retiring_attachment(attachment);
        let cleanup = if native.is_ok() && text_complete && !placement_pending {
            let _ = self.state.confirm_released(attachment);
            CleanupResult::Complete
        } else {
            let started = Instant::now();
            let observed = self.tracker.revision();
            let broker_notice = self.broker_notice();
            let pending = match &native {
                Err(error) => CleanupResult::Pending {
                    error: Self::failure(ErrorCode::CleanupPending, format!("{error:#}")),
                },
                Ok(()) if !text_complete => text,
                Ok(()) => viewport::pending_restore(),
            };
            let mut recovery =
                CleanupRecovery::new(attachment, started, observed, text_complete, broker_notice);
            recovery.observe_parked(!placement_pending);
            recovery.pending(started, pending.clone());
            self.cleanup_recovery = Some(recovery);
            pending
        };
        drop(retained);
        self.lease_changed();
        (native, cleanup)
    }

    fn expire_retained_drag(&mut self) {
        let drag_original = self.active_drag_original().cloned();
        let alive = {
            let Some(retained) = self.retained_drag.as_mut() else {
                return;
            };
            let now = Instant::now();
            if now >= retained.deadline
                || !retained.input.owns_button(anyremote_input::Button::Left)
            {
                false
            } else if let Some(original) = drag_original
                .as_ref()
                .filter(|orig| orig.id == retained.target.id())
            {
                match Self::retained_drag_sibling_state(retained, original) {
                    Some(anyremote_windows_control::ThreadDragOwner::SiblingActive(_)) => {
                        retained.pending_thread_drag = None;
                        true
                    }
                    Some(anyremote_windows_control::ThreadDragOwner::SiblingPending(_)) => {
                        retained.retain_pending_thread_drag(now)
                    }
                    _ => false,
                }
            } else {
                false
            }
        };
        if !alive {
            let _ = self.release_retained_drag();
        }
    }

    fn expire_pending_thread_drag(&mut self) {
        let drag_original = self.active_drag_original().cloned();
        let should_release = {
            let Some(active) = &mut self.active else {
                return;
            };
            let Ok(view) = active.view.window_mut() else {
                return;
            };
            let Some(pending) = view.pending_thread_drag else {
                return;
            };
            let now = Instant::now();
            let snapshot = crate::runtime::hit_test::live_snapshot_retry(&view.target).ok();
            let probe = snapshot.as_ref().unwrap_or(&view.previous);
            let original = drag_original.as_ref().unwrap_or(&view.previous);
            let state_result =
                crate::runtime::hit_test::thread_drag_owner_retry(&view.input, original, probe);
            let state = match state_result {
                Ok(state) => state,
                Err(anyremote_windows_control::Error::StateChanged) => {
                    if now < pending.deadline
                        && view.input.owns_button(anyremote_input::Button::Left)
                    {
                        return;
                    }
                    None
                }
                Err(_) => None,
            };
            if matches!(
                state,
                Some(
                    anyremote_windows_control::ThreadDragOwner::SourceMove { .. }
                        | anyremote_windows_control::ThreadDragOwner::SiblingActive(_)
                )
            ) || (snapshot.as_ref().is_some_and(|snap| snap.foreground)
                && !matches!(
                    state,
                    Some(anyremote_windows_control::ThreadDragOwner::SourcePending)
                ))
            {
                view.pending_thread_drag = None;
                false
            } else if now >= pending.deadline
                || !view.input.owns_button(anyremote_input::Button::Left)
            {
                view.pending_thread_drag = None;
                // SAFETY: read-only foreground query when the grace deadline expires.
                let source_fg = snapshot.as_ref().map_or_else(
                    || unsafe { GetForegroundWindow() } == view.target.hwnd(),
                    |snap| snap.foreground,
                );
                view.family_foreground && !source_fg
            } else if matches!(
                state,
                Some(
                    anyremote_windows_control::ThreadDragOwner::SiblingPending(_)
                        | anyremote_windows_control::ThreadDragOwner::SourcePending
                )
            ) {
                false
            } else {
                // Keep waiting through transient null-foreground or same-thread
                // transitions until deadline; release early only if a genuinely
                // foreign window actually took foreground.
                // SAFETY: read-only foreground query on the current input desktop.
                let fg = unsafe { GetForegroundWindow() };
                if fg.0.is_null()
                    || fg == view.target.hwnd()
                    || view.target.owns_thread_window(fg).unwrap_or(false)
                {
                    false
                } else {
                    view.pending_thread_drag = None;
                    view.family_foreground
                }
            }
        };
        if should_release {
            self.release_view();
        }
    }

    fn refresh_family(&mut self) -> Result<()> {
        self.refresh_family_with(InputController::set_targets_preserving_root_drag)
    }

    fn refresh_family_with(
        &mut self,
        set_targets: impl FnOnce(
            &mut InputController,
            &[TrackedWindow],
        )
            -> std::result::Result<(), anyremote_windows_control::ControlError>,
    ) -> Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let ViewTarget::Window { app_id, window_id } = active.identity.target else {
            // Foreground changes are ordinary desktop operations, not loss of
            // a window-family grant. Desktop mappings are checked separately.
            return Ok(());
        };
        let Some(root) = self
            .catalog
            .members
            .get(&window_id)
            .filter(|member| member.app_id == app_id && member.role == WindowRole::Independent)
        else {
            self.retire_unsolicited(RetirementReason::Failure(Failure {
                code: ErrorCode::InvalidRequest,
                message: "attachment root changed application or window role".into(),
            }));
            return Ok(());
        };
        let previous = root.snapshot.clone();
        let members = self.catalog.family(window_id)?;
        let foreground = members
            .iter()
            .any(|m| m.snapshot.visible && !m.snapshot.minimized && m.effective_foreground());
        let drag_original = self.active_drag_original().cloned();
        let was_thread_drag = self.active_thread_drag();
        let (was_family_foreground, retain_foreground) = {
            let view = self
                .active
                .as_mut()
                .expect("retained attachment")
                .view
                .window_mut()?;
            let original = drag_original.as_ref().unwrap_or(&view.previous);
            let owner =
                crate::runtime::hit_test::thread_drag_owner_retry(&view.input, original, &previous);
            let retain = if foreground {
                if !matches!(
                    owner,
                    Ok(Some(
                        anyremote_windows_control::ThreadDragOwner::SourcePending
                    ))
                ) {
                    view.pending_thread_drag = None;
                }
                true
            } else {
                match owner {
                    Ok(Some(anyremote_windows_control::ThreadDragOwner::SiblingActive(_))) => {
                        view.pending_thread_drag = None;
                        true
                    }
                    Ok(Some(
                        anyremote_windows_control::ThreadDragOwner::SiblingPending(_)
                        | anyremote_windows_control::ThreadDragOwner::SourcePending,
                    )) => view.retain_pending_thread_drag(Instant::now()),
                    _ => {
                        let now = Instant::now();
                        // SAFETY: read-only foreground query during a bounded pending transition.
                        let fg = unsafe { GetForegroundWindow() };
                        let same_thread_or_null = fg.0.is_null()
                            || fg == view.target.hwnd()
                            || view.target.owns_thread_window(fg).unwrap_or(false);
                        if same_thread_or_null
                            && view.input.owns_button(anyremote_input::Button::Left)
                            && (view
                                .pending_thread_drag
                                .is_some_and(|pending| now < pending.deadline)
                                || ((was_thread_drag
                                    || matches!(
                                        owner,
                                        Err(anyremote_windows_control::Error::StateChanged)
                                    ))
                                    && view.retain_pending_thread_drag(now)))
                        {
                            true
                        } else {
                            view.pending_thread_drag = None;
                            false
                        }
                    }
                }
            };
            (view.family_foreground, retain)
        };
        if was_family_foreground && !retain_foreground {
            self.release_view();
        }
        let active = self.active.as_mut().expect("retained attachment");
        let before = active.input_snapshot();
        // Native cleanup may still need an old popup. The stream always uses
        // the newly authorized family. No new input can claim a Releasing lease.
        let mut pending = None;
        if !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
            let root_id = active.view.window_mut()?.target.id();
            let targets = interactive_input_targets(root_id, &members);
            if let Err(error) = set_targets(&mut active.view.window_mut()?.input, &targets) {
                if error.cleanup.is_some()
                    && matches!(
                        error.cause,
                        anyremote_windows_control::ControlFailure::Native(
                            anyremote_windows_control::Error::CleanupPending
                        )
                    )
                {
                    pending = Some(anyhow::Error::new(error));
                } else {
                    return Err(error.into());
                }
            }
        }
        let scope_cleaned =
            before != active.input_snapshot() && !active.view.keyboard_state().synchronized;
        if pending.is_some() {
            self.release_view_after(pending);
        } else if scope_cleaned {
            self.release_view();
        }
        let window = self
            .active
            .as_mut()
            .expect("retained attachment")
            .view
            .window_mut()?;
        if let Err(error) = window.stream.observe(&members) {
            crate::diagnostic!("active window stream observe failed: {error:#}");
            self.retire_unsolicited(RetirementReason::Failure(Self::failure(
                ErrorCode::Codec,
                error,
            )));
            return Ok(());
        }
        // This family was already validated and committed by observe. A second
        // native read here can turn a later WinEvent into unrelated input cleanup.
        window.previous = previous;
        window.family_foreground = retain_foreground;
        Ok(())
    }

    // SetForegroundWindow can trigger several WinEvents. Observe the result
    // without repeating activation or sleeping in the native actor. This timeout
    // bounds a pending protocol reply only; it does not batch window events.
    fn complete_activation(&mut self) {
        let Some(pending) = self.activation.take() else {
            return;
        };
        let result = (|| -> Result<_> {
            self.state
                .attachment(pending.connection, pending.attachment)?;
            if self.catalog_fault.is_some()
                || self.observation_recovery.is_some()
                || self.observed != self.tracker.revision()
            {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            let active = self
                .active
                .as_ref()
                .context("attachment is no longer active")?;
            ensure!(
                active.identity.id == pending.attachment
                    && self
                        .catalog
                        .family(active.window_id()?)?
                        .iter()
                        .any(|member| {
                            member.target.id() == pending.target.id()
                                && Some(member.app_id) == active.identity.target.app_id()
                        }),
                "activation target left the attached window family"
            );
            let snapshot = pending.target.snapshot()?;
            let window = self.info(&pending.target, &snapshot)?;
            if let Some(member) = self.catalog.members.get_mut(&pending.target.id().value()) {
                member.snapshot = snapshot;
            }
            Ok(window)
        })();
        match result {
            Ok(window) => {
                if should_wait_for_activation_settle(
                    window.foreground,
                    pending.settle_deadline,
                    Instant::now(),
                ) {
                    self.activation = Some(pending);
                    return;
                }
                self.broadcast(ServerEvent::WindowChanged {
                    root_translation: None,
                    window: window.clone(),
                });
                if let Some(active) = &mut self.active
                    && active.identity.id == pending.attachment
                {
                    active.view.refresh_frame();
                }
                self.control_event(
                    pending.connection,
                    build_activation_event(pending.request, pending.attachment, window),
                );
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<anyremote_windows_control::Error>(),
                    Some(anyremote_windows_control::Error::StateChanged)
                ) && Instant::now() < pending.deadline =>
            {
                self.activation = Some(pending);
            }
            Err(error) => self.control_event(
                pending.connection,
                ServerEvent::Error {
                    request_id: pending.request,
                    attachment: Some(pending.attachment),
                    error: Self::failure(control_error_code(&error), error),
                },
            ),
        }
    }

    fn video(&mut self) {
        self.video_views();
    }

    fn maybe_log_video_tx_stall(&mut self, connection: u64) {
        if self.active.is_none() {
            return;
        }
        let stalled = self
            .clients
            .get(&connection)
            .and_then(|c| c.telemetry.as_ref())
            .and_then(|t| t.ms_since_video_tx())
            .is_some_and(|ms| ms >= 3000);
        if stalled {
            self.log_pipeline_snapshot(connection, "video_tx_stall", false);
        }
    }

    fn log_pipeline_snapshot(&mut self, connection: u64, trigger: &str, force: bool) {
        const COOLDOWN: Duration = Duration::from_secs(5);
        let now = Instant::now();
        if !force
            && self
                .last_stall_dump
                .is_some_and(|last| now.duration_since(last) < COOLDOWN)
        {
            return;
        }
        let Some(telemetry) = self
            .clients
            .get(&connection)
            .and_then(|c| c.telemetry.as_ref())
            .map(|t| t.summary())
        else {
            return;
        };
        self.last_stall_dump = Some(now);
        let active_id = self.active.as_ref().map(|a| a.identity.id);
        let routes = self.media_routes.summary(active_id);
        crate::diagnostic!(
            "host_pipeline_snapshot trigger={trigger} conn={connection} {telemetry} active={active_id:?} parked={} obs_rec={} cat_fault={} vp_busy={} lease={:?} routes=[{routes}]",
            self.parallel.parked.len(),
            self.observation_recovery.is_some(),
            self.catalog_fault.is_some(),
            self.viewport.busy(),
            self.state.snapshot().lease,
        );
    }

    fn apply_tray_interaction_hint(
        &mut self,
        desktop: &anyremote_windows_control::DesktopSnapshot,
        desktop_grant: Option<&mut native::desktop_windows::DesktopEligible>,
    ) {
        let now = Instant::now();
        let Some(hint) = &mut self.last_tray_interaction else {
            return;
        };
        if now >= hint.expires_at {
            self.last_tray_interaction = None;
            return;
        }
        let Some(grant) = desktop_grant else {
            self.last_tray_interaction = None;
            return;
        };
        if hint.matched_window_id.is_some() {
            return;
        }
        if !hint.click_completed && !hint.click_signal.is_started() {
            return;
        }
        let candidate = find_tray_popup_candidate(desktop, grant, hint, |id| {
            self.catalog.is_reusable_transient_popup(id)
        });
        if let Some(candidate) = candidate {
            // Promote out of `owned` into standalone `roots` so tray menus and
            // hover flyouts stay anchored beside the local tray icon even when
            // the application's main window is visible on the same thread.
            grant.owned.remove(&candidate);
            grant.roots.insert(candidate);
            let is_hover = hint.action == anyremote_session::TrayIconAction::Hover;
            self.catalog
                .admit_transient_popup(candidate, hint.click_signal.anchor(), is_hover);
            if hint.click_completed {
                self.last_tray_interaction = None;
            } else {
                hint.matched_window_id = Some(candidate);
            }
        }
    }
}

const TRAY_INTERACTION_HINT_TTL: Duration = Duration::from_secs(2);

struct TrayInteractionHint {
    connection: u64,
    request_id: RequestId,
    action: anyremote_session::TrayIconAction,
    click_signal: std::sync::Arc<crate::tray::TrayClickSignal>,
    click_completed: bool,
    owner_pids: std::collections::HashSet<u32>,
    pre_existing: std::collections::HashSet<isize>,
    matched_window_id: Option<u64>,
    expires_at: Instant,
}

/// Builds a `ServerEvent::Activation` deriving `outcome` strictly from
/// `window.foreground` so the protocol validation invariant holds by construction.
fn build_activation_event(
    request_id: RequestId,
    attachment: u64,
    window: WindowInfo,
) -> ServerEvent {
    let outcome = if window.foreground {
        ActivationOutcome::Foreground
    } else {
        ActivationOutcome::NotForeground
    };
    ServerEvent::Activation {
        request_id,
        attachment,
        outcome,
        window,
    }
}

/// Orders directory events from a single sweep deterministically so windows
/// that minimized, hid, or lost foreground ALWAYS precede windows gaining
/// foreground or opening, preserving causal foreground-fallback detection.
fn sort_directory_updates(updates: &mut [ServerEvent]) {
    updates.sort_by_key(|event| match event {
        ServerEvent::WindowChanged { window, .. } => {
            let priority = if !window.visible || window.minimized || !window.foreground {
                0u8
            } else {
                1u8
            };
            (priority, window.window_id)
        }
        ServerEvent::WindowOpened { window } => (2u8, window.window_id),
        _ => (3u8, 0u64),
    });
}

fn is_tray_popup_window_eligible(
    id: u64,
    class_name: &str,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    extended_style: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE,
    grant: &native::desktop_windows::DesktopEligible,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
        WS_THICKFRAME,
    };

    if (style.0 & WS_CHILD.0) != 0 {
        return false;
    }
    if matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "EdgeUiInputTopWndClass"
            | "tooltips_class32"
            | "Windows.UI.Core.CoreWindow"
            | "Windows.UI.Core.CoreComponentInputSource"
            | "TaskListThumbnailWnd"
    ) {
        return false;
    }
    let is_menu_class = class_name == "#32768";
    let is_overlay = grant.overlays.contains(&id);
    let is_popup_like = is_menu_class
        || is_overlay
        || (style.0 & WS_POPUP.0) != 0
        || (extended_style.0 & WS_EX_TOOLWINDOW.0) != 0;
    if !is_popup_like {
        return false;
    }
    // Only exclude framed main application windows in `grant.roots`. Custom
    // tray context menus (Discord Electron, Telegram Qt, WeChat, QQMusic) are
    // often admitted into `grant.overlays` / `grant.roots` when the app's main
    // window is hidden in the tray, and MUST still be promoted to
    // `transient_popup` so they anchor at the local clicked tray icon instead
    // of being auto-mapped by `RelatedWindows` at remote taskbar coordinates.
    const MAIN_WINDOW_FRAME_STYLES: u32 =
        WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
    let is_framed_main_root = grant.roots.contains(&id)
        && !is_overlay
        && !is_menu_class
        && (extended_style.0 & WS_EX_TOOLWINDOW.0) == 0
        && (style.0 & MAIN_WINDOW_FRAME_STYLES) != 0;
    !is_framed_main_root
}

fn find_tray_popup_candidate(
    desktop: &anyremote_windows_control::DesktopSnapshot,
    grant: &native::desktop_windows::DesktopEligible,
    hint: &TrayInteractionHint,
    is_reusable_transient: impl Fn(u64) -> bool,
) -> Option<u64> {
    let mut fallback: Option<u64> = None;
    for w in &desktop.windows {
        let id = w.target.id().value();
        let blocked_pre_existing =
            hint.pre_existing.contains(&(w.snapshot.hwnd.0 as isize)) && !is_reusable_transient(id);
        if !w.snapshot.visible
            || w.snapshot.minimized
            || w.snapshot.window.width() == 0
            || w.snapshot.window.height() == 0
            || blocked_pre_existing
            || w.root != w.snapshot.hwnd
        {
            continue;
        }
        if !grant.roots.contains(&id) && !grant.owned.contains(&id) {
            continue;
        }
        if !is_tray_popup_window_eligible(id, &w.class_name, w.style, w.extended_style, grant) {
            continue;
        }
        let is_menu_class = w.class_name == "#32768";
        let pid_matches = if hint.owner_pids.is_empty() {
            is_menu_class || w.snapshot.foreground
        } else {
            hint.owner_pids.contains(&w.snapshot.pid)
                || (is_menu_class
                    && menu_owner_pid(w.snapshot.thread_id)
                        .is_some_and(|pid| hint.owner_pids.contains(&pid)))
        };
        if !pid_matches {
            continue;
        }
        if !hint.owner_pids.is_empty() {
            return Some(id);
        }
        fallback.get_or_insert(id);
    }
    fallback
}

fn menu_owner_pid(thread_id: u32) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only GUI thread info lookup on the enumerated popup thread.
    unsafe { GetGUIThreadInfo(thread_id, &mut info) }.ok()?;
    if info.hwndMenuOwner.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: read-only PID lookup on the menu owner HWND.
    unsafe {
        GetWindowThreadProcessId(info.hwndMenuOwner, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

fn dismiss_transient_popup(hwnd: HWND, thread_id: u32) {
    use windows::{
        Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::{
                Input::KeyboardAndMouse::VK_ESCAPE,
                WindowsAndMessaging::{
                    ASFW_ANY, AllowSetForegroundWindow, FindWindowW, GUITHREADINFO,
                    GetForegroundWindow, GetGUIThreadInfo, GetShellWindow,
                    GetWindowThreadProcessId, IsWindow, IsWindowVisible, SetForegroundWindow,
                    WA_INACTIVE, WM_ACTIVATE, WM_CANCELMODE, WM_KEYDOWN, WM_KEYUP,
                },
            },
        },
        core::w,
    };
    // SAFETY: asynchronous dismissal messages and neutral foreground transfer
    // for an already-authorized popup menu HWND being detached by the client.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return;
        }
        let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let menu_owner = if GetGUIThreadInfo(thread_id, &mut info).is_ok()
            && !info.hwndMenuOwner.0.is_null()
            && info.hwndMenuOwner != hwnd
            && IsWindow(Some(info.hwndMenuOwner)).as_bool()
        {
            let _ = PostMessageW(
                Some(info.hwndMenuOwner),
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
            );
            Some(info.hwndMenuOwner)
        } else {
            None
        };
        let esc = WPARAM(usize::from(VK_ESCAPE.0));
        let _ = PostMessageW(Some(hwnd), WM_KEYDOWN, esc, LPARAM(0x0001_0001));
        let _ = PostMessageW(Some(hwnd), WM_KEYUP, esc, LPARAM(0xC001_0001));

        // Custom-drawn tray context menus (DUI/Qt/Electron/WPF) generally
        // ignore WM_CANCELMODE and VK_ESCAPE and dismiss only when deactivated
        // (WM_ACTIVATE(WA_INACTIVE) / WM_ACTIVATEAPP / WM_KILLFOCUS). Transfer
        // foreground away to a neutral shell window outside `thread_id`.
        let fg = GetForegroundWindow();
        let popup_owns_fg = fg == hwnd
            || menu_owner == Some(fg)
            || (!fg.0.is_null() && GetWindowThreadProcessId(fg, None) == thread_id);
        if popup_owns_fg {
            let mut neutral = GetShellWindow();
            if neutral.0.is_null()
                || !IsWindow(Some(neutral)).as_bool()
                || GetWindowThreadProcessId(neutral, None) == thread_id
            {
                neutral = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
            }
            if !neutral.0.is_null()
                && IsWindow(Some(neutral)).as_bool()
                && GetWindowThreadProcessId(neutral, None) != thread_id
            {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = SetForegroundWindow(neutral);
            }
        }
        if !popup_owns_fg || GetForegroundWindow() == hwnd {
            let _ = PostMessageW(
                Some(hwnd),
                WM_ACTIVATE,
                WPARAM(WA_INACTIVE as usize),
                LPARAM(0),
            );
        }
    }
}

/// Excludes click-through non-activating owned popups (such as tab hover cards
/// and tooltips) from `InputController`'s input-authorization scope while
/// keeping them in visual capture (`window.stream.observe`). Such popups cannot
/// own keyboard focus or pointer capture; omitting them prevents transient
/// tooltip creation/destruction during scrolling from triggering `release_all`
/// and full input-epoch revocation.
fn interactive_input_targets(
    root_id: anyremote_windows_control::WindowId,
    members: &[crate::family::Member],
) -> Vec<TrackedWindow> {
    members
        .iter()
        .filter(|member| {
            member.target.id() == root_id || !(member.no_activate && member.click_through)
        })
        .map(|member| member.target.clone())
        .collect()
}

/// True when only the screen geometry of a non-activating owned popup (such as
/// a browser tab hover card or tooltip) changed while its identity, visibility,
/// focus, and title remained identical. Composited video frames already carry
/// live surface bounds, so broadcasting 60 Hz `WindowChanged` JSON over the
/// control stream is pure overhead.
fn is_quiet_non_activating_owned_motion(old: &WindowInfo, next: &WindowInfo) -> bool {
    old.role == WindowRole::Owned
        && next.role == WindowRole::Owned
        && old.no_activate
        && next.no_activate
        && !old.transient_popup
        && !next.transient_popup
        && !old.floating_overlay
        && !next.floating_overlay
        && old.window_id == next.window_id
        && old.app_id == next.app_id
        && old.parent_window_id == next.parent_window_id
        && old.frame == next.frame
        && old.title == next.title
        && old.app_name == next.app_name
        && old.app_group_id == next.app_group_id
        && old.process_id == next.process_id
        && old.process_start_time == next.process_start_time
        && old.dpi == next.dpi
        && old.monitor_dpi == next.monitor_dpi
        && old.visible == next.visible
        && old.enabled == next.enabled
        && old.minimized == next.minimized
        && old.mode == next.mode
        && old.foreground == next.foreground
        && old.fullscreen == next.fullscreen
}

fn requires_boundary_desktop_observe(message: &Message) -> bool {
    !matches!(
        message,
        Message::MediaSent { .. }
            | Message::BitrateScale { .. }
            | Message::Input {
                request: InputRequest {
                    command: InputCommand::Hover { .. },
                    ..
                },
                ..
            }
    )
}

fn is_independent_tray_window(window: &WindowInfo) -> bool {
    window.role == WindowRole::Independent && !window.transient_popup
}

fn is_media_candidate_window(window: &WindowInfo) -> bool {
    window.role == WindowRole::Independent && !window.transient_popup && !window.floating_overlay
}

fn control_error_attachment(command: &Command) -> Option<u64> {
    match command {
        Command::SetMappedWindowLayout { anchor, .. } => Some(*anchor),
        Command::SelectView { attachment }
        | Command::WindowHitTest { attachment, .. }
        | Command::StartAppAudio { attachment, .. }
        | Command::SetWindowMode { attachment, .. }
        | Command::SetWindowViewport { attachment, .. } => Some(*attachment),
        _ => None,
    }
}

fn control_error_code(error: &anyhow::Error) -> ErrorCode {
    if error.is::<parallel_views::CleanupPending>() {
        return ErrorCode::CleanupPending;
    }
    if error.is::<viewport::ViewportBusy>() || error.is::<crate::audio::AudioBusy>() {
        return ErrorCode::Busy;
    }
    use anyremote_windows_control::Error;
    match error.downcast_ref::<Error>() {
        Some(Error::NotForeground) => ErrorCode::NotForeground,
        Some(Error::StaleTarget | Error::Closed) => ErrorCode::SourceClosed,
        Some(Error::StateChanged | Error::StaleGeometry) => ErrorCode::StaleGeometry,
        Some(_) => ErrorCode::Platform,
        None if error.downcast_ref::<windows::core::Error>().is_some() => ErrorCode::Platform,
        None => ErrorCode::InvalidRequest,
    }
}

/// Round sub-millisecond remaining waits up to 1 ms so `MsgWaitForMultipleObjectsEx`
/// does not spin with a 0 ms timeout right before a protocol deadline expires.
fn timeout_ms_until(deadline: Instant, now: Instant) -> u32 {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return 0;
    }
    remaining
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(u32::MAX - 1)) as u32
}

/// Extracts the executable filename (e.g. `powershell.exe`) from a Win32
/// KnownFolder-GUID AUMID such as
/// `{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe`.
/// Returns `None` for normal packaged or registered AppUserModelIDs.
fn known_folder_aumid_exe_name(aumid: &str) -> Option<&str> {
    let trimmed = aumid.trim();
    if !trimmed.starts_with('{') || !trimmed.contains("}\\") {
        return None;
    }
    let name = trimmed.rsplit(['\\', '/']).next()?;
    let lower_exe = name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe");
    lower_exe.then_some(name)
}

fn strip_exe_suffix(filename: &str) -> Option<&str> {
    let trimmed = filename.trim();
    if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
        Some(&trimmed[..trimmed.len() - 4])
    } else if !trimmed.is_empty() {
        Some(trimmed)
    } else {
        None
    }
}

/// Extracts the meaningful application token from an unpackaged desktop AUMID
/// (for example `dev.example.mail-app` -> `mail-app`, `electron.app.Editor` ->
/// `Editor`, `com.vendor.MyApp.Desktop` -> `MyApp`) for lowest-priority matching
/// against live executable stems and app display names when WinRT `AppInfo()`
/// and `PKEY_AppUserModel_ID` are absent.
fn aumid_fallback_token(aumid: &str) -> Option<&str> {
    let trimmed = aumid.trim();
    if trimmed.is_empty()
        || trimmed.contains('!')
        || trimmed.contains('\\')
        || trimmed.contains('/')
        || crate::notifications::is_non_activatable_system_toast_aumid(trimmed)
    {
        return None;
    }
    const GENERIC_SUFFIXES: &[&str] = &[
        "app",
        "client",
        "desktop",
        "gui",
        "main",
        "notification",
        "notifications",
        "toast",
        "tray",
    ];
    let candidate = trimmed
        .rsplit('.')
        .find(|segment| {
            let s = segment.trim();
            !s.is_empty() && !GENERIC_SUFFIXES.iter().any(|g| s.eq_ignore_ascii_case(g))
        })?
        .trim();
    let alnum_len = candidate
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    (alnum_len >= 2).then_some(candidate)
}

pub(crate) fn normalized_app_token_matches(token: &str, candidate: &str) -> bool {
    let mut left = token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase());
    let mut right = candidate
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase());
    let mut matched_any = false;
    loop {
        match (left.next(), right.next()) {
            (Some(a), Some(b)) if a == b => matched_any = true,
            (None, None) => return matched_any,
            _ => return false,
        }
    }
}

fn process_exe_filename(pid: u32) -> Option<String> {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    if pid == 0 {
        return None;
    }
    // SAFETY: Query-only process handle closed immediately after image name query.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let path = crate::app_identity::process_image_path(handle);
    // SAFETY: Closes the handle opened immediately above.
    unsafe {
        let _ = CloseHandle(handle);
    }
    path?
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    #[test]
    fn timeout_ms_until_rounds_sub_millisecond_up_and_preserves_zero() {
        let now = Instant::now();
        assert_eq!(timeout_ms_until(now, now), 0);
        assert_eq!(timeout_ms_until(now - Duration::from_millis(5), now), 0);
        assert_eq!(timeout_ms_until(now + Duration::from_micros(1), now), 1);
        assert_eq!(timeout_ms_until(now + Duration::from_micros(999), now), 1);
        assert_eq!(timeout_ms_until(now + Duration::from_millis(1), now), 1);
        assert_eq!(timeout_ms_until(now + Duration::from_micros(1_001), now), 2);
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use anyremote_session::WindowRole;
    use anyremote_windows_control::WindowTracker;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        },
        core::w,
    };

    #[test]
    fn interactive_input_targets_excludes_click_through_no_activate_popups_only() {
        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                // SAFETY: destroys the private hidden window owned by this test.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        let create_hidden = || {
            // SAFETY: private hidden STATIC window with no visibility or activation.
            HiddenWindow(unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    80,
                    80,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        };

        let stable_snapshot = |target: &TrackedWindow| {
            for _ in 0..32 {
                match target.snapshot() {
                    Ok(snap) => return snap,
                    Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
                    Err(err) => panic!("unexpected snapshot error: {err:?}"),
                }
            }
            panic!("snapshot did not stabilize");
        };

        let tracker = WindowTracker::new().unwrap();
        let w_root = create_hidden();
        let w_dialog = create_hidden();
        let w_dropdown = create_hidden();
        let w_tooltip = create_hidden();

        let root = tracker.track(w_root.0).unwrap();
        let dialog = tracker.track(w_dialog.0).unwrap();
        let dropdown = tracker.track(w_dropdown.0).unwrap();
        let tooltip = tracker.track(w_tooltip.0).unwrap();

        let make_member = |target: &TrackedWindow,
                           role: WindowRole,
                           parent: Option<u64>,
                           no_activate: bool,
                           click_through: bool,
                           z_order: u32| crate::family::Member {
            target: target.clone(),
            snapshot: stable_snapshot(target),
            app_id: 1,
            app_name: None,
            app_group_id: None,
            parent,
            role,
            no_activate,
            click_through,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            z_order,
        };

        let members = vec![
            // Primary root is always authorized, even if flagged no_activate + click_through.
            make_member(&root, WindowRole::Independent, None, true, true, 0),
            // Activating owned dialog/menu remains authorized.
            make_member(
                &dialog,
                WindowRole::Owned,
                Some(root.id().value()),
                false,
                false,
                1,
            ),
            // Interactive WS_EX_NOACTIVATE popup (e.g. Terminal dropdown, WeChat emoji panel)
            // has click_through == false and must remain authorized.
            make_member(
                &dropdown,
                WindowRole::Owned,
                Some(root.id().value()),
                true,
                false,
                2,
            ),
            // Click-through tooltip / hover card (WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)
            // must be excluded so its churn cannot revoke input ownership.
            make_member(
                &tooltip,
                WindowRole::Owned,
                Some(root.id().value()),
                true,
                true,
                3,
            ),
        ];

        let authorized_ids: Vec<_> = interactive_input_targets(root.id(), &members)
            .into_iter()
            .map(|target| target.id())
            .collect();
        assert_eq!(authorized_ids, [root.id(), dialog.id(), dropdown.id()]);
    }

    #[test]
    fn known_folder_aumid_exe_name_identifies_win32_path_aumids_only() {
        assert_eq!(
            known_folder_aumid_exe_name(
                r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe"
            ),
            Some("powershell.exe")
        );
        assert_eq!(
            known_folder_aumid_exe_name("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
            None
        );
        assert_eq!(known_folder_aumid_exe_name("AnyRemote.Desktop"), None);
    }

    #[test]
    fn aumid_fallback_token_matches_unpackaged_desktop_apps_without_false_positives() {
        assert_eq!(
            aumid_fallback_token("dev.example.mail-app"),
            Some("mail-app")
        );
        assert_eq!(
            aumid_fallback_token("electron.app.CodeEditor"),
            Some("CodeEditor")
        );
        assert_eq!(
            aumid_fallback_token("com.vendor.ChatBox.Desktop"),
            Some("ChatBox")
        );
        assert_eq!(aumid_fallback_token("com.vendor.Tool.Tray"), Some("Tool"));

        // Packaged, KnownFolder-path, and Windows internal system toast AUMIDs are excluded.
        assert_eq!(
            aumid_fallback_token(
                "Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows"
            ),
            None
        );
        assert_eq!(
            aumid_fallback_token(
                r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe"
            ),
            None
        );
        assert_eq!(
            aumid_fallback_token("Windows.SystemToast.WindowsUpdate.MoNotification2"),
            None
        );
        assert_eq!(aumid_fallback_token("a"), None);

        assert!(normalized_app_token_matches(
            "mail-app",
            strip_exe_suffix("mail-app.exe").unwrap()
        ));
        assert!(normalized_app_token_matches("mail-app", "Mail App"));
        assert!(normalized_app_token_matches("CodeEditor", "code_editor"));
        // Strict normalized equality prevents unrelated substring matches.
        assert!(!normalized_app_token_matches("mail", "mail-app"));
        assert!(!normalized_app_token_matches("mail-app", "Other Mail App"));
    }

    #[test]
    fn dismiss_transient_popup_deactivates_custom_popup_ignoring_cancelmode_and_escape() {
        crate::runtime::native_test_desktop::run(|| {
            use std::sync::OnceLock;
            use windows::{
                Win32::{
                    Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
                    System::Threading::GetCurrentThreadId,
                    UI::WindowsAndMessaging::{
                        DefWindowProcW, DispatchMessageW, GetWindowLongPtrW, IsWindowVisible, MSG,
                        PM_REMOVE, PeekMessageW, RegisterClassW, SW_HIDE, SetForegroundWindow,
                        ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_CANCELMODE, WM_KEYDOWN, WNDCLASSW,
                        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_VISIBLE,
                    },
                },
                core::w,
            };

            // Models custom DUI/Qt/Electron tray menus (such as TXMenuWindow) that
            // ignore WM_CANCELMODE and VK_ESCAPE and hide only on WM_ACTIVATE(WA_INACTIVE).
            unsafe extern "system" fn deactivate_only_popup_proc(
                hwnd: HWND,
                message: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                if message == WM_CANCELMODE || message == WM_KEYDOWN {
                    return LRESULT(0);
                }
                if message == WM_ACTIVATE && (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    // SAFETY: hides only this test's own popup HWND.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return LRESULT(0);
                }
                // SAFETY: default Win32 handling for all other messages on this test class.
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            }

            static CLASS: OnceLock<()> = OnceLock::new();
            CLASS.get_or_init(|| {
                // SAFETY: static test window class in this process only.
                unsafe {
                    assert_ne!(
                        RegisterClassW(&WNDCLASSW {
                            lpfnWndProc: Some(deactivate_only_popup_proc),
                            hInstance: HINSTANCE::default(),
                            lpszClassName: w!("AnyRemote.Test.DeactivateOnlyTrayPopup"),
                            ..Default::default()
                        }),
                        0
                    );
                }
            });

            struct OwnedWindow(HWND);
            impl Drop for OwnedWindow {
                fn drop(&mut self) {
                    // SAFETY: destroys only this private-desktop test HWND.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            #[link(name = "imm32")]
            unsafe extern "system" {
                fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
            }

            // SAFETY: opt out only this fresh private UI thread before its first
            // top-level WM_CREATE so implicit IME helper threads cannot retain
            // the private test desktop across CloseDesktop.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // SAFETY: creates a visible foreground popup on the isolated private test desktop.
            let popup = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("AnyRemote.Test.DeactivateOnlyTrayPopup"),
                    w!("custom-tray-menu"),
                    WS_POPUP | WS_VISIBLE,
                    40,
                    40,
                    200,
                    300,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });
            // SAFETY: private-desktop thread owns the popup window.
            let tid = unsafe {
                let _ = SetForegroundWindow(popup.0);
                assert!(IsWindowVisible(popup.0).as_bool());
                let _ = GetWindowLongPtrW(popup.0, GWL_STYLE);
                GetCurrentThreadId()
            };

            dismiss_transient_popup(popup.0, tid);

            // SAFETY: pump posted dismissal messages queued for this thread's test popup.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, Some(popup.0), 0, 0, PM_REMOVE).as_bool() {
                    let _ = DispatchMessageW(&msg);
                }
                assert!(
                    !IsWindowVisible(popup.0).as_bool(),
                    "custom popup ignoring WM_CANCELMODE/VK_ESCAPE must hide on deactivation"
                );
            }
        });
    }

    #[test]
    fn quiet_non_activating_owned_motion_filters_only_hover_geometry_churn() {
        let base = WindowInfo {
            window_id: 22,
            app_id: 1,
            parent_window_id: Some(10),
            role: WindowRole::Owned,
            frame: None,
            title: String::new(),
            app_name: None,
            app_group_id: None,
            process_id: 1234,
            process_start_time: Some(55),
            dpi: 192,
            monitor_dpi: 192,
            geometry: anyremote_session::Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [100, 100, 440, 340],
                client: [100, 100, 440, 340],
                capture_origin: [100, 100],
            },
            visible: true,
            enabled: true,
            minimized: false,
            mode: None,
            foreground: false,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            no_activate: true,
            fullscreen: false,
        };
        let mut slid = base.clone();
        slid.geometry.position_revision += 1;
        slid.geometry.window = [220, 100, 560, 380];
        slid.geometry.client = [220, 100, 560, 380];
        assert!(is_quiet_non_activating_owned_motion(&base, &slid));

        let mut hidden = slid.clone();
        hidden.visible = false;
        assert!(!is_quiet_non_activating_owned_motion(&base, &hidden));

        let mut activating = slid.clone();
        activating.no_activate = false;
        assert!(!is_quiet_non_activating_owned_motion(&base, &activating));

        let mut independent = slid.clone();
        independent.role = WindowRole::Independent;
        assert!(!is_quiet_non_activating_owned_motion(&base, &independent));
    }

    #[test]
    fn tray_and_media_activity_filters_ignore_owned_popups_and_transient_overlays() {
        let mut window = WindowInfo {
            window_id: 22,
            app_id: 1,
            parent_window_id: None,
            role: WindowRole::Independent,
            frame: None,
            title: "Browser".into(),
            app_name: Some("Chrome".into()),
            app_group_id: None,
            process_id: 1234,
            process_start_time: Some(55),
            dpi: 192,
            monitor_dpi: 192,
            geometry: anyremote_session::Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 800, 600],
                client: [0, 0, 800, 600],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized: false,
            mode: None,
            foreground: false,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            no_activate: false,
            fullscreen: false,
        };
        assert!(is_independent_tray_window(&window));
        assert!(is_media_candidate_window(&window));

        window.floating_overlay = true;
        assert!(is_independent_tray_window(&window));
        assert!(!is_media_candidate_window(&window));

        window.floating_overlay = false;
        window.transient_popup = true;
        assert!(!is_independent_tray_window(&window));
        assert!(!is_media_candidate_window(&window));

        window.transient_popup = false;
        window.role = WindowRole::Owned;
        assert!(!is_independent_tray_window(&window));
        assert!(!is_media_candidate_window(&window));
    }

    #[test]
    fn passive_hover_skips_boundary_desktop_recheck_while_active_input_keeps_it() {
        assert!(!requires_boundary_desktop_observe(&Message::MediaSent {
            connection: 1,
            attachment: 1,
            delivered: true,
        }));
        assert!(!requires_boundary_desktop_observe(&Message::Input {
            connection: 1,
            request: InputRequest {
                id: RequestId::new(1).unwrap(),
                attachment: 1,
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                command: InputCommand::Hover {
                    mapping_id: 1,
                    point: [10, 20],
                },
            },
        }));
        assert!(requires_boundary_desktop_observe(&Message::Input {
            connection: 1,
            request: InputRequest {
                id: RequestId::new(2).unwrap(),
                attachment: 1,
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                command: InputCommand::Keyboard {
                    sequence: 1,
                    events: Vec::new(),
                },
            },
        }));
    }

    #[test]
    fn tray_popup_eligibility_admits_custom_overlay_menus_and_excludes_framed_main_windows() {
        use windows::Win32::UI::WindowsAndMessaging::{
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
            WS_POPUP,
        };

        let mut grant = native::desktop_windows::DesktopEligible::default();
        // Custom Electron/Qt/WeChat/QQMusic tray popup admitted as an overlay root.
        grant.roots.insert(101);
        grant.overlays.insert(101);
        assert!(is_tray_popup_window_eligible(
            101,
            "Qt51517QWindowPopupSaveBits",
            WS_POPUP,
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            &grant,
        ));

        // Frameless WS_POPUP tray menu admitted into `grant.roots` without WS_EX_TOOLWINDOW.
        grant.roots.insert(102);
        assert!(is_tray_popup_window_eligible(
            102,
            "Chrome_WidgetWin_1",
            WS_POPUP,
            WINDOW_EX_STYLE(0),
            &grant,
        ));

        // Standard Win32 `#32768` menu.
        assert!(is_tray_popup_window_eligible(
            103,
            "#32768",
            WS_POPUP,
            WS_EX_TOOLWINDOW,
            &grant,
        ));

        // Framed main application window opened by a tray click stays a normal window.
        grant.roots.insert(104);
        assert!(!is_tray_popup_window_eligible(
            104,
            "Chrome_WidgetWin_1",
            WS_OVERLAPPEDWINDOW | WS_POPUP,
            WINDOW_EX_STYLE(0),
            &grant,
        ));
        assert!(!is_tray_popup_window_eligible(
            104,
            "Chrome_WidgetWin_1",
            WS_OVERLAPPEDWINDOW,
            WINDOW_EX_STYLE(0),
            &grant,
        ));

        // Shell tooltip is never admitted as a tray context menu.
        assert!(!is_tray_popup_window_eligible(
            105,
            "tooltips_class32",
            WINDOW_STYLE(WS_POPUP.0),
            WS_EX_TOOLWINDOW,
            &grant,
        ));
    }

    #[test]
    fn sort_directory_updates_places_minimized_and_defocused_before_newly_foreground() {
        let make = |id: u64, minimized: bool, foreground: bool| WindowInfo {
            window_id: id,
            app_id: id,
            parent_window_id: None,
            role: WindowRole::Independent,
            frame: None,
            title: format!("win-{id}"),
            app_name: None,
            app_group_id: None,
            process_id: id as u32,
            process_start_time: None,
            dpi: 96,
            monitor_dpi: 96,
            geometry: anyremote_session::Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 400, 300],
                client: [0, 0, 400, 300],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized,
            mode: None,
            foreground,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            no_activate: false,
            fullscreen: false,
        };
        let mut updates = vec![
            ServerEvent::WindowOpened {
                window: make(30, false, true),
            },
            ServerEvent::WindowChanged {
                root_translation: None,
                window: make(20, false, true),
            },
            ServerEvent::WindowChanged {
                root_translation: None,
                window: make(10, true, false),
            },
        ];
        sort_directory_updates(&mut updates);
        let ids: Vec<u64> = updates
            .iter()
            .map(|e| match e {
                ServerEvent::WindowChanged { window, .. }
                | ServerEvent::WindowOpened { window } => window.window_id,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(ids, vec![10, 20, 30]);
    }

    #[test]
    fn activation_settle_waits_only_while_pending_and_before_deadline() {
        let now = Instant::now();
        let future = now + Duration::from_millis(100);
        assert!(should_wait_for_activation_settle(false, Some(future), now));
        assert!(!should_wait_for_activation_settle(true, Some(future), now));
        assert!(!should_wait_for_activation_settle(false, None, now));
        assert!(!should_wait_for_activation_settle(
            false,
            Some(now),
            now + Duration::from_millis(1),
        ));
    }

    #[test]
    fn build_activation_event_preserves_foreground_protocol_invariant() {
        let make = |foreground: bool, transient_popup: bool, no_activate: bool| WindowInfo {
            window_id: 55,
            app_id: 7,
            parent_window_id: None,
            role: WindowRole::Independent,
            frame: None,
            title: "WeChat Hover".into(),
            app_name: Some("WeChat".into()),
            app_group_id: None,
            process_id: 1234,
            process_start_time: None,
            dpi: 96,
            monitor_dpi: 96,
            geometry: anyremote_session::Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [1800, 1400, 2380, 1816],
                client: [1800, 1400, 2380, 1816],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized: false,
            mode: None,
            foreground,
            transient_popup,
            popup_anchor_remote: Some([2076, 1872]),
            floating_overlay: false,
            no_activate,
            fullscreen: false,
        };
        let req = RequestId::new(1).unwrap();

        // Hover popup tagged `no_activate` that actually holds Win32 foreground
        // on the host MUST report `Foreground` so `ServerEvent::validate()` succeeds.
        let fg_hover = build_activation_event(req, 5, make(true, true, true));
        fg_hover.validate().unwrap();
        assert!(matches!(
            fg_hover,
            ServerEvent::Activation {
                outcome: ActivationOutcome::Foreground,
                ..
            }
        ));

        // Non-foreground hover popup reports `NotForeground`.
        let bg_hover = build_activation_event(req, 5, make(false, true, true));
        bg_hover.validate().unwrap();
        assert!(matches!(
            bg_hover,
            ServerEvent::Activation {
                outcome: ActivationOutcome::NotForeground,
                ..
            }
        ));
    }
}
