//! Typed Windows WebAuthn calls with owned inputs, output bytes and cancellation.
//!
//! This is a native API binding for trusted applications, not a browser origin
//! security boundary or an authentication server. Callers must authenticate the
//! requesting peer, authorize its RP/origin, enforce public-suffix and embedding
//! policies, and verify the returned assertion/attestation at the relying party.
//! The exact supplied clientDataJSON bytes are preserved in the signed operation.
//!
//! No credential enumeration, certificate installation, helper process, global
//! runtime, or network is used. Windows displays installed authentication choices;
//! provider availability also depends on system settings and caller signing trust.
#![cfg(windows)]
#![doc = include_str!("../README.md")]

mod native;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};
use windows::{
    Win32::{Foundation::HWND, Networking::WindowsWebServices::*},
    core::GUID,
};

/// Desired user verification strength, passed unchanged to Windows.
#[derive(Debug, Clone, Copy, Default)]
pub enum UserVerification {
    /// User verification must be performed.
    Required,
    /// Prefer verification when the authenticator supports it.
    #[default]
    Preferred,
    /// Verification is not requested, although an authenticator may require it.
    Discouraged,
}
impl UserVerification {
    fn value(self) -> u32 {
        match self {
            Self::Required => 1,
            Self::Preferred => 2,
            Self::Discouraged => 3,
        }
    }
}
/// Authenticator attachment policy. Any leaves provider choice to Windows.
#[derive(Debug, Clone, Copy, Default)]
pub enum Attachment {
    /// All system-supported providers, including installed password managers.
    #[default]
    Any,
    /// A platform authenticator.
    Platform,
    /// A roaming/cross-platform authenticator.
    CrossPlatform,
}
impl Attachment {
    fn value(self) -> u32 {
        match self {
            Self::Any => 0,
            Self::Platform => 1,
            Self::CrossPlatform => 2,
        }
    }
}
/// Discoverable credential policy; preferred is distinct from required.
#[derive(Debug, Clone, Copy, Default)]
pub enum ResidentKey {
    /// Do not request a discoverable credential.
    Discouraged,
    /// Prefer a discoverable credential.
    #[default]
    Preferred,
    /// Require a discoverable credential.
    Required,
}
/// Attestation conveyance requested by the relying party.
#[derive(Debug, Clone, Copy, Default)]
pub enum Attestation {
    /// No identifying attestation requested.
    #[default]
    None,
    /// Indirect attestation.
    Indirect,
    /// Direct attestation.
    Direct,
}
impl Attestation {
    fn value(self) -> u32 {
        match self {
            Self::None => 1,
            Self::Indirect => 2,
            Self::Direct => 3,
        }
    }
}
/// Optional CTAP `credProtect` enforcement level requested during creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProtection {
    /// `userVerificationOptional` (CTAP policy 1).
    UserVerificationOptional,
    /// `userVerificationOptionalWithCredentialIDList` (CTAP policy 2).
    UserVerificationOptionalWithCredentialIdList,
    /// `userVerificationRequired` (CTAP policy 3).
    UserVerificationRequired,
}
impl CredentialProtection {
    pub(crate) fn value(self) -> u32 {
        match self {
            Self::UserVerificationOptional => 1,
            Self::UserVerificationOptionalWithCredentialIdList => 2,
            Self::UserVerificationRequired => 3,
        }
    }
}

/// RP information supplied by the trusted caller.
#[derive(Debug, Clone)]
pub struct RelyingParty {
    /// Domain identifier, without a scheme or port.
    pub id: String,
    /// User-visible RP name.
    pub name: String,
}
/// User information for a new credential.
#[derive(Debug, Clone)]
pub struct User {
    /// Opaque RP-scoped user handle, 1..=64 bytes.
    pub id: Vec<u8>,
    /// Account name displayed by the authenticator.
    pub name: String,
    /// Human-readable display name.
    pub display_name: String,
}
/// Public-key credential descriptor with CTAP transport bitmask (`0` = unrestricted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialDescriptor {
    /// Raw credential ID (`1..=4096` bytes).
    pub id: Vec<u8>,
    /// `WEBAUTHN_CTAP_TRANSPORT_*` bitmask (`0` means any transport).
    pub transports: u32,
}

/// Optional creation policy. Unsupported extensions are deliberately absent.
#[derive(Debug, Clone)]
pub struct CreationOptions {
    /// Attachment policy; defaults to Any.
    pub attachment: Attachment,
    /// Verification requirement.
    pub user_verification: UserVerification,
    /// Discoverable credential requirement.
    pub resident_key: ResidentKey,
    /// Attestation conveyance.
    pub attestation: Attestation,
    /// Optional CTAP `credProtect` policy requested for the new credential.
    pub credential_protection: Option<CredentialProtection>,
    /// Whether to request the CTAP `hmac-secret` creation extension.
    pub hmac_secret: bool,
    /// Whether to request the CTAP `minPinLength` creation extension.
    pub min_pin_length: bool,
    /// Optional CTAP `credBlob` payload (at most 256 bytes).
    pub cred_blob: Option<Vec<u8>>,
    /// Existing credentials to exclude, at most 128, each ID 1..=4096 bytes.
    pub exclude_credentials: Vec<CredentialDescriptor>,
    /// Windows operation timeout, from 1 ms through u32::MAX ms.
    pub timeout: Duration,
}
impl Default for CreationOptions {
    fn default() -> Self {
        Self {
            attachment: Attachment::Any,
            user_verification: UserVerification::Preferred,
            resident_key: ResidentKey::Preferred,
            attestation: Attestation::None,
            credential_protection: None,
            hmac_secret: false,
            min_pin_length: false,
            cred_blob: None,
            exclude_credentials: Vec::new(),
            timeout: Duration::from_secs(60),
        }
    }
}
/// Credential creation data. Algorithms are COSE identifiers in caller order.
#[derive(Debug, Clone)]
pub struct CreateRequest {
    /// Relying party.
    pub rp: RelyingParty,
    /// Account for the new credential.
    pub user: User,
    /// Exact serialized client data, including challenge, origin and type.
    pub client_data_json: Vec<u8>,
    /// Supported COSE algorithms, at most 64, e.g. `vec![-7, -257]`.
    pub algorithms: Vec<i32>,
    /// Authenticator and timeout policy.
    pub options: CreationOptions,
}
/// Assertion request for an existing credential.
#[derive(Debug, Clone)]
pub struct GetRequest {
    /// RP domain identifier.
    pub rp_id: String,
    /// Exact serialized client data for `webauthn.get`.
    pub client_data_json: Vec<u8>,
    /// Credential descriptors; empty enables discoverable credential selection.
    pub allow_credentials: Vec<CredentialDescriptor>,
    /// Verification requirement.
    pub user_verification: UserVerification,
    /// Authenticator attachment policy.
    pub attachment: Attachment,
    /// Windows timeout; must be representable as 1..=u32::MAX whole milliseconds.
    pub timeout: Duration,
}

/// Broad failure classification; HRESULT and source are preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Invalid request, detected before opening authentication UI.
    InvalidRequest,
    /// Cancellation was requested before this operation started.
    Cancelled,
    /// A Windows API or response validation failed.
    Platform,
}
/// Owned error; no request or credential bytes are included in its display text.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    source: anyhow::Error,
}
impl Error {
    fn invalid(message: &'static str) -> Self {
        Self {
            kind: ErrorKind::InvalidRequest,
            source: anyhow::anyhow!(message),
        }
    }
    fn platform(source: anyhow::Error) -> Self {
        Self {
            kind: ErrorKind::Platform,
            source,
        }
    }
    /// Stable error category.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
    /// Original Windows HRESULT, if available.
    pub fn hresult(&self) -> Option<i32> {
        self.source
            .chain()
            .find_map(|e| e.downcast_ref::<windows::core::Error>().map(|e| e.code().0))
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.source)
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn valid_text(s: &str) -> bool {
    !s.is_empty() && !s.contains('\0') && s.len() <= 4096
}
fn valid_optional_text(s: &str) -> bool {
    !s.contains('\0') && s.len() <= 4096
}
fn timeout(d: Duration) -> Result<u32, Error> {
    if !d.subsec_nanos().is_multiple_of(1_000_000) {
        return Err(Error::invalid("timeout must use whole milliseconds"));
    }
    u32::try_from(d.as_millis())
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::invalid("timeout out of range"))
}
fn credentials(ids: &[CredentialDescriptor]) -> Result<(), Error> {
    if ids.len() > 128 || ids.iter().any(|c| c.id.is_empty() || c.id.len() > 4096) {
        return Err(Error::invalid("invalid credential list"));
    }
    Ok(())
}
fn validate_client_data(bytes: &[u8], rp: &str, create: bool) -> Result<(), Error> {
    if bytes.is_empty()
        || bytes.len() > 128 * 1024
        || rp.is_empty()
        || rp.len() > 253
        || rp.contains(['/', ':', '\0'])
    {
        return Err(Error::invalid("invalid client data size or RP ID"));
    }
    // Typed deserialization rejects duplicate security-relevant fields.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClientData {
        r#type: String,
        challenge: String,
        origin: String,
        #[serde(default)]
        cross_origin: bool,
        top_origin: Option<String>,
    }
    let data: ClientData =
        serde_json::from_slice(bytes).map_err(|_| Error::invalid("invalid clientDataJSON"))?;
    if data.r#type
        != if create {
            "webauthn.create"
        } else {
            "webauthn.get"
        }
    {
        return Err(Error::invalid("client data operation mismatch"));
    }
    let challenge = B64
        .decode(data.challenge)
        .map_err(|_| Error::invalid("invalid challenge encoding"))?;
    if challenge.is_empty() || challenge.len() > 1024 {
        return Err(Error::invalid("invalid challenge size"));
    }
    let origin = url::Url::parse(&data.origin).map_err(|_| Error::invalid("invalid origin"))?;
    let host = origin
        .host_str()
        .ok_or_else(|| Error::invalid("origin has no host"))?;
    if origin.origin().ascii_serialization() != data.origin
        || !origin.username().is_empty()
        || origin.password().is_some()
        || !(origin.scheme() == "https" || (origin.scheme() == "http" && host == "localhost"))
        || !(host == rp || host.ends_with(&format!(".{rp}")))
    {
        return Err(Error::invalid("origin does not match RP"));
    }
    if data.cross_origin && data.top_origin.as_deref().is_none_or(|s| s.is_empty()) {
        return Err(Error::invalid(
            "cross-origin client data requires topOrigin",
        ));
    }
    Ok(())
}

/// An operation validated and allocated without showing UI; execute at most once.
pub struct Operation {
    request: native::Request,
    cancel: Cancellation,
}
impl CreateRequest {
    /// Validate and own all data before any native authentication dialog opens.
    pub fn prepare(self) -> Result<Operation, Error> {
        validate_client_data(&self.client_data_json, &self.rp.id, true)?;
        if !valid_text(&self.rp.name)
            || !valid_optional_text(&self.user.name)
            || !valid_optional_text(&self.user.display_name)
            || self.user.id.is_empty()
            || self.user.id.len() > 64
            || self.algorithms.is_empty()
            || self.algorithms.len() > 64
            || self
                .options
                .cred_blob
                .as_ref()
                .is_some_and(|blob| blob.is_empty() || blob.len() > 256)
        {
            return Err(Error::invalid(
                "invalid RP, user, extension, or algorithm list",
            ));
        }
        credentials(&self.options.exclude_credentials)?;
        timeout(self.options.timeout)?;
        Operation::new(native::Request::Create(self))
    }
}
impl GetRequest {
    /// Validate and own all data before authentication UI opens.
    pub fn prepare(self) -> Result<Operation, Error> {
        validate_client_data(&self.client_data_json, &self.rp_id, false)?;
        credentials(&self.allow_credentials)?;
        timeout(self.timeout)?;
        Operation::new(native::Request::Get(self))
    }
}

#[derive(Default)]
struct CancelState {
    requested: bool,
    running: bool,
    finished: bool,
}
/// Cloneable cancellation handle. Native in-progress cancellation is best effort;
/// errors are returned to the caller and completion may win the race.
#[derive(Clone)]
pub struct Cancellation {
    id: GUID,
    state: Arc<Mutex<CancelState>>,
}
impl Cancellation {
    /// Mark pending work cancelled or ask Windows to cancel a running operation.
    /// This does not wait for the system dialog to close. A native error can mean
    /// Windows has not registered the operation yet or has already finished it.
    pub fn cancel(&self) -> Result<(), Error> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.requested = true;
        if state.running && !state.finished {
            // SAFETY: GUID belongs to this live operation and is stable for the call.
            unsafe { WebAuthNCancelCurrentOperation(&self.id) }
                .map_err(|e| Error::platform(e.into()))?;
        }
        Ok(())
    }
}
impl Operation {
    fn new(request: native::Request) -> Result<Self, Error> {
        // SAFETY: querying a cancellation ID does not open authentication UI.
        let id = unsafe { WebAuthNGetCancellationId() }.map_err(|e| Error::platform(e.into()))?;
        Ok(Self {
            request,
            cancel: Cancellation {
                id,
                state: Arc::default(),
            },
        })
    }
    /// Obtain cancellation before starting the blocking operation on a worker.
    pub fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }
    /// Execute once. Windows shows its native chooser owned by this HWND.
    /// The owner must remain alive. Must not run on a thread needed to service
    /// the application's UI. A successful create can persist a credential even
    /// if cancellation or application shutdown races with completion.
    pub fn execute(self, owner: HWND) -> Result<Credential, Error> {
        if owner.0.is_null() {
            return Err(Error::invalid("authentication requires an owner window"));
        }
        {
            let mut state = self.cancel.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.requested {
                return Err(Error {
                    kind: ErrorKind::Cancelled,
                    source: anyhow::anyhow!("operation cancelled before execution"),
                });
            }
            state.running = true;
        }
        let response = native::invoke(self.request, owner.0 as usize, self.cancel.id);
        self.cancel
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
        response.map_err(Error::platform)
    }
}

/// A successful native response; the RP must still cryptographically verify it.
#[derive(Debug)]
pub enum Credential {
    /// Newly created credential.
    Created(CreatedCredential),
    /// Assertion for an existing credential.
    Assertion(Assertion),
}
/// Credential creation output with exact client data and native attestation.
#[derive(Debug)]
pub struct CreatedCredential {
    /// Opaque credential ID.
    pub id: Vec<u8>,
    /// Exact caller-supplied clientDataJSON.
    pub client_data_json: Vec<u8>,
    /// CBOR attestation object.
    pub attestation_object: Vec<u8>,
    /// Authenticator data including the attested public key.
    pub authenticator_data: Vec<u8>,
    /// Whether Windows reports a discoverable credential; None if unreported.
    pub resident_key: Option<bool>,
    /// Whether the authenticator enabled CTAP `hmac-secret`; None if unreported.
    pub hmac_secret: Option<bool>,
    /// Native transport bitmask reported by Windows for the authenticator used.
    pub used_transport: u32,
}
/// Signed assertion output.
#[derive(Debug)]
pub struct Assertion {
    /// Credential ID selected by the authenticator.
    pub id: Vec<u8>,
    /// Exact caller-supplied clientDataJSON.
    pub client_data_json: Vec<u8>,
    /// Authenticator data that participates in the signature.
    pub authenticator_data: Vec<u8>,
    /// Authenticator signature.
    pub signature: Vec<u8>,
    /// RP-scoped user handle, when supplied by the authenticator.
    pub user_handle: Option<Vec<u8>>,
    /// Native transport bitmask reported by Windows for the authenticator used.
    pub used_transport: u32,
}
/// Query the platform authenticator without opening authentication UI.
/// This does not enumerate installed third-party passkey providers.
pub fn platform_authenticator_available() -> Result<bool, Error> {
    // SAFETY: native capability query has no borrowed pointer arguments.
    unsafe { WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable() }
        .map(|v| v.as_bool())
        .map_err(|e| Error::platform(e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn data() -> Vec<u8> {
        br#"{ "type":"webauthn.create", "challenge":"YWJj", "origin":"https://example.com", "crossOrigin":false }"#.to_vec()
    }
    #[test]
    fn binds_operation_origin_and_rp_before_ui() {
        assert!(validate_client_data(&data(), "example.com", true).is_ok());
        assert!(validate_client_data(&data(), "other.com", true).is_err());
        assert!(validate_client_data(&data(), "example.com", false).is_err());
        assert!(validate_client_data(br#"{"type":"webauthn.create","challenge":"YQ","origin":"https://example.com","origin":"https://evil.example"}"#,"example.com",true).is_err());
    }
    #[test]
    fn timeout_is_never_silently_clamped() {
        assert!(timeout(Duration::ZERO).is_err());
        assert!(timeout(Duration::from_nanos(1)).is_err());
        assert!(timeout(Duration::from_millis(u64::from(u32::MAX) + 1)).is_err());
        assert_eq!(timeout(Duration::from_millis(25)).unwrap(), 25);
    }
    #[test]
    fn preparing_preserves_exact_client_data_and_pre_cancel_avoids_ui() {
        let bytes = data();
        let op = CreateRequest {
            rp: RelyingParty {
                id: "example.com".into(),
                name: "Example".into(),
            },
            user: User {
                id: vec![1],
                name: "test".into(),
                display_name: "Test".into(),
            },
            client_data_json: bytes.clone(),
            algorithms: vec![-7],
            options: CreationOptions::default(),
        }
        .prepare()
        .unwrap();
        let native::Request::Create(request) = &op.request else {
            panic!("wrong request kind")
        };
        assert_eq!(request.client_data_json, bytes);
        op.cancellation().cancel().unwrap();
        assert_eq!(
            op.execute(HWND(std::ptr::dangling_mut()))
                .unwrap_err()
                .kind(),
            ErrorKind::Cancelled
        );
    }

    #[test]
    fn transport_normalization_and_credential_descriptor_bounds() {
        // Win11 (API v5+) preserves HYBRID | INTERNAL (0x30).
        assert_eq!(native::normalize_transports(0x30, 5), 0x30);
        // Win10 (API v3/v4) drops unsupported HYBRID while preserving INTERNAL (0x10).
        assert_eq!(native::normalize_transports(0x30, 4), 0x10);
        // Non-overlapping transport bits are preserved rather than widened to 0.
        assert_eq!(native::normalize_transports(0x20, 4), 0x20);
        assert_eq!(native::normalize_transports(0, 5), 0);

        assert!(
            credentials(&[CredentialDescriptor {
                id: vec![1, 2, 3],
                transports: 0x30,
            }])
            .is_ok()
        );
        assert!(
            credentials(&[CredentialDescriptor {
                id: Vec::new(),
                transports: 0,
            }])
            .is_err()
        );
    }
}
