use super::{Command, ControlRequest, InputCommand, InputRequest, KeyboardEvent};

impl ControlRequest {
    /// Validate scalar wire limits before issuing native operations.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.id != 0, "request ID must be nonzero");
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
        anyhow::ensure!(
            self.id != 0 && self.attachment != 0,
            "input identity must be nonzero"
        );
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
