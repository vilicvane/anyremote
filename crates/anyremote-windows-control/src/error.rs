use std::{error, fmt};

/// A native failure or a rejected window/input state.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The owning tracker has stopped.
    Closed,
    /// The original native window lifetime no longer exists.
    StaleTarget,
    /// The requested native window cannot be tracked.
    InvalidTarget(&'static str),
    /// The observer can no longer guarantee continuity; create a new tracker.
    ObservationLost,
    /// Desktop enumeration exceeded the bounded 4096-window discovery capacity.
    DiscoveryLimit,
    /// A relevant event arrived while taking the snapshot; take a fresh one.
    StateChanged,
    /// The calling thread is not on the original active, unlocked input desktop.
    WrongDesktop,
    /// Another controller owns this process's desktop input permit.
    ControllerBusy,
    /// A dropped controller still owns releases; call `recover_pending` first.
    CleanupPending,
    /// The target is not the enabled, visible foreground input window.
    NotForeground,
    /// Pointer geometry belongs to another lifetime or an older observation.
    StaleGeometry,
    /// Input must carry the current synchronized keyboard epoch.
    StaleInput,
    /// The requested pointer position is not inside the target client area.
    OutsideTarget,
    /// An initial button press inside the authorized client was not sent because
    /// the physical point lies outside every display. No input was held.
    OffscreenPress,
    /// Another source already holds a key or button needed by this controller.
    ForeignInput(u16),
    /// Native input accepted no transition. Windows may withhold a UIPI reason.
    InputRejected,
    /// Restoring an explicit click's owner-family topmost flags failed. No DOWN
    /// was injected; the native z-order may need application-level recovery.
    ZOrderRestore {
        /// Failure during preparation, if restoration was not the only failure.
        operation: Option<Box<Error>>,
        /// First restoration failure; other family members were still attempted.
        restore: Box<Error>,
    },
    /// A Windows API failed with its original diagnostic.
    Native {
        /// API or operation name.
        operation: &'static str,
        /// Native diagnostic.
        source: windows::core::Error,
    },
    /// An operating-system resource could not be created.
    Io {
        /// Operation name.
        operation: &'static str,
        /// Original diagnostic.
        source: std::io::Error,
    },
}

impl Error {
    pub(crate) fn native(operation: &'static str, source: windows::core::Error) -> Self {
        Self::Native { operation, source }
    }
    pub(crate) fn io(operation: &'static str, source: std::io::Error) -> Self {
        Self::Io { operation, source }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("window tracker is closed"),
            Self::StaleTarget => f.write_str("window lifetime has ended"),
            Self::InvalidTarget(reason) => write!(f, "invalid window: {reason}"),
            Self::ObservationLost => f.write_str("window observation continuity was lost"),
            Self::DiscoveryLimit => f.write_str("desktop window discovery capacity exceeded"),
            Self::StateChanged => f.write_str("window changed during observation"),
            Self::WrongDesktop => f.write_str("original input desktop is not active and unlocked"),
            Self::ControllerBusy => f.write_str("desktop input controller already exists"),
            Self::CleanupPending => f.write_str("desktop input cleanup remains pending"),
            Self::NotForeground => f.write_str("target is not the foreground input window"),
            Self::StaleGeometry => f.write_str("pointer geometry is stale"),
            Self::StaleInput => f.write_str("input epoch is not synchronized"),
            Self::OutsideTarget => f.write_str("pointer position is outside the target"),
            Self::OffscreenPress => f.write_str("button press lies outside every display"),
            Self::ForeignInput(key) => {
                write!(f, "native key or button {key} is held by another source")
            }
            Self::InputRejected => f.write_str("Windows accepted no input transition"),
            Self::ZOrderRestore { operation, restore } => {
                if let Some(operation) = operation {
                    write!(f, "click preparation failed: {operation}; ")?;
                }
                write!(f, "owner-family z-order restoration failed: {restore}")
            }
            Self::Native { operation, source } => write!(f, "{operation}: {source}"),
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Native { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::ZOrderRestore { restore, .. } => Some(restore.as_ref()),
            _ => None,
        }
    }
}
