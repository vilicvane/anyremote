use super::{Button, KeyIdentity, KeyboardEvent, KeyboardState};

impl From<anyremote_input::KeyIdentity> for KeyIdentity {
    fn from(key: anyremote_input::KeyIdentity) -> Self {
        Self {
            virtual_key: key.virtual_key,
            scan_code: key.scan_code,
            extended: key.extended,
        }
    }
}
impl From<KeyIdentity> for anyremote_input::KeyIdentity {
    fn from(key: KeyIdentity) -> Self {
        Self {
            virtual_key: key.virtual_key,
            scan_code: key.scan_code,
            extended: key.extended,
        }
    }
}
impl From<anyremote_input::KeyboardEvent> for KeyboardEvent {
    fn from(event: anyremote_input::KeyboardEvent) -> Self {
        match event {
            anyremote_input::KeyboardEvent::KeyboardReset { epoch } => {
                Self::KeyboardReset { epoch }
            }
            anyremote_input::KeyboardEvent::KeyEvent {
                epoch,
                key,
                down,
                repeat,
                repeat_count,
                system,
            } => Self::KeyEvent {
                epoch,
                key: key.into(),
                down,
                repeat,
                repeat_count,
                system,
            },
        }
    }
}
impl From<KeyboardEvent> for anyremote_input::KeyboardEvent {
    fn from(event: KeyboardEvent) -> Self {
        match event {
            KeyboardEvent::KeyboardReset { epoch } => Self::KeyboardReset { epoch },
            KeyboardEvent::KeyEvent {
                epoch,
                key,
                down,
                repeat,
                repeat_count,
                system,
            } => Self::KeyEvent {
                epoch,
                key: key.into(),
                down,
                repeat,
                repeat_count,
                system,
            },
        }
    }
}
impl From<anyremote_input::KeyboardState> for KeyboardState {
    fn from(state: anyremote_input::KeyboardState) -> Self {
        Self {
            epoch: state.epoch,
            synchronized: state.synchronized,
            pressed: state.pressed.into_iter().map(Into::into).collect(),
        }
    }
}
impl From<KeyboardState> for anyremote_input::KeyboardState {
    fn from(state: KeyboardState) -> Self {
        Self {
            epoch: state.epoch,
            synchronized: state.synchronized,
            pressed: state.pressed.into_iter().map(Into::into).collect(),
        }
    }
}
impl From<anyremote_input::Button> for Button {
    fn from(value: anyremote_input::Button) -> Self {
        match value {
            anyremote_input::Button::Left => Self::Left,
            anyremote_input::Button::Right => Self::Right,
            anyremote_input::Button::Middle => Self::Middle,
            anyremote_input::Button::X1 => Self::X1,
            anyremote_input::Button::X2 => Self::X2,
        }
    }
}
impl From<Button> for anyremote_input::Button {
    fn from(value: Button) -> Self {
        match value {
            Button::Left => Self::Left,
            Button::Right => Self::Right,
            Button::Middle => Self::Middle,
            Button::X1 => Self::X1,
            Button::X2 => Self::X2,
        }
    }
}
