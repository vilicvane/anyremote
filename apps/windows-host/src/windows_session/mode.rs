use super::*;
use std::sync::Weak;
use windows::Win32::Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle};

/// Worker-side proof of the exact placement grant. A fresh WTS call may block,
/// so only the native worker invokes check. The actor can revoke queued writes
/// without waiting for that thread or transferring its session observer.
pub(crate) struct ModePermit {
    epoch: Weak<()>,
    placement: PlacementGrant,
    control: Option<Arc<Control>>,
    observation: Handle,
    cleanup: bool,
}

impl Authority {
    pub(crate) fn invalidate_mode_permits(&mut self) {
        self.mode_epoch = Arc::new(());
    }

    pub(crate) fn mode_permit(&self, cleanup: bool) -> Result<ModePermit> {
        ensure!(cleanup || self.allowed(), "window mode authority revoked");
        ensure!(
            self.check_placement_cleanup()?,
            "original placement epoch has ended"
        );
        let event = self
            .observation_event()
            .context("session observer unavailable")?;
        let mut observation = HANDLE::default();
        // SAFETY: the actor retains its observer during duplication. The worker
        // receives wait-only access to the same manual-reset change event.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                event,
                GetCurrentProcess(),
                &mut observation,
                SYNCHRONIZATION_SYNCHRONIZE.0,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )?;
        }
        Ok(ModePermit {
            observation: Handle(observation),
            epoch: Arc::downgrade(&self.mode_epoch),
            placement: self
                .placement_grant
                .clone()
                .context("original placement grant missing")?,
            control: self.control.clone(),
            cleanup,
        })
    }
}

impl ModePermit {
    pub(crate) fn check(&self) -> Result<()> {
        let session = Session::current()?;
        ensure!(
            session.identity() == &self.placement.session,
            "window mode logon changed"
        );
        ensure!(
            display::same_placement_epoch(&self.placement, &session.read()?)?,
            "window mode placement epoch ended"
        );
        ensure!(
            crate::runtime::desktop_state::observe_native(session.id())?
                == anyremote_session::InputDesktopState::DefaultActive,
            "ordinary input desktop unavailable for window mode"
        );
        if let Some(control) = &self.control {
            // SAFETY: zero-time queries on the exact retained coordinator and
            // manual-reset events. Cleanup can outlive input revocation, never Stop.
            unsafe {
                ensure!(
                    WaitForSingleObject(control.owner.0, 0) == WAIT_TIMEOUT
                        && WaitForSingleObject(control.stop.0, 0) == WAIT_TIMEOUT
                        && (self.cleanup
                            || WaitForSingleObject(control.revoke.0, 0) == WAIT_TIMEOUT),
                    "coordinator retired window mode permission"
                );
            }
        }
        ensure!(
            // SAFETY: zero-time observation only. This handle cannot reset the event.
            unsafe { WaitForSingleObject(self.observation.0, 0) } == WAIT_TIMEOUT
                && self.epoch.strong_count() != 0,
            "window mode permission expired"
        );
        Ok(())
    }
}
