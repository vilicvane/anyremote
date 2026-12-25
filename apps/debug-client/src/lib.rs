//! Scriptable diagnostics and physical pixel mapping for the debug client.
pub mod commands;
pub mod mapping;

#[cfg(any(windows, test))]
mod attachment_switch;

#[cfg(windows)]
mod client;
#[cfg(windows)]
mod decode_worker;
#[cfg(any(windows, test))]
mod desktop_resume;
#[cfg(any(windows, test))]
mod drag;
#[cfg(any(windows, test))]
mod frame_queue;
#[cfg(any(windows, test))]
mod gesture;
#[cfg(any(windows, test))]
mod hit_test;
#[cfg(any(windows, test))]
mod ime;
#[cfg(any(windows, test))]
mod input_gate;
#[cfg(windows)]
mod microphone;
#[cfg(windows)]
mod native_ime;
#[cfg(windows)]
mod network;
#[cfg(windows)]
pub mod passkey;
#[cfg(windows)]
mod playback;
#[cfg(windows)]
mod presenter;
#[cfg(any(windows, test))]
mod related_windows;
#[cfg(windows)]
mod uac_view;
#[cfg(windows)]
mod viewer;
#[cfg(any(windows, test))]
mod viewport;
#[cfg(any(windows, test))]
mod viewport_state;

#[cfg(windows)]
pub use anyremote_windows_exchange::Action as EmbeddedExchange;
#[cfg(windows)]
pub use client::run;
#[cfg(windows)]
pub use core::DesktopAction;

#[cfg(windows)]
mod embedded;
#[cfg(windows)]
pub use embedded::{
    DisplayFocus, EmbeddedClient, EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent,
    WindowPresentation,
};
#[cfg(windows)]
pub use uac_view::{focus_live_uac_viewer_window, is_uac_viewer_window};
#[cfg(windows)]
pub use viewer::{mapped_window_client_point, record_tray_popup_anchor};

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

#[cfg(windows)]
type DiagnosticSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(windows)]
static DIAGNOSTIC_SINK: std::sync::OnceLock<DiagnosticSink> = std::sync::OnceLock::new();

/// Registers an optional sink receiving diagnostic lines (decoder fallbacks,
/// mapped viewer errors, video anomalies) when embedded in a GUI application
/// whose `stderr` is detached.
#[cfg(windows)]
pub fn set_diagnostic_sink(sink: DiagnosticSink) {
    let _ = DIAGNOSTIC_SINK.set(sink);
}

#[cfg(windows)]
pub(crate) fn log_diagnostic(message: &str) {
    if let Some(sink) = DIAGNOSTIC_SINK.get() {
        sink(message);
    } else {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), "{message}");
    }
}
