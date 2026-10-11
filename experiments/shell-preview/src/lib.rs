pub mod client;
mod preview_popup;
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
}

/// One self-contained latest snapshot. `bgra` is tightly packed, top-down BGRA8.
#[derive(Clone, Debug, Default)]
pub struct Update {
    pub sequence: u64,
    pub surface: Option<Surface>,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub capture_timestamp_100ns: i64,
    pub foreground: u64,
    pub pointer_pressed: bool,
    pub message: String,
}

impl Update {
    pub fn status(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}
