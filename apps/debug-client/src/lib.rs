//! Scriptable diagnostics and physical pixel mapping for the debug client.
pub mod commands;
pub mod mapping;

#[cfg(any(windows, test))]
mod attachment_switch;

#[cfg(windows)]
mod client;
#[cfg(any(windows, test))]
mod frame_queue;
#[cfg(any(windows, test))]
mod input_gate;
#[cfg(windows)]
mod network;
#[cfg(windows)]
mod presenter;
#[cfg(windows)]
mod viewer;

#[cfg(windows)]
pub use client::run;

#[cfg(any(windows, test))]
mod core;
#[cfg(any(windows, test))]
mod input_state;
#[cfg(windows)]
mod video_view;
#[cfg(any(windows, test))]
mod window_catalog;

#[cfg(test)]
mod test_support;
