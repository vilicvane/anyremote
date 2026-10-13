//! Capture, window binding, mapping lifetime and bounded video publication.
use crate::{
    encoder_worker::{Completion, EncoderWorker, Job},
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{
    Attachment, Geometry, ServerEvent,
    media::{VideoFrame, VideoHeader},
};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_control::{ClientPoint, TrackedWindow, WindowSnapshot};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{AlphaPlane, Cancellation};
use std::{collections::VecDeque, sync::Arc};

const MAP_HISTORY: usize = 64;

struct Mapping {
    id: u64,
    snapshot: WindowSnapshot,
    origin: [i32; 2],
}

#[derive(Clone)]
struct BoundFrame {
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

/// A transient observation failure must retain the newest candidate, including
/// for a static source which will not produce another frame to trigger recovery.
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

#[derive(Default)]
struct Delivery {
    dirty: bool,
    force_keyframe: bool,
    encoding: bool,
    sending: bool,
}
impl Delivery {
    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
        self.dirty = true;
    }
    fn ready(&self) -> bool {
        self.dirty && !self.encoding && !self.sending
    }
    fn submitted(&mut self) {
        self.dirty = false;
        self.force_keyframe = false;
        self.encoding = true;
    }
    fn encoded(&mut self, usable: bool) {
        self.encoding = false;
        self.sending = usable;
        if !usable {
            self.request_keyframe();
        }
    }
    fn sent(&mut self, delivered: bool) {
        self.sending = false;
        if !delivered {
            self.request_keyframe();
        }
    }
}

pub(crate) struct WindowStream {
    identity: Attachment,
    capture: Option<Capture>,
    binding: Binding<Candidate, BoundFrame>,
    pending: Option<BoundFrame>,
    cancellation: Cancellation,
    next_mapping: u64,
    mappings: VecDeque<Mapping>,
    delivery: Delivery,
    diagnostics: bool,
}

impl Drop for WindowStream {
    fn drop(&mut self) {
        self.trace("stream_drop_begin");
        let _ = self.cancellation.cancel();
        self.trace("capture_drop_begin");
        drop(self.capture.take());
        self.trace("capture_drop_end");
    }
}

impl WindowStream {
    pub fn new(
        identity: Attachment,
        target: &TrackedWindow,
        device: Arc<Device>,
        thread: u32,
        wake: u32,
        diagnostics: bool,
    ) -> Result<Self> {
        let capture = Capture::start_with_device(
            device,
            Target::Window(target.hwnd()),
            Options {
                max_fps: 30,
                ..Default::default()
            },
            move || native::wake_thread(thread, wake),
        )?;
        Ok(Self {
            identity,
            capture: Some(capture),
            binding: Binding {
                candidate: None,
                bound: None,
            },
            pending: None,
            cancellation: Cancellation::new()?,
            next_mapping: 1,
            mappings: VecDeque::new(),
            delivery: Delivery {
                force_keyframe: true,
                ..Default::default()
            },
            diagnostics,
        })
    }

    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }

    pub fn observe(&mut self, snapshot: &WindowSnapshot) {
        if let Some(raw) = &mut self.binding.bound
            && raw.snapshot.layout_matches(snapshot)
            && let Ok(origin) = native::capture_origin(snapshot, raw.image.size())
        {
            raw.snapshot = snapshot.clone();
            raw.origin = origin;
            self.delivery.dirty = true;
        }
    }

    pub fn request_keyframe(&mut self) {
        self.delivery.request_keyframe();
    }
    pub fn sent(&mut self, delivered: bool) {
        self.delivery.sent(delivered);
    }

    pub fn poll(&mut self, target: &TrackedWindow, worker: &EncoderWorker) -> Result<()> {
        let before = target.snapshot()?;
        if let Some(frame) = self
            .capture
            .as_mut()
            .expect("capture exists until drop")
            .try_frame()?
        {
            if self.diagnostics {
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"capture_arrived", "attachment":self.identity.id,
                    "capture_timestamp_100ns":frame.timestamp_100ns(), "size":frame.size()})
                );
            }
            self.binding.candidate = Some(Candidate { frame, before });
        }
        let diagnostics = self.diagnostics;
        let attachment = self.identity.id;
        if self.binding.resolve(|candidate| {
            let after = target.snapshot()?;
            let same_layout = candidate.before.layout_matches(&after);
            let origin = native::capture_origin(&after, candidate.frame.size());
            if diagnostics {
                eprintln!("{}", serde_json::json!({"event":"capture_binding", "attachment":attachment,
                    "capture_timestamp_100ns":candidate.frame.timestamp_100ns(), "accepted":same_layout && origin.is_ok(),
                    "same_layout":same_layout,"input_before":candidate.before.input_revision,"input_after":after.input_revision,
                    "origin_error":origin.as_ref().err().map(ToString::to_string)}));
            }
            if !same_layout { return Ok(Bind::Discard); }
            let Ok(origin) = origin else { return Ok(Bind::Wait); };
            Ok(Bind::Ready(BoundFrame { image: candidate.frame.image().clone(), captured: candidate.frame.timestamp_100ns(), snapshot: after, origin }))
        })? { self.delivery.dirty = true; }
        if !self.delivery.ready() {
            return Ok(());
        }
        let Some(raw) = &self.binding.bound else {
            return Ok(());
        };
        let current = target.snapshot()?;
        if !raw.snapshot.layout_matches(&current)
            || raw.snapshot.input_revision != current.input_revision
        {
            return Ok(());
        }
        if worker.submit(Job {
            attachment,
            image: raw.image.clone(),
            captured: raw.captured,
            keyframe: self.delivery.force_keyframe,
            cancellation: self.cancellation.clone(),
        })? {
            self.pending = Some(raw.clone());
            self.delivery.submitted();
        }
        Ok(())
    }

    pub fn complete(
        &mut self,
        target: &TrackedWindow,
        completion: Completion,
    ) -> Result<Option<(ServerEvent, VideoFrame)>> {
        if completion.attachment != self.identity.id {
            return Ok(None);
        }
        let raw = self
            .pending
            .take()
            .context("encoder result without an active job")?;
        let packet = completion.packet?;
        // Input and geometry may have changed while the worker was encoding.
        // Discarding an encoded picture breaks its prediction chain: force IDR.
        let current = match target.snapshot() {
            Ok(snapshot) => snapshot,
            Err(anyremote_windows_control::Error::StateChanged) => {
                self.delivery.encoded(false);
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if !raw.snapshot.layout_matches(&current)
            || raw.snapshot.input_revision != current.input_revision
        {
            self.delivery.encoded(false);
            return Ok(None);
        }
        let mapping_id = self.next_mapping;
        self.next_mapping = self
            .next_mapping
            .checked_add(1)
            .context("mapping identity exhausted")?;
        let geometry = geometry(&raw.snapshot, raw.origin);
        self.mappings.push_back(Mapping {
            id: mapping_id,
            snapshot: raw.snapshot,
            origin: raw.origin,
        });
        while self.mappings.len() > MAP_HISTORY {
            self.mappings.pop_front();
        }
        let frame = VideoFrame {
            header: VideoHeader {
                attachment: self.identity.id,
                window_id: self.identity.window_id,
                mapping_id,
                geometry: geometry.clone(),
                stream_id: packet.description().stream_id,
                generation: packet.description().generation,
                sequence: packet.sequence(),
                size: packet.description().size,
                frame_rate: packet.frame_rate(),
                timestamp_100ns: packet.timing().timestamp_100ns,
                duration_100ns: packet.timing().duration_100ns,
                capture_timestamp_100ns: raw.captured,
                keyframe: packet.is_keyframe(),
            },
            h264: packet.data().to_vec(),
            alpha: match packet.alpha() {
                AlphaPlane::Opaque => None,
                AlphaPlane::Full(bytes) => Some(bytes.clone()),
            },
        };
        self.delivery.encoded(true);
        Ok(Some((
            ServerEvent::Mapping {
                attachment: self.identity.id,
                mapping_id,
                geometry,
                size: frame.header.size,
            },
            frame,
        )))
    }

    pub fn pointer(
        &self,
        mapping_id: u64,
        point: [i32; 2],
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .context("mapping is retired or was never published")?;
        Ok((
            mapping.snapshot.clone(),
            translate_point(
                point,
                mapping.origin,
                [mapping.snapshot.client.left, mapping.snapshot.client.top],
            )?,
        ))
    }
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

fn translate_point(
    point: [i32; 2],
    capture_origin: [i32; 2],
    client_origin: [i32; 2],
) -> Result<ClientPoint> {
    let offset = |axis: usize| {
        i32::try_from(
            i64::from(point[axis]) + i64::from(capture_origin[axis])
                - i64::from(client_origin[axis]),
        )
    };
    Ok(ClientPoint {
        x: offset(0)?,
        y: offset(1)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_static_candidate_survives_transient_observation_and_origin_failure() {
        let mut binding = Binding {
            candidate: Some(1),
            bound: Some(0),
        };
        binding.candidate = Some(2);
        assert!(binding.resolve(|_| anyhow::bail!("StateChanged")).is_err());
        assert!(!binding.resolve(|_| Ok(Bind::Wait)).unwrap());
        assert_eq!(binding.bound, Some(0));
        assert!(binding.resolve(|pixels| Ok(Bind::Ready(*pixels))).unwrap());
        assert_eq!(binding.bound, Some(2));
        assert_eq!(binding.candidate, None);
    }

    #[test]
    fn new_layout_discards_candidate_instead_of_relabeling_pixels() {
        let mut binding = Binding {
            candidate: Some(2),
            bound: Some(1),
        };
        binding.resolve(|_| Ok(Bind::Discard)).unwrap();
        assert_eq!(binding.candidate, None);
        assert_eq!(binding.bound, Some(1));
    }

    #[test]
    fn dropped_encoded_frame_and_failed_delivery_require_an_idr() {
        let mut state = Delivery {
            dirty: true,
            ..Default::default()
        };
        state.submitted();
        state.dirty = true; // newer capture while encoding
        assert!(!state.ready());
        state.encoded(false); // geometry invalidated before publication
        assert!(state.ready() && state.force_keyframe);
        state.submitted();
        state.request_keyframe(); // request arriving during the job survives it
        state.encoded(true);
        assert!(!state.ready());
        state.sent(true);
        assert!(state.ready() && state.force_keyframe);
        state.submitted();
        state.encoded(true);
        state.sent(false);
        assert!(state.ready() && state.force_keyframe);
    }

    #[test]
    fn image_to_client_mapping_keeps_nonclient_insets_and_negative_origins() {
        let point = translate_point([40, 60], [-1912, -480], [-1908, -448]).unwrap();
        assert_eq!((point.x, point.y), (36, 28));
        assert!(translate_point([i32::MAX, 0], [i32::MAX, 0], [i32::MIN, 0]).is_err());
    }
}
