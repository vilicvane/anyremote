//! A mode action belongs to one selected source root. Its correlated reply is
//! the observed show state; a minimized window need not produce video.
use super::*;
use anyremote_session::{WindowMode, WindowModeAction};

pub(crate) mod native;

/// Admission ended before a native write. The existing mapping remains usable.
#[derive(Debug)]
pub(super) struct NotApplied(pub(super) anyhow::Error);
impl std::fmt::Display for NotApplied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NotApplied {}

#[derive(Clone, Copy)]
pub(super) struct Request {
    connection: u64,
    id: RequestId,
    attachment: u64,
    generation: u64,
    action: WindowModeAction,
    pub(super) deadline: Instant,
    next_retry: Option<Instant>,
    submitted: bool,
}

impl Request {
    pub(super) fn wake_at(self) -> Instant {
        self.next_retry
            .map_or(self.deadline, |retry| retry.min(self.deadline))
    }
}

fn is_transient_mode_observation(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<anyremote_windows_control::Error>(),
        Some(anyremote_windows_control::Error::StateChanged)
    )
}

impl Runtime {
    pub(super) fn begin_window_mode(
        &mut self,
        connection: u64,
        id: RequestId,
        attachment: u64,
        generation: u64,
        action: WindowModeAction,
    ) -> Result<()> {
        self.require_selected(connection, attachment)?;
        if self.viewport.busy() || self.activation.is_some() {
            return Err(viewport::ViewportBusy("window is changing").into());
        }
        if let Err(error) = self.require_observed() {
            if self.window_revision_advanced() {
                self.require_observed()?;
            } else {
                return Err(error);
            }
        }
        let target = self.mode_target(connection, attachment)?;
        ensure!(
            self.authority.check_placement_cleanup()?,
            "original window placement grant expired"
        );
        if let Err(error) = self.admit_mode_generation(&target, generation) {
            if is_transient_mode_observation(&error) {
                self.admit_mode_generation(&target, generation)?;
            } else {
                return Err(error);
            }
        }
        self.advance_input_scene("window mode started");
        self.viewport.mode_request = Some(Request {
            connection,
            id,
            attachment,
            generation,
            action,
            // Bound the network wait. An entered native call retains its
            // cleanup owner beyond this deadline, just like a viewport resize.
            deadline: Instant::now() + Duration::from_secs(5),
            next_retry: None,
            submitted: false,
        });
        self.release_view();
        self.advance_window_mode();
        Ok(())
    }

    pub(super) fn mode_target(&self, connection: u64, attachment: u64) -> Result<TrackedWindow> {
        self.require_selected(connection, attachment)?;
        ensure!(
            self.authority.allowed() && self.ordinary_desktop_ready(),
            "window mode authority expired"
        );
        let view = self
            .active
            .as_ref()
            .context("window mode attachment retired")?;
        let target = &view.view.window()?.target;
        let member = self
            .catalog
            .members
            .get(&target.id().value())
            .context("window left authorized directory")?;
        ensure!(
            member.role == WindowRole::Independent && member.target.id() == target.id(),
            "window mode needs an independent root"
        );
        let current = target.snapshot_settled()?;
        ensure!(
            current.visible && current.enabled,
            "source window is hidden or disabled"
        );
        Ok(target.clone())
    }

    pub(super) fn advance_window_mode(&mut self) {
        let Some(request) = self.viewport.mode_request else {
            return;
        };
        let result = self.apply_window_mode(request);
        // Reconciliation can retire the view (and settle this request).
        if self.viewport.mode_request.is_none() {
            return;
        }
        match result {
            Ok(None) => {}
            Ok(Some(mode)) => {
                self.viewport.mode_request = None;
                self.control_event(
                    request.connection,
                    ServerEvent::WindowModeResult {
                        request_id: request.id,
                        attachment: request.attachment,
                        generation: request.generation,
                        mode,
                    },
                );
            }
            Err(error) => {
                self.advance_input_scene("window mode failed");
                let submitted = self
                    .viewport
                    .mode_request
                    .take()
                    .is_some_and(|r| r.submitted);
                let cause = error.downcast_ref::<NotApplied>().map_or(&error, |e| &e.0);
                let failure = Self::failure(control_error_code(cause), format!("{error:#}"));
                crate::diagnostic!(
                    "window mode failed: attachment={} request={} action={:?} submitted={} code={:?} error={:#}",
                    request.attachment,
                    request.id.get(),
                    request.action,
                    submitted,
                    failure.code,
                    error
                );
                self.control_event(
                    request.connection,
                    ServerEvent::Error {
                        request_id: request.id,
                        attachment: Some(request.attachment),
                        error: failure.clone(),
                    },
                );
                if submitted && !error.is::<NotApplied>() {
                    self.retire_unsolicited(RetirementReason::Failure(failure));
                }
            }
        }
    }

    fn apply_window_mode(&mut self, request: Request) -> Result<Option<WindowMode>> {
        let now = Instant::now();
        ensure!(now < request.deadline, "window mode confirmation timed out");
        if let Some(slot) = self.viewport.mode_request.as_mut() {
            slot.next_retry = None;
        }
        self.require_selected(request.connection, request.attachment)?;
        if !request.submitted {
            if self.poll_cleanup(false) != CleanupResult::Complete {
                return Ok(None);
            }
            if let Err(error) = self.require_observed() {
                if is_transient_mode_observation(&error) {
                    if let Some(slot) = self.viewport.mode_request.as_mut() {
                        slot.next_retry = Some(now + Duration::from_millis(10));
                    }
                    return Ok(None);
                }
                return Err(error);
            }
            let target = self.mode_target(request.connection, request.attachment)?;
            let permit = self.authority.mode_permit(false)?;
            if let Err(error) = self.submit_mode_action(&target, request.action, permit) {
                if is_transient_mode_observation(&error) {
                    if let Some(slot) = self.viewport.mode_request.as_mut() {
                        slot.next_retry = Some(now + Duration::from_millis(10));
                    }
                    return Ok(None);
                }
                return Err(error);
            }
            self.viewport
                .mode_request
                .as_mut()
                .context("window mode request retired")?
                .submitted = true;
        }
        let Some(mode) = self.poll_mode_action()? else {
            // If the worker already finished and actor-side inspect hit a
            // transient StateChanged, schedule a short wake instead of sleeping
            // until the 5-second request deadline.
            if !self.mode_worker_busy()
                && let Some(slot) = self.viewport.mode_request.as_mut()
            {
                slot.next_retry = Some(now + Duration::from_millis(10));
            }
            return Ok(None);
        };
        // Retire mapping IDs and cached capture pixels even through a fast
        // minimize/restore round trip that happens to yield identical bounds.
        self.window_capture_barrier(request.connection, request.attachment)?;
        Ok(Some(mode))
    }

    pub(super) fn cancel_window_mode(&mut self, connection: u64, attachment: u64) {
        self.cancel_window_mode_inner(connection, attachment, true);
    }

    pub(super) fn cancel_window_mode_preserving_scene(&mut self, connection: u64, attachment: u64) {
        self.cancel_window_mode_inner(connection, attachment, false);
    }

    fn cancel_window_mode_inner(&mut self, connection: u64, attachment: u64, advance_scene: bool) {
        if self
            .viewport
            .mode_request
            .is_some_and(|r| (r.connection, r.attachment) == (connection, attachment))
        {
            if advance_scene {
                self.advance_input_scene("window mode cancelled");
            }
            let request = self
                .viewport
                .mode_request
                .take()
                .expect("matched mode request");
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id: request.id,
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::SourceClosed, "window mode attachment retired"),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_timeout_and_detach_each_settle_only_the_original_request() {
        let (mut host, _peer, mut events, _) =
            crate::runtime::cleanup::tests::broker_runtime(false, false);
        while events.try_recv().is_ok() {}
        let waiting = Request {
            connection: 1,
            id: RequestId::new(130).unwrap(),
            attachment: 3,
            generation: 1,
            action: WindowModeAction::Minimize,
            deadline: Instant::now(),
            next_retry: None,
            submitted: false,
        };
        host.viewport.mode_request = Some(waiting);
        host.cancel_window_mode(2, 3);
        host.cancel_window_mode(1, 4);
        assert!(host.viewport.mode_request.is_some());
        host.advance_window_mode();
        host.advance_window_mode();
        host.viewport.mode_request = Some(Request {
            id: RequestId::new(131).unwrap(),
            generation: 2,
            ..waiting
        });
        host.cancel_window_mode(1, 3);
        host.advance_window_mode();
        host.cancel_window_mode(1, 3);
        let replies: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|e| match e {
                Outbound::Control(ServerEvent::Error {
                    request_id,
                    attachment: Some(3),
                    error,
                }) => (request_id.get(), error),
                _ => panic!("unexpected response to an unsettled window mode admission"),
            })
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0].0, 130);
        assert!(replies[0].1.message.contains("timed out"));
        assert_eq!(
            (replies[1].0, replies[1].1.code),
            (131, ErrorCode::SourceClosed)
        );
        assert!(host.viewport.mode_request.is_none());
    }

    #[test]
    fn concurrent_mode_and_activate_requests_return_retryable_busy() {
        let (mut host, _peer, mut events, attachment) =
            crate::runtime::cleanup::tests::broker_runtime(true, false);
        while events.try_recv().is_ok() {}
        host.viewport.mode_request = Some(Request {
            connection: 1,
            id: RequestId::new(200).unwrap(),
            attachment,
            generation: 1,
            action: WindowModeAction::Maximize,
            deadline: Instant::now() + Duration::from_secs(5),
            next_retry: None,
            submitted: false,
        });
        host.message(Message::Control {
            connection: 1,
            request: ControlRequest {
                id: RequestId::new(201).unwrap(),
                command: Command::SetWindowMode {
                    attachment,
                    generation: 2,
                    action: WindowModeAction::Maximize,
                },
            },
        });
        host.message(Message::Control {
            connection: 1,
            request: ControlRequest {
                id: RequestId::new(202).unwrap(),
                command: Command::Activate { attachment },
            },
        });
        let replies: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| match e {
                Outbound::Control(ServerEvent::Error {
                    request_id, error, ..
                }) => Some((request_id.get(), error.code)),
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            vec![(201, ErrorCode::Busy), (202, ErrorCode::Busy)]
        );
    }
}
