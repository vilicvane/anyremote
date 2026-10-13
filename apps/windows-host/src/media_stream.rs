//! Child-owned capture binding, composition and encoding delivery.
use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker, Job},
    family::Member,
    native,
};
use anyhow::{Context, Result};
use anyremote_session::{
    Attachment, Geometry,
    media::{SurfaceMapping, VideoFrame, VideoHeader},
};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{AlphaPlane, Cancellation};
use std::{collections::HashMap, sync::Arc};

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
    binding: Binding<Candidate, BoundSurface>,
}
impl Surface {
    fn poll(&mut self) -> Result<bool> {
        let before = self.target.snapshot()?;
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
            self.binding.candidate = Some(Candidate { frame, before });
        }
        self.binding.resolve(|candidate| {
            let after = self.target.snapshot()?;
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
        })
    }
    fn observe(&mut self, snapshot: &WindowSnapshot) -> bool {
        let Some(raw) = &mut self.binding.bound else {
            return false;
        };
        if !raw.snapshot.layout_matches(snapshot) {
            return false;
        }
        let Ok(origin) = native::capture_origin(snapshot, raw.image.size()) else {
            return false;
        };
        let changed = !same_input(&raw.snapshot, snapshot) || raw.origin != origin;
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
    fn complete_revision(&mut self, submitted: u64, current: u64) -> bool {
        if submitted != current {
            self.encoded(false);
            false
        } else {
            true
        }
    }
    fn sent(&mut self, delivered: bool) {
        if !self.sending {
            return;
        }
        self.sending = false;
        if !delivered {
            self.request_keyframe();
        }
    }
}
pub(crate) struct MediaStream {
    identity: Attachment,
    revision: u64,
    root: TrackedWindow,
    surfaces: HashMap<u64, Surface>,
    order: Vec<u64>,
    pending: Option<Scene>,
    cancellation: Cancellation,
    next_mapping: u64,
    delivery: Delivery,
    diagnostics: bool,
    device: Arc<Device>,
    compositor: Compositor,
    thread: u32,
    wake: u32,
}
impl Drop for MediaStream {
    fn drop(&mut self) {
        self.trace("stream_drop_begin");
        let _ = self.cancellation.cancel();
        self.trace("capture_drop_begin");
        self.surfaces.clear();
        self.trace("capture_drop_end");
    }
}
impl MediaStream {
    pub fn new(
        identity: Attachment,
        revision: u64,
        target: &TrackedWindow,
        members: &[Member],
        device: Arc<Device>,
        wake: (u32, u32),
        diagnostics: bool,
    ) -> Result<Self> {
        let mut stream = Self {
            identity,
            revision,
            root: target.clone(),
            surfaces: HashMap::new(),
            order: Vec::new(),
            pending: None,
            cancellation: Cancellation::new()?,
            next_mapping: 1,
            delivery: Delivery {
                force_keyframe: true,
                ..Default::default()
            },
            diagnostics,
            compositor: Compositor::new(device.clone())?,
            device,
            thread: wake.0,
            wake: wake.1,
        };
        stream.observe(revision, members)?;
        Ok(stream)
    }
    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }
    pub fn observe(&mut self, revision: u64, members: &[Member]) -> Result<()> {
        if self.revision != revision {
            self.revision = revision;
            self.delivery.request_keyframe();
        }
        let root_visible = members.iter().any(|m| {
            m.target.id().value() == self.identity.window_id
                && m.snapshot.visible
                && !m.snapshot.minimized
        });
        let members: Vec<_> = members
            .iter()
            .filter(|m| root_visible && m.snapshot.visible && !m.snapshot.minimized)
            .collect();
        let order: Vec<_> = members.iter().map(|m| m.target.id().value()).collect();
        if order != self.order {
            self.delivery.dirty = true;
            self.order = order;
        }
        // The parent capture persists when a popup appears or disappears.
        self.surfaces.retain(|id, _| self.order.contains(id));
        for member in members {
            let id = member.target.id().value();
            if let Some(surface) = self.surfaces.get_mut(&id) {
                self.delivery.dirty |= surface.observe(&member.snapshot);
            } else {
                let (thread, wake) = (self.thread, self.wake);
                let capture = Capture::start_with_device(
                    self.device.clone(),
                    Target::Window(member.target.hwnd()),
                    Options {
                        max_fps: 30,
                        ..Default::default()
                    },
                    move || native::wake_thread(thread, wake),
                )?;
                self.surfaces.insert(
                    id,
                    Surface {
                        target: member.target.clone(),
                        capture,
                        binding: Binding {
                            candidate: None,
                            bound: None,
                        },
                    },
                );
                self.delivery.dirty = true;
            }
        }
        Ok(())
    }
    pub fn request_keyframe(&mut self) {
        self.delivery.request_keyframe();
    }
    pub fn sent(&mut self, delivered: bool) {
        self.delivery.sent(delivered);
    }
    pub fn discard_completion(&mut self, completion: Completion) {
        if completion.attachment == self.identity.id && self.pending.take().is_some() {
            self.delivery.encoded(false);
        }
    }
    fn current<'a>(&self, snapshots: impl Iterator<Item = &'a WindowSnapshot>) -> Result<bool> {
        let snapshots: Vec<_> = snapshots.collect();
        if snapshots
            .iter()
            .map(|s| s.id.value())
            .ne(self.order.iter().copied())
        {
            return Ok(false);
        }
        for snapshot in snapshots {
            let Some(current) = self.surfaces.get(&snapshot.id.value()) else {
                return Ok(false);
            };
            if !same_input(snapshot, &current.target.snapshot()?) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn poll(&mut self, worker: &EncoderWorker) -> Result<()> {
        for surface in self.surfaces.values_mut() {
            self.delivery.dirty |= surface.poll()?;
        }
        if !self.delivery.ready() || self.order.is_empty() {
            return Ok(());
        }
        let Some(surfaces) = self
            .order
            .iter()
            .map(|id| self.surfaces[id].binding.bound.clone())
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let mut scene = Scene {
            revision: self.revision,
            surfaces,
            origin: [0, 0],
            root: self.root.snapshot()?,
        };
        if !self.current(scene.surfaces.iter().map(|s| &s.snapshot))? {
            return Ok(());
        }
        let layers: Vec<_> = scene
            .surfaces
            .iter()
            .map(|s| (s.image.clone(), s.origin))
            .collect();
        let (image, origin) = self.compositor.compose(&layers)?;
        scene.origin = origin;
        let captured = scene
            .surfaces
            .iter()
            .map(|s| s.captured)
            .max()
            .context("empty capture scene")?;
        if worker.submit(Job {
            attachment: self.identity.id,
            image,
            captured,
            keyframe: self.delivery.force_keyframe,
            cancellation: self.cancellation.clone(),
        })? {
            self.pending = Some(scene);
            self.delivery.submitted();
        }
        Ok(())
    }
    pub fn complete(&mut self, completion: Completion) -> Result<Option<(u64, VideoFrame)>> {
        if completion.attachment != self.identity.id {
            return Ok(None);
        }
        let scene = self
            .pending
            .take()
            .context("encoder result without a scene")?;
        // A Configure may arrive while encoding. Its pixels and errors belong
        // to the submitted revision, never to the newly authorized scene.
        if !self
            .delivery
            .complete_revision(scene.revision, self.revision)
        {
            return Ok(None);
        }
        let packet = completion.packet?;
        match self.current(scene.surfaces.iter().map(|s| &s.snapshot)) {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                self.delivery.encoded(false);
                return Ok(None);
            }
        }
        let mapping_id = self.next_mapping;
        self.next_mapping = self
            .next_mapping
            .checked_add(1)
            .context("mapping identity exhausted")?;
        let geometry = geometry(&scene.root, scene.origin);
        let surfaces = scene.wire();
        let captured = scene
            .surfaces
            .iter()
            .map(|s| s.captured)
            .max()
            .context("empty scene")?;
        let frame = VideoFrame {
            header: VideoHeader {
                attachment: self.identity.id,
                window_id: self.identity.window_id,
                mapping_id,
                geometry: geometry.clone(),
                surfaces: surfaces.clone(),
                stream_id: packet.description().stream_id,
                generation: packet.description().generation,
                sequence: packet.sequence(),
                size: packet.description().size,
                frame_rate: packet.frame_rate(),
                timestamp_100ns: packet.timing().timestamp_100ns,
                duration_100ns: packet.timing().duration_100ns,
                capture_timestamp_100ns: captured,
                keyframe: packet.is_keyframe(),
            },
            h264: packet.data().to_vec(),
            alpha: match packet.alpha() {
                AlphaPlane::Opaque => None,
                AlphaPlane::Full(bytes) => Some(bytes.clone()),
            },
        };
        self.delivery.encoded(true);
        Ok(Some((scene.revision, frame)))
    }
}
fn same_input(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.layout_matches(b)
        && a.input_revision == b.input_revision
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
    fn invalidated_encoding_and_failed_send_require_idr() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        delivery.encoded(false);
        assert!(delivery.ready() && delivery.force_keyframe);
        delivery.submitted();
        delivery.encoded(true);
        assert!(!delivery.ready());
        delivery.sent(false);
        assert!(delivery.ready() && delivery.force_keyframe);
    }
    #[test]
    fn obsolete_scene_completion_returns_credit_and_requires_idr() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        assert!(!delivery.complete_revision(3, 4));
        assert!(delivery.ready() && delivery.force_keyframe);
        delivery.submitted();
        assert!(delivery.complete_revision(4, 4));
        delivery.encoded(true);
        assert!(!delivery.ready());
        delivery.request_keyframe();
        assert!(!delivery.ready());
        delivery.sent(true);
        assert!(delivery.ready() && delivery.force_keyframe);
    }
    #[test]
    fn credit_before_publication_cannot_start_a_second_encode() {
        let mut delivery = Delivery {
            dirty: true,
            ..Default::default()
        };
        delivery.submitted();
        delivery.request_keyframe();
        delivery.sent(false);
        assert!(delivery.encoding && !delivery.ready());
        assert!(delivery.force_keyframe);
        delivery.encoded(true);
        assert!(!delivery.ready());
        delivery.sent(true);
        assert!(delivery.ready() && delivery.force_keyframe);
    }
}
