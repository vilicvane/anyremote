use crate::{
    ConnectionState, Error, LockState, SessionIdentity, SessionObserver, SessionSnapshot, native,
};
use std::{os::windows::io::OwnedHandle, sync::Arc};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::{
            RemoteDesktop::*,
            Shutdown::LockWorkStation,
            StationsAndDesktops::*,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
    },
    core::{PWSTR, w},
};

/// Return the calling process's Windows session ID, including zero for services.
pub fn current_session_id() -> Result<u32, Error> {
    let mut id = 0;
    // SAFETY: The current process ID is valid; id is writable.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) }
        .map_err(|e| Error::native("query process session", e))?;
    Ok(id)
}

struct WtsBuffer(PWSTR);
impl Drop for WtsBuffer {
    fn drop(&mut self) {
        // SAFETY: WTS query allocations are freed exactly once with WTSFreeMemory.
        unsafe {
            WTSFreeMemory(self.0.0.cast());
        }
    }
}

fn info(id: u32, class: WTS_INFO_CLASS) -> Result<(WtsBuffer, u32), Error> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: Local server is selected and both output locations are writable.
    unsafe { WTSQuerySessionInformationW(None, id, class, &mut buffer, &mut bytes) }
        .map_err(|e| Error::native("query WTS session information", e))?;
    if buffer.is_null() {
        return Err(Error::InvalidData("null WTS information"));
    }
    Ok((WtsBuffer(buffer), bytes))
}

fn text(id: u32, class: WTS_INFO_CLASS) -> Result<String, Error> {
    let (buffer, bytes) = info(id, class)?;
    if bytes < 2 || bytes % 2 != 0 {
        return Err(Error::InvalidData("invalid WTS text size"));
    }
    // SAFETY: The WTS allocation covers bytes, which was checked to contain UTF-16 units.
    let units = unsafe { std::slice::from_raw_parts(buffer.0.0, bytes as usize / 2) };
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .ok_or(Error::InvalidData("unterminated WTS text"))?;
    String::from_utf16(&units[..end]).map_err(|_| Error::InvalidData("invalid WTS text"))
}

/// Query local WTS facts without acquiring a user token. This synchronous RPC may
/// block. Other-user sessions require WTS Query Information permission.
/// A result is not a strong lifetime handle; use [`Session::open`] for mutations.
pub fn query(id: u32) -> Result<SessionSnapshot, Error> {
    if id == u32::MAX {
        return Err(Error::InvalidArgument("an explicit session ID is required"));
    }
    let (buffer, bytes) = info(id, WTSSessionInfoEx)?;
    if (bytes as usize) < size_of::<WTSINFOEXW>() {
        return Err(Error::InvalidData("undersized WTS extended information"));
    }
    // SAFETY: Buffer size was checked and WTS returns this documented structure.
    let extended = unsafe { buffer.0.0.cast::<WTSINFOEXW>().read_unaligned() };
    if extended.Level != 1 {
        return Err(Error::InvalidData("unsupported WTS information level"));
    }
    // SAFETY: Level identifies the initialized union variant.
    let details = unsafe { extended.Data.WTSInfoExLevel1 };
    if details.SessionId != id {
        return Err(Error::InvalidData("WTS returned another session"));
    }
    let (protocol, bytes) = info(id, WTSClientProtocolType)?;
    if bytes < 2 {
        return Err(Error::InvalidData("undersized WTS protocol information"));
    }
    // SAFETY: Native protocol is a USHORT and the size was checked.
    let protocol = unsafe { protocol.0.0.read_unaligned() };
    // SAFETY: This query takes no pointers and returns MAX during a console transition.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    Ok(SessionSnapshot {
        session_id: id,
        state: connection_state(details.SessionState.0),
        lock: match details.SessionFlags as u32 {
            WTS_SESSIONSTATE_LOCK => LockState::Locked,
            WTS_SESSIONSTATE_UNLOCK => LockState::Unlocked,
            _ => LockState::Unknown,
        },
        console_session_id: (console != u32::MAX).then_some(console),
        logon_time_100ns: details.LogonTime,
        connect_time_100ns: details.ConnectTime,
        disconnect_time_100ns: details.DisconnectTime,
        protocol,
    })
}

fn connection_state(value: i32) -> ConnectionState {
    match value {
        0 => ConnectionState::Active,
        1 => ConnectionState::Connected,
        2 => ConnectionState::ConnectQuery,
        3 => ConnectionState::Shadow,
        4 => ConnectionState::Disconnected,
        5 => ConnectionState::Idle,
        6 => ConnectionState::Listen,
        7 => ConnectionState::Reset,
        8 => ConnectionState::Down,
        9 => ConnectionState::Init,
        value => ConnectionState::Unknown(value),
    }
}

/// Enumerate user logon sessions (positive IDs and logon times) on this machine.
/// Service session zero and explicit `WTSListen` entries are excluded before
/// querying user-session facts; a listener cannot contain a logged-on user.
/// Queries are synchronous RPCs and can fail if a session ends during enumeration;
/// no failure is silently represented as a successful incomplete directory.
pub fn enumerate() -> Result<Vec<SessionSnapshot>, Error> {
    let mut entries = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: Native allocation and count are returned to writable output locations.
    unsafe { WTSEnumerateSessionsW(None, 0, 1, &mut entries, &mut count) }
        .map_err(|e| Error::native("enumerate WTS sessions", e))?;
    if entries.is_null() {
        return if count == 0 {
            Ok(Vec::new())
        } else {
            Err(Error::InvalidData("null session directory"))
        };
    }
    let _buffer = WtsBuffer(PWSTR(entries.cast()));
    if count > 65_536 {
        return Err(Error::InvalidData("WTS session directory exceeds capacity"));
    }
    // SAFETY: The successful WTS call allocated count initialized directory records.
    let entries = unsafe { std::slice::from_raw_parts(entries, count as usize) };
    logon_snapshots(entries, query)
}

fn logon_snapshots(
    entries: &[WTS_SESSION_INFOW],
    mut query_session: impl FnMut(u32) -> Result<SessionSnapshot, Error>,
) -> Result<Vec<SessionSnapshot>, Error> {
    let mut snapshots = Vec::new();
    // WTSListen describes a listener, never a user logon. Its InfoEx record may
    // carry SessionId zero rather than the enumerated listener ID. Exclude only
    // this documented non-user state; all other candidates retain query's exact
    // session-ID check, and a failed query never becomes a partial success.
    for entry in entries
        .iter()
        .filter(|entry| entry.SessionId != 0 && entry.State != WTSListen)
    {
        let snapshot = query_session(entry.SessionId)?;
        if snapshot.logon_time_100ns > 0 {
            snapshots.push(snapshot);
        }
    }
    Ok(snapshots)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

struct Lifetime {
    identity: SessionIdentity,
    // Retain the original token without exposing it or serializing privileges.
    _token: OwnedHandle,
}

/// A strong user-logon lifetime. Clones retain the same identity and original token.
/// Opening and reading may block in native RPC. Drop only releases local handles.
#[derive(Clone)]
pub struct Session(Arc<Lifetime>);

impl Session {
    /// Open the current process's user session. Session zero is rejected. The
    /// process token is used only for identity; launching never inherits its elevation.
    pub fn current() -> Result<Self, Error> {
        Self::open(current_session_id()?)
    }

    /// Open an explicit user session. The current process session uses its token;
    /// other sessions require LocalSystem with SeTcbPrivilege via WTSQueryUserToken.
    /// No credentials are requested, privileges enabled or session created.
    pub fn open(id: u32) -> Result<Self, Error> {
        if id == 0 || id == u32::MAX {
            return Err(Error::InvalidArgument(
                "a nonzero explicit user session is required",
            ));
        }
        let before = query(id)?;
        // SYSTEM may itself run in the target session. Prefer WTS's actual
        // interactive user token; only same-session callers may fall back to
        // their own token, whose SID is verified against the full WTS account.
        let token = match native::session_token(id) {
            Ok(token) => token,
            Err(_) if current_session_id()? == id => native::current_token()?,
            Err(error) => return Err(error),
        };
        let identity = native::identity(native::handle(&token), &before)?;
        let user = text(id, WTSUserName)?;
        let domain = text(id, WTSDomainName)?;
        if user.is_empty() {
            return Err(Error::StaleSession);
        }
        let account = if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        };
        if native::account_sid(&account)? != identity.user_sid {
            return Err(Error::StaleSession);
        }
        let after = query(id)?;
        check_lifetime(&identity, &after)?;
        Ok(Self(Arc::new(Lifetime {
            identity,
            _token: token,
        })))
    }

    /// Reopen a persisted identity, rejecting session-ID reuse or a different token.
    /// Deserializing [`SessionIdentity`] alone never authorizes a native operation.
    pub fn open_checked(expected: &SessionIdentity) -> Result<Self, Error> {
        let session = Self::open(expected.session_id)?;
        if session.identity() != expected {
            return Err(Error::StaleSession);
        }
        Ok(session)
    }

    /// Original verified identity.
    pub fn identity(&self) -> &SessionIdentity {
        &self.0.identity
    }

    /// Original Windows session ID.
    pub fn id(&self) -> u32 {
        self.0.identity.session_id
    }

    /// Query fresh facts and verify the original logon time. This synchronous WTS
    /// RPC can block; latency-sensitive actors should use an observer's cached state.
    pub fn read(&self) -> Result<SessionSnapshot, Error> {
        let snapshot = query(self.id())?;
        check_lifetime(self.identity(), &snapshot)?;
        Ok(snapshot)
    }

    /// Verify this logon lifetime with a fresh synchronous WTS query.
    pub fn validate(&self) -> Result<(), Error> {
        self.read().map(|_| ())
    }

    /// Register an event-driven observer and obtain its initial verified snapshot.
    /// Initialization waits for native registration/query; subsequent reads are cached.
    pub fn observe(&self) -> Result<SessionObserver, Error> {
        SessionObserver::new(self.clone())
    }

    /// Ask Windows to route this original session to the current physical console.
    /// Uses WTSConnectSessionW with `bWait=false` and an empty password. Windows
    /// permission rules still apply (documented empty-password use is same user).
    /// Success means requested, not restored or locked. Confirm both independently.
    /// The initiating RPC itself has no caller-enforced deadline.
    pub fn connect_console(&self) -> Result<(), Error> {
        let snapshot = self.read()?;
        let console = snapshot.console_session_id.ok_or(Error::NoConsole)?;
        if console == self.id() {
            return Ok(());
        }
        // SAFETY: Explicit verified source, current console destination and non-null
        // empty password; Windows enforces connection privileges.
        unsafe { WTSConnectSessionW(self.id(), console, w!(""), false) }
            .map_err(|e| Error::native("request console connection", e))
    }

    /// Request disconnection without logging off applications (`bWait=false`).
    /// Success does not prove completion; verify through observation. The RPC can block.
    pub fn disconnect(&self) -> Result<(), Error> {
        self.validate()?;
        // SAFETY: Explicit verified session; Windows enforces disconnect permission.
        unsafe { WTSDisconnectSession(None, self.id(), false) }
            .map_err(|e| Error::native("request session disconnect", e))
    }

    /// Initiate LockWorkStation from this session's active `WinSta0\\Default`
    /// desktop. Other sessions must explicitly launch their own user-side helper.
    /// An already observed lock returns success; otherwise success only means the
    /// request was initiated. No ordering with console connection guarantees a
    /// preserved original lock state; the caller must verify the resulting state.
    pub fn lock(&self) -> Result<(), Error> {
        if current_session_id()? != self.id() {
            return Err(Error::WrongSession);
        }
        let snapshot = self.read()?;
        if snapshot.lock == LockState::Locked {
            return Ok(());
        }
        ensure_interactive()?;
        // SAFETY: Caller session and interactive desktop were verified. Windows
        // performs the asynchronous request; this does not claim completion.
        unsafe { LockWorkStation() }.map_err(|e| Error::native("request workstation lock", e))
    }
}

pub(crate) fn check_lifetime(
    identity: &SessionIdentity,
    snapshot: &SessionSnapshot,
) -> Result<(), Error> {
    if identity.session_id != snapshot.session_id
        || identity.logon_time_100ns <= 0
        || identity.logon_time_100ns != snapshot.logon_time_100ns
    {
        Err(Error::StaleSession)
    } else {
        Ok(())
    }
}

fn object_name(object: HANDLE) -> Result<String, Error> {
    let mut needed = 0;
    // SAFETY: Null-buffer probe only writes required length.
    let probe = unsafe { GetUserObjectInformationW(object, UOI_NAME, None, 0, Some(&mut needed)) };
    if needed == 0 || needed > 65_536 {
        return Err(probe
            .err()
            .map_or(Error::InvalidData("invalid user object name size"), |e| {
                Error::native("query desktop name size", e)
            }));
    }
    let mut name = vec![0_u16; (needed as usize).div_ceil(2)];
    // SAFETY: Buffer covers needed bytes and the object remains borrowed and live.
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            needed,
            Some(&mut needed),
        )
    }
    .map_err(|e| Error::native("query desktop name", e))?;
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16(&name[..end]).map_err(|_| Error::InvalidData("invalid desktop name"))
}

fn ensure_interactive() -> Result<(), Error> {
    // SAFETY: These queries borrow the calling process/window station and thread desktop.
    let (station, desktop) = unsafe {
        (
            GetProcessWindowStation(),
            GetThreadDesktop(GetCurrentThreadId()),
        )
    };
    let station = station.map_err(|e| Error::native("get caller window station", e))?;
    let desktop = desktop.map_err(|e| Error::native("get caller desktop", e))?;
    if !object_name(HANDLE(station.0))?.eq_ignore_ascii_case("WinSta0")
        || !object_name(HANDLE(desktop.0))?.eq_ignore_ascii_case("Default")
    {
        return Err(Error::NotInteractive);
    }
    // SAFETY: Opens only the input desktop for reading its name; does not switch desktop.
    let input = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
        .map_err(|e| Error::native("open active input desktop", e))?;
    let name = object_name(HANDLE(input.0));
    // SAFETY: input is an owned desktop returned above, no thread was assigned to it.
    let close = unsafe { CloseDesktop(input) }.map_err(|e| Error::native("close input desktop", e));
    close?;
    if name?.eq_ignore_ascii_case("Default") {
        Ok(())
    } else {
        Err(Error::NotInteractive)
    }
}
