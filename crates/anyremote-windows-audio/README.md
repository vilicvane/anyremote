# anyremote-windows-audio

Windows process-tree loopback and microphone capture through WASAPI events. MIT licensed. No codec, transport, global runtime or application audio queue.

```rust,no_run
# #[cfg(windows)] {
use anyremote_windows_audio::{Cancellation, Capture, Processing, Source};
use std::ops::ControlFlow;
let cancel = Cancellation::new()?;
// Keep a clone in the UI and call cancel() when the user turns capture off.
let mut capture = Capture::open(Source::DefaultMicrophone, Processing::Communications)?;
let reason = capture.run(&cancel, |packet| {
    // Consume/encode promptly. packet.pcm contains 48 kHz stereo i16 LE.
    ControlFlow::Continue(())
})?;
println!("{reason:?}");
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

Requires current Windows with process loopback support (build 20348 or later). Call `open` only after the user selects/enables capture. Each capture owns an MTA reference and must remain on its creating thread; an existing STA fails unchanged. `run` blocks until Windows signals data, cancellation, source exit or device change. Drop stops WASAPI and closes resources. Cancellation is a persistent manual-reset event that can be signaled from another thread.

Sources are an explicit nonzero process PID, the default communications microphone, or a specific capture endpoint ID. Process capture retains a process handle, stops when that process exits and never follows a reused PID. Changing/removing the selected microphone returns `DeviceChanged`; reopen explicitly. Audio already buffered by WASAPI can be lost when capture stops. Returning from `run` leaves the stream active until Drop; do not leave a paused instance accumulating data.

Local microphones default to Windows communications processing. `PreferRaw` is available for virtual ingress/diagnostics; only an explicit RAW capability failure permits fallback. Privacy, device and format errors remain failures. `endpoint_info` reports actual RAW acceptance, fallback and conversion. Hardware effects may still exist; acceptance is not proof of DSP-free samples. The crate does not add a second processing stage or implement AEC.

Packets retain device position, QPC time, timestamp validity and discontinuity. The application chooses its codec and handles discontinuities. A slow callback can overrun the OS buffer even though this crate adds no FIFO. No microphone is opened by ordinary tests or documentation tests.

Process activation has a 10-second failure deadline around the native asynchronous completion event; there is no periodic wakeup. The ignored `process_lifecycle` integration test runs only inside `ANYREMOTE-LAB` and checks cancellation, reopening and source process exit without recording a microphone.

Explicit manual example: `cargo run -p anyremote-windows-audio --example audio -- microphone` or replace `microphone` with a process PID. Press Enter to stop. It reports counts and does not save recordings.

Version 0.1 is an initial API. No crates.io publication has been performed.
