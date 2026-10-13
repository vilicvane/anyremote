//! CaptureService close-race probe, restricted to the interactive ANYREMOTE-LAB VM.
//!
//! Build with `cargo build -p anyremote-windows-capture --example close_race`.
//! Run under an external watchdog which saves a dump before terminating a hang:
//! `close_race --mode source-close-drop --iterations 100 --software`.
//! Modes: `live-stop`, `source-close-drop`, `closed-event-drop`, `concurrent-close`.
//! `--close-order library` (default) uses the public crate. Experimental
//! `session-first`, `pool-first`, and `item-first` use the same minimal native
//! backend and differ only in teardown order. Compare them with one another;
//! this experimental backend closes the first native frame without a GPU copy.
//! Example: `close_race --mode source-close-drop --close-order pool-first --software`.
//! `--software` explicitly selects WARP; otherwise a hardware device is required.
//! `--timeout-ms N` (default 10000) bounds event waits, not synchronous native Drop.
//!
//! Each iteration owns one source UI thread/window and one capture on the main
//! MTA thread. No input, external HWNDs, sleeps, or CaptureService manipulation.
//! The first owned frame is released before the close experiment. JSONL stages
//! include QPC, PID, TID, iteration and HWND and are flushed before/after Drop.
//! Waiting for `is_closed` is an experimental ordering, not a claimed OS teardown
//! barrier. The concurrent mode releases both operations from an event handshake;
//! it does not promise which thread will execute its native call first.

#[cfg(windows)]
#[path = "close_race/windows.rs"]
mod windows_probe;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    windows_probe::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This probe requires the interactive ANYREMOTE-LAB Windows VM.");
    std::process::exit(1);
}
