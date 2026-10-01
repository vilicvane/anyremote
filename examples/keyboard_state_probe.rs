//! Bounded, windowless observation of key state in the dedicated VM session.
//! This program never injects input and never reads clipboard or document text.
#![windows_subsystem = "windows"]
use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::GetForegroundWindow,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 300)]
    seconds: u64,
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!((1..=600).contains(&args.seconds), "seconds must be 1..600");
    ensure!(
        std::env::var("COMPUTERNAME").ok().as_deref() == Some("ANYREMOTE-LAB"),
        "dedicated lab VM required"
    );
    fs::create_dir_all(&args.out)?;
    let mut log = fs::File::options()
        .write(true)
        .create_new(true)
        .open(args.out.join("keys.jsonl"))?;
    // Modifiers and the few nonmodifier keys used by the controlled exercise.
    let observed = [
        0x41, 0x42, 0x57, 0x5b, 0x5c, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5,
    ];
    let began = Instant::now();
    let mut previous = None;
    while began.elapsed() < Duration::from_secs(args.seconds) {
        let pressed: Vec<_> = observed
            .iter()
            .copied()
            .filter(|key| unsafe { GetAsyncKeyState(*key) } < 0)
            .collect();
        let record = json!({"pid":std::process::id(), "elapsed_ms":began.elapsed().as_millis(),
            "unix_time_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
            "pressed_virtual_keys":pressed,"foreground_hwnd":unsafe{GetForegroundWindow().0 as usize},
            "kind":"read_only_async_key_state","nominal_sample_ms":20});
        if previous.as_ref() != Some(&pressed) {
            serde_json::to_writer(&mut log, &record)?;
            writeln!(log)?;
            log.flush()?;
            previous = Some(pressed);
        }
        fs::write(args.out.join("state.json"), serde_json::to_vec(&record)?)?;
        thread::sleep(Duration::from_millis(20));
    }
    fs::write(
        args.out.join("complete.json"),
        serde_json::to_vec(
            &json!({"elapsed_ms":began.elapsed().as_millis(),"pid":std::process::id()}),
        )?,
    )?;
    Ok(())
}
