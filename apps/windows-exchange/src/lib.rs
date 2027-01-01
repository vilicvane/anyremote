//! Windows clipboard and file exchange between the local session and an
//! authorized peer:
//! - Automatic bidirectional lazy clipboard sync (`ClipboardSyncSession`):
//!   Win32 Delayed Rendering for text/images/HTML/RTF and OLE virtual file
//!   references (`CFSTR_FILEDESCRIPTORW` + on-demand `CFSTR_FILECONTENTS`
//!   `IStream`), with echo suppression, password-manager exclusion, and
//!   medium-integrity worker isolation for UIAccess hosts.
//! - Explicit attachment-scoped clipboard push/pull and drag-and-drop file
//!   delivery (`Exchange`, `client`, `server`, `server_with_drop`).
#![cfg(windows)]

mod clipboard;
mod files;
mod image_codec;
mod sync_native;
mod sync_session;
mod sync_worker;
mod transfer;
mod virtual_files;
mod worker;

pub use sync_session::ClipboardSyncSession;
pub use sync_worker::run_clipboard_sync_worker;
pub use transfer::{
    Action, Exchange, Scope, client, client_with_compression, server, server_with_drop,
};
pub use worker::run_clipboard_worker;

use std::sync::{Arc, OnceLock};

/// Sink receiving metadata-only clipboard-sync diagnostics (never clipboard
/// payload text/images or filesystem paths).
pub type DiagnosticSink = Arc<dyn Fn(&str) + Send + Sync>;

static DIAGNOSTIC_SINK: OnceLock<DiagnosticSink> = OnceLock::new();

/// Registers the process-wide diagnostic sink for clipboard synchronization
/// (e.g. `client.log` on GUI clients or `host.stderr.log` on host & worker).
pub fn set_diagnostic_sink(sink: DiagnosticSink) {
    let _ = DIAGNOSTIC_SINK.set(sink);
}

pub(crate) fn log_diagnostic(message: &str) {
    if let Some(sink) = DIAGNOSTIC_SINK.get() {
        sink(message);
    } else {
        eprintln!("{message}");
    }
}

macro_rules! diag {
    ($($arg:tt)*) => {{
        $crate::log_diagnostic(&format!($($arg)*));
    }};
}
pub(crate) use diag;

#[cfg(test)]
mod native_tests;
