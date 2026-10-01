//! Explicit local test endpoint: one whole Unicode commit or clear gesture via
//! the viewer's normal input queue. Never injects input on the developer desktop.
use anyhow::{Result, ensure};
use clap::{Parser, ValueEnum};
use serde_json::json;
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::DataExchange::COPYDATASTRUCT,
    UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, IsWindow, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW,
        WM_COPYDATA,
    },
};

#[derive(Clone, Copy, ValueEnum)]
enum Action {
    Commit,
    Clear,
    Finish,
}
#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    viewer_hwnd: usize,
    #[arg(long)]
    viewer_pid: u32,
    #[arg(long)]
    source_pid: u32,
    #[arg(long)]
    source_hwnd: u64,
    #[arg(long)]
    commit_id: String,
    #[arg(long, value_enum, default_value = "commit")]
    action: Action,
    #[arg(long, default_value = "Shortcut 中文")]
    text: String,
}

fn main() -> Result<()> {
    let args = Arguments::parse();
    ensure!(
        !args.commit_id.is_empty() && args.commit_id.len() <= 64,
        "commit-id must contain 1..64 UTF-8 bytes"
    );
    let hwnd = HWND(args.viewer_hwnd as *mut _);
    unsafe {
        ensure!(IsWindow(Some(hwnd)).as_bool(), "viewer HWND does not exist");
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        ensure!(pid == args.viewer_pid, "viewer PID does not match HWND");
        let action = match args.action {
            Action::Commit => "commit",
            Action::Clear => "clear",
            Action::Finish => "finish",
        };
        let utf16 = match args.action {
            Action::Commit => args.text.encode_utf16().collect::<Vec<_>>(),
            Action::Clear | Action::Finish => vec![],
        };
        let payload = serde_json::to_vec(
            &json!({"action":action,"commit_id":args.commit_id,"source_pid":args.source_pid,"source_hwnd":args.source_hwnd,"utf16":utf16}),
        )?;
        let data = COPYDATASTRUCT {
            dwData: 0x41524337,
            cbData: payload.len() as u32,
            lpData: payload.as_ptr().cast_mut().cast(),
        };
        let mut acknowledged = 0;
        let sent = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&data as *const COPYDATASTRUCT) as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            3000,
            Some(&mut acknowledged),
        );
        ensure!(
            sent.0 != 0,
            "viewer diagnostic endpoint did not respond: {}",
            windows::core::Error::from_thread()
        );
        ensure!(
            acknowledged == 1,
            "viewer rejected diagnostic request; inspect client trace/source/focus/keyboard state"
        );
        println!(
            "{}",
            json!({"commit_id":args.commit_id,"action":action,"accepted":true,"queued":!matches!(args.action, Action::Finish),"local_ime_exercised":false,"pixels_or_paint_confirmed":false})
        );
    }
    Ok(())
}
