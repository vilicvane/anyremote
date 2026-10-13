//! Scriptable diagnostics and physical pixel mapping for the debug client.
pub mod commands;
pub mod mapping;

#[cfg(any(windows, test))]
mod attachment_switch;

#[cfg(windows)]
mod client;
#[cfg(windows)]
mod frame_queue;
#[cfg(windows)]
mod input_gate;
#[cfg(windows)]
mod network;
#[cfg(windows)]
mod presenter;
#[cfg(windows)]
mod viewer;

#[cfg(windows)]
pub use client::run;
