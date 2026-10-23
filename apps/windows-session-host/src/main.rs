//! Privileged Windows session coordinator. No network command can create a grant.
#[cfg_attr(not(windows), allow(dead_code))]
mod control_model;
#[cfg(windows)]
mod coordinator;
mod journal;
// Shared source: provider consumes the writer, coordinator consumes the reader.
#[cfg(windows)]
mod native;
#[allow(dead_code)]
#[path = "../../windows-session-provider/src/model.rs"]
mod provider_model;
#[allow(dead_code)]
mod provider_receipt;
mod startup_policy;

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        coordinator::run()
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("the session coordinator requires Windows")
    }
}
