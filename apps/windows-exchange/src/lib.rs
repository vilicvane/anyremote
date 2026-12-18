//! Explicit clipboard exchanges between the local Windows session and a
//! single authorized peer attachment. No clipboard listener or path-based RPC.
#![cfg(windows)]

mod clipboard;
mod files;
mod image_codec;
mod transfer;
mod worker;
pub use transfer::{Action, Exchange, Scope, client, server, server_with_drop};
pub use worker::run_clipboard_worker;

#[cfg(test)]
mod native_tests;
