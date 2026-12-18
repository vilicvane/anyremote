use crate::{
    Error, ProcessIdentity, ProcessLifetime, Session, native, process_lifetime::creation_time,
};
use std::{ffi::OsString, os::windows::ffi::OsStrExt, path::PathBuf, time::Duration};
use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertStringSidToSidW, DuplicateTokenEx, GetLengthSid, PSID,
            SecurityImpersonation, SetTokenInformation, TOKEN_ACCESS_MASK, TOKEN_ELEVATION,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel, TokenPrimary,
            TokenUIAccess,
        },
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::ProcessIdToSessionId,
            SystemServices::{
                MAXIMUM_ALLOWED, SE_GROUP_INTEGRITY, SECURITY_MANDATORY_HIGH_RID,
                SECURITY_MANDATORY_MEDIUM_RID,
            },
            Threading::*,
        },
    },
    core::{PCWSTR, PWSTR},
};

const UIACCESS_INTEGRITY_RID: u32 = SECURITY_MANDATORY_HIGH_RID as u32 + 0x10;

/// Required privilege boundary for the target logon's WTS primary token.
/// Policies never select a linked token, grant elevation or lower integrity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TokenPolicy {
    /// Require `TokenElevation == false` and mandatory integrity at most medium
    /// (`0x2000`). Low and untrusted integrity are allowed; medium-plus, high
    /// and system integrity are rejected. This is a check, not a sandbox.
    #[default]
    RequireNonElevated,
    /// Require the session's WTS primary token to satisfy
    /// [`Self::RequireNonElevated`], then duplicate it with `TokenUIAccess = 1`
    /// and Windows's interactive UIAccess mandatory integrity (`0x3010`,
    /// `S-1-16-12304`) before creation. The launched process remains
    /// non-elevated (`TokenElevation == false`): child processes spawned via
    /// ordinary `CreateProcessW` automatically revert to medium integrity
    /// (`0x2000`) with `TokenUIAccess == 0`, while User32 UIPI permits window
    /// observation, placement and input across split-token high-integrity
    /// windows on the same interactive desktop.
    RequireNonElevatedUiAccess,
    /// Use the exact WTS primary token, including any elevation/integrity it
    /// already has. This explicit opt-in does not inherit the broker's token.
    SessionPrimary,
}

/// Explicit user-process launch, without shell parsing or inherited handles.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// Absolute executable path, passed separately to CreateProcessAsUserW.
    pub executable: PathBuf,
    /// Arguments excluding `argv[0]`. Quoted according to Windows CRT argv rules.
    pub args: Vec<OsString>,
    /// Absolute working directory, or the executable's parent directory when absent.
    pub cwd: Option<PathBuf>,
    /// Suppress creation of a console window for a console-subsystem helper
    /// (`CREATE_NO_WINDOW`). False by default. Windows ignores this for GUI apps.
    pub create_no_window: bool,
    /// Validate the WTS token before creation and the suspended process's actual
    /// token before resume. Defaults to [`TokenPolicy::RequireNonElevated`].
    pub token_policy: TokenPolicy,
}
impl LaunchOptions {
    /// Start with an executable and no arguments or working-directory override.
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            args: Vec::new(),
            cwd: None,
            create_no_window: false,
            token_policy: TokenPolicy::default(),
        }
    }
}

/// A strong native process lifetime. Drop closes the retained handle and leaves
/// the process running. No implicit kill, job assignment or child-tree policy.
pub struct Process {
    identity: ProcessIdentity,
    lifetime: ProcessLifetime,
}
impl Process {
    /// Reopen the exact retained process lifetime and original logon identity.
    /// Queries Windows synchronously and requires process/token query permission.
    pub fn open_checked(expected: &ProcessIdentity) -> Result<Self, Error> {
        if expected.pid == 0 || expected.creation_time_100ns == 0 {
            return Err(Error::StaleProcess);
        }
        let session = Session::open_checked(&expected.session)?;
        // SAFETY: Requests only query/wait rights on the explicit PID; no inheritance.
        let handle = native::own(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    expected.pid,
                )
            }
            .map_err(|e| Error::native("open retained process", e))?,
        );
        let identity = process_identity(native::handle(&handle), expected.pid, &session, None)?;
        if &identity != expected {
            return Err(Error::StaleProcess);
        }
        Ok(Self {
            identity,
            lifetime: ProcessLifetime::new(expected.pid, handle),
        })
    }

    /// Verified PID, creation time and user-logon identity.
    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }

    /// Native process ID, meaningful only with this retained lifetime.
    pub fn id(&self) -> u32 {
        self.identity.pid
    }

    /// Borrow the retained waitable process handle. Do not close it. An opened
    /// process grants query/wait; a newly launched process has creation-time rights.
    pub fn handle(&self) -> HANDLE {
        self.lifetime.handle()
    }

    /// Borrow the same native process lifetime for explicit wait/termination
    /// control. Clone it to retain the handle independently. A reopened `Process`
    /// has query/wait-only rights; termination then returns access denied.
    pub fn lifetime(&self) -> &ProcessLifetime {
        &self.lifetime
    }

    /// Return an exit code if this exact process has exited, without waiting.
    pub fn try_wait(&self) -> Result<Option<u32>, Error> {
        self.wait(Duration::ZERO)
    }

    /// Wait at most `timeout` for process exit. Returns None on timeout without
    /// cancelling or terminating the process. Does not wait for descendants.
    pub fn wait(&self, timeout: Duration) -> Result<Option<u32>, Error> {
        self.lifetime.wait(timeout)
    }
}

impl Session {
    /// Launch in this original user's `WinSta0\\Default` using a freshly obtained
    /// WTS primary user token. **Requires LocalSystem with SeTcbPrivilege**, and
    /// CreateProcessAsUser privileges. Never inherits the coordinator's elevation,
    /// environment, handles or credentials. Does not load a user profile: the
    /// explicitly selected session must already be logged on.
    /// The default token policy rejects elevated or above-medium integrity
    /// tokens; it does not automatically de-elevate a user or select a linked token.
    ///
    /// This synchronous operation can block in Windows. Success means a native
    /// process was created and resumed, not that application initialization passed.
    /// The process starts suspended for lifetime validation; pre-resume failure
    /// terminates only this newly created process and reports cleanup failure.
    pub fn launch(&self, options: &LaunchOptions) -> Result<Process, Error> {
        if !options.executable.is_absolute() || options.executable.file_name().is_none() {
            return Err(Error::InvalidArgument(
                "executable must be an absolute file path",
            ));
        }
        let cwd = options.cwd.as_deref().unwrap_or_else(|| {
            options
                .executable
                .parent()
                .expect("absolute file has a parent")
        });
        if !cwd.is_absolute() {
            return Err(Error::InvalidArgument("working directory must be absolute"));
        }
        let executable = native::wide(options.executable.as_os_str())?;
        let cwd = native::wide(cwd.as_os_str())?;
        let mut command = command_line(options)?;
        let before = self.read()?;
        let base_token = native::session_token(self.id())?;
        if native::identity(native::handle(&base_token), &before)? != *self.identity() {
            return Err(Error::StaleSession);
        }
        let token = match options.token_policy {
            TokenPolicy::RequireNonElevatedUiAccess => {
                validate_token_policy(
                    native::handle(&base_token),
                    TokenPolicy::RequireNonElevated,
                )?;
                duplicate_uiaccess_token(native::handle(&base_token))?
            }
            policy => {
                validate_token_policy(native::handle(&base_token), policy)?;
                base_token
            }
        };
        let mut environment = std::ptr::null_mut();
        // SAFETY: Obtains a new user-specific environment without inheriting the
        // coordinator environment. Token remains live throughout process creation.
        unsafe { CreateEnvironmentBlock(&mut environment, Some(native::handle(&token)), false) }
            .map_err(|e| Error::native("create user environment", e))?;
        struct Environment(*mut std::ffi::c_void);
        impl Drop for Environment {
            fn drop(&mut self) {
                // SAFETY: Environment was allocated by CreateEnvironmentBlock and is freed once.
                unsafe {
                    let _ = DestroyEnvironmentBlock(self.0);
                }
            }
        }
        let environment = Environment(environment);
        let mut desktop: Vec<_> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut information = PROCESS_INFORMATION::default();
        self.validate()?;
        // SAFETY: Every string/buffer lives through this synchronous call, explicit
        // executable avoids search ambiguity, no handles are inherited, and the
        // primary thread remains suspended until identity has been checked below.
        unsafe {
            CreateProcessAsUserW(
                Some(native::handle(&token)),
                PCWSTR(executable.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT
                    | CREATE_SUSPENDED
                    | if options.create_no_window {
                        CREATE_NO_WINDOW
                    } else {
                        PROCESS_CREATION_FLAGS(0)
                    },
                Some(environment.0),
                PCWSTR(cwd.as_ptr()),
                &startup,
                &mut information,
            )
        }
        .map_err(|e| Error::native("create target user process", e))?;
        let lifetime =
            ProcessLifetime::new(information.dwProcessId, native::own(information.hProcess));
        let thread = native::own(information.hThread);
        let result = (|| {
            let identity = process_identity(
                lifetime.handle(),
                information.dwProcessId,
                self,
                Some(options.token_policy),
            )?;
            // SAFETY: This is the newly created primary thread and it was suspended once.
            if unsafe { ResumeThread(native::handle(&thread)) } == u32::MAX {
                return Err(Error::native(
                    "resume target user process",
                    windows::core::Error::from_thread(),
                ));
            }
            Ok(identity)
        })();
        match result {
            Ok(identity) => Ok(Process { identity, lifetime }),
            Err(operation) => Err(failed_launch(lifetime, operation)),
        }
    }
}

pub(crate) fn failed_launch(process: ProcessLifetime, operation: Error) -> Error {
    match process.terminate(1, Duration::from_secs(2)) {
        Ok(_) => operation,
        Err(cleanup) => Error::LaunchCleanup {
            process,
            operation: Box::new(operation),
            cleanup: Box::new(cleanup),
        },
    }
}

fn process_identity(
    handle: HANDLE,
    pid: u32,
    session: &Session,
    policy: Option<TokenPolicy>,
) -> Result<ProcessIdentity, Error> {
    let snapshot = session.read()?;
    let mut process_session = 0;
    // SAFETY: Process handle is retained so its PID cannot be reused during this query.
    unsafe { ProcessIdToSessionId(pid, &mut process_session) }
        .map_err(|e| Error::native("query launched process session", e))?;
    if process_session != session.id() {
        return Err(Error::StaleProcess);
    }
    let mut token = HANDLE::default();
    // SAFETY: Process is retained, token output is writable and only query access is requested.
    unsafe { OpenProcessToken(handle, TOKEN_QUERY, &mut token) }
        .map_err(|e| Error::native("query launched process token", e))?;
    let token = native::own(token);
    if native::identity(native::handle(&token), &snapshot)? != *session.identity() {
        return Err(Error::StaleProcess);
    }
    if let Some(policy) = policy {
        validate_token_policy(native::handle(&token), policy)?;
    }
    let creation_time_100ns = creation_time(handle)?;
    session.validate()?;
    Ok(ProcessIdentity {
        pid,
        creation_time_100ns,
        session: session.identity().clone(),
    })
}

fn duplicate_uiaccess_token(
    base_token: HANDLE,
) -> Result<std::os::windows::io::OwnedHandle, Error> {
    let mut duplicated = HANDLE::default();
    // SAFETY: Duplicates the verified primary user token without elevation.
    unsafe {
        DuplicateTokenEx(
            base_token,
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut duplicated,
        )
    }
    .map_err(|e| Error::native("duplicate session user token for UIAccess", e))?;
    let duplicated = native::own(duplicated);
    let ui_access: u32 = 1;
    // SAFETY: LocalSystem with SeTcbPrivilege sets TokenUIAccess on the owned primary token.
    unsafe {
        SetTokenInformation(
            native::handle(&duplicated),
            TokenUIAccess,
            (&raw const ui_access).cast(),
            size_of::<u32>() as u32,
        )
    }
    .map_err(|e| Error::native("enable TokenUIAccess on session token", e))?;

    let sid_text = native::wide(std::ffi::OsStr::new("S-1-16-12304"))?;
    let mut raw_sid = PSID::default();
    // SAFETY: sid_text is NUL-terminated; allocated SID is freed with LocalFree via Guard.
    unsafe { ConvertStringSidToSidW(PCWSTR(sid_text.as_ptr()), &mut raw_sid) }
        .map_err(|e| Error::native("parse UIAccess mandatory integrity SID", e))?;
    struct SidGuard(PSID);
    impl Drop for SidGuard {
        fn drop(&mut self) {
            // SAFETY: ConvertStringSidToSidW allocates raw_sid via LocalAlloc.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    let _sid_guard = SidGuard(raw_sid);
    // SAFETY: raw_sid was returned by ConvertStringSidToSidW and remains live.
    let sid_len = unsafe { GetLengthSid(raw_sid) } as usize;
    let header_len = size_of::<TOKEN_MANDATORY_LABEL>();
    let total_bytes = header_len + sid_len;
    let mut storage = vec![0usize; total_bytes.div_ceil(size_of::<usize>())];
    // SAFETY: storage is pointer-aligned and holds TOKEN_MANDATORY_LABEL followed by the SID bytes.
    unsafe {
        let base_ptr = storage.as_mut_ptr().cast::<u8>();
        let sid_dst = base_ptr.add(header_len);
        std::ptr::copy_nonoverlapping(raw_sid.0.cast::<u8>(), sid_dst, sid_len);
        let label = TOKEN_MANDATORY_LABEL {
            Label: windows::Win32::Security::SID_AND_ATTRIBUTES {
                Sid: PSID(sid_dst.cast()),
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        storage
            .as_mut_ptr()
            .cast::<TOKEN_MANDATORY_LABEL>()
            .write(label);
        SetTokenInformation(
            native::handle(&duplicated),
            TokenIntegrityLevel,
            storage.as_ptr().cast(),
            total_bytes as u32,
        )
    }
    .map_err(|e| Error::native("set UIAccess mandatory integrity level", e))?;

    validate_token_policy(
        native::handle(&duplicated),
        TokenPolicy::RequireNonElevatedUiAccess,
    )?;
    Ok(duplicated)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TokenPermissions {
    elevated: bool,
    ui_access: bool,
    integrity_rid: u32,
}

fn token_permissions(token: HANDLE) -> Result<TokenPermissions, Error> {
    let elevation = native::token_info(token, TokenElevation)?;
    let ui_access = native::token_info(token, TokenUIAccess)?;
    let integrity = native::token_info(token, TokenIntegrityLevel)?;
    if elevation.len() * size_of::<usize>() < size_of::<TOKEN_ELEVATION>()
        || ui_access.len() * size_of::<usize>() < size_of::<u32>()
        || integrity.len() * size_of::<usize>() < size_of::<TOKEN_MANDATORY_LABEL>()
    {
        return Err(Error::InvalidData(
            "undersized token permission information",
        ));
    }
    // SAFETY: Both native query buffers are aligned and contain the checked
    // structure for their requested token class. The SID stays in integrity.
    let elevated = unsafe { elevation.as_ptr().cast::<TOKEN_ELEVATION>().read() };
    // SAFETY: TokenUIAccess returned at least one u32 in aligned storage.
    let ui_access = unsafe { ui_access.as_ptr().cast::<u32>().read() } != 0;
    // SAFETY: The correctly sized native buffer remains alive while its SID is read.
    let label = unsafe { integrity.as_ptr().cast::<TOKEN_MANDATORY_LABEL>().read() };
    if label.Label.Sid.0.is_null() {
        return Err(Error::InvalidData("token integrity label has no SID"));
    }
    let sid = native::sid_string(label.Label.Sid)?;
    // Mandatory integrity is exactly S-1-16-RID. Do not mistake another SID
    // authority or extra subauthorities for an admissible low integrity level.
    let integrity_rid = sid
        .strip_prefix("S-1-16-")
        .and_then(|rid| rid.parse().ok())
        .ok_or(Error::InvalidData("invalid mandatory integrity SID"))?;
    Ok(TokenPermissions {
        elevated: elevated.TokenIsElevated != 0,
        ui_access,
        integrity_rid,
    })
}

fn validate_token_policy(token: HANDLE, policy: TokenPolicy) -> Result<(), Error> {
    check_token_permissions(token_permissions(token)?, policy)
}

fn check_token_permissions(
    permissions: TokenPermissions,
    policy: TokenPolicy,
) -> Result<(), Error> {
    let valid = match policy {
        TokenPolicy::RequireNonElevated => {
            !permissions.elevated
                && !permissions.ui_access
                && permissions.integrity_rid <= SECURITY_MANDATORY_MEDIUM_RID as u32
        }
        TokenPolicy::RequireNonElevatedUiAccess => {
            !permissions.elevated
                && permissions.ui_access
                && permissions.integrity_rid == UIACCESS_INTEGRITY_RID
        }
        TokenPolicy::SessionPrimary => true,
    };
    if !valid {
        return Err(Error::TokenPolicyViolation {
            policy,
            elevated: permissions.elevated,
            integrity_rid: permissions.integrity_rid,
        });
    }
    Ok(())
}

fn command_line(options: &LaunchOptions) -> Result<Vec<u16>, Error> {
    let executable: Vec<_> = options.executable.as_os_str().encode_wide().collect();
    if executable.contains(&0) || executable.contains(&(b'"' as u16)) {
        return Err(Error::InvalidArgument("executable contains NUL or quote"));
    }
    // argv[0] has special CRT parsing: enclosing the path is sufficient because
    // Windows file names cannot contain quotes. Arguments use backslash escaping.
    let mut result = vec![b'"' as u16];
    result.extend(executable);
    result.push(b'"' as u16);
    for argument in &options.args {
        result.push(b' ' as u16);
        quote_argument(&mut result, &argument.encode_wide().collect::<Vec<_>>())?;
    }
    result.push(0);
    if result.len() > 32_767 {
        return Err(Error::InvalidArgument("command line exceeds Windows limit"));
    }
    Ok(result)
}

fn quote_argument(output: &mut Vec<u16>, argument: &[u16]) -> Result<(), Error> {
    if argument.contains(&0) {
        return Err(Error::InvalidArgument("argument contains NUL"));
    }
    output.push(b'"' as u16);
    let mut slashes = 0;
    for &unit in argument {
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        if unit == b'"' as u16 {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
        } else {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        }
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    output.push(b'"' as u16);
    Ok(())
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
