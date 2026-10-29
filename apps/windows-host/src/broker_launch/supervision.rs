//! Retain startup lifetimes even when a launch future is cancelled.
use super::*;
use std::{
    os::windows::io::OwnedHandle,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Empty,
    Consent,
    Bootstrap,
    OwnerRequested,
    OwnerKnown,
    HelloMayHaveAdmitted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unknown_shell_outcome_does_not_prove_absence_and_late_cancel_remains_sticky() {
        let supervision = Supervision::default();
        supervision.0.state.lock().unwrap().phase = Phase::Consent;
        supervision.cancel();
        supervision.shell_finished(None, false, &tokio::runtime::Handle::current());
        assert!(!supervision.prehello_settled());
        tokio::time::timeout(Duration::from_secs(1), supervision.cancelled())
            .await
            .unwrap();
        supervision.shell_finished(None, true, &tokio::runtime::Handle::current());
        assert!(
            supervision.prehello_settled(),
            "explicit native UAC rejection proves no launch"
        );
        assert!(supervision.is_cancelled());
    }

    #[test]
    fn unknown_child_creation_and_possible_hello_never_become_prehello_cleanup() {
        let supervision = Supervision::default();
        assert!(supervision.prehello_settled());
        supervision.owner_requested();
        assert!(!supervision.prehello_settled());
        supervision.hello_may_have_admitted();
        supervision.cancel();
        assert!(!supervision.prehello_settled());
    }

    #[tokio::test]
    async fn every_registered_cancellation_waiter_is_woken() {
        let supervision = Supervision::default();
        let other = supervision.clone();
        let task = tokio::spawn(async move {
            other.cancelled().await;
        });
        tokio::task::yield_now().await;
        supervision.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), supervision.cancelled())
            .await
            .unwrap();
    }
}

#[derive(Default)]
struct State {
    phase: Phase,
    revoke: Option<transport::Event>,
    bootstrap: Option<Arc<OwnedHandle>>,
    owner: Option<Arc<peer::Peer>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cancelled: AtomicBool,
    changed: tokio::sync::Notify,
    cancellation: tokio::sync::Notify,
}

#[derive(Clone, Default)]
pub(crate) struct Supervision(Arc<Shared>);

impl Supervision {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        if let Some(revoke) = &self
            .0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoke
        {
            let _ = revoke.signal();
        }
        self.0.cancellation.notify_waiters();
        self.0.changed.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        loop {
            let changed = self.0.cancellation.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            changed.await;
        }
    }

    pub async fn changed(&self) {
        self.0.changed.notified().await;
    }

    pub(super) fn begin(&self, revoke: transport::Event) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = Phase::Consent;
        state.revoke = Some(revoke.clone());
        if self.is_cancelled() {
            let _ = revoke.signal();
        }
    }

    pub(super) fn shell_finished(
        &self,
        process: Option<Arc<OwnedHandle>>,
        absence_confirmed: bool,
        runtime: &tokio::runtime::Handle,
    ) {
        {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.phase = if process.is_some() {
                Phase::Bootstrap
            } else if absence_confirmed {
                Phase::Empty
            } else {
                Phase::Consent
            };
            state.bootstrap = process.clone();
        }
        self.0.changed.notify_one();
        if let Some(process) = process {
            let supervision = self.clone();
            runtime.spawn(async move {
                let _ = peer::wait_handle(process, None).await;
                supervision.0.changed.notify_one();
            });
        }
    }

    pub(super) fn owner_requested(&self) {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::OwnerRequested;
    }

    pub(super) fn owner(&self, owner: Arc<peer::Peer>) {
        {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.phase = Phase::OwnerKnown;
            state.owner = Some(owner.clone());
        }
        let supervision = self.clone();
        tokio::spawn(async move {
            let _ = owner.wait_for_exit().await;
            supervision.0.changed.notify_one();
        });
    }

    pub fn hello_may_have_admitted(&self) {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::HelloMayHaveAdmitted;
    }

    /// No actor could exist, and every known startup process has actually exited.
    /// Consent still in Windows and an unknown child outcome are not absence.
    pub fn prehello_settled(&self) -> bool {
        use windows::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
        let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            state.phase,
            Phase::Consent | Phase::OwnerRequested | Phase::HelloMayHaveAdmitted
        ) {
            return false;
        }
        let bootstrap_exited = state.bootstrap.as_ref().is_none_or(|process| {
            // SAFETY: the original Shell process handle is retained by State.
            unsafe { WaitForSingleObject(peer::raw(process), 0) == WAIT_OBJECT_0 }
        });
        bootstrap_exited
            && state
                .owner
                .as_ref()
                .is_none_or(|owner| owner.is_alive().is_ok_and(|alive| !alive))
    }
}
