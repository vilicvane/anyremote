use super::{
    ActivationOutcome, CleanupResult, Command, ControlRequest, InputCommand, InputOutcome,
    InputRequest, InputSnapshot, KeyboardEvent, ServerEvent,
};

impl ControlRequest {
    /// Validate scalar wire limits before issuing native operations.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self.command {
            Command::Attach { window_id } => {
                anyhow::ensure!(window_id != 0, "window ID must be nonzero")
            }
            Command::Detach { attachment }
            | Command::Activate { attachment }
            | Command::RequestKeyframe { attachment } => {
                anyhow::ensure!(attachment != 0, "attachment must be nonzero")
            }
            Command::Resize { attachment, size } => anyhow::ensure!(
                attachment != 0 && size.iter().all(|n| *n > 0 && *n <= 16384),
                "invalid resize extent or attachment"
            ),
            _ => (),
        }
        Ok(())
    }
}

impl InputRequest {
    /// Bounds raw input without replacing the receiver's epoch/ownership checks.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.attachment != 0, "attachment must be nonzero");
        match &self.command {
            InputCommand::Keyboard { sequence, events } => {
                anyhow::ensure!(
                    *sequence != 0 && !events.is_empty() && events.len() <= 256,
                    "invalid keyboard batch size/sequence"
                );
                for event in events {
                    match event {
                        KeyboardEvent::KeyboardReset { epoch } => {
                            anyhow::ensure!(*epoch != 0, "epoch must be nonzero")
                        }
                        KeyboardEvent::KeyEvent {
                            epoch,
                            key,
                            down,
                            repeat,
                            repeat_count,
                            ..
                        } => {
                            anyhow::ensure!(
                                *epoch != 0
                                    && *repeat_count != 0
                                    && (*down || (!repeat && *repeat_count == 1)),
                                "invalid key transition"
                            );
                            anyremote_input::validate_key_identity((*key).into())?;
                        }
                    }
                }
            }
            InputCommand::BeginClick {
                sequence,
                epoch,
                mapping_id,
                ..
            } => anyhow::ensure!(
                *sequence != 0 && *epoch != 0 && *mapping_id != 0,
                "begin-click sequence/epoch/mapping must be nonzero"
            ),
            InputCommand::PointerMove {
                epoch, mapping_id, ..
            }
            | InputCommand::Button {
                epoch, mapping_id, ..
            }
            | InputCommand::Wheel {
                epoch, mapping_id, ..
            } => anyhow::ensure!(
                *epoch != 0 && *mapping_id != 0,
                "pointer epoch/mapping must be nonzero"
            ),
            InputCommand::Release => (),
        }
        Ok(())
    }
}

impl InputSnapshot {
    /// Check bounded native ownership before applying a received snapshot.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.keyboard.pressed.len() <= 256 && self.buttons.len() <= 5,
            "input ownership exceeds native bounds"
        );
        anyhow::ensure!(
            !self.keyboard.synchronized || self.keyboard.epoch != 0,
            "synchronized input requires a nonzero epoch"
        );
        for (index, key) in self.keyboard.pressed.iter().enumerate() {
            anyremote_input::validate_key_identity((*key).into())?;
            anyhow::ensure!(
                !self.keyboard.pressed[..index].contains(key),
                "duplicate owned key"
            );
        }
        for (index, button) in self.buttons.iter().enumerate() {
            anyhow::ensure!(
                !self.buttons[..index].contains(button),
                "duplicate owned button"
            );
        }
        Ok(())
    }
}

fn validate_cleanup(state: &InputSnapshot, cleanup: Option<&CleanupResult>) -> anyhow::Result<()> {
    state.validate()?;
    if let Some(cleanup) = cleanup {
        anyhow::ensure!(
            !state.keyboard.synchronized,
            "attempted cleanup must invalidate synchronization"
        );
        if matches!(cleanup, CleanupResult::Complete) {
            anyhow::ensure!(
                state.keyboard.pressed.is_empty() && state.buttons.is_empty(),
                "completed cleanup cannot retain native ownership"
            );
        }
    }
    Ok(())
}

impl ServerEvent {
    /// Validate result contracts before an application changes local state.
    /// Native cleanup/lease truth remains the host's responsibility; this checks
    /// that a wire result does not contradict its own observed state.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::Activation {
                attachment,
                outcome,
                window,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0 && window.window_id != 0,
                    "activation requires an attachment and window"
                );
                anyhow::ensure!(
                    (matches!(outcome, ActivationOutcome::Foreground)) == window.foreground,
                    "activation outcome contradicts observed foreground state"
                );
            }
            Self::InputResult {
                attachment,
                sequence,
                outcome,
                state,
                cleanup,
                ..
            } => {
                anyhow::ensure!(*sequence != Some(0), "input sequence must be nonzero");
                if matches!(outcome, InputOutcome::Accepted) {
                    anyhow::ensure!(state.is_some(), "accepted input requires post-state");
                    anyhow::ensure!(
                        !matches!(cleanup, Some(CleanupResult::Pending { .. })),
                        "accepted input cannot leave failed cleanup"
                    );
                }
                if let Some(state) = state {
                    anyhow::ensure!(*attachment != 0, "owned input state requires an attachment");
                    validate_cleanup(state, cleanup.as_ref())?;
                } else {
                    anyhow::ensure!(cleanup.is_none(), "cleanup requires an owned post-state");
                }
            }
            Self::InputState {
                attachment,
                state,
                cleanup,
            } => {
                anyhow::ensure!(*attachment != 0, "input state requires an attachment");
                validate_cleanup(state, cleanup.as_ref())?;
            }
            Self::Detached { attachment, .. } | Self::AttachmentRetired { attachment, .. } => {
                anyhow::ensure!(*attachment != 0, "retirement requires an attachment");
            }
            _ => (),
        }
        Ok(())
    }
}
