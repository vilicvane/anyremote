use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_ICON_WIDTH: u32 = 128;
pub const MAX_ICON_HEIGHT: u32 = 128;
pub const MAX_THUMBNAIL_WIDTH: u32 = 640;
pub const MAX_THUMBNAIL_HEIGHT: u32 = 480;
pub const MAX_THUMBNAIL_PNG_BYTES: usize = 360 * 1024;

const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
const PNG_IHDR_HEADER: [u8; 8] = *b"\x00\x00\x00\x0dIHDR";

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
        self.validate(MAX_ICON_WIDTH, MAX_ICON_HEIGHT)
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

/// Lossless PNG-encoded window preview.
/// JSON uses standard padded base64 to stay within the control message limit.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPng {
    pub width: u32,
    pub height: u32,
    #[serde(with = "png_bytes")]
    pub png: Vec<u8>,
}

impl fmt::Debug for WindowPng {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowPng")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.png.len())
            .finish_non_exhaustive()
    }
}

impl WindowPng {
    pub(super) fn validate(&self, max_width: u32, max_height: u32) -> Result<()> {
        ensure!(
            (1..=max_width).contains(&self.width) && (1..=max_height).contains(&self.height),
            "catalog PNG dimensions exceed bounds"
        );
        ensure!(
            self.png.len() >= 24 && self.png.len() <= MAX_THUMBNAIL_PNG_BYTES,
            "catalog PNG payload exceeds bounds"
        );
        ensure!(
            self.png[..8] == PNG_SIGNATURE && self.png[8..16] == PNG_IHDR_HEADER,
            "catalog PNG missing valid signature or IHDR header"
        );
        let ihdr_width = u32::from_be_bytes(self.png[16..20].try_into().unwrap());
        let ihdr_height = u32::from_be_bytes(self.png[20..24].try_into().unwrap());
        ensure!(
            ihdr_width == self.width && ihdr_height == self.height,
            "catalog PNG header dimensions do not match metadata"
        );
        Ok(())
    }
}

mod pixels {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    const MAX_ENCODED_LEN: usize =
        (super::MAX_ICON_WIDTH as usize * super::MAX_ICON_HEIGHT as usize * 4).div_ceil(3) * 4;

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        if encoded.len() > MAX_ENCODED_LEN {
            return Err(D::Error::custom("catalog bitmap exceeds byte limit"));
        }
        STANDARD.decode(encoded).map_err(D::Error::custom)
    }
}

mod png_bytes {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    const MAX_ENCODED_LEN: usize = super::MAX_THUMBNAIL_PNG_BYTES.div_ceil(3) * 4;

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        if encoded.len() > MAX_ENCODED_LEN {
            return Err(D::Error::custom("catalog PNG exceeds byte limit"));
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
    Thumbnail(WindowPng),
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
            Self::Thumbnail(image) => image.validate(MAX_THUMBNAIL_WIDTH, MAX_THUMBNAIL_HEIGHT)?,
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
