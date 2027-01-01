// Linux builds these private state modules for tests without their Windows adapter.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use anyremote_session::media::VideoFrame;
use std::collections::{BTreeMap, VecDeque};

/// Maximum out-of-order delta frames buffered while waiting for an earlier
/// pipelined QUIC unidirectional video stream before declaring real frame loss.
/// Must stay strictly above the host's per-attachment pipeline depth so
/// concurrent QUIC streams completing out of order never trigger spurious IDR resets.
const MAX_REORDER_LAG: usize = anyremote_session::media::MAX_ACTIVE_VIDEO_IN_FLIGHT as usize + 1;
const CAPACITY: usize = MAX_REORDER_LAG * 2 + 4;

const _: () = {
    assert!(MAX_REORDER_LAG > anyremote_session::media::MAX_ACTIVE_VIDEO_IN_FLIGHT as usize);
    assert!(CAPACITY > MAX_REORDER_LAG * 2);
};

/// Routes media only to locally authorized, live attachments. Control and media
/// can race at open; a newly bound decoder explicitly requests its first IDR.
#[derive(Clone, Default)]
pub(crate) struct FrameRoutes(
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Route>>>,
);
struct Route {
    target: anyremote_session::ViewTarget,
    frames: std::sync::Arc<std::sync::Mutex<FrameQueue>>,
    decoder_wake: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}
impl FrameRoutes {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bind(
        &self,
        id: u64,
        target: anyremote_session::ViewTarget,
        frames: std::sync::Arc<std::sync::Mutex<FrameQueue>>,
    ) {
        self.bind_with_trigger(id, target, frames, None);
    }

    /// Bind an attachment's frame queue with an optional direct decoder wakeup.
    /// When `decoder_wake` is supplied, incoming video frames wake the
    /// `DecodeWorker` directly from the network thread without an extra GUI
    /// message-loop hop; the GUI is only woken immediately on drop/IDR notices.
    pub fn bind_with_trigger(
        &self,
        id: u64,
        target: anyremote_session::ViewTarget,
        frames: std::sync::Arc<std::sync::Mutex<FrameQueue>>,
        decoder_wake: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        frames
            .lock()
            .expect("frame queue poisoned")
            .reset_for_attach();
        self.0.lock().expect("frame routes poisoned").insert(
            id,
            Route {
                target,
                frames,
                decoder_wake,
            },
        );
    }

    pub fn retain(&self, mut live: impl FnMut(u64) -> bool) {
        self.0
            .lock()
            .expect("frame routes poisoned")
            .retain(|id, _| live(*id));
    }

    /// Push a received video frame into its matching route queue.
    ///
    /// Returns `true` when the GUI thread itself should be woken immediately
    /// (either because no direct decoder trigger is bound, or because the queue
    /// recorded a drop/keyframe-recovery notice that requires a control request).
    pub fn push(&self, frame: VideoFrame) -> bool {
        let route = self
            .0
            .lock()
            .expect("frame routes poisoned")
            .get(&frame.header.attachment)
            .filter(|route| frame.header.mapping.matches_target(route.target))
            .map(|route| (route.frames.clone(), route.decoder_wake.clone()));
        if let Some((frames, decoder_wake)) = route {
            let needs_gui = {
                let mut queue = frames.lock().expect("frame queue poisoned");
                queue.push(frame);
                queue.has_pending_notice()
            };
            if let Some(wake_decoder) = decoder_wake {
                wake_decoder();
                return needs_gui;
            }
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
/// Reorders out-of-order frames that arrive concurrently on separate QUIC
/// unidirectional streams so pipelined delta frames never trigger spurious IDR
/// resets.
pub struct FrameQueue {
    frames: VecDeque<QueuedFrame>,
    reorder: BTreeMap<u64, VideoFrame>,
    post_idr_stash: BTreeMap<(u64, u64), VideoFrame>,
    expected: Option<(u64, u64)>,
    waiting_keyframe: bool,
    initial_attach_wait: bool,
    dropped: u64,
    notice: bool,
    recovery_revision: u64,
}

impl FrameQueue {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            reorder: BTreeMap::new(),
            post_idr_stash: BTreeMap::new(),
            expected: None,
            waiting_keyframe: true,
            initial_attach_wait: false,
            dropped: 0,
            notice: false,
            recovery_revision: 1,
        }
    }

    pub fn push(&mut self, frame: VideoFrame) {
        let supersedes_queue = !self.waiting_keyframe
            && frame.header.keyframe
            && self.expected.is_some_and(|(cur_gen, next_seq)| {
                frame.header.generation > cur_gen
                    || (frame.header.generation == cur_gen && frame.header.sequence >= next_seq)
            });
        if !supersedes_queue && self.frames.len() + self.reorder.len() >= CAPACITY {
            self.recover();
        }
        let generation = frame.header.generation;
        let seq = frame.header.sequence;
        let is_key = frame.header.keyframe;

        if self.waiting_keyframe {
            if !is_key {
                // Keep up to MAX_REORDER_LAG recent post-IDR candidates in case
                // `IDR+1` overtook the recovery `IDR` across QUIC uni streams.
                self.post_idr_stash.insert((generation, seq), frame);
                while self.post_idr_stash.len() > MAX_REORDER_LAG {
                    self.post_idr_stash.pop_first();
                }
                if self.initial_attach_wait {
                    self.initial_attach_wait = false;
                    self.recovery_revision = self.recovery_revision.saturating_add(1);
                }
                self.dropped += 1;
                self.notice = true;
                return;
            }
            self.waiting_keyframe = false;
            self.initial_attach_wait = false;
            self.frames.push_back(QueuedFrame {
                frame,
                reset_decoder: true,
            });
            let mut next_seq = seq.saturating_add(1);
            while self.frames.len() < CAPACITY
                && let Some(rescued) = self.post_idr_stash.remove(&(generation, next_seq))
            {
                self.dropped = self.dropped.saturating_sub(1);
                self.frames.push_back(QueuedFrame {
                    frame: rescued,
                    reset_decoder: false,
                });
                next_seq = next_seq.saturating_add(1);
            }
            self.post_idr_stash.clear();
            self.expected = Some((generation, next_seq));
            return;
        }

        let Some((cur_gen, mut next_seq)) = self.expected else {
            self.recover();
            self.push(frame);
            return;
        };

        if generation < cur_gen {
            self.dropped += 1;
            return;
        }
        if generation > cur_gen {
            if is_key {
                // A newer-generation IDR supersedes all older queued frames so
                // the viewer jumps straight to the fresh picture without replaying lag.
                let discarded = self.frames.len();
                self.dropped += (discarded + self.reorder.len()) as u64;
                self.frames.clear();
                self.reorder.clear();
                self.frames.push_back(QueuedFrame {
                    frame,
                    reset_decoder: discarded > 0,
                });
                let mut next = seq.saturating_add(1);
                while self.frames.len() < CAPACITY
                    && let Some(rescued) = self.post_idr_stash.remove(&(generation, next))
                {
                    self.frames.push_back(QueuedFrame {
                        frame: rescued,
                        reset_decoder: false,
                    });
                    next = next.saturating_add(1);
                }
                self.post_idr_stash.clear();
                self.expected = Some((generation, next));
            } else {
                // A newer generation's `seq=2` may briefly overtake its `seq=1` IDR.
                self.post_idr_stash.insert((generation, seq), frame);
                while self.post_idr_stash.len() > MAX_REORDER_LAG {
                    self.post_idr_stash.pop_first();
                    self.dropped += 1;
                }
                if self.post_idr_stash.len() >= MAX_REORDER_LAG {
                    self.recover();
                }
            }
            return;
        }

        // Same generation.
        if seq < next_seq {
            self.dropped += 1;
            return;
        }
        if is_key {
            // A fresh IDR supersedes all older un-decoded queued frames and any
            // missing earlier deltas in the same generation.
            let discarded = self.frames.len();
            self.dropped += discarded as u64;
            self.frames.clear();
            let stale: Vec<u64> = self.reorder.keys().copied().filter(|&k| k <= seq).collect();
            self.dropped += stale.len() as u64;
            for k in stale {
                self.reorder.remove(&k);
            }
            self.frames.push_back(QueuedFrame {
                frame,
                reset_decoder: discarded > 0 || seq > next_seq,
            });
            next_seq = seq.saturating_add(1);
            while let Some(queued) = self.reorder.remove(&next_seq) {
                self.frames.push_back(QueuedFrame {
                    frame: queued,
                    reset_decoder: false,
                });
                next_seq = next_seq.saturating_add(1);
            }
            self.expected = Some((cur_gen, next_seq));
        } else if seq == next_seq {
            self.frames.push_back(QueuedFrame {
                frame,
                reset_decoder: false,
            });
            next_seq = next_seq.saturating_add(1);
            while let Some(queued) = self.reorder.remove(&next_seq) {
                self.frames.push_back(QueuedFrame {
                    frame: queued,
                    reset_decoder: false,
                });
                next_seq = next_seq.saturating_add(1);
            }
            self.expected = Some((cur_gen, next_seq));
        } else {
            self.reorder.insert(seq, frame);
            if self.reorder.len() > MAX_REORDER_LAG
                || self
                    .reorder
                    .keys()
                    .next_back()
                    .is_some_and(|&max| max.saturating_sub(next_seq) > MAX_REORDER_LAG as u64)
            {
                self.recover();
            }
        }
    }

    pub fn has_pending_notice(&self) -> bool {
        self.notice || self.waiting_keyframe
    }

    #[cfg(test)]
    pub fn pop(&mut self) -> Option<QueuedFrame> {
        self.frames.pop_front()
    }

    /// Drain queued frames matching `(attachment, target)` for decoding.
    ///
    /// Normal wireless jitter often delivers 2 adjacent 60 FPS frames within
    /// a few milliseconds; when only `<= 2` sequential delta frames are queued
    /// (and no newer keyframe supersedes the first), decode & present them one
    /// at a time so 60 FPS scrolling does not drop to jerky 30 FPS skips.
    /// Once backlog reaches `>= 3` frames (or a newer keyframe is waiting),
    /// drain the full burst so the decoder catches up immediately without lag.
    pub fn drain_matching(
        &mut self,
        attachment: u64,
        target: anyremote_session::ViewTarget,
    ) -> Vec<QueuedFrame> {
        let mut batch = Vec::new();
        while let Some(queued) = self.frames.pop_front() {
            if queued.frame.header.attachment == attachment
                && queued.frame.header.mapping.matches_target(target)
            {
                batch.push(queued);
            }
        }
        if batch.len() == 2 && !batch[1].frame.header.keyframe {
            // Keep the second frame at the front of the queue so `DecodeWorker`
            // presents frame N cleanly and decodes frame N+1 immediately after.
            let second = batch.pop().expect("two frames");
            self.frames.push_front(second);
        }
        batch
    }

    pub fn recover(&mut self) {
        if !self.waiting_keyframe {
            self.recovery_revision = self.recovery_revision.saturating_add(1);
        }
        self.dropped += (self.frames.len() + self.reorder.len()) as u64;
        self.frames.clear();
        self.reorder.clear();
        self.post_idr_stash.clear();
        self.expected = None;
        self.waiting_keyframe = true;
        self.initial_attach_wait = false;
        self.notice = true;
    }

    /// Reset queue state for a freshly bound/rebound attachment without
    /// emitting a spurious Tick-1 `"dropped=0"` keyframe recovery notice; the
    /// Host always encodes the initial frame of a new attachment as an IDR.
    pub fn reset_for_attach(&mut self) {
        self.frames.clear();
        self.reorder.clear();
        self.post_idr_stash.clear();
        self.expected = None;
        self.waiting_keyframe = true;
        self.initial_attach_wait = true;
        self.notice = false;
        self.recovery_revision = self.recovery_revision.saturating_add(1);
    }

    /// Reconcile queue state after an asynchronous decode failure.
    ///
    /// If a fresh recovery or newer-generation IDR has already arrived at the
    /// front of the queue while the worker was failing on an older batch, keep
    /// that ready chain (forcing a fresh decoder reset on its leading IDR) and
    /// return `None` instead of wiping it and requesting a redundant keyframe.
    pub fn recover_from_decode_error(&mut self) -> Option<u64> {
        if let Some(front) = self.frames.front_mut()
            && front.frame.header.keyframe
        {
            front.reset_decoder = true;
            return None;
        }
        self.recover();
        Some(self.recovery_revision)
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.reorder.clear();
        self.post_idr_stash.clear();
        self.expected = None;
        self.waiting_keyframe = true;
        self.initial_attach_wait = false;
        self.notice = false;
    }

    pub fn waiting_keyframe(&self) -> bool {
        self.waiting_keyframe
    }

    pub fn is_initial_attach_wait(&self) -> bool {
        self.initial_attach_wait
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
                codec: anyremote_session::media::VideoCodec::H264,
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
        let overflow_end = (CAPACITY as u64) + 2;
        for seq in 2..=overflow_end {
            queue.push(frame(seq, false));
        }
        assert!(queue.pop().is_none());
        assert_eq!(queue.notice(), Some(((CAPACITY as u64) + 1, true, 2)));
        queue.push(frame(overflow_end + 1, true));
        queue.push(frame(overflow_end + 2, false));
        let recovered = queue.pop().unwrap();
        assert_eq!(recovered.frame.header.sequence, overflow_end + 1);
        assert!(recovered.reset_decoder);
        assert!(!queue.pop().unwrap().reset_decoder);
    }

    #[test]
    fn losing_a_queued_recovery_idr_starts_a_new_recovery_request() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, false));
        assert_eq!(queue.notice(), Some((1, true, 1)));
        queue.push(frame(2, true));
        let overflow_end = (CAPACITY as u64) + 2;
        for sequence in 3..=overflow_end {
            queue.push(frame(sequence, false));
        }
        assert_eq!(queue.notice(), Some((overflow_end, true, 2)));
        queue.push(frame(overflow_end + 1, false));
        assert_eq!(queue.notice(), Some((overflow_end + 1, true, 2)));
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
        for seq in 2..=((CAPACITY as u64) + 1) {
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

    #[test]
    fn out_of_order_pipelined_frames_reorder_without_breaking_prediction_chain() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, true));
        assert!(queue.pop().unwrap().reset_decoder);

        // A full host MAX_ACTIVE_VIDEO_IN_FLIGHT burst arriving in reverse order
        // across concurrent QUIC uni streams must reorder without dropping or resetting.
        let burst = u64::from(anyremote_session::media::MAX_ACTIVE_VIDEO_IN_FLIGHT);
        for seq in (2..=(1 + burst)).rev() {
            queue.push(frame(seq, false));
            if seq > 2 {
                assert!(queue.pop().is_none());
                assert!(queue.notice().is_none());
            }
        }
        for seq in 2..=(1 + burst) {
            let queued = queue.pop().unwrap();
            assert_eq!(
                (queued.frame.header.sequence, queued.reset_decoder),
                (seq, false)
            );
        }
        assert!(queue.notice().is_none());
        assert_eq!(queue.dropped(), 0);

        // Genuine loss of the next frame: once arrival lag exceeds MAX_REORDER_LAG, recover cleanly.
        let missing = 2 + burst;
        for offset in 1..=(MAX_REORDER_LAG as u64) {
            queue.push(frame(missing + offset, false));
            assert!(queue.notice().is_none());
        }
        queue.push(frame(missing + (MAX_REORDER_LAG as u64) + 1, false));
        assert_eq!(
            queue.notice(),
            Some(((MAX_REORDER_LAG as u64) + 1, true, 2))
        );
        assert!(queue.waiting_keyframe());
    }

    #[test]
    fn delta_overtaking_recovery_idr_is_rescued_once_idr_arrives() {
        let mut queue = FrameQueue::new();
        // Delta seq=11 arrives 2 ms ahead of recovery IDR seq=10.
        queue.push(frame(11, false));
        assert_eq!(queue.notice(), Some((1, true, 1)));
        queue.push(frame(10, true));
        let idr = queue.pop().unwrap();
        let delta = queue.pop().unwrap();
        assert_eq!((idr.frame.header.sequence, idr.reset_decoder), (10, true));
        assert_eq!(
            (delta.frame.header.sequence, delta.reset_decoder),
            (11, false)
        );
        assert_eq!(queue.dropped(), 0);
    }

    #[test]
    fn newer_idr_supersedes_older_queued_frames_and_resets_decoder() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, true));
        assert!(queue.pop().unwrap().reset_decoder);

        // Backlog of 3 un-decoded P-frames sits in queue.
        queue.push(frame(2, false));
        queue.push(frame(3, false));
        queue.push(frame(4, false));
        assert_eq!(queue.len(), 3);

        // A fresh same-generation IDR immediately supersedes the stale backlog.
        queue.push(frame(5, true));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.dropped(), 3);
        let idr = queue.pop().unwrap();
        assert_eq!((idr.frame.header.sequence, idr.reset_decoder), (5, true));

        // Newer-generation IDR also drops queued old-generation deltas.
        queue.push(frame(6, false));
        queue.push(frame(7, false));
        let mut next_gen = frame(1, true);
        next_gen.header.generation = 2;
        queue.push(next_gen);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.dropped(), 5);
        let gen2 = queue.pop().unwrap();
        assert_eq!(
            (
                gen2.frame.header.generation,
                gen2.frame.header.sequence,
                gen2.reset_decoder
            ),
            (2, 1, true)
        );
    }

    #[test]
    fn two_frame_jitter_burst_preserves_both_frames_while_deep_backlog_catches_up() {
        let mut queue = FrameQueue::new();
        let target = anyremote_session::ViewTarget::Window {
            app_id: 9,
            window_id: 1,
        };
        queue.push(frame(1, true));
        let first = queue.drain_matching(1, target);
        assert_eq!(first.len(), 1);

        // A 2-frame wireless arrival jitter burst decodes one frame at a time
        // so 60 FPS scrolling does not discard every alternate frame.
        queue.push(frame(2, false));
        queue.push(frame(3, false));
        let step1 = queue.drain_matching(1, target);
        assert_eq!(step1.len(), 1);
        assert_eq!(step1[0].frame.header.sequence, 2);
        let step2 = queue.drain_matching(1, target);
        assert_eq!(step2.len(), 1);
        assert_eq!(step2[0].frame.header.sequence, 3);

        // A 3+ frame backlog drains the whole batch so DecodeWorker catches up
        // immediately via decode_discard without accumulating replay latency.
        queue.push(frame(4, false));
        queue.push(frame(5, false));
        queue.push(frame(6, false));
        let catchup = queue.drain_matching(1, target);
        assert_eq!(catchup.len(), 3);
        assert_eq!(catchup[2].frame.header.sequence, 6);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn decode_error_recovery_preserves_already_queued_idr_and_resets_only_orphaned_deltas() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, true));
        assert_eq!(queue.pop().unwrap().frame.header.sequence, 1);
        let initial_rev = queue.recovery_revision();

        // Already-arrived IDR + trailing delta stay intact with reset_decoder forced on the IDR.
        queue.push(frame(2, true));
        queue.push(frame(3, false));
        assert_eq!(queue.recover_from_decode_error(), None);
        assert_eq!(queue.recovery_revision(), initial_rev);
        assert!(!queue.waiting_keyframe());
        let idr = queue.pop().unwrap();
        assert_eq!((idr.frame.header.sequence, idr.reset_decoder), (2, true));
        let delta = queue.pop().unwrap();
        assert_eq!(
            (delta.frame.header.sequence, delta.reset_decoder),
            (3, false)
        );

        // Without a leading IDR, orphaned deltas are cleared and a new recovery revision is issued.
        queue.push(frame(4, false));
        queue.push(frame(5, false));
        let next_rev = queue.recover_from_decode_error().unwrap();
        assert_eq!(next_rev, initial_rev + 1);
        assert!(queue.waiting_keyframe());
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn superseding_keyframe_at_full_capacity_replaces_backlog_without_bumping_recovery() {
        let mut queue = FrameQueue::new();
        queue.push(frame(1, true));
        let _ = queue.pop().unwrap();
        let initial_rev = queue.recovery_revision();

        for seq in 2..=(CAPACITY as u64 + 1) {
            queue.push(frame(seq, false));
        }
        assert_eq!(queue.len(), CAPACITY);
        assert_eq!(queue.recovery_revision(), initial_rev);

        // Next arrival is itself a superseding keyframe: replace the stale
        // backlog directly without triggering a spurious recovery_revision bump.
        let idr_seq = CAPACITY as u64 + 2;
        queue.push(frame(idr_seq, true));
        assert_eq!(queue.recovery_revision(), initial_rev);
        assert!(!queue.waiting_keyframe());
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.dropped(), CAPACITY as u64);
        let idr = queue.pop().unwrap();
        assert_eq!(
            (idr.frame.header.sequence, idr.reset_decoder),
            (idr_seq, true)
        );
    }

    #[test]
    fn initial_attach_waits_quietly_for_first_idr_without_tick_one_recovery_notice() {
        use std::sync::{Arc, Mutex};

        let routes = FrameRoutes::default();
        let queue = Arc::new(Mutex::new(FrameQueue::new()));
        let target = anyremote_session::ViewTarget::Window {
            app_id: 9,
            window_id: 1,
        };
        routes.bind(1, target, queue.clone());
        {
            let mut q = queue.lock().unwrap();
            assert!(q.waiting_keyframe());
            assert_eq!(
                q.notice(),
                None,
                "initial attach must not emit an immediate recovery notice before Frame #1"
            );
            let rev0 = q.recovery_revision();

            // A delta overtaking the initial IDR immediately escalates to an active recovery notice.
            q.push(frame(2, false));
            assert_eq!(q.notice(), Some((1, true, rev0 + 1)));

            // Once the initial IDR arrives, normal decoding resumes cleanly.
            q.push(frame(1, true));
            let first = q.pop().unwrap();
            assert_eq!(
                (first.frame.header.sequence, first.reset_decoder),
                (1, true)
            );
            assert!(!q.waiting_keyframe());
        }
    }
}
