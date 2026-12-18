//! Explicit clipboard exchanges between the local Windows session and a
//! single authorized peer attachment. No clipboard listener or path-based RPC.
#![cfg(windows)]

mod clipboard;
mod files;
mod image_codec;
mod transfer;
pub use transfer::{Action, Exchange, Scope, client, server, server_with_drop};

#[cfg(test)]
mod native_tests;
