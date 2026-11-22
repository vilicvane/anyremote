//! Fixed capture-process slots and one pending picture per live attachment.
//! A slow network connection consumes bounded per-view credit, never another
//! view's last image. Failed native workers are not restarted or reused.

use super::*;
use tokio::sync::mpsc::error::TrySendError;

pub(super) const MAX_VIEWS: usize = 4;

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
}

pub(super) struct Routes {
    slots: Vec<Slot>,
    cursor: usize,
    software: bool,
    diagnostics: bool,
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
        });
    }
    pub(super) fn new(
        primary: Rc<RefCell<MediaProcess>>,
        software: bool,
        diagnostics: bool,
        thread_id: u32,
    ) -> Self {
        Self {
            slots: vec![Slot {
                worker: primary,
                attachment: None,
                failed: false,
                pending: None,
            }],
            cursor: 0,
            software,
            diagnostics,
            thread_id,
        }
    }

    pub(super) fn acquire(&mut self) -> Result<Rc<RefCell<MediaProcess>>> {
        if let Some(slot) = self
            .slots
            .iter()
            .find(|slot| slot.attachment.is_none() && !slot.failed)
        {
            return Ok(slot.worker.clone());
        }
        ensure!(
            self.slots.len() < MAX_VIEWS,
            "capture process capacity reached; failed slots require host restart"
        );
        let worker = Rc::new(RefCell::new(MediaProcess::new(
            self.software,
            self.diagnostics,
            self.thread_id,
            WAKE,
        )?));
        self.slots.push(Slot {
            worker: worker.clone(),
            attachment: None,
            failed: false,
            pending: None,
        });
        Ok(worker)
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
        }
    }

    pub(super) fn worker(&self, attachment: u64) -> Option<Rc<RefCell<MediaProcess>>> {
        self.slots
            .iter()
            .find(|slot| slot.attachment == Some(attachment) && !slot.failed)
            .map(|slot| slot.worker.clone())
    }

    fn viewport_barrier(&mut self, attachment: u64, stream: &mut WindowStream) -> Result<u64> {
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
        let refreshed = stream.viewport_barrier();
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

    pub(super) fn take(&mut self) -> Vec<(Option<u64>, Result<Output>)> {
        let mut output = Vec::new();
        for slot in self.slots.iter_mut().filter(|slot| !slot.failed) {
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

    pub(super) fn flush(&mut self, clients: &HashMap<u64, Client>) -> Vec<u64> {
        let mut failed = Vec::new();
        let count = self.slots.len();
        let start = self.cursor;
        for offset in 0..count {
            let index = (start + offset) % count;
            let slot = &mut self.slots[index];
            let Some(pending) = slot.pending.as_ref() else {
                continue;
            };
            let connection = pending.connection;
            let Some(client) = clients.get(&connection) else {
                slot.pending = None;
                continue;
            };
            match client.media.try_reserve() {
                Ok(permit) => {
                    let pending = slot.pending.take().expect("pending frame checked");
                    // The mapping goes first on the reliable control channel;
                    // the frame owns a distinct bounded video-channel permit.
                    if client
                        .events
                        .try_send(Outbound::Control(pending.mapping))
                        .is_ok()
                    {
                        permit.send(pending.frame);
                        self.cursor = (index + 1) % count;
                    } else {
                        let _ = client.cancellation.cancel();
                        failed.push(connection);
                    }
                }
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(_)) => {
                    failed.push(connection);
                }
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
    pub(super) fn window_capture_barrier(
        &mut self,
        connection: u64,
        attachment: u64,
    ) -> Result<u64> {
        self.require_selected(connection, attachment)?;
        let stream = &mut self
            .active
            .as_mut()
            .context("window attachment retired before capture barrier")?
            .view
            .window_mut()?
            .stream;
        self.media_routes.viewport_barrier(attachment, stream)
    }

    pub(super) fn video_views(&mut self) {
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
                }
                Err(error) => self.retire_view_unsolicited(
                    attachment,
                    RetirementReason::Failure(Self::failure(ErrorCode::Codec, error)),
                ),
            }
        }
        self.failed_clients
            .extend(self.media_routes.flush(&self.clients));
    }
}
