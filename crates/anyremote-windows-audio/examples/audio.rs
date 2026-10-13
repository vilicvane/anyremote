//! Explicitly capture process audio or the default microphone until Enter.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_audio::{Cancellation, Capture, Processing, Source};
    use std::{num::NonZeroU32, ops::ControlFlow};
    let arg = std::env::args()
        .nth(1)
        .ok_or("usage: audio microphone|PROCESS_ID")?;
    let source = if arg == "microphone" {
        Source::DefaultMicrophone
    } else {
        Source::ProcessTree(NonZeroU32::new(arg.parse()?).ok_or("nonzero PID required")?)
    };
    let cancellation = Cancellation::new()?;
    let stop = cancellation.clone();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_line(&mut String::new());
        let _ = stop.cancel();
    });
    let mut capture = Capture::open(source, Processing::Communications)?;
    println!(
        "Capturing; press Enter to stop. Endpoint: {:?}",
        capture.endpoint_info()
    );
    let mut frames = 0u64;
    let mut discontinuities = 0u64;
    let reason = capture.run(&cancellation, |packet| {
        frames += u64::from(packet.frames);
        discontinuities += u64::from(packet.discontinuity);
        ControlFlow::Continue(())
    })?;
    println!("Stopped: {reason:?}; frames={frames}; discontinuities={discontinuities}");
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
