//! Internal Windows RDS provider deployable component.
pub mod model;
#[cfg(windows)]
mod native;
// The coordinator reads the same private record that this provider writes.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../windows-session-host/src/provider_receipt.rs"]
mod provider_receipt;
