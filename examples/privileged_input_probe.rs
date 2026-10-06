#![windows_subsystem = "windows"]
//! Dedicated VM fault-injection client. It exits without releasing its key;
//! only the independently owned helper can perform the crash cleanup.
#[path = "../src/host_events.rs"]
mod host_events;
#[path = "../src/privileged_input.rs"]
#[allow(dead_code)]
mod privileged_input;
#[path = "../src/session.rs"]
#[allow(dead_code)]
mod session;
use anyhow::{Result, ensure};
use clap::Parser;
use windows::Win32::{
    System::Threading::*,
    UI::{HiDpi::*, Input::KeyboardAndMouse::*},
};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    pipe: String,
    #[arg(long)]
    out: std::path::PathBuf,
}
fn run(a: &Args) -> Result<()> {
    unsafe {
        ensure!(
            std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "dedicated VM only"
        );
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        privileged_input::initialize(&a.pipe)?;
        let mut control = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: 0x1d,
                    dwFlags: KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        };
        let size = std::mem::size_of::<INPUT>() as i32;
        ensure!(
            privileged_input::send_input(&[control], size) == 0,
            "unowned UP was accepted"
        );
        let unowned = privileged_input::last_error();
        let outside = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        ensure!(
            privileged_input::send_input(&[outside], size) == 0,
            "outside APP pointer move was accepted"
        );
        let outside_error = privileged_input::last_error();
        let key = |scan, up| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: scan,
                    dwFlags: if up {
                        KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP
                    } else {
                        KEYEVENTF_SCANCODE
                    },
                    ..Default::default()
                },
            },
        };
        ensure!(
            privileged_input::send_input(
                &[
                    key(0x1d, false),
                    key(0x1e, false),
                    key(0x1e, true),
                    key(0x1d, true)
                ],
                size
            ) == 4,
            "select all failed"
        );
        let mut text = Vec::new();
        for unit in "中文🙂".encode_utf16() {
            for up in [false, true] {
                text.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wScan: unit,
                            dwFlags: if up {
                                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                            } else {
                                KEYEVENTF_UNICODE
                            },
                            ..Default::default()
                        },
                    },
                });
            }
        }
        ensure!(
            privileged_input::send_input(&text, size) == text.len() as u32,
            "Unicode batch failed: {:?}",
            privileged_input::last_error()
        );
        control.Anonymous.ki.dwFlags = KEYEVENTF_SCANCODE;
        ensure!(
            privileged_input::send_input(&[control], size) == 1,
            "hold failed: {:?}",
            privileged_input::last_error()
        );
        std::fs::write(
            &a.out,
            serde_json::to_vec_pretty(
                &serde_json::json!({"pid":std::process::id(),"inserted":1,"unowned_up":unowned,"outside_pointer":outside_error}),
            )?,
        )?;
        // A test watchdog only. The final Control DOWN has no matching UP here.
        let stop = privileged_input::Handle(CreateEventW(None, true, false, None)?);
        let _ = WaitForSingleObject(stop.0, 90000);
        Ok(())
    }
}
fn main() {
    let a = Args::parse();
    if let Err(e) = run(&a) {
        let _ = std::fs::write(
            a.out.with_extension("error.json"),
            serde_json::to_vec(&serde_json::json!({"error":format!("{e:#}")})).unwrap(),
        );
        std::process::exit(1)
    }
}
