//! One source owns its original native mode, normal bounds and pending writer.
//! The same value travels with parked views; no connection or network task owns
//! its completion. A retired source never substitutes a timeout for native exit.
use super::*;
use crate::runtime::window_mode::{NotApplied, native as mode_native};
use crate::windows_session::ModePermit;
use anyremote_session::{WindowMode, WindowModeAction};

pub(super) struct Modes {
    original: mode_native::Observation,
    managed: mode_native::Observation,
    generation: u64,
    dirty: bool,
    external: bool,
    closed: bool,
    pub(super) worker: mode_native::Worker,
    pending: Option<Pending>,
    cleanup: Cleanup,
    #[cfg(test)]
    discard_readback: bool,
}

struct Pending {
    before: mode_native::Observation,
    completed: Option<Option<mode_native::Observation>>,
}

#[derive(Clone, Copy)]
enum Cleanup {
    Admission,
    Normalize,
    Display,
    Original,
    Finished(RestoreStatus),
}

impl Modes {
    pub(super) fn capture(target: &TrackedWindow, thread_id: u32) -> Result<Self> {
        let original = mode_native::inspect(target)?;
        Ok(Self {
            original,
            managed: original,
            generation: 0,
            dirty: false,
            external: false,
            closed: false,
            worker: mode_native::Worker::new(thread_id),
            pending: None,
            cleanup: Cleanup::Admission,
            #[cfg(test)]
            discard_readback: false,
        })
    }

    pub(super) fn pending(&self) -> bool {
        self.worker.busy() || self.pending.is_some()
    }

    pub(super) fn required(&self) -> bool {
        self.dirty || self.pending()
    }

    pub(super) fn preserve_external(&mut self) {
        self.external = true;
    }

    pub(super) fn before_update(&mut self, target: &TrackedWindow, may_rebase: bool) -> Result<()> {
        ensure!(!self.pending(), "native mode observation is pending");
        let current = mode_native::inspect(target)?;
        if !current.same_placement(&self.managed) {
            if !self.dirty && may_rebase {
                self.original = current;
            } else {
                self.external = true;
            }
            self.managed = current;
        }
        Ok(())
    }

    /// Only after the existing viewport/route owner proved its own native write.
    pub(super) fn record_owned(&mut self, observed: mode_native::Observation) -> Result<()> {
        ensure!(
            !self.pending(),
            "mode write conflicts with viewport completion"
        );
        self.managed = observed;
        Ok(())
    }

    fn submit(
        &mut self,
        target: &TrackedWindow,
        action: mode_native::Action,
        permit: ModePermit,
    ) -> Result<()> {
        self.submit_authorized(target, action, move || permit.check())
    }

    fn submit_authorized(
        &mut self,
        target: &TrackedWindow,
        action: mode_native::Action,
        authorize: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<()> {
        ensure!(!self.pending(), "previous native mode has not completed");
        let before = mode_native::inspect(target)?;
        ensure!(
            before.same_placement(&self.managed),
            "source placement changed before mode write"
        );
        self.worker.submit(target, before, action, authorize)?;
        self.pending = Some(Pending {
            before,
            completed: None,
        });
        Ok(())
    }

    fn poll(&mut self, target: &TrackedWindow) -> Result<Option<mode_native::Observation>> {
        let Some(pending) = &mut self.pending else {
            return Ok(None);
        };
        if pending.completed.is_none() {
            match self.worker.try_complete() {
                None => return Ok(None),
                Some(mode_native::Completion::Cancelled) => {
                    self.pending = None;
                    return Err(NotApplied(anyhow::anyhow!(
                        "window-mode write cancelled before entry"
                    ))
                    .into());
                }
                Some(mode_native::Completion::Rejected(error)) => {
                    self.pending = None;
                    return Err(NotApplied(error).into());
                }
                Some(mode_native::Completion::Finished {
                    result,
                    observation,
                }) => {
                    let observation = observation.map(|value| *value);
                    #[cfg(test)]
                    let observation = if std::mem::take(&mut self.discard_readback) {
                        None
                    } else {
                        observation
                    };
                    self.dirty = true;
                    pending.completed = Some(if result.is_ok() { observation } else { None });
                    result?;
                }
            }
        }
        let current = match mode_native::inspect(target) {
            Ok(current) => current,
            Err(error)
                if matches!(
                    error.downcast_ref::<anyremote_windows_control::Error>(),
                    Some(anyremote_windows_control::Error::StateChanged)
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let pending = self.pending.as_ref().expect("retained native completion");
        match pending.completed.expect("completed native write") {
            Some(observed) if current.same_settled_state(&observed) => {}
            Some(_) => {
                // The synchronous operation ended, then another placement won.
                // Preserve it; never adopt that later shape as our own result.
                self.external = true;
                self.pending = None;
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            None if current.same_placement(&pending.before) => {}
            None => {
                // Native execution has actually returned. Its changed result
                // cannot be attributed without a worker readback; preserve that
                // placement and still discharge known display/connector duties.
                self.external = true;
                self.pending = None;
                anyhow::bail!("native mode ended without attributable placement");
            }
        }
        self.managed = current;
        self.pending = None;
        Ok(Some(current))
    }

    pub(super) fn poll_for_console_cleanup(&mut self, target: &TrackedWindow) -> Result<bool> {
        Ok(self.poll(target)?.is_some())
    }

    #[cfg(test)]
    pub(super) fn test_submit(
        &mut self,
        target: &TrackedWindow,
        action: WindowModeAction,
        discard_readback: bool,
    ) -> Result<()> {
        self.discard_readback = discard_readback;
        self.submit_authorized(target, mode_native::Action::Mode(action), || Ok(()))
    }

    #[cfg(test)]
    pub(super) fn test_poll(
        &mut self,
        target: &TrackedWindow,
    ) -> Result<Option<mode_native::Observation>> {
        self.poll(target)
    }
}

impl Runtime {
    pub(in crate::runtime) fn admit_mode_generation(
        &mut self,
        target: &TrackedWindow,
        generation: u64,
    ) -> Result<()> {
        if self.viewport.source.is_none() {
            let origin = self.console_origin_for(target)?;
            self.viewport.source = Some(Source::capture_with_origin(
                target,
                self.thread_id,
                true,
                origin,
            )?);
        }
        let source = self.viewport.source.as_mut().expect("captured mode source");
        ensure!(
            source.target.id() == target.id() && !source.retiring,
            "window-mode source retired"
        );
        ensure!(
            generation > source.modes.generation,
            "window-mode generation did not increase"
        );
        ensure!(
            !source.resize.busy() && !source.modes.pending(),
            "source native write is pending"
        );
        source.modes.before_update(
            target,
            source.display.is_none() && !source.route.owns_connector(),
        )?;
        source.modes.generation = generation;
        Ok(())
    }

    pub(in crate::runtime) fn submit_mode_action(
        &mut self,
        target: &TrackedWindow,
        action: WindowModeAction,
        permit: ModePermit,
    ) -> Result<()> {
        let source = self
            .viewport
            .source
            .as_mut()
            .context("window-mode source retired")?;
        ensure!(
            source.target.id() == target.id() && !source.retiring,
            "window-mode root changed"
        );
        source.modes.before_update(
            target,
            source.display.is_none() && !source.route.owns_connector(),
        )?;
        source
            .modes
            .submit(target, mode_native::Action::Mode(action), permit)
    }

    pub(in crate::runtime) fn mode_worker_busy(&self) -> bool {
        self.viewport
            .source
            .as_ref()
            .is_some_and(|s| s.modes.worker.busy())
    }

    pub(in crate::runtime) fn poll_mode_action(&mut self) -> Result<Option<WindowMode>> {
        let source = self
            .viewport
            .source
            .as_mut()
            .context("window-mode source retired")?;
        let Some(observed) = source.modes.poll(&source.target)? else {
            return Ok(None);
        };
        source.placement.record_mode_applied(&observed)?;
        Ok(Some(observed.mode()))
    }
}

impl Source {
    pub(super) fn record_viewport_settled(&mut self, owned_resize: bool) -> Result<()> {
        if owned_resize {
            return self.record_viewport_applied();
        }
        ensure!(
            !self.resize.busy() && !self.modes.pending(),
            "native placement write conflicts with natural viewport observation"
        );
        let observed = mode_native::inspect(&self.target)?;
        let native_mode_owned = observed.matches_display_restoration(&self.modes.managed);
        match self
            .placement
            .record_unwritten_mode(&observed, native_mode_owned)?
        {
            ResizePreparation::Prepared => self.modes.record_owned(observed),
            ResizePreparation::PreservedExternal => {
                // This frame reports the APP's geometry; it does not make that
                // geometry ours to undo during later detach or mode cleanup.
                self.modes.preserve_external();
                Ok(())
            }
        }
    }

    pub(super) fn record_viewport_applied(&mut self) -> Result<()> {
        ensure!(
            !self.modes.pending(),
            "mode write conflicts with viewport completion"
        );
        let observed = mode_native::inspect(&self.target)?;
        // Keep resize/scale attribution until both native readers agree. A
        // failed mode read must not consume the only pending-write proof.
        self.placement.record_applied_mode(&observed)?;
        self.modes.record_owned(observed)
    }

    fn submit_cleanup_mode(
        &mut self,
        authority: &Authority,
        action: mode_native::Action,
    ) -> Result<()> {
        #[cfg(test)]
        if TEST_PLACEMENT_PERMISSION.get() == Some(true) {
            // Explicit same-epoch grant only for this test's private desktop.
            // Native identity/style/placement verification and the real worker
            // still run. No input desktop or production permission is widened.
            return self
                .modes
                .submit_authorized(&self.target, action, || Ok(()));
        }
        self.modes
            .submit(&self.target, action, authority.mode_permit(true)?)
    }
    pub(super) fn capture(target: &TrackedWindow, thread_id: u32, mode_only: bool) -> Result<Self> {
        Self::capture_with_origin(target, thread_id, mode_only, None)
    }

    pub(super) fn capture_with_origin(
        target: &TrackedWindow,
        thread_id: u32,
        mode_only: bool,
        console_origin: Option<ConsoleOrigin>,
    ) -> Result<Self> {
        let modes = Modes::capture(target, thread_id)?;
        let placement = if mode_only {
            PlacementLease::capture_mode(target)?
        } else {
            PlacementLease::capture(target)?
        };
        ensure!(
            modes.original.matches_snapshot(&target.snapshot()?),
            anyremote_windows_control::Error::StateChanged
        );
        Ok(Self {
            target: target.clone(),
            display: None,
            route: Default::default(),
            placement,
            resize: viewport_resize::Worker::new(thread_id),
            modes,
            retiring: false,
            layout_write: None,
            frozen: false,
            console_origin,
            console_return: ConsoleReturnState::Idle,
        })
    }

    pub(super) fn restore_mode_viewport(&mut self, authority: &Authority) -> Result<RestoreStatus> {
        let waiting = RestoreStatus::Pending(viewport_placement::PendingReason::NativeWrite);
        // Drain entered work before reading another epoch or releasing a route.
        if self.modes.pending() {
            match self.modes.poll(&self.target) {
                Ok(None) => return Ok(waiting),
                Ok(Some(observed)) => {
                    if matches!(self.modes.cleanup, Cleanup::Admission | Cleanup::Normalize) {
                        self.placement.record_mode_applied(&observed)?;
                    }
                    if matches!(self.modes.cleanup, Cleanup::Normalize) {
                        if observed.mode() != WindowMode::Normal {
                            self.modes.external = true;
                        }
                        self.modes.cleanup = Cleanup::Display;
                    }
                }
                Err(error) if error.is::<NotApplied>() => {
                    let rejected = error.downcast_ref::<NotApplied>().expect("checked");
                    if matches!(
                        rejected
                            .0
                            .downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::NotForeground)
                    ) {
                        self.modes.external = true;
                        self.modes.cleanup = Cleanup::Display;
                    } else {
                        self.modes.cleanup = Cleanup::Admission;
                        if self.modes.dirty {
                            return Err(error);
                        }
                    }
                }
                Err(error) if self.modes.external => {
                    crate::diagnostic!("preserved unattributed window mode: {error:#}");
                    self.modes.cleanup = Cleanup::Display;
                }
                Err(error)
                    if !self.modes.worker.busy()
                        && matches!(
                            error.downcast_ref::<anyremote_windows_control::Error>(),
                            Some(anyremote_windows_control::Error::StaleTarget)
                        ) =>
                {
                    self.modes.pending = None;
                    self.modes.external = true;
                    self.modes.closed = true;
                    self.modes.cleanup = Cleanup::Display;
                }
                Err(error) => return Err(error),
            }
        }
        if !self.modes.required() {
            return self.restore_route(authority);
        }
        if !placement_permission(&mut self.display, authority)? {
            return Ok(RestoreStatus::AuthorityLost);
        }
        if !self.settle_route_for_mode_cleanup(authority)? {
            return Ok(waiting);
        }
        if self.resize.busy() && self.take_resize_completion().is_none() {
            return Ok(waiting);
        }
        if self.placement.pending_native_update() && !self.modes.external {
            match self.record_viewport_applied() {
                Ok(()) => {}
                Err(error) if transient_observation(&error) => return Err(error),
                Err(_) => self.modes.external = true,
            }
        }
        if let Cleanup::Finished(outcome) = self.modes.cleanup {
            self.release_mode_route(authority)?;
            return Ok(outcome);
        }
        if matches!(self.modes.cleanup, Cleanup::Admission) {
            let current = match mode_native::inspect(&self.target) {
                Ok(value) => Some(value),
                Err(error)
                    if matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::StaleTarget)
                    ) =>
                {
                    self.modes.external = true;
                    self.modes.closed = true;
                    None
                }
                Err(error) => return Err(error),
            };
            if let Some(current) = current {
                if !current.same_placement(&self.modes.managed) {
                    self.modes.external = true;
                }
                // An originally maximized source that is still maximized can stay
                // in that state through display restoration. Do not normalize it
                // merely to maximize it again (and potentially steal activation).
                let keep_max = current.mode() == WindowMode::Maximized
                    && self.modes.original.mode() == WindowMode::Maximized;
                if !self.modes.external && current.mode() != WindowMode::Normal && !keep_max {
                    self.submit_cleanup_mode(
                        authority,
                        mode_native::Action::Mode(WindowModeAction::ShowNormal),
                    )?;
                    self.modes.cleanup = Cleanup::Normalize;
                    return Ok(waiting);
                }
            }
            self.modes.cleanup = Cleanup::Display;
        }
        if matches!(self.modes.cleanup, Cleanup::Display) {
            if !self.frozen && !self.modes.external {
                let frozen = self
                    .placement
                    .freeze_restore(|| placement_permission(&mut self.display, authority))?;
                match frozen {
                    RestoreStatus::Pending(_) => return Ok(frozen),
                    RestoreStatus::PreservedExternal => self.modes.external = true,
                    RestoreStatus::Closed => {
                        self.modes.closed = true;
                        self.modes.external = true;
                    }
                    RestoreStatus::AuthorityLost => return Ok(frozen),
                    _ => {}
                }
                self.frozen = true;
            }
            if let Some(display) = &mut self.display {
                display.restore(authority)?;
            }
            if !placement_permission(&mut self.display, authority)? {
                return Ok(RestoreStatus::AuthorityLost);
            }
            if self.modes.external {
                self.modes.cleanup = Cleanup::Finished(if self.modes.closed {
                    RestoreStatus::Closed
                } else {
                    RestoreStatus::PreservedExternal
                });
            } else if !matches!(self.modes.cleanup, Cleanup::Finished(_)) {
                match self.placement.mode_restore_ready(self.display.is_some())? {
                    RestoreStatus::Ready => {}
                    RestoreStatus::Pending(reason) => return Ok(RestoreStatus::Pending(reason)),
                    outcome => self.modes.cleanup = Cleanup::Finished(outcome),
                }
            }
            if !matches!(self.modes.cleanup, Cleanup::Finished(_)) {
                let current = mode_native::inspect(&self.target)?;
                self.check_mode_original_route(authority)?;
                if !current.matches_display_restoration(&self.modes.managed) {
                    // Display restoration may await native observation. Hidden
                    // rcNormal/WPF changes during that wait need not advance
                    // tracker geometry revisions, so never rebase them here.
                    self.modes.external = true;
                    self.modes.cleanup = Cleanup::Finished(RestoreStatus::PreservedExternal);
                } else if original_matches(self.modes.original, current) {
                    self.modes.cleanup = Cleanup::Finished(RestoreStatus::Restored);
                } else {
                    self.modes.managed = current;
                    self.submit_cleanup_mode(
                        authority,
                        mode_native::Action::Restore(self.modes.original.placement()),
                    )?;
                    self.modes.cleanup = Cleanup::Original;
                    return Ok(waiting);
                }
            }
        }
        if matches!(self.modes.cleanup, Cleanup::Original) && !self.modes.pending() {
            let actual = mode_native::inspect(&self.target)?;
            self.modes.cleanup =
                Cleanup::Finished(if original_matches(self.modes.original, actual) {
                    RestoreStatus::Restored
                } else {
                    // A completed/clamped placement is not permission to retry or
                    // resize a later user placement. The actual outcome is retained.
                    RestoreStatus::PreservedExternal
                });
        }
        if let Cleanup::Finished(outcome) = self.modes.cleanup {
            self.release_mode_route(authority)?;
            Ok(outcome)
        } else {
            Ok(waiting)
        }
    }
}

fn original_matches(original: mode_native::Observation, actual: mode_native::Observation) -> bool {
    original.placement().matches_actual(&actual)
        && original.dpi == actual.dpi
        && (original.mode() == WindowMode::Minimized
            || (original.device == actual.device
                && original.window == actual.window
                && original.client == actual.client))
}

#[cfg(test)]
#[path = "modes_ownership_tests.rs"]
mod ownership_tests;
