//! Calls the system WebAuthn API directly: no browser, extension, injection,
//! credential creation or credential enumeration. The explicit get probe must
//! only be used with the client's unattended authentication guard enabled.
#[path = "../src/passkey.rs"]
mod passkey;
use anyhow::Result;
use clap::Parser;
use serde_json::json;
use std::{path::PathBuf, time::Instant};
use windows::{
    Win32::{
        Networking::WindowsWebServices::{
            WebAuthNGetApiVersionNumber, WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable,
        },
        System::{RemoteDesktop::*, Threading::GetCurrentProcessId},
        UI::WindowsAndMessaging::{GetForegroundWindow, GetSystemMetrics, SM_REMOTESESSION},
    },
    core::{PSTR, PWSTR, s},
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    /// Also ask WTS to open the documented WebAuthN dynamic virtual channel.
    /// No authentication payload is sent to it.
    #[arg(long)]
    open_channel: bool,
    /// Exercise a synthetic assertion. The Host client must deny authentication.
    #[arg(long)]
    exercise_get: bool,
    /// Exercise a synthetic registration. The Host must deny authentication.
    #[arg(long)]
    exercise_create: bool,
}
fn main() -> Result<()> {
    let args = Args::parse();
    let start = Instant::now();
    let owner = unsafe { GetForegroundWindow() }.0 as usize;
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
    }
    let mut buffer = PWSTR::null();
    let mut length = 0;
    let protocol = match unsafe {
        WTSQuerySessionInformationW(
            None,
            session,
            WTSClientProtocolType,
            &mut buffer,
            &mut length,
        )
    } {
        Ok(()) => {
            let value = if length >= 2 && !buffer.is_null() {
                Some(unsafe { buffer.as_ptr().read_unaligned() })
            } else {
                None
            };
            unsafe { WTSFreeMemory(buffer.as_ptr().cast()) };
            json!({"ok":true,"value":value,"bytes":length})
        }
        Err(e) => json!({"ok":false,"hresult":format!("0x{:08X}",e.code().0 as u32)}),
    };
    let version = unsafe { WebAuthNGetApiVersionNumber() };
    let result = unsafe { WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable() };
    let capability = match result {
        Ok(v) => json!({"ok":true,"available":v.as_bool()}),
        Err(e) => json!({"ok":false,"hresult":format!("0x{:08X}",e.code().0 as u32)}),
    };
    let channel = if args.open_channel {
        let name = s!("WebAuthN_Channel");
        match unsafe {
            WTSVirtualChannelOpenEx(
                session,
                PSTR(name.as_ptr() as _),
                WTS_CHANNEL_OPTION_DYNAMIC,
            )
        } {
            Ok(h) => {
                unsafe {
                    WTSVirtualChannelClose(h)?;
                }
                json!({"opened":true})
            }
            Err(e) => json!({"opened":false,"hresult":format!("0x{:08X}",e.code().0 as u32)}),
        }
    } else {
        serde_json::Value::Null
    };
    let assertion = if args.exercise_get {
        let request = passkey::Request {
            kind: "get".into(),
            id: 1,
            options: Some(json!({
                "rpId":"anyremote.test","challenge":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","timeout":3000,
                "allowCredentials":[{"type":"public-key","id":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE"}],
                "userVerification":"required","extensions":{"remoteDesktopClientOverride":{"origin":"https://anyremote.test","sameOriginWithAncestors":true}}
            })),
        };
        let mut prepared = passkey::Prepared::new(&request)?;
        prepared.native = Some(passkey::NativeOptions {
            attachment: 1,
            verification: 1,
            attestation: 0,
            enterprise_attestation: 0,
            cred_protect: None,
        });
        match passkey::invoke(prepared, owner, passkey::cancellation_id()?) {
            Ok(_) => json!({"unexpected_success":true}),
            Err(e) => {
                json!({"error":format!("{e:#}"),"hresult":e.chain().find_map(|e|e.downcast_ref::<windows::core::Error>()).map(|e|format!("0x{:08X}",e.code().0 as u32))})
            }
        }
    } else {
        serde_json::Value::Null
    };
    let registration = if args.exercise_create {
        let request = passkey::Request {
            kind: "create".into(),
            id: 2,
            options: Some(json!({
                "rp":{"id":"anyremote.test","name":"AnyRemote unattended test"},
                "user":{"id":"AQID", "name":"test","displayName":"test"},
                "challenge":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "timeout":3000,
                "pubKeyCredParams":[{"type":"public-key","alg":-7}],
                "authenticatorSelection":{"residentKey":"preferred","userVerification":"required"},
                "attestation":"none",
                "extensions":{"remoteDesktopClientOverride":{"origin":"https://anyremote.test","sameOriginWithAncestors":true}}
            })),
        };
        match passkey::invoke(
            passkey::Prepared::new(&request)?,
            owner,
            passkey::cancellation_id()?,
        ) {
            Ok(_) => json!({"unexpected_success":true}),
            Err(e) => {
                json!({"error":format!("{e:#}"),"hresult":e.chain().find_map(|e|e.downcast_ref::<windows::core::Error>()).map(|e|format!("0x{:08X}",e.code().0 as u32))})
            }
        }
    } else {
        serde_json::Value::Null
    };
    let value = json!({"pid":std::process::id(),"session_id":session,"console_session_id":unsafe{WTSGetActiveConsoleSessionId()},"client_protocol":protocol,"remote_session_metric":unsafe{GetSystemMetrics(SM_REMOTESESSION)},"api_version":version,"capability":capability,"manual_channel_probe":channel,"elapsed_ms":start.elapsed().as_millis(),"authentication_requested":args.exercise_get||args.exercise_create,"assertion":assertion,"registration":registration});
    std::fs::write(&args.out, serde_json::to_vec_pretty(&value)?)?;
    println!("{}", value);
    Ok(())
}
