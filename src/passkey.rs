//! WebAuthn request forwarding. Credential private keys remain in the local
//! authenticator. This module never lists, exports or logs stored credentials.
#![allow(dead_code)]
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use windows::{
    Win32::{Foundation::HWND, Networking::WindowsWebServices::*},
    core::{GUID, PCWSTR, w},
};

pub const MAX_MESSAGE: usize = 256 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub kind: String,
    pub id: i32,
    #[serde(default)]
    pub options: Option<Value>,
}
pub fn read<T: serde::de::DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(
        (1..=MAX_MESSAGE).contains(&len),
        "Invalid Passkey message length"
    );
    let mut bytes = vec![0; len];
    r.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub fn write(w: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_MESSAGE, "Passkey response too large");
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}
pub fn error(id: i32, name: &str, message: &str) -> Value {
    json!({"id":id,"error":{"name":name,"message":message}})
}
fn wide(s: &str) -> Result<Vec<u16>> {
    ensure!(
        !s.contains('\0') && s.len() <= 4096,
        "Invalid WebAuthn string"
    );
    Ok(s.encode_utf16().chain(Some(0)).collect())
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("Missing WebAuthn {key}"))
}
fn bytes(v: &Value, key: &str, min: usize, max: usize) -> Result<Vec<u8>> {
    let value = B64.decode(text(v, key)?)?;
    ensure!(
        (min..=max).contains(&value.len()),
        "Invalid WebAuthn {key} length"
    );
    Ok(value)
}
fn uv(value: Option<&str>) -> Result<u32> {
    Ok(match value.unwrap_or("preferred") {
        "required" => 1,
        "preferred" => 2,
        "discouraged" => 3,
        _ => anyhow::bail!("Invalid user verification requirement"),
    })
}

pub struct Prepared {
    pub kind: String,
    pub options: Value,
    pub rp: String,
    pub origin: String,
    pub client_data: Vec<u8>,
    pub timeout: u32,
    pub native: Option<NativeOptions>,
}
pub struct NativeOptions {
    pub attachment: u32,
    pub verification: u32,
    pub attestation: u32,
    pub enterprise_attestation: u32,
    pub cred_protect: Option<u32>,
}
impl Prepared {
    pub fn new(request: &Request) -> Result<Self> {
        ensure!(
            matches!(request.kind.as_str(), "create" | "get"),
            "Unknown Passkey operation"
        );
        let options = request
            .options
            .clone()
            .context("Missing WebAuthn options")?;
        let rp = if request.kind == "create" {
            text(&options["rp"], "id")?
        } else {
            text(&options, "rpId")?
        }
        .to_owned();
        ensure!(
            !rp.is_empty() && rp.len() <= 253 && !rp.contains(['/', ':', '\0']),
            "Invalid RP ID"
        );
        let remote = &options["extensions"]["remoteDesktopClientOverride"];
        let origin = text(remote, "origin")?.to_owned();
        let url = url::Url::parse(&origin)?;
        ensure!(
            url.origin().ascii_serialization() == origin
                && url.username().is_empty()
                && url.password().is_none(),
            "Invalid WebAuthn origin"
        );
        let host = url.host_str().context("Origin has no host")?;
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && host == "localhost"),
            "Insecure WebAuthn origin"
        );
        // Chromium already validates public suffixes and RP association before
        // dispatch. Independently prevent changing the RP across this boundary.
        ensure!(
            host == rp || host.ends_with(&format!(".{rp}")),
            "RP ID does not match the requesting origin"
        );
        let same = remote["sameOriginWithAncestors"]
            .as_bool()
            .context("Missing ancestor-origin status")?;
        // This proxy JSON does not preserve topOrigin. Never invent it for a
        // cross-origin iframe; reject until that metadata is available.
        ensure!(same, "Cross-origin iframe WebAuthn is not supported yet");
        let _ = bytes(&options, "challenge", 16, 1024)?;
        if let Some(ext) = options["extensions"].as_object() {
            for (key, val) in ext {
                ensure!(
                    matches!(key.as_str(), "remoteDesktopClientOverride" | "credProps")
                        || val == &Value::Bool(false)
                        || val.is_null(),
                    "Unsupported WebAuthn extension: {key}"
                );
            }
        }
        let timeout = options["timeout"]
            .as_u64()
            .unwrap_or(60000)
            .clamp(1000, 120000) as u32;
        let client_data = serde_json::to_vec(
            &json!({"type":if request.kind=="create"{"webauthn.create"}else{"webauthn.get"},"challenge":text(&options,"challenge")?,"origin":origin,"crossOrigin":false}),
        )?;
        Ok(Self {
            kind: request.kind.clone(),
            options,
            rp,
            origin,
            client_data,
            timeout,
            native: None,
        })
    }
}

struct CredentialList {
    _ids: Vec<Vec<u8>>,
    credentials: Vec<WEBAUTHN_CREDENTIAL>,
}
impl CredentialList {
    fn new(options: &Value, key: &str) -> Result<Self> {
        let empty = vec![];
        let values = options
            .get(key)
            .map(|v| v.as_array().context("Credential list must be an array"))
            .transpose()?
            .unwrap_or(&empty);
        ensure!(values.len() <= 128, "Too many credential IDs");
        let mut ids = vec![];
        for v in values {
            ensure!(text(v, "type")? == "public-key", "Unknown credential type");
            ids.push(bytes(v, "id", 1, 4096)?);
        }
        let credentials = ids
            .iter_mut()
            .map(|id| WEBAUTHN_CREDENTIAL {
                dwVersion: 1,
                cbId: id.len() as u32,
                pbId: id.as_mut_ptr(),
                pwszCredentialType: w!("public-key"),
            })
            .collect();
        Ok(Self {
            _ids: ids,
            credentials,
        })
    }
    fn ffi(&mut self) -> WEBAUTHN_CREDENTIALS {
        WEBAUTHN_CREDENTIALS {
            cCredentials: self.credentials.len() as u32,
            pCredentials: if self.credentials.is_empty() {
                std::ptr::null_mut()
            } else {
                self.credentials.as_mut_ptr()
            },
        }
    }
}
unsafe fn copy(ptr: *const u8, len: u32) -> Result<Vec<u8>> {
    ensure!(
        len as usize <= MAX_MESSAGE,
        "Oversized authenticator response"
    );
    if len == 0 {
        return Ok(vec![]);
    }
    ensure!(!ptr.is_null(), "Missing authenticator data");
    Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec())
}
struct Attestation(*mut WEBAUTHN_CREDENTIAL_ATTESTATION);
impl Drop for Attestation {
    fn drop(&mut self) {
        unsafe {
            WebAuthNFreeCredentialAttestation(Some(self.0));
        }
    }
}
struct Assertion(*mut WEBAUTHN_ASSERTION);
impl Drop for Assertion {
    fn drop(&mut self) {
        unsafe {
            WebAuthNFreeAssertion(self.0);
        }
    }
}
fn public_key(auth: &[u8]) -> Result<(i64, Option<Vec<u8>>)> {
    use ciborium::value::Value as C;
    ensure!(
        auth.len() >= 55 && auth[32] & 0x40 != 0,
        "Missing attested credential data"
    );
    let key_offset = 55 + u16::from_be_bytes([auth[53], auth[54]]) as usize;
    ensure!(
        key_offset < auth.len(),
        "Invalid attested credential length"
    );
    let key: C = ciborium::from_reader(&auth[key_offset..])?;
    let C::Map(map) = key else {
        anyhow::bail!("Invalid COSE key")
    };
    let field = |n: i64| {
        map.iter().find_map(|(k, v)| {
            if k.as_integer().is_some_and(|k| i128::from(k) == n as i128) {
                Some(v)
            } else {
                None
            }
        })
    };
    let alg = i64::try_from(
        field(3)
            .and_then(C::as_integer)
            .context("Missing key algorithm")?,
    )?;
    let public = match alg {
        -7 => {
            let x = field(-2).and_then(C::as_bytes).context("Missing EC x")?;
            let y = field(-3).and_then(C::as_bytes).context("Missing EC y")?;
            ensure!(x.len() == 32 && y.len() == 32, "Invalid EC key length");
            let mut der = vec![
                0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
                0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
            ];
            der.extend(x);
            der.extend(y);
            Some(der)
        }
        -8 => {
            let x = field(-2)
                .and_then(C::as_bytes)
                .context("Missing Ed25519 key")?;
            ensure!(x.len() == 32, "Unsupported EdDSA curve");
            let mut der = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0,
            ];
            der.extend(x);
            Some(der)
        }
        _ => None,
    };
    Ok((alg, public))
}
pub fn available() -> Result<bool> {
    Ok(unsafe { WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable()? }.as_bool())
}
/// Record the authenticator's execution context, without enumerating credentials.
/// A client running inside RDP may itself redirect this API to another device.
pub fn session_route() -> Value {
    use windows::Win32::System::{RemoteDesktop::*, Threading::GetCurrentProcessId};
    use windows::core::PWSTR;
    unsafe {
        let mut session = 0;
        if let Err(e) = ProcessIdToSessionId(GetCurrentProcessId(), &mut session) {
            return json!({"error":format!("0x{:08X}", e.code().0 as u32)});
        }
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        let result = WTSQuerySessionInformationW(
            None,
            session,
            WTSClientProtocolType,
            &mut buffer,
            &mut bytes,
        );
        let protocol = if result.is_ok() && bytes >= 2 && !buffer.is_null() {
            Some(buffer.as_ptr().read_unaligned())
        } else {
            None
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.as_ptr().cast());
        }
        json!({"session":session,"console":WTSGetActiveConsoleSessionId(),"protocol":protocol})
    }
}
pub fn cancellation_id() -> Result<GUID> {
    Ok(unsafe { WebAuthNGetCancellationId()? })
}
pub fn cancel(id: &GUID) {
    unsafe {
        let _ = WebAuthNCancelCurrentOperation(id);
    }
}
/// No forced authenticator attachment: Windows presents its installed providers,
/// platform authenticator, security keys and other supported choices.
pub fn invoke(mut request: Prepared, hwnd: usize, cancellation: GUID) -> Result<Value> {
    ensure!(
        unsafe { WebAuthNGetApiVersionNumber() } >= 2,
        "WebAuthn cancellation API unavailable"
    );
    let rp = wide(&request.rp)?;
    let data = WEBAUTHN_CLIENT_DATA {
        dwVersion: 1,
        cbClientDataJSON: request.client_data.len() as u32,
        pbClientDataJSON: request.client_data.as_mut_ptr(),
        pwszHashAlgId: w!("SHA-256"),
    };
    let mut cancellation = cancellation;
    let options = &request.options;
    let mut extensions = json!({});
    let hwnd = HWND(hwnd as _);
    let response = unsafe {
        if request.kind == "create" {
            let rp_name = wide(options["rp"]["name"].as_str().unwrap_or(&request.rp))?;
            let mut user_id = bytes(&options["user"], "id", 1, 64)?;
            let name = wide(text(&options["user"], "name")?)?;
            let display = wide(text(&options["user"], "displayName")?)?;
            let rp_info = WEBAUTHN_RP_ENTITY_INFORMATION {
                dwVersion: 1,
                pwszId: PCWSTR(rp.as_ptr()),
                pwszName: PCWSTR(rp_name.as_ptr()),
                ..Default::default()
            };
            let user = WEBAUTHN_USER_ENTITY_INFORMATION {
                dwVersion: 1,
                cbId: user_id.len() as u32,
                pbId: user_id.as_mut_ptr(),
                pwszName: PCWSTR(name.as_ptr()),
                pwszDisplayName: PCWSTR(display.as_ptr()),
                ..Default::default()
            };
            let params = options["pubKeyCredParams"]
                .as_array()
                .context("Missing credential algorithms")?;
            ensure!(
                !params.is_empty() && params.len() <= 64,
                "Invalid algorithm count"
            );
            let mut algorithms = vec![];
            for p in params {
                ensure!(text(p, "type")? == "public-key", "Unknown credential type");
                algorithms.push(WEBAUTHN_COSE_CREDENTIAL_PARAMETER {
                    dwVersion: 1,
                    pwszCredentialType: w!("public-key"),
                    lAlg: i32::try_from(p["alg"].as_i64().context("Invalid algorithm")?)?,
                });
            }
            let params = WEBAUTHN_COSE_CREDENTIAL_PARAMETERS {
                cCredentialParameters: algorithms.len() as u32,
                pCredentialParameters: algorithms.as_mut_ptr(),
            };
            let selection = &options["authenticatorSelection"];
            let attachment = match selection["authenticatorAttachment"].as_str() {
                None => 0,
                Some("platform") => 1,
                Some("cross-platform") => 2,
                _ => anyhow::bail!("Unknown authenticator attachment"),
            };
            let resident = selection["residentKey"].as_str().unwrap_or(
                if selection["requireResidentKey"] == true {
                    "required"
                } else {
                    "discouraged"
                },
            );
            ensure!(
                matches!(resident, "required" | "preferred" | "discouraged"),
                "Unknown resident key requirement"
            );
            let attestation = match options["attestation"].as_str().unwrap_or("none") {
                "none" => 1,
                "indirect" => 2,
                "direct" => 3,
                _ => anyhow::bail!("Unsupported attestation request"),
            };
            let mut exclude = CredentialList::new(options, "excludeCredentials")?;
            let mut protection = WEBAUTHN_CRED_PROTECT_EXTENSION_IN {
                dwCredProtect: request
                    .native
                    .as_ref()
                    .and_then(|n| n.cred_protect)
                    .unwrap_or(1),
                // Preserve the CTAP policy request. The remote Windows caller
                // still checks its original enforcement policy on the reply.
                bRequireCredProtect: false.into(),
            };
            let mut native_extensions = Vec::new();
            if request
                .native
                .as_ref()
                .is_some_and(|n| n.cred_protect.is_some())
            {
                native_extensions.push(WEBAUTHN_EXTENSION {
                    pwszExtensionIdentifier: WEBAUTHN_EXTENSIONS_IDENTIFIER_CRED_PROTECT,
                    cbExtension: std::mem::size_of_val(&protection) as u32,
                    pvExtension: (&mut protection as *mut WEBAUTHN_CRED_PROTECT_EXTENSION_IN)
                        .cast(),
                });
            }
            let opts = WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS {
                dwVersion: 4,
                dwTimeoutMilliseconds: request.timeout,
                CredentialList: exclude.ffi(),
                Extensions: WEBAUTHN_EXTENSIONS {
                    cExtensions: native_extensions.len() as u32,
                    pExtensions: if native_extensions.is_empty() {
                        std::ptr::null_mut()
                    } else {
                        native_extensions.as_mut_ptr()
                    },
                },
                dwAuthenticatorAttachment: request
                    .native
                    .as_ref()
                    .map_or(attachment, |n| n.attachment),
                bRequireResidentKey: (resident == "required").into(),
                bPreferResidentKey: (resident == "preferred").into(),
                dwUserVerificationRequirement: request
                    .native
                    .as_ref()
                    .map(|n| n.verification)
                    .unwrap_or(uv(selection["userVerification"].as_str())?),
                dwAttestationConveyancePreference: request
                    .native
                    .as_ref()
                    .map_or(attestation, |n| n.attestation),
                dwEnterpriseAttestation: request
                    .native
                    .as_ref()
                    .map_or(0, |n| n.enterprise_attestation),
                pCancellationId: &mut cancellation,
                ..Default::default()
            };
            // Version 4 enables preferred discoverable credentials; API 3 provides it.
            ensure!(
                WebAuthNGetApiVersionNumber() >= 3,
                "Discoverable credential options unavailable"
            );
            let result = Attestation(WebAuthNAuthenticatorMakeCredential(
                hwnd,
                &rp_info,
                &user,
                &params,
                &data,
                Some(&opts),
            )?);
            let result = &*result.0;
            let id = B64.encode(copy(result.pbCredentialId, result.cbCredentialId)?);
            let auth = copy(result.pbAuthenticatorData, result.cbAuthenticatorData)?;
            let (algorithm, public) = public_key(&auth)?;
            if options["extensions"]["credProps"] == true && result.dwVersion >= 4 {
                extensions = json!({"credProps":{"rk":result.bResidentKey.as_bool()}});
            }
            json!({"id":id,"rawId":id,"type":"public-key","response":{"clientDataJSON":B64.encode(&request.client_data),"attestationObject":B64.encode(copy(result.pbAttestationObject,result.cbAttestationObject)?),"authenticatorData":B64.encode(auth),"publicKeyAlgorithm":algorithm,"publicKey":public.map(|v|B64.encode(v)),"transports":[]},"clientExtensionResults":extensions,"native":{"transports":if result.dwVersion>=2{result.dwUsedTransport}else{0},"residentKey":result.dwVersion>=4&&result.bResidentKey.as_bool()}})
        } else {
            let mut allow = CredentialList::new(options, "allowCredentials")?;
            let opts = WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS {
                dwVersion: 3,
                dwTimeoutMilliseconds: request.timeout,
                CredentialList: allow.ffi(),
                dwAuthenticatorAttachment: request.native.as_ref().map_or(0, |n| n.attachment),
                dwUserVerificationRequirement: request
                    .native
                    .as_ref()
                    .map(|n| n.verification)
                    .unwrap_or(uv(options["userVerification"].as_str())?),
                pCancellationId: &mut cancellation,
                ..Default::default()
            };
            let result = Assertion(WebAuthNAuthenticatorGetAssertion(
                hwnd,
                PCWSTR(rp.as_ptr()),
                &data,
                Some(&opts),
            )?);
            let result = &*result.0;
            let id = B64.encode(copy(result.Credential.pbId, result.Credential.cbId)?);
            let user = if result.cbUserId == 0 {
                Value::Null
            } else {
                Value::String(B64.encode(copy(result.pbUserId, result.cbUserId)?))
            };
            json!({"id":id,"rawId":id,"type":"public-key","response":{"clientDataJSON":B64.encode(&request.client_data),"authenticatorData":B64.encode(copy(result.pbAuthenticatorData,result.cbAuthenticatorData)?),"signature":B64.encode(copy(result.pbSignature,result.cbSignature)?),"userHandle":user},"clientExtensionResults":extensions,"native":{"transports":if result.dwVersion>=4{result.dwUsedTransport}else{0}}})
        }
    };
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Request {
        Request {
            kind: "get".into(),
            id: 1,
            options: Some(
                json!({"rpId":"example.com","challenge":B64.encode([7;32]),"extensions":{"remoteDesktopClientOverride":{"origin":"https://login.example.com","sameOriginWithAncestors":true}}}),
            ),
        }
    }
    #[test]
    fn binds_origin_rp_challenge_and_operation() {
        let r = request();
        let p = Prepared::new(&r).unwrap();
        let data: Value = serde_json::from_slice(&p.client_data).unwrap();
        assert_eq!(data["origin"], "https://login.example.com");
        assert_eq!(data["type"], "webauthn.get");
        assert_eq!(data["challenge"], r.options.unwrap()["challenge"]);
    }
    #[test]
    fn rejects_cross_origin_unsupported_extensions_and_rp_substitution() {
        let mut r = request();
        r.options.as_mut().unwrap()["rpId"] = json!("evil.com");
        assert!(Prepared::new(&r).is_err());
        r = request();
        r.options.as_mut().unwrap()["extensions"]["remoteDesktopClientOverride"]["sameOriginWithAncestors"] =
            json!(false);
        assert!(Prepared::new(&r).is_err());
        r = request();
        r.options.as_mut().unwrap()["extensions"]["prf"] = json!({});
        assert!(Prepared::new(&r).is_err());
    }
    #[test]
    fn framing_bounds_allocation_and_preserves_requests() {
        let r = request();
        let mut bytes = vec![];
        write(&mut bytes, &r).unwrap();
        let received: Request = read(&mut &bytes[..]).unwrap();
        assert_eq!(received.options, r.options);
        assert!(read::<Request>(&mut &(u32::MAX.to_le_bytes())[..]).is_err());
    }
}
