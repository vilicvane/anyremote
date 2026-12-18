//! Private controller/provider contract, shared as source with the coordinator.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[path = "../../windows-session-host/src/activity_event.rs"]
mod activity_event;

/// Provider COM class, also the persistent Windows protocol identity.
pub const PROVIDER_CLSID: &str = "{0A735592-0A79-45E3-A0B0-F8CCED661197}";
/// Dedicated registry listener name.
pub const LISTENER_NAME: &str = "AnyRemoteSession";
/// Driver hardware ID returned to Windows.
pub const DISPLAY_HARDWARE_ID: &str = "AnyRemote_RemoteDisplay";
/// Module-relative immutable input file.
pub const CONFIG_FILE: &str = "connection.json";

/// One explicitly authorized connection attempt. No credential plaintext is serialized.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Random UUID identifying the protected controller objects.
    pub run_id: String,
    /// Nonzero authorization generation owned by the coordinator.
    pub generation: u64,
    /// Exact existing interactive session. Never chooses another candidate.
    pub target_session_id: u32,
    /// WTSINFO.LogonTime, preserving the identity of this session incarnation.
    pub target_logon_time_100ns: i64,
    /// AuthenticationId of the original interactive token, never a fresh credential token.
    pub target_authentication_id: u64,
    /// Windows-authenticated user SID.
    pub user_sid: String,
    /// Explicit account name supplied to Windows authentication.
    pub user_name: String,
    /// Explicit account domain supplied to Windows authentication.
    pub domain: String,
    /// Administrator-owned machine-DPAPI encrypted UTF-16LE password file.
    pub credential_file: PathBuf,
    /// Controller process, waited without a heartbeat.
    pub controller_pid: u32,
    /// Controller GetProcessTimes creation FILETIME.
    pub controller_created_100ns: u64,
}

impl Config {
    /// Reject malformed or ambiguous identity before opening any native object.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.run_id.len() != 36
            || !self.run_id.bytes().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
        {
            return Err("run_id must be a UUID");
        }
        if self.generation == 0
            || self.target_session_id == 0
            || self.target_session_id > i32::MAX as u32
            || self.target_logon_time_100ns <= 0
            || self.target_authentication_id == 0
            || self.controller_pid == 0
            || self.controller_created_100ns == 0
        {
            return Err("incomplete session or controller identity");
        }
        if !self.user_sid.starts_with("S-1-")
            || self.user_sid.len() > 184
            || !self.user_sid[4..]
                .bytes()
                .all(|c| c.is_ascii_digit() || c == b'-')
        {
            return Err("invalid user SID");
        }
        if [&self.user_name, &self.domain]
            .iter()
            .any(|s| s.is_empty() || s.encode_utf16().count() >= 256 || s.contains('\0'))
        {
            return Err("invalid account identity");
        }
        if !self.credential_file.is_absolute() {
            return Err("credential_file must be absolute");
        }
        Ok(())
    }

    /// Name shared by the two privileged processes; names convey no authority.
    pub fn event_name(&self, signal: Signal) -> String {
        if signal == Signal::InputActivity {
            return activity_event::name(&self.run_id, self.generation);
        }
        format!(
            "Global\\AnyRemote.Session.{}.{}",
            self.run_id,
            signal.suffix()
        )
    }

    /// Bind the actual logged-on token to the authorized interactive incarnation.
    pub fn matches_logon_token(&self, session: u32, sid: &str, authentication_id: u64) -> bool {
        session == self.target_session_id
            && sid == self.user_sid
            && authentication_id == self.target_authentication_id
    }

    /// Run-scoped named pipe created by the authorized host for dynamic WebAuthn channels.
    pub fn webauthn_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\AnyRemote.WebAuthn.{}.{}",
            self.target_session_id, self.run_id
        )
    }
}

/// Kernel events created with protected ACLs by the coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Begin the one permitted connection attempt.
    Connect,
    /// End the active connection.
    Revoke,
    /// LogonNotify token checks and the worker's subsequent original-logon query completed.
    Ready,
    /// Windows reports the exact session's remote display driver loaded.
    DisplayReady,
    /// Close callback observed; Windows connection is retired.
    Done,
    /// Attempt failed or connection close could not be confirmed; inspect provider log.
    Failed,
    /// Auto-reset notification that the authorized host accepted real user input.
    InputActivity,
}

impl Signal {
    /// Stable suffix used in the private event namespace.
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Connect => "Connect",
            Self::Revoke => "Revoke",
            Self::Ready => "Ready",
            Self::DisplayReady => "DisplayReady",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::InputActivity => "InputActivity",
        }
    }
}

/// Select only the authorized session even when Windows offers several candidates.
pub fn select_session(target: u32, candidates: &[i32]) -> Option<i32> {
    i32::try_from(target)
        .ok()
        .filter(|id| *id > 0 && candidates.contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
            generation: 1,
            target_session_id: 8,
            target_logon_time_100ns: 500,
            target_authentication_id: 600,
            user_sid: "S-1-5-21-1-2-3-1001".into(),
            user_name: "User".into(),
            domain: "MACHINE".into(),
            credential_file: std::env::current_dir().unwrap().join("credential.bin"),
            controller_pid: 42,
            controller_created_100ns: 700,
        }
    }

    #[test]
    fn incomplete_or_ambiguous_authorizations_are_rejected() {
        let original = config();
        assert!(original.validate().is_ok());
        for mutate in [
            (|c: &mut Config| c.run_id = "..\\another-run".into()) as fn(&mut Config),
            |c| c.generation = 0,
            |c| c.target_session_id = 0,
            |c| c.target_logon_time_100ns = 0,
            |c| c.target_authentication_id = 0,
            |c| c.controller_created_100ns = 0,
            |c| c.user_name = "User\0Other".into(),
            |c| c.credential_file = "relative.bin".into(),
        ] {
            let mut changed = original.clone();
            mutate(&mut changed);
            assert!(changed.validate().is_err());
        }
        let mut json = serde_json::to_value(&original).unwrap();
        json["choose_any_session"] = true.into();
        assert!(serde_json::from_value::<Config>(json).is_err());
    }

    #[test]
    fn control_signals_are_separated_by_run_and_purpose() {
        let original = config();
        let names: std::collections::BTreeSet<_> = [
            Signal::Connect,
            Signal::Revoke,
            Signal::Ready,
            Signal::DisplayReady,
            Signal::Done,
            Signal::Failed,
            Signal::InputActivity,
        ]
        .map(|s| original.event_name(s))
        .into_iter()
        .collect();
        assert_eq!(names.len(), 7);
        let mut next = original.clone();
        next.run_id = "242e5db4-e2bf-4ef4-91a8-7ff1e6335603".into();
        assert!(!names.contains(&next.event_name(Signal::Connect)));
    }

    #[test]
    fn reconnect_never_substitutes_another_session() {
        assert_eq!(select_session(8, &[2]), None);
        assert_eq!(select_session(8, &[2, 8, 9]), Some(8));
        assert_eq!(select_session(8, &[]), None);
        assert_eq!(select_session(u32::MAX, &[-1]), None);
    }

    #[test]
    fn logon_token_cannot_substitute_a_same_user_new_login() {
        let expected = config();
        assert!(expected.matches_logon_token(8, &expected.user_sid, 600));
        assert!(!expected.matches_logon_token(8, &expected.user_sid, 601));
        assert!(!expected.matches_logon_token(9, &expected.user_sid, 600));
        assert!(!expected.matches_logon_token(8, "S-1-5-21-1-2-3-1002", 600));
        let mut serialized = serde_json::to_value(expected).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("target_authentication_id");
        assert!(serde_json::from_value::<Config>(serialized).is_err());
    }
}
