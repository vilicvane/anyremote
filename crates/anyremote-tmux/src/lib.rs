//! Direct Linux tmux pane access and frontend PTY attachments, independent of transport.
//!
//! An attachment owns one tmux **client**, not the tmux server or its shells.
//! Detaching closes that client and reaps it. Sessions survive attachments and
//! must be ended explicitly through tmux. The `linux` module is Linux-only.
#![doc = include_str!("../README.md")]

#[cfg(target_os = "linux")]
pub mod linux;
