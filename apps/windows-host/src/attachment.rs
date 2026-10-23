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

    pub fn release(&mut self, state: &mut SessionState, text: CleanupResult) -> CleanupResult {
        self.stream.trace("input_release_begin");
        let cleanup = release_lease(state, self.identity.id, text, || {
            self.input.release_all().map_err(anyhow::Error::from)
        });
        self.stream.trace("input_release_end");
        cleanup
    }

    /// Logical retirement precedes native cleanup. A pending cleanup continues
    /// to hold the lease after this controller transfers ownership to quarantine.
    pub fn retire(
        mut self,
        state: &mut SessionState,
        text: CleanupResult,
    ) -> Result<CleanupResult> {
        self.stream.trace("retire_begin");
        state.detach(self.identity.connection_id, self.identity.id)?;
        let cleanup = self.release(state, text);
        self.stream.trace("attachment_drop_begin");
        drop(self);
        Ok(cleanup)
    }
}

fn release_lease(
    state: &mut SessionState,
    attachment: u64,
    text: CleanupResult,
    release: impl FnOnce() -> Result<()>,
) -> CleanupResult {
    let held = matches!(state.snapshot().lease,
        LeaseState::Held { attachment: id } | LeaseState::Releasing { attachment: id } if id == attachment);
    let result = (|| -> Result<()> {
        if held {
            state.begin_release(attachment)?;
        }
        release()?;
        if held && matches!(text, CleanupResult::Complete) {
            state.confirm_released(attachment)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => text,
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
        let failed = release_lease(&mut state, a.id, CleanupResult::Complete, || {
            anyhow::bail!("native UP failed")
        });
        assert!(matches!(failed, CleanupResult::Pending { .. }));
        assert!(state.snapshot().attachments.is_empty());
        let b = state.attach(connection, 1, 20).unwrap();
        assert!(state.claim_control(connection, b.id).is_err());
        assert!(matches!(
            release_lease(&mut state, a.id, CleanupResult::Complete, || Ok(())),
            CleanupResult::Complete
        ));
        state.claim_control(connection, b.id).unwrap();
    }

    #[test]
    fn releasing_a_view_without_a_lease_still_cleans_native_state() {
        let mut state = SessionState::new(1).unwrap();
        let mut called = false;
        assert!(matches!(
            release_lease(&mut state, 1, CleanupResult::Complete, || {
                called = true;
                Ok(())
            }),
            CleanupResult::Complete
        ));
        assert!(called);
        assert_eq!(state.snapshot().lease, LeaseState::Available);
    }

    #[test]
    fn text_cleanup_does_not_delay_native_up_but_blocks_the_next_controller() {
        let mut state = SessionState::new(1).unwrap();
        let connection = state.connect("fixture".into()).unwrap();
        let a = state.attach(connection, 1, 10).unwrap();
        state.claim_control(connection, a.id).unwrap();
        let mut released = false;
        let cleanup = release_lease(
            &mut state,
            a.id,
            CleanupResult::Pending {
                error: Failure {
                    code: ErrorCode::CleanupPending,
                    message: "composition cancellation in flight".into(),
                },
            },
            || {
                released = true;
                Ok(())
            },
        );
        assert!(released);
        assert!(matches!(cleanup, CleanupResult::Pending { .. }));
        assert_eq!(
            state.snapshot().lease,
            LeaseState::Releasing { attachment: a.id }
        );
        let b = state.attach(connection, 1, 20).unwrap();
        assert!(state.claim_control(connection, b.id).is_err());
        assert!(matches!(
            release_lease(&mut state, a.id, CleanupResult::Complete, || Ok(())),
            CleanupResult::Complete
        ));
        state.claim_control(connection, b.id).unwrap();
    }
}
