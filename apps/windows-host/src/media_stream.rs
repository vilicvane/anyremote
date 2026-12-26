//! Child-owned capture binding, composition and encoding delivery.
mod drag_visual;
pub(crate) use drag_visual::{VisualWorker, feedback_worker};

use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker},
    family::Member,
    media_delivery::{EncodeParams, MediaDelivery, Picture, in_flight_limit},
    media_ipc::{DragVisualSpec, VideoTier},
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{
    Attachment, Geometry,
    media::{SurfaceMapping, VideoFrame, ViewMapping},
};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use anyremote_windows_graphics::{Device, Image};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

/// Bounded wait before reopening WGC when no initial frame has arrived yet.
/// Avoids tearing down a slow-starting WGC session every 160 ms before DWM
/// delivers its first frame.
const INITIAL_NO_FRAME_RETRY_AFTER: Duration = Duration::from_millis(1_000);
const MAX_NO_FRAME_RESTARTS: u8 = 3;
/// Bounded wait before reopening WGC on a static surface whose initial snapshot
/// arrived before DWM's extended-frame geometry settled.
const INITIAL_BIND_RETRY_AFTER: Duration = Duration::from_millis(250);
const MAX_INITIAL_BIND_RESTARTS: u8 = 8;
/// Capture producer limit for the focused/active window. WGC's
/// `MinUpdateInterval` is a strict lower bound (`10_000_000 / max_fps` 100ns);
/// setting `60` yields `166,667` (`16.6667 ms`), which is strictly greater than
/// 2 VBlanks at 120 Hz (`166,666.67`) and 1 VBlank at 60 Hz and quantizes live
/// capture down to 30-40 FPS under normal DWM jitter. `74` (`13.51 ms`) locks
/// 60 Hz, 120 Hz (2 VBlanks), and 240 Hz (4 VBlanks) cleanly to 60.0 FPS with
/// over 3 ms of DWM phase headroom. Parked visible windows step down to 12 FPS,
/// and completely occluded client windows stay at 2 FPS so taskbar / Alt+Tab
/// live thumbnails remain fresh at minimal cost.
const ACTIVE_MAX_FPS: u16 = 74;
const BACKGROUND_MAX_FPS: u16 = 12;
const OCCLUDED_MAX_FPS: u16 = 2;
/// Wait after the last active motion frame before emitting one low-QP static
/// settle refinement pass (zero standing timer once settled).
const IDLE_SETTLE_DELAY: Duration = Duration::from_millis(180);

fn target_fps(tier: VideoTier) -> u16 {
    match tier {
        VideoTier::Active => ACTIVE_MAX_FPS,
        VideoTier::Background => BACKGROUND_MAX_FPS,
        VideoTier::Occluded => OCCLUDED_MAX_FPS,
    }
}

fn start_surface_capture(
    device: Arc<Device>,
    hwnd: HWND,
    max_fps: u16,
    (thread, wake): (u32, u32),
) -> Result<Capture> {
    Ok(Capture::start_with_device(
        device,
        Target::Window(hwnd),
        Options {
            max_fps,
            ..Default::default()
        },
        move || native::wake_thread(thread, wake),
    )?)
}

#[derive(Clone)]
struct BoundSurface {
    image: Image,
    captured: i64,
    snapshot: WindowSnapshot,
    origin: [i32; 2],
}
struct Candidate {
    frame: Frame,
    before: WindowSnapshot,
}
enum Bind<T> {
    Wait,
    Discard,
    Ready(T),
}
#[derive(Default)]
struct Binding<C, B> {
    candidate: Option<C>,
    bound: Option<B>,
}
impl<C, B> Binding<C, B> {
    fn resolve(&mut self, bind: impl FnOnce(&C) -> Result<Bind<B>>) -> Result<bool> {
        let Some(candidate) = &self.candidate else {
            return Ok(false);
        };
        match bind(candidate)? {
            Bind::Wait => Ok(false),
            Bind::Discard => {
                self.candidate = None;
                Ok(false)
            }
            Bind::Ready(bound) => {
                self.candidate = None;
                self.bound = Some(bound);
                Ok(true)
            }
        }
    }
}
struct Surface {
    target: TrackedWindow,
    capture: Capture,
    max_fps: u16,
    device: Arc<Device>,
    wake: (u32, u32),
    capture_started_at: Instant,
    last_observed: WindowSnapshot,
    last_layout_revision: u64,
    restarts: u8,
    wgc_frames: u64,
    binding: Binding<Candidate, BoundSurface>,
}
impl Surface {
    fn set_max_fps(&mut self, max_fps: u16) {
        if self.max_fps == max_fps {
            return;
        }
        self.max_fps = max_fps;
        let _ = self.capture.set_max_fps(max_fps);
    }

    fn poll(&mut self) -> Result<bool> {
        // Reuse the snapshot freshly captured by `media_worker::Configured::members`
        // on this tick as the pre-WGC bracket; only re-query Win32 after `try_frame`
        // when a candidate frame needs post-capture layout verification.
        let before = self.last_observed.clone();
        if before.layout_revision != self.last_layout_revision {
            self.last_layout_revision = before.layout_revision;
            self.restarts = 0;
        }
        let frame = self.capture.try_frame().map_err(|error| {
            if error.kind() == anyremote_windows_capture::ErrorKind::SourceClosed
                && let Err(closed) = self.target.validate()
            {
                // Closure can happen after the snapshot above. Preserve the
                // window lifetime error so popup retirement reconciles the
                // family instead of reporting a codec failure for its root.
                anyhow::Error::from(closed)
            } else {
                anyhow::Error::from(error)
            }
        })?;
        if let Some(frame) = frame {
            self.wgc_frames = self.wgc_frames.saturating_add(1);
            self.binding.candidate = Some(Candidate {
                frame,
                before: before.clone(),
            });
        }
        let mut refreshed_snapshot = None;
        let resolved = self.binding.resolve(|candidate| {
            let after = self.target.snapshot()?;
            refreshed_snapshot = Some(after.clone());
            if !candidate.before.layout_matches(&after) {
                return Ok(Bind::Discard);
            }
            let Ok(origin) = native::capture_origin(&after, candidate.frame.size()) else {
                return Ok(Bind::Wait);
            };
            Ok(Bind::Ready(BoundSurface {
                image: candidate.frame.image().clone(),
                captured: candidate.frame.timestamp_100ns(),
                snapshot: after,
                origin,
            }))
        })?;
        if let Some(after) = refreshed_snapshot {
            self.last_observed = after;
        }
        let (retry_after, max_restarts) = if self.wgc_frames == 0 {
            (INITIAL_NO_FRAME_RETRY_AFTER, MAX_NO_FRAME_RESTARTS)
        } else {
            (INITIAL_BIND_RETRY_AFTER, MAX_INITIAL_BIND_RESTARTS)
        };
        if !resolved
            && self.needs_fresh_bind(&self.last_observed)
            && self.restarts < max_restarts
            && self.capture_started_at.elapsed() >= retry_after
        {
            self.binding.candidate = None;
            self.capture = start_surface_capture(
                self.device.clone(),
                self.target.hwnd(),
                self.max_fps,
                self.wake,
            )?;
            self.capture_started_at = Instant::now();
            self.restarts += 1;
        }
        Ok(resolved)
    }

    fn needs_fresh_bind(&self, current: &WindowSnapshot) -> bool {
        self.binding
            .bound
            .as_ref()
            .is_none_or(|bound| !bound.snapshot.layout_matches(current))
    }

    fn pending_wait_ms(&self) -> Option<u32> {
        if self.binding.candidate.is_some() {
            return Some(16);
        }
        let max_restarts = if self.wgc_frames == 0 {
            MAX_NO_FRAME_RESTARTS
        } else {
            MAX_INITIAL_BIND_RESTARTS
        };
        let missing_current_layout = self
            .binding
            .bound
            .as_ref()
            .is_none_or(|bound| bound.snapshot.layout_revision != self.last_layout_revision);
        (missing_current_layout && self.restarts < max_restarts)
            .then_some(if self.wgc_frames == 0 { 100 } else { 32 })
    }
    fn observe(&mut self, snapshot: &WindowSnapshot, allow_translation: bool) -> bool {
        let Some(raw) = &mut self.binding.bound else {
            return false;
        };
        if !raw.snapshot.layout_matches(snapshot) {
            return false;
        }
        let Ok(origin) = native::capture_origin(snapshot, raw.image.size()) else {
            return false;
        };
        let same = if allow_translation {
            same_layout_state(&raw.snapshot, snapshot)
        } else {
            same_visual_state(&raw.snapshot, snapshot)
        };
        let changed = !same || raw.origin != origin;
        raw.snapshot = snapshot.clone();
        raw.origin = origin;
        changed
    }
}
#[derive(Clone)]
struct Scene {
    revision: u64,
    surfaces: Vec<BoundSurface>,
    origin: [i32; 2],
    root: WindowSnapshot,
    feedback: Option<(DragVisualSpec, [i32; 2], [u32; 2])>,
}
impl Scene {
    fn wire(&self) -> Vec<SurfaceMapping> {
        self.surfaces
            .iter()
            .map(|surface| SurfaceMapping {
                window_id: surface.snapshot.id.value(),
                geometry: geometry(&surface.snapshot, self.origin),
                enabled: surface.snapshot.enabled,
                foreground: surface.snapshot.foreground,
                capture_timestamp_100ns: surface.captured,
            })
            .collect()
    }
}
pub(crate) struct MediaStream {
    identity: Attachment,
    revision: u64,
    root: TrackedWindow,
    surfaces: HashMap<u64, Surface>,
    order: Vec<u64>,
    delivery: MediaDelivery<Scene>,
    diagnostics: bool,
    allow_translation: bool,
    preserve_alpha: bool,
    video_tier: VideoTier,
    /// True once any picture has been encoded while in a reduced-bitrate tier
    /// (`Background` or `Occluded`) so promoting back to `Active` emits one
    /// crisp Active-bitrate IDR instead of retaining low-bitrate static text.
    degraded_reference: bool,
    /// Actual tier & settle flag of the currently in-flight `EncoderWorker` job
    /// so tier promotions arriving mid-encode never miss requesting a crisp IDR.
    in_flight_job: Option<(VideoTier, bool)>,
    /// Wall-clock time when the last non-settle active frame finished encoding,
    /// paired with the one-shot deadline for emitting a crisp low-QP settle
    /// refinement pass after motion stops (cleared immediately once settled).
    last_motion_at: Option<Instant>,
    idle_settle_at: Option<Instant>,
    video_codec: anyremote_session::media::VideoCodec,
    rate_scale_pct: u8,
    device: Arc<Device>,
    compositor: Compositor,
    drag_visual: Option<drag_visual::DragVisual>,
    encoded_frames: u64,
    thread: u32,
    wake: u32,
}
impl Drop for MediaStream {
    fn drop(&mut self) {
        self.trace("stream_drop_begin");
        self.delivery.cancel();
        self.trace("capture_drop_begin");
        self.surfaces.clear();
        self.trace("capture_drop_end");
    }
}
#[derive(Clone, Copy)]
pub(crate) struct MediaStreamOptions {
    pub diagnostics: bool,
    pub allow_translation: bool,
    pub preserve_alpha: bool,
    pub video_tier: VideoTier,
}

impl MediaStream {
    pub fn new(
        identity: Attachment,
        revision: u64,
        target: &TrackedWindow,
        members: &[Member],
        device: Arc<Device>,
        wake: (u32, u32),
        options: MediaStreamOptions,
    ) -> Result<Self> {
        let mut delivery = MediaDelivery::new(identity.id)?;
        delivery.set_max_in_flight(in_flight_limit(options.video_tier, 100));
        let mut stream = Self {
            identity: identity.clone(),
            revision,
            root: target.clone(),
            surfaces: HashMap::new(),
            order: Vec::new(),
            delivery,
            diagnostics: options.diagnostics,
            allow_translation: options.allow_translation,
            preserve_alpha: options.preserve_alpha,
            video_tier: options.video_tier,
            degraded_reference: false,
            in_flight_job: None,
            last_motion_at: None,
            idle_settle_at: None,
            video_codec: anyremote_session::media::VideoCodec::H264,
            rate_scale_pct: 100,
            compositor: Compositor::new(device.clone())?,
            drag_visual: None,
            encoded_frames: 0,
            device,
            thread: wake.0,
            wake: wake.1,
        };
        stream.observe(revision, members)?;
        Ok(stream)
    }

    pub fn set_allow_translation(&mut self, allow: bool) {
        if self.allow_translation != allow {
            self.allow_translation = allow;
            self.delivery.dirty(true);
        }
    }

    pub fn set_video_tier(&mut self, tier: VideoTier) {
        if self.video_tier == tier {
            return;
        }
        let was_occluded = self.video_tier == VideoTier::Occluded;
        self.video_tier = tier;
        self.delivery
            .set_max_in_flight(in_flight_limit(tier, self.rate_scale_pct));
        let max_fps = target_fps(tier);
        for surface in self.surfaces.values_mut() {
            surface.set_max_fps(max_fps);
        }
        if tier == VideoTier::Active && self.degraded_reference {
            // Wipe out any blurred Background/Occluded reference picture (for
            // example a newly attached window whose initial IDR encoded while
            // Background) with a single crisp Active-tier IDR.
            self.degraded_reference = false;
            self.idle_settle_at = None;
            self.delivery.request_keyframe();
        } else if tier != VideoTier::Active {
            self.idle_settle_at = None;
        } else if was_occluded {
            self.delivery.dirty(true);
        }
    }
    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }
    pub fn observe(&mut self, revision: u64, members: &[Member]) -> Result<()> {
        if self.revision != revision {
            self.revision = revision;
            // Any frame discarded due to stale revision already triggers an IDR
            // via complete_revision / sent(false); an uninterrupted reference
            // chain only needs a fresh delta frame for the updated scene.
            self.delivery.dirty(true);
        }
        let root_visible = members.iter().any(|m| {
            m.target.id().value() == self.root.id().value()
                && m.snapshot.visible
                && !m.snapshot.minimized
        });
        let members: Vec<_> = members
            .iter()
            .filter(|m| root_visible && m.snapshot.visible && !m.snapshot.minimized)
            .collect();
        let order: Vec<_> = members.iter().map(|m| m.target.id().value()).collect();
        if order != self.order {
            self.delivery.dirty(true);
            self.order = order;
        }
        // The parent capture persists when a popup appears or disappears.
        self.surfaces.retain(|id, _| self.order.contains(id));
        for member in members {
            let id = member.target.id().value();
            if let Some(surface) = self.surfaces.get_mut(&id) {
                if surface.last_layout_revision != member.snapshot.layout_revision {
                    surface.last_layout_revision = member.snapshot.layout_revision;
                    surface.restarts = 0;
                }
                surface.last_observed = member.snapshot.clone();
                self.delivery
                    .dirty(surface.observe(&member.snapshot, self.allow_translation));
            } else {
                let wake = (self.thread, self.wake);
                let max_fps = target_fps(self.video_tier);
                let capture = start_surface_capture(
                    self.device.clone(),
                    member.target.hwnd(),
                    max_fps,
                    wake,
                )?;
                self.surfaces.insert(
                    id,
                    Surface {
                        target: member.target.clone(),
                        capture,
                        max_fps,
                        device: self.device.clone(),
                        wake,
                        capture_started_at: Instant::now(),
                        last_observed: member.snapshot.clone(),
                        last_layout_revision: member.snapshot.layout_revision,
                        restarts: 0,
                        wgc_frames: 0,
                        binding: Binding {
                            candidate: None,
                            bound: None,
                        },
                    },
                );
                self.delivery.dirty(true);
            }
        }
        Ok(())
    }
    pub fn invalidate_pixels(&mut self) {
        // Reopen WGC after a viewport transition. A new encoder keyframe alone
        // can contain the old, cached root or popup at exactly the same size.
        // Keep the encoder and its outstanding credit/sequence progression.
        self.surfaces.clear();
        self.drag_visual = None;
        self.delivery.request_keyframe();
    }

    pub fn set_drag_visual(&mut self, spec: Option<DragVisualSpec>, worker: Option<&VisualWorker>) {
        if self.drag_visual.as_ref().map(|visual| visual.spec()) == spec {
            return;
        }
        self.drag_visual = spec
            .zip(worker)
            .map(|(spec, worker)| drag_visual::DragVisual::open(spec, worker));
        self.delivery.dirty(true);
    }

    pub fn take_feedback(&self) -> Option<anyremote_session::drag_feedback::Packet> {
        self.drag_visual.as_ref()?.take_feedback()
    }

    pub fn request_keyframe(&mut self) {
        self.delivery.request_keyframe();
    }

    pub fn refresh_frame(&mut self) {
        self.delivery.dirty(true);
    }

    pub fn set_bitrate_scale(&mut self, scale_pct: u8) {
        self.rate_scale_pct = scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
        self.delivery
            .set_max_in_flight(in_flight_limit(self.video_tier, self.rate_scale_pct));
    }

    pub fn set_video_codec(&mut self, codec: anyremote_session::media::VideoCodec) {
        if self.video_codec != codec {
            self.video_codec = codec;
            self.delivery.request_keyframe();
        }
    }
    pub fn diagnostic_summary(&self) -> String {
        let bound = self
            .order
            .iter()
            .filter(|id| {
                self.surfaces
                    .get(id)
                    .is_some_and(|surface| surface.binding.bound.is_some())
            })
            .count();
        let wgc: u64 = self
            .surfaces
            .values()
            .map(|surface| surface.wgc_frames)
            .sum();
        format!(
            "kind=window att={} rev={} tier={:?} bound={}/{} wgc={} enc_ok={} {}",
            self.identity.id,
            self.revision,
            self.video_tier,
            bound,
            self.order.len(),
            wgc,
            self.encoded_frames,
            self.delivery.summary(),
        )
    }
    pub fn sent(&mut self, delivered: bool) {
        self.delivery.sent(delivered);
    }
    pub fn discard_completion(&mut self, completion: Completion) {
        self.in_flight_job = None;
        self.delivery.discard_completion(completion);
    }
    pub fn pending_wait_ms(&self) -> Option<u32> {
        let surface_wait = self
            .order
            .iter()
            .filter_map(|id| self.surfaces.get(id)?.pending_wait_ms())
            .min();
        let settle_wait = self.idle_settle_at.and_then(|at| {
            (self.video_tier == VideoTier::Active
                && self.rate_scale_pct >= 75
                && self.delivery.idle())
            .then(|| {
                at.saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(u128::from(u32::MAX - 1)) as u32
            })
        });
        match (surface_wait, settle_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn current<'a>(&self, snapshots: impl Iterator<Item = &'a WindowSnapshot>) -> bool {
        current(
            &self.surfaces,
            &self.order,
            snapshots,
            self.allow_translation,
        )
    }
    pub fn poll(&mut self, worker: &EncoderWorker) -> Result<()> {
        let mut motion_dirty = false;
        if let Some(visual) = &mut self.drag_visual {
            let changed = visual.poll();
            motion_dirty |= changed;
            self.delivery.dirty(changed);
        }
        for surface in self.surfaces.values_mut() {
            let changed = surface.poll()?;
            motion_dirty |= changed;
            self.delivery.dirty(changed);
        }
        if motion_dirty {
            self.idle_settle_at = None;
        }
        let mut idle_settle = false;
        if !self.delivery.ready()
            && self.video_tier == VideoTier::Active
            && self.rate_scale_pct >= 75
            && self.delivery.idle()
            && self
                .idle_settle_at
                .is_some_and(|at| Instant::now() >= at)
        {
            self.idle_settle_at = None;
            self.delivery.dirty(true);
            idle_settle = true;
        }
        if !self.delivery.ready() || self.order.is_empty() {
            return Ok(());
        }
        let Some(mut surfaces) = self
            .order
            .iter()
            .map(|id| self.surfaces[id].binding.bound.clone())
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        if self.allow_translation {
            for bound in &mut surfaces {
                if let Some(surface) = self.surfaces.get(&bound.snapshot.id.value())
                    && same_layout_state(&bound.snapshot, &surface.last_observed)
                    && let Ok(origin) =
                        native::capture_origin(&surface.last_observed, bound.image.size())
                {
                    bound.snapshot = surface.last_observed.clone();
                    bound.origin = origin;
                }
            }
        }
        let root = self
            .surfaces
            .get(&self.root.id().value())
            .map(|surface| surface.last_observed.clone())
            .context("missing root capture surface")?;
        let mut scene = Scene {
            revision: self.revision,
            surfaces,
            origin: [0, 0],
            root,
            feedback: None,
        };
        if !self.current(scene.surfaces.iter().map(|s| &s.snapshot)) {
            return Ok(());
        }
        let layers: Vec<_> = scene
            .surfaces
            .iter()
            .map(|s| (s.image.clone(), s.origin))
            .collect();
        let feedback = self.drag_visual.as_ref().and_then(|visual| visual.pixels());
        let (image, origin) = self.compositor.compose_with_feedback(
            &layers,
            feedback.map(|(frame, origin, _)| (frame.image(), origin)),
        )?;
        scene.feedback = feedback.map(|(frame, origin, spec)| (spec, origin, frame.size()));
        scene.origin = origin;
        let base_captured = scene
            .surfaces
            .iter()
            .map(|s| s.captured)
            .chain(feedback.map(|(frame, _, _)| frame.timestamp_100ns()))
            .max()
            .context("empty capture scene")?;
        // Advance NVENC timestamp only by the actual wall-clock pause elapsed
        // since the last active motion frame (never ahead of real WGC QPC time)
        // so resuming scrolling immediately after settle never compresses frame
        // deltas to 100 ns ticks while still letting NVENC's VBV drain cleanly.
        let captured = if idle_settle {
            let elapsed_100ns = self
                .last_motion_at
                .map_or(0i64, |at| {
                    (at.elapsed().as_nanos() / 100).min(2_500_000) as i64
                });
            base_captured.saturating_add(elapsed_100ns)
        } else {
            base_captured
        };
        let mapping = ViewMapping::Window {
            window_id: self.root.id().value(),
            geometry: geometry(&scene.root, scene.origin),
            surfaces: scene.wire(),
        };
        self.in_flight_job = Some((self.video_tier, idle_settle));
        let submit = self.delivery.submit(
            worker,
            image,
            Picture {
                revision: scene.revision,
                snapshot: scene,
                mapping,
                captured,
            },
            EncodeParams {
                preserve_alpha: self.preserve_alpha,
                idle_settle,
                video_tier: self.video_tier,
                video_codec: self.video_codec,
                rate_scale_pct: self.rate_scale_pct,
            },
        );
        if submit.is_err() {
            self.in_flight_job = None;
        }
        submit
    }
    pub fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        let (encoded_tier, was_settle) = self
            .in_flight_job
            .take()
            .unwrap_or((self.video_tier, false));
        let surfaces = &self.surfaces;
        let order = &self.order;
        let visual = &self.drag_visual;
        let allow_translation = self.allow_translation;
        let result = self.delivery.complete(completion, self.revision, |scene| {
            if let Some((spec, origin, size)) = scene.feedback
                && !visual
                    .as_ref()
                    .is_some_and(|v| v.spec() == spec && v.live_at(origin, size))
            {
                return Ok(false);
            }
            Ok(current(
                surfaces,
                order,
                scene.surfaces.iter().map(|s| &s.snapshot),
                allow_translation,
            ))
        })?;
        if result.is_some() {
            self.encoded_frames = self.encoded_frames.saturating_add(1);
            if encoded_tier != VideoTier::Active {
                if self.video_tier == VideoTier::Active {
                    // Promoted to Active while this Background/Occluded frame was
                    // still encoding: immediately emit one crisp Active-tier IDR.
                    self.degraded_reference = false;
                    self.idle_settle_at = None;
                    self.delivery.request_keyframe();
                } else {
                    self.degraded_reference = true;
                }
            } else {
                if result.as_ref().is_some_and(|(_, f)| f.header.keyframe) {
                    self.degraded_reference = false;
                }
                if was_settle {
                    self.idle_settle_at = None;
                } else if self.video_tier == VideoTier::Active && self.rate_scale_pct >= 80 {
                    let now = Instant::now();
                    self.last_motion_at = Some(now);
                    self.idle_settle_at = Some(now + IDLE_SETTLE_DELAY);
                }
            }
        }
        Ok(result)
    }
}
fn current<'a>(
    surfaces: &HashMap<u64, Surface>,
    order: &[u64],
    snapshots: impl Iterator<Item = &'a WindowSnapshot>,
    allow_translation: bool,
) -> bool {
    let snapshots: Vec<_> = snapshots.collect();
    if snapshots
        .iter()
        .map(|s| s.id.value())
        .ne(order.iter().copied())
    {
        return false;
    }
    for snapshot in snapshots {
        let Some(current) = surfaces.get(&snapshot.id.value()) else {
            return false;
        };
        let live = &current.last_observed;
        let matches = if allow_translation {
            same_layout_state(snapshot, live)
        } else {
            same_visual_state(snapshot, live)
        };
        if !matches {
            return false;
        }
    }
    true
}

fn same_layout_state(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.layout_matches(b)
        && a.visible == b.visible
        && a.enabled == b.enabled
        && a.minimized == b.minimized
}

/// Visual/geometric/visibility/focus identity for a captured window surface.
/// Deliberately excludes child-local `input_revision` so non-geometric WinEvents
/// (such as tab title or accessible-state updates during Chrome scrolling) never
/// discard a freshly encoded frame or force a spurious IDR pipeline stall.
fn same_visual_state(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.layout_matches(b)
        && a.position_revision == b.position_revision
        && a.visible == b.visible
        && a.enabled == b.enabled
        && a.minimized == b.minimized
        && a.foreground == b.foreground
}
pub(crate) fn geometry(snapshot: &WindowSnapshot, origin: [i32; 2]) -> Geometry {
    Geometry {
        position_revision: snapshot.position_revision,
        layout_revision: snapshot.layout_revision,
        input_revision: snapshot.input_revision,
        window: [
            snapshot.window.left,
            snapshot.window.top,
            snapshot.window.right,
            snapshot.window.bottom,
        ],
        client: [
            snapshot.client.left,
            snapshot.client.top,
            snapshot.client.right,
            snapshot.client.bottom,
        ],
        capture_origin: origin,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_wgc_interval_clears_60hz_120hz_and_240hz_vblank_cadence() {
        let fps = target_fps(VideoTier::Active);
        let interval_100ns = 10_000_000_u32.div_ceil(u32::from(fps));
        // Strictly above 1 VBlank at 120 Hz (83,333) and 3 VBlanks at 240 Hz (125,000),
        // and comfortably below 2 VBlanks at 120 Hz / 1 VBlank at 60 Hz (166,667)
        // with >= 3 ms of DWM phase-jitter headroom.
        assert!(interval_100ns > 125_000);
        assert!(interval_100ns <= 136_000);
        assert_eq!(target_fps(VideoTier::Background), BACKGROUND_MAX_FPS);
        assert_eq!(target_fps(VideoTier::Occluded), OCCLUDED_MAX_FPS);
    }

    #[test]
    fn static_candidate_survives_transient_observation() {
        let mut binding = Binding {
            candidate: Some(2),
            bound: Some(1),
        };
        assert!(binding.resolve(|_| anyhow::bail!("StateChanged")).is_err());
        assert!(!binding.resolve(|_| Ok(Bind::Wait)).unwrap());
        assert_eq!(binding.bound, Some(1));
        assert!(binding.resolve(|v| Ok(Bind::Ready(*v))).unwrap());
        assert_eq!(binding.bound, Some(2));
    }
}
