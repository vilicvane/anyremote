//! Independent macOS interaction/video experiment. No formal wire protocol dependency.
pub mod client;
pub mod framing;
#[cfg(windows)]
pub mod gui;
#[cfg(unix)]
pub mod host;
pub mod identity;
pub mod metrics;
pub mod ownership;
pub mod transport;
#[cfg(windows)]
pub mod video_viewer;
