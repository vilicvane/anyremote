//! Resume input cleanup without replaying a user operation or extending its retry budget.
use super::*;

const RETRY_INTERVAL: Duration = Duration::from_millis(10);
const RETRY_BUDGET: Duration = Duration::from_secs(1);

pub(super) struct CleanupRecovery {
    attachment: u64,
    started: Instant,
    next: Option<Instant>,
    observed: u64,
    broker_notice: u64,
    text_complete: bool,
    parked_complete: bool,
    result: CleanupResult,
}

impl CleanupRecovery {
    pub(super) fn new(
        attachment: u64,
        now: Instant,
        observed: u64,
        text_complete: bool,
        broker_notice: u64,
    ) -> Self {
        Self {
            attachment,
            started: now,
            next: Some(now),
            observed,
            broker_notice,
            text_complete,
            parked_complete: true,
            result: CleanupResult::Pending {
                error: Runtime::failure(ErrorCode::CleanupPending, "native input cleanup pending"),
            },
        }
    }

    pub(super) fn next(&self) -> Option<Instant> {
        self.next
    }

    pub(super) fn observe_parked(&mut self, parked_complete: bool) -> bool {
        let changed = self.parked_complete != parked_complete;
        self.parked_complete = parked_complete;
        changed
    }

    fn due(
        &mut self,
        now: Instant,
        observed: u64,
        text_complete: bool,
        broker_notice: u64,
        requested: bool,
    ) -> bool {
        let changed = self.observed != observed
            || self.text_complete != text_complete
            || self.broker_notice != broker_notice;
        self.observed = observed;
        self.text_complete = text_complete;
        self.broker_notice = broker_notice;
        requested || changed || self.next.is_some_and(|next| now >= next)
    }

    pub(super) fn pending(&mut self, now: Instant, result: CleanupResult) {
        let deadline = self.started + RETRY_BUDGET;
        self.next = (now < deadline).then(|| (now + RETRY_INTERVAL).min(deadline));
        self.result = result;
    }
}

impl Runtime {
    /// Window/text/broker events are the primary wakeup. A fixed recovery budget covers
    /// a missing event; expiry keeps the lease and native quarantine intact.
    /// An explicit takeover attempt may observe again, but never renews the budget.
    pub(super) fn poll_cleanup(&mut self, requested: bool) -> CleanupResult {
        let LeaseState::Releasing { attachment } = self.state.snapshot().lease else {
            self.cleanup_recovery = None;
            let broker = self.broker_cleanup();
            if !matches!(broker, CleanupResult::Complete) {
                return broker;
            }
            return self
                .text
                .owner()
                .map_or(CleanupResult::Complete, |owner| self.text.cleanup(owner.id));
        };
        let now = Instant::now();
        let observed = self.tracker.revision();
        let text = self.text.cleanup(attachment);
        let text_complete = matches!(text, CleanupResult::Complete);
        let parked_complete = !self.viewport.parked_cleanup_pending();
        let broker_notice = self.broker_notice();
        if self
            .cleanup_recovery
            .as_ref()
            .is_none_or(|recovery| recovery.attachment != attachment)
        {
            let mut rec =
                CleanupRecovery::new(attachment, now, observed, text_complete, broker_notice);
            rec.parked_complete = parked_complete;
            self.cleanup_recovery = Some(rec);
        }
        let resize_completed = self.viewport.restoring() && self.viewport.resize_completed();
        let restore_due = self.viewport.restore_deadline_due(now);
        let recovery = self.cleanup_recovery.as_mut().expect("cleanup scheduled");
        let parked_changed = recovery.observe_parked(parked_complete);
        if !recovery.due(
            now,
            observed,
            text_complete,
            broker_notice,
            requested || resize_completed || parked_changed || restore_due,
        ) {
            return recovery.result.clone();
        }
        let retiring_viewport = self.viewport.restoring();
        let live = self
            .active
            .as_mut()
            .filter(|active| active.identity.id == attachment);
        let is_live = live.is_some();
        let broker_cleanup = self
            .input_broker
            .as_ref()
            .map(|broker| {
                let broker = broker.borrow();
                broker.status().map_or(CleanupResult::Complete, |status| {
                    broker.cleanup(status.binding_id)
                })
            })
            .unwrap_or(CleanupResult::Complete);
        let cleanup = match live {
            Some(active) if retiring_viewport => {
                // Parallel admission can restore the selected view's placement
                // while keeping its stream. Keep Releasing until native input,
                // text and the display/placement restoration all complete.
                let native = active.view.release_native();
                let cleanup = if native.is_ok() && text_complete {
                    self.restore_viewport()
                } else {
                    text
                };
                recover_lease(&mut self.state, attachment, cleanup, || native)
            }
            Some(active) => active.release(&mut self.state, text),
            None => {
                let native = (|| -> Result<()> {
                    InputController::recover_pending()?;
                    ensure!(
                        matches!(broker_cleanup, CleanupResult::Complete),
                        "{broker_cleanup:?}"
                    );
                    Ok(())
                })();
                let mut cleanup = if native.is_ok() && text_complete && retiring_viewport {
                    self.restore_viewport()
                } else {
                    text
                };
                if native.is_ok()
                    && (self.parallel.parked.is_empty()
                        || self.viewport.parked_retiring_attachment(attachment))
                    && matches!(cleanup, CleanupResult::Complete)
                {
                    let parked_cleanup = self.advance_parked_placements(true);
                    if self.parallel.parked.is_empty() {
                        cleanup = parked_cleanup;
                    } else if self.viewport.parked_retiring_attachment(attachment) {
                        cleanup = viewport::pending_restore();
                    }
                }
                recover_lease(&mut self.state, attachment, cleanup, || native)
            }
        };
        if matches!(cleanup, CleanupResult::Complete) {
            self.cleanup_recovery = None;
            if is_live {
                self.publish_input_cleanup(CleanupResult::Complete);
            } else {
                self.lease_changed();
            }
        } else {
            self.cleanup_recovery
                .as_mut()
                .expect("pending cleanup retains its budget")
                .pending(Instant::now(), cleanup.clone());
        }
        cleanup
    }

    /// Network work is already retired. Wait only on our native/text events and
    /// dispatch this thread's messages; never drain the bridge's request queue.
    /// Standalone shutdown has a fixed wait budget. Coordinated shutdown retains
    /// the proof owner after that budget, including after S dies, until Stop.
    pub(super) fn finish_cleanup(&mut self) -> Result<()> {
        let text = self.text.owner().cloned();
        if let Some(owner) = &text {
            self.text.revoke(owner.id);
        }
        let deadline = Instant::now()
            + if !self.audio.is_empty() {
                // WASAPI process-loopback activation has a ten-second native
                // timeout. Retain its owner until Capture is dropped and joined.
                Duration::from_secs(12)
            } else if text.is_some()
                || self.viewport.restoring()
                || self.viewport.parked_cleanup_pending()
            {
                Duration::from_secs(8)
            } else if self.input_broker.is_some() {
                Duration::from_secs(5)
            } else {
                RETRY_BUDGET
            };
        self.finish_cleanup_until(deadline)
    }

    fn finish_cleanup_until(&mut self, deadline: Instant) -> Result<()> {
        let stop = self.authority.stop_handle();
        let mut first = true;
        let mut budget_reported = false;
        loop {
            self.poll_broker();
            self.poll_text();
            let restoring = self.viewport.restoring() || self.viewport.parked_cleanup_pending();
            let wts_changed = restoring
                && self.authority.observation_event().is_some_and(|event| {
                    // SAFETY: Authority retains this observer through the wait.
                    (unsafe { windows::Win32::System::Threading::WaitForSingleObject(event, 0) })
                        == windows::Win32::Foundation::WAIT_OBJECT_0
                });
            if wts_changed {
                // A real console takeover ends this display's epoch. Consume
                // the WTS change even after the network actor has retired.
                self.authority.poll()?;
            }
            // Even an expired fallback budget gets one final native observation.
            // Further attempts remain event/deadline driven and do not restart it.
            let display_changed = restoring && self.displays.take_changed();
            let cleanup = self.poll_terminal_cleanup(
                std::mem::take(&mut first)
                    || wts_changed
                    || display_changed
                    || (restoring && Instant::now() >= deadline && !budget_reported),
            );
            self.confirm_session_cleanup_with(cleanup.clone())?;
            let complete = matches!(cleanup, CleanupResult::Complete);
            if stop.is_none() && complete {
                return Ok(());
            }
            if self.authority.stopping() {
                ensure!(
                    complete,
                    "coordinator stopped before terminal cleanup (text_stage={}): {cleanup:?}",
                    self.text.active_stage_name().unwrap_or("none")
                );
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline && !budget_reported {
                ensure!(
                    stop.is_some(),
                    "native input/text/helper cleanup unconfirmed at host shutdown (text_stage={}): {cleanup:?}",
                    self.text.active_stage_name().unwrap_or("none")
                );
                budget_reported = true;
                if !complete {
                    crate::diagnostic!(
                        "coordinated shutdown retains pending cleanup after its observation budget (text_stage={}): {cleanup:?}",
                        self.text.active_stage_name().unwrap_or("none")
                    );
                }
            }
            let retry = self
                .cleanup_recovery
                .as_ref()
                .and_then(CleanupRecovery::next)
                .into_iter()
                .chain(self.viewport.deadline())
                .min();
            let next = if budget_reported {
                retry
            } else {
                Some(retry.map_or(deadline, |next| next.min(deadline)))
            };
            let timeout = next.map_or(INFINITE, |next| {
                next.saturating_duration_since(now)
                    .as_millis()
                    .min(u128::from(u32::MAX - 1)) as u32
            });
            let mut events = vec![self.tracker.change_event()];
            events.extend(self.audio.wait_handles());
            events.extend(self.microphone.wait_handles());
            events.extend(self.text.event());
            // Revoke and S death may remain signaled forever. The retired actor
            // needs only Stop; adding those handles would cause an unbounded spin.
            events.extend(stop);
            if restoring {
                events.extend(self.authority.observation_event());
            }
            events.extend(
                self.input_broker
                    .as_ref()
                    .map(|broker| broker.borrow().event()),
            );
            // SAFETY: This runtime retains all borrowed handles for the wait.
            // Only this thread's own messages are dispatched, with a bounded
            // drain so a busy message queue cannot postpone the cleanup deadline.
            unsafe {
                if MsgWaitForMultipleObjectsEx(
                    Some(&events),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                ) == WAIT_FAILED
                {
                    return Err(windows::core::Error::from_thread().into());
                }
                for _ in 0..64 {
                    let mut message = MSG::default();
                    if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    DispatchMessageW(&message);
                }
            }
        }
    }

    /// Binding retirement permits another view; session retirement also needs
    /// the owner's authenticated Stopped record and retained process exit.
    pub(super) fn poll_terminal_cleanup(&mut self, requested: bool) -> CleanupResult {
        let requested = self.advance_window_layout() || requested;
        let parked = self.advance_parked_placements(requested);
        let local = self.poll_cleanup(requested);
        let broker = self
            .input_broker
            .as_ref()
            .map_or(CleanupResult::Complete, |broker| {
                broker.borrow_mut().shutdown_cleanup()
            });
        let displays = match self.restore_workspace_displays() {
            Ok(()) => CleanupResult::Complete,
            Err(error) => CleanupResult::Pending {
                error: Self::failure(ErrorCode::CleanupPending, error),
            },
        };
        let captures = combine_terminal_cleanup(self.audio_cleanup(), self.microphone_cleanup());
        let captures = combine_terminal_cleanup(captures, displays);
        combine_terminal_cleanup(
            combine_terminal_cleanup(local, broker),
            combine_terminal_cleanup(captures, parked),
        )
    }
}

fn combine_terminal_cleanup(local: CleanupResult, broker: CleanupResult) -> CleanupResult {
    match local {
        CleanupResult::Complete => broker,
        pending => pending,
    }
}

fn recover_lease(
    state: &mut SessionState,
    attachment: u64,
    text: CleanupResult,
    recover: impl FnOnce() -> Result<()>,
) -> CleanupResult {
    let result = recover().and_then(|()| {
        if matches!(text, CleanupResult::Complete) {
            state.confirm_released(attachment)?;
        }
        Ok(())
    });
    match result {
        Ok(()) => text,
        Err(error) => CleanupResult::Pending {
            error: Runtime::failure(ErrorCode::CleanupPending, format!("{error:#}")),
        },
    }
}

#[cfg(test)]
pub(super) mod tests;
