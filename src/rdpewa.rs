//! MS-RDPEWA preserves the caller's exact clientDataJSON and CTAP data hash.
//! Unsupported extensions fail explicitly before an authenticator is invoked.
#![allow(dead_code)]
use crate::passkey::{NativeOptions, Prepared};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use ciborium::Value as C;
use serde_json::{Value as J, json};
use sha2::{Digest, Sha256};
use std::io::Cursor;
pub const MAX_PACKET: usize = 128 * 1024;
pub const NOT_SUPPORTED: u32 = 0x80090029;
pub const CANCELLED: u32 = 0x80090036;
pub fn decode(bytes: &[u8]) -> Result<C> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_PACKET,
        "Invalid WebAuthn packet length"
    );
    let mut cursor = Cursor::new(bytes);
    let value: C = ciborium::de::from_reader_with_recursion_limit(&mut cursor, 32)?;
    ensure!(
        cursor.position() == bytes.len() as u64,
        "Trailing CBOR data"
    );
    fn unique(v: &C) -> Result<()> {
        match v {
            C::Map(m) => {
                ensure!(m.len() <= 128, "Too many CBOR map fields");
                for (i, (k, v)) in m.iter().enumerate() {
                    ensure!(!m[..i].iter().any(|(p, _)| p == k), "Duplicate CBOR key");
                    unique(v)?;
                }
            }
            C::Array(a) => {
                ensure!(a.len() <= 1024, "Too many CBOR array items");
                for v in a {
                    unique(v)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    unique(&value)?;
    Ok(value)
}
pub fn encode(v: &C) -> Result<Vec<u8>> {
    let mut b = vec![];
    ciborium::into_writer(v, &mut b)?;
    ensure!(b.len() <= MAX_PACKET, "Oversized CBOR response");
    Ok(b)
}
pub fn field<'a>(v: &'a C, k: &str) -> Option<&'a C> {
    v.as_map()?
        .iter()
        .find(|(key, _)| key.as_text() == Some(k))
        .map(|(_, v)| v)
}
fn num_field(v: &C, k: i64) -> Option<&C> {
    v.as_map()?
        .iter()
        .find(|(key, _)| key.as_integer().is_some_and(|x| i128::from(x) == k as i128))
        .map(|(_, v)| v)
}
fn uint(v: Option<&C>, default: u32) -> Result<u32> {
    match v {
        None | Some(C::Null) => Ok(default),
        Some(v) => Ok(u32::try_from(v.as_integer().context("Expected integer")?)?),
    }
}
fn flag(v: Option<&C>) -> Result<bool> {
    match v {
        None | Some(C::Null) => Ok(false),
        Some(C::Bool(b)) => Ok(*b),
        _ => anyhow::bail!("Expected boolean"),
    }
}
fn blob(v: Option<&C>) -> Result<&[u8]> {
    Ok(v.and_then(C::as_bytes).context("Missing byte string")?)
}
fn text(v: Option<&C>) -> Result<&str> {
    v.and_then(C::as_text).context("Missing text")
}
fn json_value(v: &C) -> Result<J> {
    Ok(match v {
        C::Null => J::Null,
        C::Bool(b) => json!(b),
        C::Text(s) => json!(s),
        C::Bytes(b) => json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)),
        C::Integer(i) => json!(i64::try_from(*i)?),
        C::Array(a) => J::Array(a.iter().map(json_value).collect::<Result<_>>()?),
        C::Map(m) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in m {
                obj.insert(
                    k.as_text().context("Expected text map key")?.to_owned(),
                    json_value(v)?,
                );
            }
            J::Object(obj)
        }
        _ => anyhow::bail!("Unsupported CBOR value"),
    })
}
#[derive(Debug)]
pub struct Request {
    pub command: u32,
    pub cancellation: Option<[u8; 16]>,
    pub value: C,
}
impl Request {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let value = decode(bytes)?;
        let command = uint(field(&value, "command"), 0)?;
        ensure!(
            [5, 6, 7, 8, 9, 12].contains(&command),
            "Unsupported WebAuthn command"
        );
        let raw = if command == 7 {
            field(&value, "request")
        } else {
            field(&value, "webAuthNPara").and_then(|p| field(p, "cancellationId"))
        };
        let cancellation = match raw {
            None | Some(C::Null) => None,
            Some(raw) => Some(
                blob(Some(raw))?
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Invalid cancellation ID"))?,
            ),
        };
        if command == 7 {
            ensure!(cancellation.is_some(), "Missing cancellation ID");
        }
        Ok(Self {
            command,
            cancellation,
            value,
        })
    }
    pub fn prepare(&self) -> Result<Prepared> {
        ensure!(self.command == 5, "Not an authentication command");
        let raw = blob(field(&self.value, "request"))?;
        ensure!(
            raw.len() > 1 && [1, 2].contains(&raw[0]),
            "Unsupported CTAP command"
        );
        let create = raw[0] == 1;
        let ctap = decode(&raw[1..])?;
        let client_data = blob(field(&self.value, "clientDataJSON"))?.to_vec();
        ensure!(client_data.len() <= 65536, "Oversized client data");
        let expected = blob(num_field(&ctap, if create { 1 } else { 2 }))?;
        ensure!(
            expected == Sha256::digest(&client_data).as_slice(),
            "Client data hash mismatch"
        );
        let data: J = serde_json::from_slice(&client_data)?;
        let kind = if create { "create" } else { "get" };
        ensure!(
            data["type"].as_str()
                == Some(if create {
                    "webauthn.create"
                } else {
                    "webauthn.get"
                }),
            "Client data operation mismatch"
        );
        let origin = data["origin"]
            .as_str()
            .context("Missing client origin")?
            .to_owned();
        let rp = if create {
            text(num_field(&ctap, 2).and_then(|v| field(v, "id")))?
        } else {
            text(num_field(&ctap, 1))?
        }
        .to_owned();
        ensure!(
            !rp.is_empty() && rp.len() <= 253 && !rp.contains(['\0', '/', ':']),
            "Invalid RP ID"
        );
        let para = field(&self.value, "webAuthNPara").context("Missing Windows options")?;
        let attachment = uint(field(para, "attachment"), 0)?;
        let verification = uint(field(para, "userVerification"), 0)?;
        let attestation = uint(field(para, "attestationPreference"), 0)?;
        let enterprise_attestation = uint(field(para, "enterpriseAttestation"), 0)?;
        ensure!(
            attachment <= 3 && verification <= 3 && attestation <= 3 && enterprise_attestation <= 2,
            "Invalid Windows options"
        );
        for key in ["largeBlobSupport", "credLargeBlobOperation"] {
            ensure!(uint(field(para, key), 0)? == 0, "Unsupported {key}");
        }
        ensure!(
            !flag(field(&self.value, "thirdPartyPayment"))?,
            "Payment authentication is not implemented"
        );
        let mut cred_protect = None;
        if let Some(ext) = num_field(&ctap, if create { 6 } else { 4 }) {
            let fields = ext.as_map().context("Expected extension map")?;
            for (key, val) in fields {
                if create && key.as_text() == Some("credProtect") {
                    let policy = uint(Some(val), 0)?;
                    ensure!(
                        (1..=3).contains(&policy),
                        "Invalid credential protection policy"
                    );
                    cred_protect = Some(policy);
                    continue;
                }
                ensure!(
                    matches!(val, C::Bool(false) | C::Null),
                    "Unsupported CTAP extension: {}",
                    key.as_text().unwrap_or("unknown")
                );
            }
        }
        let mut options = json!({});
        if create {
            options["rp"] = json_value(num_field(&ctap, 2).context("Missing RP")?)?;
            options["user"] = json_value(num_field(&ctap, 3).context("Missing user")?)?;
            options["pubKeyCredParams"] =
                json_value(num_field(&ctap, 4).context("Missing algorithms")?)?;
            options["excludeCredentials"] = num_field(&ctap, 5)
                .map(json_value)
                .transpose()?
                .unwrap_or(json!([]));
            let ctap_rk = num_field(&ctap, 7).and_then(|o| field(o, "rk"));
            let required = if field(para, "requireResident").is_some() {
                flag(field(para, "requireResident"))?
            } else {
                flag(ctap_rk)?
            };
            // Windows sets requireResident=true for a preferred resident CTAP
            // attempt too. Its native bPreferResidentKey explicitly overrides
            // bRequireResidentKey; choosing required first strengthens policy.
            let preferred = flag(field(para, "preferResident"))?;
            options["authenticatorSelection"] = json!({"residentKey":if preferred{"preferred"}else if required{"required"}else{"discouraged"}});
        } else {
            options["rpId"] = json!(rp);
            options["allowCredentials"] = num_field(&ctap, 3)
                .map(json_value)
                .transpose()?
                .unwrap_or(json!([]));
            if let Some(up) = num_field(&ctap, 5).and_then(|v| field(v, "up")) {
                ensure!(flag(Some(up))?, "Silent assertions are not implemented");
            }
        }
        let timeout = uint(field(&self.value, "timeout"), 60000)?;
        let timeout = if timeout == 0 {
            60000
        } else {
            timeout.min(120000)
        };
        Ok(Prepared {
            kind: kind.into(),
            options,
            rp,
            origin,
            client_data,
            timeout,
            native: Some(NativeOptions {
                attachment,
                verification,
                attestation,
                enterprise_attestation,
                cred_protect,
            }),
        })
    }
}
pub fn result(hresult: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = hresult.to_le_bytes().to_vec();
    b.extend_from_slice(payload);
    b
}
pub fn error(e: &anyhow::Error) -> Vec<u8> {
    let code = e
        .chain()
        .find_map(|e| e.downcast_ref::<windows::core::Error>())
        .map(|e| e.code().0 as u32)
        .unwrap_or(NOT_SUPPORTED);
    result(code, &[])
}
fn ci(n: i64) -> C {
    C::Integer(n.into())
}
fn cm(entries: Vec<(&str, C)>) -> C {
    C::Map(
        entries
            .into_iter()
            .map(|(k, v)| (C::Text(k.into()), v))
            .collect(),
    )
}
fn response_blob(v: &J, key: &str) -> Result<Vec<u8>> {
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(v[key].as_str().context("Missing native response bytes")?)?)
}
pub fn auth_response(create: bool, value: &J) -> Result<Vec<u8>> {
    let response = &value["response"];
    let auth = response_blob(response, "authenticatorData")?;
    ensure!(auth.len() >= 37, "Invalid authenticator data");
    let inner = if create {
        let attestation = decode(&response_blob(response, "attestationObject")?)?;
        C::Map(vec![
            (
                ci(1),
                field(&attestation, "fmt")
                    .context("Missing attestation format")?
                    .clone(),
            ),
            (
                ci(2),
                field(&attestation, "authData")
                    .context("Missing attestation data")?
                    .clone(),
            ),
            (
                ci(3),
                field(&attestation, "attStmt")
                    .context("Missing attestation statement")?
                    .clone(),
            ),
        ])
    } else {
        let mut fields = vec![
            (
                ci(1),
                cm(vec![
                    ("id", C::Bytes(response_blob(value, "rawId")?)),
                    ("type", C::Text("public-key".into())),
                ]),
            ),
            (ci(2), C::Bytes(auth.clone())),
            (ci(3), C::Bytes(response_blob(response, "signature")?)),
        ];
        if response["userHandle"].is_string() {
            fields.push((
                ci(4),
                cm(vec![(
                    "id",
                    C::Bytes(response_blob(response, "userHandle")?),
                )]),
            ));
        }
        C::Map(fields)
    };
    let mut ctap = vec![0];
    ctap.extend(encode(&inner)?);
    let transports = value["native"]["transports"].as_u64().unwrap_or(0) as i64;
    let provider = if transports & 1 != 0 {
        "Hid"
    } else if transports & 2 != 0 {
        "Nfc"
    } else if transports & 4 != 0 {
        "Ble"
    } else {
        "Platform"
    };
    // The wire examples in MS-RDPEWA 4.4.1.2 / 4.4.2.2 use lowercase
    // status/response and nest authenticator metadata under deviceInfo.
    // The summary table's capitalization is not the Windows wire format.
    let mut device = vec![
        ("maxMsgSize", ci(MAX_PACKET as i64)),
        ("providerType", C::Text(provider.into())),
        ("providerName", C::Text("AnyRemote Host".into())),
        ("uvStatus", ci(if auth[32] & 4 != 0 { 1 } else { 3 })),
        ("transports", ci(transports)),
    ];
    if create {
        ensure!(auth.len() >= 53, "Missing AAGUID");
        device.push(("aaGuid", C::Bytes(auth[37..53].to_vec())));
        device.push((
            "residentKey",
            C::Bool(value["native"]["residentKey"] == true),
        ));
    }
    Ok(result(
        0,
        &encode(&cm(vec![
            ("deviceInfo", cm(device)),
            ("status", ci(0)),
            ("response", C::Bytes(ctap)),
        ]))?,
    ))
}
pub fn pack(bytes: &[u8]) -> String {
    B64.encode(bytes)
}
pub fn unpack(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len() <= MAX_PACKET.div_ceil(3) * 4,
        "Oversized relay packet"
    );
    let b = B64.decode(text)?;
    ensure!(b.len() <= MAX_PACKET, "Oversized relay packet");
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn get_request(data: &[u8]) -> C {
        let ctap = C::Map(vec![
            (ci(1), C::Text("example.com".into())),
            (ci(2), C::Bytes(Sha256::digest(data).to_vec())),
        ]);
        let mut request = vec![2];
        request.extend(encode(&ctap).unwrap());
        cm(vec![
            ("command", ci(5)),
            ("request", C::Bytes(request)),
            ("clientDataJSON", C::Bytes(data.to_vec())),
            (
                "webAuthNPara",
                cm(vec![
                    ("attachment", ci(0)),
                    ("userVerification", ci(1)),
                    ("cancellationId", C::Bytes(vec![1; 16])),
                ]),
            ),
        ])
    }
    #[test]
    fn preserves_exact_client_data_including_cross_origin_and_whitespace() {
        let data=br#"{ "type": "webauthn.get", "origin":"https://example.com", "challenge":"test", "crossOrigin":true,"topOrigin":"https://parent.example" }"#;
        let value = get_request(data);
        let request = Request::parse(&encode(&value).unwrap()).unwrap();
        let prepared = request.prepare().unwrap();
        assert_eq!(prepared.client_data, data);
        assert_eq!(prepared.native.unwrap().verification, 1);
        assert_eq!(request.cancellation, Some([1; 16]));
    }
    #[test]
    fn refuses_changed_signed_data_duplicate_keys_and_trailing_bytes() {
        let data = br#"{"type":"webauthn.get","origin":"https://example.com","challenge":"test"}"#;
        let mut value = get_request(data);
        if let C::Map(m) = &mut value {
            m.iter_mut()
                .find(|(k, _)| k.as_text() == Some("clientDataJSON"))
                .unwrap()
                .1 = C::Bytes(b"{}".to_vec());
        }
        assert!(
            Request::parse(&encode(&value).unwrap())
                .unwrap()
                .prepare()
                .is_err()
        );
        assert!(
            decode(&encode(&cm(vec![("command", ci(6)), ("command", ci(8))])).unwrap()).is_err()
        );
        let mut trailing = encode(&cm(vec![("command", ci(6))])).unwrap();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        assert!(
            Request::parse(
                &encode(&cm(vec![
                    ("command", ci(7)),
                    ("request", C::Bytes(vec![1; 15]))
                ]))
                .unwrap()
            )
            .is_err()
        );
    }
    #[test]
    fn returns_original_assertion_bytes_in_the_native_ctap_envelope() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as U;
        let mut auth = vec![0x51; 37];
        auth[32] = 5;
        let value = json!({"rawId":U.encode([7,8,9]),"response":{"authenticatorData":U.encode(&auth),"signature":U.encode([1,2,3,4]),"userHandle":U.encode([9,8])},"native":{"transports":1}});
        let wire = auth_response(false, &value).unwrap();
        assert_eq!(&wire[..4], &0u32.to_le_bytes());
        let outer = decode(&wire[4..]).unwrap();
        let inner = blob(field(&outer, "response")).unwrap();
        assert_eq!(inner[0], 0);
        let ctap = decode(&inner[1..]).unwrap();
        assert_eq!(blob(num_field(&ctap, 2)).unwrap(), auth);
        assert_eq!(blob(num_field(&ctap, 3)).unwrap(), [1, 2, 3, 4]);
        let device = field(&outer, "deviceInfo").unwrap();
        assert_eq!(uint(field(device, "uvStatus"), 0).unwrap(), 1);
        assert_eq!(outer.as_map().unwrap().len(), 3);
        assert_eq!(uint(field(&outer, "status"), 999).unwrap(), 0);
    }
    #[test]
    fn registration_preserves_resident_preference_and_credential_protection() {
        let data =
            br#"{"type":"webauthn.create","origin":"https://example.com","challenge":"test"}"#;
        let ctap = C::Map(vec![
            (ci(1), C::Bytes(Sha256::digest(data).to_vec())),
            (
                ci(2),
                cm(vec![
                    ("id", C::Text("example.com".into())),
                    ("name", C::Text("Example".into())),
                ]),
            ),
            (
                ci(3),
                cm(vec![
                    ("id", C::Bytes(vec![1, 2, 3])),
                    ("name", C::Text("User".into())),
                    ("displayName", C::Text("User".into())),
                ]),
            ),
            (
                ci(4),
                C::Array(vec![cm(vec![
                    ("type", C::Text("public-key".into())),
                    ("alg", ci(-7)),
                ])]),
            ),
            (ci(6), cm(vec![("credProtect", ci(2))])),
            (ci(7), cm(vec![("rk", C::Bool(true))])),
        ]);
        let mut raw = vec![1];
        raw.extend(encode(&ctap).unwrap());
        for (required, preferred, expected) in [
            (Some(false), true, "preferred"),
            // Real Windows/Edge preferred request: both native flags are true.
            (Some(true), true, "preferred"),
            (Some(true), false, "required"),
            (Some(false), false, "discouraged"),
            (None, true, "preferred"),
            (None, false, "required"),
        ] {
            let mut para = vec![("preferResident", C::Bool(preferred))];
            if let Some(required) = required {
                para.push(("requireResident", C::Bool(required)));
            }
            let value = cm(vec![
                ("command", ci(5)),
                ("request", C::Bytes(raw.clone())),
                ("clientDataJSON", C::Bytes(data.to_vec())),
                ("webAuthNPara", cm(para)),
            ]);
            let prepared = Request::parse(&encode(&value).unwrap())
                .unwrap()
                .prepare()
                .unwrap();
            assert_eq!(
                prepared.options["authenticatorSelection"]["residentKey"],
                expected
            );
            assert_eq!(prepared.native.unwrap().cred_protect, Some(2));
            assert_eq!(prepared.client_data, data);
        }
    }
    #[test]
    fn creation_response_keeps_attestation_bytes_and_resident_result() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as U;
        let mut auth = vec![0u8; 55];
        auth[32] = 0x45;
        auth[37..53].copy_from_slice(&[7; 16]);
        let attestation = encode(&cm(vec![
            ("fmt", C::Text("none".into())),
            ("authData", C::Bytes(auth.clone())),
            ("attStmt", C::Map(vec![])),
        ]))
        .unwrap();
        let response = json!({"response":{"authenticatorData":U.encode(&auth),"attestationObject":U.encode(&attestation)},"native":{"residentKey":true,"transports":16}});
        let wire = auth_response(true, &response).unwrap();
        let outer = decode(&wire[4..]).unwrap();
        let packet = blob(field(&outer, "response")).unwrap();
        let ctap = decode(&packet[1..]).unwrap();
        assert_eq!(blob(num_field(&ctap, 2)).unwrap(), auth);
        let device = field(&outer, "deviceInfo").unwrap();
        assert_eq!(blob(field(device, "aaGuid")).unwrap(), [7; 16]);
        assert!(flag(field(device, "residentKey")).unwrap());
        assert_eq!(outer.as_map().unwrap().len(), 3);
    }
}
