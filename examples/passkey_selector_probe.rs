//! Manual selector comparison using the exact client WebAuthn implementation.
//! Synthetic localhost request only; cancel after observing provider choices.
#[path = "../src/passkey.rs"]
mod passkey;

use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{path::PathBuf, sync::OnceLock, time::Duration};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::GetModuleHandleW},
        UI::WindowsAndMessaging::*,
    },
    core::{GUID, w},
};

static CANCELLATION: OnceLock<std::sync::mpsc::Sender<()>> = OnceLock::new();
const FINISHED: u32 = WM_APP + 1;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value = "required", value_parser = ["required", "preferred", "discouraged"])]
    resident: String,
    #[arg(long)]
    cred_protect: Option<u32>,
}

unsafe extern "system" fn window(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_CLOSE => {
                if let Some(cancel) = CANCELLATION.get() {
                    let _ = cancel.send(());
                }
                LRESULT(0)
            }
            FINISHED => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.cred_protect.is_none_or(|v| (1..=3).contains(&v)),
        "Invalid credProtect"
    );
    let mut prepared = passkey::Prepared::new(&passkey::Request {
        kind: "create".into(),
        id: 1,
        options: Some(json!({
            "rp":{"id":"localhost","name":"AnyRemote selector comparison"},
            "user":{"id":"AQIDBA","name":"Selector comparison","displayName":"Selector comparison"},
            "challenge":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "timeout":60000,
            "pubKeyCredParams":[{"type":"public-key","alg":-7},{"type":"public-key","alg":-257}],
            "authenticatorSelection":{"residentKey":args.resident,"userVerification":"required"},
            "attestation":"none",
            "extensions":{"remoteDesktopClientOverride":{"origin":"http://localhost:8765","sameOriginWithAncestors":true}}
        })),
    })?;
    prepared.native = Some(passkey::NativeOptions {
        attachment: 0,
        verification: 1,
        attestation: 1,
        enterprise_attestation: 0,
        cred_protect: args.cred_protect,
    });
    let context = passkey::session_route();
    let cancellation: GUID = passkey::cancellation_id()?;
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    CANCELLATION.set(cancel_tx).unwrap();
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let h = unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window),
            hInstance: instance,
            lpszClassName: w!("AnyRemotePasskeySelectorProbe"),
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "Register selector owner");
        let h = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class.lpszClassName,
            w!("AnyRemote native selector comparison - observe then cancel"),
            WS_OVERLAPPEDWINDOW,
            100,
            100,
            640,
            140,
            None,
            None,
            Some(instance),
            None,
        )?;
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        h
    };
    // A deadline only bounds this manual diagnostic. Cancel retries cover the
    // native API's documented-in-our-tests race before authentication starts.
    let canceller = std::thread::spawn(move || {
        let _ = cancel_rx.recv_timeout(Duration::from_secs(60));
        while matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            passkey::cancel(&cancellation);
            if !matches!(
                done_rx.recv_timeout(Duration::from_millis(10)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    });
    let owner = h.0 as usize;
    let worker = std::thread::spawn(move || {
        let result = passkey::invoke(prepared, owner, cancellation);
        let _ = done_tx.send(());
        let _ = CANCELLATION.get().unwrap().send(());
        unsafe {
            let _ = PostMessageW(Some(HWND(owner as _)), FINISHED, WPARAM(0), LPARAM(0));
        }
        match result {
            Ok(_) => json!({"created":true}),
            Err(e) => json!({"error":format!("{e:#}")}),
        }
    });
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(h);
        CoUninitialize();
    }
    let result = worker.join().unwrap();
    let _ = canceller.join();
    std::fs::write(
        args.out,
        serde_json::to_vec_pretty(&json!({
            "session":context, "resident":args.resident, "cred_protect":args.cred_protect, "result":result,
        }))?,
    )?;
    Ok(())
}
