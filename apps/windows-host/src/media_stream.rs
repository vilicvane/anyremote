//! Child-owned capture binding, composition and encoding delivery.
mod drag_visual;
#[cfg(not(test))]
mod print_window;
#[cfg(test)]
pub(crate) mod print_window;
pub(crate) use drag_visual::{VisualWorker, feedback_worker};
use print_window::PrintWindowCapture;

use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker},
    family::Member,
    media_delivery::{EncodeParams, MediaDelivery, Picture, StaticRefinement, in_flight_limit},
    media_ipc::{DragVisualSpec, VideoTier},
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{
    Attachment,
    media::{SurfaceMapping, VideoFrame, ViewMapping},
};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_host::media_policy::BackgroundBandwidthBudget;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

/// Bounded wait before reopening WGC when no initial frame has arrived yet.
/// Normal WGC frame 1 arrives in 10-40 ms; 400 ms avoids tearing down a
/// slow-starting capture while recovering a missed popup first frame promptly.
const INITIAL_NO_FRAME_RETRY_AFTER: Duration = Duration::from_millis(400);
const MAX_NO_FRAME_RESTARTS: u8 = 4;
/// Bounded wait before reopening WGC on a static surface whose initial snapshot
/// arrived before DWM's extended-frame geometry settled.
const INITIAL_BIND_RETRY_AFTER: Duration = Duration::from_millis(250);
const MAX_INITIAL_BIND_RESTARTS: u8 = 8;
/// Parked visible windows step down to 12 FPS, and completely occluded client
/// windows stay at 2 FPS so taskbar / Alt+Tab live thumbnails remain fresh at
/// minimal cost. Active windows select their WGC producer limit from the host
/// monitor's refresh rate via `active_wgc_max_fps_for_refresh` (`0` = unlimited
/// on `<= 65 Hz` displays so DWM never skips a VBlank due to `MinUpdateInterval`
/// jitter; `90` on 120 Hz; `74` on >130 Hz).
const BACKGROUND_MAX_FPS: u16 = 12;
const OCCLUDED_MAX_FPS: u16 = 2;

fn target_fps(tier: VideoTier, refresh_hz: Option<u32>) -> u16 {
    match tier {
        VideoTier::Active => {
            anyremote_windows_host::media_policy::active_wgc_max_fps_for_refresh(refresh_hz)
        }
        VideoTier::Background => BACKGROUND_MAX_FPS,
        VideoTier::Occluded => OCCLUDED_MAX_FPS,
    }
}

fn target_fps_for_hwnd(tier: VideoTier, hwnd: HWND) -> u16 {
    let refresh_hz = (tier == VideoTier::Active)
        .then(|| native::window_refresh_hz(hwnd))
        .flatten();
    target_fps(tier, refresh_hz)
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
enum SurfaceCapture {
    Wgc(Capture),
    PrintWindow(PrintWindowCapture),
}

struct Surface {
    is_root: bool,
    target: TrackedWindow,
    capture: SurfaceCapture,
    max_fps: u16,
    device: Arc<Device>,
    wake: (u32, u32),
    capture_started_at: Instant,
    last_observed: WindowSnapshot,
    last_layout_revision: u64,
    last_position_revision: u64,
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
        if let SurfaceCapture::Wgc(capture) = &mut self.capture {
            let _ = capture.set_max_fps(max_fps);
        }
    }

    fn poll(&mut self) -> Result<bool> {
        let before = self.last_observed.clone();
        if before.layout_revision != self.last_layout_revision {
            self.last_layout_revision = before.layout_revision;
            self.restarts = 0;
        }
        let needs_fresh = self.needs_fresh_bind(&self.last_observed);
        if let SurfaceCapture::PrintWindow(pw) = &mut self.capture {
            let moved = before.position_revision != self.last_position_revision;
            let force = self.binding.bound.is_none() || moved || needs_fresh;
            if let Some((image, origin, captured)) = pw.capture_now(&self.last_observed, force)? {
                self.last_position_revision = self.last_observed.position_revision;
                self.wgc_frames = self.wgc_frames.saturating_add(1);
                self.binding.bound = Some(BoundSurface {
                    image,
                    captured,
                    snapshot: self.last_observed.clone(),
                    origin,
                });
                return Ok(true);
            }
            return Ok(false);
        }
        let SurfaceCapture::Wgc(wgc) = &mut self.capture else {
            unreachable!()
        };
        // Reuse the snapshot freshly captured by `media_worker::Configured::members`
        // on this tick as the pre-WGC bracket; only re-query Win32 after `try_frame`
        // when a candidate frame needs post-capture layout verification.
        let frame = wgc.try_frame().map_err(|error| {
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
        let is_root = self.is_root;
        let resolved = self.binding.resolve(|candidate| {
            let after = if is_root {
                self.target.snapshot()?
            } else {
                let mut live = None;
                for _ in 0..3 {
                    match self.target.snapshot() {
                        Ok(snap) => {
                            live = Some(snap);
                            break;
                        }
                        Err(anyremote_windows_control::Error::StateChanged) => {
                            std::hint::spin_loop();
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                match live {
                    Some(snap) => snap,
                    None => {
                        self.target.validate()?;
                        self.last_observed.clone()
                    }
                }
            };
            refreshed_snapshot = Some(after.clone());
            let origin = if is_root {
                if !candidate.before.layout_matches(&after) {
                    return Ok(Bind::Discard);
                }
                let Ok(origin) = native::capture_origin(&after, candidate.frame.size()) else {
                    return Ok(Bind::Wait);
                };
                origin
            } else {
                // Non-root owned popups (such as sliding/resizing browser tab
                // hover cards) animate continuously across frames; bind each
                // WGC frame immediately at its live DWM origin instead of
                // discarding or stalling until the animation stops.
                native::capture_origin(&after, candidate.frame.size())
                    .unwrap_or_else(|_| native::capture_origin_relaxed(&after))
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
            && (self.is_root || self.wgc_frames == 0)
            && self.needs_fresh_bind(&self.last_observed)
            && self.restarts < max_restarts
            && self.capture_started_at.elapsed() >= retry_after
        {
            self.binding.candidate = None;
            self.capture = SurfaceCapture::Wgc(start_surface_capture(
                self.device.clone(),
                self.target.hwnd(),
                self.max_fps,
                self.wake,
            )?);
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
        if let SurfaceCapture::PrintWindow(pw) = &self.capture {
            return pw.pending_wait_ms();
        }
        if self.binding.candidate.is_some() {
            return Some(16);
        }
        let max_restarts = if self.wgc_frames == 0 {
            MAX_NO_FRAME_RESTARTS
        } else {
            MAX_INITIAL_BIND_RESTARTS
        };
        let missing_current_layout = self.binding.bound.as_ref().is_none_or(|bound| {
            self.is_root && bound.snapshot.layout_revision != self.last_layout_revision
        });
        (missing_current_layout && self.restarts < max_restarts)
            .then_some(if self.wgc_frames == 0 { 100 } else { 32 })
    }
    fn observe(&mut self, snapshot: &WindowSnapshot, allow_translation: bool) -> bool {
        let Some(raw) = &mut self.binding.bound else {
            return false;
        };
        if !self.is_root {
            let origin = native::capture_origin(snapshot, raw.image.size())
                .unwrap_or_else(|_| native::capture_origin_relaxed(snapshot));
            let changed = raw.origin != origin
                || raw.snapshot.window != snapshot.window
                || raw.snapshot.visible != snapshot.visible;
            raw.snapshot = snapshot.clone();
            raw.origin = origin;
            // Commit non-root popup SetWindowPos moves immediately (0 ms) on
            // the WinEvent wake instead of waiting on a sub-VBlank timer, which
            // MsgWaitForMultipleObjectsEx quantizes to 15.6–31.2 ms ticks and
            // halves 60 Hz hover-card sliding FPS.
            return changed;
        }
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
                geometry: crate::window_stream::raw_geometry(&surface.snapshot, self.origin),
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
    /// Actual `(tier, idle_settle, high_quality_background)` of the currently
    /// in-flight `EncoderWorker` job so tier promotions arriving mid-encode
    /// never miss requesting a crisp IDR when truly degraded.
    in_flight_job: Option<(VideoTier, bool, bool)>,
    /// Last `(timestamp_100ns, Instant)` submitted to NVENC so translation-only
    /// popup `SetWindowPos` moves carry real wall-clock inter-frame spacing
    /// instead of collapsing to 100 ns ticks when WGC textures are unchanged.
    last_submitted_ts: Option<(i64, Instant)>,
    /// Real wire-bandwidth token bucket for visible `Background` windows: low-
    /// change updates encode at Active-grade HD while sustained heavy video
    /// steps down to the background CBR cap.
    bg_budget: BackgroundBandwidthBudget,
    /// Bounded progressive static refinement scheduler so low-bitrate /
    /// congested / scene-switch static images progressively sharpen to crisp
    /// text with zero standing timers once converged.
    refinement: StaticRefinement,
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
            last_submitted_ts: None,
            bg_budget: BackgroundBandwidthBudget::default(),
            refinement: StaticRefinement::default(),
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
        for surface in self.surfaces.values_mut() {
            let max_fps = target_fps_for_hwnd(tier, surface.target.hwnd());
            surface.set_max_fps(max_fps);
        }
        let now = Instant::now();
        self.bg_budget.set_tier(tier, now);
        if tier == VideoTier::Active && self.degraded_reference {
            // Wipe out any blurred Background/Occluded reference picture (for
            // example a newly attached window whose initial IDR encoded while
            // throttled) with a single crisp Active-tier IDR.
            self.degraded_reference = false;
            self.refinement.cancel();
            self.delivery.request_keyframe();
        } else if tier == VideoTier::Occluded {
            self.refinement.cancel();
        } else if was_occluded && self.degraded_reference {
            // Unoccluding a window that actually throttled to 382 kbps while
            // hidden immediately schedules progressive refinement so blur clears.
            self.delivery.dirty(true);
            self.refinement.arm(tier, now);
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
                && has_valid_surface_geometry(&m.snapshot)
        });
        let members: Vec<_> = members
            .iter()
            .filter(|m| {
                root_visible
                    && m.snapshot.visible
                    && !m.snapshot.minimized
                    && has_valid_surface_geometry(&m.snapshot)
            })
            .collect();
        let order: Vec<_> = members.iter().map(|m| m.target.id().value()).collect();
        if order != self.order {
            self.delivery.dirty(true);
            self.order = order;
        }
        // The parent capture persists when a popup appears or disappears.
        self.surfaces.retain(|id, _| self.order.contains(id));
        let root_id = self.root.id().value();
        for member in members {
            let id = member.target.id().value();
            let is_root = id == root_id;
            if let Some(surface) = self.surfaces.get_mut(&id) {
                let moved_or_resized = surface.last_layout_revision
                    != member.snapshot.layout_revision
                    || surface.last_observed.position_revision != member.snapshot.position_revision;
                if surface.last_layout_revision != member.snapshot.layout_revision {
                    surface.last_layout_revision = member.snapshot.layout_revision;
                    surface.restarts = 0;
                }
                surface.last_observed = member.snapshot.clone();
                if moved_or_resized && self.video_tier == VideoTier::Active {
                    surface
                        .set_max_fps(target_fps_for_hwnd(self.video_tier, surface.target.hwnd()));
                }
                self.delivery
                    .dirty(surface.observe(&member.snapshot, self.allow_translation));
            } else {
                let wake = (self.thread, self.wake);
                let max_fps = target_fps_for_hwnd(self.video_tier, member.target.hwnd());
                let capture = match start_surface_capture(
                    self.device.clone(),
                    member.target.hwnd(),
                    max_fps,
                    wake,
                ) {
                    Ok(capture) => SurfaceCapture::Wgc(capture),
                    Err(error)
                        if member.target.validate().is_ok()
                            && error
                                .downcast_ref::<anyremote_windows_capture::Error>()
                                .is_some_and(|e| {
                                    e.kind()
                                        == anyremote_windows_capture::ErrorKind::InvalidArgument
                                }) =>
                    {
                        // Windows 10 WGC rejects owned dialogs (`GW_OWNER`),
                        // `WS_EX_TOOLWINDOW` popups, `#32768` menus, and some
                        // frameless `WS_POPUP` roots with `E_INVALIDARG`; fall
                        // back to `PrintWindow` for any validated live surface
                        // so Win10 captures standalone and owned popups alike.
                        crate::diagnostic!(
                            "WGC rejected live surface id={id} (is_root={is_root}); using PrintWindow fallback: {error:#}"
                        );
                        SurfaceCapture::PrintWindow(PrintWindowCapture::new(
                            member.target.hwnd(),
                            self.device.clone(),
                        ))
                    }
                    Err(error)
                        if !is_root
                            && error
                                .downcast_ref::<anyremote_windows_capture::Error>()
                                .is_some_and(|e| {
                                    e.kind() == anyremote_windows_capture::ErrorKind::SourceClosed
                                }) =>
                    {
                        self.order.retain(|&ordered| ordered != id);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                self.surfaces.insert(
                    id,
                    Surface {
                        is_root,
                        target: member.target.clone(),
                        capture,
                        max_fps,
                        device: self.device.clone(),
                        wake,
                        capture_started_at: Instant::now(),
                        last_observed: member.snapshot.clone(),
                        last_layout_revision: member.snapshot.layout_revision,
                        last_position_revision: member.snapshot.position_revision,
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

    /// True when the window family currently has no visible/capturable surfaces
    /// (for example minimized or hidden) and a keyframe is already armed for
    /// the first frame after restore, so duplicate keyframe requests are no-ops.
    pub fn is_uncapturable_empty(&self) -> bool {
        self.order.is_empty() && self.delivery.forcing_keyframe()
    }

    pub fn refresh_frame(&mut self) {
        self.delivery.dirty(true);
    }

    pub fn set_bitrate_scale(&mut self, scale_pct: u8) {
        let next = scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
        let recovered = next > self.rate_scale_pct && self.encoded_frames > 0;
        self.rate_scale_pct = next;
        self.delivery
            .set_max_in_flight(in_flight_limit(self.video_tier, self.rate_scale_pct));
        if recovered && self.video_tier != VideoTier::Occluded {
            self.refinement.arm(self.video_tier, Instant::now());
        }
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
        let settle_wait =
            self.refinement
                .wait_ms(self.video_tier, self.delivery.idle(), Instant::now());
        match (surface_wait, settle_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn current<'a>(&self, snapshots: impl Iterator<Item = &'a WindowSnapshot>) -> bool {
        current(
            self.root.id().value(),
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
        let mut retired_popups = Vec::new();
        for (&id, surface) in &mut self.surfaces {
            match surface.poll() {
                Ok(changed) => {
                    motion_dirty |= changed;
                    self.delivery.dirty(changed);
                }
                Err(error)
                    if !surface.is_root
                        && (matches!(
                            error.downcast_ref::<anyremote_windows_control::Error>(),
                            Some(
                                anyremote_windows_control::Error::Closed
                                    | anyremote_windows_control::Error::StaleTarget
                                    | anyremote_windows_control::Error::InvalidTarget(_)
                            )
                        ) || error
                            .downcast_ref::<anyremote_windows_capture::Error>()
                            .is_some_and(|e| {
                                matches!(
                                    e.kind(),
                                    anyremote_windows_capture::ErrorKind::SourceClosed
                                        | anyremote_windows_capture::ErrorKind::InvalidArgument
                                )
                            })) =>
                {
                    // Drop a closed/hidden owned popup cleanly on the next P-frame
                    // instead of invalidating the root stream.
                    retired_popups.push(id);
                }
                Err(error) => return Err(error),
            }
        }
        if !retired_popups.is_empty() {
            for id in &retired_popups {
                self.surfaces.remove(id);
            }
            self.order.retain(|id| !retired_popups.contains(id));
            motion_dirty = true;
            self.delivery.dirty(true);
        }
        if motion_dirty {
            self.refinement.on_motion();
        }
        let mut idle_settle = false;
        if !self.delivery.ready()
            && self
                .refinement
                .take_due(self.video_tier, self.delivery.idle(), Instant::now())
        {
            self.delivery.dirty(true);
            idle_settle = true;
        }
        if !self.delivery.ready() || self.order.is_empty() {
            return Ok(());
        }
        let root_id = self.root.id().value();
        // Always require the primary root surface to be bound, but NEVER freeze
        // the root stream while a newly opened owned popup/hover card is still
        // warming up its first WGC frame: composite the ready surfaces now and
        // include the popup automatically on the frame its WGC bind completes.
        if self
            .surfaces
            .get(&root_id)
            .and_then(|s| s.binding.bound.as_ref())
            .is_none()
        {
            return Ok(());
        }
        let mut surfaces: Vec<BoundSurface> = self
            .order
            .iter()
            .filter_map(|id| self.surfaces.get(id)?.binding.bound.clone())
            .collect();
        if surfaces.is_empty() {
            return Ok(());
        }
        for bound in &mut surfaces {
            let id = bound.snapshot.id.value();
            let Some(surface) = self.surfaces.get(&id) else {
                continue;
            };
            if !surface.is_root {
                bound.origin = native::capture_origin(&surface.last_observed, bound.image.size())
                    .unwrap_or_else(|_| native::capture_origin_relaxed(&surface.last_observed));
                bound.snapshot = surface.last_observed.clone();
            } else if self.allow_translation
                && same_layout_state(&bound.snapshot, &surface.last_observed)
                && let Ok(origin) =
                    native::capture_origin(&surface.last_observed, bound.image.size())
            {
                bound.snapshot = surface.last_observed.clone();
                bound.origin = origin;
            }
        }
        if surfaces.len() > 1
            && let Some(root_bound) = surfaces.iter().find(|b| b.snapshot.id.value() == root_id)
        {
            let root_size = root_bound.image.size();
            let root_rect = [
                root_bound.origin[0],
                root_bound.origin[1],
                root_bound.origin[0].saturating_add(root_size[0] as i32),
                root_bound.origin[1].saturating_add(root_size[1] as i32),
            ];
            let mut clipped = Vec::with_capacity(surfaces.len());
            for mut bound in surfaces {
                if bound.snapshot.id.value() == root_id {
                    clipped.push(bound);
                    continue;
                }
                let size = bound.image.size();
                let layer_rect = [
                    bound.origin[0],
                    bound.origin[1],
                    bound.origin[0].saturating_add(size[0] as i32),
                    bound.origin[1].saturating_add(size[1] as i32),
                ];
                let monitor = native::rect_monitor_rect(layer_rect);
                let Some((clip_origin, clip_size)) =
                    clip_non_root_layer_rect(root_rect, monitor, bound.origin, size)
                else {
                    continue;
                };
                if clip_origin != bound.origin || clip_size != bound.image.size() {
                    if let Some((image, origin)) = crate::compositor::clip_layer(
                        &bound.image,
                        bound.origin,
                        clip_size,
                        clip_origin,
                    )? {
                        bound.image = image;
                        bound.origin = origin;
                    } else {
                        continue;
                    }
                }
                clipped.push(bound);
            }
            surfaces = clipped;
        }
        let max_dimension = self
            .device
            .max_texture_dimension()
            .min(crate::compositor::MAX_DIMENSION);
        let keep = composable_surface_indices(
            root_id,
            &surfaces
                .iter()
                .map(|bound| SurfaceBoundsItem {
                    id: bound.snapshot.id.value(),
                    visible: bound.snapshot.visible,
                    minimized: bound.snapshot.minimized,
                    valid_geometry: has_valid_surface_geometry(&bound.snapshot),
                    size: bound.image.size(),
                    origin: bound.origin,
                })
                .collect::<Vec<_>>(),
            self.video_codec,
            max_dimension,
        );
        if keep.is_empty() {
            return Ok(());
        }
        let surfaces: Vec<BoundSurface> = keep
            .into_iter()
            .map(|index| surfaces[index].clone())
            .collect();
        let root = self
            .surfaces
            .get(&self.root.id().value())
            .map(|surface| surface.last_observed.clone())
            .context("missing root capture surface")?;
        if !root.visible || root.minimized || !has_valid_surface_geometry(&root) {
            return Ok(());
        }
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
        let now = Instant::now();
        let captured = if idle_settle {
            base_captured.saturating_add(self.refinement.timestamp_advance_100ns())
        } else if let Some((prev_ts, prev_at)) = self.last_submitted_ts
            && base_captured <= prev_ts
        {
            let elapsed_100ns = (now.saturating_duration_since(prev_at).as_nanos() / 100)
                .min(i64::MAX as u128) as i64;
            prev_ts.saturating_add(elapsed_100ns.max(1))
        } else {
            base_captured
        };
        let mapping = ViewMapping::Window {
            window_id: self.root.id().value(),
            geometry: crate::window_stream::raw_geometry(&scene.root, scene.origin),
            surfaces: scene.wire(),
        };
        let high_quality_background =
            matches!(self.video_tier, VideoTier::Background | VideoTier::Occluded)
                && !idle_settle
                && self.bg_budget.hd_allowed(now, self.rate_scale_pct);
        let has_non_root = scene
            .surfaces
            .iter()
            .any(|s| s.snapshot.id.value() != root_id);
        let preserve_alpha = if !self.preserve_alpha && !has_non_root {
            false
        } else if self.preserve_alpha {
            effective_preserve_alpha(true, [0; 4], scene.origin, image.size(), &[])
        } else {
            let root_content = crate::window_frame::root_content_rect(&scene.root);
            let member_rects: Vec<([i32; 4], [i32; 4])> = scene
                .surfaces
                .iter()
                .filter(|s| s.snapshot.id.value() != root_id)
                .map(|s| {
                    let sz = s.image.size();
                    let captured = [
                        s.origin[0],
                        s.origin[1],
                        s.origin[0].saturating_add(sz[0] as i32),
                        s.origin[1].saturating_add(sz[1] as i32),
                    ];
                    let w = s.snapshot.window;
                    (captured, [w.left, w.top, w.right, w.bottom])
                })
                .collect();
            effective_preserve_alpha(
                false,
                [
                    root_content.left,
                    root_content.top,
                    root_content.right,
                    root_content.bottom,
                ],
                scene.origin,
                image.size(),
                &member_rects,
            )
        };
        self.in_flight_job = Some((self.video_tier, idle_settle, high_quality_background));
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
                preserve_alpha,
                idle_settle,
                high_quality_background,
                video_tier: self.video_tier,
                video_codec: self.video_codec,
                rate_scale_pct: self.rate_scale_pct,
            },
        );
        if submit.is_ok() {
            self.last_submitted_ts = Some((captured, now));
        } else {
            self.in_flight_job = None;
        }
        submit
    }
    pub fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        let (encoded_tier, was_settle, was_hq_bg) =
            self.in_flight_job
                .take()
                .unwrap_or((self.video_tier, false, false));
        let root_id = self.root.id().value();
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
                root_id,
                surfaces,
                order,
                scene.surfaces.iter().map(|s| &s.snapshot),
                allow_translation,
            ))
        })?;
        if let Some((_, frame)) = &result {
            self.encoded_frames = self.encoded_frames.saturating_add(1);
            let now = Instant::now();
            match encoded_tier {
                VideoTier::Occluded | VideoTier::Background => {
                    let recovered_hd =
                        self.bg_budget
                            .record_frame(frame.h264.len(), now, self.rate_scale_pct);
                    if !was_hq_bg && !was_settle {
                        self.degraded_reference = true;
                    } else if was_hq_bg && frame.header.keyframe {
                        self.degraded_reference = false;
                    }
                    if self.video_tier == VideoTier::Active {
                        if self.degraded_reference {
                            self.degraded_reference = false;
                            self.refinement.cancel();
                            self.delivery.request_keyframe();
                        }
                    } else if was_settle {
                        self.refinement
                            .on_settle_completed(self.video_tier, frame.h264.len(), now);
                    } else if self.video_tier == VideoTier::Background
                        && (recovered_hd || !was_hq_bg || self.degraded_reference)
                    {
                        self.refinement.arm(VideoTier::Background, now);
                    }
                }
                VideoTier::Active => {
                    if frame.header.keyframe {
                        self.degraded_reference = false;
                    }
                    if was_settle {
                        self.refinement
                            .on_settle_completed(self.video_tier, frame.h264.len(), now);
                    } else if self.video_tier == VideoTier::Active {
                        self.refinement.arm(VideoTier::Active, now);
                    }
                }
            }
        }
        Ok(result)
    }
}
fn current<'a>(
    root_id: u64,
    surfaces: &HashMap<u64, Surface>,
    order: &[u64],
    snapshots: impl Iterator<Item = &'a WindowSnapshot>,
    allow_translation: bool,
) -> bool {
    if !order.contains(&root_id) {
        return false;
    }
    let Some(root_surface) = surfaces.get(&root_id) else {
        return false;
    };
    let mut saw_root = false;
    for snapshot in snapshots {
        if snapshot.id.value() == root_id {
            saw_root = true;
            let live = &root_surface.last_observed;
            let matches = if allow_translation {
                same_layout_state(snapshot, live)
            } else {
                same_visual_state(snapshot, live)
            };
            if !matches {
                return false;
            }
        }
        // Non-root owned surfaces (such as sliding Chrome tab hover cards or
        // tooltips) may translate, resize, or disappear during the ~3 ms NVENC
        // encode without invalidating the encoded P-frame into a forced IDR.
        // The `dirty` flag schedules the very next P-frame at the new position.
    }
    saw_root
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
pub(crate) fn has_valid_surface_geometry(snapshot: &WindowSnapshot) -> bool {
    snapshot.window.width() > 0
        && snapshot.window.height() > 0
        && snapshot.client.width() > 0
        && snapshot.client.height() > 0
}

/// Maximum shadow/border overhang (in physical pixels) past a root window edge
/// that is trimmed back to the root boundary so edge-hugging overlays such as
/// Chrome's `StatusBubbleViews` never flap the composed encoder canvas size.
const POPUP_EDGE_BLEED_PX: i64 = 4;

/// Clip a non-root owned popup layer to its own nearest monitor (`rcMonitor`)
/// so pixels outside any physical display are excluded, and trim the `<= 4 px`
/// shadow-ring exception where a layer straddles the root window edge (such as
/// Chrome's `StatusBubbleViews` overhanging 2 px into the taskbar), while
/// preserving genuine popups and adjacent-monitor menus intact.
fn clip_non_root_layer_rect(
    root_rect: [i32; 4],
    layer_monitor: Option<[i32; 4]>,
    layer_origin: [i32; 2],
    layer_size: [u32; 2],
) -> Option<([i32; 2], [u32; 2])> {
    if layer_size[0] == 0 || layer_size[1] == 0 {
        return None;
    }
    let mut bounds = [
        i64::from(layer_origin[0]),
        i64::from(layer_origin[1]),
        i64::from(layer_origin[0]) + i64::from(layer_size[0]),
        i64::from(layer_origin[1]) + i64::from(layer_size[1]),
    ];
    let root = root_rect.map(i64::from);
    if let Some(mon) = layer_monitor.map(|r| r.map(i64::from)) {
        bounds[0] = bounds[0].max(mon[0]);
        bounds[1] = bounds[1].max(mon[1]);
        bounds[2] = bounds[2].min(mon[2]);
        bounds[3] = bounds[3].min(mon[3]);
    }
    for axis in 0..2 {
        let (lo, hi) = (axis, axis + 2);
        if bounds[lo] < root[lo]
            && root[lo] - bounds[lo] <= POPUP_EDGE_BLEED_PX
            && bounds[hi] > root[lo]
        {
            bounds[lo] = root[lo];
        }
        if bounds[hi] > root[hi]
            && bounds[hi] - root[hi] <= POPUP_EDGE_BLEED_PX
            && bounds[lo] < root[hi]
        {
            bounds[hi] = root[hi];
        }
    }
    let width = bounds[2] - bounds[0];
    let height = bounds[3] - bounds[1];
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((
        [bounds[0] as i32, bounds[1] as i32],
        [width as u32, height as u32],
    ))
}

#[derive(Clone, Copy)]
struct SurfaceBoundsItem {
    id: u64,
    visible: bool,
    minimized: bool,
    valid_geometry: bool,
    size: [u32; 2],
    origin: [i32; 2],
}

/// Select the root and every non-root owned surface that can be validly
/// validated and composed without crashing the media worker. Excludes:
/// - surfaces with empty/inverted window or client geometry (e.g. collapsed
///   border-only or mid-hide popups that fail `validate_surfaces`), and
/// - off-screen parked non-root popups (e.g. `TXGuiFoundation` windows parked
///   at `(-32000, -32000)`) that would expand the family canvas beyond
///   compositor or codec bounds.
fn composable_surface_indices(
    root_id: u64,
    items: &[SurfaceBoundsItem],
    video_codec: anyremote_session::media::VideoCodec,
    max_dimension: u32,
) -> Vec<usize> {
    let Some(root_index) = items.iter().position(|item| item.id == root_id) else {
        return Vec::new();
    };
    let root = items[root_index];
    if !root.visible
        || root.minimized
        || !root.valid_geometry
        || root.size[0] == 0
        || root.size[1] == 0
    {
        return Vec::new();
    }
    let mut min = [i64::from(root.origin[0]), i64::from(root.origin[1])];
    let mut max = [
        min[0] + i64::from(root.size[0]),
        min[1] + i64::from(root.size[1]),
    ];
    if max[0] > i64::from(i32::MAX)
        || max[1] > i64::from(i32::MAX)
        || root.size[0] > max_dimension
        || root.size[1] > max_dimension
        || u64::from(root.size[0]) * u64::from(root.size[1]) * 4 > crate::compositor::MAX_BYTES
    {
        return Vec::new();
    }
    let codec_cap = match video_codec {
        anyremote_session::media::VideoCodec::H264 => 4_096,
        anyremote_session::media::VideoCodec::Hevc => 8_192,
    };
    let max_dim = [
        root.size[0].max(codec_cap).min(max_dimension),
        root.size[1].max(codec_cap).min(max_dimension),
    ];
    let mut kept = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if index == root_index {
            kept.push(index);
            continue;
        }
        if !item.visible
            || item.minimized
            || !item.valid_geometry
            || item.size[0] == 0
            || item.size[1] == 0
        {
            continue;
        }
        let item_min = [i64::from(item.origin[0]), i64::from(item.origin[1])];
        let item_max = [
            item_min[0] + i64::from(item.size[0]),
            item_min[1] + i64::from(item.size[1]),
        ];
        let next_min = [min[0].min(item_min[0]), min[1].min(item_min[1])];
        let next_max = [max[0].max(item_max[0]), max[1].max(item_max[1])];
        if next_max[0] > i64::from(i32::MAX) || next_max[1] > i64::from(i32::MAX) {
            continue;
        }
        let width = next_max[0] - next_min[0];
        let height = next_max[1] - next_min[1];
        if !(1..=i64::from(max_dim[0])).contains(&width)
            || !(1..=i64::from(max_dim[1])).contains(&height)
        {
            continue;
        }
        if (width as u64)
            .saturating_mul(height as u64)
            .saturating_mul(4)
            > crate::compositor::MAX_BYTES
        {
            continue;
        }
        min = next_min;
        max = next_max;
        kept.push(index);
    }
    kept
}
/// Determines whether the composed window-family frame should preserve its
/// alpha plane (`AlphaMode::Preserve`).
///
/// Ordinary single-window roots stay `Opaque` (zero alpha overhead). Whenever
/// any non-root family member extends beyond `root_content` inside the composed
/// canvas (triggering the client's overhanging `viewer_popup` layer), alpha is
/// preserved so rounded corners and translucent drop shadows composite cleanly
/// instead of turning into solid black borders — while staying bounded below
/// half of `MAX_FRAME_BYTES` so extreme >5K multi-monitor spans never fault the
/// encoder's uncompressed alpha guard.
fn effective_preserve_alpha(
    root_preserves_alpha: bool,
    root_content: [i32; 4],
    canvas_origin: [i32; 2],
    canvas_size: [u32; 2],
    non_root_members: &[([i32; 4], [i32; 4])],
) -> bool {
    let max_alpha_pixels = (anyremote_session::media::MAX_FRAME_BYTES / 2) as u64;
    if u64::from(canvas_size[0]).saturating_mul(u64::from(canvas_size[1])) > max_alpha_pixels {
        return false;
    }
    if root_preserves_alpha {
        return true;
    }
    let canvas_rect = [
        canvas_origin[0],
        canvas_origin[1],
        canvas_origin[0].saturating_add(canvas_size[0] as i32),
        canvas_origin[1].saturating_add(canvas_size[1] as i32),
    ];
    let overhangs = |rect: [i32; 4]| {
        let l = rect[0].max(canvas_rect[0]);
        let t = rect[1].max(canvas_rect[1]);
        let r = rect[2].min(canvas_rect[2]);
        let b = rect[3].min(canvas_rect[3]);
        r > l
            && b > t
            && (l < root_content[0]
                || t < root_content[1]
                || r > root_content[2]
                || b > root_content[3])
    };
    non_root_members
        .iter()
        .any(|&(captured, window)| overhangs(captured) || overhangs(window))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_wgc_interval_clears_60hz_120hz_and_240hz_vblank_cadence() {
        // 58-70 Hz displays (including LoopbackRdp at DWMFRAMEINTERVAL=15..=17,
        // i.e. 58-66 Hz) use unlimited (0) so DWM delivers every VBlank with
        // zero MinUpdateInterval aliasing skips.
        assert_eq!(target_fps(VideoTier::Active, Some(58)), 0);
        assert_eq!(target_fps(VideoTier::Active, Some(60)), 0);
        assert_eq!(target_fps(VideoTier::Active, Some(66)), 0);
        assert_eq!(target_fps(VideoTier::Active, Some(70)), 0);

        // 120 Hz sits centered between 1 VBlank (83,333) and 2 VBlanks (166,667).
        let fps_120 = target_fps(VideoTier::Active, Some(120));
        let interval_120 = 10_000_000_u32.div_ceil(u32::from(fps_120));
        assert!(interval_120 > 100_000 && interval_120 < 120_000);

        // 240 Hz / unknown clears 3 VBlanks (125,000) and stays below 4 VBlanks (166,667).
        let fps_240 = target_fps(VideoTier::Active, Some(240));
        let interval_240 = 10_000_000_u32.div_ceil(u32::from(fps_240));
        assert!(interval_240 > 125_000 && interval_240 <= 136_000);
        assert_eq!(target_fps(VideoTier::Active, None), fps_240);

        assert_eq!(
            target_fps(VideoTier::Background, Some(60)),
            BACKGROUND_MAX_FPS
        );
        assert_eq!(target_fps(VideoTier::Occluded, Some(60)), OCCLUDED_MAX_FPS);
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

    #[test]
    fn composable_surfaces_drop_offscreen_and_empty_popups_without_dropping_root() {
        use anyremote_session::media::VideoCodec;

        let root = SurfaceBoundsItem {
            id: 1,
            visible: true,
            minimized: false,
            valid_geometry: true,
            size: [2906, 1850],
            origin: [0, 0],
        };
        let nearby_popup = SurfaceBoundsItem {
            id: 2,
            visible: true,
            minimized: false,
            valid_geometry: true,
            size: [448, 804],
            origin: [1956, 26],
        };
        let parked_offscreen = SurfaceBoundsItem {
            id: 3,
            visible: true,
            minimized: false,
            valid_geometry: true,
            size: [374, 108],
            origin: [-32_000, -32_000],
        };
        let empty_client = SurfaceBoundsItem {
            id: 4,
            visible: true,
            minimized: false,
            valid_geometry: false,
            size: [12, 12],
            origin: [100, 100],
        };
        let far_h264_popup = SurfaceBoundsItem {
            id: 5,
            visible: true,
            minimized: false,
            valid_geometry: true,
            size: [200, 200],
            origin: [4_500, 100],
        };
        let items = [
            nearby_popup,
            parked_offscreen,
            empty_client,
            far_h264_popup,
            root,
        ];
        assert_eq!(
            composable_surface_indices(
                1,
                &items,
                VideoCodec::H264,
                crate::compositor::MAX_DIMENSION
            ),
            vec![0, 4],
            "H264 keeps nearby popup and root, drops -32000 parked, empty client, and >4096 popup"
        );
        assert_eq!(
            composable_surface_indices(
                1,
                &items,
                VideoCodec::Hevc,
                crate::compositor::MAX_DIMENSION
            ),
            vec![0, 3, 4],
            "HEVC allows 4700px span within 8192 ceiling while still dropping -32000 and empty popups"
        );

        let mut empty_root = root;
        empty_root.valid_geometry = false;
        assert!(
            composable_surface_indices(
                1,
                &[nearby_popup, empty_root],
                VideoCodec::H264,
                crate::compositor::MAX_DIMENSION
            )
            .is_empty(),
            "root with transiently empty client/window geometry defers frame instead of failing validation"
        );
    }

    #[test]
    fn non_root_layer_clips_chrome_status_bubble_overhang_without_resizing_canvas() {
        let monitor = Some([0, 0, 2880, 1920]);
        let maximized_root = [0, 0, 2880, 1824];

        // Chrome StatusBubbleViews overhanging 1px off-monitor left and 2px into taskbar.
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, monitor, [-1, 1790], [400, 36]),
            Some(([0, 1790], [399, 34]))
        );
        // Right-edge + bottom-edge shadow overhang.
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, monitor, [2481, 1790], [401, 36]),
            Some(([2481, 1790], [399, 34]))
        );
        // Genuine tall context menu extending 76px into taskbar stays intact.
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, monitor, [2500, 1500], [300, 400]),
            Some(([2500, 1500], [300, 400]))
        );
        // Tall menu overhanging right monitor edge by 2px is clipped to monitor edge only.
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, monitor, [2582, 1500], [300, 400]),
            Some(([2582, 1500], [298, 400]))
        );
        // Completely off-monitor popup is dropped cleanly.
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, monitor, [-400, 100], [200, 100]),
            None
        );
        // Adjacent-monitor popup on a multi-monitor host uses its own monitor rect and stays intact.
        let left_monitor = Some([-1920, 0, 0, 1080]);
        assert_eq!(
            clip_non_root_layer_rect(maximized_root, left_monitor, [-300, 500], [280, 400]),
            Some(([-300, 500], [280, 400]))
        );

        // Non-maximized floating root: 1-2px edge overhang is trimmed; disjoint tooltip is untouched.
        let floating_root = [100, 100, 1500, 1000];
        assert_eq!(
            clip_non_root_layer_rect(floating_root, monitor, [99, 966], [400, 36]),
            Some(([100, 966], [399, 34]))
        );
        assert_eq!(
            clip_non_root_layer_rect(floating_root, monitor, [1505, 500], [200, 40]),
            Some(([1505, 500], [200, 40]))
        );
    }

    #[test]
    fn effective_preserve_alpha_enables_only_for_true_overhanging_popups_within_alpha_budget() {
        let root_content = [0, 0, 960, 1032];

        // 1. Single opaque root stays Opaque.
        assert!(!effective_preserve_alpha(
            false,
            root_content,
            [0, 0],
            [960, 1032],
            &[]
        ));

        // 2. Owned popup fully inside root stays Opaque.
        assert!(!effective_preserve_alpha(
            false,
            root_content,
            [0, 0],
            [960, 1032],
            &[([100, 100, 400, 500], [100, 100, 400, 500])]
        ));

        // 3. Chrome StatusBubbleViews trimmed to root canvas stays Opaque even
        // when raw snapshot.window protrudes 1-2px outside the canvas.
        assert!(!effective_preserve_alpha(
            false,
            root_content,
            [0, 0],
            [960, 1032],
            &[([0, 998, 400, 1032], [-1, 998, 400, 1034])]
        ));

        // 4. WeChat contact-card popup overhanging right edge (747..1075) enables Preserve.
        assert!(effective_preserve_alpha(
            false,
            root_content,
            [0, 0],
            [1075, 1032],
            &[([747, 70, 1075, 672], [747, 70, 1075, 672])]
        ));

        // 5. Maximized custom-chrome root clipped to rcWork (1032) where popup
        // extends into taskbar (1032..1070) enables Preserve even though raw
        // client was taller.
        assert!(effective_preserve_alpha(
            false,
            [0, 0, 1920, 1032],
            [0, 0],
            [1920, 1080],
            &[([1500, 900, 1800, 1070], [1500, 900, 1800, 1070])]
        ));

        // 6. Extreme >16 MP multi-monitor canvas falls back to Opaque rather
        // than exceeding Encoder's uncompressed alpha packet ceiling.
        assert!(!effective_preserve_alpha(
            false,
            [0, 0, 3840, 2160],
            [0, 0],
            [5000, 4000],
            &[([3800, 0, 5000, 4000], [3800, 0, 5000, 4000])]
        ));
    }
}
