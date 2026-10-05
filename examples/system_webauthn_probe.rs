//! Calls the system WebAuthn API directly: no browser, extension, injection,
//! credential creation, credential enumeration, or authentication dialog.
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
        UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION},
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
}
fn main() -> Result<()> {
    let args = Args::parse();
    let start = Instant::now();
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
    let value = json!({"pid":std::process::id(),"session_id":session,"console_session_id":unsafe{WTSGetActiveConsoleSessionId()},"client_protocol":protocol,"remote_session_metric":unsafe{GetSystemMetrics(SM_REMOTESESSION)},"api_version":version,"capability":capability,"manual_channel_probe":channel,"elapsed_ms":start.elapsed().as_millis(),"authentication_requested":false});
    std::fs::write(&args.out, serde_json::to_vec_pretty(&value)?)?;
    println!("{}", value);
    Ok(())
}
