use crate::{
    Assertion, CreateRequest, CreatedCredential, Credential, CredentialDescriptor, GetRequest,
    ResidentKey,
};
use anyhow::{Result, ensure};
use windows::{
    Win32::{Foundation::HWND, Networking::WindowsWebServices::*},
    core::{BOOL, GUID, PCWSTR, w},
};

pub enum Request {
    Create(CreateRequest),
    Get(GetRequest),
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn client_data(bytes: &mut [u8]) -> WEBAUTHN_CLIENT_DATA {
    WEBAUTHN_CLIENT_DATA {
        dwVersion: 1,
        cbClientDataJSON: bytes.len() as u32,
        pbClientDataJSON: bytes.as_mut_ptr(),
        pwszHashAlgId: w!("SHA-256"),
    }
}

pub(crate) fn normalize_transports(transports: u32, api_version: u32) -> u32 {
    let mask = if api_version >= 5 {
        WEBAUTHN_CTAP_TRANSPORT_FLAGS_MASK
    } else {
        0x1F
    };
    if transports != 0 && (transports & mask) != 0 {
        transports & mask
    } else {
        transports
    }
}

fn credentials_ex(
    descriptors: &mut [CredentialDescriptor],
    api_version: u32,
) -> Vec<WEBAUTHN_CREDENTIAL_EX> {
    descriptors
        .iter_mut()
        .map(|cred| WEBAUTHN_CREDENTIAL_EX {
            dwVersion: WEBAUTHN_CREDENTIAL_EX_CURRENT_VERSION,
            cbId: cred.id.len() as u32,
            pbId: cred.id.as_mut_ptr(),
            pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
            dwTransports: normalize_transports(cred.transports, api_version),
        })
        .collect()
}

// SAFETY contract: ptr/len must refer to a buffer belonging to a live Windows
// WebAuthn result. Bounds are checked here, but pointer validity is the caller's duty.
unsafe fn copy(ptr: *const u8, len: u32) -> Result<Vec<u8>> {
    ensure!(len <= 256 * 1024, "oversized authenticator response");
    if len == 0 {
        return Ok(Vec::new());
    }
    ensure!(!ptr.is_null(), "missing authenticator response");
    // SAFETY: caller holds the native result owner and supplies its buffer/length.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec())
}

// SAFETY contract: `extensions` must come from a live `WEBAUTHN_CREDENTIAL_ATTESTATION`
// whose pointer/count remain valid for this read.
unsafe fn read_hmac_secret_extension(extensions: &WEBAUTHN_EXTENSIONS) -> Option<bool> {
    if extensions.cExtensions == 0 || extensions.pExtensions.is_null() {
        return None;
    }
    // SAFETY: bounded slice over the native extensions array owned by the attestation.
    let list = unsafe {
        std::slice::from_raw_parts(extensions.pExtensions, extensions.cExtensions as usize)
    };
    for ext in list {
        if ext.pwszExtensionIdentifier.is_null()
            || ext.pvExtension.is_null()
            || (ext.cbExtension as usize) < size_of::<BOOL>()
        {
            continue;
        }
        // SAFETY: Windows populates NUL-terminated UTF-16 extension identifiers.
        let id = unsafe { ext.pwszExtensionIdentifier.to_string() }.ok()?;
        if id == "hmac-secret" {
            // SAFETY: cbExtension >= size_of::<BOOL>() and pvExtension is non-null.
            let flag = unsafe { ext.pvExtension.cast::<BOOL>().read_unaligned() };
            return Some(flag.as_bool());
        }
    }
    None
}

struct AttestationOwner(*mut WEBAUTHN_CREDENTIAL_ATTESTATION);
impl Drop for AttestationOwner {
    fn drop(&mut self) {
        // SAFETY: this pointer was returned by MakeCredential and is freed once.
        unsafe { WebAuthNFreeCredentialAttestation(Some(self.0)) };
    }
}
struct AssertionOwner(*mut WEBAUTHN_ASSERTION);
impl Drop for AssertionOwner {
    fn drop(&mut self) {
        // SAFETY: this pointer was returned by GetAssertion and is freed once.
        unsafe { WebAuthNFreeAssertion(self.0) };
    }
}

pub fn invoke(request: Request, owner: usize, mut cancellation: GUID) -> Result<Credential> {
    // SAFETY: the API only queries a process-independent capability version.
    let api_version = unsafe { WebAuthNGetApiVersionNumber() };
    ensure!(api_version >= 3, "WebAuthn API version 3 is required");
    let hwnd = HWND(owner as *mut _);
    match request {
        Request::Create(mut request) => {
            let rp_id = wide(&request.rp.id);
            let rp_name = wide(&request.rp.name);
            let user_name = wide(&request.user.name);
            let display_name = wide(&request.user.display_name);
            let rp = WEBAUTHN_RP_ENTITY_INFORMATION {
                dwVersion: 1,
                pwszId: PCWSTR(rp_id.as_ptr()),
                pwszName: PCWSTR(rp_name.as_ptr()),
                ..Default::default()
            };
            let user = WEBAUTHN_USER_ENTITY_INFORMATION {
                dwVersion: 1,
                cbId: request.user.id.len() as u32,
                pbId: request.user.id.as_mut_ptr(),
                pwszName: PCWSTR(user_name.as_ptr()),
                pwszDisplayName: PCWSTR(display_name.as_ptr()),
                ..Default::default()
            };
            let mut algorithms: Vec<_> = request
                .algorithms
                .iter()
                .map(|alg| WEBAUTHN_COSE_CREDENTIAL_PARAMETER {
                    dwVersion: 1,
                    pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
                    lAlg: *alg,
                })
                .collect();
            let params = WEBAUTHN_COSE_CREDENTIAL_PARAMETERS {
                cCredentialParameters: algorithms.len() as u32,
                pCredentialParameters: algorithms.as_mut_ptr(),
            };
            let mut excluded_entries =
                credentials_ex(&mut request.options.exclude_credentials, api_version);
            let mut excluded_ptrs: Vec<*mut WEBAUTHN_CREDENTIAL_EX> = excluded_entries
                .iter_mut()
                .map(|entry| entry as *mut WEBAUTHN_CREDENTIAL_EX)
                .collect();
            let mut excluded_list = WEBAUTHN_CREDENTIAL_LIST {
                cCredentials: excluded_ptrs.len() as u32,
                ppCredentials: if excluded_ptrs.is_empty() {
                    std::ptr::null_mut()
                } else {
                    excluded_ptrs.as_mut_ptr()
                },
            };

            let mut protection = WEBAUTHN_CRED_PROTECT_EXTENSION_IN {
                dwCredProtect: request
                    .options
                    .credential_protection
                    .map_or(1, |policy| policy.value()),
                bRequireCredProtect: false.into(),
            };
            let mut hmac_secret_in = BOOL::from(true);
            let mut min_pin_length_in = BOOL::from(true);
            let mut cred_blob_in =
                request
                    .options
                    .cred_blob
                    .as_mut()
                    .map(|blob| WEBAUTHN_CRED_BLOB_EXTENSION {
                        cbCredBlob: blob.len() as u32,
                        pbCredBlob: blob.as_mut_ptr(),
                    });
            let mut extensions = Vec::new();
            if request.options.credential_protection.is_some() {
                extensions.push(WEBAUTHN_EXTENSION {
                    pwszExtensionIdentifier: WEBAUTHN_EXTENSIONS_IDENTIFIER_CRED_PROTECT,
                    cbExtension: size_of::<WEBAUTHN_CRED_PROTECT_EXTENSION_IN>() as u32,
                    pvExtension: (&mut protection as *mut WEBAUTHN_CRED_PROTECT_EXTENSION_IN)
                        .cast(),
                });
            }
            if request.options.hmac_secret {
                extensions.push(WEBAUTHN_EXTENSION {
                    pwszExtensionIdentifier: WEBAUTHN_EXTENSIONS_IDENTIFIER_HMAC_SECRET,
                    cbExtension: size_of::<BOOL>() as u32,
                    pvExtension: (&mut hmac_secret_in as *mut BOOL).cast(),
                });
            }
            if request.options.min_pin_length {
                extensions.push(WEBAUTHN_EXTENSION {
                    pwszExtensionIdentifier: WEBAUTHN_EXTENSIONS_IDENTIFIER_MIN_PIN_LENGTH,
                    cbExtension: size_of::<BOOL>() as u32,
                    pvExtension: (&mut min_pin_length_in as *mut BOOL).cast(),
                });
            }
            if let Some(blob_ext) = cred_blob_in.as_mut() {
                extensions.push(WEBAUTHN_EXTENSION {
                    pwszExtensionIdentifier: WEBAUTHN_EXTENSIONS_IDENTIFIER_CRED_BLOB,
                    cbExtension: size_of::<WEBAUTHN_CRED_BLOB_EXTENSION>() as u32,
                    pvExtension: (blob_ext as *mut WEBAUTHN_CRED_BLOB_EXTENSION).cast(),
                });
            }

            let data = client_data(&mut request.client_data_json);
            let options = WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS {
                dwVersion: WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4,
                dwTimeoutMilliseconds: request.options.timeout.as_millis() as u32,
                Extensions: WEBAUTHN_EXTENSIONS {
                    cExtensions: extensions.len() as u32,
                    pExtensions: if extensions.is_empty() {
                        std::ptr::null_mut()
                    } else {
                        extensions.as_mut_ptr()
                    },
                },
                dwAuthenticatorAttachment: request.options.attachment.value(),
                bRequireResidentKey: matches!(request.options.resident_key, ResidentKey::Required)
                    .into(),
                bPreferResidentKey: matches!(request.options.resident_key, ResidentKey::Preferred)
                    .into(),
                dwUserVerificationRequirement: request.options.user_verification.value(),
                dwAttestationConveyancePreference: request.options.attestation.value(),
                pCancellationId: &mut cancellation,
                pExcludeCredentialList: if excluded_ptrs.is_empty() {
                    std::ptr::null_mut()
                } else {
                    &mut excluded_list
                },
                ..Default::default()
            };
            // SAFETY: every nested pointer references an owned buffer above that
            // stays live and stationary for this synchronous native call.
            let result = AttestationOwner(unsafe {
                WebAuthNAuthenticatorMakeCredential(
                    hwnd,
                    &rp,
                    &user,
                    &params,
                    &data,
                    Some(&options),
                )
            }?);
            ensure!(!result.0.is_null(), "missing credential attestation");
            // SAFETY: result owns the valid API allocation until all bytes are copied.
            let credential = unsafe {
                let native = &*result.0;
                CreatedCredential {
                    id: copy(native.pbCredentialId, native.cbCredentialId)?,
                    client_data_json: request.client_data_json,
                    attestation_object: copy(
                        native.pbAttestationObject,
                        native.cbAttestationObject,
                    )?,
                    authenticator_data: copy(
                        native.pbAuthenticatorData,
                        native.cbAuthenticatorData,
                    )?,
                    resident_key: if native.dwVersion >= 4 {
                        Some(native.bResidentKey.as_bool())
                    } else {
                        None
                    },
                    hmac_secret: read_hmac_secret_extension(&native.Extensions),
                    used_transport: native.dwUsedTransport,
                }
            };
            Ok(Credential::Created(credential))
        }
        Request::Get(mut request) => {
            let rp_id = wide(&request.rp_id);
            let mut allowed_entries = credentials_ex(&mut request.allow_credentials, api_version);
            let mut allowed_ptrs: Vec<*mut WEBAUTHN_CREDENTIAL_EX> = allowed_entries
                .iter_mut()
                .map(|entry| entry as *mut WEBAUTHN_CREDENTIAL_EX)
                .collect();
            let mut allowed_list = WEBAUTHN_CREDENTIAL_LIST {
                cCredentials: allowed_ptrs.len() as u32,
                ppCredentials: if allowed_ptrs.is_empty() {
                    std::ptr::null_mut()
                } else {
                    allowed_ptrs.as_mut_ptr()
                },
            };
            let data = client_data(&mut request.client_data_json);
            let options = WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS {
                dwVersion: WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_4,
                dwTimeoutMilliseconds: request.timeout.as_millis() as u32,
                dwAuthenticatorAttachment: request.attachment.value(),
                dwUserVerificationRequirement: request.user_verification.value(),
                pCancellationId: &mut cancellation,
                pAllowCredentialList: if allowed_ptrs.is_empty() {
                    std::ptr::null_mut()
                } else {
                    &mut allowed_list
                },
                ..Default::default()
            };
            // SAFETY: all nested buffers and cancellation GUID remain live for the call.
            let result = AssertionOwner(unsafe {
                WebAuthNAuthenticatorGetAssertion(
                    hwnd,
                    PCWSTR(rp_id.as_ptr()),
                    &data,
                    Some(&options),
                )
            }?);
            ensure!(!result.0.is_null(), "missing assertion");
            // SAFETY: result owns the native structure and every copied buffer.
            let assertion = unsafe {
                let native = &*result.0;
                Assertion {
                    id: copy(native.Credential.pbId, native.Credential.cbId)?,
                    client_data_json: request.client_data_json,
                    authenticator_data: copy(
                        native.pbAuthenticatorData,
                        native.cbAuthenticatorData,
                    )?,
                    signature: copy(native.pbSignature, native.cbSignature)?,
                    user_handle: if native.cbUserId == 0 {
                        None
                    } else {
                        Some(copy(native.pbUserId, native.cbUserId)?)
                    },
                    used_transport: if native.dwVersion >= 2 {
                        native.dwUsedTransport
                    } else {
                        0
                    },
                }
            };
            Ok(Credential::Assertion(assertion))
        }
    }
}
