//! VM-only feasibility probe: one Medium controller, one High TSF broker and
//! one explicitly selected High RichEdit fixture. This is not a network host.
use anyhow::{Context as _, Result, ensure};
use anyremote_ime_bridge::{bridge::Bridge, model::Operation};
use anyremote_virtual_channel::{Pipe, Stop, current_user_sid, session_id};
use clap::Parser;
use serde::Deserialize;
use serde_json::json;
use std::{mem::size_of, path::PathBuf, sync::Arc};
use windows::Win32::{
    Foundation::*,
    Security::*,
    System::{RemoteDesktop::ProcessIdToSessionId, Threading::*},
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    pipe: String,
    #[arg(long)]
    client_pid: u32,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    edit: usize,
    #[arg(long)]
    dll: PathBuf,
    #[arg(long)]
    report: PathBuf,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Invoke { operation: Operation },
    Focus { edit: bool },
    Detach,
}

struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
fn process(pid: u32) -> Result<Handle> {
    Ok(Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )?
    }))
}
fn integrity(process: HANDLE) -> Result<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = Handle(token);
        let mut len = 0;
        let _ = GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut len);
        ensure!(
            (size_of::<TOKEN_MANDATORY_LABEL>() as u32..=65536).contains(&len),
            "invalid token size"
        );
        let mut data = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(data.as_mut_ptr().cast()),
            len,
            &mut len,
        )?;
        let sid = (*data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        ensure!(IsValidSid(sid).as_bool(), "invalid integrity SID");
        let count = *GetSidSubAuthorityCount(sid);
        ensure!(count > 0, "empty integrity SID");
        Ok(*GetSidSubAuthority(sid, u32::from(count - 1)))
    }
}
fn same_session(pid: u32) -> Result<()> {
    let mut id = 0;
    unsafe {
        ProcessIdToSessionId(pid, &mut id)?;
    }
    ensure!(id == session_id()? && id > 0, "different session");
    Ok(())
}
fn validate_window(a: &Args) -> Result<()> {
    unsafe {
        let mut pid = 0;
        let root = HWND(a.hwnd as *mut _);
        ensure!(
            GetWindowThreadProcessId(root, Some(&mut pid)) != 0 && pid == a.pid,
            "root identity changed"
        );
        ensure!(
            GetAncestor(HWND(a.edit as *mut _), GA_ROOT) == root,
            "edit belongs to another root"
        );
        let mut name = [0u16; 128];
        let len = GetClassNameW(root, &mut name);
        ensure!(
            String::from_utf16_lossy(&name[..len.max(0) as usize]) == "AnyRemoteNativeTextFixture",
            "dedicated text fixture required"
        );
    }
    Ok(())
}
fn focus(a: &Args, edit: bool) -> Result<()> {
    validate_window(a)?;
    unsafe {
        let root = HWND(a.hwnd as *mut _);
        let tid = GetWindowThreadProcessId(root, None);
        let own = GetCurrentThreadId();
        ensure!(
            AttachThreadInput(own, tid, true).as_bool(),
            "attach fixture input queue"
        );
        let result = (|| -> Result<()> {
            ensure!(SetForegroundWindow(root).as_bool(), "activate fixture");
            let control = if edit {
                HWND(a.edit as *mut _)
            } else {
                GetDlgItem(Some(root), 101)?
            };
            SetFocus(Some(control))?;
            ensure!(GetFocus() == control, "fixture focus failed");
            Ok(())
        })();
        let _ = AttachThreadInput(own, tid, false);
        result
    }
}
fn text(a: &Args) -> Result<String> {
    validate_window(a)?;
    let mut data = [0u16; 8192];
    unsafe {
        let len = SendMessageW(
            HWND(a.edit as *mut _),
            WM_GETTEXT,
            Some(WPARAM(data.len())),
            Some(LPARAM(data.as_mut_ptr() as isize)),
        )
        .0;
        ensure!(
            len >= 0 && (len as usize) < data.len(),
            "invalid fixture text length"
        );
        Ok(String::from_utf16(&data[..len as usize])?)
    }
}
fn serve(a: &Args) -> Result<serde_json::Value> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(
        a.pipe.starts_with(r"\\.\pipe\AnyRemote.ImeIntegrity."),
        "probe pipe required"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    same_session(a.pid)?;
    same_session(a.client_pid)?;
    validate_window(a)?;
    let target = process(a.pid)?;
    let client = Arc::new(process(a.client_pid)?);
    let levels = json!({"broker":integrity(unsafe { GetCurrentProcess() })?, "target":integrity(target.0)?, "controller":integrity(client.0)?});
    ensure!(
        levels["broker"] == 0x3000 && levels["target"] == 0x3000 && levels["controller"] == 0x2000,
        "expected Medium -> High -> High"
    );
    let stop = Stop::new()?;
    let pipe = Pipe::create_scoped(&a.pipe, session_id()?, &current_user_sid()?, stop.clone())?;
    let monitor_stop = stop.clone();
    let monitor_client = client.clone();
    let monitor = std::thread::spawn(move || monitor_stop.wait_for_process(monitor_client.0));
    let result = (|| -> Result<serde_json::Value> {
        pipe.accept()?;
        ensure!(
            pipe.client_pid()? == a.client_pid,
            "unexpected controller PID"
        );
        focus(a, true)?;
        let mut bridge = Bridge::attach(HWND(a.hwnd as *mut _), a.pid, &a.dll)?;
        let initial = bridge.invoke(Operation::Snapshot)?;
        pipe.write_message_timeout(
            &serde_json::to_vec(&json!({"levels":levels,"reply":initial,"text":text(a)?}))?,
            5000,
        )?;
        let mut count = 0;
        loop {
            let message = match pipe.read_message_timeout(30000) {
                Ok(bytes) => bytes,
                Err(error)
                    if error.code() == ERROR_BROKEN_PIPE.to_hresult()
                        || (stop.is_set()
                            && error.code() == ERROR_OPERATION_ABORTED.to_hresult()) =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            let request: Request = serde_json::from_slice(&message)?;
            validate_window(a)?;
            count += 1;
            let (value, done) = match request {
                Request::Invoke { operation } => {
                    operation.validate()?;
                    (
                        json!({"reply":bridge.invoke(operation)?,"text":text(a)?}),
                        false,
                    )
                }
                Request::Focus { edit } => {
                    focus(a, edit)?;
                    (
                        json!({"reply":bridge.invoke(Operation::Snapshot)?,"text":text(a)?}),
                        false,
                    )
                }
                Request::Detach => (json!({"reply":bridge.detach()?,"text":text(a)?}), true),
            };
            pipe.write_message_timeout(&serde_json::to_vec(&value)?, 5000)?;
            if done {
                break;
            }
        }
        drop(bridge);
        Ok(
            json!({"levels":levels,"requests":count,"text_after_detach":text(a)?,"pid":a.pid,"hwnd":a.hwnd}),
        )
    })();
    stop.signal();
    monitor
        .join()
        .map_err(|_| anyhow::anyhow!("owner monitor panicked"))?;
    result
}
fn main() -> Result<()> {
    let a = Args::parse();
    ensure!(!a.report.exists(), "fresh report required");
    let result = serve(&a);
    let value = match &result {
        Ok(value) => value.clone(),
        Err(error) => json!({"error":format!("{error:#}")}),
    };
    std::fs::write(&a.report, serde_json::to_vec_pretty(&value)?)
        .context("save broker evidence")?;
    result.map(|_| ())
}
