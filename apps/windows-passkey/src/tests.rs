use super::*;
use crate::cbor::{Value as V, decode, encode};
use sha2::{Digest, Sha256};

fn map(fields: Vec<(&str, V)>) -> V {
    V::Map(
        fields
            .into_iter()
            .map(|(k, v)| (V::Text(k.into()), v))
            .collect(),
    )
}
fn numbers(fields: Vec<(i128, V)>) -> V {
    V::Map(
        fields
            .into_iter()
            .map(|(k, v)| (V::Integer(k), v))
            .collect(),
    )
}
fn set(map: &mut V, key: &str, value: V) {
    let V::Map(fields) = map else { panic!("map") };
    let key = V::Text(key.into());
    if let Some((_, old)) = fields.iter_mut().find(|(k, _)| k == &key) {
        *old = value
    } else {
        fields.push((key, value))
    }
}
fn data(create: bool) -> Vec<u8> {
    format!(r#"{{ "type":"webauthn.{}", "challenge":"YWJj", "origin":"http://localhost:8443", "crossOrigin":false, "opaque-extension":{{"future":17}} }}"#,if create{"create"}else{"get"}).into_bytes()
}
fn packet(bytes: &[u8], create: bool) -> V {
    let hash = V::Bytes(Sha256::digest(bytes).to_vec());
    let ctap = if create {
        numbers(vec![
            (1, hash),
            (
                2,
                map(vec![
                    ("id", V::Text("localhost".into())),
                    ("name", V::Text("Local fixture".into())),
                ]),
            ),
            (
                3,
                map(vec![
                    ("id", V::Bytes(vec![1])),
                    ("name", V::Text("fixture".into())),
                    ("displayName", V::Text("Fixture".into())),
                ]),
            ),
            (
                4,
                V::Array(vec![map(vec![
                    ("type", V::Text("public-key".into())),
                    ("alg", V::Integer(-7)),
                ])]),
            ),
        ])
    } else {
        numbers(vec![(1, V::Text("localhost".into())), (2, hash)])
    };
    let mut raw = vec![if create { 1 } else { 2 }];
    raw.extend(encode(&ctap));
    map(vec![
        ("command", V::Integer(5)),
        ("request", V::Bytes(raw)),
        ("clientDataJSON", V::Bytes(bytes.into())),
        (
            "webAuthNPara",
            map(vec![
                ("userVerification", V::Integer(1)),
                ("cancellationId", V::Bytes(vec![7; 16])),
                ("wnd", V::Integer(0x1_0000_1234)),
            ]),
        ),
    ])
}
fn parsed(v: &V) -> Prepared {
    match Request::parse(&encode(v)).unwrap() {
        Request::Authenticate(p) => *p,
        _ => panic!("auth"),
    }
}
fn rejected(v: &V, expected: Reject) {
    assert!(matches!(Request::parse(&encode(v)),Err(e) if e==expected));
}
fn policy() -> Policy {
    Policy::new(vec![OriginRule {
        origin: "http://localhost:8443".into(),
        rp_id: "localhost".into(),
        allow_http_localhost: true,
    }])
    .unwrap()
}
fn ctap_change(packet: &mut V, change: impl FnOnce(&mut V)) {
    let original = packet.required("request").unwrap().bytes().unwrap();
    let mut raw = vec![original[0]];
    let mut value = decode(&original[1..]).unwrap();
    change(&mut value);
    raw.extend(encode(&value));
    set(packet, "request", V::Bytes(raw));
}

#[test]
fn exact_client_data_hash_and_consent_survive_without_an_authenticator() {
    for create in [false, true] {
        let bytes = data(create);
        let packet = packet(&bytes, create);
        let wire = encode(&packet);
        let prepared = parsed(&packet);
        assert_eq!(prepared.client_data_json(), bytes);
        assert_eq!(
            prepared.summary().client_data_sha256,
            <[u8; 32]>::from(Sha256::digest(&bytes))
        );
        assert_eq!(
            prepared.summary().request_sha256,
            <[u8; 32]>::from(Sha256::digest(&wire))
        );
        assert_eq!(prepared.cancellation_id(), Some([7; 16]));
        assert_eq!(prepared.caller_window(), Some(0x1_0000_1234));
        let digest = prepared.summary().request_sha256;
        let authorized = prepared
            .authorize(
                &policy(),
                Consent::AllowOnce {
                    request_sha256: digest,
                },
            )
            .unwrap();
        #[cfg(windows)]
        match authorized.into_native() {
            NativeRequest::Create(native) => {
                assert_eq!(native.client_data_json, bytes);
                assert_eq!(native.algorithms, vec![-7]);
            }
            NativeRequest::Get(native) => assert_eq!(native.client_data_json, bytes),
        }
    }
}

#[test]
fn no_remote_origin_or_digest_can_create_local_consent() {
    let request = packet(&data(false), false);
    assert!(policy().permits(&parsed(&request)));
    assert!(!Policy::new(Vec::new()).unwrap().permits(&parsed(&request)));
    let foreign_port = String::from_utf8(data(false))
        .unwrap()
        .replace(":8443", ":8444");
    let foreign_request = parsed(&packet(foreign_port.as_bytes(), false));
    assert!(!policy().permits(&foreign_request));
    let foreign_hash = foreign_request.summary().request_sha256;
    assert!(matches!(
        foreign_request.authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: foreign_hash
            }
        ),
        Err(Reject::Denied)
    ));
    assert!(matches!(
        parsed(&request).authorize(&policy(), Consent::Reject),
        Err(Reject::Cancelled)
    ));
    assert!(matches!(
        parsed(&request).authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: [0; 32]
            }
        ),
        Err(Reject::Denied)
    ));
    let p = parsed(&request);
    let digest = p.summary().request_sha256;
    assert!(matches!(
        p.authorize(
            &Policy::new(Vec::new()).unwrap(),
            Consent::AllowOnce {
                request_sha256: digest
            }
        ),
        Err(Reject::Denied)
    ));
    let mut changed = request.clone();
    set(&mut changed, "timeout", V::Integer(20));
    assert!(matches!(
        parsed(&changed).authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: digest
            }
        ),
        Err(Reject::Denied)
    ));
}

#[test]
fn local_origin_rules_reject_suffixes_public_suffixes_embedding_and_normalization() {
    for (origin, rp) in [
        ("https://com", "com"),
        ("https://co.uk", "co.uk"),
        ("https://github.io", "github.io"),
        ("https://a.example.com", "example.com"),
        ("https://example.com/", "example.com"),
        ("https://example.com:443", "example.com"),
        ("https://user@example.com", "example.com"),
        ("https://127.0.0.1", "127.0.0.1"),
        ("https://example.com.", "example.com."),
        ("https://example..com", "example..com"),
        ("https://-example.com", "-example.com"),
        ("https://example_.com", "example_.com"),
        ("http://localhost:8443", "localhost"),
    ] {
        assert!(
            Policy::new(vec![OriginRule {
                origin: origin.into(),
                rp_id: rp.into(),
                allow_http_localhost: false
            }])
            .is_err(),
            "{origin} {rp}"
        );
    }
    assert!(
        Policy::new(vec![OriginRule {
            origin: "https://login.example.com".into(),
            rp_id: "login.example.com".into(),
            allow_http_localhost: false
        }])
        .is_ok()
    );
    for extra in [
        r#", "crossOrigin":true"#,
        r#", "topOrigin":"https://parent.example""#,
    ] {
        let data = format!(
            r#"{{"type":"webauthn.get","origin":"http://localhost:8443","challenge":"YWJj"{extra}}}"#
        );
        rejected(&packet(data.as_bytes(), false), Reject::Unsupported);
    }
}

#[test]
fn client_data_tampering_duplicate_security_fields_and_invalid_challenge_reject() {
    let mut value = packet(&data(false), false);
    set(&mut value, "clientDataJSON", V::Bytes(b"{}".to_vec()));
    rejected(&value, Reject::Invalid);
    for data in [
        r#"{"type":"webauthn.get","origin":"http://localhost:8443","origin":"https://evil.example","challenge":"YWJj"}"#,
        r#"{"type":"webauthn.get","origin":"http://localhost:8443","challenge":"YQ=="}"#,
        r#"{"type":"webauthn.create","origin":"http://localhost:8443","challenge":"YWJj"}"#,
    ] {
        rejected(&packet(data.as_bytes(), false), Reject::Invalid);
    }
}

#[test]
fn unsupported_fields_options_flags_and_extensions_are_not_silently_dropped() {
    for key in ["version", "future", "rpId", "hmacSecretSaltValues"] {
        let mut value = packet(&data(false), false);
        set(&mut value, key, V::Integer(1));
        rejected(&value, Reject::Unsupported);
    }
    for flags in [0x20000, 0x40000, 0x100000, 0x800000, 0x4000000, 0x10000000] {
        let mut value = packet(&data(false), false);
        set(&mut value, "flags", V::Integer(flags));
        rejected(&value, Reject::Unsupported);
    }
    for extension in ["prf", "hmac-secret", "credProtect", "largeBlob", "unknown"] {
        let mut value = packet(&data(false), false);
        ctap_change(&mut value, |ctap| {
            let V::Map(m) = ctap else { unreachable!() };
            m.push((V::Integer(4), map(vec![(extension, V::Bool(false))])));
        });
        rejected(&value, Reject::Unsupported);
    }
    for (key, value) in [
        ("enterpriseAttestation", V::Integer(1)),
        ("largeBlobSupport", V::Integer(1)),
        ("transportHint", V::Text("usb".into())),
        ("userVerification", V::Integer(0)),
        ("attestationPreference", V::Integer(0)),
    ] {
        let mut outer = packet(&data(false), false);
        let mut options = outer.required("webAuthNPara").unwrap().clone();
        set(&mut options, key, value);
        set(&mut outer, "webAuthNPara", options);
        rejected(&outer, Reject::Unsupported);
    }
}

#[test]
fn valid_resident_preference_is_preserved_and_transport_constraints_reject() {
    let mut value = packet(&data(true), true);
    let mut options = value.required("webAuthNPara").unwrap().clone();
    set(&mut options, "requireResident", V::Bool(true));
    set(&mut options, "preferResident", V::Bool(true));
    set(&mut value, "webAuthNPara", options);
    let p = parsed(&value);
    let hash = p.summary().request_sha256;
    #[cfg(windows)]
    match p
        .authorize(
            &policy(),
            Consent::AllowOnce {
                request_sha256: hash,
            },
        )
        .unwrap()
        .into_native()
    {
        NativeRequest::Create(p) => assert!(matches!(
            p.options.resident_key,
            anyremote_windows_webauthn::ResidentKey::Preferred
        )),
        _ => panic!("create"),
    }
    let mut value = packet(&data(false), false);
    ctap_change(&mut value, |ctap| {
        let V::Map(m) = ctap else { unreachable!() };
        m.push((
            V::Integer(3),
            V::Array(vec![map(vec![
                ("type", V::Text("public-key".into())),
                ("id", V::Bytes(vec![1])),
                ("transports", V::Integer(1)),
            ])]),
        ));
    });
    rejected(&value, Reject::Unsupported);
}

#[test]
fn capability_cancel_and_refusal_are_complete_legal_native_responses() {
    assert!(matches!(
        Request::parse(&encode(&map(vec![("command", V::Integer(8))]))).unwrap(),
        Request::ApiVersion
    ));
    assert!(matches!(
        Request::parse(&encode(&map(vec![("command", V::Integer(6))]))).unwrap(),
        Request::PlatformAvailable
    ));
    let cancel = map(vec![
        ("command", V::Integer(7)),
        ("request", V::Bytes(vec![7; 16])),
    ]);
    assert!(
        matches!(Request::parse(&encode(&cancel)).unwrap(),Request::Cancel{cancellation} if cancellation==[7;16])
    );
    assert_eq!(capability_response(3), vec![0, 0, 0, 0, 3, 0, 0, 0]);
    assert_eq!(
        failure_response(Reject::Cancelled),
        0x8009_0036u32.to_le_bytes()
    );
    for command in [0, 9, 12, 999] {
        rejected(
            &map(vec![("command", V::Integer(command))]),
            Reject::Unsupported,
        );
    }
    for length in [0, 15, 17] {
        rejected(
            &map(vec![
                ("command", V::Integer(7)),
                ("request", V::Bytes(vec![1; length])),
            ]),
            Reject::Invalid,
        );
    }
    rejected(
        &map(vec![
            ("command", V::Integer(8)),
            ("request", V::Bytes(vec![])),
        ]),
        Reject::Unsupported,
    );
}

#[test]
fn all_truncations_duplicates_trailing_and_oversize_reject_before_authentication() {
    let wire = encode(&packet(&data(false), false));
    for end in 0..wire.len() {
        assert!(Request::parse(&wire[..end]).is_err(), "{end}");
    }
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(Request::parse(&trailing).is_err());
    assert!(Request::parse(&vec![0; MAX_PACKET + 1]).is_err());
    for bytes in [
        vec![0x5b, 255, 255, 255, 255, 255, 255, 255, 255],
        vec![0x9b, 255, 255, 255, 255, 255, 255, 255, 255],
        vec![0xa2, 0x61, b'x', 0, 0x61, b'x', 1],
        vec![0xa2, 0, 0, 0x18, 0, 1],
    ] {
        assert!(decode(&bytes).is_err());
    }
    let mut deep = vec![0x81; 18];
    deep.push(0);
    assert!(decode(&deep).is_err());
    for bytes in [vec![0x9f, 0xff], vec![0xc0, 0], vec![0xf9, 0, 0]] {
        assert_eq!(decode(&bytes), Err(Reject::Unsupported));
    }
}
