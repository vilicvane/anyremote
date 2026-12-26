//! A parked APP retains its own window geometry and its IDD connector lease.
//! Only a settled native placement can park. Acknowledging a logical detach
//! does not relinquish a still-pending native placement restoration.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Placements {
    pub(super) sources: BTreeMap<u64, Source>,
    recovery: Option<ObservationRecovery>,
    observed: u64,
}

impl Placements {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.recovery.as_ref().map(|retry| retry.next)
    }

    pub(super) fn restore_deadline(&self) -> Option<Instant> {
        self.sources
            .values()
            .filter(|s| s.retiring)
            .filter_map(Source::restore_deadline)
            .min()
    }
}

impl Viewports {
    pub(in super::super) fn parked_cleanup_pending(&self) -> bool {
        self.parked.sources.values().any(|source| source.retiring)
    }

    pub(in super::super) fn parked_retiring_attachment(&self, attachment: u64) -> bool {
        self.parked
            .sources
            .get(&attachment)
            .is_some_and(|source| source.retiring)
    }

    pub(in super::super) fn park_placement(
        &mut self,
        identity: &anyremote_session::Attachment,
    ) -> Result<()> {
        if let Some(source) = &self.source {
            ensure!(
                !self.busy()
                    && !source.resize.busy()
                    && !source.modes.pending()
                    && Some(source.target.id().value()) == identity.target.window_id()
                    && !self.parked.sources.contains_key(&identity.id),
                "viewport cannot park the selected root"
            );
            let source = self.source.take().expect("selected placement checked");
            self.parked.sources.insert(identity.id, source);
        }
        Ok(())
    }

    pub(in super::super) fn select_placement(&mut self, attachment: u64) {
        debug_assert!(self.source.is_none());
        self.source = self.parked.sources.remove(&attachment);
    }
}

impl Runtime {
    pub(in super::super) fn retire_parked_placement(&mut self, attachment: u64) -> CleanupResult {
        let Some(source) = self.viewport.parked.sources.get_mut(&attachment) else {
            return CleanupResult::Complete;
        };
        source.retiring = true;
        source.modes.worker.cancel();
        let console = match self.viewport.twins.as_mut() {
            Some(WorkspaceTwins::Console(console)) => Some(console),
            _ => None,
        };
        let result = source.cleanup(&self.authority, console);
        if result == CleanupResult::Complete {
            self.viewport.parked.sources.remove(&attachment);
            self.maybe_depart_idle_console_twins();
        } else if self.viewport.parked.recovery.is_none() {
            self.viewport.parked.recovery = Some(ObservationRecovery::new(Instant::now()));
        }
        result
    }

    pub(in super::super) fn advance_parked_placements(&mut self, requested: bool) -> CleanupResult {
        if !self.viewport.parked_cleanup_pending() {
            return CleanupResult::Complete;
        }
        let placements = &mut self.viewport.parked;
        let now = Instant::now();
        let revision = self.tracker.revision();
        if !requested
            && placements.observed == revision
            && placements.deadline().is_none_or(|t| t > now)
            && placements.restore_deadline().is_none_or(|t| t > now)
            && !placements.sources.values().any(|source| {
                source.retiring && (source.resize.completed() || source.modes.worker.completed())
            })
        {
            return pending_restore();
        }
        placements.observed = revision;
        let mut result = CleanupResult::Complete;
        let mut console = match self.viewport.twins.as_mut() {
            Some(WorkspaceTwins::Console(console)) => Some(console),
            _ => None,
        };
        placements.sources.retain(|_, source| {
            if !source.retiring {
                return true;
            }
            match source.cleanup(&self.authority, console.as_deref_mut()) {
                CleanupResult::Complete => false,
                pending => {
                    result = pending;
                    true
                }
            }
        });
        if result == CleanupResult::Complete {
            placements.recovery = None;
            self.lease_changed();
            self.maybe_depart_idle_console_twins();
        } else if placements
            .recovery
            .as_mut()
            .is_some_and(|retry| !retry.retry(now))
        {
            placements.recovery = None;
        }
        result
    }
}

#[cfg(test)]
#[path = "parked_tests.rs"]
mod tests;
