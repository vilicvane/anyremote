//! Bounded handoff for event-driven APP responses and diagnostic I/O.
use crate::remote_wire::{Response, ResponseKind};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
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
    pub pixels: anyremote_probe::gpu_video::Pixels,
}
struct QueueState {
    acknowledgements: VecDeque<Outbound>,
    updates: HashMap<u64, Outbound>,
    update_order: VecDeque<u64>,
    closed: bool,
    frame_window: usize,
    frames_in_flight: VecDeque<u64>,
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
                updates: HashMap::new(),
                update_order: VecDeque::new(),
                closed: false,
                frame_window: 0,
                frames_in_flight: VecDeque::new(),
            }),
            changed: Condvar::new(),
            ack_capacity,
        })
    }
    pub fn set_frame_window(&self, limit: u8) {
        self.state.lock().unwrap().frame_window = usize::from(limit);
        self.changed.notify_one();
    }
    pub fn acknowledge_frame(&self, frame: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.frame_window > 0 && state.frames_in_flight.front() == Some(&frame),
            "Unexpected decoded-frame acknowledgement"
        );
        state.frames_in_flight.pop_front();
        self.changed.notify_one();
        Ok(())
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
                let id = item.response.surface.map_or(0, |key| key.id);
                let revision = item.response.scene_revision;
                state.updates.retain(|key, value| {
                    *key == 0
                        || value.response.scene_revision > revision
                        || item
                            .response
                            .surfaces
                            .iter()
                            .any(|surface| Some(surface.key) == value.response.surface)
                });
                let live = state.updates.keys().copied().collect::<Vec<_>>();
                state.update_order.retain(|key| live.contains(key));
                for pending in state
                    .updates
                    .values_mut()
                    .filter(|p| p.response.scene_revision < revision)
                {
                    pending.response.scene_revision = revision;
                    pending.response.surfaces = item.response.surfaces.clone();
                }
                if !state.updates.contains_key(&id) {
                    state.update_order.push_back(id);
                }

                // Metadata-only updates must not erase the only pending image
                // of a static APP. Suspended/invalid source updates do erase it.
                if item.pixels.is_empty()
                    && item.response.status == "streaming"
                    && let Some(previous) = state.updates.get_mut(&id)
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
                        new.capture_stages = old.capture_stages.clone();
                    }
                }
                state.updates.insert(id, item);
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
            let available =
                state.frame_window == 0 || state.frames_in_flight.len() < state.frame_window;
            // Input acknowledgements, standalone metadata and auxiliary surfaces
            // bypass video credit. The pending main image keeps coalescing.
            if let Some(position) = state.update_order.iter().position(|id| {
                *id != 0 || available || state.updates.get(id).is_none_or(|u| u.pixels.is_empty())
            }) {
                let id = state.update_order.remove(position).unwrap();
                let Some(update) = state.updates.remove(&id) else {
                    continue;
                };
                if id == 0 && !update.pixels.is_empty() && state.frame_window > 0 {
                    state.frames_in_flight.push_back(update.response.frame_id);
                }
                return Some(update);
            }
            state = self.changed.wait(state).unwrap();
        }
    }
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.updates.clear();
        state.update_order.clear();
        state.acknowledgements.clear();
        state.frames_in_flight.clear();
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
    #[test]
    fn decoded_credit_bounds_images_without_blocking_input_and_rejects_stale_acks() {
        let queue = Outbox::new(4);
        queue.set_frame_window(2);
        for id in 1..=2 {
            queue.push(item(ResponseKind::Update, id, true)).unwrap();
            assert_eq!(queue.take().unwrap().response.frame_id, id);
        }
        for id in 3..=8 {
            queue.push(item(ResponseKind::Update, id, true)).unwrap();
        }
        queue.push(item(ResponseKind::Ack, 9, false)).unwrap();
        assert_eq!(queue.take().unwrap().response.seq, 9);
        assert!(queue.acknowledge_frame(2).is_err());
        assert!(queue.acknowledge_frame(0).is_err());
        queue.acknowledge_frame(1).unwrap();
        assert_eq!(queue.take().unwrap().response.frame_id, 8);
        assert!(queue.acknowledge_frame(1).is_err());
        queue.acknowledge_frame(2).unwrap();
        queue.acknowledge_frame(8).unwrap();
        assert!(queue.acknowledge_frame(8).is_err());
    }

    #[test]
    fn credit_wait_wakes_on_disconnect() {
        let queue = Outbox::new(4);
        queue.set_frame_window(1);
        queue.push(item(ResponseKind::Update, 1, true)).unwrap();
        queue.take().unwrap();
        queue.push(item(ResponseKind::Update, 2, true)).unwrap();
        let waiting = queue.clone();
        let worker = std::thread::spawn(move || waiting.take().is_none());
        queue.close();
        assert!(worker.join().unwrap());
    }

    #[test]
    fn auxiliary_images_and_suspended_metadata_bypass_exhausted_credit() {
        let queue = Outbox::new(4);
        queue.set_frame_window(1);
        queue.push(item(ResponseKind::Update, 1, true)).unwrap();
        queue.take().unwrap();
        queue.push(item(ResponseKind::Update, 2, true)).unwrap();
        let menu = surface(1, 1);
        let mut popup = item(ResponseKind::Update, 3, true);
        popup.response.surfaces = vec![menu.clone()];
        popup.response.surface = Some(menu.key);
        queue.push(popup).unwrap();
        assert_eq!(queue.take().unwrap().response.surface, Some(menu.key));
        let mut suspended = item(ResponseKind::Update, 4, false);
        suspended.response.status = "suspended".into();
        queue.push(suspended).unwrap();
        assert!(queue.take().unwrap().pixels.is_empty());
        queue.close();
    }
    fn item(kind: ResponseKind, seq: u64, pixels: bool) -> Outbound {
        Outbound {
            response: Response {
                ime: None,
                scene_revision: 0,
                surfaces: vec![],
                surface: None,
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
            pixels: (if pixels { vec![seq as u8; 4] } else { vec![] }).into(),
        }
    }
    fn surface(id: u64, generation: u64) -> crate::remote_wire::SurfaceInfo {
        crate::remote_wire::SurfaceInfo {
            key: crate::remote_wire::SurfaceKey { id, generation },
            pid: 1,
            hwnd: 100,
            owner: 2,
            rect: [0, 0, 1, 1],
            dpi: 96,
            title: String::new(),
            enabled: true,
            no_activate: true,
            focused: false,
            ready: true,
            maximized: false,
        }
    }
    #[test]
    fn auxiliary_images_coalesce_independently_and_expire_with_their_geometry() {
        let queue = Outbox::new(4);
        let menu = surface(1, 1);
        let mut main = item(ResponseKind::Update, 1, true);
        main.response.scene_revision = 1;
        main.response.surfaces = vec![menu.clone()];
        queue.push(main).unwrap();
        let mut popup = item(ResponseKind::Update, 2, true);
        popup.response.scene_revision = 1;
        popup.response.surfaces = vec![menu.clone()];
        popup.response.surface = Some(menu.key);
        queue.push(popup).unwrap();
        let mut metadata = item(ResponseKind::Update, 3, false);
        metadata.response.scene_revision = 1;
        metadata.response.surfaces = vec![menu.clone()];
        queue.push(metadata).unwrap();
        assert_eq!(
            queue.take().unwrap().pixels.read().unwrap().as_ref(),
            vec![1; 4]
        );
        assert_eq!(
            queue.take().unwrap().pixels.read().unwrap().as_ref(),
            vec![2; 4]
        );
        let mut old = item(ResponseKind::Update, 4, true);
        old.response.scene_revision = 1;
        old.response.surfaces = vec![menu.clone()];
        old.response.surface = Some(menu.key);
        queue.push(old).unwrap();
        let mut resized = item(ResponseKind::Update, 5, false);
        resized.response.scene_revision = 2;
        resized.response.surfaces = vec![surface(1, 2)];
        queue.push(resized).unwrap();
        assert!(queue.take().unwrap().response.surface.is_none());
        assert!(queue.state.lock().unwrap().updates.is_empty());
        // Reusing the native HWND must not reuse the destroyed surface identity.
        let mut old = item(ResponseKind::Update, 6, true);
        old.response.scene_revision = 3;
        old.response.surfaces = vec![menu.clone()];
        old.response.surface = Some(menu.key);
        queue.push(old).unwrap();
        let mut recreated = item(ResponseKind::Update, 7, false);
        recreated.response.scene_revision = 4;
        recreated.response.surfaces = vec![surface(2, 1)];
        queue.push(recreated).unwrap();
        assert!(queue.take().unwrap().response.surface.is_none());
        assert!(queue.state.lock().unwrap().updates.is_empty());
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
        assert_eq!(
            queue.take().unwrap().pixels.read().unwrap().as_ref(),
            vec![50; 4]
        );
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
        assert_eq!(merged.pixels.read().unwrap().as_ref(), vec![1; 4]);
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
        assert_eq!(update.pixels.read().unwrap().as_ref(), vec![3; 4]);
        assert_eq!(update.response.geometry.unwrap().generation, 2);
    }
}
