use serde::{Deserialize, Serialize};
use std::{error, fmt};

/// A rejected model value or transaction transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Text exceeds [`crate::MAX_TEXT`] UTF-16 units.
    TextTooLong,
    /// Text contains an unpaired UTF-16 surrogate.
    InvalidUtf16,
    /// Embedded NUL is not supported by the native text contract.
    EmbeddedNul,
    /// A position is outside the text or splits a surrogate pair.
    InvalidBoundary,
    /// Display attributes have invalid values, lengths or surrogate boundaries.
    InvalidAttributes,
    /// An editor changed text beyond an equivalent newline representation.
    DocumentChanged,
    /// A required identity is zero.
    InvalidIdentity,
    /// A sequence is missing, duplicated, stale or exhausted.
    InvalidSequence,
    /// Another composition still owns the native document range.
    Busy,
    /// The requested composition does not match the active lifetime.
    StaleComposition,
    /// Context capabilities, privacy flags or positions contradict each other.
    InvalidContext,
    /// A reply contradicts its acceptance or failure fields.
    InvalidReply,
    /// Bounded metadata exceeds its documented limit.
    LimitExceeded,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TextTooLong => "text exceeds bounded transaction",
            Self::InvalidUtf16 => "malformed UTF-16",
            Self::EmbeddedNul => "embedded NUL is unsupported",
            Self::InvalidBoundary => "text position is outside text or splits a surrogate pair",
            Self::InvalidAttributes => "invalid text display attributes",
            Self::DocumentChanged => "editor changed composition text",
            Self::InvalidIdentity => "text identity must be nonzero",
            Self::InvalidSequence => "stale, missing, duplicate or exhausted text sequence",
            Self::Busy => "another composition is active",
            Self::StaleComposition => "composition lifetime is stale",
            Self::InvalidContext => "inconsistent text context",
            Self::InvalidReply => "inconsistent text reply",
            Self::LimitExceeded => "text metadata exceeds limits",
        })
    }
}
impl error::Error for Error {}

/// A native/service failure category. Callers must not infer behavior from
/// human-readable diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureKind {
    /// Malformed request or unsupported operation.
    InvalidRequest,
    /// The focused editor's context lifetime changed.
    StaleContext,
    /// The composition identity is no longer owned.
    StaleComposition,
    /// Missing, duplicate, stale or exhausted operation sequence.
    Sequence,
    /// An operation or another composition is already in flight.
    Busy,
    /// The target does not expose an editable native text context.
    Unavailable,
    /// The target is read-only.
    ReadOnly,
    /// The target is a password or another protected field.
    Sensitive,
    /// The authorized target no longer owns native input focus.
    FocusLost,
    /// The operation was cancelled before it could edit the document.
    Cancelled,
    /// A request may have edited text, but its final native outcome is unknown.
    /// Do not retransmit the text. Retain ownership until cleanup is confirmed.
    OutcomeUnknown,
    /// Cancellation or profile restoration has not been confirmed.
    CleanupPending,
    /// A native API failed, optionally retaining its original HRESULT.
    Native {
        /// Original signed HRESULT, when the failure came from a COM/Win32 API.
        hresult: Option<i32>,
    },
}

/// Typed failure plus a bounded, metadata-only diagnostic. Never include user
/// document text in the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// Machine-readable classification.
    pub kind: FailureKind,
    /// Diagnostic text, at most 4096 UTF-8 bytes.
    pub message: String,
}
impl Failure {
    /// Construct a failure. Call [`Self::validate`] at wire boundaries.
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    /// Enforce the diagnostic length bound.
    pub fn validate(&self) -> Result<(), Error> {
        if self.message.len() > 4096 {
            Err(Error::LimitExceeded)
        } else {
            Ok(())
        }
    }
}

impl From<Error> for FailureKind {
    fn from(error: Error) -> Self {
        match error {
            Error::Busy => Self::Busy,
            Error::StaleComposition => Self::StaleComposition,
            Error::InvalidSequence => Self::Sequence,
            _ => Self::InvalidRequest,
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::new(error.into(), error.to_string())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            FailureKind::Native {
                hresult: Some(code),
            } => write!(f, "{} (0x{:08X})", self.message, code as u32),
            _ => f.write_str(&self.message),
        }
    }
}
impl error::Error for Failure {}
