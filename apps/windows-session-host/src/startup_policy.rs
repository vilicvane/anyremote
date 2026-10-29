//! Connection setup is not an active remote grant. Windows may lock or detach
//! the original console while transferring it to the provider.
#![cfg_attr(not(windows), allow(dead_code))]
use anyremote_windows_session::{
    ConnectionState, LockState, SessionChange, SessionIdentity, SessionSnapshot,
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Ready,
    DisplayReady,
    Done,
    Failed,
    ReturnRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    IdentityChanged,
    Logoff,
    ConfirmedLocalTakeover,
    AmbiguousHandoff,
    ProviderDone,
    ProviderFailed,
    ReturnRequested,
    ObservationFailed,
}

#[derive(Debug, Serialize)]
pub struct StartupPolicy {
    #[serde(skip)]
    identity: SessionIdentity,
    remote_observed: bool,
    remote_connect_epoch: Option<i64>,
    ready: bool,
    display_ready: bool,
    rejection: Option<Rejection>,
    local_takeover: bool,
    ambiguous_handoff: bool,
    current: Option<SessionSnapshot>,
}

impl StartupPolicy {
    pub fn new(identity: SessionIdentity, original: SessionSnapshot) -> Self {
        Self {
            identity,
            remote_observed: remote(&original),
            remote_connect_epoch: None,
            ready: false,
            display_ready: false,
            rejection: None,
            local_takeover: false,
            ambiguous_handoff: false,
            current: Some(original),
        }
    }

    pub fn signal(&mut self, signal: Signal) {
        match signal {
            Signal::Ready => self.ready = true,
            Signal::DisplayReady => self.display_ready = true,
            Signal::Done => self.reject(Rejection::ProviderDone),
            Signal::Failed => self.reject(Rejection::ProviderFailed),
            Signal::ReturnRequested => self.reject(Rejection::ReturnRequested),
        }
    }

    pub fn observe(&mut self, change: &SessionChange) {
        let snapshot = &change.snapshot;
        if snapshot.session_id != self.identity.session_id
            || snapshot.logon_time_100ns != self.identity.logon_time_100ns
        {
            self.reject(Rejection::IdentityChanged);
        } else if change.causes.logoff {
            self.reject(Rejection::Logoff);
        } else if self.remote_observed && (snapshot.is_console() || change.causes.local_takeover) {
            self.local_takeover = true;
            self.reject(Rejection::ConfirmedLocalTakeover);
        } else if change.causes.local_takeover && change.causes.remote_connect {
            // The coalesced batch lost the order of remote and console changes.
            // Do not authorize it or label it a confirmed human takeover.
            self.ambiguous_handoff = true;
            self.reject(Rejection::AmbiguousHandoff);
        }
        // A query can already reflect a new remote connection while its WTS
        // notification is still in flight. Keep this admission prerequisite
        // separate from snapshot-based history used to detect local takeover.
        if change.causes.remote_disconnect
            || self
                .remote_connect_epoch
                .is_some_and(|epoch| epoch != snapshot.connect_time_100ns)
        {
            self.remote_connect_epoch = None;
        }
        if change.causes.remote_connect && !change.causes.remote_disconnect {
            self.remote_connect_epoch = Some(snapshot.connect_time_100ns);
        }
        self.remote_observed |= remote(snapshot);
        self.current = Some(snapshot.clone());
    }

    /// A pending native refresh invalidates admission but retains transition history.
    pub fn invalidate(&mut self) {
        self.current = None;
        if self.rejection.is_some() {
            // Terminating before refresh drains may hide a human return. The
            // next recovery observer cannot reconstruct that missing chronology.
            self.ambiguous_handoff = true;
        }
    }

    pub fn observation_failed(&mut self) {
        self.reject(Rejection::ObservationFailed);
        self.invalidate();
    }

    /// A fresh native token must still identify the exact original logon.
    pub fn verify_identity(&mut self, identity: &SessionIdentity) {
        if &self.identity != identity {
            self.reject(Rejection::IdentityChanged);
        }
    }

    pub fn rejection(&self) -> Option<Rejection> {
        self.rejection
    }

    pub fn local_takeover(&self) -> bool {
        self.local_takeover
    }

    pub fn ambiguous_handoff(&self) -> bool {
        self.ambiguous_handoff
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn display_ready(&self) -> bool {
        self.display_ready
    }

    pub fn can_launch(&self) -> bool {
        self.rejection.is_none()
            && self.ready
            && self.display_ready
            && self.current.as_ref().is_some_and(|snapshot| {
                remote_unlocked(snapshot)
                    && self.remote_connect_epoch == Some(snapshot.connect_time_100ns)
            })
    }

    fn reject(&mut self, reason: Rejection) {
        self.rejection.get_or_insert(reason);
    }
}

pub fn remote_unlocked(snapshot: &SessionSnapshot) -> bool {
    remote(snapshot) && snapshot.lock == LockState::Unlocked
}

fn remote(snapshot: &SessionSnapshot) -> bool {
    snapshot.state == ConnectionState::Active
        && snapshot
            .console_session_id
            .is_some_and(|id| id != snapshot.session_id)
}

#[cfg(test)]
#[path = "startup_policy_tests.rs"]
mod tests;
