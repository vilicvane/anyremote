use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowAssetKind {
    Icon,
    Thumbnail,
    TaskbarProgress,
}

/// Physical RGBA8 pixels, row-major, without padding, with straight alpha.
/// JSON uses standard padded base64 to stay within the control message limit.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBitmap {
    pub width: u32,
    pub height: u32,
    #[serde(with = "pixels")]
    pub rgba: Vec<u8>,
}

impl fmt::Debug for WindowBitmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowBitmap")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl WindowBitmap {
    pub(super) fn validate_icon(&self) -> Result<()> {
        self.validate(48, 48)
    }

    fn validate(&self, max_width: u32, max_height: u32) -> Result<()> {
        ensure!(
            (1..=max_width).contains(&self.width) && (1..=max_height).contains(&self.height),
            "catalog bitmap dimensions exceed bounds"
        );
        ensure!(
            self.rgba.len() == (self.width * self.height * 4) as usize,
            "catalog bitmap extent does not match its byte count"
        );
        Ok(())
    }
}

mod pixels {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        if encoded.len() > (192 * 108 * 4 / 3 * 4) {
            return Err(D::Error::custom("catalog bitmap exceeds byte limit"));
        }
        STANDARD.decode(encoded).map_err(D::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskbarState {
    None,
    Indeterminate,
    Normal,
    Paused,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskbarValue {
    pub completed: u64,
    pub total: u64,
}

/// Confirmed state published for this exact native window. An unknown
/// fraction stays absent even when the application has set a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskbarProgress {
    pub state: TaskbarState,
    pub value: Option<TaskbarValue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowAsset {
    Icon(WindowBitmap),
    Thumbnail(WindowBitmap),
    TaskbarProgress(TaskbarProgress),
    Unavailable(WindowAssetKind),
}

impl WindowAsset {
    pub fn kind(&self) -> WindowAssetKind {
        match self {
            Self::Icon(_) => WindowAssetKind::Icon,
            Self::Thumbnail(_) => WindowAssetKind::Thumbnail,
            Self::TaskbarProgress(_) => WindowAssetKind::TaskbarProgress,
            Self::Unavailable(kind) => *kind,
        }
    }
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::Icon(bitmap) => bitmap.validate_icon()?,
            Self::Thumbnail(bitmap) => bitmap.validate(192, 108)?,
            Self::TaskbarProgress(progress) => {
                if let Some(value) = progress.value {
                    ensure!(
                        matches!(
                            progress.state,
                            TaskbarState::Normal | TaskbarState::Paused | TaskbarState::Error
                        ) && value.total != 0
                            && value.completed <= value.total,
                        "invalid taskbar progress fraction"
                    );
                }
            }
            Self::Unavailable(_) => {}
        }
        Ok(())
    }
}
