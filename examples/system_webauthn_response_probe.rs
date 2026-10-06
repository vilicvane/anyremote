//! VM-only regression: feed synthetic responses through the actual Windows
//! WebAuthn channel decoder. No authenticator is invoked or credential stored.
#[path = "../src/passkey.rs"]
mod passkey;
#[path = "../src/rdpewa.rs"]
mod rdpewa;
use anyhow::{Result, ensure};
use anyremote_virtual_channel::{Pipe, Stop, session_id};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ciborium::Value as C;
use clap::Parser;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};
use windows::{Win32::UI::WindowsAndMessaging::*, core::w};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
}
fn integer(n: i64) -> C {
    C::Integer(n.into())
}
fn map(fields: Vec<(&str, C)>) -> C {
    C::Map(
        fields
            .into_iter()
            .map(|(k, v)| (C::Text(k.into()), v))
            .collect(),
    )
}
fn synthetic(create: bool, rsa: bool) -> Result<Value> {
    let mut auth = Sha256::digest(b"anyremote.test").to_vec();
    auth.push(if create { 0x45 } else { 5 });
    auth.extend(1u32.to_be_bytes());
    if create {
        auth.extend([0; 16]);
        auth.extend(3u16.to_be_bytes());
        auth.extend([1, 2, 3]);
        let key = if rsa {
            C::Map(vec![
                (integer(1), integer(3)),
                (integer(3), integer(-257)),
                (integer(-1), C::Bytes(vec![0x95; 256])),
                (integer(-2), C::Bytes(vec![1, 0, 1])),
            ])
        } else {
            let hex = |s: &str| {
                (0..s.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                    .collect()
            };
            C::Map(vec![
                (integer(1), integer(2)),
                (integer(3), integer(-7)),
                (integer(-1), integer(1)),
                (
                    integer(-2),
                    C::Bytes(hex(
                        "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
                    )),
                ),
                (
                    integer(-3),
                    C::Bytes(hex(
                        "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
                    )),
                ),
            ])
        };
        auth.extend(rdpewa::encode(&key)?);
        let attestation = rdpewa::encode(&map(vec![
            ("fmt", C::Text("none".into())),
            ("authData", C::Bytes(auth.clone())),
            ("attStmt", C::Map(vec![])),
        ]))?;
        Ok(
            json!({"rawId":B64.encode([1,2,3]),"response":{"authenticatorData":B64.encode(auth),
            "attestationObject":B64.encode(attestation)},"native":{"transports":16,"residentKey":true}}),
        )
    } else {
        let signature = if rsa {
            vec![0x52; 256]
        } else {
            vec![0x30, 6, 2, 1, 1, 2, 1, 1]
        };
        Ok(
            json!({"rawId":B64.encode([1,2,3]),"response":{"authenticatorData":B64.encode(auth),
            "signature":B64.encode(signature),"userHandle":B64.encode([4,5,6])},"native":{"transports":16}}),
        )
    }
}
fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "Dedicated VM only"
    );
    ensure!(
        unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0,
        "Prepared remote session required"
    );
    let args = Args::parse();
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("AnyRemote response regression"),
            WS_OVERLAPPED,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )?
    };
    let owner = window.0 as usize;
    let stop = Stop::new()?;
    // Owning the first pipe fails if an actual forwarding client is connected.
    let first = Pipe::create(session_id()?, true, stop.clone())?;
    let deadline = stop.clone();
    let watchdog = thread::spawn(move || {
        if !deadline.wait(30000) {
            deadline.signal();
        }
    });
    let audit: Arc<Mutex<Vec<Value>>> = Arc::default();
    let events = audit.clone();
    let shutdown = stop.clone();
    let responder = thread::spawn(move || -> Result<()> {
        let mut next = first;
        let mut jobs = vec![];
        while !shutdown.is_set() {
            if next.accept().is_err() {
                break;
            }
            let pipe = next;
            next = Pipe::create(session_id()?, false, shutdown.clone())?;
            let events = events.clone();
            jobs.push(thread::spawn(move || {
                while let Ok(bytes) = pipe.read_message() {
                    let result = (|| -> Result<Vec<u8>> {
                        let request = rdpewa::Request::parse(&bytes)?;
                        match request.command {
                            8 => Ok(rdpewa::result(0, &3u32.to_le_bytes())),
                            6 => Ok(rdpewa::result(0, &1u32.to_le_bytes())),
                            7 => Ok(rdpewa::result(0, &[])),
                            5 => {
                                let p = request.prepare()?;
                                let wnd = rdpewa::field(&request.value, "webAuthNPara")
                                    .and_then(|p| rdpewa::field(p, "wnd"))
                                    .and_then(C::as_integer)
                                    .and_then(|n| u64::try_from(n).ok());
                                // Never answer another process or a real RP.
                                ensure!(
                                    wnd == Some(owner as u64) && p.rp == "anyremote.test",
                                    "Unexpected test caller"
                                );
                                let create = p.kind == "create";
                                let rsa = if create {
                                    p.options["pubKeyCredParams"][0]["alg"] == -257
                                } else {
                                    p.client_data.windows(3).any(|s| s == b"rsa")
                                };
                                let response =
                                    rdpewa::auth_response(create, &synthetic(create, rsa)?)?;
                                events
                                    .lock()
                                    .unwrap()
                                    .push(json!({"kind":p.kind,"rsa":rsa,"bytes":response.len()}));
                                Ok(response)
                            }
                            _ => Ok(rdpewa::result(rdpewa::NOT_SUPPORTED, &[])),
                        }
                    })();
                    let response = result.unwrap_or_else(|e| {
                        events.lock().unwrap().push(json!({"error":e.to_string()}));
                        rdpewa::error(&e)
                    });
                    let count = response.len().div_ceil(1600);
                    for (i, chunk) in response.chunks(1600).enumerate() {
                        let mut pdu = (response.len() as u32).to_le_bytes().to_vec();
                        pdu.extend(
                            ((if i == 0 { 1u32 } else { 0 })
                                | (if i + 1 == count { 2 } else { 0 }))
                            .to_le_bytes(),
                        );
                        pdu.extend(chunk);
                        if pipe.write_message(&pdu).is_err() {
                            return;
                        }
                    }
                }
            }));
        }
        for j in jobs {
            let _ = j.join();
        }
        Ok(())
    });
    let tests = (|| -> Result<Vec<Value>> {
        let mut results = vec![];
        for rsa in [false, true] {
            for create in [true, false] {
                let data = serde_json::to_vec(
                    &json!({"type":if create{"webauthn.create"}else{"webauthn.get"},
                    "origin":"https://anyremote.test","challenge":if rsa{"rsa"}else{"ecc"}}),
                )?;
                let options = if create {
                    json!({"rp":{"id":"anyremote.test","name":"Response regression"},
                    "user":{"id":B64.encode([4,5,6]),"name":"synthetic","displayName":"synthetic"},
                    "pubKeyCredParams":[{"type":"public-key","alg":if rsa{-257}else{-7}}],
                    "authenticatorSelection":{"residentKey":"required","userVerification":"required"}})
                } else {
                    json!({"rpId":"anyremote.test","userVerification":"required","allowCredentials":[{"type":"public-key","id":B64.encode([1,2,3])}]})
                };
                let request = passkey::Prepared {
                    kind: if create { "create" } else { "get" }.into(),
                    options,
                    rp: "anyremote.test".into(),
                    origin: "https://anyremote.test".into(),
                    client_data: data.clone(),
                    timeout: 3000,
                    native: None,
                };
                match passkey::invoke(request, owner, passkey::cancellation_id()?) {
                    Ok(v) => {
                        let expected = synthetic(create, rsa)?;
                        ensure!(
                            v["response"]["authenticatorData"]
                                == expected["response"]["authenticatorData"],
                            "Authenticator data changed"
                        );
                        ensure!(
                            v["response"]["clientDataJSON"] == B64.encode(&data),
                            "Client data changed"
                        );
                        if create {
                            ensure!(v["native"]["residentKey"] == true, "Resident result lost");
                        } else {
                            ensure!(
                                v["response"]["signature"] == expected["response"]["signature"],
                                "Signature changed"
                            );
                        }
                        results.push(json!({"create":create,"rsa":rsa,"passed":true}));
                    }
                    Err(e) => results.push(
                        json!({"create":create,"rsa":rsa,"passed":false,"error":format!("{e:#}")}),
                    ),
                }
            }
        }
        Ok(results)
    })();
    stop.signal();
    let _ = responder.join();
    let _ = watchdog.join();
    unsafe {
        DestroyWindow(window)?;
    }
    let results = tests?;
    let passed = results.iter().all(|r| r["passed"] == true);
    let result = json!({"passed":passed,"native_windows_decoder":true,"synthetic_only":true,
        "results":results,"responses":*audit.lock().unwrap()});
    std::fs::write(args.out, serde_json::to_vec_pretty(&result)?)?;
    println!("{result}");
    ensure!(passed, "Native Windows response regression failed");
    Ok(())
}
