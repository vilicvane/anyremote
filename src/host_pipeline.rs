//! Bounded handoff for event-driven APP responses and diagnostic I/O.
use crate::remote_wire::{Response, ResponseKind};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Write},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub struct Outbound {
    pub response: Response,
    pub pixels: Vec<u8>,
}
struct QueueState {
    acknowledgements: VecDeque<Outbound>,
    update: Option<Outbound>,
    closed: bool,
}
pub struct Outbox {
    state: Mutex<QueueState>,
    changed: Condvar,
    ack_capacity: usize,
}
impl Outbox {
    pub fn new(ack_capacity: usize) -> Arc<Self> {
        assert!(ack_capacity > 0);
        Arc::new(Self {
            state: Mutex::new(QueueState {
                acknowledgements: VecDeque::new(),
                update: None,
                closed: false,
            }),
            changed: Condvar::new(),
            ack_capacity,
        })
    }
    pub fn push(&self, mut item: Outbound) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "response connection is closed");
        match item.response.kind {
            ResponseKind::Ack => {
                ensure!(
                    state.acknowledgements.len() < self.ack_capacity,
                    "slow consumer filled acknowledgement queue; disconnect required"
                );
                state.acknowledgements.push_back(item);
            }
            ResponseKind::Update => {
                // Metadata-only updates must not erase the only pending image
                // of a static APP. Suspended/invalid source updates do erase it.
                if item.pixels.is_empty()
                    && item.response.status == "streaming"
                    && let Some(previous) = state.update.as_mut()
                    && !previous.pixels.is_empty()
                    && previous.response.source_pid == item.response.source_pid
                    && previous.response.source_hwnd == item.response.source_hwnd
                    && previous.response.geometry.as_ref().map(|g| g.generation)
                        == item.response.geometry.as_ref().map(|g| g.generation)
                    && !item
                        .response
                        .geometry
                        .as_ref()
                        .is_some_and(|g| g.pending_frame)
                {
                    item.pixels = std::mem::take(&mut previous.pixels);
                    item.response.width = previous.response.width;
                    item.response.height = previous.response.height;
                    item.response.frame_id = previous.response.frame_id;
                    item.response.timestamp_100ns = previous.response.timestamp_100ns;
                    if let (Some(new), Some(old)) = (
                        &mut item.response.host_timing,
                        &previous.response.host_timing,
                    ) {
                        new.capture_started_us = old.capture_started_us;
                        new.capture_completed_us = old.capture_completed_us;
                    }
                }
                state.update = Some(item);
            }
        }
        self.changed.notify_one();
        Ok(())
    }
    pub fn take(&self) -> Option<Outbound> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.closed {
                return None;
            }
            if let Some(ack) = state.acknowledgements.pop_front() {
                return Some(ack);
            }
            if let Some(update) = state.update.take() {
                return Some(update);
            }
            state = self.changed.wait(state).unwrap();
        }
    }
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.update = None;
        state.acknowledgements.clear();
        self.changed.notify_all();
    }
}

pub struct AsyncLog {
    sender: Option<SyncSender<Value>>,
    worker: Option<JoinHandle<Result<()>>>,
    origin: Instant,
}
impl AsyncLog {
    pub fn new(file: File, origin: Instant) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Value>(1024);
        let worker = thread::Builder::new()
            .name("app-diagnostic-writer".into())
            .spawn(move || {
                let mut writer = BufWriter::new(file);
                while let Ok(record) = receiver.recv() {
                    serde_json::to_writer(&mut writer, &record)?;
                    writer.write_all(b"\n")?;
                    writer.flush()?;
                }
                writer.flush()?;
                Ok(())
            })
            .context("start asynchronous diagnostic writer")?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            origin,
        })
    }
    pub fn sender(&self) -> SyncSender<Value> {
        self.sender.as_ref().unwrap().clone()
    }
    pub fn record(&self, event: &str, details: Value) -> Result<()> {
        Self::send(
            self.sender
                .as_ref()
                .context("diagnostic writer already closed")?,
            self.origin,
            event,
            details,
        )
    }
    pub fn send(
        sender: &SyncSender<Value>,
        origin: Instant,
        event: &str,
        details: Value,
    ) -> Result<()> {
        sender
            .try_send(json!({
                "unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                "monotonic_us":elapsed_us(origin), "event":event, "details":details,
            }))
            .map_err(|error| anyhow::anyhow!("diagnostic queue unavailable: {error}"))
    }
    pub fn finish(&mut self) -> Result<()> {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("diagnostic writer panicked"))??;
        }
        Ok(())
    }
}
impl Drop for AsyncLog {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
pub fn elapsed_us(origin: Instant) -> u64 {
    origin.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_wire::KeyboardState;
    fn item(kind: ResponseKind, seq: u64, pixels: bool) -> Outbound {
        Outbound {
            response: Response {
                window: None,
                pointer_state: Default::default(),
                kind,
                geometry: None,
                seq,
                frame_id: seq,
                width: if pixels { 1 } else { 0 },
                height: if pixels { 1 } else { 0 },
                timestamp_100ns: seq as i64,
                source_pid: 1,
                source_hwnd: 2,
                status: "streaming".into(),
                input_results: vec![],
                keyboard_state: KeyboardState::default(),
                host_timing: None,
                cursor: None,
                caret: None,
                text_style: None,
            },
            pixels: if pixels { vec![seq as u8; 4] } else { vec![] },
        }
    }
    #[test]
    fn slow_consumer_retains_latest_pixels_and_all_acks_in_order() {
        let queue = Outbox::new(2);
        for seq in 1..=50 {
            queue.push(item(ResponseKind::Update, seq, true)).unwrap();
        }
        queue.push(item(ResponseKind::Ack, 1, false)).unwrap();
        queue.push(item(ResponseKind::Ack, 2, false)).unwrap();
        assert!(queue.push(item(ResponseKind::Ack, 3, false)).is_err());
        assert_eq!(queue.take().unwrap().response.seq, 1);
        assert_eq!(queue.take().unwrap().response.seq, 2);
        assert_eq!(queue.take().unwrap().pixels, vec![50; 4]);
        queue.close();
        assert!(queue.take().is_none());
    }
    #[test]
    fn metadata_cannot_drop_static_pending_frame_but_pause_clears_it() {
        let queue = Outbox::new(1);
        queue.push(item(ResponseKind::Update, 1, true)).unwrap();
        queue.push(item(ResponseKind::Update, 2, false)).unwrap();
        let merged = queue.take().unwrap();
        assert_eq!(merged.response.seq, 2);
        assert_eq!(merged.response.frame_id, 1);
        assert_eq!(merged.pixels, vec![1; 4]);
        queue.push(item(ResponseKind::Update, 3, true)).unwrap();
        let mut paused = item(ResponseKind::Update, 4, false);
        paused.response.status = "capture paused: locked".into();
        queue.push(paused).unwrap();
        assert!(queue.take().unwrap().pixels.is_empty());
    }
    #[test]
    fn disconnect_wakes_waiting_writer_without_a_timer() {
        let queue = Outbox::new(1);
        let waiting = queue.clone();
        let worker = thread::spawn(move || waiting.take().is_none());
        queue.close();
        assert!(worker.join().unwrap());
        assert!(queue.push(item(ResponseKind::Ack, 1, false)).is_err());
    }
    #[test]
    fn new_geometry_never_inherits_old_pending_pixels_even_after_same_size_aba() {
        use crate::remote_wire::SourceGeometry;
        let geometry = SourceGeometry {
            generation: 1,
            physical_width: 1,
            physical_height: 1,
            actual_dpi: 96,
            applied_viewport_request_generation: 1,
            requested_client_dpi: 96,
            constrained: false,
            dpi_mismatch: false,
            pending_frame: false,
            detail: String::new(),
        };
        let queue = Outbox::new(1);
        let mut old = item(ResponseKind::Update, 1, true);
        old.response.geometry = Some(geometry.clone());
        queue.push(old).unwrap();
        let mut pending = item(ResponseKind::Update, 2, false);
        pending.response.geometry = Some(SourceGeometry {
            generation: 2,
            pending_frame: true,
            ..geometry.clone()
        });
        queue.push(pending).unwrap();
        let update = queue.take().unwrap();
        assert!(update.pixels.is_empty());
        assert_eq!(update.response.width, 0);
        assert_eq!(update.response.geometry.unwrap().generation, 2);
        let mut fresh = item(ResponseKind::Update, 3, true);
        fresh.response.geometry = Some(SourceGeometry {
            generation: 2,
            ..geometry.clone()
        });
        queue.push(fresh).unwrap();
        let mut metadata = item(ResponseKind::Update, 4, false);
        metadata.response.geometry = Some(SourceGeometry {
            generation: 2,
            ..geometry
        });
        queue.push(metadata).unwrap();
        let update = queue.take().unwrap();
        assert_eq!(update.pixels, vec![3; 4]);
        assert_eq!(update.response.geometry.unwrap().generation, 2);
    }
}
