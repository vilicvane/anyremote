use serde::{Deserialize, Serialize};

/// A local logon lifetime. Persisted data must be verified by `Session::open_checked`.
/// This is an identity, not an authorization token or a credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdentity {
    /// Windows session ID; user sessions must be nonzero.
    pub session_id: u32,
    /// Canonical string SID from the user's token.
    pub user_sid: String,
    /// Token authentication LUID, represented as its unsigned 64-bit bit pattern.
    pub authentication_id: u64,
    /// WTS logon time, in 100 ns intervals since 1601-01-01 UTC.
    pub logon_time_100ns: i64,
}

/// The WTS connection state. It does not express application authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    /// User is active.
    Active,
    /// Client is connected.
    Connected,
    /// Connection is being negotiated.
    ConnectQuery,
    /// Session is shadowing another session.
    Shadow,
    /// Session is disconnected without logging off its applications.
    Disconnected,
    /// Session is idle.
    Idle,
    /// Session is listening for a connection.
    Listen,
    /// Session is resetting.
    Reset,
    /// Session is down.
    Down,
    /// Session is initializing.
    Init,
    /// An unrecognized native state, retained without guessing.
    Unknown(i32),
}

/// The documented `WTSSessionInfoEx.SessionFlags` on current Windows.
/// Input-desktop access denial is never used as a lock-state substitute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockState {
    /// WTS did not provide a recognized lock state.
    Unknown,
    /// WTS reports the session locked.
    Locked,
    /// WTS reports the session unlocked.
    Unlocked,
}

/// A point-in-time set of WTS facts, not an atomic snapshot across all APIs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Windows session ID.
    pub session_id: u32,
    /// WTS connection state.
    pub state: ConnectionState,
    /// Session lock state; unrelated to whether the UAC desktop can be opened.
    pub lock: LockState,
    /// Active physical console session, or `None` during console transitions.
    pub console_session_id: Option<u32>,
    /// Logon time, in 100 ns intervals since 1601-01-01 UTC.
    pub logon_time_100ns: i64,
    /// Last connection time in the same timebase; zero means unavailable.
    pub connect_time_100ns: i64,
    /// Last disconnection time in the same timebase; zero means unavailable.
    pub disconnect_time_100ns: i64,
    /// Native client protocol number. Zero alone does not prove console ownership.
    pub protocol: u16,
}

impl SessionSnapshot {
    /// Whether WTS currently identifies this session as the physical console.
    pub fn is_console(&self) -> bool {
        self.console_session_id == Some(self.session_id)
    }
}

/// Coalesced notification hints since the last consumed observation.
/// Hints preserve transient transitions even if the newest snapshot has changed
/// again. Messages are not authentication; only the queried snapshot supplies facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCauses {
    /// The observer's initial snapshot.
    pub initial: bool,
    /// Target console-connect notification.
    pub console_connect: bool,
    /// Target console-disconnect notification.
    pub console_disconnect: bool,
    /// Target remote-connect notification.
    pub remote_connect: bool,
    /// Target remote-disconnect notification.
    pub remote_disconnect: bool,
    /// Target logon notification.
    pub logon: bool,
    /// Target logoff notification.
    pub logoff: bool,
    /// Target lock notification.
    pub lock: bool,
    /// Target unlock notification.
    pub unlock: bool,
    /// Target session desktop-ready or remote-control notification.
    pub other: bool,
    /// The observed active console session changed.
    pub console_changed: bool,
    /// Target became the active physical console, or a target console-connect
    /// hint was followed by a query confirming it is the physical console.
    /// This cannot distinguish human takeover from an application's own request.
    pub local_takeover: bool,
}

#[cfg(windows)]
impl SessionCauses {
    pub(crate) fn merge(&mut self, other: Self) {
        self.initial |= other.initial;
        self.console_connect |= other.console_connect;
        self.console_disconnect |= other.console_disconnect;
        self.remote_connect |= other.remote_connect;
        self.remote_disconnect |= other.remote_disconnect;
        self.logon |= other.logon;
        self.logoff |= other.logoff;
        self.lock |= other.lock;
        self.unlock |= other.unlock;
        self.other |= other.other;
        self.console_changed |= other.console_changed;
        self.local_takeover |= other.local_takeover;
    }
}

/// Latest observation plus all unconsumed transition hints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChange {
    /// Monotonic local observer revision, beginning at one.
    pub revision: u64,
    /// Newest verified snapshot of the original logon lifetime.
    pub snapshot: SessionSnapshot,
    /// Coalesced causes; never used to synthesize a snapshot lock state.
    pub causes: SessionCauses,
}

/// A retained process lifetime. PID reuse is rejected by creation-time comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    /// Process ID.
    pub pid: u32,
    /// Process creation time in 100 ns intervals since 1601-01-01 UTC.
    pub creation_time_100ns: u64,
    /// Strong session identity under which the process was created.
    pub session: SessionIdentity,
}

/// A process object's native lifetime, without any claim about its user token,
/// session, executable or whether its primary thread was ever resumed.
/// Persist this only in an application-owned, protected recovery record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessLifetimeIdentity {
    /// Process ID, which is not sufficient by itself to identify the lifetime.
    pub pid: u32,
    /// Creation time in 100 ns intervals since 1601-01-01 UTC.
    pub creation_time_100ns: u64,
}
