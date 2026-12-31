//! GUI-thread video resources. No session mutation or network writes occur here.
use crate::{
    decode_worker::{DecodeWorker, Decoded},
    frame_queue::FrameQueue,
    presenter::{PresentOutcome, Presenters},
    viewer::{self, Viewer},
    viewport_state::Presentation,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_capture::{Capture, Options as CaptureOptions, Target};
use anyremote_windows_graphics::{ColorConverter, Device, Image, PixelFormat};
use anyremote_windows_video::DecoderOptions;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HANDLE;

/// Re-request a recovery IDR if `FrameQueue` is still waiting for a keyframe
/// after a previous request went unanswered (for example when an IDR stream was
/// lost or the window remained static after a focus switch).
const KEYFRAME_RETRY_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub(crate) struct VideoUpdate {
    pub events: Vec<Value>,
    pub keyframe: Option<u64>,
    pub presented: bool,
    pub decode_failed: bool,
    pub hevc_decode_failed: bool,
}
struct Sample {
    id: u64,
    points: Vec<[u32; 2]>,
    header: VideoHeader,
    capture: Capture,
    deadline: Instant,
}
pub(crate) struct VideoView {
    decoder: DecodeWorker,
    latest: Option<Decoded>,
    presenters: Presenters,
    image: Option<Image>,
    header: Option<VideoHeader>,
    sample: Option<Sample>,
    device: Arc<Device>,
    frames: Arc<Mutex<FrameQueue>>,
    source_capturable: bool,
    recovery_requested: Option<(u64, Instant)>,
    rendered: u64,
    last_present: Option<Instant>,
    stats_window_start: Option<Instant>,
    stats_frames: u64,
    stats_decode_us_sum: u128,
    stats_decode_us_max: u128,
    stats_present_us_max: u128,
    stats_draw_us_max: u128,
    stats_flip_us_max: u128,
    stats_present_busy: u64,
    stats_gap_ms_max: u64,
    stats_bytes_sum: u64,
    present_deferred: bool,
    present_retry_at: Option<Instant>,
    update: VideoUpdate,
}
impl VideoView {
    pub fn new(
        device: Arc<Device>,
        decoder_options: DecoderOptions,
        frames: Arc<Mutex<FrameQueue>>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Ok(Self {
            decoder: DecodeWorker::new_with_queue(
                device.clone(),
                decoder_options,
                Some(frames.clone()),
                wake,
            )?,
            latest: None,
            presenters: Presenters::default(),
            image: None,
            header: None,
            sample: None,
            device,
            frames,
            source_capturable: true,
            recovery_requested: None,
            rendered: 0,
            last_present: None,
            stats_window_start: None,
            stats_frames: 0,
            stats_decode_us_sum: 0,
            stats_decode_us_max: 0,
            stats_present_us_max: 0,
            stats_draw_us_max: 0,
            stats_flip_us_max: 0,
            stats_present_busy: 0,
            stats_gap_ms_max: 0,
            stats_bytes_sum: 0,
            present_deferred: false,
            present_retry_at: None,
            update: VideoUpdate::default(),
        })
    }
    pub fn decode_trigger(&self) -> Arc<dyn Fn() + Send + Sync> {
        self.decoder.trigger()
    }
    pub fn bind_route(&self, attachment: u64, target: anyremote_session::ViewTarget) {
        self.decoder.set_route(attachment, target);
    }
    pub fn header(&self) -> Option<&VideoHeader> {
        self.header.as_ref()
    }
    #[cfg(test)]
    pub fn set_test_header(&mut self, header: VideoHeader) {
        self.header = Some(header);
    }
    pub fn rendered(&self) -> u64 {
        self.rendered
    }
    pub fn ms_since_present(&self) -> Option<u64> {
        self.last_present
            .map(|since| since.elapsed().as_millis() as u64)
    }
    pub fn decode_busy_ms(&self) -> Option<u64> {
        self.decoder.busy_ms()
    }
    pub fn summary(&self, attachment: Option<u64>) -> String {
        let (qlen, dropped, wait_idr) = {
            let queue = self.frames.lock().expect("frame queue poisoned");
            (queue.len(), queue.dropped(), queue.waiting_keyframe())
        };
        let p_idle = self
            .ms_since_present()
            .map_or_else(|| "none".to_owned(), |ms| format!("{ms}ms"));
        let dec = self
            .decode_busy_ms()
            .map_or_else(|| "-".to_owned(), |ms| format!("{ms}ms"));
        let map = self.header.as_ref().map_or(0, |h| h.mapping_id);
        let held = usize::from(self.latest.is_some());
        format!(
            "att={attachment:?} ren={} map={map} p_idle={p_idle} q={qlen} held={held} drop={dropped} wait_idr={wait_idr} dec={dec}",
            self.rendered,
        )
    }
    pub fn sample_id(&self) -> Option<u64> {
        self.sample.as_ref().map(|s| s.id)
    }
    pub fn set_source_capturable(&mut self, capturable: bool) {
        self.source_capturable = capturable;
        if !capturable {
            self.recovery_requested = None;
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        let retry = self
            .source_capturable
            .then_some(self.recovery_requested)
            .flatten()
            .and_then(|(_, requested_at)| {
                self.frames
                    .lock()
                    .expect("frame queue poisoned")
                    .waiting_keyframe()
                    .then_some(requested_at + KEYFRAME_RETRY_INTERVAL)
            });
        [
            self.sample.as_ref().map(|s| s.deadline),
            retry,
            self.present_retry_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }
    pub fn waitable_present_handles(&self, out: &mut Vec<HANDLE>) {
        if self.present_deferred && self.latest.is_some() {
            self.presenters.waitable_handles(out);
        }
    }
    pub fn mark_present_waitable_signaled(&mut self, handle: HANDLE) -> bool {
        self.presenters.mark_waitable_signaled(handle)
    }
    pub fn mark_keyframe_requested(&mut self, revision: u64) {
        self.recovery_requested = Some((revision, Instant::now()));
    }
    pub fn can_submit(&self) -> bool {
        if self.sample.is_some() {
            return false;
        }
        if self.decoder.has_result() {
            return true;
        }
        !self.decoder.is_routed() && self.decoder.available()
    }
    pub fn has_decoded_result(&self) -> bool {
        self.sample.is_none() && self.decoder.has_result()
    }
    pub fn take_update(&mut self) -> VideoUpdate {
        std::mem::take(&mut self.update)
    }
    fn record(&mut self, event: Value) -> Result<()> {
        self.update.events.push(event);
        Ok(())
    }
    fn record_error(&mut self, id: u64, code: &str, error: impl std::fmt::Display) {
        self.update
            .events
            .push(json!({"event":"error","id":id,"code":code,"message":error.to_string()}));
    }
    pub fn cancel_sample(&mut self, code: &str, reason: impl std::fmt::Display) {
        if let Some(sample) = self.sample.take() {
            self.decoder.set_paused(false);
            self.record_error(sample.id, code, reason);
        }
    }
    pub fn suspend(&mut self) -> Result<()> {
        self.cancel_sample(
            "desktop_suspended",
            "pixel sample cancelled by temporary desktop switch",
        );
        self.header = None;
        self.image = None;
        self.latest = None;
        self.decoder.clear()?;
        self.source_capturable = true;
        self.recovery_requested = None;
        self.last_present = None;
        self.stats_window_start = None;
        self.stats_frames = 0;
        self.stats_decode_us_sum = 0;
        self.stats_decode_us_max = 0;
        self.stats_present_us_max = 0;
        self.stats_draw_us_max = 0;
        self.stats_flip_us_max = 0;
        self.stats_present_busy = 0;
        self.stats_gap_ms_max = 0;
        self.stats_bytes_sum = 0;
        self.present_deferred = false;
        self.present_retry_at = None;
        self.frames.lock().expect("frame queue poisoned").clear();
        Ok(())
    }

    pub fn clear(&mut self, clear_queue: bool) -> Result<()> {
        self.cancel_sample(
            "attachment_changed",
            "pixel sample cancelled by window transition",
        );
        self.header = None;
        self.image = None;
        self.latest = None;
        self.presenters = Presenters::default();
        self.decoder.clear()?;
        self.source_capturable = true;
        self.recovery_requested = None;
        self.last_present = None;
        self.stats_window_start = None;
        self.stats_frames = 0;
        self.stats_decode_us_sum = 0;
        self.stats_decode_us_max = 0;
        self.stats_present_us_max = 0;
        self.stats_draw_us_max = 0;
        self.stats_flip_us_max = 0;
        self.stats_present_busy = 0;
        self.stats_gap_ms_max = 0;
        self.stats_bytes_sum = 0;
        self.present_deferred = false;
        self.present_retry_at = None;
        if clear_queue {
            self.frames.lock().expect("frame queue poisoned").clear();
        }
        Ok(())
    }
    pub fn tick(
        &mut self,
        attachment: Option<&anyremote_session::Attachment>,
        viewer: &Viewer,
        presentation: Presentation,
    ) -> Result<VideoUpdate> {
        if let Some(attachment) = attachment {
            self.frame(attachment, viewer, presentation)?;
        }
        let sample_id = self.sample_id();
        if let Err(error) = self.poll_sample(viewer) {
            self.sample = None;
            self.decoder.set_paused(false);
            self.record_error(
                sample_id.unwrap_or(0),
                "viewer_capture",
                format!("{error:#}"),
            );
        }
        Ok(self.take_update())
    }
    fn recover_from_decode_error(&mut self) {
        let revision = {
            let mut queue = self.frames.lock().expect("frame queue poisoned");
            queue.recover_from_decode_error()
        };
        match revision {
            Some(revision) => self.request_recovery(revision),
            None => self.decoder.wake_routed(),
        }
    }

    fn request_recovery(&mut self, revision: u64) {
        if !self.source_capturable {
            return;
        }
        let should_request = match self.recovery_requested {
            None => true,
            Some((requested, requested_at)) => {
                requested != revision || requested_at.elapsed() >= KEYFRAME_RETRY_INTERVAL
            }
        };
        if should_request {
            self.update.keyframe = Some(revision);
        }
    }

    fn frame(
        &mut self,
        attachment: &anyremote_session::Attachment,
        viewer: &Viewer,
        presentation: Presentation,
    ) -> Result<()> {
        // Keep the displayed image stable until its compositor sample is captured.
        // Also retain initial media until the independently delivered attach reply.
        if self.sample.is_some() {
            return Ok(());
        }
        self.decoder.set_route(attachment.id, attachment.target);
        let (notice, waiting_now, revision_now) = {
            let mut queue = self.frames.lock().expect("frame queue poisoned");
            (
                queue.notice(),
                queue.waiting_keyframe(),
                queue.recovery_revision(),
            )
        };
        if let Some((dropped, waiting, _revision)) = notice {
            if waiting {
                crate::log_diagnostic(&format!(
                    "video frame queue waiting keyframe: attachment={} dropped={dropped}",
                    attachment.id
                ));
            }
            self.record(
                json!({"event":"queue","dropped":dropped,"waiting_keyframe":waiting,"capacity":5}),
            )?;
        }
        if waiting_now {
            self.request_recovery(revision_now);
        }
        if let Some(result) = self.decoder.take()? {
            match result {
                Ok(decoded)
                    if decoded.header.attachment == attachment.id
                        && decoded.header.mapping.matches_target(attachment.target) =>
                {
                    self.latest = Some(decoded);
                }
                Ok(_) => {}
                Err(error) => {
                    let is_hevc = error
                        .downcast_ref::<crate::decode_worker::HevcDecodeError>()
                        .is_some();
                    crate::log_diagnostic(&format!(
                        "video decode error: attachment={} hevc={is_hevc} err={error:#}",
                        attachment.id
                    ));
                    self.update.decode_failed = true;
                    self.update.hevc_decode_failed |= is_hevc;
                    self.record_error(0, "decode", error);
                    self.recover_from_decode_error();
                }
            }
        }
        if let Some(decoded) = presentation.take_ready(&mut self.latest, |frame| &frame.header) {
            self.present(decoded, viewer)?;
        }
        if !self.decoder.is_routed() && self.decoder.available() {
            let batch = self
                .frames
                .lock()
                .expect("frame queue poisoned")
                .drain_matching(attachment.id, attachment.target);
            if !batch.is_empty() {
                self.decoder.submit_batch(batch)?;
            }
        }
        Ok(())
    }

    fn present(&mut self, decoded: Decoded, viewer: &Viewer) -> Result<()> {
        let present_start = Instant::now();
        let timings = match self
            .presenters
            .present(viewer, &decoded.header, &decoded.image)?
        {
            PresentOutcome::Presented(timings) => timings,
            PresentOutcome::Busy { waitable } => {
                // Swapchain is still draining its previous DWM flip; keep this
                // decoded frame so a newer decoded frame can supersede it and
                // retry event-driven as soon as DWM releases a backbuffer.
                self.latest = Some(decoded);
                self.present_deferred = true;
                self.stats_present_busy += 1;
                self.present_retry_at = Some(
                    Instant::now()
                        + if waitable {
                            Duration::from_millis(16)
                        } else {
                            Duration::from_millis(2)
                        },
                );
                return Ok(());
            }
        };
        let present_us = present_start.elapsed().as_micros();
        self.present_deferred = false;
        self.present_retry_at = None;
        let Decoded {
            header,
            image,
            decode_us,
            h264_bytes,
            alpha_bytes,
        } = decoded;
        let now = Instant::now();
        if let Some(prev) = self.last_present {
            let gap_ms = now.saturating_duration_since(prev).as_millis() as u64;
            if gap_ms < 500 {
                self.stats_gap_ms_max = self.stats_gap_ms_max.max(gap_ms);
            }
        }
        self.update.presented = true;
        self.image = Some(image);
        self.header = Some(header.clone());
        self.rendered += 1;
        self.last_present = Some(now);
        let window_start = *self.stats_window_start.get_or_insert(now);
        self.stats_frames += 1;
        self.stats_decode_us_sum += decode_us;
        self.stats_decode_us_max = self.stats_decode_us_max.max(decode_us);
        self.stats_present_us_max = self.stats_present_us_max.max(present_us);
        self.stats_draw_us_max = self.stats_draw_us_max.max(timings.draw_us);
        self.stats_flip_us_max = self.stats_flip_us_max.max(timings.flip_us);
        self.stats_bytes_sum += (h264_bytes + alpha_bytes) as u64;
        let window_elapsed = now.saturating_duration_since(window_start);
        if window_elapsed >= Duration::from_secs(10) && self.stats_frames > 0 {
            let secs = window_elapsed.as_secs_f64().max(0.001);
            let fps = self.stats_frames as f64 / secs;
            let avg_dec_ms = (self.stats_decode_us_sum as f64 / self.stats_frames as f64) / 1000.0;
            let max_dec_ms = self.stats_decode_us_max as f64 / 1000.0;
            let max_pres_ms = self.stats_present_us_max as f64 / 1000.0;
            let max_draw_ms = self.stats_draw_us_max as f64 / 1000.0;
            let max_flip_ms = self.stats_flip_us_max as f64 / 1000.0;
            let avg_kb = (self.stats_bytes_sum as f64 / self.stats_frames as f64) / 1024.0;
            let (queued, dropped) = {
                let queue = self.frames.lock().expect("frame queue poisoned");
                (queue.len(), queue.dropped())
            };
            crate::log_diagnostic(&format!(
                "client_stream_stats att={} size={}x{} win={secs:.1}s frames={} fps={fps:.1} dec_avg={avg_dec_ms:.2}ms dec_max={max_dec_ms:.2}ms pres_max={max_pres_ms:.2}ms (draw={max_draw_ms:.2}ms flip={max_flip_ms:.2}ms busy={}) gap_max={}ms avg_kb={avg_kb:.1} q={queued} drop={dropped}",
                header.attachment,
                header.size[0],
                header.size[1],
                self.stats_frames,
                self.stats_present_busy,
                self.stats_gap_ms_max
            ));
            self.stats_window_start = Some(now);
            self.stats_frames = 0;
            self.stats_decode_us_sum = 0;
            self.stats_decode_us_max = 0;
            self.stats_present_us_max = 0;
            self.stats_draw_us_max = 0;
            self.stats_flip_us_max = 0;
            self.stats_present_busy = 0;
            self.stats_gap_ms_max = 0;
            self.stats_bytes_sum = 0;
        }
        if header.keyframe {
            self.recovery_requested = None;
        }
        if self.rendered == 1 || header.keyframe || self.rendered.is_multiple_of(60) {
            let (queued, dropped) = {
                let queue = self.frames.lock().expect("frame queue poisoned");
                (queue.len(), queue.dropped())
            };
            self.record(
                json!({"event":"frame","attachment":header.attachment,"mapping":header.mapping,"generation":header.generation,"sequence":header.sequence,"mapping_id":header.mapping_id,"size":header.size,"timing":{"timestamp_100ns":header.timestamp_100ns,"capture_timestamp_100ns":header.capture_timestamp_100ns,"duration_100ns":header.duration_100ns},"presented":true,"decode_us":decode_us,"present_us":present_us,"h264_bytes":h264_bytes,"alpha_bytes":alpha_bytes,"queued":queued,"dropped":dropped}),
            )?;
        }
        Ok(())
    }

    pub fn sample_decoded(&mut self, id: u64, points: &[[u32; 2]]) -> Result<()> {
        let image = self.image.as_ref().context("no decoded image")?;
        let header = self.header.as_ref().context("no decoded header")?;
        let bgra = if image.format() == PixelFormat::Nv12 {
            ColorConverter::new(self.device.clone())?
                .to_bgra(image)?
                .crop([0, 0], header.size)?
        } else {
            image.clone()
        };
        let pixels = bgra.readback()?;
        let samples = sample_pixels(&pixels, bgra.size(), points)?;
        self.record(
            json!({"event":"sample","id":id,"source":"decoded","header":self.header,"size":bgra.size(),"points":samples}),
        )
    }

    pub fn start_sample(
        &mut self,
        id: u64,
        points: Vec<[u32; 2]>,
        viewer: &Viewer,
        thread_id: u32,
    ) -> Result<()> {
        ensure!(
            self.sample.is_none(),
            "a presented sample is already pending"
        );
        let header = self.header.clone().context("no displayed image")?;
        ensure!(
            !points.is_empty() && points.len() <= 64,
            "sample requires 1..=64 points"
        );
        ensure!(
            points
                .iter()
                .all(|p| p[0] < header.size[0] && p[1] < header.size[1]),
            "sample outside displayed image"
        );
        let capture = Capture::start_with_device(
            self.device.clone(),
            Target::Window(viewer.hwnd()),
            CaptureOptions::default(),
            move || viewer::wake(thread_id),
        )?;
        self.decoder.set_paused(true);
        self.sample = Some(Sample {
            id,
            points,
            header,
            capture,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        Ok(())
    }

    pub fn poll_sample(&mut self, viewer: &Viewer) -> Result<()> {
        let Some(sample) = self.sample.as_mut() else {
            return Ok(());
        };
        let frame = sample.capture.try_frame()?;
        if let Some(frame) = frame {
            let sample = self.sample.take().expect("sample exists");
            self.decoder.set_paused(false);
            let pixels = frame.image().readback()?;
            let client = viewer.size()?;
            let origin = viewer.capture_client_origin()?;
            let mut actual = Vec::with_capacity(sample.points.len());
            for point in &sample.points {
                let mut capture_point = [0u32; 2];
                for axis in 0..2 {
                    let local = ((2 * u64::from(point[axis]) + 1) * u64::from(client[axis])
                        / (2 * u64::from(sample.header.size[axis])))
                        as i32;
                    capture_point[axis] = u32::try_from(local + origin[axis])
                        .context("viewer client outside capture bounds")?;
                }
                actual.push(capture_point);
            }
            let samples = sample_pixels(&pixels, frame.image().size(), &actual)?;
            let mapped: Vec<_> = sample
                .points
                .iter()
                .zip(samples)
                .map(|(point, mut value)| {
                    value["capture_point"] = value["point"].take();
                    value["point"] = json!(point);
                    value
                })
                .collect();
            self.record(
                json!({"event":"sample","id":sample.id,"source":"presented","header":sample.header,"size":frame.image().size(),"client_size":client,"client_origin":origin,"points":mapped,"capture_timestamp_100ns":frame.timestamp_100ns()}),
            )?;
        } else if Instant::now() >= sample.deadline {
            let id = sample.id;
            self.sample = None;
            self.decoder.set_paused(false);
            self.record_error(
                id,
                "capture_timeout",
                "viewer capture produced no frame within 5 seconds",
            );
        }
        Ok(())
    }
}
fn sample_pixels(pixels: &[u8], size: [u32; 2], points: &[[u32; 2]]) -> Result<Vec<Value>> {
    ensure!(
        !points.is_empty() && points.len() <= 64,
        "sample requires 1..=64 points"
    );
    points
        .iter()
        .map(|point| {
            ensure!(
                point[0] < size[0] && point[1] < size[1],
                "sample point outside image"
            );
            let offset = (point[1] as usize * size[0] as usize + point[0] as usize) * 4;
            Ok(json!({"point":point,"bgra":&pixels[offset..offset+4]}))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_windows_graphics::DevicePolicy;

    #[test]
    fn uncapturable_source_suppresses_keyframe_retry_until_restored() {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let frames = Arc::new(Mutex::new(FrameQueue::new()));
        let mut view = VideoView::new(
            device,
            DecoderOptions::default(),
            frames.clone(),
            Arc::new(|| {}),
        )
        .unwrap();

        let rev = frames.lock().unwrap().recover_from_decode_error().unwrap();
        assert!(frames.lock().unwrap().waiting_keyframe());

        // Capturable source requests recovery and schedules a retry deadline.
        view.request_recovery(rev);
        assert_eq!(view.take_update().keyframe, Some(rev));
        view.mark_keyframe_requested(rev);
        assert!(view.deadline().is_some());

        // Minimized/hidden source suppresses retry timers and further requests.
        view.set_source_capturable(false);
        assert!(view.deadline().is_none());
        view.request_recovery(rev);
        assert_eq!(view.take_update().keyframe, None);

        // Restoring the source re-enables immediate recovery without waiting.
        view.set_source_capturable(true);
        view.request_recovery(rev);
        assert_eq!(view.take_update().keyframe, Some(rev));
    }
}
