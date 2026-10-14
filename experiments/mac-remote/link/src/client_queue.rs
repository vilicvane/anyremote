//! A single bounded compressed-picture queue from QUIC receipt to the decoder.
//! Only frames whose complete Annex B payload passed framing validation enter it.
use crate::framing::Frame;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
};

const CAPACITY: usize = 3;
const BYTE_CAPACITY: usize = 20 * 1024 * 1024;

pub(crate) struct QueuedFrame {
    pub frame: Arc<Frame>,
    pub revision: u64,
    pub reset_decoder: bool,
}

struct State {
    frames: VecDeque<QueuedFrame>,
    bytes: usize,
    generation: Option<u64>,
    chain: Option<(u64, u64, u64)>,
    newest: Option<(u64, u64, u64)>,
    waiting_keyframe: bool,
    recovery_needed: bool,
    revision: u64,
    dropped: u64,
    notice: Option<Value>,
    last_decoded: Option<Value>,
    stopped: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            generation: None,
            chain: None,
            newest: None,
            waiting_keyframe: true,
            // Waiting for the initial IDR is not evidence of loss. The viewer
            // keeps its existing first-frame grace until an actual loss occurs.
            recovery_needed: false,
            revision: 1,
            dropped: 0,
            notice: None,
            last_decoded: None,
            stopped: false,
        }
    }
}

impl State {
    fn recover(&mut self, reason: &str) {
        if !self.waiting_keyframe {
            self.revision = self.revision.saturating_add(1);
        }
        self.dropped += self.frames.len() as u64;
        self.frames.clear();
        self.bytes = 0;
        self.chain = None;
        self.waiting_keyframe = true;
        self.recovery_needed = true;
        self.record_notice(reason, None);
    }

    fn record_notice(&mut self, reason: &str, meta: Option<&Value>) {
        // One coalesced notice, including while the UI or decoder is stalled.
        self.notice = Some(json!({"event":"decode_queue_recovery","reason":reason,
            "dropped":self.dropped,"waiting_keyframe":self.waiting_keyframe,
            "recovery_revision":self.revision,"queued_frames":self.frames.len(),
            "queued_bytes":self.bytes,"seq":meta.map(|m| &m["seq"]),
            "codec_sequence":meta.map(|m| &m["codec_sequence"]),
            "is_keyframe":meta.map(|m| &m["is_keyframe"])}));
    }

    fn push(&mut self, frame: Arc<Frame>) {
        if self.stopped {
            return;
        }
        let meta = &frame.meta;
        let identity = (
            meta["generation"].as_u64().unwrap_or(0),
            meta["codec_generation"].as_u64().unwrap(),
            meta["codec_sequence"].as_u64().unwrap(),
        );
        let is_keyframe = meta["is_keyframe"] == true;
        if self.newest.is_some_and(|last| identity <= last) {
            // A duplicate/older AU cannot damage a newer reference chain. In
            // particular, never allow a delayed old IDR to replace that chain.
            return;
        }
        // Retain the stale-frame watermark even while waiting for recovery.
        self.newest = Some(identity);
        let continuous = self
            .chain
            .is_none_or(|(generation, codec_generation, sequence)| {
                identity.0 == generation
                    && identity.1 == codec_generation
                    && sequence.checked_add(1) == Some(identity.2)
            });
        if !continuous {
            self.recover("compressed sequence or generation changed");
        }
        if self.frames.len() == CAPACITY || self.bytes + frame.payload.len() > BYTE_CAPACITY {
            self.recover("compressed queue capacity exceeded");
        }
        if frame.payload.len() > BYTE_CAPACITY || (self.waiting_keyframe && !is_keyframe) {
            self.dropped += 1;
            self.recovery_needed = true;
            self.record_notice("discarded picture while awaiting IDR", Some(meta));
            return;
        }
        let reset_decoder = self.waiting_keyframe;
        self.waiting_keyframe = false;
        self.chain = Some(identity);
        self.bytes += frame.payload.len();
        self.frames.push_back(QueuedFrame {
            frame,
            revision: self.revision,
            reset_decoder,
        });
    }

    fn pop(&mut self) -> Option<QueuedFrame> {
        let generation = self.generation?;
        while let Some(queued) = self.frames.pop_front() {
            self.bytes -= queued.frame.payload.len();
            if queued.frame.meta["generation"]
                .as_u64()
                .is_some_and(|candidate| candidate >= generation)
            {
                return Some(queued);
            }
        }
        None
    }
}

#[derive(Default)]
pub(crate) struct VideoQueue {
    state: Mutex<State>,
    ready: Condvar,
}

impl VideoQueue {
    pub fn push(&self, frame: Arc<Frame>) -> bool {
        let mut state = self.state.lock().unwrap();
        state.push(frame);
        self.ready.notify_one();
        state.notice.is_some()
    }

    /// The decoder is the sole consumer. No UI event is needed to drain input.
    pub fn next(&self) -> Option<QueuedFrame> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.stopped {
                return None;
            }
            if let Some(frame) = state.pop() {
                return Some(frame);
            }
            state = self.ready.wait(state).unwrap();
        }
    }

    pub fn allow_generation(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state.generation != Some(generation) {
            state.generation = Some(generation);
            self.ready.notify_one();
        }
    }

    pub fn invalidate(&self, reason: &str) {
        self.state.lock().unwrap().recover(reason);
    }

    pub fn media_loss(&self, event: &Value, covered: impl FnOnce(Option<&Value>) -> bool) -> bool {
        let mut state = self.state.lock().unwrap();
        if event["source"] == super::LOCAL_APPLIED_MEDIA_LOSS_SOURCE {
            // Receipt-side loss was applied synchronously before the next AU.
            // The UI only needs to start/continue recovery if it is still due;
            // a recovery IDR may now be queued, decoding, or already presented.
            return state.recovery_needed;
        }
        if covered(state.last_decoded.as_ref()) {
            return false;
        }
        state.recover("media loss notification");
        true
    }

    pub fn invalidate_revision(&self, revision: u64, reason: &str) {
        let mut state = self.state.lock().unwrap();
        if state.revision == revision {
            state.recover(reason);
        }
    }

    /// Publication and the revision check share the queue lock, so a concurrent
    /// overflow cannot publish an IDR from the reference chain it invalidated.
    pub fn decoded(
        &self,
        revision: u64,
        is_keyframe: bool,
        meta: &Value,
        publish: impl FnOnce(),
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.revision != revision || (state.recovery_needed && !is_keyframe) {
            return false;
        }
        state.recovery_needed = false;
        state.last_decoded = Some(meta.clone());
        publish();
        true
    }

    pub fn is_current(&self, revision: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.revision == revision && !state.recovery_needed
    }

    pub fn needs_keyframe(&self) -> bool {
        self.state.lock().unwrap().recovery_needed
    }

    pub fn take_notice(&self) -> Option<Value> {
        self.state.lock().unwrap().notice.take()
    }

    pub fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.frames.clear();
        state.bytes = 0;
        self.ready.notify_one();
    }
}

#[cfg(test)]
#[path = "client_queue/tests.rs"]
mod tests;
