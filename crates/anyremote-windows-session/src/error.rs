use std::{error, fmt, sync::Arc};

/// A failed native request or an identity/observation boundary.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Invalid caller-supplied parameters.
    InvalidArgument(&'static str),
    /// Windows returned incomplete or inconsistent data.
    InvalidData(&'static str),
    /// The original logon lifetime is gone or the session ID was reused.
    StaleSession,
    /// The original process lifetime is gone or its PID was reused.
    StaleProcess,
    /// The WTS token or newly created suspended process violates the requested
    /// launch privilege boundary. No rejected process is intentionally resumed.
    TokenPolicyViolation {
        /// Requested launch policy.
        policy: crate::TokenPolicy,
        /// Actual `TokenElevation` value.
        elevated: bool,
        /// Actual mandatory integrity RID (for example `0x2000` for medium).
        integrity_rid: u32,
    },
    /// A WTS change arrived and the worker is refreshing facts. Do not use the
    /// previous cache for authorization. This is transient; retain the observer.
    StateChanged,
    /// The operation requires the caller to run in the target session.
    WrongSession,
    /// The caller is not on the active interactive default desktop.
    NotInteractive,
    /// No physical console session is currently available.
    NoConsole,
    /// The observer has stopped.
    Closed,
    /// A caller-selected wait expired; native work was not cancelled.
    Timeout,
    /// A newly created suspended process could not be confirmed terminated after
    /// launch validation failed. Its primary thread was never successfully
    /// resumed. Retains the exact process even when token/identity validation
    /// failed; this is not a verified session `Process`.
    LaunchCleanup {
        /// Strong lifetime of only the process created by this failed launch.
        process: crate::ProcessLifetime,
        /// Original pre-resume failure.
        operation: Box<Error>,
        /// Termination or exit-confirmation failure.
        cleanup: Box<Error>,
    },
    /// Windows failed with its original HRESULT.
    Native {
        /// Operation name.
        operation: &'static str,
        /// Native error and HRESULT.
        source: windows::core::Error,
    },
    /// An operating-system resource could not be created.
    Io {
        /// Operation name.
        operation: &'static str,
        /// Original I/O error.
        source: Arc<std::io::Error>,
    },
}
impl Error {
    pub(crate) fn native(operation: &'static str, source: windows::core::Error) -> Self {
        Self::Native { operation, source }
    }
    pub(crate) fn io(operation: &'static str, source: std::io::Error) -> Self {
        Self::Io {
            operation,
            source: Arc::new(source),
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(reason) => write!(f, "invalid argument: {reason}"),
            Self::InvalidData(reason) => write!(f, "invalid native data: {reason}"),
            Self::StaleSession => f.write_str("original logon lifetime no longer exists"),
            Self::StaleProcess => f.write_str("original process lifetime no longer exists"),
            Self::TokenPolicyViolation {
                policy,
                elevated,
                integrity_rid,
            } => write!(
                f,
                "launch token violates {policy:?}: elevated={elevated}, integrity RID=0x{integrity_rid:x}"
            ),
            Self::StateChanged => f.write_str("session changed; native facts are being refreshed"),
            Self::WrongSession => f.write_str("operation requires the target session"),
            Self::NotInteractive => f.write_str("active interactive default desktop is required"),
            Self::NoConsole => f.write_str("physical console is in transition or unavailable"),
            Self::Closed => f.write_str("session observer is closed"),
            Self::Timeout => f.write_str("wait deadline elapsed"),
            Self::LaunchCleanup {
                process,
                operation,
                cleanup,
            } => write!(
                f,
                "launch failed: {operation}; process {} cleanup unconfirmed: {cleanup}",
                process.id()
            ),
            Self::Native { operation, source } => write!(f, "{operation}: {source}"),
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}
impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Native { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source.as_ref()),
            Self::LaunchCleanup { operation, .. } => Some(operation.as_ref()),
            _ => None,
        }
    }
}
