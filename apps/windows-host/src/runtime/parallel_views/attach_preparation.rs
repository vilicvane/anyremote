//! Admission reads before creating the requested attachment's native resources.
use super::*;
use crate::family::Member;
use anyremote_windows_control::Error as ControlError;

/// The original requested lifetime and grant, retained across observation waits.
#[derive(Clone)]
pub(in crate::runtime) struct AttachTarget {
    pub(in crate::runtime) target: TrackedWindow,
    pub(in crate::runtime) app_id: u64,
    pub(in crate::runtime) snapshot: WindowSnapshot,
}

pub(in crate::runtime) enum AttachRead {
    Ready(Box<PreparedAttach>),
    ObservationChanged,
}

/// Only used immediately by the same actor turn; never retained across a wait.
pub(in crate::runtime) struct PreparedAttach {
    pub(super) target: TrackedWindow,
    pub(super) snapshot: WindowSnapshot,
    pub(super) window: WindowInfo,
    pub(super) members: Vec<Member>,
}

impl Runtime {
    pub(in crate::runtime) fn capture_attach(&self, window_id: u64) -> Result<AttachTarget> {
        let member = self
            .catalog
            .members
            .get(&window_id)
            .context("unknown or retired window ID")?;
        let target = AttachTarget {
            target: member.target.clone(),
            app_id: member.app_id,
            snapshot: member.snapshot.clone(),
        };
        self.validate_attach_target(&target)?;
        Ok(target)
    }

    /// Check the retained directory and its current grant. A missing member is
    /// terminal; only then distinguish native closure from a lost grant. A
    /// retained member needs no extra HWND query before the preparation snapshot.
    pub(in crate::runtime) fn validate_attach_target(&self, target: &AttachTarget) -> Result<()> {
        let Some(member) = self.catalog.members.get(&target.target.id().value()) else {
            target.target.validate()?;
            anyhow::bail!("requested window has retired");
        };
        ensure!(
            member.target.id() == target.target.id()
                && member.app_id == target.app_id
                && member.snapshot.owner == target.snapshot.owner,
            "requested window lifetime or APP scope changed"
        );
        ensure!(
            member.role == WindowRole::Independent,
            "attach the independent ancestor of this surface"
        );
        ensure!(
            self.catalog.retains_root_grant(
                target.app_id,
                &target.snapshot,
                self.desktop_authorized && self.ordinary_desktop_ready(),
            ),
            "requested window grant has retired"
        );
        Ok(())
    }

    pub(in crate::runtime) fn prepare_window_attach(
        &self,
        target: &AttachTarget,
    ) -> Result<AttachRead> {
        self.window_attach_available(target.target.id().value())?;
        ensure!(!self.viewport.busy(), "viewport change is pending");
        self.validate_attach_target(target)?;
        let reads = (|| -> Result<PreparedAttach> {
            let snapshot = read_root(&target.target)?;
            ensure!(
                snapshot.id == target.target.id() && snapshot.owner == target.snapshot.owner,
                "requested window lifetime or native owner changed"
            );
            let window = self.info(&target.target, &snapshot)?;
            let mut members = self.catalog.family(target.target.id().value())?;
            // The root's geometry in the first scene and the retained previous
            // snapshot come from this one successful read, not two generations.
            let root = members
                .iter_mut()
                .find(|member| member.target.id() == target.target.id())
                .context("requested root is absent from its window family")?;
            root.snapshot = snapshot.clone();
            Ok(PreparedAttach {
                target: target.target.clone(),
                snapshot,
                window,
                members,
            })
        })();
        match reads {
            Ok(prepared) => Ok(AttachRead::Ready(Box::new(prepared))),
            Err(error)
                if matches!(
                    error.downcast_ref::<ControlError>(),
                    Some(ControlError::StateChanged)
                ) =>
            {
                Ok(AttachRead::ObservationChanged)
            }
            Err(error) => Err(error),
        }
    }
}

fn read_root(target: &TrackedWindow) -> std::result::Result<WindowSnapshot, ControlError> {
    #[cfg(test)]
    let conflict = READ_CONFLICT.with(|slot| {
        if slot.get() == Some(target.id()) {
            slot.set(None);
            true
        } else {
            false
        }
    });
    let snapshot = target.snapshot()?;
    #[cfg(test)]
    if conflict {
        return Err(ControlError::StateChanged);
    }
    Ok(snapshot)
}

#[cfg(test)]
thread_local! {
    static READ_CONFLICT: std::cell::Cell<Option<anyremote_windows_control::WindowId>> =
        const { std::cell::Cell::new(None) };
}

/// Inject one conflict after a real snapshot of exactly this strong lifetime.
/// No arbitrary callback or release-build state participates in admission.
#[cfg(test)]
pub(in crate::runtime) fn conflict_once_for_test(
    id: anyremote_windows_control::WindowId,
) -> ReadConflictGuard {
    READ_CONFLICT.with(|slot| {
        assert!(slot.get().is_none(), "nested attach read conflict");
        slot.set(Some(id));
    });
    ReadConflictGuard { id }
}

#[cfg(test)]
pub(in crate::runtime) struct ReadConflictGuard {
    id: anyremote_windows_control::WindowId,
}

#[cfg(test)]
impl Drop for ReadConflictGuard {
    fn drop(&mut self) {
        READ_CONFLICT.with(|slot| {
            if slot.get() == Some(self.id) {
                slot.set(None);
            }
        });
    }
}
