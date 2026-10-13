//! Independent JPEG interaction experiment. No formal AnyRemote protocol dependency.
pub mod client;
pub mod framing;
#[cfg(windows)]
pub mod gui;
#[cfg(unix)]
pub mod host;
pub mod identity;
pub mod ownership;
pub mod transport;
