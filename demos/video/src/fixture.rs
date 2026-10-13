use crate::{Arguments, presenter::Presenter};
use anyhow::{Context, Result, bail, ensure};
use anyremote_input::{KeyIdentity, KeyboardEvent};
use anyremote_windows_capture::{Capture, ErrorKind as CaptureErrorKind, Frame, Options, Target};
use anyremote_windows_control::{InputController, WindowTracker};
use anyremote_windows_graphics::{Device, DevicePolicy};
use anyremote_windows_video::{
    Cancellation, Decoder, Encoder, FrameTiming, StreamDescription, Wait,
};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
        },
        Graphics::Gdi::*,
        System::Threading::GetCurrentThreadId,
        UI::{
            HiDpi::*,
            Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_F24},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const WAKE: u32 = WM_APP + 20;
thread_local! { static PAINT_STATE: Cell<u32> = const { Cell::new(0) }; }

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows owns this live HWND; the scalar is set by Fixture::new.
    let source = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } == 1;
    if source && message == WM_KEYDOWN && wparam.0 == usize::from(VK_F24.0) {
        PAINT_STATE.set(PAINT_STATE.get() + 1);
        // SAFETY: only this fixture window is invalidated after its native input.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        return LRESULT(0);
    }
    if message == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if message == WM_PAINT {
        // SAFETY: BeginPaint/EndPaint are paired for the supplied live window.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            if source {
                let value = if PAINT_STATE.get().is_multiple_of(2) {
                    0
                } else {
                    0x00ff_ffff
                };
                let brush = CreateSolidBrush(COLORREF(value));
                FillRect(dc, &paint.rcPaint, brush);
                let _ = DeleteObject(brush.into());
            }
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    // SAFETY: all unhandled native message arguments are passed unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct PhysicalPixels(DPI_AWARENESS_CONTEXT);
impl PhysicalPixels {
    fn new() -> Result<Self> {
        // SAFETY: set this fixture thread's context before it creates windows.
        let old =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(!old.0.is_null(), "cannot enter PMv2 DPI context");
        Ok(Self(old))
    }
}
impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: own windows have been destroyed before restoring the thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

struct Fixture {
    source: HWND,
    viewer: HWND,
}
impl Fixture {
    fn new(size: [u32; 2]) -> Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("AnyRemoteVideoAcceptance"),
            ..Default::default()
        };
        // SAFETY: static class and procedure remain live through all owned windows.
        let atom = unsafe { RegisterClassW(&class) };
        ensure!(atom != 0, "register fixture class");
        let mut fixture = Self {
            source: HWND::default(),
            viewer: HWND::default(),
        };
        // SAFETY: these windows belong exclusively to the acceptance process.
        unsafe {
            fixture.source = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                w!("AnyRemote video source"),
                WS_POPUP | WS_VISIBLE,
                40,
                80,
                size[0] as i32,
                size[1] as i32,
                None,
                None,
                Some(HINSTANCE::default()),
                None,
            )?;
            SetWindowLongPtrW(fixture.source, GWLP_USERDATA, 1);
            fixture.viewer = CreateWindowExW(
                WS_EX_NOACTIVATE,
                class.lpszClassName,
                w!("AnyRemote decoded video"),
                WS_POPUP | WS_VISIBLE,
                size[0] as i32 + 80,
                80,
                size[0] as i32,
                size[1] as i32,
                None,
                None,
                Some(HINSTANCE::default()),
                None,
            )?;
            fixture.resize(size)?;
            let _ = SetForegroundWindow(fixture.source);
            let _ = SetFocus(Some(fixture.source));
            ensure!(
                GetForegroundWindow() == fixture.source && GetFocus() == fixture.source,
                "fixture did not acquire foreground/focus; no input injected"
            );
        }
        Ok(fixture)
    }

    fn resize(&self, size: [u32; 2]) -> Result<()> {
        // SAFETY: resize/show only these owned borderless windows, preserving source focus.
        unsafe {
            SetWindowPos(
                self.source,
                None,
                40,
                80,
                size[0] as i32,
                size[1] as i32,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            SetWindowPos(
                self.viewer,
                None,
                size[0] as i32 + 80,
                80,
                size[0] as i32,
                size[1] as i32,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            let _ = InvalidateRect(Some(self.source), None, false);
            let _ = UpdateWindow(self.source);
        }
        Ok(())
    }

    fn close_source(&mut self) -> Result<()> {
        // SAFETY: the source is owned by this thread and closed at most once.
        unsafe {
            DestroyWindow(self.source)?;
        }
        self.source = HWND::default();
        Ok(())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: captures/presenter drop before these owned windows and class.
        unsafe {
            for hwnd in [self.viewer, self.source] {
                if !hwnd.0.is_null() {
                    let _ = DestroyWindow(hwnd);
                }
            }
            let _ = UnregisterClassW(w!("AnyRemoteVideoAcceptance"), Some(HINSTANCE::default()));
        }
    }
}

fn pump() -> Result<()> {
    // SAFETY: dispatch messages on their creating thread; no cross-thread pointers.
    unsafe {
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            ensure!(message.message != WM_QUIT, "acceptance window was closed");
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

fn wait_messages(deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "pixel/capture deadline elapsed");
    // SAFETY: waits only for this thread's Windows queue, with a failure deadline.
    let status = unsafe {
        MsgWaitForMultipleObjectsEx(
            None,
            remaining.as_millis().max(1) as u32,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    };
    if status == WAIT_FAILED {
        return Err(windows::core::Error::from_thread().into());
    }
    ensure!(
        status != WAIT_TIMEOUT,
        "pixel/capture notification timed out"
    );
    pump()
}

fn samples(frame: &Frame, white: bool) -> Result<(bool, Vec<Value>)> {
    let size = frame.size();
    if size[0] < 64 || size[1] < 64 {
        return Ok((false, Vec::new()));
    }
    let bytes = frame.image().readback()?;
    let mut result = Vec::new();
    let mut matches = true;
    for y in [24, size[1] / 2, size[1] - 24] {
        for x in [24, size[0] / 2, size[0] - 24] {
            let at = ((y * size[0] + x) * 4) as usize;
            let pixel = &bytes[at..at + 4];
            if pixel[3] != 255
                || pixel[..3]
                    .iter()
                    .any(|&c| if white { c < 243 } else { c > 12 })
            {
                matches = false;
            }
            result.push(json!({"x":x,"y":y,"bgra":pixel}));
        }
    }
    Ok((matches, result))
}

fn wait_pixels(
    capture: &mut Capture,
    size: [u32; 2],
    white: bool,
    deadline: Instant,
    stage: &str,
) -> Result<(Frame, Vec<Value>)> {
    let mut last = Value::Null;
    loop {
        pump()?;
        if let Some(frame) = capture.try_frame()? {
            let (matches, points) = samples(&frame, white)?;
            last = json!({"size":frame.size(),"points":points});
            if frame.size() == size && matches {
                return Ok((frame, points));
            }
        }
        wait_messages(deadline).with_context(|| {
            format!("{stage}: expected size={size:?} white={white}, last={last}")
        })?;
    }
}

fn key(down: bool) -> KeyboardEvent {
    KeyboardEvent::KeyEvent {
        epoch: 1,
        key: KeyIdentity {
            virtual_key: VK_F24.0,
            scan_code: 0,
            extended: false,
        },
        down,
        repeat: false,
        repeat_count: 1,
        system: false,
    }
}

pub fn run(args: &Arguments) -> Result<Value> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "capture_roundtrip only runs in ANYREMOTE-LAB"
    );
    let _pixels = PhysicalPixels::new()?;
    let mut fixture = Fixture::new([641, 361])?;
    let tracker = WindowTracker::new()?;
    let tracked = tracker.track(fixture.source)?;
    let mut input = InputController::new(tracked.clone())?;
    let result = (|| -> Result<Value> {
        let device = Device::new(DevicePolicy::Hardware)?;
        // SAFETY: initialize our queue before capture callbacks can post wakeups.
        let thread = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        let wake = move || {
            // SAFETY: callbacks signal only; the owner keeps this message queue alive until captures drop.
            unsafe {
                let _ = PostThreadMessageW(thread, WAKE, WPARAM(0), LPARAM(0));
            }
        };
        let mut source = Capture::start_with_device(
            device.clone(),
            Target::Window(fixture.source),
            Options::default(),
            wake,
        )?;
        let mut viewer = Capture::start_with_device(
            device.clone(),
            Target::Window(fixture.viewer),
            Options::default(),
            wake,
        )?;
        let mut presenter = Presenter::new(device.clone(), fixture.viewer, [641, 361])?;
        let mut encoder = Encoder::new(
            device.clone(),
            StreamDescription {
                stream_id: 2,
                generation: 1,
                size: [641, 361],
            },
            args.encoder_options(),
        )?;
        let mut decoder = Decoder::new(device, args.decoder_options())?;
        let cancellation = Cancellation::new()?;
        input.keyboard(1, &[KeyboardEvent::KeyboardReset { epoch: 1 }])?;
        let mut records = Vec::new();
        let mut sequence = 1;
        let mut timestamp = 0;
        for (generation, size) in [[641, 361], [803, 451]].into_iter().enumerate() {
            if generation != 0 {
                fixture.resize(size)?;
                encoder.reconfigure(
                    StreamDescription {
                        stream_id: 2,
                        generation: generation as u64 + 1,
                        size,
                    },
                    args.encoder_options(),
                )?;
            }
            for _ in 0..4 {
                let white = PAINT_STATE.get().is_multiple_of(2);
                sequence += 1;
                let began = Instant::now();
                input.keyboard(sequence, &[key(true), key(false)])?;
                let deadline = began + Duration::from_secs(10);
                let (captured, source_samples) =
                    wait_pixels(&mut source, size, white, deadline, "source")?;
                let snapshot = tracked.snapshot()?;
                ensure!(
                    snapshot.client.width() == size[0] && snapshot.client.height() == size[1],
                    "captured size does not match current tracked layout"
                );
                let packet = encoder.encode(
                    captured.image(),
                    FrameTiming {
                        timestamp_100ns: timestamp,
                        duration_100ns: 166_667,
                    },
                    Wait {
                        deadline,
                        cancellation: &cancellation,
                    },
                )?;
                timestamp += 166_667;
                let decoded = decoder.decode(
                    &packet,
                    Wait {
                        deadline,
                        cancellation: &cancellation,
                    },
                )?;
                presenter.present(decoded.image())?;
                let submitted_us = began.elapsed().as_micros();
                let (displayed, display_samples) =
                    wait_pixels(&mut viewer, size, white, deadline, "viewer")?;
                records.push(json!({"generation":generation+1,"size":size,"white":white,"paint_state":PAINT_STATE.get(),"sequence":packet.sequence(),"keyframe":packet.is_keyframe(),"layout_revision":snapshot.layout_revision,"capture_time_100ns":captured.timestamp_100ns(),"display_capture_time_100ns":displayed.timestamp_100ns(),"input_to_submit_us":submitted_us,"input_to_verified_pixels_us":began.elapsed().as_micros(),"source_samples":source_samples,"display_samples":display_samples}));
            }
        }
        input.release_all()?;
        fixture.close_source()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match source.try_frame() {
                Err(error) if error.kind() == CaptureErrorKind::SourceClosed => break,
                Err(error) => return Err(error.into()),
                Ok(_) => wait_messages(deadline)?,
            }
        }
        ensure!(source.is_closed(), "source closure was not observed");
        Ok(
            json!({"passed":true,"mode":"source WGC -> H264 -> decoded GPU -> swapchain -> viewer WGC","software":args.software,"frames":records,"source_closed":true,"owned_keys":input.keyboard_state().pressed.len()}),
        )
    })();
    let cleanup = input.release_all();
    if let Err(error) = cleanup {
        bail!("acceptance result={result:?}; input cleanup failed: {error}");
    }
    result
}
