use anyhow::Result;
use anyremote_ime_bridge::{bridge::Bridge, model::Operation, registration};
use clap::{Parser, Subcommand};
use std::{io::BufRead, path::PathBuf};
use windows::Win32::{
    Foundation::{HWND, WAIT_OBJECT_0},
    System::Threading::WaitForSingleObject,
    UI::HiDpi::*,
};
#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Command,
}
#[derive(Subcommand)]
enum Command {
    Install {
        #[arg(long)]
        dll: PathBuf,
    },
    Uninstall,
    Run {
        #[arg(long)]
        dll: PathBuf,
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        hwnd: usize,
    },
}
fn main() -> Result<()> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    match Args::parse().cmd {
        Command::Install { dll } => registration::install(&dll)?,
        Command::Uninstall => registration::uninstall()?,
        Command::Run { dll, pid, hwnd } => {
            let mut bridge = Bridge::attach(HWND(hwnd as *mut _), pid, &dll)?;
            println!(
                "{}",
                serde_json::to_string(&bridge.invoke(Operation::Snapshot)?)?
            );
            for line in std::io::stdin().lock().lines() {
                let line = line?;
                if line == "detach" {
                    break;
                }
                let op: Operation = if line == "wait-context" {
                    anyhow::ensure!(
                        unsafe { WaitForSingleObject(bridge.notice(), 3000) } == WAIT_OBJECT_0,
                        "IME context event deadline"
                    );
                    Operation::Snapshot
                } else {
                    serde_json::from_str(&line)?
                };
                println!("{}", serde_json::to_string(&bridge.invoke(op)?)?);
            }
            println!("{}", serde_json::to_string(&bridge.detach()?)?);
        }
    }
    Ok(())
}
