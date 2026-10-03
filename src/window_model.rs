//! Window semantics are independent of client-side frame rendering.
use serde::{Deserialize, Serialize};
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    #[default]
    Normal,
    Maximized,
    Minimized,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WindowInfo {
    pub mode: WindowMode,
    pub enabled: bool,
    pub applied_layout_generation: u64,
    pub title: String,
    pub system_caption: bool,
    pub can_minimize: bool,
    pub can_maximize: bool,
    pub resizable: bool,
}
