//! Fixed capture-process slots and one pending picture per live attachment.
//! A slow network connection consumes bounded per-view credit, never another
//! view's last image. Failed native workers are not restarted or reused.

use super::*;
use tokio::sync::mpsc::error::TrySendError;

pub(super) const MAX_VIEWS: usize = anyremote_session::MAX_MAPPED_WINDOWS;

#[derive(PartialEq, Eq)]
struct MappingSignature {
    mapping: anyremote_session::media::ViewMapping,
    size: [u32; 2],
}

fn mapping_signature(
    mapping: &anyremote_session::media::ViewMapping,
    size: [u32; 2],
) -> MappingSignature {
    let mut normalized = mapping.clone();
    if let anyremote_session::media::ViewMapping::Window { surfaces, .. } = &mut normalized {
        for surface in surfaces {
            surface.capture_timestamp_100ns = 0;
        }
    }
    MappingSignature {
        mapping: normalized,
        size,
    }
}

struct Pending {
    connection: u64,
    mapping: ServerEvent,
    frame: VideoFrame,
}
struct Slot {
    worker: Rc<RefCell<MediaProcess>>,
    attachment: Option<u64>,
    failed: bool,
    pending: Option<Pending>,
    last_control_mapping: Option<MappingSignature>,
}

pub(super) struct Routes {
    pub(super) detached_hit: Option<(u64, u64, RequestId)>,
    slots: Vec<Slot>,
    cursor: usize,
    software: bool,
    diagnostics: bool,
    video_codec: anyremote_session::media::VideoCodec,
    rate_scale_pct: u8,
    thread_id: u32,
}

impl Routes {
    #[cfg(test)]
    pub(super) fn add_test_worker(&mut self, worker: Rc<RefCell<MediaProcess>>) {
        assert!(self.slots.len() < MAX_VIEWS);
        self.slots.push(Slot {
            worker,
            attachment: None,
            failed: false,
            pending: None,
            last_control_mapping: None,
        });
    }
    pub(super) fn new(
        primary: Rc<RefCell<MediaProcess>>,
        software: bool,
        diagnostics: bool,
        thread_id: u32,
    ) -> Self {
        Self {
            detached_hit: None,
            slots: vec![Slot {
                worker: primary,
                attachment: None,
                failed: false,
                pending: None,
                last_control_mapping: None,
            }],
            cursor: 0,
            software,
            diagnostics,
            video_codec: anyremote_session::media::VideoCodec::H264,
            rate_scale_pct: 100,
            thread_id,
        }
    }

    pub(super) fn set_bitrate_scale(&mut self, scale_pct: u8) {
        let clamped = scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
        self.rate_scale_pct = clamped;
        for slot in &self.slots {
            if !slot.failed
                && let Err(error) = slot.worker.borrow_mut().set_bitrate_scale(clamped)
            {
                crate::diagnostic!("media bitrate scale: {error:#}");
            }
        }
    }

    pub(super) fn set_video_codec(&mut self, codec: anyremote_session::media::VideoCodec) {
        self.video_codec = codec;
        for slot in &self.slots {
            if !slot.failed
                && let Err(error) = slot.worker.borrow_mut().set_video_codec(codec)
            {
                crate::diagnostic!("media video codec: {error:#}");
            }
        }
    }

    pub(super) fn acquire(&mut self) -> Result<Rc<RefCell<MediaProcess>>> {
        // Reclaim failed slots only once their terminated child process has
        // actually exited so a transient WGC Close() hang on one retired window
        // never permanently leaks route capacity.
        self.slots.retain(|slot| {
            !(slot.failed
                && slot.attachment.is_none()
                && slot.worker.borrow_mut().is_reclaimable_failed())
        });

        // Prefer a slot whose previous `Configure(None)` teardown has already
        // completed. Reusing a slot still executing WGC teardown would queue
        // the new window behind a potentially hung Close().
        if let Some(slot) = self.slots.iter().find(|slot| {
            slot.attachment.is_none() && !slot.failed && !slot.worker.borrow().has_inflight_work()
        }) {
            return Ok(slot.worker.clone());
        }

        if self.slots.len() < MAX_VIEWS {
            let worker = Rc::new(RefCell::new(MediaProcess::new(
                self.software,
                self.diagnostics,
                self.thread_id,
                WAKE,
            )?));
            if self.rate_scale_pct != 100 {
                let _ = worker.borrow_mut().set_bitrate_scale(self.rate_scale_pct);
            }
            if self.video_codec != anyremote_session::media::VideoCodec::H264 {
                let _ = worker.borrow_mut().set_video_codec(self.video_codec);
            }
            self.slots.push(Slot {
                worker: worker.clone(),
                attachment: None,
                failed: false,
                pending: None,
                last_control_mapping: None,
            });
            return Ok(worker);
        }

        if let Some(slot) = self
            .slots
            .iter()
            .find(|slot| slot.attachment.is_none() && !slot.failed)
        {
            return Ok(slot.worker.clone());
        }

        anyhow::bail!("capture process capacity reached; failed slots require host restart");
    }

    /// Pre-warm one standby media worker in the background when the first real
    /// view occupies the only slot so the first tray popup or second window
    /// never pays cold child-process + D3D11 + WGC startup latency on click.
    #[cfg(not(test))]
    pub(super) fn warm_standby(&mut self) {
        if self.slots.len() >= MAX_VIEWS
            || self
                .slots
                .iter()
                .any(|slot| slot.attachment.is_none() && !slot.failed)
        {
            return;
        }
        let Ok(worker) = MediaProcess::new(self.software, self.diagnostics, self.thread_id, WAKE)
        else {
            return;
        };
        let worker = Rc::new(RefCell::new(worker));
        if self.rate_scale_pct != 100 {
            let _ = worker.borrow_mut().set_bitrate_scale(self.rate_scale_pct);
        }
        if self.video_codec != anyremote_session::media::VideoCodec::H264 {
            let _ = worker.borrow_mut().set_video_codec(self.video_codec);
        }
        self.slots.push(Slot {
            worker,
            attachment: None,
            failed: false,
            pending: None,
            last_control_mapping: None,
        });
    }

    pub(super) fn bind(
        &mut self,
        attachment: u64,
        worker: &Rc<RefCell<MediaProcess>>,
    ) -> Result<()> {
        ensure!(
            !self
                .slots
                .iter()
                .any(|slot| slot.attachment == Some(attachment)),
            "duplicate media attachment"
        );
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| Rc::ptr_eq(&slot.worker, worker))
            .context("unregistered media process")?;
        ensure!(
            slot.attachment.is_none() && !slot.failed,
            "media process is unavailable"
        );
        slot.attachment = Some(attachment);
        slot.pending = None;
        slot.last_control_mapping = None;
        Ok(())
    }

    pub(super) fn retire(&mut self, attachment: u64) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.attachment == Some(attachment))
        {
            slot.attachment = None;
            slot.pending = None;
            slot.last_control_mapping = None;
        }
    }

    pub(super) fn worker(&self, attachment: u64) -> Option<Rc<RefCell<MediaProcess>>> {
        self.slots
            .iter()
            .find(|slot| slot.attachment == Some(attachment) && !slot.failed)
            .map(|slot| slot.worker.clone())
    }

    fn viewport_barrier(&mut self, attachment: u64, stream: &mut WindowStream) -> Result<u64> {
        self.scene_barrier(attachment, || stream.viewport_barrier())
    }

    fn frame_barrier(&mut self, attachment: u64, stream: &mut WindowStream) -> Result<u64> {
        self.scene_barrier(attachment, || stream.frame_barrier())
    }

    fn drag_visual(
        &mut self,
        attachment: u64,
        stream: &mut WindowStream,
        visual: Option<crate::media_ipc::DragVisualSpec>,
    ) -> Result<()> {
        if stream.drag_visual() == visual {
            return Ok(());
        }
        self.scene_barrier(attachment, || stream.set_drag_visual(visual))?;
        crate::diagnostic!(
            "{}",
            serde_json::json!({"event": "window_drag_visual", "attachment": attachment, "visual": visual})
        );
        Ok(())
    }

    fn scene_barrier<T>(
        &mut self,
        attachment: u64,
        update: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.attachment == Some(attachment))
            .context("media attachment retired before capture barrier")?;
        // Take before either fallible operation: even a failed scene update
        // must not leave an old mapping/picture available to a later flush.
        // This is only route-held credit; a frame already sent to the network
        // still owns its ordinary MediaSent acknowledgement.
        let discarded = slot.pending.take().is_some();
        slot.last_control_mapping = None;
        let refreshed = update();
        let credited = if discarded {
            slot.worker.borrow_mut().sent(attachment, false)
        } else {
            Ok(())
        };
        let floor = refreshed?;
        credited?;
        Ok(floor)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter(|slot| !slot.failed)
            .filter_map(|slot| slot.worker.borrow().deadline())
            .min()
    }

    pub(super) fn summary(&self, active: Option<u64>) -> String {
        self.slots
            .iter()
            .filter(|slot| slot.attachment.is_some() || slot.failed)
            .map(|slot| {
                format!(
                    "att={:?}(act={} pend={} fail={} {})",
                    slot.attachment,
                    slot.attachment.is_some() && slot.attachment == active,
                    slot.pending.is_some(),
                    slot.failed,
                    slot.worker.borrow().status_summary(),
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub(super) fn has_pending_work(&self) -> bool {
        self.slots
            .iter()
            .filter(|slot| !slot.failed)
            .any(|slot| slot.pending.is_some() || slot.worker.borrow().has_pending_work())
    }

    pub(super) fn take(&mut self) -> Vec<(Option<u64>, Result<Output>)> {
        let mut output = Vec::new();
        for slot in self.slots.iter_mut().filter(|slot| !slot.failed) {
            if slot.pending.is_some() {
                continue;
            }
            match slot.worker.borrow_mut().take() {
                Ok(Some(value)) => output.push((slot.attachment, Ok(value))),
                Ok(None) => {}
                Err(error) => {
                    slot.failed = true;
                    slot.pending = None;
                    output.push((slot.attachment, Err(error)));
                }
            }
        }
        output
    }

    pub(super) fn queue(
        &mut self,
        connection: u64,
        mapping: ServerEvent,
        frame: VideoFrame,
    ) -> Result<()> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.attachment == Some(frame.header.attachment))
            .context("media attachment retired")?;
        ensure!(
            !slot.failed && slot.pending.is_none(),
            "media view exceeded its single-picture credit"
        );
        slot.pending = Some(Pending {
            connection,
            mapping,
            frame,
        });
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        clients: &HashMap<u64, Client>,
        active: Option<u64>,
    ) -> Vec<u64> {
        let mut failed = Vec::new();
        let count = self.slots.len();
        if count == 0 {
            return failed;
        }
        let active_index = active.and_then(|id| {
            self.slots
                .iter()
                .position(|slot| slot.attachment == Some(id))
        });
        let try_send_slot = |slot: &mut Slot, high_priority: bool, failed: &mut Vec<u64>| -> bool {
            let Some(pending) = slot.pending.as_ref() else {
                return false;
            };
            let connection = pending.connection;
            let Some(client) = clients.get(&connection) else {
                slot.pending = None;
                return false;
            };
            match client.media.try_reserve() {
                Ok(permit) => {
                    let pending = slot.pending.take().expect("pending frame checked");
                    // Emit `ServerEvent::Mapping` on the reliable control
                    // stream only when a frame is a keyframe, follows a scene
                    // barrier, carries a drag/resize mark, or changes window/
                    // surface geometry or size. Steady-state delta frames
                    // already carry their exact `mapping_id` and `ViewMapping`
                    // inside `VideoFrame.header`, avoiding ~96 redundant JSON
                    // control messages and GUI wakes per second.
                    let control_update = match &pending.mapping {
                        ServerEvent::Mapping {
                            root_drag,
                            root_resize,
                            mapping,
                            size,
                            ..
                        } => {
                            let sig = mapping_signature(mapping, *size);
                            let emit = pending.frame.header.keyframe
                                || root_drag.is_some()
                                || root_resize.is_some()
                                || slot.last_control_mapping.as_ref() != Some(&sig);
                            emit.then_some(sig)
                        }
                        _ => None,
                    };
                    if let Some(sig) = control_update {
                        if client
                            .events
                            .try_send(Outbound::Control(pending.mapping))
                            .is_ok()
                        {
                            slot.last_control_mapping = Some(sig);
                            permit.send(VideoTx::Frame(Box::new(VideoDelivery {
                                frame: pending.frame,
                                high_priority,
                            })));
                            true
                        } else {
                            let _ = client.cancellation.cancel();
                            failed.push(connection);
                            false
                        }
                    } else {
                        permit.send(VideoTx::Frame(Box::new(VideoDelivery {
                            frame: pending.frame,
                            high_priority,
                        })));
                        true
                    }
                }
                Err(TrySendError::Full(_)) => false,
                Err(TrySendError::Closed(_)) => {
                    failed.push(connection);
                    false
                }
            }
        };
        // Always flush the focused/active attachment first so parked background
        // windows cannot starve the window the user is actively interacting with.
        if let Some(index) = active_index {
            let _ = try_send_slot(&mut self.slots[index], true, &mut failed);
        }
        let start = self.cursor;
        for offset in 0..count {
            let index = (start + offset) % count;
            if active_index == Some(index) {
                continue;
            }
            if try_send_slot(&mut self.slots[index], false, &mut failed) {
                self.cursor = (index + 1) % count;
            }
        }
        failed.sort_unstable();
        failed.dedup();
        failed
    }

    pub(super) fn shutdown(&mut self) {
        for slot in &mut self.slots {
            slot.pending = None;
            if let Err(error) = slot.worker.borrow_mut().shutdown() {
                crate::diagnostic!("media view teardown: {error:#}");
            }
        }
    }
}

#[cfg(test)]
#[path = "media_routes_tests.rs"]
mod tests;

impl Runtime {
    fn refresh_drag_visual(&mut self) {
        let allowed = self.ordinary_desktop_ready()
            && self.observation_recovery.is_none()
            && self.catalog_fault.is_none()
            && !self.viewport.busy();
        let lease = self.state.snapshot().lease;
        let mut failed = Vec::new();
        if let Some(active) = &mut self.active
            && let ViewResources::Window(view) = &mut active.view
        {
            let id = active.identity.id;
            let visual = view
                .drag_visual_press
                .filter(|_| allowed && lease == (LeaseState::Held { attachment: id }))
                .and_then(|press| {
                    view.input
                        .drag_visual()
                        .map(|v| crate::media_ipc::DragVisualSpec {
                            detached: press.detached.then_some(id),
                            press: press.down.get(),
                            hwnd: v.hwnd.0 as usize as u64,
                            pid: v.pid,
                            thread_id: v.thread_id,
                        })
                });
            if let Some(old) = view
                .stream
                .drag_visual()
                .filter(|s| s.detached.is_some() && Some(*s) != visual)
                && let Some(client) = self.clients.get(&active.identity.connection_id)
            {
                let clear = anyremote_session::drag_feedback::Packet::end(id, old.press);
                if view
                    .drag_visual_press
                    .is_some_and(|p| p.down.get() == old.press)
                {
                    client.events.publish_visual_sample(clear);
                } else {
                    client.events.publish_feedback(clear);
                }
            }
            if let Err(error) = self.media_routes.drag_visual(id, &mut view.stream, visual) {
                failed.push((id, error));
            }
        }
        // A selection change may park a view earlier in this actor turn.
        for (&id, view) in &mut self.parallel.parked {
            if let Some(old) = view.stream.drag_visual().filter(|s| s.detached.is_some())
                && let Some(client) = self.clients.get(&view.identity.connection_id)
            {
                let clear = anyremote_session::drag_feedback::Packet::end(id, old.press);
                client.events.publish_feedback(clear);
            }
            if let Err(error) = self.media_routes.drag_visual(id, &mut view.stream, None) {
                failed.push((id, error));
            }
        }
        for (id, error) in failed {
            self.retire_view_unsolicited(
                id,
                RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
            );
        }
    }

    pub(super) fn window_capture_barrier(
        &mut self,
        connection: u64,
        attachment: u64,
    ) -> Result<u64> {
        self.require_selected(connection, attachment)?;
        let floor = {
            let stream = &mut self
                .active
                .as_mut()
                .context("window attachment retired before capture barrier")?
                .view
                .window_mut()?
                .stream;
            self.media_routes.viewport_barrier(attachment, stream)?
        };
        self.advance_input_scene("window capture barrier");
        Ok(floor)
    }

    pub(super) fn window_frame_barrier(&mut self, connection: u64, attachment: u64) -> Result<u64> {
        self.require_selected(connection, attachment)?;
        let floor = {
            let stream = &mut self
                .active
                .as_mut()
                .context("window attachment retired before frame barrier")?
                .view
                .window_mut()?
                .stream;
            self.media_routes.frame_barrier(attachment, stream)?
        };
        self.advance_input_scene("window frame barrier");
        Ok(floor)
    }

    pub(super) fn video_views(&mut self) {
        self.refresh_drag_visual();
        for (owner, output) in self.media_routes.take() {
            let Some(attachment) = owner else {
                if let Err(error) = output {
                    crate::diagnostic!("idle media slot failed: {error:#}");
                }
                continue;
            };
            let output = match output {
                Ok(output) => output,
                Err(error) => {
                    self.retire_view_unsolicited(
                        attachment,
                        RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
                    );
                    continue;
                }
            };
            if let Output::Feedback(revision, packet) = output {
                if let Some(active) = self.active.as_ref().filter(|a| {
                    a.identity.id == attachment && attachment == packet.header.attachment
                }) && active
                    .view
                    .window()
                    .ok()
                    .and_then(|w| w.stream.feedback_source(revision))
                    .is_some_and(|s| s.detached.is_some() && s.press == packet.header.press)
                    && let Some(client) = self.clients.get(&active.identity.connection_id)
                {
                    client.events.publish_visual_sample(packet);
                }
                continue;
            }
            let unstable = self.observation_recovery.is_some() || self.catalog_fault.is_some();
            let result = (|| -> Result<Option<(u64, ServerEvent, VideoFrame)>> {
                let Some(mut view) = self.view_mut(attachment) else {
                    return Ok(None);
                };
                match output {
                    Output::Frame { revision, frame } if frame.header.attachment == attachment => {
                        if unstable && view.is_window() {
                            view.sent(false);
                            return Ok(None);
                        }
                        Ok(view.complete(revision, *frame)?.map(|(mapping, frame)| {
                            (view.identity().connection_id, mapping, frame)
                        }))
                    }
                    Output::Invalidated {
                        attachment: id,
                        revision,
                    } if id == attachment => {
                        if view.invalidated(revision)? {
                            self.retire_view_unsolicited(
                                attachment,
                                RetirementReason::SourceClosed,
                            );
                        }
                        self.observed = 0;
                        self.force_catalog_observe = true;
                        native::wake_thread(self.thread_id, WAKE);
                        Ok(None)
                    }
                    _ => Ok(None), // Retired scene from a now-reused process slot.
                }
            })();
            match result {
                Ok(Some((connection, mut mapping, frame))) => {
                    self.mark_root_drag(connection, &mut mapping);
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|view| view.identity.id == attachment)
                    {
                        self.confirm_viewport_frame(&frame);
                    }
                    if self.view(attachment).is_none() {
                        continue;
                    }
                    if let Err(error) = self.media_routes.queue(connection, mapping, frame) {
                        self.retire_view_unsolicited(
                            attachment,
                            RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
                        );
                    }
                }
                Ok(None) => {}
                Err(error)
                    if matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::StateChanged)
                    ) => {}
                Err(error)
                    if matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(
                            anyremote_windows_control::Error::Closed
                                | anyremote_windows_control::Error::StaleTarget
                        )
                    ) =>
                {
                    self.retire_view_unsolicited(attachment, RetirementReason::SourceClosed);
                    self.observed = 0;
                    self.force_catalog_observe = true;
                }
                Err(error) => self.retire_view_unsolicited(
                    attachment,
                    RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
                ),
            }
        }
        self.sync_drag_video_focus(None);
        let effective_video_focus = self
            .drag_boosted_attachment
            .or_else(|| self.active.as_ref().map(|view| view.identity.id));
        self.failed_clients.extend(
            self.media_routes
                .flush(&self.clients, effective_video_focus),
        );
    }
}
