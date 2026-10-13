use std::fmt;

/// Stable classification of a graphics operation failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Invalid dimensions, crop, stride or byte buffer.
    InvalidArgument,
    /// The source resource belongs to a different D3D11 device.
    DeviceMismatch,
    /// The resource has an unsupported pixel format or layout.
    UnsupportedFormat,
    /// The D3D device was removed, reset or stopped by the driver.
    DeviceLost,
    /// Another native graphics operation failed.
    Platform,
}

/// A graphics error retaining the original Windows error when available.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    operation: &'static str,
    detail: String,
    source: Option<windows::core::Error>,
}

impl Error {
    pub(crate) fn invalid(detail: impl Into<String>) -> Self {
        Self::message(ErrorKind::InvalidArgument, "validate image", detail)
    }

    pub(crate) fn mismatch() -> Self {
        Self::message(
            ErrorKind::DeviceMismatch,
            "validate device",
            "cross-device images require an explicit transfer outside this library",
        )
    }

    pub(crate) fn message(
        kind: ErrorKind,
        operation: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            operation,
            detail: detail.into(),
            source: None,
        }
    }

    pub(crate) fn native(operation: &'static str, source: windows::core::Error) -> Self {
        let kind = match source.code().0 as u32 {
            0x887A0005 | 0x887A0006 | 0x887A0007 | 0x887A0020 => ErrorKind::DeviceLost,
            _ => ErrorKind::Platform,
        };
        Self {
            kind,
            operation,
            detail: source.to_string(),
            source: Some(source),
        }
    }

    pub(crate) fn with_detail(mut self, detail: &str) -> Self {
        self.detail.push_str(": ");
        self.detail.push_str(detail);
        self
    }

    /// The stable category of this error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The operation that failed.
    pub fn operation(&self) -> &'static str {
        self.operation
    }

    /// Original Windows HRESULT, if a native call failed.
    pub fn hresult(&self) -> Option<i32> {
        self.source.as_ref().map(|e| e.code().0)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.operation, self.detail)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as _)
    }
}

pub(crate) trait NativeResult<T> {
    fn graphics(self, operation: &'static str) -> Result<T, Error>;
}

impl<T> NativeResult<T> for windows::core::Result<T> {
    fn graphics(self, operation: &'static str) -> Result<T, Error> {
        self.map_err(|e| Error::native(operation, e))
    }
}

pub(crate) fn output<T>(value: Option<T>, operation: &'static str) -> Result<T, Error> {
    value.ok_or_else(|| {
        Error::message(
            ErrorKind::Platform,
            operation,
            "Windows returned no resource",
        )
    })
}
