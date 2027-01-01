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
    sink: OutputSink,
    heartbeat: Option<Arc<MediaHeartbeat>>,
}

#[derive(Clone)]
enum OutputSink {
    Stdout(Arc<Mutex<BufWriter<Stdout>>>),
    #[cfg(test)]
    Channel(mpsc::Sender<Event>),
}

impl Output {
    fn new(heartbeat: Option<Arc<MediaHeartbeat>>) -> Self {
        Self {
            sink: OutputSink::Stdout(Arc::new(Mutex::new(BufWriter::with_capacity(
                STDOUT_PIPE_BUFFER_BYTES,
                io::stdout(),
            )))),
            heartbeat,
        }
    }

    #[cfg(test)]
    fn test_channel() -> (Self, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                sink: OutputSink::Channel(tx),
                heartbeat: None,
            },
            rx,
        )
    }

    fn event(&self, event: Event) -> Result<()> {
        match &self.sink {
            OutputSink::Stdout(writer) => {
                media_ipc::write_event(&mut *writer.lock().expect("media output poisoned"), &event)
            }
            #[cfg(test)]
            OutputSink::Channel(tx) => {
                let _ = tx.send(event);
                Ok(())
            }
        }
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
    fn is_uncapturable_empty(&self) -> bool {
        match self {
            Self::Window(s) => s.is_uncapturable_empty(),
            Self::Monitor(s) => s.is_paused(),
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
    last_popup_snapshots: HashMap<u64, anyremote_windows_control::WindowSnapshot>,
    stream: Option<WorkerStream>,
    invalidated: bool,
}

fn is_transient_popup_error(error: &anyremote_windows_control::Error) -> bool {
    matches!(
        error,
        anyremote_windows_control::Error::Closed
            | anyremote_windows_control::Error::StaleTarget
            | anyremote_windows_control::Error::InvalidTarget(_)
    )
}

fn snapshot_owned_popup(
    target: &TrackedWindow,
    fallback: Option<&anyremote_windows_control::WindowSnapshot>,
) -> Option<anyremote_windows_control::WindowSnapshot> {
    for _ in 0..3 {
        match target.snapshot() {
            Ok(snapshot) => return Some(snapshot),
            Err(anyremote_windows_control::Error::StateChanged) => std::hint::spin_loop(),
            Err(error) if is_transient_popup_error(&error) => return None,
            Err(_) => return None,
        }
    }
    // Popup moved concurrently across all 3 microsecond probes; retain its last
    // valid snapshot while its window lifetime remains alive so WGC stays intact.
    target.validate().ok()?;
    fallback.cloned()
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
        self.last_popup_snapshots.retain(|id, _| ids.contains(id));
        let mut members = Vec::with_capacity(surfaces.len());
        for (index, spec) in surfaces.iter().enumerate() {
            let is_root = spec.window_id == window_id;
            let target = match self.targets.get(&spec.window_id) {
                Some(target) => target.clone(),
                None => match tracker.track_read_only(HWND(spec.hwnd as usize as *mut _)) {
                    Ok(target) => {
                        self.targets.insert(spec.window_id, target.clone());
                        target
                    }
                    Err(error) if !is_root && is_transient_popup_error(&error) => continue,
                    Err(error) => return Err(error.into()),
                },
            };
            let snapshot = if is_root {
                let snapshot = target.snapshot()?;
                let matched = if allow_translation {
                    spec.matches_native_layout(&snapshot)
                } else {
                    spec.matches_native(&snapshot)
                };
                if !matched {
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
                snapshot
            } else {
                // Non-root owned popups (e.g. Chrome tab hover cards, tooltips,
                // dropdown menus) may slide, resize, hide, or close at 60 FPS.
                // Enforce only the parent-authorized `(hwnd, pid, thread_id)`
                // identity and track live Win32 geometry directly inside the
                // worker without invalidating the root stream or ping-ponging
                // `Command::Configure` across IPC.
                let Some(snapshot) =
                    snapshot_owned_popup(&target, self.last_popup_snapshots.get(&spec.window_id))
                else {
                    self.last_popup_snapshots.remove(&spec.window_id);
                    continue;
                };
                if snapshot.hwnd.0 as u64 != spec.hwnd
                    || snapshot.pid != spec.pid
                    || snapshot.thread_id != spec.thread_id
                {
                    self.last_popup_snapshots.remove(&spec.window_id);
                    continue;
                }
                self.last_popup_snapshots
                    .insert(spec.window_id, snapshot.clone());
                snapshot
            };
            members.push(Member {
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
                popup_anchor_remote: None,
                floating_overlay: false,
                z_order: index as u32,
            });
        }
        Ok(members)
    }

    fn remap(&self, frame: &mut VideoFrame) -> Result<()> {
        let SceneSource::WindowFamily { surfaces, .. } = &self.spec.source else {
            return Ok(());
        };
        let by_child: HashMap<_, _> = surfaces
            .iter()
            .filter_map(|spec| {
                let child = self.targets.get(&spec.window_id)?;
                Some((child.id().value(), spec))
            })
            .collect();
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
/// Verify that a freshly created hardware D3D11 device can run the real
/// host media pipeline (compositor draw, BGRA->NV12 color conversion, and
/// staging Map readback) before committing to it. Virtual/legacy GPUs that
/// succeed `D3D11CreateDevice` yet lack required shader/NV12/readback support
/// fall back to WARP cleanly on the first attempt.
///
/// Verification boundary: the concrete VMware SVGA 3D (4 MB) post-SM4 driver
/// failure could not be reproduced locally (no VMware hypervisor installed);
/// regression tests verify the full real probe on WARP plus injected probe and
/// hardware-creation fallback paths.
fn probe_media_pipeline(device: &Arc<Device>) -> Result<()> {
    let mut compositor = crate::compositor::Compositor::new(device.clone())?;
    let converter = anyremote_windows_graphics::ColorConverter::new(device.clone())?;
    let bgra = vec![128_u8; 16 * 16 * 4];
    let src = device.upload(
        anyremote_windows_graphics::PixelFormat::Bgra8,
        [16, 16],
        &bgra,
        16 * 4,
    )?;
    // Two layers exercise real RT creation, SRV binding, shaders, draw, and copy.
    let (composed, _) = compositor.compose(&[(src.clone(), [0, 0]), (src, [0, 0])])?;
    let nv12 = converter.to_nv12(&composed, [16, 16])?;
    let _ = nv12.readback()?;
    Ok(())
}

fn select_media_device(
    software: bool,
    create_hardware: impl FnOnce() -> Result<Arc<Device>>,
    create_warp: impl FnOnce() -> Result<Arc<Device>>,
    probe: impl FnOnce(&Arc<Device>) -> Result<()>,
) -> Result<(Arc<Device>, bool)> {
    if software {
        return Ok((create_warp()?, true));
    }
    match create_hardware() {
        Ok(device) => match probe(&device) {
            Ok(()) => Ok((device, false)),
            Err(probe_err) => {
                // SAFETY: read-only feature-level query on the live owned D3D11 device.
                let feature_level = unsafe { device.raw().GetFeatureLevel() };
                crate::diagnostic!(
                    "hardware D3D11 media pipeline probe failed (feature_level=0x{:x}, {probe_err:#}); falling back to WARP",
                    feature_level.0
                );
                Ok((create_warp()?, true))
            }
        },
        Err(hw_err) => {
            crate::diagnostic!(
                "hardware D3D11 device unavailable ({hw_err:#}); falling back to WARP"
            );
            Ok((create_warp()?, true))
        }
    }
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
            let (device, software) = select_media_device(
                self.software,
                || Ok(Device::new(DevicePolicy::Hardware)?),
                || Ok(Device::new(DevicePolicy::Warp)?),
                probe_media_pipeline,
            )?;
            self.software = software;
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
                last_popup_snapshots: HashMap::new(),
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
            SceneSource::Monitor { spec, paused } => {
                ensure!(
                    configured.spec.identity.target
                        == (ViewTarget::Desktop {
                            display_id: spec.display_id
                        }),
                    "monitor capture target differs"
                );
                if let Some(WorkerStream::Monitor(stream)) = &mut configured.stream {
                    stream.set_paused(paused)?;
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
                        paused,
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
            SceneSource::Monitor { spec, .. } => {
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
                    && !stream.is_uncapturable_empty()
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
                {
                    if let Ok(members) = configured.members(&self.tracker)
                        && let Some(WorkerStream::Window(stream)) = &mut configured.stream
                    {
                        let _ = stream.observe(configured.spec.revision, &members);
                    }
                    if let Some(stream) = &mut configured.stream {
                        stream.refresh_frame();
                    }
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

    #[test]
    #[ignore = "live interactive desktop WGC+NVENC hover-card benchmark"]
    fn sliding_and_resizing_owned_hover_card_streams_without_invalidation_stalls() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        use windows::Win32::{
            Foundation::{COLORREF, HINSTANCE, LPARAM, LRESULT, WPARAM},
            Graphics::Gdi::*,
        };
        use windows::core::w;

        unsafe extern "system" fn paint_proc(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            if msg == WM_PAINT {
                // SAFETY: hwnd belongs to this test window class; BeginPaint/EndPaint are paired.
                unsafe {
                    let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                    let mut ps = PAINTSTRUCT::default();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let brush = CreateSolidBrush(COLORREF(color));
                    FillRect(dc, &ps.rcPaint, brush);
                    let _ = DeleteObject(brush.into());
                    let _ = EndPaint(hwnd, &ps);
                }
                return LRESULT(0);
            }
            // SAFETY: default Win32 handling for unhandled messages.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_ui = Arc::clone(&stop);
        let (hwnds_tx, hwnds_rx) = mpsc::sync_channel::<(usize, usize, u32)>(1);
        let ui_thread = std::thread::spawn(move || {
            let class = WNDCLASSW {
                lpfnWndProc: Some(paint_proc),
                lpszClassName: w!("AnyRemoteHoverCardBenchClass"),
                ..Default::default()
            };
            // SAFETY: private test windows created and destroyed on this UI thread.
            unsafe {
                let _ = RegisterClassW(&class);
                let root = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    class.lpszClassName,
                    w!("HoverBenchRoot"),
                    WS_POPUP | WS_VISIBLE,
                    80,
                    80,
                    960,
                    600,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
                .unwrap();
                SetWindowLongPtrW(root, GWLP_USERDATA, 0x0024_2424);
                let card = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    class.lpszClassName,
                    w!("HoverBenchCard"),
                    WS_POPUP | WS_VISIBLE,
                    110,
                    140,
                    280,
                    180,
                    Some(root),
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
                .unwrap();
                SetWindowLongPtrW(card, GWLP_USERDATA, 0x00cc_6622);
                let _ = SetWindowPos(
                    root,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = SetWindowPos(
                    card,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = UpdateWindow(root);
                let _ = UpdateWindow(card);
                hwnds_tx
                    .send((root.0 as usize, card.0 as usize, GetCurrentThreadId()))
                    .unwrap();

                let mut step: i32 = 0;
                let mut next_tick = Instant::now();
                let mut msg = MSG::default();
                while !stop_ui.load(Ordering::Relaxed) {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    let now = Instant::now();
                    if now >= next_tick {
                        step += 1;
                        let dx = (step * 10) % 520;
                        let card_h = if (step / 15) % 2 == 0 { 180 } else { 236 };
                        let card_w = if (step / 20) % 2 == 0 { 280 } else { 316 };
                        SetWindowLongPtrW(
                            root,
                            GWLP_USERDATA,
                            (0x0020_2020 + ((step as u32 * 5) & 0x3f)) as isize,
                        );
                        SetWindowLongPtrW(
                            card,
                            GWLP_USERDATA,
                            (0x0022_66aa ^ ((step as u32 * 13) & 0xff)) as isize,
                        );
                        let _ = SetWindowPos(
                            card,
                            None,
                            110 + dx,
                            140,
                            card_w,
                            card_h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                        // Repaint only when crossing into a new tab (every 6
                        // steps), leaving intermediate slide steps pure
                        // SetWindowPos translation just like real Chrome's
                        // hover-card animation.
                        if step % 6 == 0 {
                            let _ = InvalidateRect(Some(root), None, true);
                            let _ = InvalidateRect(Some(card), None, true);
                        }
                        next_tick = now + Duration::from_millis(16);
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                let _ = DestroyWindow(card);
                let _ = DestroyWindow(root);
                let _ = UnregisterClassW(class.lpszClassName, Some(HINSTANCE::default()));
            }
        });

        let (root_raw, card_raw, _ui_tid) = hwnds_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let root_hwnd = HWND(root_raw as *mut _);
        let card_hwnd = HWND(card_raw as *mut _);

        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        // SAFETY: initialize message queue for this test thread.
        let thread = unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        let parent_tracker = WindowTracker::new().unwrap();
        let parent_root = parent_tracker.track(root_hwnd).unwrap();
        let parent_card = parent_tracker.track(card_hwnd).unwrap();

        let (output, events_rx) = Output::test_channel();
        let mut worker = Worker {
            configured: None,
            drag_visual: None,
            encoder: None,
            device: None,
            tracker: WindowTracker::new().unwrap(),
            output,
            software: false,
            diagnostics: false,
            video_codec: anyremote_session::media::VideoCodec::H264,
            rate_scale_pct: 100,
            thread,
        };
        worker.initialize_media().unwrap();

        let stable_snap = |target: &TrackedWindow| {
            for _ in 0..64 {
                match target.snapshot() {
                    Ok(snap) => return snap,
                    Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
                    Err(err) => panic!("unexpected snapshot error: {err:?}"),
                }
            }
            panic!("snapshot did not stabilize")
        };
        let build_members = || -> Vec<Member> {
            let root_snap = stable_snap(&parent_root);
            let card_snap = stable_snap(&parent_card);
            vec![
                Member {
                    target: parent_card.clone(),
                    snapshot: card_snap,
                    app_id: 1,
                    app_name: None,
                    app_group_id: None,
                    parent: Some(parent_root.id().value()),
                    role: WindowRole::Owned,
                    no_activate: true,
                    click_through: false,
                    transient_popup: false,
                    popup_anchor_remote: None,
                    floating_overlay: false,
                    z_order: 0,
                },
                Member {
                    target: parent_root.clone(),
                    snapshot: root_snap,
                    app_id: 1,
                    app_name: None,
                    app_group_id: None,
                    parent: None,
                    role: WindowRole::Independent,
                    no_activate: false,
                    click_through: false,
                    transient_popup: false,
                    popup_anchor_remote: None,
                    floating_overlay: false,
                    z_order: 1,
                },
            ]
        };
        let initial_members = build_members();
        let identity = anyremote_session::Attachment {
            id: 1,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 1,
                window_id: parent_root.id().value(),
            },
        };
        let mut window_stream = crate::window_stream::WindowStream::new(
            identity.clone(),
            &parent_root,
            &initial_members,
            std::rc::Rc::new(std::cell::RefCell::new(
                crate::media_process::MediaProcess::idle_test_worker(),
            )),
            false,
        )
        .unwrap();

        let build_scene = |rev: u64| -> SceneSpec {
            let root_snap = stable_snap(&parent_root);
            let card_snap = stable_snap(&parent_card);
            SceneSpec {
                identity: identity.clone(),
                revision: rev,
                capture_epoch: 0,
                source: SceneSource::WindowFamily {
                    surfaces: vec![
                        SurfaceSpec::from_snapshot(&card_snap),
                        SurfaceSpec::from_snapshot(&root_snap),
                    ],
                    drag_visual: None,
                    allow_translation: false,
                    preserve_alpha: false,
                    video_tier: crate::media_ipc::VideoTier::Active,
                },
            }
        };

        let mut rev = 1u64;
        worker.configure(Some(build_scene(rev))).unwrap();

        // Warmup until first frame binds cleanly through WindowStream (up to 1s).
        let warmup_deadline = Instant::now() + Duration::from_secs(1);
        let mut warmed = false;
        let mut latest_mapping_id = 0u64;
        while Instant::now() < warmup_deadline && !warmed {
            // SAFETY: pump WGC thread messages.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            worker.tick().unwrap();
            while let Ok(ev) = events_rx.try_recv() {
                match ev {
                    Event::Frame { revision, frame } => {
                        if let Some((_, bound)) = window_stream.complete(revision, *frame).unwrap()
                        {
                            latest_mapping_id = bound.header.mapping_id;
                            warmed = true;
                        }
                        worker
                            .command(Command::Credit {
                                attachment: 1,
                                delivered: true,
                            })
                            .unwrap();
                    }
                    Event::Invalidated { .. } => {
                        rev += 1;
                        std::thread::sleep(Duration::from_millis(12));
                        worker.configure(Some(build_scene(rev))).unwrap();
                    }
                    _ => {}
                }
            }
            if !warmed {
                std::thread::sleep(Duration::from_millis(4));
            }
        }

        // Measure 2.0 seconds of continuous 60 FPS hover-card sliding & resizing
        // through BOTH `media_worker` AND `WindowStream::complete()` + 120 Hz
        // `WindowStream::wheel_pointer()` over the root tab bar!
        let measure_start = Instant::now();
        let measure_end = measure_start + Duration::from_secs(2);
        let mut frame_times: Vec<Instant> = Vec::new();
        let mut rejected_binds = 0usize;
        let mut keyframes = 0usize;
        let mut invalidations = 0usize;
        let mut pointer_attempts = 0usize;
        let mut pointer_accepted = 0usize;
        let mut next_pointer_at = measure_start;
        let mut next_parent_observe_at = measure_start + Duration::from_millis(40);
        let mut pending_reconfig_at: Option<Instant> = None;

        while Instant::now() < measure_end {
            // SAFETY: pump WGC thread messages.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            let now = Instant::now();
            if now >= next_parent_observe_at {
                next_parent_observe_at = now + Duration::from_millis(40);
                let _ = window_stream.observe(&build_members());
            }
            if latest_mapping_id != 0 && now >= next_pointer_at {
                next_pointer_at = now + Duration::from_millis(8);
                pointer_attempts += 1;
                let px = 40 + ((pointer_attempts as i32 * 9) % 860);
                // Tab-bar row inside root client (y=20, above hover card at y=60..296).
                if window_stream
                    .wheel_pointer(latest_mapping_id, [px, 20])
                    .is_ok()
                {
                    pointer_accepted += 1;
                }
            }
            if pending_reconfig_at.is_some_and(|at| now >= at) {
                pending_reconfig_at = None;
                rev += 1;
                worker.configure(Some(build_scene(rev))).unwrap();
            }
            worker.tick().unwrap();
            while let Ok(ev) = events_rx.try_recv() {
                match ev {
                    Event::Frame { revision, frame } => {
                        match window_stream.complete(revision, *frame).unwrap() {
                            Some((_, bound)) => {
                                latest_mapping_id = bound.header.mapping_id;
                                if bound.header.keyframe {
                                    keyframes += 1;
                                }
                                frame_times.push(Instant::now());
                                worker
                                    .command(Command::Credit {
                                        attachment: 1,
                                        delivered: true,
                                    })
                                    .unwrap();
                            }
                            None => {
                                rejected_binds += 1;
                                worker
                                    .command(Command::Credit {
                                        attachment: 1,
                                        delivered: false,
                                    })
                                    .unwrap();
                            }
                        }
                    }
                    Event::Invalidated { .. } => {
                        invalidations += 1;
                        // Realistic parent discover() + IPC configure delay (12 ms).
                        pending_reconfig_at
                            .get_or_insert(Instant::now() + Duration::from_millis(12));
                    }
                    _ => {}
                }
            }
            // Wait using the real production MsgWaitForMultipleObjectsEx path
            // (capped to 8 ms only so the test's 120 Hz pointer probe keeps firing).
            let wait_ms = worker.pending_wait_ms().min(8);
            // SAFETY: tracker owns its auto-reset change event for this scope.
            unsafe {
                let _ = MsgWaitForMultipleObjectsEx(
                    Some(&[worker.tracker.change_event()]),
                    wait_ms,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
            }
        }

        stop.store(true, Ordering::Relaxed);
        let _ = worker.shutdown();
        let _ = ui_thread.join();

        let elapsed = measure_start.elapsed().as_secs_f64();
        let fps = frame_times.len() as f64 / elapsed;
        let mut gaps_ms: Vec<u128> = frame_times
            .windows(2)
            .map(|w| w[1].saturating_duration_since(w[0]).as_millis())
            .collect();
        gaps_ms.sort_unstable();
        let p50 = gaps_ms.get(gaps_ms.len() / 2).copied().unwrap_or(0);
        let p95 = gaps_ms
            .get(gaps_ms.len().saturating_mul(95) / 100)
            .copied()
            .unwrap_or(0);
        let max_gap = gaps_ms.last().copied().unwrap_or(0);
        eprintln!(
            "HOVER_BENCH frames={} rejected_binds={} fps={:.1} keyframes={} invalidations={} pointer={}/{} gap_ms(p50={} p95={} max={})",
            frame_times.len(),
            rejected_binds,
            fps,
            keyframes,
            invalidations,
            pointer_accepted,
            pointer_attempts,
            p50,
            p95,
            max_gap,
        );
        assert_eq!(
            invalidations, 0,
            "sliding/resizing owned hover card must cause 0 invalidations"
        );
        assert_eq!(
            rejected_binds, 0,
            "WindowStream::bind_frame must accept 100% of frames"
        );
        assert_eq!(
            pointer_accepted, pointer_attempts,
            "120 Hz PointerMove over root tab bar must succeed 100% during hover-card animation"
        );
        assert!(
            fps >= 45.0,
            "expected >= 45 FPS during 60 FPS hover-card animation, got {fps:.1}"
        );
        assert!(
            max_gap <= 80,
            "expected max inter-frame gap <= 80 ms, got {max_gap} ms"
        );
    }

    #[test]
    fn media_pipeline_probe_passes_on_warp_and_falls_back_on_hardware_or_probe_failure() {
        let warp = Device::new(DevicePolicy::Warp).unwrap();
        probe_media_pipeline(&warp).expect("real compositor + NV12 + readback probe must pass");

        // Probe failure on an accepted hardware device falls back to WARP and flips software=true.
        let (dev, sw) = select_media_device(
            false,
            || Ok(warp.clone()),
            || Ok(Device::new(DevicePolicy::Warp)?),
            |_| anyhow::bail!("simulated NV12/shader failure"),
        )
        .unwrap();
        assert!(sw, "WARP fallback must switch worker into software mode");
        assert_eq!(dev.kind(), anyremote_windows_graphics::DeviceKind::Warp);

        // Hardware device creation failure also flips software=true.
        let (dev, sw) = select_media_device(
            false,
            || anyhow::bail!("no hardware adapter"),
            || Ok(Device::new(DevicePolicy::Warp)?),
            |_| panic!("probe must not run when hardware creation fails"),
        )
        .unwrap();
        assert!(sw);
        assert_eq!(dev.kind(), anyremote_windows_graphics::DeviceKind::Warp);

        // Explicit software mode skips hardware creation and probing altogether.
        let (_, sw) = select_media_device(
            true,
            || panic!("hardware must not be created in software mode"),
            || Ok(warp.clone()),
            |_| panic!("probe must not run in software mode"),
        )
        .unwrap();
        assert!(sw);

        // Passing probe preserves hardware mode (software=false).
        let (_, sw) = select_media_device(
            false,
            || Ok(warp.clone()),
            || panic!("WARP must not be created when hardware probe passes"),
            probe_media_pipeline,
        )
        .unwrap();
        assert!(!sw);
    }
}
