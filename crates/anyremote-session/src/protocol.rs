use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

mod conversions;
mod validation;

/// Server-observed geometry. Rectangles and origin use physical screen pixels.
/// Wire data never reconstructs a native input target or window lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Geometry {
    pub position_revision: u64,
    pub layout_revision: u64,
    pub input_revision: u64,
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub capture_origin: [i32; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u64,
    pub title: String,
    pub process_id: u32,
    pub geometry: Geometry,
    pub visible: bool,
    pub enabled: bool,
    pub minimized: bool,
    pub foreground: bool,
}

/// One connection's view of a stable server-side window lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: u64,
    pub connection_id: u64,
    pub window_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: u64,
    pub command: Command,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    ListWindows,
    Attach {
        window_id: u64,
    },
    Detach {
        attachment: u64,
    },
    Activate {
        attachment: u64,
    },
    /// Requested physical client area, not an outer window rectangle.
    Resize {
        attachment: u64,
        size: [u32; 2],
    },
    RequestKeyframe {
        attachment: u64,
    },
    Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRequest {
    pub id: u64,
    pub attachment: u64,
    pub command: InputCommand,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputCommand {
    Keyboard {
        sequence: u64,
        events: Vec<KeyboardEvent>,
    },
    /// Begin a new input epoch with the user's actual button DOWN. The sequence
    /// and epoch replace one keyboard reset; do not send another reset afterward.
    /// The host validates the presented mapping and native hit target before
    /// injecting. Acknowledgement confirms ownership, not application activation.
    BeginClick {
        sequence: u64,
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        button: Button,
    },
    /// Point is relative to the image identified by the server's mapping ID.
    PointerMove {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
    },
    Button {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        button: Button,
        down: bool,
    },
    Wheel {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    },
    /// Release native input and invalidate its epoch, retaining the view.
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyIdentity {
    pub virtual_key: u16,
    pub scan_code: u16,
    pub extended: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardEvent {
    KeyboardReset {
        epoch: u64,
    },
    KeyEvent {
        epoch: u64,
        key: KeyIdentity,
        down: bool,
        repeat: bool,
        repeat_count: u16,
        system: bool,
    },
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardState {
    pub epoch: u64,
    pub synchronized: bool,
    pub pressed: Vec<KeyIdentity>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseState {
    Available,
    Held {
        attachment: u64,
    },
    /// Even after disconnect, native cleanup must explicitly confirm completion.
    Releasing {
        attachment: u64,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: u64,
    pub attachments: Vec<Attachment>,
    pub lease: LeaseState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    InvalidRequest,
    StaleAttachment,
    Busy,
    CleanupPending,
    NotForeground,
    StaleGeometry,
    InputRejected,
    SourceClosed,
    Codec,
    Platform,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerEvent {
    Welcome {
        version: u32,
        session_id: u64,
        connection_id: u64,
    },
    Windows {
        request_id: u64,
        windows: Vec<WindowInfo>,
    },
    Attached {
        request_id: u64,
        attachment: Attachment,
        window: WindowInfo,
    },
    Detached {
        request_id: u64,
        attachment: u64,
    },
    Active {
        request_id: u64,
        attachment: u64,
    },
    Resized {
        request_id: u64,
        attachment: u64,
        size: [u32; 2],
    },
    KeyframeRequested {
        request_id: u64,
        attachment: u64,
    },
    Status {
        request_id: u64,
        status: SessionSnapshot,
    },
    InputAck {
        request_id: u64,
        attachment: u64,
        sequence: Option<u64>,
        state: KeyboardState,
        buttons: Vec<Button>,
    },
    WindowChanged {
        window: WindowInfo,
    },
    WindowClosed {
        window_id: u64,
    },
    Mapping {
        attachment: u64,
        mapping_id: u64,
        geometry: Geometry,
        size: [u32; 2],
    },
    Lease {
        lease: LeaseState,
    },
    Error {
        request_id: Option<u64>,
        attachment: Option<u64>,
        code: ErrorCode,
        message: String,
    },
}
