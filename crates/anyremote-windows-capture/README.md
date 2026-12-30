# anyremote-windows-capture

Event-driven Windows Graphics Capture of a window or monitor. Returns owned D3D11 BGRA8 textures; CPU readback is explicit. MIT licensed.

```rust,no_run
# #[cfg(windows)] {
use anyremote_windows_capture::{Capture, Options, Target};
use windows::Win32::Foundation::HWND;
let (wake, _ready) = std::sync::mpsc::sync_channel(1);
# let hwnd = HWND(std::ptr::dangling_mut()); // Replace with your application's target.
let mut capture = Capture::start(Target::Window(hwnd), Options::default(), move || {
    let _ = wake.try_send(());
})?;
// In your MTA thread's Windows event loop, consume wakeups and call try_frame.
// Do not replace the Windows message pump with a blocking channel receive.
if let Some(frame) = capture.try_frame()? {
    println!("{:?} at {}", frame.size(), frame.timestamp_100ns());
    // Hand frame.image() to a converter or encoder on the same shared device.
}
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

Requires Windows 10 version 2004 (Build 19041) or later; uses WGC `MinUpdateInterval` pacing when supported (Windows 11 24H2+). The capture creates an MTA reference on the calling thread; an existing STA fails without being changed. Capture is neither Send nor Sync. Owned GPU frames may outlive the capture pool; use `with_context` to serialize immediate-context work. The caller must initialize an appropriate COM apartment when using native interfaces from another thread.

GPU ownership is provided by `anyremote-windows-graphics`. Use
`Capture::start_with_device(device.clone(), target, options, wake)` to share the
same `Arc<Device>` with color conversion, encoding and presentation. The default
`start` creates this shared device itself; it does not use a separate GPU layer.
`options.allow_software` selects the default constructor's fallback policy and
does not alter a device explicitly supplied to `start_with_device`.
`Frame::image()` borrows the owned graphics image, and `into_image()` transfers
it while discarding the frame timestamp. Captured frames expose BGRA8 pixels;
the capture-specific GPU-PV acquisition wait remains here, before the graphics
library copies the native source texture.

The creating thread must run a Windows message pump for item closure and native teardown. `CreateFreeThreaded` makes frame notifications independent of that loop, but does not do the same for `GraphicsCaptureItem.Closed`. A channel-only blocking worker can receive frames while missing closure. The CLI example shows an event-driven `MsgWaitForMultipleObjectsEx` loop with an explicit failure deadline. The library does not create a hidden UI thread or runtime.

Destruction calls synchronous Windows `GraphicsCaptureSession.Close` and has no
hard deadline. Windows build 26300.9457 (CapturePicker/CaptureService fixed file
version 10.0.26100.9278) has a reproduced service deadlock when source destruction
races with stopping capture. Pumping messages is necessary but does not repair
that service lock cycle. `is_closed()` reports target closure, not completion of
the recording session's native teardown. Closing the frame pool first also
reproduced the hang. Applications requiring bounded shutdown must isolate the
capture and dependent GPU pipeline in a supervised process. Ending that process
reclaims its local resources; it does not prove a stuck system service recovered.

The callback only wakes the owner and may run concurrently or during construction. It must not block, panic or call back into capture. In-flight notifications can race with destruction. `try_frame` drains at most the two pool buffers, retains the newest complete image, and does not build a FIFO. The default producer cap is 60 fps; zero is unlimited. WARP fallback requires explicit opt-in and is observable. A shared GPU-PV surface can require a dependency wait before copying; this is not a pacing timer.

`Frame::read_bgra` is a blocking diagnostic/CPU fallback. Output is tightly packed top-down BGRA8 with alpha; it excludes GPU row padding. Resize frames larger than the old pool are discarded while the pool is recreated. Closure returns `SourceClosed`; other failures preserve the source chain and Windows HRESULT. Device loss requires a new capture instance.

This library does not select an APP's popup family, change DPI, manage sessions, bypass protected content, or capture UAC as an ordinary user. Multi-monitor presentation and capture target authorization belong to the application.

Run `cargo run -p anyremote-windows-capture --example capture -- window DECIMAL_HWND` or use `monitor DECIMAL_HMONITOR`. This captures only the explicitly supplied target and saves no pixels. Unit tests run without user capture. The ignored `owned_frame` integration test creates only its own window and requires the dedicated `ANYREMOTE-LAB` VM's interactive desktop.

Version 0.1 is an initial API. No crates.io publication has been performed.

The VM-only `close_race` example provides event-synchronized reproduction with
flushed lifecycle JSON lines. Run it under an external process watchdog: its
own deadline cannot interrupt a blocking native destructor. For example:

```powershell
cargo run -p anyremote-windows-capture --example close_race -- --mode source-close-drop --iterations 100 --software
```

`live-stop`, `closed-event-drop`, and `concurrent-close` provide timing controls.
The default `--close-order library` exercises this crate; `session-first`,
`pool-first`, and `item-first` use the same minimal native diagnostic backend to
compare resource orders. They are experiments, not alternate library policies.
