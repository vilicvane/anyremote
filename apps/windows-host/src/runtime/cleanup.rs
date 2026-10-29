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
            result: CleanupResult::Pending {
                error: Runtime::failure(ErrorCode::CleanupPending, "native input cleanup pending"),
            },
        }
    }

    pub(super) fn next(&self) -> Option<Instant> {
        self.next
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
        let broker_notice = self.broker_notice();
        if self
            .cleanup_recovery
            .as_ref()
            .is_none_or(|recovery| recovery.attachment != attachment)
        {
            self.cleanup_recovery = Some(CleanupRecovery::new(
                attachment,
                now,
                observed,
                text_complete,
                broker_notice,
            ));
        }
        let recovery = self.cleanup_recovery.as_mut().expect("cleanup scheduled");
        if !recovery.due(now, observed, text_complete, broker_notice, requested) {
            return recovery.result.clone();
        }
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
            Some(active) => active.release(&mut self.state, text),
            None => recover_lease(&mut self.state, attachment, text, || {
                InputController::recover_pending()?;
                ensure!(
                    matches!(broker_cleanup, CleanupResult::Complete),
                    "{broker_cleanup:?}"
                );
                Ok(())
            }),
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
    /// The deadline bounds this host wait, not execution in another APP. Pending
    /// quarantine cannot survive termination of this process.
    pub(super) fn finish_cleanup(&mut self) -> Result<()> {
        let text = self.text.owner().cloned();
        if let Some(owner) = &text {
            self.text.revoke(owner.id);
        }
        let deadline = Instant::now()
            + if text.is_some() {
                Duration::from_secs(8)
            } else if self.input_broker.is_some() {
                Duration::from_secs(5)
            } else {
                RETRY_BUDGET
            };
        let mut first = true;
        loop {
            self.poll_broker();
            self.poll_text();
            // Even an expired fallback budget gets one final native observation.
            // Further attempts remain event/deadline driven and do not restart it.
            let cleanup = self.poll_cleanup(std::mem::take(&mut first));
            let broker_shutdown = self
                .input_broker
                .as_ref()
                .map_or(CleanupResult::Complete, |broker| {
                    broker.borrow_mut().shutdown_cleanup()
                });
            self.confirm_session_cleanup()?;
            if matches!(cleanup, CleanupResult::Complete)
                && matches!(broker_shutdown, CleanupResult::Complete)
            {
                return Ok(());
            }
            let now = Instant::now();
            ensure!(
                now < deadline,
                "native input/text cleanup unconfirmed at host shutdown: {cleanup:?}; helper shutdown: {broker_shutdown:?}"
            );
            let next = self
                .cleanup_recovery
                .as_ref()
                .and_then(CleanupRecovery::next)
                .map_or(deadline, |next| next.min(deadline));
            let timeout = next
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u32::MAX - 1)) as u32;
            let mut events = vec![self.tracker.change_event()];
            events.extend(self.text.event());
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
mod tests;
