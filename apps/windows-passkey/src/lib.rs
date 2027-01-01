//! Private, bounded MS-RDPEWA subset. Parsing never invokes an authenticator.
//! The embedding actor authenticates the session, owns consent and cancellation,
//! and must retire all requests when its grant ends. There is no execute entry.
mod cbor;
mod policy;
mod request;
mod response;

pub use policy::{Consent, OriginRule, Policy};
pub use request::{OperationKind, Prepared, Request, Summary, diagnostic_command};
#[cfg(windows)]
pub use response::credential_response;
pub use response::{cancel_response, capability_response, failure_response};

pub const MAX_PACKET: usize = 128 * 1024;
pub const MAX_CLIENT_DATA: usize = 64 * 1024;
pub const MAX_TIMEOUT_MS: u32 = 300_000;
pub const SUPPORTED_API_VERSION: u32 = 3;

/// No native HRESULT or error text is inferred from untrusted packet strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Invalid,
    Unsupported,
    Denied,
    Cancelled,
}
impl Reject {
    pub fn hresult(self) -> u32 {
        match self {
            Self::Invalid => 0x8009_0027,     // NTE_INVALID_PARAMETER
            Self::Unsupported => 0x8009_0029, // NTE_NOT_SUPPORTED
            Self::Denied => 0x8007_0005,      // E_ACCESSDENIED
            Self::Cancelled => 0x8009_0036,   // NTE_USER_CANCELLED
        }
    }
}
impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WebAuthn request rejected: {self:?}")
    }
}
impl std::error::Error for Reject {}
pub type Result<T> = std::result::Result<T, Reject>;

/// An authorized exact request. Not Clone: transferring it consumes this consent.
/// This type grants no authority beyond the embedding actor's still-live grant.
pub struct Authorized(pub(crate) Prepared);
impl Authorized {
    pub fn summary(&self) -> &Summary {
        self.0.summary()
    }

    /// Construct the existing typed Windows request without invoking any API.
    /// Native `prepare`/`execute` remain the client's explicit responsibility.
    #[cfg(windows)]
    pub fn into_native(self) -> NativeRequest {
        self.0.into_native()
    }
}

#[cfg(windows)]
pub enum NativeRequest {
    Create(anyremote_windows_webauthn::CreateRequest),
    Get(anyremote_windows_webauthn::GetRequest),
}

/// Read-only OS queries. This does not enumerate credentials or show native UI.
#[cfg(windows)]
pub fn local_capability(request: &Request) -> Result<Vec<u8>> {
    match request {
        Request::ApiVersion => {
            // SAFETY: process-independent version query has no pointer/UI input.
            let version = unsafe {
                windows::Win32::Networking::WindowsWebServices::WebAuthNGetApiVersionNumber()
            };
            Ok(capability_response(version.min(SUPPORTED_API_VERSION)))
        }
        Request::PlatformAvailable => {
            let available = anyremote_windows_webauthn::platform_authenticator_available()
                .map_err(|_| Reject::Unsupported)?;
            Ok(capability_response(u32::from(available)))
        }
        _ => Err(Reject::Invalid),
    }
}

#[cfg(test)]
mod tests;
