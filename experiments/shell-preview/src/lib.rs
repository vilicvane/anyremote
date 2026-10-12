#[cfg(feature = "source")]
mod activation_guard;
#[cfg(feature = "source")]
mod app_window;
pub mod client;
mod hover_region;
mod preview_popup;
#[cfg(feature = "source")]
mod remote_display;
#[cfg(feature = "source")]
pub mod source;
mod taskbar_hover;
pub mod transport;

use serde::{Deserialize, Serialize};

/// Coordinates are physical source pixels; each visible lifetime has a new generation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Surface {
    pub generation: u64,
    pub hwnd: u64,
    pub rect: [i32; 4],
    pub class_name: String,
    pub capture_mode: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    Configure {
        dpi: u32,
    },
    WindowFocus {
        active: bool,
        request: u64,
    },
    WindowPointer {
        generation: u64,
        x: i32,
        y: i32,
        down: Option<bool>,
    },
    Open,
    Move {
        generation: u64,
        x: i32,
        y: i32,
    },
    Button {
        generation: u64,
        x: i32,
        y: i32,
        down: bool,
    },
    /// Actual local deactivation, explicit cancellation, or connection loss.
    Blur,
    /// FIFO fence after all preceding commands have been processed. Nonzero,
    /// strictly increasing from the snapshot's input_ack, including reconnects.
    Barrier {
        request: u64,
    },
}

/// One self-contained latest snapshot. `bgra` is tightly packed, top-down BGRA8.
#[derive(Clone, Debug, Default)]
pub struct Update {
    /// Terminal loss of the source session. Both images are cleared and input
    /// remains disabled until the source is restarted in a new remote session.
    pub unavailable: Option<String>,
    pub app: Option<AppView>,
    pub source_dpi: u32,
    pub sequence: u64,
    pub surface: Option<Surface>,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub capture_timestamp_100ns: i64,
    pub foreground: u64,
    pub pointer_pressed: bool,
    /// Last processed command fence. Pair with pointer_pressed=false before
    /// transferring pointer ownership; an older released snapshot is not a fence.
    pub input_ack: u64,
    pub message: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub rect: [i32; 4],
    pub dpi: u32,
    pub requested_dpi: u32,
    pub dpi_error: Option<String>,
    pub active: bool,
    /// Foreground is temporarily absent or held by an invisible internal proxy.
    /// `active` remains the actual window-family membership; clients defer focus
    /// mirroring until a native event confirms a visible foreground destination.
    pub focus_transition: bool,
    pub minimized: bool,
    pub closed: bool,
    /// Increases when the observed native foreground membership changes.
    pub focus_revision: u64,
    /// Highest settled focus request, including rejected or cancelled requests.
    pub focus_ack: u64,
    /// Focus revision at settlement, before any later native focus change.
    pub focus_ack_revision: u64,
    pub generation: u64,
}

#[derive(Clone, Debug, Default)]
pub struct AppView {
    pub info: WindowInfo,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub capture_timestamp_100ns: i64,
}

impl Update {
    pub fn status(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}
