//! Window identity and placement are independent of the image delivery order.
use serde::{Deserialize, Serialize};

pub const MAX_SURFACES: usize = 32;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceKey {
    pub id: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceInfo {
    pub key: SurfaceKey,
    pub pid: u32,
    pub hwnd: u64,
    pub owner: u64,
    /// Physical image rectangle relative to the main APP's client origin.
    /// Negative coordinates and content beyond the main APP remain visible.
    pub rect: [i32; 4],
    pub dpi: u32,
    pub title: String,
    pub enabled: bool,
    pub no_activate: bool,
    pub focused: bool,
    pub ready: bool,
}
