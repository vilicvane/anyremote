//! A view's native resources and the single path for releasing their input.
use crate::window_stream::WindowStream;
use anyhow::Result;
use anyremote_session::{
    Attachment, Button, CleanupResult, ErrorCode, Failure, InputSnapshot, LeaseState, SessionState,
};
use anyremote_windows_control::{ClientPoint, InputController, TrackedWindow, WindowSnapshot};

pub(crate) struct ActiveAttachment {
    pub identity: Attachment,
    pub target: TrackedWindow,
    pub input: InputController,
    pub stream: WindowStream,
    pub previous: WindowSnapshot,
    pub family_foreground: bool,
}

impl ActiveAttachment {
    pub fn input_snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            keyboard: self.input.keyboard_state().into(),
            buttons: [
                Button::Left,
                Button::Right,
                Button::Middle,
                Button::X1,
                Button::X2,
            ]
            .into_iter()
            .filter(|button| self.input.owns_button((*button).into()))
            .collect(),
        }
    }

    pub fn pointer(
        &self,
        mapping: u64,
        point: [i32; 2],
        release: bool,
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        if release {
            return Ok((self.previous.clone(), ClientPoint { x: 0, y: 0 }));
        }
        self.stream.pointer(mapping, point)
    }

    pub fn release(&mut self, state: &mut SessionState) -> CleanupResult {
        self.stream.trace("input_release_begin");
        let cleanup = release_lease(state, self.identity.id, || {
            self.input.release_all().map_err(anyhow::Error::from)
        });
        self.stream.trace("input_release_end");
        cleanup
    }

    /// Logical retirement precedes native cleanup. A pending cleanup continues
    /// to hold the lease after this controller transfers ownership to quarantine.
    pub fn retire(mut self, state: &mut SessionState) -> Result<CleanupResult> {
        self.stream.trace("retire_begin");
        state.detach(self.identity.connection_id, self.identity.id)?;
        let cleanup = self.release(state);
        self.stream.trace("attachment_drop_begin");
        drop(self);
        Ok(cleanup)
    }
}

fn release_lease(
    state: &mut SessionState,
    attachment: u64,
    release: impl FnOnce() -> Result<()>,
) -> CleanupResult {
    let held = matches!(state.snapshot().lease,
        LeaseState::Held { attachment: id } | LeaseState::Releasing { attachment: id } if id == attachment);
    let result = (|| -> Result<()> {
        if held {
            state.begin_release(attachment)?;
        }
        release()?;
        if held {
            state.confirm_released(attachment)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => CleanupResult::Complete,
        Err(error) => CleanupResult::Pending {
            error: Failure {
                code: ErrorCode::CleanupPending,
                message: format!("{error:#}"),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_view_cannot_let_another_controller_acquire_pending_ownership() {
        let mut state = SessionState::new(1).unwrap();
        let connection = state.connect("fixture".into()).unwrap();
        let a = state.attach(connection, 1, 10).unwrap();
        state.claim_control(connection, a.id).unwrap();
        state.detach(connection, a.id).unwrap();
        let failed = release_lease(&mut state, a.id, || anyhow::bail!("native UP failed"));
        assert!(matches!(failed, CleanupResult::Pending { .. }));
        assert!(state.snapshot().attachments.is_empty());
        let b = state.attach(connection, 1, 20).unwrap();
        assert!(state.claim_control(connection, b.id).is_err());
        assert!(matches!(
            release_lease(&mut state, a.id, || Ok(())),
            CleanupResult::Complete
        ));
        state.claim_control(connection, b.id).unwrap();
    }

    #[test]
    fn releasing_a_view_without_a_lease_still_cleans_native_state() {
        let mut state = SessionState::new(1).unwrap();
        let mut called = false;
        assert!(matches!(
            release_lease(&mut state, 1, || {
                called = true;
                Ok(())
            }),
            CleanupResult::Complete
        ));
        assert!(called);
        assert_eq!(state.snapshot().lease, LeaseState::Available);
    }
}
