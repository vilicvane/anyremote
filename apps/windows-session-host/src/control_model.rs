//! Private coordinator/interactive-agent contract, shared as source.
use anyremote_windows_session::SessionIdentity;
use serde::{Deserialize, Serialize};
mod activity_event {
    // The coordinator also includes the provider contract, whose isolated module
    // uses this same source. Include the helper within each private contract.
    include!("activity_event.rs");
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub run_id: String,
    pub generation: u64,
    pub session: SessionIdentity,
    pub controller_pid: u32,
    pub controller_created_100ns: u64,
}
#[derive(Clone, Copy)]
pub enum AgentSignal {
    StartupClaim,
    Revoke,
    ReturnRequested,
    Ready,
    Cleaned,
    Stop,
}
impl AgentConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.generation == 0
            || self.session.session_id == 0
            || self.controller_pid == 0
            || self.controller_created_100ns == 0
        {
            return Err("incomplete agent authority");
        }
        if self.run_id.len() != 36
            || !self.run_id.bytes().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
        {
            return Err("invalid run identity");
        }
        Ok(())
    }
    pub fn event_name(&self, signal: AgentSignal) -> String {
        let suffix = match signal {
            AgentSignal::StartupClaim => "StartupClaim",
            AgentSignal::Revoke => "Revoke",
            AgentSignal::ReturnRequested => "ReturnRequested",
            AgentSignal::Ready => "Ready",
            AgentSignal::Cleaned => "Cleaned",
            AgentSignal::Stop => "Stop",
        };
        format!("Global\\AnyRemote.Session.{}.Agent.{suffix}", self.run_id)
    }

    /// The host may only signal this coordinator-created auto-reset event.
    /// Open with EVENT_MODIFY_STATE alone, without SYNCHRONIZE or creation rights.
    pub fn input_activity_event_name(&self) -> String {
        activity_event::name(&self.run_id, self.generation)
    }
}

#[cfg(test)]
#[path = "control_model_tests.rs"]
mod tests;
