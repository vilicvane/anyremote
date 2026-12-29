//! Private, closed IPC between the Medium host and its High input owner.
//! Shared with the host through `#[path]`; never a public network protocol.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub const VERSION: u16 = 1;
pub const MAX_FRAME_BYTES: usize = 65_536;
pub const MAX_KEYS: usize = 256;
pub const MAX_DIAGNOSTIC_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessKey {
    pub pid: u32,
    pub created_100ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginFacts {
    pub session_id: u32,
    pub user_sid: String,
    pub authentication_id: u64,
    pub logon_time_100ns: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenFacts {
    pub login: LoginFacts,
    pub logon_sid: String,
    pub integrity_rid: u32,
    pub elevated: bool,
    pub elevation_type: u32,
    pub ui_access: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostHello {
    pub version: u16,
    pub run_nonce: [u8; 32],
    pub host: ProcessKey,
    pub expected_helper: ProcessKey,
    pub authority_generation: u64,
    pub login: LoginFacts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloAck {
    pub version: u16,
    pub run_nonce: [u8; 32],
    pub host: ProcessKey,
    pub helper: ProcessKey,
    pub host_token: TokenFacts,
    pub helper_token: TokenFacts,
    pub linked_medium_authentication_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindAttempt {
    pub authority_generation: u64,
    pub attempt_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParentDisplayStamp {
    pub display_id: u64,
    pub topology_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorFacts {
    pub device_name: String,
    pub bounds: [i32; 4],
    pub virtual_bounds: [i32; 4],
    pub dpi: [u32; 2],
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindRequest {
    pub attempt: BindAttempt,
    pub parent_display: ParentDisplayStamp,
    pub monitor: MonitorFacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub virtual_key: u16,
    pub scan_code: u16,
    pub extended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeyboardEvent {
    Reset {
        epoch: u64,
    },
    Key {
        epoch: u64,
        key: Key,
        down: bool,
        repeat: bool,
        repeat_count: u16,
        system: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentedPoint {
    pub mapping_id: u64,
    pub screen: [i32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerDevice {
    Touch,
    Pen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerPhase {
    Hover,
    Down,
    Update,
    Up,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerContact {
    pub id: u32,
    pub phase: PointerPhase,
    pub screen: [i32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_size: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<u32>,
    #[serde(default)]
    pub pen_flags: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputOp {
    Keyboard {
        sequence: u64,
        events: Vec<KeyboardEvent>,
    },
    BeginClick {
        sequence: u64,
        epoch: u64,
        point: PresentedPoint,
        button: Button,
    },
    Move {
        epoch: u64,
        point: PresentedPoint,
    },
    Button {
        epoch: u64,
        point: PresentedPoint,
        button: Button,
        down: bool,
    },
    Wheel {
        epoch: u64,
        point: PresentedPoint,
        delta: i16,
        horizontal: bool,
    },
    BeginPointer {
        sequence: u64,
        epoch: u64,
        mapping_id: u64,
        device: PointerDevice,
        contacts: Vec<PointerContact>,
    },
    PointerFrame {
        epoch: u64,
        mapping_id: u64,
        device: PointerDevice,
        contacts: Vec<PointerContact>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseMode {
    KeepBinding,
    RetireBinding,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Mutation {
    Bind(BindRequest),
    Input { binding_id: u64, input: InputOp },
    Release { binding_id: u64, mode: ReleaseMode },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RevokeScope {
    Binding { binding_id: u64 },
    Run {},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeReason {
    ViewReplaced,
    ClientDisconnected,
    LocalAuthorityRevoked,
    SourceInvalidated,
    OperationUncertain,
    HostStopping,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostFrame {
    Hello(HostHello),
    Operation {
        op_id: u64,
        command: Mutation,
    },
    Revoke {
        scope: RevokeScope,
        reason: RevokeReason,
    },
    Shutdown {},
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputState {
    pub epoch: u64,
    pub synchronized: bool,
    pub pressed: Vec<Key>,
    pub buttons: Vec<Button>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    InvalidRequest,
    StaleBinding,
    StaleMapping,
    StaleInput,
    WrongDesktop,
    ForeignInput,
    ObservationLost,
    Native,
    CleanupPending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
    pub hresult: Option<i32>,
    pub partial_repeat: Option<PartialRepeat>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialRepeat {
    pub requested: u16,
    pub inserted: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Cleanup {
    Complete {},
    Pending { error: Failure },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingPhase {
    Bound,
    Releasing,
    Retiring,
    Retired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingStatus {
    pub binding_id: u64,
    pub attempt: BindAttempt,
    pub parent_display: ParentDisplayStamp,
    pub monitor: MonitorFacts,
    pub phase: BindingPhase,
    pub input: InputState,
    pub cleanup: Option<Cleanup>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Allowed,
    Revoked,
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub run: RunPhase,
    pub binding: Option<BindingStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Value {
    Bound { binding_id: u64 },
    Applied { keyboard_sequence: Option<u64> },
    ReleaseStarted {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Accepted { value: Value },
    Rejected { error: Failure },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeReason {
    CleanupProgress,
    BindingInvalidated,
    RunRevoked,
    ShuttingDown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Notice {
    HelloAck(HelloAck),
    Completed {
        op_id: u64,
        outcome: Outcome,
        status: Status,
    },
    Changed {
        reason: ChangeReason,
        status: Status,
    },
    Stopped {
        status: Status,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperFrame {
    pub notice_seq: u64,
    pub notice: Notice,
}

impl HostFrame {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Hello(hello) => hello.validate(),
            Self::Operation { op_id, command } => {
                ensure!(*op_id != 0, "zero operation identity");
                match command {
                    Mutation::Bind(request) => request.validate(),
                    Mutation::Input { binding_id, input } => {
                        ensure!(*binding_id != 0, "zero binding identity");
                        input.validate()
                    }
                    Mutation::Release { binding_id, .. } => {
                        ensure!(*binding_id != 0, "zero binding identity");
                        Ok(())
                    }
                }
            }
            Self::Revoke {
                scope: RevokeScope::Binding { binding_id },
                ..
            } => {
                ensure!(*binding_id != 0, "zero binding identity");
                Ok(())
            }
            Self::Revoke { .. } | Self::Shutdown {} => Ok(()),
        }
    }
}

impl HostHello {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported broker protocol");
        ensure!(self.run_nonce != [0; 32], "zero run nonce");
        ensure!(self.authority_generation != 0, "zero authority generation");
        self.host.validate()?;
        self.expected_helper.validate()?;
        self.login.validate()
    }
}

impl ProcessKey {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.pid != 0 && self.created_100ns != 0,
            "invalid process identity"
        );
        Ok(())
    }
}

impl LoginFacts {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.session_id != 0 && self.session_id != u32::MAX,
            "invalid user session"
        );
        ensure!(
            self.authentication_id != 0 && self.logon_time_100ns > 0,
            "invalid login lifetime"
        );
        ensure!(
            !self.user_sid.is_empty() && self.user_sid.len() <= 256,
            "invalid user SID length"
        );
        Ok(())
    }
}

impl BindRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.attempt.authority_generation != 0 && self.attempt.attempt_id != 0,
            "invalid bind attempt"
        );
        ensure!(
            self.parent_display.display_id != 0 && self.parent_display.topology_revision != 0,
            "invalid parent display stamp"
        );
        self.monitor.validate()
    }
}

impl MonitorFacts {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.device_name.is_empty()
                && self.device_name.len() <= 128
                && !self.device_name.contains('\0'),
            "invalid display device name"
        );
        for [left, top, right, bottom] in [self.bounds, self.virtual_bounds] {
            ensure!(
                left < right && top < bottom,
                "empty or inverted monitor bounds"
            );
            ensure!(
                i64::from(right) - i64::from(left) <= i64::from(i32::MAX)
                    && i64::from(bottom) - i64::from(top) <= i64::from(i32::MAX),
                "monitor extent exceeds coordinate arithmetic"
            );
        }
        ensure!(
            self.bounds[0] >= self.virtual_bounds[0]
                && self.bounds[1] >= self.virtual_bounds[1]
                && self.bounds[2] <= self.virtual_bounds[2]
                && self.bounds[3] <= self.virtual_bounds[3],
            "monitor outside virtual screen"
        );
        ensure!(self.dpi[0] != 0 && self.dpi[1] != 0, "zero monitor DPI");
        Ok(())
    }
}

impl InputOp {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Keyboard { sequence, events } => {
                ensure!(
                    *sequence != 0 && !events.is_empty() && events.len() <= MAX_KEYS,
                    "invalid keyboard batch bounds"
                );
                for event in events {
                    match event {
                        KeyboardEvent::Reset { epoch } => ensure!(
                            *epoch != 0 && events.len() == 1,
                            "reset must be a sole nonzero epoch"
                        ),
                        KeyboardEvent::Key {
                            epoch,
                            key,
                            down,
                            repeat,
                            repeat_count,
                            ..
                        } => {
                            ensure!(*epoch != 0, "zero input epoch");
                            anyremote_input::validate_key_identity((*key).into())?;
                            ensure!(
                                *repeat_count != 0 && (*down || (*repeat_count == 1 && !repeat)),
                                "invalid raw key transition"
                            );
                        }
                    }
                }
            }
            Self::BeginClick {
                sequence,
                epoch,
                point,
                ..
            } => {
                ensure!(
                    *sequence != 0 && *epoch != 0 && point.mapping_id != 0,
                    "invalid click identities"
                );
            }
            Self::Move { epoch, point }
            | Self::Button { epoch, point, .. }
            | Self::Wheel { epoch, point, .. } => {
                ensure!(
                    *epoch != 0 && point.mapping_id != 0,
                    "invalid pointer identities"
                );
            }
            Self::BeginPointer {
                sequence,
                epoch,
                mapping_id,
                device,
                contacts,
            } => {
                ensure!(
                    *sequence != 0 && *epoch != 0 && *mapping_id != 0,
                    "invalid begin-pointer identities"
                );
                validate_broker_pointer_contacts(*device, contacts)?;
            }
            Self::PointerFrame {
                epoch,
                mapping_id,
                device,
                contacts,
            } => {
                ensure!(
                    *epoch != 0 && *mapping_id != 0,
                    "invalid pointer frame identities"
                );
                validate_broker_pointer_contacts(*device, contacts)?;
            }
        }
        Ok(())
    }
}

fn validate_broker_pointer_contacts(
    device: PointerDevice,
    contacts: &[PointerContact],
) -> Result<()> {
    let max_contacts = match device {
        PointerDevice::Touch => 10,
        PointerDevice::Pen => 1,
    };
    ensure!(
        !contacts.is_empty() && contacts.len() <= max_contacts,
        "invalid broker pointer contact count"
    );
    for (idx, c) in contacts.iter().enumerate() {
        ensure!(
            contacts[..idx].iter().all(|other| other.id != c.id),
            "duplicate broker pointer contact ID"
        );
        if let Some([w, h]) = c.contact_size {
            ensure!(
                (1..=512).contains(&w) && (1..=512).contains(&h),
                "invalid contact size"
            );
        }
        if let Some(p) = c.pressure {
            ensure!(p <= 1024, "invalid pressure");
        }
        if let Some([tx, ty]) = c.tilt {
            ensure!(
                (-90..=90).contains(&tx) && (-90..=90).contains(&ty),
                "invalid tilt"
            );
        }
        if let Some(r) = c.rotation {
            ensure!(r < 360, "invalid rotation");
        }
        ensure!(c.pen_flags & !0x7 == 0, "invalid pen flags");
    }
    Ok(())
}

impl Failure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_DIAGNOSTIC_BYTES {
            let mut boundary = MAX_DIAGNOSTIC_BYTES;
            while !message.is_char_boundary(boundary) {
                boundary -= 1;
            }
            message.truncate(boundary);
        }
        Self {
            kind,
            message,
            hresult: None,
            partial_repeat: None,
        }
    }
}

impl From<Key> for anyremote_input::KeyIdentity {
    fn from(key: Key) -> Self {
        Self {
            virtual_key: key.virtual_key,
            scan_code: key.scan_code,
            extended: key.extended,
        }
    }
}
impl From<anyremote_input::KeyIdentity> for Key {
    fn from(key: anyremote_input::KeyIdentity) -> Self {
        Self {
            virtual_key: key.virtual_key,
            scan_code: key.scan_code,
            extended: key.extended,
        }
    }
}
impl From<&KeyboardEvent> for anyremote_input::KeyboardEvent {
    fn from(event: &KeyboardEvent) -> Self {
        match *event {
            KeyboardEvent::Reset { epoch } => Self::KeyboardReset { epoch },
            KeyboardEvent::Key {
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
impl From<&anyremote_input::KeyboardEvent> for KeyboardEvent {
    fn from(event: &anyremote_input::KeyboardEvent) -> Self {
        match *event {
            anyremote_input::KeyboardEvent::KeyboardReset { epoch } => Self::Reset { epoch },
            anyremote_input::KeyboardEvent::KeyEvent {
                epoch,
                key,
                down,
                repeat,
                repeat_count,
                system,
            } => Self::Key {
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
impl From<Button> for anyremote_input::Button {
    fn from(button: Button) -> Self {
        match button {
            Button::Left => Self::Left,
            Button::Right => Self::Right,
            Button::Middle => Self::Middle,
            Button::X1 => Self::X1,
            Button::X2 => Self::X2,
        }
    }
}
impl From<anyremote_input::Button> for Button {
    fn from(button: anyremote_input::Button) -> Self {
        match button {
            anyremote_input::Button::Left => Self::Left,
            anyremote_input::Button::Right => Self::Right,
            anyremote_input::Button::Middle => Self::Middle,
            anyremote_input::Button::X1 => Self::X1,
            anyremote_input::Button::X2 => Self::X2,
        }
    }
}
impl InputState {
    pub fn keyboard_state(&self) -> anyremote_input::KeyboardState {
        anyremote_input::KeyboardState {
            epoch: self.epoch,
            synchronized: self.synchronized,
            pressed: self.pressed.iter().copied().map(Into::into).collect(),
        }
    }
}

impl HelperFrame {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.notice_seq != 0, "zero notice sequence");
        match &self.notice {
            Notice::HelloAck(ack) => {
                ensure!(
                    ack.version == VERSION && ack.run_nonce != [0; 32],
                    "invalid helper handshake"
                );
                ack.host.validate()?;
                ack.helper.validate()?;
                for token in [&ack.host_token, &ack.helper_token] {
                    token.login.validate()?;
                    ensure!(
                        !token.logon_sid.is_empty() && token.logon_sid.len() <= 256,
                        "invalid logon SID length"
                    );
                }
                ensure!(
                    ack.linked_medium_authentication_id != 0,
                    "missing linked login"
                );
            }
            Notice::Completed {
                op_id,
                outcome,
                status,
            } => {
                ensure!(*op_id != 0, "zero completion identity");
                status.validate()?;
                match outcome {
                    Outcome::Rejected { error } => error.validate()?,
                    Outcome::Accepted {
                        value: Value::Bound { binding_id },
                    } => {
                        ensure!(
                            status
                                .binding
                                .as_ref()
                                .is_some_and(|binding| binding.binding_id == *binding_id
                                    && binding.phase == BindingPhase::Bound),
                            "bind result lacks matching actual binding"
                        );
                    }
                    Outcome::Accepted {
                        value: Value::Applied { keyboard_sequence },
                    } => {
                        ensure!(status.binding.is_some(), "input result lacks actual state");
                        ensure!(
                            *keyboard_sequence != Some(0),
                            "zero keyboard result sequence"
                        );
                    }
                    Outcome::Accepted {
                        value: Value::ReleaseStarted {},
                    } => ensure!(
                        status
                            .binding
                            .as_ref()
                            .is_some_and(|binding| binding.cleanup.is_some()),
                        "release result lacks cleanup state"
                    ),
                }
            }
            Notice::Changed { status, .. } => status.validate()?,
            Notice::Stopped { status } => {
                status.validate()?;
                ensure!(
                    status.run != RunPhase::Allowed
                        && status
                            .binding
                            .as_ref()
                            .is_none_or(|binding| binding.phase == BindingPhase::Retired
                                && binding.cleanup == Some(Cleanup::Complete {})),
                    "stopped helper still owns input"
                );
            }
        }
        Ok(())
    }
}

impl Status {
    fn validate(&self) -> Result<()> {
        let Some(binding) = &self.binding else {
            return Ok(());
        };
        ensure!(binding.binding_id != 0, "zero binding identity");
        BindRequest {
            attempt: binding.attempt.clone(),
            parent_display: binding.parent_display.clone(),
            monitor: binding.monitor.clone(),
        }
        .validate()?;
        let state = &binding.input;
        ensure!(
            state.pressed.len() <= MAX_KEYS && state.buttons.len() <= 5,
            "input snapshot exceeds capacity"
        );
        ensure!(
            !state.synchronized || state.epoch != 0,
            "synchronized zero epoch"
        );
        for (index, key) in state.pressed.iter().enumerate() {
            let native = anyremote_input::KeyIdentity::from(*key);
            anyremote_input::validate_key_identity(native)?;
            ensure!(
                !state.pressed[..index]
                    .iter()
                    .any(|other| native.same_physical_key((*other).into())),
                "duplicate pressed key"
            );
        }
        for (index, button) in state.buttons.iter().enumerate() {
            ensure!(
                !state.buttons[..index].contains(button),
                "duplicate pressed button"
            );
        }
        match &binding.cleanup {
            Some(Cleanup::Pending { error }) => {
                error.validate()?;
                ensure!(
                    matches!(
                        binding.phase,
                        BindingPhase::Releasing | BindingPhase::Retiring
                    ),
                    "pending cleanup has wrong binding phase"
                );
            }
            Some(Cleanup::Complete {}) => ensure!(
                !state.synchronized && state.pressed.is_empty() && state.buttons.is_empty(),
                "complete cleanup still owns or synchronizes input"
            ),
            None => {}
        }
        ensure!(
            binding.phase != BindingPhase::Retired || binding.cleanup == Some(Cleanup::Complete {}),
            "retired binding without cleanup proof"
        );
        Ok(())
    }
}

impl Failure {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.message.len() <= MAX_DIAGNOSTIC_BYTES,
            "diagnostic exceeds capacity"
        );
        if let Some(partial) = &self.partial_repeat {
            ensure!(
                partial.requested != 0 && partial.inserted < partial.requested,
                "invalid partial insertion"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "protocol/tests.rs"]
mod tests;
