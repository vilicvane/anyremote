//! Child-owned WGC monitor capture; topology authority remains in the parent.
use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker},
    media_delivery::{EncodeParams, MediaDelivery, Picture},
    media_ipc::{MonitorSpec, VideoTier},
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{Attachment, media::VideoFrame};
use anyremote_windows_capture::{Capture, Options, Target};
use anyremote_windows_control::{DisplayObservation, observe_displays};
use anyremote_windows_graphics::{Device, Image};
use std::sync::Arc;

struct Bound {
    snapshot: DisplayObservation,
    image: Image,
    captured: i64,
}

/// Active monitor WGC limit (`13.51 ms` minimum update interval) so 60 Hz,
/// 120 Hz (2 VBlanks), and 240 Hz (4 VBlanks) displays lock cleanly to 60.0 FPS
/// instead of skipping VBlanks when `10_000_000.div_ceil(60) = 166,667` exceeds
/// `166,666.67` under DWM phase jitter.
const MONITOR_WGC_MAX_FPS: u16 = 74;

pub(crate) struct MonitorMedia {
    attachment: u64,
    revision: u64,
    spec: MonitorSpec,
    target: DisplayObservation,
    capture: Capture,
    bound: Option<Bound>,
    wgc_frames: u64,
    encoded_frames: u64,
    video_codec: anyremote_session::media::VideoCodec,
    rate_scale_pct: u8,
    delivery: MediaDelivery<DisplayObservation>,
    compositor: Compositor,
}

impl MonitorMedia {
    pub fn new(
        identity: &Attachment,
        revision: u64,
        spec: &MonitorSpec,
        target: DisplayObservation,
        device: Arc<Device>,
        wake: (u32, u32),
    ) -> Result<Self> {
        if !spec.matches_native(&target) || target != observe_target(&target)? {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        spec.mapping()?;
        let capture = Capture::start_with_device(
            device.clone(),
            Target::Monitor(target.monitor),
            Options {
                cursor: true,
                max_fps: MONITOR_WGC_MAX_FPS,
                ..Default::default()
            },
            move || native::wake_thread(wake.0, wake.1),
        )
        .map_err(|error| {
            capture_failure(
                error.into(),
                observe_target(&target).map(|current| current == target),
            )
        })?;
        Ok(Self {
            attachment: identity.id,
            revision,
            spec: spec.clone(),
            target,
            capture,
            bound: None,
            wgc_frames: 0,
            encoded_frames: 0,
            video_codec: anyremote_session::media::VideoCodec::H264,
            rate_scale_pct: 100,
            delivery: MediaDelivery::new(identity.id)?,
            compositor: Compositor::new(device)?,
        })
    }

    pub fn observe(&mut self, revision: u64, spec: &MonitorSpec) -> Result<()> {
        if self.spec != *spec || self.target != observe_target(&self.target)? {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        if self.revision != revision {
            self.revision = revision;
            self.delivery.dirty(true);
        }
        Ok(())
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
            .set_max_in_flight(crate::media_delivery::in_flight_limit(
                VideoTier::Active,
                self.rate_scale_pct,
            ));
    }

    pub fn set_video_codec(&mut self, codec: anyremote_session::media::VideoCodec) {
        if self.video_codec != codec {
            self.video_codec = codec;
            self.delivery.request_keyframe();
        }
    }
    pub fn diagnostic_summary(&self) -> String {
        format!(
            "kind=monitor att={} rev={} bound={} wgc={} enc_ok={} {}",
            self.attachment,
            self.revision,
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
        self.delivery.discard_completion(completion);
    }

    pub fn poll(&mut self, worker: &EncoderWorker) -> Result<()> {
        let before = observe_target(&self.target)?;
        let frame = self.capture.try_frame().map_err(|error| {
            capture_failure(
                error.into(),
                observe_target(&self.target).map(|current| current == before),
            )
        })?;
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
                self.delivery.dirty(true);
            }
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
        self.delivery.submit(
            worker,
            image,
            Picture {
                revision: self.revision,
                snapshot: bound.snapshot.clone(),
                mapping: self.spec.mapping()?,
                captured: bound.captured,
            },
            EncodeParams {
                preserve_alpha: false,
                idle_settle: false,
                video_tier: VideoTier::Active,
                video_codec: self.video_codec,
                rate_scale_pct: self.rate_scale_pct,
            },
        )
    }

    pub fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        let target = &self.target;
        let result = self
            .delivery
            .complete(completion, self.revision, |snapshot| {
                Ok(*snapshot == observe_target(target)?)
            })?;
        if result.is_some() {
            self.encoded_frames = self.encoded_frames.saturating_add(1);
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
