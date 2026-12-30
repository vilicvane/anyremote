//! Private `AnyRemoteServer` / interactive-agent contract for Loopback RDP runs.
use anyremote_windows_session::SessionIdentity;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub run_id: String,
    pub generation: u64,
    pub session: SessionIdentity,
    pub controller_pid: u32,
    pub controller_created_100ns: u64,
    pub input_backend: InputBackend,
    /// An absent assignment preserves display configuration, including for a
    /// coordinated host. This is never inferred from desktop/input permission.
    pub remote_display: Option<RemoteDisplayAssignment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteDisplayAssignment {
    /// Native headless loopback RDP session controlled via `MS-RDPEDISP` over a
    /// run-scoped service named pipe.
    LoopbackRdp { display_pipe: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum InputBackend {
    MediumOnly,
    DesktopHigh { installed_broker: PathBuf },
}

pub const INPUT_PREPARATION_FILE: &str = "input-preparation.json";
pub const ACTIVATION_FILE: &str = "activation.json";

/// Host timing receipt is not authentication or input authority. Its deadline is
/// Windows GetTickCount64 milliseconds, shared monotonically across processes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPreparation {
    pub run_id: String,
    pub generation: u64,
    pub host: anyremote_windows_session::ProcessIdentity,
    pub activate_by_tick_ms: u64,
}

/// Service writes this protected, single-use admission before signaling Activate.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activation {
    pub run_id: String,
    pub generation: u64,
    pub host: anyremote_windows_session::ProcessIdentity,
    pub admitted_connect_time_100ns: i64,
    pub activate_by_tick_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSignal {
    StartupClaim,
    Revoke,
    ReturnRequested,
    Ready,
    Cleaned,
    Stop,
    InputPrepared,
    Activate,
}

impl AgentConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if let InputBackend::DesktopHigh { installed_broker } = &self.input_backend
            && !installed_broker.is_absolute()
        {
            return Err("High input requires an absolute installed broker path");
        }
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
            AgentSignal::InputPrepared => "InputPrepared",
            AgentSignal::Activate => "Activate",
        };
        format!("Global\\AnyRemote.Session.{}.Agent.{suffix}", self.run_id)
    }

    /// Separate from agent events: only SYSTEM/Administrators can signal Go.
    #[allow(dead_code)]
    pub fn installation_ready_event_name(&self) -> String {
        format!(
            "Global\\AnyRemote.Session.{}.InstallationReady",
            self.run_id
        )
    }

    /// The host may only signal this coordinator-created auto-reset event.
    /// Open with EVENT_MODIFY_STATE alone, without SYNCHRONIZE or creation rights.
    pub fn input_activity_event_name(&self) -> String {
        format!(
            "Global\\AnyRemote.Session.{}.{}.InputActivity",
            self.run_id, self.generation
        )
    }

    /// Run-scoped named pipe created by the authorized host for dynamic WebAuthn channels.
    #[allow(dead_code)]
    pub fn webauthn_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\AnyRemote.WebAuthn.{}.{}",
            self.session.session_id, self.run_id
        )
    }

    /// Run-scoped named pipe created by Session 0 for `[MS-RDPEAI]` `AUDIO_INPUT`
    /// demand notifications and decoded PCM injection from the user-session host.
    #[allow(dead_code)]
    pub fn audio_input_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\AnyRemote.AudioInput.{}.{}",
            self.session.session_id, self.run_id
        )
    }
}
