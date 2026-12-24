// Linux builds these private state modules for tests without their Windows adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use anyremote_session::media::VideoFrame;
use std::collections::VecDeque;

const CAPACITY: usize = 5;

/// Routes media only to locally authorized, live attachments. Control and media
/// can race at open; a newly bound decoder explicitly requests its first IDR.
#[derive(Clone, Default)]
pub(crate) struct FrameRoutes(
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Route>>>,
);
struct Route {
    target: anyremote_session::ViewTarget,
    frames: std::sync::Arc<std::sync::Mutex<FrameQueue>>,
}
impl FrameRoutes {
    pub fn bind(
        &self,
        id: u64,
        target: anyremote_session::ViewTarget,
        frames: std::sync::Arc<std::sync::Mutex<FrameQueue>>,
    ) {
        frames.lock().expect("frame queue poisoned").recover();
        self.0
            .lock()
            .expect("frame routes poisoned")
            .insert(id, Route { target, frames });
    }

    pub fn retain(&self, mut live: impl FnMut(u64) -> bool) {
        self.0
            .lock()
            .expect("frame routes poisoned")
            .retain(|id, _| live(*id));
    }

    pub fn push(&self, frame: VideoFrame) -> bool {
        let frames = self
            .0
            .lock()
            .expect("frame routes poisoned")
            .get(&frame.header.attachment)
            .filter(|route| frame.header.mapping.matches_target(route.target))
            .map(|route| route.frames.clone());
        if let Some(frames) = frames {
            frames.lock().expect("frame queue poisoned").push(frame);
            return true;
        }
        false
    }
}

pub struct QueuedFrame {
    pub frame: VideoFrame,
    pub reset_decoder: bool,
}

/// Dropping a compressed picture invalidates the entire prediction chain.
pub struct FrameQueue {
    frames: VecDeque<QueuedFrame>,
    waiting_keyframe: bool,
    dropped: u64,
    notice: bool,
    recovery_revision: u64,
}

impl FrameQueue {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            waiting_keyframe: true,
            dropped: 0,
            notice: false,
            recovery_revision: 1,
        }
    }

    pub fn push(&mut self, frame: VideoFrame) {
        if self.frames.len() == CAPACITY {
            self.recover();
        }
        if self.waiting_keyframe && !frame.header.keyframe {
            self.dropped += 1;
            self.notice = true;
            return;
        }
        let reset_decoder = self.waiting_keyframe;
        self.waiting_keyframe = false;
        self.frames.push_back(QueuedFrame {
            frame,
            reset_decoder,
        });
    }

    pub fn pop(&mut self) -> Option<QueuedFrame> {
        self.frames.pop_front()
    }

    pub fn recover(&mut self) {
        if !self.waiting_keyframe {
            self.recovery_revision = self.recovery_revision.saturating_add(1);
        }
        self.dropped += self.frames.len() as u64;
        self.frames.clear();
        self.waiting_keyframe = true;
        self.notice = true;
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.waiting_keyframe = true;
        self.notice = false;
    }

    pub fn notice(&mut self) -> Option<(u64, bool, u64)> {
        if !std::mem::take(&mut self.notice) {
            return None;
        }
        Some((self.dropped, self.waiting_keyframe, self.recovery_revision))
    }

    pub fn recovery_revision(&self) -> u64 {
        self.recovery_revision
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{Geometry, media::VideoHeader};

    fn frame(sequence: u64, keyframe: bool) -> VideoFrame {
        VideoFrame {
            header: VideoHeader {
                mapping: anyremote_session::media::ViewMapping::Window {
                    window_id: 1,
                    geometry: Geometry {
                        position_revision: 1,
                        layout_revision: 1,
                        input_revision: 1,
                        window: [0, 0, 1, 1],
                        client: [0, 0, 1, 1],
                        capture_origin: [0, 0],
                    },
                    surfaces: vec![anyremote_session::media::SurfaceMapping {
                        window_id: 1,
                        geometry: Geometry {
                            position_revision: 1,
                            layout_revision: 1,
                            input_revision: 1,
                            window: [0, 0, 1, 1],
                            client: [0, 0, 1, 1],
                            capture_origin: [0, 0],
                        },
                        enabled: true,
                        foreground: true,
                        capture_timestamp_100ns: 1,
                    }],
                },
                attachment: 1,
                mapping_id: 1,

                stream_id: 1,
                generation: 1,
                sequence,
                size: [1, 1],
                frame_rate: [60, 1],
                timestamp_100ns: sequence as i64,
                capture_timestamp_100ns: sequence as i64,
                duration_100ns: 1,
                keyframe,
            },
            h264: vec![],
            alpha: None,
        }
    }

    #[test]
    fn overflow_discards_prediction_chain_and_recovers_only_at_idr() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, true));
        assert!(queue.pop().unwrap().reset_decoder);
        for seq in 2..=8 {
            queue.push(frame(seq, false));
        }
        assert!(queue.pop().is_none());
        assert_eq!(queue.notice(), Some((7, true, 2)));
        queue.push(frame(9, true));
        queue.push(frame(10, false));
        let recovered = queue.pop().unwrap();
        assert_eq!(recovered.frame.header.sequence, 9);
        assert!(recovered.reset_decoder);
        assert!(!queue.pop().unwrap().reset_decoder);
    }

    #[test]
    fn losing_a_queued_recovery_idr_starts_a_new_recovery_request() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, false));
        assert_eq!(queue.notice(), Some((1, true, 1)));
        queue.push(frame(2, true));
        for sequence in 3..=7 {
            queue.push(frame(sequence, false));
        }
        assert_eq!(queue.notice(), Some((7, true, 2)));
        queue.push(frame(8, false));
        assert_eq!(queue.notice(), Some((8, true, 2)));
    }

    #[test]
    fn prediction_loss_and_retirement_are_confined_to_their_window() {
        use std::sync::{Arc, Mutex};
        let routes = FrameRoutes::default();
        let first = Arc::new(Mutex::new(FrameQueue::new()));
        let second = Arc::new(Mutex::new(FrameQueue::new()));
        let target = anyremote_session::ViewTarget::Window {
            app_id: 9,
            window_id: 1,
        };
        routes.bind(1, target, first.clone());
        routes.bind(2, target, second.clone());
        let for_view = |id, seq, key| {
            let mut packet = frame(seq, key);
            packet.header.attachment = id;
            packet
        };
        assert!(routes.push(for_view(1, 1, true)));
        assert!(routes.push(for_view(2, 1, true)));
        for seq in 2..8 {
            routes.push(for_view(1, seq, false));
        }
        assert!(first.lock().unwrap().pop().is_none());
        assert_eq!(
            second
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .frame
                .header
                .attachment,
            2
        );
        routes.retain(|id| id == 2);
        assert!(!routes.push(for_view(1, 6, true)));
        assert!(routes.push(for_view(2, 2, false)));
        assert!(!second.lock().unwrap().pop().unwrap().reset_decoder);
    }
}
