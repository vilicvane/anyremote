//! GUI-thread video resources. No session mutation or network writes occur here.
use crate::{
    frame_queue::FrameQueue,
    presenter::Presenter,
    viewer::{self, Viewer},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_capture::{Capture, Options as CaptureOptions, Target};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, Decoder, DecoderOptions, EncodedFrame, FrameTiming,
    StreamDescription, Wait,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct VideoUpdate {
    pub events: Vec<Value>,
    pub keyframe: bool,
    pub presented: bool,
}
struct Sample {
    id: u64,
    points: Vec<[u32; 2]>,
    header: VideoHeader,
    capture: Capture,
    deadline: Instant,
}
pub(crate) struct VideoView {
    decoder: Decoder,
    decoder_options: DecoderOptions,
    cancellation: Cancellation,
    presenter: Option<Presenter>,
    image: Option<Image>,
    header: Option<VideoHeader>,
    sample: Option<Sample>,
    device: Arc<Device>,
    frames: Arc<Mutex<FrameQueue>>,
    recovery_requested: Option<u64>,
    rendered: u64,
    update: VideoUpdate,
}
impl VideoView {
    pub fn new(
        device: Arc<Device>,
        decoder_options: DecoderOptions,
        frames: Arc<Mutex<FrameQueue>>,
    ) -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new(device.clone(), decoder_options.clone())?,
            decoder_options,
            cancellation: Cancellation::new()?,
            presenter: None,
            image: None,
            header: None,
            sample: None,
            device,
            frames,
            recovery_requested: None,
            rendered: 0,
            update: VideoUpdate::default(),
        })
    }
    pub fn header(&self) -> Option<&VideoHeader> {
        self.header.as_ref()
    }
    pub fn rendered(&self) -> u64 {
        self.rendered
    }
    pub fn sample_id(&self) -> Option<u64> {
        self.sample.as_ref().map(|s| s.id)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.sample.as_ref().map(|s| s.deadline)
    }
    pub fn has_sample(&self) -> bool {
        self.sample.is_some()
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
            self.record_error(sample.id, code, reason);
        }
    }
    pub fn clear(&mut self, clear_queue: bool) -> Result<()> {
        self.cancel_sample(
            "attachment_changed",
            "pixel sample cancelled by window transition",
        );
        self.header = None;
        self.image = None;
        self.presenter = None;
        self.decoder = Decoder::new(self.device.clone(), self.decoder_options.clone())?;
        self.recovery_requested = None;
        if clear_queue {
            self.frames.lock().expect("frame queue poisoned").clear();
        }
        Ok(())
    }
    pub fn tick(
        &mut self,
        attachment: Option<&anyremote_session::Attachment>,
        viewer: &Viewer,
    ) -> Result<VideoUpdate> {
        if let Some(attachment) = attachment {
            self.frame(attachment, viewer)?;
        }
        let sample_id = self.sample_id();
        if let Err(error) = self.poll_sample(viewer) {
            self.sample = None;
            self.record_error(
                sample_id.unwrap_or(0),
                "viewer_capture",
                format!("{error:#}"),
            );
        }
        Ok(self.take_update())
    }
    fn recover(&mut self) -> Result<()> {
        self.frames.lock().expect("frame queue poisoned").recover();
        let revision = self
            .frames
            .lock()
            .expect("frame queue poisoned")
            .recovery_revision();
        self.request_recovery(revision)
    }

    fn request_recovery(&mut self, revision: u64) -> Result<()> {
        if self.recovery_requested != Some(revision) {
            self.recovery_requested = Some(revision);
            self.update.keyframe = true;
        }
        Ok(())
    }

    fn frame(&mut self, attachment: &anyremote_session::Attachment, viewer: &Viewer) -> Result<()> {
        // Keep the displayed image stable until its compositor sample is captured.
        // Also retain initial media until the independently delivered attach reply.
        if self.sample.is_some() {
            return Ok(());
        }
        let notice = self.frames.lock().expect("frame queue poisoned").notice();
        if let Some((dropped, waiting, revision)) = notice {
            self.record(
                json!({"event":"queue","dropped":dropped,"waiting_keyframe":waiting,"capacity":3}),
            )?;
            if waiting {
                self.request_recovery(revision)?;
            }
        }
        let queued = self.frames.lock().expect("frame queue poisoned").pop();
        let Some(queued) = queued else {
            return Ok(());
        };
        let frame = queued.frame;
        if frame.header.attachment != attachment.id
            || !frame.header.mapping.matches_target(attachment.target)
        {
            return Ok(());
        }
        let header = frame.header;
        let h264_bytes = frame.h264.len();
        let alpha_bytes = frame.alpha.as_ref().map_or(0, Vec::len);
        let packet = EncodedFrame::from_parts(
            StreamDescription {
                stream_id: header.stream_id,
                generation: header.generation,
                size: header.size,
            },
            header.sequence,
            FrameTiming {
                timestamp_100ns: header.timestamp_100ns,
                duration_100ns: header.duration_100ns,
            },
            header.frame_rate,
            frame.h264,
            frame.alpha.map_or(AlphaPlane::Opaque, AlphaPlane::Full),
        )?;
        if queued.reset_decoder {
            self.decoder.reset();
        }
        let start = Instant::now();
        let decoded = match self.decoder.decode(
            &packet,
            Wait {
                deadline: Instant::now() + Duration::from_secs(2),
                cancellation: &self.cancellation,
            },
        ) {
            Ok(decoded) => decoded,
            Err(error) => {
                self.record_error(0, "decode", error);
                self.recover()?;
                return Ok(());
            }
        };
        let decode_us = start.elapsed().as_micros();
        let present_start = Instant::now();
        if self.presenter.is_none() {
            self.presenter = Some(Presenter::new(
                self.device.clone(),
                viewer.surface_hwnd(),
                header.size,
            )?);
        }
        self.presenter
            .as_mut()
            .expect("presenter initialized")
            .present(decoded.image())?;
        self.update.presented = true;
        self.image = Some(decoded.image().clone());
        self.header = Some(header.clone());
        self.rendered += 1;
        if header.keyframe {
            self.recovery_requested = None;
        }
        if self.rendered == 1 || header.keyframe || self.rendered.is_multiple_of(60) {
            let (queued, dropped) = {
                let queue = self.frames.lock().expect("frame queue poisoned");
                (queue.len(), queue.dropped())
            };
            self.record(
                json!({"event":"frame","attachment":header.attachment,"mapping":header.mapping,"generation":header.generation,"sequence":header.sequence,"mapping_id":header.mapping_id,"size":header.size,"timing":{"timestamp_100ns":header.timestamp_100ns,"capture_timestamp_100ns":header.capture_timestamp_100ns,"duration_100ns":header.duration_100ns},"presented":true,"decode_us":decode_us,"present_us":present_start.elapsed().as_micros(),"h264_bytes":h264_bytes,"alpha_bytes":alpha_bytes,"queued":queued,"dropped":dropped}),
            )?;
        }
        Ok(())
    }

    pub fn sample_decoded(&mut self, id: u64, points: &[[u32; 2]]) -> Result<()> {
        let image = self.image.as_ref().context("no decoded image")?;
        let pixels = image.readback()?;
        let samples = sample_pixels(&pixels, image.size(), points)?;
        self.record(
            json!({"event":"sample","id":id,"source":"decoded","header":self.header,"size":image.size(),"points":samples}),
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
            self.record_error(
                id,
                "capture_timeout",
                "viewer capture produced no frame within 5 seconds",
            );
        }
        Ok(())
    }
}
impl Drop for VideoView {
    fn drop(&mut self) {
        let _ = self.cancellation.cancel();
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
