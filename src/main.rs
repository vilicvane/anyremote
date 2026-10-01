mod capture;
mod encode_probe;
mod encoder;
mod experiment;
mod session;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    about = "Windows app-remoting experiments. Does not install services or change Windows policies."
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read session, input desktop, token and OS information.
    Doctor,
    /// Enumerate advertised H.264 hardware encoders; does not encode frames.
    Encoders,
    /// Encode synthetic NV12 with a hardware H.264 MFT and verify using a software decoder.
    EncodeTest {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 60)]
        frames: u32,
    },
    /// Start our own fixture and measure window capture states. Creates visible test windows.
    Scenario {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 2)]
        phase_seconds: u64,
        /// Briefly focus ONLY our fixture and send paired F24 down/up events.
        #[arg(long)]
        allow_input: bool,
        /// Wait for a manual click on our fixture if Windows denies foreground activation.
        #[arg(long, default_value_t = 0, requires = "allow_input")]
        focus_wait_seconds: u64,
    },
    /// Capture one explicitly selected HWND. Records session changes but never locks/unlocks Windows.
    Capture {
        #[arg(long, value_parser = parse_hwnd)]
        hwnd: usize,
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        include_secondary: bool,
    },
    /// Observe desktop/session transitions, with no input or system changes.
    ObserveSession {
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long)]
        out: PathBuf,
    },
    /// Keep our fixture alive and observe manual lock, UAC, or session transitions.
    WatchFixture {
        #[arg(long, default_value_t = 90)]
        seconds: u64,
        #[arg(long)]
        out: PathBuf,
    },
    /// Observe tagged F24 delivery before, during, and after a manually locked session.
    LockInput {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 120)]
        seconds: u64,
        /// Explicitly permit at most 7 F24 pairs, including 3 while locked.
        #[arg(long, conflicts_with = "observe_only")]
        allow_input: bool,
        /// Short capture/logging smoke check; never injects input or requests focus.
        #[arg(long, conflicts_with = "allow_input")]
        observe_only: bool,
    },
}

fn parse_hwnd(value: &str) -> std::result::Result<usize, String> {
    if let Some(hex) = value.strip_prefix("0x") {
        usize::from_str_radix(hex, 16).map_err(|e| e.to_string())
    } else {
        value.parse::<usize>().map_err(|e| e.to_string())
    }
}

fn main() -> anyhow::Result<()> {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    match Args::parse().command {
        Command::Doctor => println!("{}", serde_json::to_string_pretty(&session::snapshot())?),
        Command::Encoders => println!("{}", serde_json::to_string_pretty(&encoder::snapshot())?),
        Command::EncodeTest { out, frames } => encode_probe::run(&out, frames)?,
        Command::Scenario {
            out,
            phase_seconds,
            allow_input,
            focus_wait_seconds,
        } => experiment::scenario(&out, phase_seconds, allow_input, focus_wait_seconds)?,
        Command::Capture {
            hwnd,
            seconds,
            out,
            include_secondary,
        } => experiment::capture_window(hwnd, seconds, &out, include_secondary)?,
        Command::ObserveSession { seconds, out } => session::observe(seconds, &out)?,
        Command::WatchFixture { seconds, out } => experiment::watch_fixture(seconds, &out)?,
        Command::LockInput {
            out,
            seconds,
            allow_input,
            observe_only,
        } => experiment::lock_input::run(&out, seconds, allow_input, observe_only)?,
    }
    Ok(())
}
