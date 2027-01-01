//! Child-owned WGC monitor capture; topology authority remains in the parent.
use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker},
    media_delivery::{EncodeParams, MediaDelivery, Picture, StaticRefinement},
    media_ipc::{MonitorSpec, VideoTier},
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{Attachment, media::VideoFrame};
use anyremote_windows_capture::{Capture, Options, Target};
use anyremote_windows_control::{DisplayObservation, observe_displays};
use anyremote_windows_graphics::{Device, Image};
use std::{sync::Arc, time::Instant};

struct Bound {
    snapshot: DisplayObservation,
    image: Image,
    captured: i64,
}

fn monitor_wgc_max_fps(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> u16 {
    anyremote_windows_host::media_policy::active_wgc_max_fps_for_refresh(
        native::monitor_refresh_hz(monitor),
    )
}

pub(crate) struct MonitorMedia {
    attachment: u64,
    revision: u64,
    spec: MonitorSpec,
    target: DisplayObservation,
    capture: Option<Capture>,
    paused: bool,
    device: Arc<Device>,
    wake: (u32, u32),
    bound: Option<Bound>,
    wgc_frames: u64,
    encoded_frames: u64,
    video_codec: anyremote_session::media::VideoCodec,
    rate_scale_pct: u8,
    in_flight_settle: bool,
    refinement: StaticRefinement,
    delivery: MediaDelivery<DisplayObservation>,
    compositor: Compositor,
}

impl MonitorMedia {
    fn start_capture(
        device: &Arc<Device>,
        target: &DisplayObservation,
        wake: (u32, u32),
    ) -> Result<Capture> {
        Capture::start_with_device(
            device.clone(),
            Target::Monitor(target.monitor),
            Options {
                cursor: false,
                max_fps: monitor_wgc_max_fps(target.monitor),
                ..Default::default()
            },
            move || native::wake_thread(wake.0, wake.1),
        )
        .map_err(|error| {
            capture_failure(
                error.into(),
                observe_target(target).map(|current| current == *target),
            )
        })
    }

    pub fn new(
        identity: &Attachment,
        revision: u64,
        spec: &MonitorSpec,
        target: DisplayObservation,
        device: Arc<Device>,
        wake: (u32, u32),
        paused: bool,
    ) -> Result<Self> {
        if !spec.matches_native(&target) || target != observe_target(&target)? {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        spec.mapping()?;
        let capture = (!paused)
            .then(|| Self::start_capture(&device, &target, wake))
            .transpose()?;
        Ok(Self {
            attachment: identity.id,
            revision,
            spec: spec.clone(),
            target,
            capture,
            paused,
            device: device.clone(),
            wake,
            bound: None,
            wgc_frames: 0,
            encoded_frames: 0,
            video_codec: anyremote_session::media::VideoCodec::H264,
            rate_scale_pct: 100,
            in_flight_settle: false,
            refinement: StaticRefinement::default(),
            delivery: MediaDelivery::new(identity.id)?,
            compositor: Compositor::new(device)?,
        })
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused == paused {
            return Ok(());
        }
        if paused {
            // Stop WGC capture and clear bound pixels/refinement immediately
            // (0 FPS / 0 GPU capture) while keeping `MediaDelivery` active so
            // any single in-flight encode drains its wire credit cleanly and
            // its one-shot `Cancellation` remains intact for resume.
            self.paused = true;
            self.capture = None;
            self.bound = None;
            self.in_flight_settle = false;
            self.refinement.cancel();
            return Ok(());
        }
        let current = observe_target(&self.target)?;
        if !self.spec.matches_native(&current) || current != self.target {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        let capture = Self::start_capture(&self.device, &self.target, self.wake)?;
        self.capture = Some(capture);
        self.paused = false;
        self.delivery.request_keyframe();
        Ok(())
    }

    pub fn observe(&mut self, revision: u64, spec: &MonitorSpec) -> Result<()> {
        if self.spec != *spec {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        if !self.paused && self.target != observe_target(&self.target)? {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        if self.revision != revision {
            self.revision = revision;
            if !self.paused {
                self.delivery.dirty(true);
            }
        }
        Ok(())
    }

    pub fn request_keyframe(&mut self) {
        self.delivery.request_keyframe();
    }

    pub fn refresh_frame(&mut self) {
        if !self.paused {
            self.delivery.dirty(true);
        }
    }

    pub fn set_bitrate_scale(&mut self, scale_pct: u8) {
        let next = scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
        let recovered = next > self.rate_scale_pct && self.encoded_frames > 0;
        self.rate_scale_pct = next;
        self.delivery
            .set_max_in_flight(crate::media_delivery::in_flight_limit(
                VideoTier::Active,
                self.rate_scale_pct,
            ));
        if recovered && !self.paused {
            self.refinement.arm(VideoTier::Active, Instant::now());
        }
    }

    pub fn set_video_codec(&mut self, codec: anyremote_session::media::VideoCodec) {
        if self.video_codec != codec {
            self.video_codec = codec;
            self.delivery.request_keyframe();
        }
    }
    pub fn diagnostic_summary(&self) -> String {
        format!(
            "kind=monitor att={} rev={} paused={} bound={} wgc={} enc_ok={} {}",
            self.attachment,
            self.revision,
            self.paused,
            self.bound.is_some(),
            self.wgc_frames,
            self.encoded_frames,
            self.delivery.summary(),
        )
    }
    pub fn sent(&mut self, delivered: bool) {
        self.delivery.sent(delivered);
    }
    pub fn discard_completion(&mut self, completion: Completion) {
        self.in_flight_settle = false;
        self.delivery.discard_completion(completion);
    }

    pub fn pending_wait_ms(&self) -> Option<u32> {
        if self.paused {
            return None;
        }
        self.refinement
            .wait_ms(VideoTier::Active, self.delivery.idle(), Instant::now())
    }

    pub fn poll(&mut self, worker: &EncoderWorker) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let Some(capture) = self.capture.as_mut() else {
            return Ok(());
        };
        let before = observe_target(&self.target)?;
        let frame = capture.try_frame().map_err(|error| {
            capture_failure(
                error.into(),
                observe_target(&self.target).map(|current| current == before),
            )
        })?;
        let mut motion_dirty = false;
        if let Some(frame) = frame {
            self.wgc_frames = self.wgc_frames.saturating_add(1);
            let after = observe_target(&self.target)?;
            // A WGC frame can lag a topology resize; never label it with the
            // new physical desktop coordinates even if capture stays alive.
            if before == after
                && self.spec.matches_native(&after)
                && self.spec.mapping()?.validate(frame.size()).is_ok()
            {
                self.bound = Some(Bound {
                    snapshot: after,
                    image: frame.image().clone(),
                    captured: frame.timestamp_100ns(),
                });
                motion_dirty = true;
                self.delivery.dirty(true);
            }
        }
        if motion_dirty {
            self.refinement.on_motion();
        }
        let mut idle_settle = false;
        if !self.delivery.ready()
            && self
                .refinement
                .take_due(VideoTier::Active, self.delivery.idle(), Instant::now())
        {
            self.delivery.dirty(true);
            idle_settle = true;
        }
        if !self.delivery.ready() {
            return Ok(());
        }
        let Some(bound) = &self.bound else {
            return Ok(());
        };
        if bound.snapshot != observe_target(&self.target)? {
            return Ok(());
        }
        // compose's single-layer fast path retains the GPU image and enforces
        // the same dimensions/device limits as window-family composition.
        let (image, _) = self.compositor.compose(&[(
            bound.image.clone(),
            [bound.snapshot.bounds.left, bound.snapshot.bounds.top],
        )])?;
        let captured = if idle_settle {
            bound
                .captured
                .saturating_add(self.refinement.timestamp_advance_100ns())
        } else {
            bound.captured
        };
        self.in_flight_settle = idle_settle;
        let submit = self.delivery.submit(
            worker,
            image,
            Picture {
                revision: self.revision,
                snapshot: bound.snapshot.clone(),
                mapping: self.spec.mapping()?,
                captured,
            },
            EncodeParams {
                preserve_alpha: false,
                idle_settle,
                high_quality_background: false,
                video_tier: VideoTier::Active,
                video_codec: self.video_codec,
                rate_scale_pct: self.rate_scale_pct,
            },
        );
        if submit.is_err() {
            self.in_flight_settle = false;
        }
        submit
    }

    pub fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        let was_settle = std::mem::replace(&mut self.in_flight_settle, false);
        let target = &self.target;
        let result = self
            .delivery
            .complete(completion, self.revision, |snapshot| {
                Ok(*snapshot == observe_target(target)?)
            })?;
        if let Some((_, frame)) = &result {
            self.encoded_frames = self.encoded_frames.saturating_add(1);
            if !self.paused {
                let now = Instant::now();
                if was_settle {
                    self.refinement
                        .on_settle_completed(VideoTier::Active, frame.h264.len(), now);
                } else {
                    self.refinement.arm(VideoTier::Active, now);
                }
            }
        }
        Ok(result)
    }
}

fn observe_target(target: &DisplayObservation) -> Result<DisplayObservation> {
    // Native facts can detect geometry/handle changes, not an equal-geometry
    // ABA. Only the parent's event-driven TrackedDisplay grants a lifetime;
    // DesktopStream checks it again before publishing every returned frame.
    // No display notice HWND is added to this WGC thread, avoiding another
    // synchronous broadcast recipient when capture close stalls. This does not
    // assert that Windows' internal WGC implementation creates no helper HWNDs.
    observe_capture_displays()?
        .into_iter()
        .find(|observed| {
            observed.monitor == target.monitor && observed.device_name == target.device_name
        })
        .ok_or_else(|| anyremote_windows_control::Error::StateChanged.into())
}

pub(crate) fn observe_capture_displays() -> Result<Vec<DisplayObservation>> {
    display_observation_result(observe_displays())
}

fn display_observation_result(
    result: std::result::Result<Vec<DisplayObservation>, anyremote_windows_control::Error>,
) -> Result<Vec<DisplayObservation>> {
    // Native handles can disappear between enumeration and reading their facts.
    // The parent owns topology authority: retire this scene instead of poisoning
    // the shared media worker. Keep the original native/geometry diagnostic in
    // the error chain; codec and packet errors do not pass this boundary.
    result
        .context(anyremote_windows_control::Error::StateChanged)
        .context("observe capture display topology")
}

fn capture_failure(error: anyhow::Error, current: Result<bool>) -> anyhow::Error {
    // A monitor can disappear after preflight but before WGC creates/reads it.
    // Only an observed topology failure/change makes this a source invalidation;
    // a capture/device failure against unchanged native facts stays terminal.
    match current {
        Ok(true) => error,
        Ok(false) => error.context(anyremote_windows_control::Error::StateChanged),
        Err(observation) => error
            .context(format!("capture display recheck: {observation:#}"))
            .context(anyremote_windows_control::Error::StateChanged),
    }
}

impl Drop for MonitorMedia {
    fn drop(&mut self) {
        self.delivery.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_windows_control::Error;

    #[test]
    fn display_query_failures_invalidate_scene_and_preserve_their_diagnostics() {
        for original in [
            Error::Native {
                operation: "read display geometry",
                source: windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x80004005_u32 as i32,
                )),
            },
            Error::InvalidTarget("empty monitor bounds"),
        ] {
            let diagnostic = original.to_string();
            let error = display_observation_result(Err(original)).unwrap_err();
            assert!(matches!(
                error.downcast_ref::<Error>(),
                Some(Error::StateChanged)
            ));
            assert!(format!("{error:#}").contains(&diagnostic));
        }
        assert!(
            display_observation_result(Ok(Vec::new()))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn capture_failure_is_recoverable_only_when_topology_cannot_be_reconfirmed() {
        for current in [
            Ok(true),
            Ok(false),
            Err(anyhow::anyhow!("monitor disappeared during recheck")),
        ] {
            let unchanged = matches!(current, Ok(true));
            let error = capture_failure(
                std::io::Error::other("original capture failure").into(),
                current,
            );
            assert!(error.downcast_ref::<std::io::Error>().is_some());
            assert_eq!(
                matches!(error.downcast_ref::<Error>(), Some(Error::StateChanged)),
                !unchanged
            );
            assert!(format!("{error:#}").contains("original capture failure"));
        }
    }
}
