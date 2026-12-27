//! Disposable process owning every WGC, compositor and codec resource.
use crate::{
    encoder_worker::{Completion, EncoderWorker},
    family::Member,
    media_heartbeat::MediaHeartbeat,
    media_ipc::{self, Command, Event, SceneSource, SceneSpec, SurfaceSpec},
    media_stream::{MediaStream, MediaStreamOptions, VisualWorker},
    monitor_media::{MonitorMedia, observe_capture_displays},
    native,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    Geometry, ViewTarget, WindowRole,
    media::{VideoFrame, ViewMapping},
};
use anyremote_windows_control::{TrackedWindow, WindowTracker};
use anyremote_windows_graphics::{Device, DevicePolicy};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufReader, BufWriter, Stdout},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::*,
};

const WAKE: u32 = WM_APP + 42;
const COMMAND_CAPACITY: usize = media_ipc::COMMAND_CAPACITY;
const STDOUT_PIPE_BUFFER_BYTES: usize = 512 * 1024;
const STDIN_PIPE_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct Output {
    writer: Arc<Mutex<BufWriter<Stdout>>>,
    heartbeat: Option<Arc<MediaHeartbeat>>,
}
impl Output {
    fn new(heartbeat: Option<Arc<MediaHeartbeat>>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(BufWriter::with_capacity(
                STDOUT_PIPE_BUFFER_BYTES,
                io::stdout(),
            ))),
            heartbeat,
        }
    }

    fn event(&self, event: Event) -> Result<()> {
        media_ipc::write_event(
            &mut *self.writer.lock().expect("media output poisoned"),
            &event,
        )
    }

    /// The parent supervises synchronous WGC/driver calls independently from
    /// the encoder job. When a shared-memory supervision heartbeat is attached,
    /// updates stay lock-free without per-frame JSON pipe flushes.
    fn work<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(heartbeat) = &self.heartbeat {
            let started = heartbeat.begin_busy();
            let result = work();
            heartbeat.end_busy(started);
            result
        } else {
            self.event(Event::Busy { active: true })?;
            let result = work();
            self.event(Event::Busy { active: false })?;
            result
        }
    }
}

enum WorkerStream {
    Window(MediaStream),
    Monitor(MonitorMedia),
}

impl WorkerStream {
    fn sent(&mut self, delivered: bool) {
        match self {
            Self::Window(s) => s.sent(delivered),
            Self::Monitor(s) => s.sent(delivered),
        }
    }
    fn request_keyframe(&mut self) {
        match self {
            Self::Window(s) => s.request_keyframe(),
            Self::Monitor(s) => s.request_keyframe(),
        }
    }
    fn refresh_frame(&mut self) {
        match self {
            Self::Window(s) => s.refresh_frame(),
            Self::Monitor(s) => s.refresh_frame(),
        }
    }
    fn set_bitrate_scale(&mut self, scale_pct: u8) {
        match self {
            Self::Window(s) => s.set_bitrate_scale(scale_pct),
            Self::Monitor(s) => s.set_bitrate_scale(scale_pct),
        }
    }
    fn set_video_codec(&mut self, codec: anyremote_session::media::VideoCodec) {
        match self {
            Self::Window(s) => s.set_video_codec(codec),
            Self::Monitor(s) => s.set_video_codec(codec),
        }
    }
    fn diagnostic_summary(&self) -> String {
        match self {
            Self::Window(s) => s.diagnostic_summary(),
            Self::Monitor(s) => s.diagnostic_summary(),
        }
    }
    fn discard_completion(&mut self, completion: Completion) {
        match self {
            Self::Window(s) => s.discard_completion(completion),
            Self::Monitor(s) => s.discard_completion(completion),
        }
    }
    fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        match self {
            Self::Window(s) => s.complete(completion),
            Self::Monitor(s) => s.complete(completion),
        }
    }
    fn poll(&mut self, encoder: &EncoderWorker) -> Result<()> {
        match self {
            Self::Window(s) => s.poll(encoder),
            Self::Monitor(s) => s.poll(encoder),
        }
    }
    fn pending_wait_ms(&self) -> Option<u32> {
        match self {
            Self::Window(s) => s.pending_wait_ms(),
            Self::Monitor(s) => s.pending_wait_ms(),
        }
    }
}

struct Configured {
    spec: SceneSpec,
    targets: HashMap<u64, TrackedWindow>,
    stream: Option<WorkerStream>,
    invalidated: bool,
}
impl Configured {
    fn members(&mut self, tracker: &WindowTracker) -> Result<Vec<Member>> {
        let SceneSource::WindowFamily {
            surfaces,
            allow_translation,
            ..
        } = &self.spec.source
        else {
            anyhow::bail!("monitor scene has no window members")
        };
        let allow_translation = *allow_translation;
        let ViewTarget::Window { app_id, window_id } = self.spec.identity.target else {
            anyhow::bail!("window scene target differs")
        };
        let ids: HashSet<_> = surfaces.iter().map(|s| s.window_id).collect();
        ensure!(
            ids.len() == surfaces.len()
                && ids.contains(&window_id)
                && ids.len() <= 64
                && surfaces
                    .iter()
                    .filter(|s| s.visible && !s.minimized)
                    .count()
                    <= crate::family::MAX_SURFACES,
            "invalid authorized capture identities"
        );
        self.targets.retain(|id, _| ids.contains(id));
        surfaces
            .iter()
            .enumerate()
            .map(|(index, spec)| {
                let target = match self.targets.get(&spec.window_id) {
                    Some(target) => target.clone(),
                    None => {
                        let target = tracker.track_read_only(HWND(spec.hwnd as usize as *mut _))?;
                        self.targets.insert(spec.window_id, target.clone());
                        target
                    }
                };
                let snapshot = target.snapshot()?;
                let matched = if allow_translation {
                    spec.matches_native_layout(&snapshot)
                } else {
                    spec.matches_native(&snapshot)
                };
                if !matched {
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
                Ok(Member {
                    target,
                    snapshot,
                    app_id,
                    app_name: None,
                    app_group_id: None,
                    parent: None,
                    role: WindowRole::Independent,
                    no_activate: false,
                    click_through: false,
                    transient_popup: false,
                    floating_overlay: false,
                    z_order: index as u32,
                })
            })
            .collect()
    }

    fn remap(&self, frame: &mut VideoFrame) -> Result<()> {
        let SceneSource::WindowFamily { surfaces, .. } = &self.spec.source else {
            return Ok(());
        };
        let by_child: HashMap<_, _> = surfaces
            .iter()
            .map(|spec| {
                let child = self
                    .targets
                    .get(&spec.window_id)
                    .context("missing capture identity")?;
                Ok((child.id().value(), spec))
            })
            .collect::<Result<_>>()?;
        remap_frame(frame, &by_child)
    }
}

fn remap_frame(frame: &mut VideoFrame, by_child: &HashMap<u64, &SurfaceSpec>) -> Result<()> {
    let ViewMapping::Window {
        window_id,
        geometry,
        surfaces,
    } = &mut frame.header.mapping
    else {
        anyhow::bail!("window capture returned desktop mapping")
    };
    let root_child_id = *window_id;
    let root = by_child
        .get(&root_child_id)
        .context("unknown capture root")?;
    *window_id = root.window_id;
    parent_revisions(geometry, root);
    let mut kept_root = false;
    surfaces.retain_mut(|surface| {
        if let Some(spec) = by_child.get(&surface.window_id) {
            if surface.window_id == root_child_id {
                kept_root = true;
            }
            surface.window_id = spec.window_id;
            parent_revisions(&mut surface.geometry, spec);
            true
        } else {
            // A transient owned popup (such as a browser hover card) that
            // closed while this P-frame was encoding drops cleanly from the
            // wire surface list instead of invalidating the frame into an IDR.
            false
        }
    });
    ensure!(kept_root, "capture root missing from surface mapping");
    Ok(())
}

fn parent_revisions(geometry: &mut Geometry, spec: &SurfaceSpec) {
    geometry.position_revision = spec.geometry.position_revision;
    geometry.layout_revision = spec.geometry.layout_revision;
    geometry.input_revision = spec.geometry.input_revision;
}

struct Worker {
    // Explicit shutdown drops captures, joins the encoder, then releases the
    // device while the owning native apartment still exists.
    configured: Option<Configured>,
    drag_visual: Option<VisualWorker>,
    encoder: Option<EncoderWorker>,
    device: Option<Arc<Device>>,
    tracker: WindowTracker,
    output: Output,
    software: bool,
    diagnostics: bool,
    video_codec: anyremote_session::media::VideoCodec,
    rate_scale_pct: u8,
    thread: u32,
}
impl Worker {
    fn pending_wait_ms(&self) -> u32 {
        self.configured
            .as_ref()
            .filter(|c| !c.invalidated)
            .and_then(|c| c.stream.as_ref()?.pending_wait_ms())
            .unwrap_or(u32::MAX)
    }

    fn initialize_media(&mut self) -> Result<()> {
        if self.device.is_none() {
            let device = if self.software {
                Device::new(DevicePolicy::Warp)?
            } else {
                match Device::new(DevicePolicy::Hardware) {
                    Ok(device) => device,
                    Err(hw_err) => {
                        crate::diagnostic!(
                            "hardware D3D11 device unavailable ({hw_err}); falling back to WARP"
                        );
                        Device::new(DevicePolicy::Warp)?
                    }
                }
            };
            let output = self.output.clone();
            let encode_started = std::sync::atomic::AtomicU64::new(0);
            self.encoder = Some(EncoderWorker::new_supervised(
                device.clone(),
                self.software,
                self.thread,
                WAKE,
                self.diagnostics,
                move |attachment, active| {
                    if let Some(heartbeat) = &output.heartbeat {
                        if active {
                            encode_started.store(
                                heartbeat.begin_encoding(attachment),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        } else {
                            let started =
                                encode_started.swap(0, std::sync::atomic::Ordering::Relaxed);
                            if started != 0 {
                                heartbeat.end_encoding(started);
                            }
                        }
                        Ok(())
                    } else {
                        output.event(if active {
                            Event::Encoding { attachment }
                        } else {
                            Event::Encoded { attachment }
                        })
                    }
                },
            )?);
            self.device = Some(device);
        }
        Ok(())
    }

    fn configure(&mut self, scene: Option<SceneSpec>) -> Result<()> {
        let Some(spec) = scene else {
            self.configured.take();
            return Ok(());
        };
        let previous = self.configured.take();
        let mut configured = match previous {
            Some(current) if current.spec.identity == spec.identity => current,
            _ => Configured {
                spec: spec.clone(),
                targets: HashMap::new(),
                stream: None,
                invalidated: false,
            },
        };
        if configured.spec.capture_epoch != spec.capture_epoch
            && let Some(WorkerStream::Window(stream)) = &mut configured.stream
        {
            stream.invalidate_pixels();
        }
        configured.spec = spec;
        configured.invalidated = false;
        self.configured = Some(configured);
        let result = self.apply();
        self.handle_scene_result(result)
    }

    fn apply(&mut self) -> Result<()> {
        self.initialize_media()?;
        let configured = self.configured.as_mut().context("missing scene")?;
        let device = self.device.as_ref().expect("initialized above").clone();
        match configured.spec.source.clone() {
            SceneSource::WindowFamily {
                drag_visual,
                allow_translation,
                preserve_alpha,
                video_tier,
                ..
            } => {
                let members = configured.members(&self.tracker)?;
                if let Some(WorkerStream::Window(stream)) = &mut configured.stream {
                    stream.set_allow_translation(allow_translation);
                    stream.set_video_tier(video_tier);
                    stream.observe(configured.spec.revision, &members)?;
                } else {
                    let ViewTarget::Window { app_id, window_id } = configured.spec.identity.target
                    else {
                        anyhow::bail!("window capture target differs")
                    };
                    let target = configured.targets.get(&window_id).context("missing root")?;
                    let mut identity = configured.spec.identity.clone();
                    identity.target = ViewTarget::Window {
                        app_id,
                        window_id: target.id().value(),
                    };
                    let mut stream = MediaStream::new(
                        identity,
                        configured.spec.revision,
                        target,
                        &members,
                        device.clone(),
                        (self.thread, WAKE),
                        MediaStreamOptions {
                            diagnostics: self.diagnostics,
                            allow_translation,
                            preserve_alpha,
                            video_tier,
                        },
                    )?;
                    stream.set_bitrate_scale(self.rate_scale_pct);
                    stream.set_video_codec(self.video_codec);
                    configured.stream = Some(WorkerStream::Window(stream));
                }
                if let Some(WorkerStream::Window(stream)) = &mut configured.stream {
                    if drag_visual.is_some() && self.drag_visual.is_none() {
                        match VisualWorker::start(device, (self.thread, WAKE)) {
                            Ok(worker) => self.drag_visual = Some(worker),
                            Err(error) => {
                                crate::diagnostic!("drag visual worker unavailable: {error:#}")
                            }
                        }
                    }
                    stream.set_drag_visual(drag_visual, self.drag_visual.as_ref());
                }
            }
            SceneSource::Monitor { spec } => {
                ensure!(
                    configured.spec.identity.target
                        == (ViewTarget::Desktop {
                            display_id: spec.display_id
                        }),
                    "monitor capture target differs"
                );
                if let Some(WorkerStream::Monitor(stream)) = &mut configured.stream {
                    stream.observe(configured.spec.revision, &spec)?;
                } else {
                    let mut matched = Vec::new();
                    for target in observe_capture_displays()? {
                        if spec.matches_native(&target) {
                            matched.push(target);
                        }
                    }
                    if matched.len() != 1 {
                        return Err(anyremote_windows_control::Error::StateChanged.into());
                    }
                    let target = matched.pop().expect("one monitor matched");
                    let mut stream = MonitorMedia::new(
                        &configured.spec.identity,
                        configured.spec.revision,
                        &spec,
                        target,
                        device,
                        (self.thread, WAKE),
                    )?;
                    stream.set_bitrate_scale(self.rate_scale_pct);
                    stream.set_video_codec(self.video_codec);
                    configured.stream = Some(WorkerStream::Monitor(stream));
                }
            }
        }
        Ok(())
    }
    fn handle_scene_result(&mut self, result: Result<()>) -> Result<()> {
        match result {
            Err(error) if scene_invalidated(&error) => {
                let configured = self
                    .configured
                    .as_mut()
                    .context("invalidation without a scene")?;
                if !configured.invalidated {
                    configured.invalidated = true;
                    if self.diagnostics {
                        crate::diagnostic!("media source invalidated: {error:#}");
                    }
                    self.output.event(Event::Invalidated {
                        attachment: configured.spec.identity.id,
                        revision: configured.spec.revision,
                    })?;
                }
                Ok(())
            }
            result => result,
        }
    }

    fn tick(&mut self) -> Result<()> {
        // Observe tracker failure even while no capture is attached. The auto-
        // reset event and native queue are the only scheduling inputs.
        self.tracker
            .wait_for_change(self.tracker.revision(), Some(Duration::ZERO))?;
        let result = self.capture();
        self.handle_scene_result(result)
    }

    fn capture(&mut self) -> Result<()> {
        let Some(encoder) = &self.encoder else {
            return Ok(());
        };
        let attachment = self.configured.as_ref().map(|scene| scene.spec.identity.id);
        let completion = encoder.take(attachment)?;
        let Some(configured) = &mut self.configured else {
            return Ok(());
        };
        if configured.invalidated {
            if let (Some(stream), Some(completion)) = (&mut configured.stream, completion) {
                stream.discard_completion(completion);
            }
            return Ok(());
        }
        let observed = match &configured.spec.source {
            SceneSource::WindowFamily { .. } => {
                configured.members(&self.tracker).and_then(|members| {
                    let Some(WorkerStream::Window(stream)) = &mut configured.stream else {
                        anyhow::bail!("missing window media")
                    };
                    stream.observe(configured.spec.revision, &members)
                })
            }
            SceneSource::Monitor { spec } => {
                let Some(WorkerStream::Monitor(stream)) = &mut configured.stream else {
                    anyhow::bail!("missing monitor media")
                };
                stream.observe(configured.spec.revision, spec)
            }
        };
        if let Err(error) = observed {
            if let (Some(stream), Some(completion)) = (&mut configured.stream, completion) {
                stream.discard_completion(completion);
            }
            return Err(error);
        }
        let Some(stream) = &mut configured.stream else {
            return Ok(());
        };
        if let WorkerStream::Window(window) = stream
            && let Some(packet) = window.take_feedback()
        {
            self.output
                .event(Event::Feedback(configured.spec.revision, packet))?;
        }
        let completed = match completion {
            Some(completion) => match stream.complete(completion)? {
                Some((revision, mut frame)) => {
                    configured.remap(&mut frame)?;
                    Some((revision, frame))
                }
                None => None,
            },
            None => None,
        };
        // Submit the next frame to the encoder thread BEFORE writing the
        // completed frame to the stdout IPC pipe so NVENC overlaps with IPC
        // transport. Always emit the completed frame even if `poll` observes a
        // subsequent scene invalidation so the encoder/decoder DPB stays intact.
        let poll_result = configured
            .stream
            .as_mut()
            .expect("stream above")
            .poll(encoder);
        if let Some((revision, frame)) = completed {
            self.output.event(Event::Frame {
                revision,
                frame: Box::new(frame),
            })?;
        }
        poll_result
    }

    fn shutdown(&mut self) -> Result<()> {
        self.configured.take();
        if let Some(mut worker) = self.drag_visual.take() {
            worker.shutdown()?;
        }
        if let Some(mut encoder) = self.encoder.take() {
            encoder.shutdown()?;
        }
        self.device.take();
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<bool> {
        match command {
            Command::Configure { operation, scene } => {
                self.configure(scene)?;
                self.output.event(Event::Applied { operation })?;
            }
            Command::Credit {
                attachment,
                delivered,
            } => {
                if let Some(configured) = &mut self.configured
                    && configured.spec.identity.id == attachment
                    && let Some(stream) = &mut configured.stream
                {
                    stream.sent(delivered);
                }
            }
            Command::Keyframe { attachment } => {
                if let Some(configured) = &mut self.configured
                    && configured.spec.identity.id == attachment
                    && let Some(stream) = &mut configured.stream
                {
                    crate::diagnostic!(
                        "media_worker_keyframe invalidated={} {}",
                        configured.invalidated,
                        stream.diagnostic_summary()
                    );
                    stream.request_keyframe();
                }
            }
            Command::RefreshFrame { attachment } => {
                if let Some(configured) = &mut self.configured
                    && configured.spec.identity.id == attachment
                    && let Some(stream) = &mut configured.stream
                {
                    stream.refresh_frame();
                }
            }
            Command::SetBitrateScale { scale_pct } => {
                self.rate_scale_pct =
                    scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
                if let Some(configured) = &mut self.configured
                    && let Some(stream) = &mut configured.stream
                {
                    stream.set_bitrate_scale(self.rate_scale_pct);
                }
            }
            Command::SetVideoCodec { codec } => {
                self.video_codec = codec;
                if let Some(configured) = &mut self.configured
                    && let Some(stream) = &mut configured.stream
                {
                    stream.set_video_codec(codec);
                }
            }
            Command::Shutdown { operation } => {
                self.shutdown()?;
                self.output.event(Event::Applied { operation })?;
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn scene_invalidated(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<anyremote_windows_control::Error>(),
        Some(
            anyremote_windows_control::Error::StateChanged
                | anyremote_windows_control::Error::Closed
                | anyremote_windows_control::Error::StaleTarget
                | anyremote_windows_control::Error::InvalidTarget(_)
        )
    ) || error
        .downcast_ref::<anyremote_windows_capture::Error>()
        .is_some_and(|error| {
            matches!(
                error.kind(),
                anyremote_windows_capture::ErrorKind::SourceClosed
                    | anyremote_windows_capture::ErrorKind::InvalidArgument
            )
        })
}

pub(crate) fn run(
    software: bool,
    diagnostics: bool,
    heartbeat_handle: Option<usize>,
) -> Result<()> {
    let heartbeat = heartbeat_handle
        .map(MediaHeartbeat::open_inherited)
        .transpose()?
        .map(Arc::new);
    let output = Output::new(heartbeat);
    // The parent can place this process in its job before authorizing native work.
    output.event(Event::Ready)?;
    let result = run_inner(software, diagnostics, &output);
    if let Err(error) = &result {
        let _ = output.event(Event::Failed {
            message: format!("{error:#}"),
        });
    }
    result
}

fn run_inner(software: bool, diagnostics: bool, output: &Output) -> Result<()> {
    // Display lifetime authority stays in the parent. Native observations add
    // no display notice HWND to this WGC thread, avoiding an extra synchronous
    // broadcast recipient if capture close stalls. WGC's OS internals may still
    // create their own helper windows; no blanket windowlessness is assumed.
    let (_apartment, _pixels, tracker, thread) = output.work(|| {
        let apartment = native::Apartment::new()?;
        let pixels = native::PhysicalPixels::new()?;
        // SAFETY: this is the current native worker thread; creating its queue
        // precedes all cross-thread wake notifications.
        let thread = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        Ok((apartment, pixels, WindowTracker::new()?, thread))
    })?;
    let (sender, commands) = mpsc::sync_channel(COMMAND_CAPACITY);
    std::thread::Builder::new()
        .name("media-command-reader".into())
        .spawn(move || {
            let mut input = BufReader::with_capacity(STDIN_PIPE_BUFFER_BYTES, io::stdin().lock());
            loop {
                let command = media_ipc::read_command(&mut input);
                let failed = command.is_err();
                if sender.send(command).is_err() {
                    break;
                }
                native::wake_thread(thread, WAKE);
                if failed {
                    break;
                }
            }
        })?;
    let mut worker = Worker {
        configured: None,
        drag_visual: None,
        encoder: None,
        device: None,
        tracker,
        output: output.clone(),
        software,
        diagnostics,
        video_codec: anyremote_session::media::VideoCodec::H264,
        rate_scale_pct: 100,
        thread,
    };
    // Pre-warm D3D11 and the supervised H.264 encoder while idle so the user's
    // first window mapping does not pay cold GPU/MFT initialization latency.
    let _ = output.work(|| {
        let _ = worker.initialize_media();
        Ok(())
    });
    loop {
        let result = output.work(|| {
            // SAFETY: dispatches this thread's WGC messages only; it owns no input HWND.
            unsafe {
                let mut message = MSG::default();
                for _ in 0..64 {
                    if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    ensure!(message.message != WM_QUIT, "media native loop stopped");
                    DispatchMessageW(&message);
                }
            }
            for _ in 0..COMMAND_CAPACITY {
                match commands.try_recv() {
                    Ok(command) => {
                        if !worker.command(command?)? {
                            return Ok(false);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        anyhow::bail!("media command pipe closed")
                    }
                }
            }
            worker.tick()?;
            Ok(true)
        });
        match result {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => {
                // Report before any fallible native teardown: dropping a closed
                // WGC session itself can hang and is supervised by the parent.
                let _ = output.event(Event::Failed {
                    message: format!("{error:#}"),
                });
                return Err(error);
            }
        }
        // SAFETY: tracker owns this auto-reset handle until after the loop. Static
        // bound windows wait indefinitely; only an unbound DWM transition uses a
        // short bounded retry until its initial surface geometry converges.
        let waited = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[worker.tracker.change_event()]),
                worker.pending_wait_ms(),
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if waited == WAIT_FAILED {
            let error = anyhow::Error::from(windows::core::Error::from_thread());
            let _ = output.event(Event::Failed {
                message: format!("{error:#}"),
            });
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_races_retire_the_scene_instead_of_failing_the_worker() {
        use anyremote_windows_control::Error;
        for error in [
            Error::StateChanged,
            Error::Closed,
            Error::StaleTarget,
            Error::InvalidTarget("window is not a top-level window on this desktop"),
        ] {
            assert!(scene_invalidated(&error.into()));
        }
        let invalid_capture = anyremote_windows_capture::Capture::start(
            anyremote_windows_capture::Target::Window(HWND::default()),
            anyremote_windows_capture::Options::default(),
            || {},
        )
        .err()
        .unwrap();
        assert!(scene_invalidated(&invalid_capture.into()));
        // A broken packet/codec is a terminal worker error, not a request to
        // silently retry a poisoned encoder or retain incomplete credit state.
        assert!(!scene_invalidated(&anyhow::anyhow!("codec failed")));
    }

    #[test]
    fn remapping_revisions_preserves_child_measured_physical_geometry() {
        let mut measured = Geometry {
            position_revision: 1,
            layout_revision: 2,
            input_revision: 3,
            window: [-1400, -40, -700, 500],
            client: [-1392, -10, -708, 492],
            capture_origin: [-1520, -80],
        };
        let mut parent_geometry = measured.clone();
        parent_geometry.position_revision = 101;
        parent_geometry.layout_revision = 102;
        parent_geometry.input_revision = 103;
        // Do not replace real child geometry with parent's assumptions. The
        // parent must be able to detect a native movement while IPC was in flight.
        parent_geometry.window[0] = -1390;
        parent_geometry.capture_origin = [0, 0];
        let spec = SurfaceSpec {
            window_id: 5,
            hwnd: 9,
            pid: 7,
            thread_id: 8,
            geometry: parent_geometry,
            dpi: 192,
            visible: true,
            enabled: true,
            minimized: false,
            foreground: true,
        };
        parent_revisions(&mut measured, &spec);
        assert_eq!(
            (
                measured.position_revision,
                measured.layout_revision,
                measured.input_revision
            ),
            (101, 102, 103)
        );
        assert_eq!(measured.window, [-1400, -40, -700, 500]);
        assert_eq!(measured.client, [-1392, -10, -708, 492]);
        assert_eq!(measured.capture_origin, [-1520, -80]);
    }
}
