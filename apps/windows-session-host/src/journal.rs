//! Durable facts and explicit proof requirements for one locally authorized run.
#![cfg_attr(not(windows), allow(dead_code))]
use anyremote_windows_session::{
    ConnectionState, LockState, ProcessIdentity, ProcessLifetimeIdentity, SessionIdentity,
    SessionSnapshot,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Prepared,
    PreparingInput,
    Connecting,
    ProviderReady,
    LaunchingAgent,
    ActivatingAgent,
    Active,
    CleaningAgent,
    ClosingProvider,
    RestoringConsole,
    Complete,
    Pending,
}

/// Only `Suspended` proves that validation failed before the primary thread was
/// resumed. `Unknown` also covers a crash between launch and the durable result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchRecovery {
    Clear,
    Unknown,
    Suspended(ProcessLifetimeIdentity),
}

pub fn require_startable(snapshot: &SessionSnapshot) -> anyhow::Result<()> {
    anyhow::ensure!(
        snapshot.state == ConnectionState::Active && snapshot.lock == LockState::Unlocked,
        "start requires an active, explicitly unlocked logon; unlock locally before retrying"
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub run_id: String,
    pub generation: u64,
    pub session: SessionIdentity,
    pub original: SessionSnapshot,
    pub controller_pid: u32,
    pub controller_created_100ns: u64,
    pub input_backend: crate::control_model::InputBackend,
    /// Written before the only Activate signal. Recover never reissues it.
    pub activation_may_have_been_sent: bool,
    /// Shared GetTickCount64 cutoff and WTS connection epoch; zero before activation.
    pub activation_deadline_tick_ms: u64,
    pub admitted_connect_time_100ns: i64,
    pub directory: PathBuf,
    pub host: Option<ProcessIdentity>,
    pub phase: Phase,
    pub provider_requested: bool,
    pub agent_launch_requested: bool,
    /// Required, with no default for old journals. An unresolved launch must not
    /// be mistaken for either an absent host or a normally running host.
    pub launch_recovery: LaunchRecovery,
    pub agent_cleaned: bool,
    pub provider_done: bool,
    pub local_takeover: bool,
    /// Coalesced setup facts could not establish the ordering of remote/local
    /// ownership. Missing fields in older journals must not imply a clear result.
    pub handoff_ambiguous: bool,
    pub console_restored: bool,
    pub failure: Option<String>,
}

impl Journal {
    pub fn validate(&self) -> anyhow::Result<()> {
        crate::control_model::AgentConfig {
            run_id: self.run_id.clone(),
            generation: self.generation,
            session: self.session.clone(),
            controller_pid: self.controller_pid,
            controller_created_100ns: self.controller_created_100ns,
            input_backend: self.input_backend.clone(),
            remote_display: None,
        }
        .validate()
        .map_err(anyhow::Error::msg)?;
        if self.activation_may_have_been_sent {
            anyhow::ensure!(
                matches!(
                    self.input_backend,
                    crate::control_model::InputBackend::DesktopHigh { .. }
                ) && self.activation_deadline_tick_ms > 0
                    && self.admitted_connect_time_100ns > 0
                    && self.provider_requested
                    && self.agent_launch_requested
                    && self.host.is_some()
                    && self.launch_recovery == LaunchRecovery::Clear,
                "activation intent lacks its admitted High owner/connection/cutoff"
            );
        } else {
            anyhow::ensure!(
                self.activation_deadline_tick_ms == 0 && self.admitted_connect_time_100ns == 0,
                "activation facts exist without durable activation intent"
            );
        }
        anyhow::ensure!(
            self.original.session_id == self.session.session_id
                && self.original.logon_time_100ns == self.session.logon_time_100ns
                && self.original.lock != LockState::Unknown
                && self.directory.is_absolute(),
            "invalid original session journal"
        );
        if let Some(host) = &self.host {
            anyhow::ensure!(
                host.session == self.session && host.pid != 0 && host.creation_time_100ns != 0,
                "host identity does not belong to this logon"
            );
        }
        if self.launch_recovery != LaunchRecovery::Clear {
            anyhow::ensure!(
                self.agent_launch_requested && self.host.is_none() && !self.agent_cleaned,
                "unresolved launch cannot also be a running or cleaned host"
            );
        }
        if let LaunchRecovery::Suspended(process) = &self.launch_recovery {
            anyhow::ensure!(
                process.pid != 0 && process.creation_time_100ns != 0,
                "invalid suspended launch identity"
            );
        }
        anyhow::ensure!(
            self.failure.as_ref().is_none_or(|s| s.len() <= 4096),
            "journal diagnostic too long"
        );
        if self.phase == Phase::Complete {
            self.require_complete()?;
        }
        Ok(())
    }
    /// Only an outstanding cleanup needs the old host's waitable lifetime.
    /// A persisted Cleaned proof survives both controller and host process exits.
    pub fn recovery_host(&self) -> Option<&ProcessIdentity> {
        if self.agent_launch_requested && !self.agent_cleaned {
            self.host.as_ref()
        } else {
            None
        }
    }
    pub fn require_complete(&self) -> anyhow::Result<()> {
        self.require_launch_settled()?;
        anyhow::ensure!(
            !self.handoff_ambiguous,
            "ambiguous startup handoff has no confirmed local ownership outcome"
        );
        anyhow::ensure!(
            !self.agent_launch_requested || self.agent_cleaned,
            "agent cleanup has not been proven"
        );
        anyhow::ensure!(
            !self.provider_requested || self.provider_done,
            "provider Close has not been proven"
        );
        anyhow::ensure!(
            self.console_restored,
            "console restoration has not been observed"
        );
        anyhow::ensure!(
            self.original.lock == LockState::Unlocked || self.local_takeover,
            "originally locked session has no confirmed local takeover"
        );
        Ok(())
    }
    pub fn require_launch_settled(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.launch_recovery == LaunchRecovery::Clear,
            "new process exit is unconfirmed; refusing provider/console restoration"
        );
        Ok(())
    }
    pub fn require_automatic_return(&self) -> anyhow::Result<()> {
        self.require_launch_settled()?;
        anyhow::ensure!(
            self.original.lock == LockState::Unlocked,
            "originally locked/unknown session requires local takeover; automatic connection cannot preserve its lock"
        );
        Ok(())
    }
    pub fn fail(&mut self, message: String) {
        self.phase = Phase::Pending;
        let mut end = message.len().min(4096);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        self.failure = Some(message[..end].to_owned());
    }
}

#[cfg(test)]
mod tests;
