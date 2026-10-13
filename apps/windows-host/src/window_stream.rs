//! Capture surfaces, composed pixels and the matching native input map.
use crate::{
    compositor::Compositor,
    encoder_worker::{Completion, EncoderWorker, Job},
    family::Member,
    native,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    Attachment, Geometry, ServerEvent,
    media::{SurfaceMapping, VideoFrame, VideoHeader},
};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_control::{ClientPoint, TrackedWindow, WindowSnapshot};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{AlphaPlane, Cancellation};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

const MAP_HISTORY: usize = 64;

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
struct Mapping {
    id: u64,
    snapshots: Vec<WindowSnapshot>,
    origin: [i32; 2],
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
    root: TrackedWindow,
    surfaces: HashMap<u64, Surface>,
    order: Vec<u64>,
    pending: Option<Scene>,
    cancellation: Cancellation,
    next_mapping: u64,
    mappings: VecDeque<Mapping>,
    delivery: Delivery,
    diagnostics: bool,
    device: Arc<Device>,
    compositor: Compositor,
    thread: u32,
    wake: u32,
}
impl Drop for WindowStream {
    fn drop(&mut self) {
        self.trace("stream_drop_begin");
        let _ = self.cancellation.cancel();
        self.trace("capture_drop_begin");
        self.surfaces.clear();
        self.trace("capture_drop_end");
    }
}
impl WindowStream {
    pub fn new(
        identity: Attachment,
        target: &TrackedWindow,
        members: &[Member],
        device: Arc<Device>,
        thread: u32,
        wake: u32,
        diagnostics: bool,
    ) -> Result<Self> {
        let mut stream = Self {
            identity,
            root: target.clone(),
            surfaces: HashMap::new(),
            order: Vec::new(),
            pending: None,
            cancellation: Cancellation::new()?,
            next_mapping: 1,
            mappings: VecDeque::new(),
            delivery: Delivery {
                force_keyframe: true,
                ..Default::default()
            },
            diagnostics,
            compositor: Compositor::new(device.clone())?,
            device,
            thread,
            wake,
        };
        stream.observe(members)?;
        Ok(stream)
    }
    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }
    pub fn observe(&mut self, members: &[Member]) -> Result<()> {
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
    /// Upper bound for every mapping published before an input cleanup event.
    pub fn last_mapping_id(&self) -> u64 {
        self.next_mapping - 1
    }
    pub fn sent(&mut self, delivered: bool) {
        self.delivery.sent(delivered);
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
    pub fn complete(
        &mut self,
        completion: Completion,
    ) -> Result<Option<(ServerEvent, VideoFrame)>> {
        if completion.attachment != self.identity.id {
            return Ok(None);
        }
        let scene = self
            .pending
            .take()
            .context("encoder result without a scene")?;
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
        self.mappings.push_back(Mapping {
            id: mapping_id,
            snapshots: scene.surfaces.iter().map(|s| s.snapshot.clone()).collect(),
            origin: scene.origin,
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
        Ok(Some((
            ServerEvent::Mapping {
                attachment: self.identity.id,
                mapping_id,
                geometry,
                surfaces,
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
        ensure!(
            self.current(mapping.snapshots.iter())?,
            "window family changed since the presented mapping"
        );
        let screen = [
            i32::try_from(i64::from(mapping.origin[0]) + i64::from(point[0]))?,
            i32::try_from(i64::from(mapping.origin[1]) + i64::from(point[1]))?,
        ];
        let snapshot = mapping
            .snapshots
            .iter()
            .find(|s| s.window.contains(screen[0], screen[1]))
            .context("pointer lies outside the captured window family")?;
        ensure!(
            snapshot.enabled && snapshot.client.contains(screen[0], screen[1]),
            "topmost surface is disabled or pointer is in its nonclient area"
        );
        Ok((
            snapshot.clone(),
            translate_point(
                point,
                mapping.origin,
                [snapshot.client.left, snapshot.client.top],
            )?,
        ))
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
    fn coordinates_keep_negative_origins_and_reject_overflow() {
        let point = translate_point([40, 60], [-1912, -480], [-1908, -448]).unwrap();
        assert_eq!((point.x, point.y), (36, 28));
        assert!(translate_point([i32::MAX, 0], [i32::MAX, 0], [i32::MIN, 0]).is_err());
    }
}
