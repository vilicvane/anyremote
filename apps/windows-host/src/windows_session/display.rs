//! Private display permission: a coordinator assignment is distinct from input.
use super::*;
use anyremote_windows_session::SessionSnapshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteDisplayBackend {
    LoopbackRdp { display_pipe: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DisplayGrant {
    pub(super) run_id: String,
    pub(super) generation: u64,
    pub(crate) session: SessionIdentity,
    pub(super) connect_time_100ns: i64,
    pub(crate) backend: RemoteDisplayBackend,
}

#[derive(Clone)]
pub(super) struct PlacementGrant {
    pub(super) session: SessionIdentity,
    pub(super) connect_time_100ns: i64,
    pub(super) console: bool,
    pub(super) retired: bool,
}

/// Native facts prove the original remote epoch ended. This means abandon the
/// retained display handle without writing; it is not proof of input cleanup.
#[derive(Debug)]
pub(crate) struct DisplayEpochEnded;
impl std::fmt::Display for DisplayEpochEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the original remote display epoch has ended")
    }
}
impl std::error::Error for DisplayEpochEnded {}

impl Authority {
    /// Cleanup-only permission for the original window lease, including local
    /// hosts without an IDD assignment. Revoking input does not end this lease;
    /// a real lock, session/connection transition or Stop does. Unknown is never
    /// converted into permission or successful retirement.
    pub(crate) fn check_placement_cleanup(&self) -> Result<bool> {
        let grant = self
            .placement_grant
            .as_ref()
            .context("original placement epoch unavailable")?;
        if grant.retired {
            return Ok(false);
        }
        let observer = self
            .observer
            .as_ref()
            .context("placement session observation unavailable")?;
        let snapshot = match observer.current() {
            Err(anyremote_windows_session::Error::StaleSession) => return Ok(false),
            value => value?,
        };
        if !same_placement_epoch(grant, &snapshot)? {
            return Ok(false);
        }
        // SAFETY: read-only queries on handles retained for this Authority.
        unsafe {
            ensure!(
                WaitForSingleObject(observer.event(), 0) == WAIT_TIMEOUT,
                "consume pending session observations before placement cleanup"
            );
            if let Some(control) = &self.control {
                let stop = WaitForSingleObject(control.stop.0, 0);
                if stop == WAIT_OBJECT_0 {
                    return Ok(false);
                }
                ensure!(stop == WAIT_TIMEOUT, "placement Stop observation failed");
                ensure!(
                    WaitForSingleObject(control.owner.0, 0) == WAIT_TIMEOUT,
                    "placement coordinator is no longer observable and alive"
                );
            }
        }
        ensure!(!self.cleaned, "placement cleanup was already acknowledged");
        Ok(true)
    }

    pub(crate) fn remote_display_grant(&self) -> Result<Option<DisplayGrant>> {
        let Some(grant) = &self.display_grant else {
            return Ok(None);
        };
        self.verify_display_grant(grant, false)?;
        Ok(Some(grant.clone()))
    }

    /// Uses the existing event-driven WTS cache, not a blocking WTS query on the
    /// input actor. The runtime must consume authority observations first.
    pub(crate) fn verify_display_grant(
        &self,
        expected: &DisplayGrant,
        cleanup_only: bool,
    ) -> Result<()> {
        ensure!(
            self.display_grant.as_ref() == Some(expected),
            "remote display belongs to another coordinator grant"
        );
        let observer = self
            .observer
            .as_ref()
            .context("session observation unavailable")?;
        let snapshot = match observer.current() {
            Err(anyremote_windows_session::Error::StaleSession) => {
                return Err(DisplayEpochEnded.into());
            }
            value => value?,
        };
        require_epoch(expected, &snapshot)?;
        let control = self
            .control
            .as_ref()
            .context("display requires a coordinator")?;
        // SAFETY: these borrowed process/manual-reset event handles remain
        // owned by Authority. No event is reset or consumed by these waits.
        unsafe {
            ensure!(
                WaitForSingleObject(observer.event(), 0) == WAIT_TIMEOUT,
                "consume pending session observations before display control"
            );
            ensure!(
                WaitForSingleObject(control.owner.0, 0) == WAIT_TIMEOUT,
                "display coordinator is no longer alive"
            );
            ensure!(
                WaitForSingleObject(control.stop.0, 0) == WAIT_TIMEOUT,
                "display coordinator has stopped the host"
            );
            if !cleanup_only {
                ensure!(
                    self.allowed() && WaitForSingleObject(control.revoke.0, 0) == WAIT_TIMEOUT,
                    "remote display configuration permission was revoked"
                );
            }
        }
        ensure!(!self.cleaned, "display cleanup was already acknowledged");
        Ok(())
    }
}

pub(super) fn same_placement_epoch(
    grant: &PlacementGrant,
    snapshot: &SessionSnapshot,
) -> Result<bool> {
    if grant.retired
        || snapshot.session_id != grant.session.session_id
        || snapshot.logon_time_100ns != grant.session.logon_time_100ns
        || snapshot.lock == LockState::Locked
        || matches!(
            snapshot.state,
            ConnectionState::Disconnected | ConnectionState::Down | ConnectionState::Reset
        )
        || snapshot
            .console_session_id
            .is_some_and(|_| snapshot.is_console() != grant.console)
        || (snapshot.connect_time_100ns > 0
            && snapshot.connect_time_100ns != grant.connect_time_100ns)
    {
        return Ok(false);
    }
    ensure!(
        (grant.console || grant.connect_time_100ns > 0)
            && snapshot.state == ConnectionState::Active
            && snapshot.lock == LockState::Unlocked
            && snapshot.console_session_id.is_some()
            && snapshot.connect_time_100ns == grant.connect_time_100ns,
        "original placement epoch is not currently observable and unlocked"
    );
    Ok(true)
}

fn require_epoch(grant: &DisplayGrant, snapshot: &SessionSnapshot) -> Result<()> {
    if snapshot.session_id != grant.session.session_id
        || snapshot.logon_time_100ns != grant.session.logon_time_100ns
        || snapshot.is_console()
        || matches!(
            snapshot.state,
            ConnectionState::Disconnected | ConnectionState::Down | ConnectionState::Reset
        )
        || (snapshot.connect_time_100ns > 0
            && snapshot.connect_time_100ns != grant.connect_time_100ns)
    {
        return Err(DisplayEpochEnded.into());
    }
    ensure!(
        grant.connect_time_100ns > 0
            && snapshot.connect_time_100ns == grant.connect_time_100ns
            && snapshot.state == ConnectionState::Active
            && snapshot.lock == LockState::Unlocked
            && snapshot.console_session_id.is_some(),
        "original remote display epoch is not currently observable and unlocked"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_preserves_same_epoch_after_input_revocation_but_not_native_transitions() {
        let mut grant = PlacementGrant {
            session: SessionIdentity {
                session_id: 2,
                user_sid: "S-1-5-21-1".into(),
                authentication_id: 17,
                logon_time_100ns: 8,
            },
            connect_time_100ns: 10,
            console: false,
            retired: false,
        };
        let mut current = SessionSnapshot {
            session_id: 2,
            state: ConnectionState::Active,
            lock: LockState::Unlocked,
            console_session_id: Some(1),
            logon_time_100ns: 8,
            connect_time_100ns: 10,
            disconnect_time_100ns: 0,
            protocol: 0,
        };
        assert!(same_placement_epoch(&grant, &current).unwrap());
        for mutate in [
            |s: &mut SessionSnapshot| s.lock = LockState::Locked,
            |s: &mut SessionSnapshot| s.console_session_id = Some(2),
            |s: &mut SessionSnapshot| s.connect_time_100ns = 11,
            |s: &mut SessionSnapshot| s.logon_time_100ns = 9,
            |s: &mut SessionSnapshot| s.state = ConnectionState::Disconnected,
        ] {
            let mut changed = current.clone();
            mutate(&mut changed);
            assert!(!same_placement_epoch(&grant, &changed).unwrap());
        }
        for mutate in [
            |s: &mut SessionSnapshot| s.console_session_id = None,
            |s: &mut SessionSnapshot| s.connect_time_100ns = 0,
        ] {
            let mut unknown = current.clone();
            mutate(&mut unknown);
            assert!(same_placement_epoch(&grant, &unknown).is_err());
        }
        // A standalone console owner also keeps its exact original epoch;
        // becoming remote cannot silently renew this cleanup grant.
        grant.console = true;
        current.console_session_id = Some(2);
        assert!(same_placement_epoch(&grant, &current).unwrap());
        current.console_session_id = Some(1);
        assert!(!same_placement_epoch(&grant, &current).unwrap());
        current.console_session_id = Some(2);
        grant.retired = true;
        // A lock followed by unlock may return identical cached facts; the
        // observed native transition must still retire this original lease.
        assert!(!same_placement_epoch(&grant, &current).unwrap());
    }

    #[test]
    fn standalone_and_unassigned_coordinated_authority_preserve_displays() {
        assert!(
            super::super::tests::local_granted()
                .remote_display_grant()
                .unwrap()
                .is_none()
        );
        let (authority, _control) = super::super::tests::coordinated();
        assert!(authority.remote_display_grant().unwrap().is_none());
    }

    #[test]
    fn only_proven_epoch_end_is_classified_as_ended() {
        let grant = DisplayGrant {
            run_id: "test".into(),
            generation: 7,
            session: SessionIdentity {
                session_id: 2,
                user_sid: "S-1-5-21-1".into(),
                authentication_id: 17,
                logon_time_100ns: 8,
            },
            connect_time_100ns: 10,
            backend: RemoteDisplayBackend::LoopbackRdp {
                display_pipe: r"\\.\pipe\test".into(),
            },
        };
        let baseline = SessionSnapshot {
            session_id: 2,
            state: ConnectionState::Active,
            lock: LockState::Unlocked,
            console_session_id: Some(1),
            logon_time_100ns: 8,
            connect_time_100ns: 10,
            disconnect_time_100ns: 0,
            protocol: 0,
        };
        require_epoch(&grant, &baseline).unwrap();
        for mutate in [
            |s: &mut SessionSnapshot| s.console_session_id = Some(2),
            |s: &mut SessionSnapshot| s.state = ConnectionState::Disconnected,
            |s: &mut SessionSnapshot| s.connect_time_100ns = 11,
            |s: &mut SessionSnapshot| s.logon_time_100ns = 9,
        ] {
            let mut snapshot = baseline.clone();
            mutate(&mut snapshot);
            assert!(
                require_epoch(&grant, &snapshot)
                    .unwrap_err()
                    .is::<DisplayEpochEnded>()
            );
        }
        for mutate in [
            |s: &mut SessionSnapshot| s.console_session_id = None,
            |s: &mut SessionSnapshot| s.lock = LockState::Locked,
            |s: &mut SessionSnapshot| s.connect_time_100ns = 0,
        ] {
            let mut snapshot = baseline.clone();
            mutate(&mut snapshot);
            assert!(
                !require_epoch(&grant, &snapshot)
                    .unwrap_err()
                    .is::<DisplayEpochEnded>()
            );
        }
    }
}
