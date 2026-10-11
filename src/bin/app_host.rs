#![windows_subsystem = "windows"]
#![recursion_limit = "512"]

//! Minimal fixed-window capture/input host. This is an unlocked-desktop demo,
//! not a session broker: input is rejected across lock/UAC/foreground changes.

use std::{
    fs::{self, File},
    mem::size_of,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, POINT, RECT, WAIT_TIMEOUT},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::ClientToScreen,
        },
        System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetWindowDpiAwarenessContext,
                LogicalToPhysicalPointForPerMonitorDPI, SetProcessDpiAwarenessContext,
                SetThreadDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::GUID,
};

#[path = "../app_surfaces.rs"]
mod app_surfaces;
#[path = "../privileged_input.rs"]
#[allow(dead_code)]
mod privileged_input;
use privileged_input::send_input as SendInput;
#[path = "../audio_capture.rs"]
mod audio_capture;
#[path = "../audio_codec.rs"]
mod audio_codec;
#[path = "../audio_stream.rs"]
mod audio_stream;
#[path = "../audio_wire.rs"]
mod audio_wire;
#[allow(dead_code)]
#[path = "../capture.rs"]
mod capture;
#[path = "../host_events.rs"]
mod host_events;
#[path = "../host_pipeline.rs"]
mod host_pipeline;
#[path = "../microphone.rs"]
mod microphone;
#[path = "../passkey.rs"]
mod passkey;
#[path = "../passkey_pipe.rs"]
mod passkey_pipe;
#[path = "../passkey_stream.rs"]
mod passkey_stream;
#[path = "../pointer_gesture.rs"]
mod pointer_gesture;
#[path = "../rdpewa.rs"]
mod rdpewa;
#[path = "../remote_display.rs"]
mod remote_display;
#[path = "../remote_wire.rs"]
mod remote_wire;
#[allow(dead_code)]
#[path = "../session.rs"]
mod session;
#[path = "../source_geometry.rs"]
mod source_geometry;
#[path = "../system_passkey.rs"]
mod system_passkey;
#[path = "../text_style.rs"]
mod text_style;
use privileged_input::window_activation;
#[path = "../window_agent.rs"]
mod window_agent;
#[path = "../window_placement.rs"]
mod window_placement;

#[path = "../remote_ime.rs"]
mod remote_ime;
use anyremote_probe::{
    demo_transport::{Listener as DemoListener, Stream as DemoStream},
    hyperv_socket::HyperVListener,
    quic_transport,
};
use capture::{CapturedFrame, WindowCapture};
use host_events::{CLOSED, CONTEXT, DesktopWatch, FRAME, INPUT, STYLE, Signal};
use host_pipeline::{AsyncLog, Outbound, Outbox, elapsed_us};
use remote_wire::{
    CaretRect, CursorInfo, CursorShape, HostTiming, InputEvent, InputResult, KeyIdentity,
    KeyboardState, Request, Response, ResponseKind, ViewportSpec, WindowInfo, WindowMode,
};
use source_geometry::{CaptureGeometry, NativeGeometry};
use text_style::TextStyleReader;

fn input_diagnostic(event: &InputEvent) -> serde_json::Value {
    let mut metadata = json!(event);
    match event {
        InputEvent::Ime { operation } => metadata["operation"] = operation.diagnostic(),
        InputEvent::Surface { event, .. } => metadata["event"] = input_diagnostic(event),
        _ => {}
    }
    metadata
}

#[derive(Parser)]
struct Arguments {
    /// Local elevated helper bound to this process and selected APP.
    #[arg(long)]
    privileged_input_pipe: Option<String>,
    #[arg(long)]
    ime_agent_dll: Option<PathBuf>,
    /// Benchmark the original uncompressed image transport.
    #[arg(long)]
    raw_frames: bool,
    /// Permit the dedicated VM's GUI client to test the real protocol locally.
    #[arg(long)]
    lab_loopback: bool,
    /// Same-bitness window-thread adapter for native maximize bounds.
    #[arg(long)]
    window_agent_dll: Option<PathBuf>,
    #[arg(long, value_parser = parse_hwnd)]
    hwnd: usize,
    #[arg(long)]
    pid: u32,
    #[arg(long, required_unless_present = "listen", conflicts_with = "listen")]
    service: Option<String>,
    /// Bind a network QUIC endpoint instead of the Hyper-V lab channel.
    #[arg(long, requires_all = ["tls_cert", "tls_key"], conflicts_with = "lab_loopback")]
    listen: Option<std::net::SocketAddr>,
    #[arg(long, value_enum, default_value = "cubic")]
    quic_congestion: quic_transport::Congestion,
    #[arg(long, requires = "listen")]
    tls_cert: Option<PathBuf>,
    #[arg(long, requires = "listen")]
    tls_key: Option<PathBuf>,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 3600)]
    seconds: u64,
    /// Follow client DPI using the dedicated VM remote IDD control interface.
    #[arg(long)]
    sync_remote_display: bool,
    /// Preallocated display owned by this APP in the lab's multi-display layout.
    #[arg(long, requires = "sync_remote_display", value_parser = clap::value_parser!(u32).range(0..4))]
    remote_display_index: Option<u32>,
    /// Explicit virtual cable render endpoint used only for microphone ingress.
    #[arg(long)]
    microphone_endpoint: Option<String>,
}

fn parse_hwnd(value: &str) -> std::result::Result<usize, String> {
    let result = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16)
    } else {
        value.parse()
    };
    result.map_err(|error| error.to_string())
}

struct Target {
    hwnd: HWND,
    pid: u32,
    process: HANDLE,
    full_window: bool,
    focus_owner: Option<HWND>,
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.process);
        }
    }
}

impl Target {
    fn new(hwnd: usize, pid: u32) -> Result<Self> {
        ensure!(hwnd != 0 && pid != 0, "target HWND/PID must be nonzero");
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .context("open fixed target process")?;
        let target = Self {
            hwnd: HWND(hwnd as *mut _),
            pid,
            process,
            full_window: false,
            focus_owner: None,
        };
        target.validate()?;
        Ok(target)
    }

    fn validate_identity(&self) -> Result<()> {
        unsafe {
            ensure!(
                WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT,
                "target process has exited"
            );
            ensure!(
                IsWindow(Some(self.hwnd)).as_bool(),
                "target window has closed"
            );
            let mut pid = 0;
            GetWindowThreadProcessId(self.hwnd, Some(&mut pid));
            ensure!(pid == self.pid, "target window identity changed");
        }
        Ok(())
    }
    fn validate(&self) -> Result<()> {
        self.validate_identity()?;
        unsafe {
            ensure!(
                IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool(),
                "target is hidden or minimized"
            );
        }
        Ok(())
    }

    fn owns(&self, hwnd: HWND) -> bool {
        hwnd == self.hwnd || unsafe { IsChild(self.hwnd, hwnd).as_bool() }
    }

    fn client_geometry(&self) -> Result<(POINT, u32, u32)> {
        self.validate()?;
        if self.full_window {
            let r = app_surfaces::image_bounds(self.hwnd)?;
            return Ok((
                POINT { x: r[0], y: r[1] },
                (r[2] - r[0]) as u32,
                (r[3] - r[1]) as u32,
            ));
        }
        let mut rect = RECT::default();
        let mut origin = POINT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut rect).context("read target client rectangle")?;
            ensure!(
                ClientToScreen(self.hwnd, &mut origin).as_bool(),
                "map client to screen"
            );
        }
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top,
            "empty client rectangle"
        );
        Ok((
            origin,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ))
    }

    fn crop(&self, mut frame: CapturedFrame) -> Result<CapturedFrame> {
        let (origin, width, height) = self.client_geometry()?;
        ensure!(
            width <= remote_wire::MAX_DIMENSION && height <= remote_wire::MAX_DIMENSION,
            "client image exceeds demo frame limits"
        );
        let mut dwm = RECT::default();
        let mut outer = RECT::default();
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                self.hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut dwm as *mut RECT).cast(),
                size_of::<RECT>() as u32,
            )
        }
        .is_ok();
        unsafe {
            GetWindowRect(self.hwnd, &mut outer).context("read physical window rectangle")?;
        }
        let candidates = if dwm_ok {
            vec![dwm, outer]
        } else {
            vec![outer]
        };
        let mut selected = None;
        for bounds in candidates {
            if let Some(crop) =
                crop_rectangle(frame.width, frame.height, bounds, origin, width, height)
            {
                selected = Some(crop);
                break;
            }
        }
        let (x, y) = selected.context(
            "WGC dimensions do not match current physical window bounds; resize in progress",
        )?;
        if x == 0 && y == 0 && width == frame.width && height == frame.height {
            return Ok(frame);
        }
        if let Some(image) = frame.gpu.take() {
            frame.gpu = Some(image.crop([x, y], [width, height])?);
            frame.width = width;
            frame.height = height;
            return Ok(frame);
        }
        let stride = frame.width as usize * 4;
        let row = width as usize * 4;
        // The frame already owns writable storage. Compact its rows in place
        // instead of allocating and committing another full image every frame.
        for (destination, offset) in (y..y + height).enumerate() {
            let start = offset as usize * stride + x as usize * 4;
            frame
                .bgra
                .copy_within(start..start + row, destination * row);
        }
        frame.bgra.truncate(row * height as usize);
        Ok(CapturedFrame {
            width,
            height,
            bgra: frame.bgra,
            gpu: None,
            timestamp_100ns: frame.timestamp_100ns,
        })
    }

    fn input_environment(&self, keyboard: &KeyboardLease) -> Result<()> {
        self.validate()?;
        ensure!(
            unsafe { IsWindowEnabled(self.hwnd) }.as_bool(),
            "target is disabled by a modal window"
        );
        ensure_unlocked()?;
        unsafe {
            for key in [
                VK_LCONTROL,
                VK_RCONTROL,
                VK_LMENU,
                VK_RMENU,
                VK_LSHIFT,
                VK_RSHIFT,
                VK_LWIN,
                VK_RWIN,
            ] {
                ensure!(
                    GetAsyncKeyState(i32::from(key.0)) >= 0 || keyboard.owns_guest_vk(key.0),
                    "local modifier is held; input rejected"
                );
            }
        }
        Ok(())
    }

    fn input_context(&self, keyboard: &KeyboardLease) -> Result<()> {
        self.input_environment(keyboard)?;
        unsafe {
            ensure!(
                GetForegroundWindow() == self.hwnd
                    || self.focus_owner == Some(GetForegroundWindow()),
                "target is not foreground; activate its native window once"
            );
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let tid = GetWindowThreadProcessId(self.hwnd, None);
            GetGUIThreadInfo(tid, &mut info).context("query target keyboard focus")?;
            ensure!(
                self.owns(info.hwndFocus)
                    || self
                        .focus_owner
                        .is_some_and(|owner| owner == info.hwndFocus
                            || IsChild(owner, info.hwndFocus).as_bool()),
                "keyboard focus is outside the target window"
            );
        }
        Ok(())
    }

    fn held_pointer_context(&self, keyboard: &KeyboardLease) -> Result<()> {
        self.input_environment(keyboard)?;
        ensure!(
            unsafe { GetForegroundWindow() } == self.hwnd
                || self.focus_owner == Some(unsafe { GetForegroundWindow() }),
            "pointer target lost foreground"
        );
        unsafe {
            let tid = GetWindowThreadProcessId(self.hwnd, None);
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            GetGUIThreadInfo(tid, &mut info).context("query held pointer capture owner")?;
            ensure!(
                info.hwndCapture.0.is_null()
                    || self.owns(info.hwndCapture)
                    || self.focus_owner == Some(info.hwndCapture),
                "mouse capture left the selected app during its owned press"
            );
        }
        Ok(())
    }

    fn text_batch(
        &self,
        units: &[u16],
        keyboard: &KeyboardLease,
        unicode: &mut UnicodeLease,
    ) -> TextBatchResult {
        let mut accepted_units = 0;
        let result = (|| -> Result<()> {
            ensure!(
                !units.is_empty() && units.len() <= remote_wire::MAX_EVENTS,
                "invalid Unicode batch size"
            );
            ensure!(
                unicode.pending.is_none(),
                "previous Unicode UP remains pending"
            );
            ensure!(
                units.iter().all(|unit| *unit >= 0x20 && *unit != 0x7f),
                "control characters must use raw key events"
            );
            ensure!(
                !keyboard
                    .owned
                    .iter()
                    .any(|owned| matches!(owned.guest_vk, 0xa2..=0xa5 | 0x5b | 0x5c)),
                "committed text requires releasing raw Ctrl/Alt/Windows modifiers first"
            );
            let inputs: Vec<_> = units
                .iter()
                .flat_map(|unit| key_pair(VIRTUAL_KEY(0), *unit, KEYEVENTF_UNICODE))
                .collect();
            // One fresh, complete safety check immediately before atomic queue
            // insertion. No cached desktop/focus/security state is used.
            self.input_context(keyboard)?;
            let inserted = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
            accepted_units = unicode.record_prefix(units, inserted)?;
            ensure!(
                inserted == inputs.len(),
                "Unicode batch inserted {inserted}/{} transitions; incomplete unit or uninserted suffix was not accepted",
                inputs.len()
            );
            Ok(())
        })();
        TextBatchResult {
            accepted_units,
            result,
        }
    }

    fn apply(
        &self,
        event: &InputEvent,
        pointer: &mut PointerLease,
        keyboard: &mut KeyboardLease,
    ) -> Result<()> {
        if matches!(event, InputEvent::CancelPointer) {
            return pointer.cancel(self);
        }
        if let InputEvent::KeyboardReset { epoch } = *event {
            return keyboard.reset_with(epoch, &mut NativeKeyboard::new(self.hwnd));
        }
        ensure!(
            keyboard.synchronized || keyboard.owned.is_empty(),
            "previous key cleanup is still pending"
        );
        // UP only ends ownership acquired by this connection. It must remain
        // deliverable when DOWN has opened a modal window or destroyed its target.
        if let InputEvent::KeyEvent {
            epoch,
            key,
            down: false,
            repeat,
            repeat_count,
            ..
        } = *event
        {
            return keyboard.transition_with(
                epoch,
                key,
                false,
                repeat,
                repeat_count,
                &mut NativeKeyboard::new(self.hwnd),
            );
        }
        let moving = matches!(event, InputEvent::Move { .. });
        let wheel = matches!(event, InputEvent::Wheel { .. });
        // Keyboard input needs established focus. A real mouse click establishes
        // that focus itself; hover never activates or raises a background APP.
        if matches!(
            event,
            InputEvent::Move { .. }
                | InputEvent::Click { .. }
                | InputEvent::PointerBegin { .. }
                | InputEvent::Wheel { .. }
        ) {
            self.input_environment(keyboard)?;
        } else {
            self.input_context(keyboard)?;
        }
        match *event {
            InputEvent::Click {
                x,
                y,
                width: displayed_width,
                height: displayed_height,
                ..
            }
            | InputEvent::Move {
                x,
                y,
                width: displayed_width,
                height: displayed_height,
                ..
            }
            | InputEvent::PointerBegin {
                x,
                y,
                width: displayed_width,
                height: displayed_height,
                ..
            }
            | InputEvent::Wheel {
                x,
                y,
                width: displayed_width,
                height: displayed_height,
                ..
            } => {
                if !moving && !wheel {
                    ensure!(
                        !pointer.state.any(),
                        "this connection already holds a pointer gesture"
                    );
                }
                for button in [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2] {
                    if pointer.owns_vk(button.0) {
                        continue;
                    }
                    ensure!(
                        unsafe { GetAsyncKeyState(i32::from(button.0)) } >= 0,
                        "local mouse button is held; pointer event rejected"
                    );
                }
                let (origin, width, height) = self.client_geometry()?;
                ensure!(
                    width == displayed_width && height == displayed_height,
                    "target was resized after this client image; pointer event rejected"
                );
                ensure!(
                    x < width && y < height,
                    "pointer outside current client image"
                );
                let point = POINT {
                    x: origin.x + x as i32,
                    y: origin.y + y as i32,
                };
                let mut foreground_request = None;
                let mut raised = false;
                if !moving && !wheel && self.focus_owner.is_none() {
                    // Windows may deny programmatic foreground activation.
                    // An explicit click can still target this one known window:
                    // raise it without activation, then let the actual click
                    // perform normal Windows activation and child focus.
                    raised = !self.owns(unsafe { WindowFromPoint(point) });
                    let (requested, reordered) =
                        privileged_input::activate_for_click(self.hwnd, self.pid, point)?;
                    foreground_request = requested;
                    raised |= reordered;
                }
                let hit = unsafe { WindowFromPoint(point) };
                // Hover is advisory and must not activate/raise a covered APP.
                // A following click establishes native focus. Rejecting this
                // harmless move would reset keyboard ownership and discard the
                // shortcut queued immediately after that click.
                if moving && !self.owns(hit) {
                    return Ok(());
                }
                ensure!(
                    self.owns(hit),
                    "pointer point is obscured: {}",
                    pointer_diagnostic(
                        self.hwnd,
                        hit,
                        point,
                        origin,
                        width,
                        height,
                        foreground_request,
                        raised
                    )
                );
                let (left, top, screen_width, screen_height) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                };
                let dx = absolute_coordinate(point.x, left, screen_width)
                    .context("click outside virtual screen")?;
                let dy = absolute_coordinate(point.y, top, screen_height)
                    .context("click outside virtual screen")?;
                let mouse = |flags| INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                };
                let movement =
                    mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
                self.input_environment(keyboard)?;
                let (latest_origin, latest_width, latest_height) = self.client_geometry()?;
                ensure!(
                    latest_origin.x == origin.x
                        && latest_origin.y == origin.y
                        && latest_width == width
                        && latest_height == height,
                    "target moved or resized before pointer delivery"
                );
                let hit = unsafe { WindowFromPoint(point) };
                ensure!(
                    self.owns(hit),
                    "pointer target changed before delivery: {}",
                    pointer_diagnostic(
                        self.hwnd,
                        hit,
                        point,
                        origin,
                        width,
                        height,
                        foreground_request,
                        raised
                    )
                );
                ensure!(
                    unsafe { SendInput(&[movement], size_of::<INPUT>() as i32) } == 1,
                    "SendInput did not accept the pointer movement"
                );
                if let InputEvent::Wheel {
                    horizontal, delta, ..
                } = *event
                {
                    ensure!(delta != 0, "empty wheel event");
                    let event = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                mouseData: i32::from(delta) as u32,
                                dwFlags: if horizontal {
                                    MOUSEEVENTF_HWHEEL
                                } else {
                                    MOUSEEVENTF_WHEEL
                                },
                                ..Default::default()
                            },
                        },
                    };
                    ensure!(
                        unsafe { SendInput(&[event], size_of::<INPUT>() as i32) } == 1,
                        "wheel input rejected"
                    );
                } else if !moving {
                    self.input_environment(keyboard)?;
                    ensure!(
                        self.owns(unsafe { WindowFromPoint(point) }),
                        "pointer target changed after movement and before button down"
                    );
                    let button = match event {
                        InputEvent::PointerBegin { button, .. } => *button,
                        _ => remote_wire::MouseButton::Left,
                    };
                    pointer.press(button)?;
                    if matches!(event, InputEvent::Click { .. }) {
                        pointer.release_button(button)?;
                    }
                }
            }
            InputEvent::Key { virtual_key } => {
                ensure!(
                    keyboard.owned.is_empty(),
                    "legacy atomic key cannot run while raw keys are held"
                );
                ensure!(
                    allowed_key(virtual_key),
                    "key is outside the demo whitelist"
                );
                ensure!(
                    unsafe { GetAsyncKeyState(i32::from(virtual_key)) } >= 0,
                    "key is already physically held"
                );
                let flags = if matches!(virtual_key, 0x21..=0x28 | 0x2d | 0x2e) {
                    KEYEVENTF_EXTENDEDKEY
                } else {
                    KEYBD_EVENT_FLAGS(0)
                };
                let inputs = key_pair(VIRTUAL_KEY(virtual_key), 0, flags);
                self.input_context(keyboard)?;
                send_pair_or_click(&inputs, &inputs[1])?;
            }
            InputEvent::KeyEvent {
                epoch,
                key,
                down,
                repeat,
                repeat_count,
                system: _,
            } => {
                keyboard.transition_with(
                    epoch,
                    key,
                    down,
                    repeat,
                    repeat_count,
                    &mut NativeKeyboard::new(self.hwnd),
                )?;
            }
            InputEvent::Viewport { .. } => {
                unreachable!("viewport is processed by the host geometry lease")
            }
            InputEvent::Ime { .. } => unreachable!("IME is dispatched by the host"),
            InputEvent::Surface { .. } => unreachable!("surface input is dispatched by the host"),
            InputEvent::PointerMotion { .. } | InputEvent::PointerFinish { .. } => {
                unreachable!("owned pointer gesture is processed by the host")
            }
            InputEvent::Text { .. } => {
                unreachable!("Text is processed through the owned Unicode batch path")
            }
            InputEvent::PointerButton { .. }
            | InputEvent::CancelPointer
            | InputEvent::KeyboardReset { .. } => {
                unreachable!("handled before target validation")
            }
        }
        Ok(())
    }

    fn cancel_owned_capture(&self) -> Result<()> {
        ensure_unlocked()?;
        unsafe {
            // A vanished target cannot receive a click. Do not touch any reused
            // HWND or another process while cleaning up our own injected button.
            if WaitForSingleObject(self.process, 0) != WAIT_TIMEOUT
                || !IsWindow(Some(self.hwnd)).as_bool()
            {
                return Ok(());
            }
            let mut pid = 0;
            GetWindowThreadProcessId(self.hwnd, Some(&mut pid));
            if pid != self.pid {
                return Ok(());
            }
            privileged_input::cancel_capture(self.hwnd, self.pid)?;
        }
        Ok(())
    }

    fn pointer_and_caret(&self) -> Result<(Option<CursorInfo>, Option<CaretRect>)> {
        self.validate()?;
        ensure_unlocked()?;
        let (origin, width, height) = self.client_geometry()?;
        let mut cursor = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let cursor = unsafe { GetCursorInfo(&mut cursor) }.ok().and_then(|()| {
            let point = cursor.ptScreenPos;
            if cursor.flags.0 & CURSOR_SHOWING.0 == 0
                || !point_in_client(point, origin, width, height)
                || !self.owns(unsafe { WindowFromPoint(point) })
            {
                return None;
            }
            let standard = [
                (IDC_ARROW, CursorShape::Arrow),
                (IDC_IBEAM, CursorShape::IBeam),
                (IDC_HAND, CursorShape::Hand),
                (IDC_SIZEALL, CursorShape::SizeAll),
                (IDC_SIZENS, CursorShape::SizeNs),
                (IDC_SIZEWE, CursorShape::SizeWe),
                (IDC_SIZENWSE, CursorShape::SizeNwSe),
                (IDC_SIZENESW, CursorShape::SizeNeSw),
                (IDC_WAIT, CursorShape::Wait),
                (IDC_APPSTARTING, CursorShape::AppStarting),
                (IDC_NO, CursorShape::No),
            ];
            let shape = standard
                .into_iter()
                .find_map(|(resource, shape)| {
                    unsafe { LoadCursorW(None, resource) }
                        .ok()
                        .filter(|handle| *handle == cursor.hCursor)
                        .map(|_| shape)
                })
                .unwrap_or(CursorShape::Custom);
            Some(CursorInfo { shape })
        });
        // GetGUIThreadInfo provides actual native EDIT caret coordinates, even
        // while its blink is invisible. Custom-rendered apps may expose no caret.
        let caret = (|| -> Option<CaretRect> {
            let foreground = unsafe { GetForegroundWindow() };
            if foreground != self.hwnd {
                return None;
            }
            let mut pid = 0;
            let tid = unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
            if tid == 0 || pid != self.pid {
                return None;
            }
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetGUIThreadInfo(tid, &mut info) }.ok()?;
            if info.hwndCaret.0.is_null()
                || !self.owns(info.hwndCaret)
                || !self.owns(info.hwndFocus)
            {
                return None;
            }
            let (caret_origin, physical_rect) =
                physical_caret_rectangle(info.hwndCaret, info.rcCaret)?;
            caret_rectangle(caret_origin, physical_rect, origin, width, height)
        })();
        ensure_unlocked()?;
        Ok((cursor, caret))
    }
}

fn window_diagnostic(hwnd: HWND) -> Value {
    unsafe {
        let mut pid = 0;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut class = [0u16; 96];
        let length = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let mut rect = RECT::default();
        let rect = GetWindowRect(hwnd, &mut rect)
            .ok()
            .map(|_| [rect.left, rect.top, rect.right, rect.bottom]);
        json!({"hwnd":hwnd.0 as usize,"pid":pid,"tid":tid,"class":String::from_utf16_lossy(&class[..length]),"rect":rect,"style":GetWindowLongPtrW(hwnd,GWL_STYLE) as usize,"ex_style":GetWindowLongPtrW(hwnd,GWL_EXSTYLE) as usize,"root":GetAncestor(hwnd,GA_ROOT).0 as usize})
    }
}

#[allow(clippy::too_many_arguments)]
fn pointer_diagnostic(
    target: HWND,
    hit: HWND,
    point: POINT,
    origin: POINT,
    width: u32,
    height: u32,
    foreground_request: Option<bool>,
    raised: bool,
) -> Value {
    json!({"point":[point.x,point.y],"client":[origin.x,origin.y,width as i64,height as i64],"target":window_diagnostic(target),"hit":window_diagnostic(hit),"foreground":unsafe{GetForegroundWindow()}.0 as usize,"foreground_request":foreground_request,"raised":raised})
}

fn physical_caret_rectangle(hwnd: HWND, rect: RECT) -> Option<(POINT, RECT)> {
    // rcCaret is in the caret window's logical coordinates, regardless of the
    // caller's DPI mode. Map both corners in that window's mode, then explicitly
    // convert to physical screen pixels before returning to our own DPI mode.
    unsafe {
        let context = GetWindowDpiAwarenessContext(hwnd);
        if context.0.is_null() {
            return None;
        }
        let previous = SetThreadDpiAwarenessContext(context);
        if previous.0.is_null() {
            return None;
        }
        let mut first = POINT {
            x: rect.left,
            y: rect.top,
        };
        let mut last = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        let mapped = ClientToScreen(hwnd, &mut first).as_bool()
            && ClientToScreen(hwnd, &mut last).as_bool()
            && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut first).as_bool()
            && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut last).as_bool();
        SetThreadDpiAwarenessContext(previous);
        mapped.then_some((
            first,
            RECT {
                left: first.x,
                top: first.y,
                right: last.x,
                bottom: last.y,
            },
        ))
    }
}

fn point_in_client(point: POINT, origin: POINT, width: u32, height: u32) -> bool {
    let x = i64::from(point.x) - i64::from(origin.x);
    let y = i64::from(point.y) - i64::from(origin.y);
    x >= 0 && y >= 0 && x < i64::from(width) && y < i64::from(height)
}

fn caret_rectangle(
    caret_origin: POINT,
    rect: RECT,
    origin: POINT,
    width: u32,
    height: u32,
) -> Option<CaretRect> {
    let x = i64::from(caret_origin.x) - i64::from(origin.x);
    let y = i64::from(caret_origin.y) - i64::from(origin.y);
    let caret_width = i64::from(rect.right) - i64::from(rect.left);
    let caret_height = i64::from(rect.bottom) - i64::from(rect.top);
    if x < 0
        || y < 0
        || caret_width < 0
        || caret_height <= 0
        || x + caret_width.max(1) > i64::from(width)
        || y + caret_height > i64::from(height)
        || width > remote_wire::MAX_DIMENSION
        || height > remote_wire::MAX_DIMENSION
    {
        return None;
    }
    Some(CaretRect {
        x: x as i32,
        y: y as i32,
        width: caret_width.max(1) as u32,
        height: caret_height as u32,
    })
}

fn ensure_unlocked() -> Result<()> {
    let state = session::snapshot();
    ensure!(
        state["input_desktop"]["opened"] == true && state["input_desktop"]["name"] == "Default",
        "input desktop is unavailable or secure"
    );
    ensure!(
        state["thread_desktop"]["name"] == "Default",
        "host is not on Default desktop"
    );
    ensure!(
        state["process_session"]["lock"]["locked"] == false,
        "session is locked or lock state is unknown"
    );
    ensure!(
        state["process_session"]["connection"]["state"]["value"] == 0,
        "session is not active"
    );
    Ok(())
}

fn allowed_key(key: u16) -> bool {
    matches!(key, 0x08 | 0x09 | 0x0d | 0x1b | 0x20..=0x28 | 0x2d | 0x2e | 0x30..=0x39 | 0x41..=0x5a | 0x87)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyStroke {
    key: KeyIdentity,
    up: bool,
}

impl KeyStroke {
    fn input(self) -> INPUT {
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if self.up {
            flags |= KEYEVENTF_KEYUP;
        }
        if self.key.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if self.key.scan_code != 0 {
            flags |= KEYEVENTF_SCANCODE;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(if self.key.scan_code == 0 {
                        self.key.virtual_key
                    } else {
                        0
                    }),
                    wScan: self.key.scan_code,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    }
}

/// Small injection boundary lets state tests model partial SendInput acceptance
/// and secure-desktop deferral without touching the developer's keyboard.
trait KeyboardBackend {
    fn ensure_default(&self) -> Result<()>;
    fn guest_virtual_key(&self, key: KeyIdentity) -> Result<u16>;
    fn is_down(&self, virtual_key: u16) -> bool;
    fn insert(&mut self, events: &[KeyStroke]) -> usize;
}

struct NativeKeyboard {
    target: HWND,
}
impl NativeKeyboard {
    fn new(target: HWND) -> Self {
        Self { target }
    }
}
impl KeyboardBackend for NativeKeyboard {
    fn ensure_default(&self) -> Result<()> {
        ensure_unlocked()
    }
    fn guest_virtual_key(&self, key: KeyIdentity) -> Result<u16> {
        if key.scan_code == 0 {
            return Ok(key.virtual_key);
        }
        // A physical scan uses the guest target thread's keyboard layout, not
        // the client's VK. Otherwise different layouts could miss a local hold.
        let mapped = unsafe {
            MapVirtualKeyExW(
                u32::from(key.scan_code) | if key.extended { 0xe000 } else { 0 },
                MAPVK_VSC_TO_VK_EX,
                Some(GetKeyboardLayout(GetWindowThreadProcessId(
                    self.target,
                    None,
                ))),
            )
        };
        ensure!(
            (1..=0xfe).contains(&mapped),
            "guest layout has no VK mapping for physical scan"
        );
        Ok(mapped as u16)
    }
    fn is_down(&self, virtual_key: u16) -> bool {
        unsafe { GetAsyncKeyState(i32::from(virtual_key)) < 0 }
    }
    fn insert(&mut self, events: &[KeyStroke]) -> usize {
        let inputs: Vec<_> = events.iter().copied().map(KeyStroke::input).collect();
        unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
    }
}

#[derive(Clone, Copy, Debug)]
struct OwnedKey {
    key: KeyIdentity,
    guest_vk: u16,
}

/// An epoch records only DOWNs accepted by SendInput in this connection. A reset
/// never manufactures a DOWN. Failed cleanup retains ownership and blocks reuse.
#[derive(Default)]
struct KeyboardLease {
    epoch: u64,
    synchronized: bool,
    owned: Vec<OwnedKey>,
}

impl KeyboardLease {
    fn snapshot(&self) -> KeyboardState {
        KeyboardState {
            epoch: self.epoch,
            synchronized: self.synchronized,
            pressed: self.owned.iter().map(|owned| owned.key).collect(),
        }
    }
    fn owns_guest_vk(&self, key: u16) -> bool {
        self.owned.iter().any(|owned| owned.guest_vk == key)
    }
    fn stale_event(&self, event: &InputEvent) -> bool {
        match event {
            InputEvent::KeyEvent { epoch, .. } => *epoch < self.epoch,
            InputEvent::KeyboardReset { epoch } => *epoch <= self.epoch,
            _ => false,
        }
    }
    fn reset_with(&mut self, epoch: u64, backend: &mut impl KeyboardBackend) -> Result<()> {
        // Stale control traffic must not release a newer epoch's owned keys.
        ensure!(
            epoch > self.epoch,
            "keyboard reset epoch must strictly increase"
        );
        self.cancel_with(backend)?;
        backend.ensure_default()?;
        self.epoch = epoch;
        self.synchronized = true;
        Ok(())
    }
    fn cancel_with(&mut self, backend: &mut impl KeyboardBackend) -> Result<()> {
        self.synchronized = false;
        if self.owned.is_empty() {
            return Ok(());
        }
        backend
            .ensure_default()
            .context("owned keyboard cleanup deferred until unlocked Default desktop")?;
        // Reverse press order so a main key is released before its modifiers.
        // Do not trust GetAsyncKeyState=false: accepted DOWN can still be queued.
        let releases: Vec<_> = self
            .owned
            .iter()
            .rev()
            .map(|owned| KeyStroke {
                key: owned.key,
                up: true,
            })
            .collect();
        let inserted = backend.insert(&releases).min(releases.len());
        self.owned.truncate(self.owned.len() - inserted);
        ensure!(
            self.owned.is_empty(),
            "only {inserted}/{} owned key releases accepted; cleanup remains pending",
            releases.len()
        );
        Ok(())
    }
    fn release(&mut self) -> Result<()> {
        // Release uses stored scan/VK identities; it does not consult a layout.
        self.cancel_with(&mut NativeKeyboard::new(HWND::default()))
    }
    #[allow(clippy::too_many_arguments)]
    fn transition_with(
        &mut self,
        epoch: u64,
        key: KeyIdentity,
        down: bool,
        repeat: bool,
        repeat_count: u16,
        backend: &mut impl KeyboardBackend,
    ) -> Result<()> {
        // Unlike a live-epoch fault, late traffic cannot disturb newer state.
        ensure!(epoch >= self.epoch, "stale keyboard epoch ignored");
        let result = (|| -> Result<()> {
            ensure!(
                epoch == self.epoch && self.synchronized,
                "keyboard is unsynchronized; a newer reset is required"
            );
            remote_wire::validate_key_identity(key)?;
            ensure!(
                (1..=remote_wire::MAX_KEY_REPEATS).contains(&repeat_count)
                    && (down || (!repeat && repeat_count == 1)),
                "invalid raw repeat fields"
            );
            backend.ensure_default()?;
            let owned = self
                .owned
                .iter()
                .position(|owned| owned.key.same_physical_key(key));
            if down {
                ensure!(
                    repeat == owned.is_some(),
                    "unmatched repeated DOWN or duplicate initial DOWN"
                );
                let guest_vk = if let Some(index) = owned {
                    self.owned[index].guest_vk
                } else {
                    ensure!(
                        self.owned.len() < remote_wire::MAX_PRESSED_KEYS,
                        "too many owned keys"
                    );
                    let guest_vk = backend.guest_virtual_key(key)?;
                    ensure!(
                        !self.owns_guest_vk(guest_vk),
                        "another owned identity maps to the same guest VK; reset before changing scan encoding"
                    );
                    ensure!(
                        !backend.is_down(guest_vk),
                        "key is already held outside this connection"
                    );
                    guest_vk
                };
                let sequence = vec![KeyStroke { key, up: false }; repeat_count as usize];
                let inserted = backend.insert(&sequence).min(sequence.len());
                if inserted > 0 && owned.is_none() {
                    self.owned.push(OwnedKey { key, guest_vk });
                }
                ensure!(
                    inserted == sequence.len(),
                    "raw DOWN inserted {inserted}/{} repeats; partial action may have occurred",
                    sequence.len()
                );
            } else {
                let index = owned.context("unmatched UP cannot release another source's key")?;
                // Pair with the first DOWN identity even if client VK changed.
                let release = KeyStroke {
                    key: self.owned[index].key,
                    up: true,
                };
                let inserted = backend.insert(&[release]);
                if inserted == 1 {
                    self.owned.remove(index);
                }
                ensure!(
                    inserted == 1,
                    "raw UP was not accepted; owned release remains pending"
                );
            }
            Ok(())
        })();
        if let Err(error) = result {
            let cleanup = self.cancel_with(backend);
            return Err(error).context(format!(
                "keyboard reset required; cleanup_error={:?}",
                cleanup.err().map(|error| format!("{error:#}"))
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
struct PointerLease {
    state: anyremote_probe::pointer_model::Buttons,
}
struct NativePointer;
impl anyremote_probe::pointer_model::Backend for NativePointer {
    fn ensure_default(&self) -> Result<()> {
        ensure_unlocked()
    }
    fn is_down(&self, button: remote_wire::MouseButton) -> bool {
        unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) < 0 }
    }
    fn insert(&mut self, button: remote_wire::MouseButton, down: bool) -> u32 {
        let (flags, data) = button.native(down);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    mouseData: data,
                    ..Default::default()
                },
            },
        };
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }
    }
}
impl PointerLease {
    fn owns_vk(&self, vk: u16) -> bool {
        remote_wire::MouseButton::ALL
            .into_iter()
            .any(|b| b.virtual_key() == vk && self.state.contains(b))
    }
    fn press(&mut self, button: remote_wire::MouseButton) -> Result<()> {
        self.state.press_with(button, &mut NativePointer)
    }
    fn release_button(&mut self, button: remote_wire::MouseButton) -> Result<()> {
        self.state.release_with(button, &mut NativePointer)
    }
    fn release(&mut self) -> Result<()> {
        self.state.release_all_with(&mut NativePointer)
    }
    fn cancel(&mut self, target: &Target) -> Result<()> {
        if !self.state.any() {
            return Ok(());
        }
        target.cancel_owned_capture()?;
        self.release()
    }
}
fn bounded_input_detail(detail: &str) -> String {
    let mut end = detail.len().min(1024);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail[..end].to_owned()
}

fn key_pair(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> [INPUT; 2] {
    [flags, flags | KEYEVENTF_KEYUP].map(|dw_flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: dw_flags,
                ..Default::default()
            },
        },
    })
}

struct TextBatchResult {
    accepted_units: usize,
    result: Result<()>,
}

/// Adjacent Unicode DOWN/UP pairs leave at most one unmatched DOWN after a
/// partial accepted prefix. It belongs to this connection until its matching
/// Unicode UP succeeds on Default; it is distinct from physical key ownership.
#[derive(Default)]
struct UnicodeLease {
    pending: Option<u16>,
}
impl UnicodeLease {
    fn record_prefix(&mut self, units: &[u16], inserted: usize) -> Result<usize> {
        ensure!(
            self.pending.is_none(),
            "existing Unicode cleanup is pending"
        );
        ensure!(
            inserted <= units.len() * 2,
            "SendInput returned an impossible Unicode transition count; acceptance is unknown"
        );
        if inserted % 2 == 1 {
            self.pending = Some(units[inserted / 2]);
        }
        Ok(inserted / 2)
    }
    fn release_with(
        &mut self,
        default_available: bool,
        mut send_up: impl FnMut(u16) -> usize,
    ) -> Result<()> {
        let Some(unit) = self.pending else {
            return Ok(());
        };
        ensure!(
            default_available,
            "owned Unicode UP deferred until unlocked Default desktop"
        );
        ensure!(
            send_up(unit) == 1,
            "owned Unicode UP was not accepted; cleanup remains pending"
        );
        self.pending = None;
        Ok(())
    }
    fn release(&mut self) -> Result<()> {
        if self.pending.is_none() {
            return Ok(());
        }
        self.release_with(ensure_unlocked().is_ok(), |unit| {
            let up = key_pair(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE)[1];
            unsafe { SendInput(&[up], size_of::<INPUT>() as i32) as usize }
        })
    }
}

fn send_pair_or_click(inputs: &[INPUT], release: &INPUT) -> Result<()> {
    let inserted = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if inserted != inputs.len() as u32 {
        if inserted > 0 {
            unsafe {
                SendInput(&[*release], size_of::<INPUT>() as i32);
            }
        }
        anyhow::bail!(
            "SendInput inserted {inserted}/{} events; target delivery unconfirmed",
            inputs.len()
        );
    }
    Ok(())
}

fn absolute_coordinate(point: i32, start: i32, extent: i32) -> Option<i32> {
    if extent <= 1 || point < start || i64::from(point) >= i64::from(start) + i64::from(extent) {
        return None;
    }
    Some(((i64::from(point) - i64::from(start)) * 65535 / i64::from(extent - 1)) as i32)
}

fn crop_rectangle(
    frame_width: u32,
    frame_height: u32,
    bounds: RECT,
    origin: POINT,
    client_width: u32,
    client_height: u32,
) -> Option<(u32, u32)> {
    if i64::from(bounds.right) - i64::from(bounds.left) != i64::from(frame_width)
        || i64::from(bounds.bottom) - i64::from(bounds.top) != i64::from(frame_height)
    {
        return None;
    }
    let x = i64::from(origin.x) - i64::from(bounds.left);
    let y = i64::from(origin.y) - i64::from(bounds.top);
    if x < 0
        || y < 0
        || x + i64::from(client_width) > i64::from(frame_width)
        || y + i64::from(client_height) > i64::from(frame_height)
    {
        return None;
    }
    Some((x as u32, y as u32))
}

fn log(writer: &mut AsyncLog, event: &str, details: Value) -> Result<()> {
    writer.record(event, details)
}

struct ReceivedRequest {
    request: Request,
    received_at: Instant,
    received_us: u64,
}
struct ConnectionIo {
    requests: Receiver<ReceivedRequest>,
    outbox: Arc<Outbox>,
    control: DemoStream,
    failed: Arc<Mutex<Option<String>>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}
impl ConnectionIo {
    fn start(
        stream: DemoStream,
        wake: Arc<Signal>,
        origin: Instant,
        log: &AsyncLog,
        compress: bool,
        video: anyremote_probe::video_wire::Config,
    ) -> Result<Self> {
        let control = stream.control_handle();
        let (mut reader, mut writer) = stream.split();
        reader.set_read_timeout(None)?;
        let (requests_tx, requests) = mpsc::sync_channel(32);
        let failed = Arc::new(Mutex::new(None));
        let outbox = Outbox::new(64);
        outbox.set_frame_window(if video.adaptive_in_flight {
            control.rtt().map_or(video.max_in_flight, |rtt| {
                quic_transport::frame_window(video.max_in_flight, video.max_fps, rtt)
            })
        } else {
            video.max_in_flight
        });
        let frame_credits = outbox.clone();
        let clock_reply = Arc::new(Mutex::new(
            None::<anyremote_probe::frame_latency::ClockReply>,
        ));
        let incoming_clock = clock_reply.clone();
        let capture_clock = anyremote_probe::frame_latency::CaptureClock::new(origin)?;
        let fail = failed.clone();
        let signal = wake.clone();
        let shutdown = control.control_handle();
        let reader = thread::Builder::new()
            .name("app-input-reader".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    loop {
                        let request = match remote_wire::read_client_message(&mut reader)? {
                            remote_wire::ClientMessage::Input(request) => request,
                            remote_wire::ClientMessage::FrameAck(ack) => {
                                let server_receive_us = elapsed_us(origin);
                                if video.adaptive_in_flight
                                    && let Some(rtt) = reader.rtt()
                                {
                                    frame_credits.set_frame_window(quic_transport::frame_window(
                                        video.max_in_flight,
                                        video.max_fps,
                                        rtt,
                                    ));
                                }
                                frame_credits.acknowledge_frame(ack.decoded_frame)?;
                                *incoming_clock.lock().unwrap() =
                                    Some(anyremote_probe::frame_latency::ClockReply {
                                        client_send_us: ack.client_send_us,
                                        server_receive_us,
                                    });
                                continue;
                            }
                        };
                        requests_tx
                            .try_send(ReceivedRequest {
                                request,
                                received_at: Instant::now(),
                                received_us: elapsed_us(origin),
                            })
                            .map_err(|error| anyhow::anyhow!("input queue unavailable: {error}"))?;
                        signal.notify(INPUT);
                    }
                })();
                *fail.lock().unwrap() =
                    result.err().map(|error| format!("input reader: {error:#}"));
                signal.notify(CLOSED);
                let _ = shutdown.shutdown();
            })
            .context("start input reader")?;
        let fail = failed.clone();
        let signal = wake;
        let shutdown = control.control_handle();
        let outgoing = outbox.clone();
        let logs = log.sender();
        let writer_result = thread::Builder::new()
            .name("app-response-writer".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let mut codec=anyremote_probe::video_wire::Writer::new(video)?;
                    while let Some(mut message) = outgoing.take() {
                        if let Some(timing) = &mut message.response.host_timing {
                            timing.wgc_timestamp_us = capture_clock.source_us(message.response.timestamp_100ns);
                            timing.clock_reply = clock_reply.lock().unwrap().take();
                            timing.write_started_us = elapsed_us(origin);
                        }
                        // Best-effort phase evidence distinguishes a blocked
                        // encoder/socket from input processing. Never wait for
                        // logging or change connection behavior if it is full.
                        let _ = AsyncLog::send(
                            &logs,
                            origin,
                            "response_write_started",
                            json!({
                                "kind":message.response.kind,"seq":message.response.seq,
                                "frame_id":message.response.frame_id,
                                "surface":message.response.surface,
                                "geometry_generation":message.response.geometry.as_ref().map(|g|g.generation),
                                "viewport_generation":message.response.geometry.as_ref().map(|g|g.applied_viewport_request_generation),
                                "pixel_bytes":message.pixels.len(),
                            }),
                        );
                        let stats=remote_wire::write_video_response(
                            &mut codec,
                            &mut writer,
                            &message.response,
                            &message.pixels,
                            compress,
                        )?;
                        let mut metadata = json!(message.response);
                        metadata["ime"] = message.response.ime.as_ref()
                            .map_or(serde_json::Value::Null, |context| context.diagnostic());
                        AsyncLog::send(
                            &logs,
                            origin,
                            "response",
                            json!({
                                "response":metadata,
                                "write_completed_us":elapsed_us(origin),
                                "pixel_bytes":stats.raw_bytes,"wire_bytes":stats.wire_bytes,"encode_us":stats.encode_us,"compressed":stats.compressed,
                                "video":stats,
                            }),
                        )?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    *fail.lock().unwrap() = Some(format!("response writer: {error:#}"));
                    signal.notify(CLOSED);
                    let _ = shutdown.shutdown();
                    outgoing.close();
                }
            });
        let writer = match writer_result {
            Ok(writer) => writer,
            Err(error) => {
                let _ = control.shutdown();
                let _ = reader.join();
                return Err(error).context("start response writer");
            }
        };
        Ok(Self {
            requests,
            outbox,
            control,
            failed,
            reader: Some(reader),
            writer: Some(writer),
        })
    }
    fn error(&self) -> String {
        self.failed
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "connection closed".into())
    }
}
impl Drop for ConnectionIo {
    fn drop(&mut self) {
        self.outbox.close();
        let _ = self.control.shutdown();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

struct CapturedUpdate {
    stages: Option<anyremote_probe::capture_timing::CaptureTiming>,
    geometry: CaptureGeometry,
    frame: std::result::Result<CapturedFrame, String>,
    began_us: u64,
    completed_us: u64,
}
struct CapturePump {
    pending: Arc<Mutex<Option<CapturedUpdate>>>,
    requested: Arc<Mutex<Option<CaptureGeometry>>>,
    stopped: Arc<AtomicBool>,
    wake: Arc<host_events::MessageWake>,
    worker: Option<JoinHandle<()>>,
}
impl CapturePump {
    fn start(
        hwnd: HWND,
        pid: u32,
        host_wake: Arc<Signal>,
        origin: Instant,
        native_revision: Arc<AtomicU64>,
        full_window: bool,
        max_fps: u16,
    ) -> Result<Self> {
        let mut fallback_pacer = anyremote_probe::frame_pacing::FramePacer::new(max_fps)?;
        let hwnd_value = hwnd.0 as usize;
        let pending = Arc::new(Mutex::new(None));
        let requested = Arc::new(Mutex::new(None::<CaptureGeometry>));
        let stopped = Arc::new(AtomicBool::new(false));
        let wake = host_events::MessageWake::new()?;
        let slot = pending.clone();
        let commands = requested.clone();
        let stop = stopped.clone();
        let signal = wake.clone();
        let worker = thread::Builder::new()
            .name("app-wgc-capture".into())
            .spawn(move || {
                let hwnd = HWND(hwnd_value as *mut _);
                let mut current: Option<CaptureGeometry> = None;
                let mut capture: Option<WindowCapture> = None;
                let mut pending_deadline = None;
                loop {
                    if let Err(error) = signal.wait_until(pending_deadline.take()) {
                        if let Some(spec) = current.take() {
                            *slot.lock().unwrap() = Some(CapturedUpdate {
                                stages: None,
                                geometry: spec,
                                frame: Err(format!("{error:#}")),
                                began_us: elapsed_us(origin),
                                completed_us: elapsed_us(origin),
                            });
                        }
                        host_wake.notify(FRAME);
                        return;
                    }
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    // One slot coalesces resize storms. Rebuild only the newest
                    // requested epoch; never queue one capture session per resize.
                    let newest_geometry = { commands.lock().unwrap().take() };
                    if let Some(spec) = newest_geometry {
                        let same_epoch = current
                            .as_ref()
                            .is_some_and(|old| old.info.generation == spec.info.generation);
                        if same_epoch && capture.is_some() {
                            current = Some(spec);
                            signal.notify();
                            continue;
                        }
                        capture.take();
                        current = Some(spec.clone());
                        let arrived = signal.clone();
                        match WindowCapture::new_rate_limited(hwnd, max_fps, move || {
                            arrived.notify()
                        }) {
                            Ok(session) => {
                                capture = Some(session);
                                signal.notify();
                            }
                            Err(error) => {
                                *slot.lock().unwrap() = Some(CapturedUpdate {
                                    stages: None,
                                    geometry: spec,
                                    frame: Err(format!("{error:#}")),
                                    began_us: elapsed_us(origin),
                                    completed_us: elapsed_us(origin),
                                });
                                host_wake.notify(FRAME);
                                continue;
                            }
                        }
                    }
                    let (Some(spec), Some(capture)) = (&current, &mut capture) else {
                        continue;
                    };
                    // Only the unsupported-WGC fallback needs a timed wait.
                    // Leave the newest frame in the pool until it is due; its
                    // deadline survives even if the source becomes static.
                    // Geometry/closure commands and native messages still wake us.
                    if !capture.has_native_rate_control()
                        && let Some(deadline) = fallback_pacer.deadline(Instant::now())
                    {
                        pending_deadline = Some(deadline);
                        continue;
                    }
                    let began_us = elapsed_us(origin);
                    let mut stages = None;
                    let result = (|| -> Result<Option<CapturedFrame>> {
                        let before = app_surfaces::capture_geometry(hwnd, pid, full_window)?;
                        let revision = native_revision.load(Ordering::Acquire);
                        let same = if full_window {
                            before.same_surface(&spec.native)
                        } else {
                            before == spec.native
                        };
                        if !same || revision != spec.native_revision {
                            host_wake.notify(CONTEXT);
                            return Ok(None);
                        }
                        let Some(frame) = capture.try_latest_image(!full_window)? else {
                            return Ok(None);
                        };
                        fallback_pacer.captured(Instant::now());
                        let crop_started = Instant::now();
                        let mut target = Target::new(hwnd_value, pid)?;
                        target.full_window = full_window;
                        let frame = target.crop(frame)?;
                        let mut measured = capture.last_timing();
                        measured.crop_us = crop_started.elapsed().as_micros() as u64;
                        stages = Some(measured);
                        let after = app_surfaces::capture_geometry(hwnd, pid, full_window)?;
                        let revision = native_revision.load(Ordering::Acquire);
                        let accepts = if full_window {
                            spec.accepts_surface(revision, &after, frame.width, frame.height)
                        } else {
                            spec.accepts(
                                spec.info.generation,
                                revision,
                                &after,
                                frame.width,
                                frame.height,
                            )
                        };
                        if !accepts {
                            host_wake.notify(CONTEXT);
                            return Ok(None);
                        }
                        Ok(Some(frame))
                    })();
                    let frame = match result {
                        Ok(Some(frame)) => Ok(frame),
                        Ok(None) => continue,
                        Err(error) => Err(format!("{error:#}")),
                    };
                    // A newer command supersedes even a completed old GPU readback.
                    if commands.lock().unwrap().is_some() {
                        signal.notify();
                        continue;
                    }
                    *slot.lock().unwrap() = Some(CapturedUpdate {
                        stages,
                        geometry: spec.clone(),
                        frame,
                        began_us,
                        completed_us: elapsed_us(origin),
                    });
                    host_wake.notify(FRAME);
                }
            })
            .context("start geometry-aware WGC worker")?;
        Ok(Self {
            pending,
            requested,
            stopped,
            wake,
            worker: Some(worker),
        })
    }
    fn set_geometry(&self, geometry: CaptureGeometry) {
        *self.pending.lock().unwrap() = None;
        *self.requested.lock().unwrap() = Some(geometry);
        self.wake.notify();
    }
    fn take(&self) -> Option<CapturedUpdate> {
        self.pending.lock().unwrap().take()
    }
    fn retire(&mut self) -> Option<JoinHandle<()>> {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify();
        self.worker.take()
    }
}

impl Drop for CapturePump {
    fn drop(&mut self) {
        if let Some(worker) = self.retire() {
            let _ = worker.join();
        }
    }
}

struct Host {
    ime_path: Option<PathBuf>,
    ime: Option<remote_ime::RemoteIme>,
    compress: bool,
    surfaces: app_surfaces::Surfaces,
    input_target: Option<Target>,
    active_surface: Option<remote_wire::SurfaceKey>,
    agent_path: Option<PathBuf>,
    agent: Option<window_agent::Agent>,
    gestures: pointer_gesture::Gestures,
    target: Target,
    deadline: Instant,
    frame_id: u64,
    requests: u64,
    input_accepted: u64,
    out: PathBuf,
    log: AsyncLog,
    origin: Instant,
    wake: Arc<Signal>,
    watch_alive: Arc<AtomicBool>,
    native_geometry_revision: Arc<AtomicU64>,
    geometry: Option<CaptureGeometry>,
    next_geometry_generation: u64,
    geometry_unavailable: bool,
    latest_viewport: Option<ViewportSpec>,
    reconcile_first_surface: bool,
    sync_remote_display: bool,
    remote_display_index: Option<u32>,
    microphone_endpoint: Option<String>,
    pointer: PointerLease,
    keyboard: KeyboardLease,
    unicode: UnicodeLease,
    text_style: TextStyleReader,
    text_style_status: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self
            .pointer
            .cancel(self.input_target.as_ref().unwrap_or(&self.target));
        let _ = self.unicode.release();
        let _ = self.keyboard.release();
    }
}

impl Host {
    fn select_input_surface(&mut self, key: Option<remote_wire::SurfaceKey>) -> Result<()> {
        let target = key.map(|key| self.surfaces.target(key)).transpose()?;
        if self.active_surface != key {
            ensure!(
                !self.pointer.state.any() && self.unicode.pending.is_none(),
                "finish owned input before switching windows"
            );
            self.input_target = target;
            self.active_surface = key;
        } else if key.is_some() {
            self.input_target = target;
        }
        Ok(())
    }

    fn publish_surfaces(
        &mut self,
        outbox: &Outbox,
        seq: u64,
        frames: Vec<(remote_wire::SurfaceKey, CapturedUpdate)>,
        publish_metadata: bool,
        refresh_style: bool,
    ) -> Result<()> {
        let mut frames = frames
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let roster = self.surfaces.roster();
        let pointer_state = self.pointer_snapshot();
        for entry in self.surfaces.entries.values_mut() {
            let captured = frames.remove(&entry.info.key);
            if captured.is_none() && !publish_metadata {
                continue;
            }
            // A STYLE wake is a completed asynchronous query. Drain it without
            // invalidating the result and starting that same query again.
            let style = entry.style.sample_event(entry.ready, refresh_style);
            let (cursor, native_caret) = if entry.ready {
                Target::new(entry.info.hwnd as usize, entry.info.pid)
                    .and_then(|mut target| {
                        target.full_window = true;
                        target.pointer_and_caret()
                    })
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            let caret = native_caret.or_else(|| {
                entry.style.caret().and_then(|mut caret| {
                    // A transient popup can close between discovery and this read.
                    let g = NativeGeometry::read(HWND(entry.info.hwnd as *mut _), entry.info.pid)
                        .ok()?;
                    caret.x += g.client[0] - entry.geometry.native.client[0];
                    caret.y += g.client[1] - entry.geometry.native.client[1];
                    Some(caret)
                })
            });
            let mut timing = HostTiming::default();
            let (width, height, timestamp, pixels) = match captured {
                Some(captured) => {
                    timing.capture_stages = captured.stages.clone();
                    timing.capture_started_us = Some(captured.began_us);
                    timing.capture_completed_us = Some(captured.completed_us);
                    match captured.frame {
                        Ok(frame) => {
                            self.frame_id += 1;
                            (
                                frame.width,
                                frame.height,
                                frame.timestamp_100ns,
                                frame.into_pixels(),
                            )
                        }
                        Err(error) => {
                            log(
                                &mut self.log,
                                "auxiliary_capture_error",
                                json!({"key":entry.info.key,"error":error}),
                            )?;
                            (0, 0, 0, Default::default())
                        }
                    }
                }
                None => (0, 0, 0, Default::default()),
            };
            timing.queued_us = elapsed_us(self.origin);
            let mut geometry = entry.geometry.info.clone();
            geometry.pending_frame = !entry.ready;
            outbox.push(Outbound {
                response: Response {
                    ime: self.ime.as_ref().and_then(|ime| ime.context.clone()),
                    scene_revision: self.surfaces.revision,
                    surfaces: roster.clone(),
                    surface: Some(entry.info.key),
                    window: None,
                    pointer_state,
                    kind: ResponseKind::Update,
                    geometry: Some(geometry),
                    seq,
                    frame_id: self.frame_id,
                    width,
                    height,
                    timestamp_100ns: timestamp,
                    source_pid: self.target.pid,
                    source_hwnd: self.target.hwnd.0 as u64,
                    status: if entry.ready {
                        "streaming"
                    } else {
                        "waiting for auxiliary image"
                    }
                    .into(),
                    input_results: vec![],
                    keyboard_state: self.keyboard.snapshot(),
                    host_timing: Some(timing),
                    cursor,
                    caret,
                    text_style: style,
                },
                pixels,
            })?;
        }
        Ok(())
    }

    fn window_info(&self) -> Result<WindowInfo> {
        self.target.validate_identity()?;
        let g = window_placement::geometry(self.target.hwnd, self.target.pid)?;
        let mut title = [0u16; 1024];
        let length = unsafe { GetWindowTextW(self.target.hwnd, &mut title) }.max(0) as usize;
        let caption =
            unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CYCAPTION, g.dpi) };
        Ok(WindowInfo {
            enabled: unsafe { IsWindowEnabled(self.target.hwnd).as_bool() },
            mode: if g.minimized {
                WindowMode::Minimized
            } else if g.maximized {
                WindowMode::Maximized
            } else {
                WindowMode::Normal
            },
            applied_layout_generation: self.latest_viewport.map_or(0, |v| v.request_generation),
            title: String::from_utf16_lossy(&title[..length]),
            system_caption: g.style & WS_CAPTION.0 == WS_CAPTION.0
                && !g.minimized
                && g.client.top - g.window.top >= caption,
            can_minimize: g.style & WS_MINIMIZEBOX.0 != 0,
            can_maximize: g.style & WS_MAXIMIZEBOX.0 != 0,
            resizable: g.style & WS_THICKFRAME.0 != 0,
        })
    }
    fn pointer_snapshot(&mut self) -> remote_wire::PointerState {
        let origin = self
            .input_target
            .as_ref()
            .unwrap_or(&self.target)
            .client_geometry()
            .map(|(p, _, _)| [p.x, p.y])
            .unwrap_or([0, 0]);
        if let Some(g) = &mut self.gestures.active {
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let native_loop = unsafe {
                GetGUIThreadInfo(
                    GetWindowThreadProcessId(
                        self.input_target.as_ref().unwrap_or(&self.target).hwnd,
                        None,
                    ),
                    &mut gui,
                )
                .is_ok()
            } && gui.flags.contains(GUI_INMOVESIZE)
                && gui.hwndMoveSize == self.input_target.as_ref().unwrap_or(&self.target).hwnd;
            // Only the root carrier hands native move/size to the client.
            // Auxiliary carriers follow the remote window while retaining the
            // same press across capture geometry revisions.
            if self.active_surface.is_none()
                && native_loop
                && self.pointer.state.bits() == remote_wire::MouseButton::Left.bit()
            {
                if g.hit == HTCAPTION as i32 || (g.hit == HTCLIENT as i32 && origin != g.origin) {
                    g.system_hit = Some(HTCAPTION as i32);
                } else if (HTLEFT as i32..=HTBOTTOMRIGHT as i32).contains(&g.hit) {
                    g.system_hit = Some(g.hit);
                }
            }
        }
        let mut state = self.gestures.snapshot(origin);
        state.buttons = self.pointer.state.bits();
        state.held = self.pointer.state.any();
        state
    }

    fn pointer_motion(&mut self, id: u64, dx: i32, dy: i32) -> Result<()> {
        ensure!(
            self.gestures.matches(id) && self.pointer.state.any(),
            "pointer gesture is no longer active"
        );
        self.input_target
            .as_ref()
            .unwrap_or(&self.target)
            .held_pointer_context(&self.keyboard)?;
        // Stop queued remote motion as soon as the native loop is confirmed.
        // The client will move its own window and finish this exact press.
        if self.pointer_snapshot().system_hit.is_some() {
            return Ok(());
        }
        let g = self.gestures.active.unwrap();
        let [x, y] = pointer_gesture::anchored_point(g.anchor, [dx, dy])
            .context("pointer coordinate overflow")?;
        let point = POINT { x, y };
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            GetGUIThreadInfo(
                GetWindowThreadProcessId(
                    self.input_target.as_ref().unwrap_or(&self.target).hwnd,
                    None,
                ),
                &mut gui,
            )?;
            ensure!(
                self.input_target
                    .as_ref()
                    .unwrap_or(&self.target)
                    .owns(gui.hwndCapture)
                    || (gui.hwndMoveSize
                        == self.input_target.as_ref().unwrap_or(&self.target).hwnd
                        && gui.flags.contains(GUI_INMOVESIZE))
                    || self
                        .input_target
                        .as_ref()
                        .unwrap_or(&self.target)
                        .owns(WindowFromPoint(point)),
                "drag left its target without capture"
            );
            let dx = absolute_coordinate(
                x,
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
            )
            .context("drag outside virtual display")?;
            let dy = absolute_coordinate(
                y,
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
            .context("drag outside virtual display")?;
            let event = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        ..Default::default()
                    },
                },
            };
            ensure!(
                SendInput(&[event], size_of::<INPUT>() as i32) == 1,
                "drag movement rejected"
            );
        }
        Ok(())
    }

    fn finish_pointer(&mut self, id: u64, cancel: bool) -> Result<()> {
        ensure!(
            self.gestures.matches(id),
            "pointer finish belongs to an inactive gesture"
        );
        if cancel {
            self.pointer
                .cancel(self.input_target.as_ref().unwrap_or(&self.target))?;
        } else {
            self.pointer.release()?;
        }
        self.gestures.finish();
        Ok(())
    }

    fn cleanup_owned_input(&mut self) -> Result<()> {
        // Try all three even when one fails. Release partial Unicode before
        // physical modifiers; never send cleanup to a secure desktop.
        let pointer = self
            .pointer
            .cancel(self.input_target.as_ref().unwrap_or(&self.target));
        if !self.pointer.state.any() {
            self.gestures.finish();
        }
        let unicode = self.unicode.release();
        let keyboard = self.keyboard.release();
        let ime = self.ime.as_mut().map(|ime| ime.cancel()).transpose();
        pointer.and(unicode).and(keyboard).and(ime.map(|_| ()))
    }
    fn guard_owned_pointer(&mut self) -> Result<()> {
        if !self.watch_alive.load(Ordering::Acquire) {
            let cleanup = self.cleanup_owned_input();
            anyhow::bail!(
                "native event observer stopped; input disabled; cleanup_error={:?}",
                cleanup.err().map(|error| format!("{error:#}"))
            );
        }
        self.unicode
            .release()
            .context("finish pending Unicode release before accepting new events")?;
        if !self.keyboard.synchronized && !self.keyboard.owned.is_empty() {
            self.keyboard
                .release()
                .context("finish pending keyboard releases before accepting new events")?;
        }
        if !self.keyboard.owned.is_empty()
            && let Err(error) = self.keyboard_family_context()
        {
            self.cleanup_owned_input()
                .context("release owned input after keyboard context changed")?;
            log(
                &mut self.log,
                "keyboard_cancelled_context_change",
                json!({"reason":format!("{error:#}"),"keyboard_state":self.keyboard.snapshot()}),
            )?;
        }
        if self.pointer.state.any()
            && let Err(error) = self
                .input_target
                .as_ref()
                .unwrap_or(&self.target)
                .held_pointer_context(&self.keyboard)
        {
            self.cleanup_owned_input()
                .context("cancel owned pointer after foreground/capture context changed")?;
            log(
                &mut self.log,
                "pointer_cancelled_context_change",
                json!({"reason":format!("{error:#}")}),
            )?;
        }
        Ok(())
    }

    fn keyboard_family_context(&self) -> Result<()> {
        // Opening a modal can disable its owner before discovery or WGC publishes
        // the new surface. Keyboard ownership belongs to this APP connection.
        // Check native membership now; never wait for a captured image to send UP.
        self.target.validate_identity()?;
        ensure_unlocked()?;
        let foreground = unsafe { GetForegroundWindow() };
        if foreground == self.target.hwnd {
            // Windows disables a modal's owner before activating the dialog.
            // Keep ownership through that interval; new DOWN still validates
            // enabled state and focus independently in Target::apply.
            return Ok(());
        }
        app_surfaces::validate_foreground_family(&self.target, foreground)
    }

    fn serve(&mut self, stream: DemoStream, token: &str, listener: &DemoListener) -> Result<()> {
        self.cleanup_owned_input()
            .context("finish owned input cleanup before accepting another client")?;
        ensure!(
            self.watch_alive.load(Ordering::Acquire),
            "native event observer is unavailable"
        );
        let control = stream.control_handle();
        let result = self.serve_connection(stream, token, listener);
        let _ = control.shutdown();
        let cleanup = self.cleanup_owned_input();
        if let Err(error) = &cleanup {
            log(
                &mut self.log,
                "input_cleanup_pending",
                json!({"error":format!("{error:#}")}),
            )?;
        }
        result.and(cleanup)
    }

    fn serve_connection(
        &mut self,
        mut stream: DemoStream,
        token: &str,
        listener: &DemoListener,
    ) -> Result<()> {
        stream.set_timeouts(Duration::from_secs(5))?;
        let hello = remote_wire::read_session_hello(&mut stream)?;
        ensure!(hello.token == token, "client authentication failed");
        self.target.validate()?;
        ensure_unlocked()?;
        // Pair a second socket on the already registered service. A fresh
        // connection nonce prevents attaching a stale audio socket to a new
        // visual lease. The audio worker cannot outlive this visual connection.
        let _audio = if let Some(session) = hello.audio_session.as_ref() {
            // Hyper-V's small connection backlog must be consumed before the
            // client opens its next socket. Confirm acceptance explicitly.
            std::io::Write::write_all(&mut stream, b"A")?;
            let mut audio = stream.accept_peer(listener, Duration::from_secs(5))?;
            let pair = remote_wire::read_session_hello(&mut audio)?;
            ensure!(
                pair.token == token
                    && pair.audio_session.as_deref() == Some(session.as_str())
                    && !pair.microphone
                    && !pair.passkey
                    && !pair.exchange,
                "Audio channel authentication or session mismatch"
            );
            self.target.validate()?;
            remote_wire::write_pairing_ready(&mut audio)?;
            Some(audio_stream::host(
                audio,
                self.target.pid,
                self.target.hwnd.0 as u64,
            )?)
        } else {
            None
        };
        let _microphone = if hello.microphone {
            ensure!(
                hello.audio_session.is_some(),
                "Microphone requires a paired visual session"
            );
            std::io::Write::write_all(&mut stream, b"M")?;
            let mut mic = stream.accept_peer(listener, Duration::from_secs(5))?;
            let pair = remote_wire::read_session_hello(&mut mic)?;
            ensure!(
                pair.token == token
                    && pair.audio_session == hello.audio_session
                    && pair.microphone
                    && !pair.passkey
                    && !pair.exchange,
                "Microphone channel authentication or session mismatch"
            );
            remote_wire::write_pairing_ready(&mut mic)?;
            Some(microphone::receive(mic, self.microphone_endpoint.clone())?)
        } else {
            None
        };
        let _passkeys = if hello.passkey {
            std::io::Write::write_all(&mut stream, b"P")?;
            let mut socket = stream.accept_peer(listener, Duration::from_secs(5))?;
            let pair = remote_wire::read_session_hello(&mut socket)?;
            ensure!(
                pair.token == token
                    && pair.audio_session == hello.audio_session
                    && pair.passkey
                    && !pair.microphone
                    && !pair.exchange,
                "Passkey channel authentication or session mismatch"
            );
            remote_wire::write_pairing_ready(&mut socket)?;
            match system_passkey::host(socket) {
                Ok(session) => Some(session),
                Err(error) => {
                    log(
                        &mut self.log,
                        "passkey_unavailable",
                        json!({"error":format!("{error:#}")}),
                    )?;
                    None
                }
            }
        } else {
            None
        };
        let _exchange = if hello.exchange {
            std::io::Write::write_all(&mut stream, b"X")?;
            let mut socket = stream.accept_peer(listener, Duration::from_secs(5))?;
            let pair = remote_wire::read_session_hello(&mut socket)?;
            ensure!(
                pair.token == token
                    && pair.audio_session == hello.audio_session
                    && pair.exchange
                    && !pair.passkey
                    && !pair.microphone,
                "Clipboard channel authentication or session mismatch"
            );
            remote_wire::write_pairing_ready(&mut socket)?;
            Some(anyremote_probe::exchange_stream::host(socket)?)
        } else {
            None
        };
        self.keyboard = KeyboardLease::default();
        self.gestures = pointer_gesture::Gestures::default();
        // Old connection worker threads are joined before their pending wake bits
        // are cleared. Native context is validated again before every injection.
        self.wake.wait(Some(Instant::now()));
        let io = ConnectionIo::start(
            stream,
            self.wake.clone(),
            self.origin,
            &self.log,
            self.compress,
            hello.video,
        )?;
        let capture = CapturePump::start(
            self.target.hwnd,
            self.target.pid,
            self.wake.clone(),
            self.origin,
            self.native_geometry_revision.clone(),
            false,
            hello.video.max_fps,
        )?;
        self.surfaces.clear();
        self.surfaces.max_fps = hello.video.max_fps;
        self.input_target = None;
        self.active_surface = None;
        self.geometry = None;
        self.latest_viewport = None;
        self.reconcile_first_surface = false;
        if let Some(path) = &self.agent_path {
            self.agent = Some(window_agent::Agent::attach(
                self.target.hwnd,
                self.target.pid,
                path,
            )?);
        }
        if let Some(path) = &self.ime_path {
            let wake = self.wake.clone();
            match remote_ime::RemoteIme::attach(
                self.target.hwnd,
                self.target.pid,
                path,
                Arc::new(move || wake.notify(host_events::IME)),
            ) {
                Ok(ime) => self.ime = Some(ime),
                Err(error) => log(
                    &mut self.log,
                    "ime_unavailable",
                    json!({"error":format!("{error:#}")}),
                )?,
            }
        }
        let mut placement =
            window_placement::PlacementLease::new(self.target.hwnd, self.target.pid);
        self.refresh_geometry(&capture, &mut placement, true)?;
        self.surfaces
            .refresh(&self.target, self.wake.clone(), self.origin)?;
        let result = (|| -> Result<()> {
            log(
                &mut self.log,
                "connected",
                json!({"protocol":remote_wire::PROTOCOL,"video":hello.video}),
            )?;
            let mut sequence = None;
            let mut last_request = Instant::now();
            self.publish_update(&io.outbox, 0, None, true)?;
            loop {
                let held = self.pointer.state.any()
                    || !self.keyboard.owned.is_empty()
                    || self.unicode.pending.is_some();
                let deadline = if held {
                    self.deadline.min(last_request + Duration::from_secs(5))
                } else {
                    self.deadline
                };
                let events = self.wake.wait(Some(deadline));
                if Instant::now() >= self.deadline {
                    return Ok(());
                }
                ensure!(
                    !held || last_request.elapsed() < Duration::from_secs(5),
                    "held-input liveness deadline expired"
                );
                ensure!(events & CLOSED == 0, "{}", io.error());
                self.guard_owned_pointer()?;
                let geometry_changed = self.refresh_geometry(&capture, &mut placement, false)?;
                let scene_changed = if geometry_changed || events & host_events::SURFACES != 0 {
                    self.surfaces
                        .refresh(&self.target, self.wake.clone(), self.origin)?
                } else {
                    false
                };
                let mut inputs_processed = false;
                // Native context events and input take precedence over image
                // work. No GPU, image compression, or socket write runs here.
                while let Ok(received) = io.requests.try_recv() {
                    ensure!(
                        sequence.is_none_or(|last| received.request.seq > last),
                        "replayed or unordered request"
                    );
                    sequence = Some(received.request.seq);
                    last_request = received.received_at;
                    let had_events = !received.request.events.is_empty();
                    let ack = self.process_request(received, &mut placement, &capture)?;
                    let _ = log(
                        &mut self.log,
                        "input_processed",
                        json!({
                            "seq":ack.seq,
                            "geometry_generation":ack.geometry.as_ref().map(|g|g.generation),
                            "viewport_generation":ack.geometry.as_ref().map(|g|g.applied_viewport_request_generation),
                            "host_timing":ack.host_timing,
                        }),
                    );
                    io.outbox.push(Outbound {
                        response: ack,
                        pixels: Default::default(),
                    })?;
                    self.requests += 1;
                    inputs_processed |= had_events;
                }
                if (events & (host_events::IME | CONTEXT) != 0
                    || inputs_processed
                    || geometry_changed)
                    && let Some(ime) = &mut self.ime
                {
                    ime.refresh(events & CONTEXT != 0 || inputs_processed || geometry_changed);
                }
                let auxiliary_frames = self.surfaces.take_frames();
                let auxiliary_changed = !auxiliary_frames.is_empty();
                let frame = capture.take();
                if inputs_processed
                    || geometry_changed
                    || scene_changed
                    || auxiliary_changed
                    || frame.is_some()
                    || events & (CONTEXT | STYLE | host_events::IME) != 0
                {
                    self.publish_update(
                        &io.outbox,
                        sequence.unwrap_or(0),
                        frame,
                        inputs_processed || events & CONTEXT != 0,
                    )?;
                }
                self.publish_surfaces(
                    &io.outbox,
                    sequence.unwrap_or(0),
                    auxiliary_frames,
                    inputs_processed
                        || geometry_changed
                        || scene_changed
                        || events & (CONTEXT | STYLE | host_events::IME) != 0,
                    inputs_processed || events & CONTEXT != 0,
                )?;
            }
        })();
        // Always release before joining capture/transport threads. In particular,
        // a stalled GPU readback must not delay releasing this connection's keys.
        let cleanup = self.cleanup_owned_input();
        drop(self.ime.take());
        drop(self.agent.take());
        if cleanup.is_ok() && self.sync_remote_display {
            // The lab session owner saved placement before the OS attached the
            // remote display. It restores after returning to the console, whose
            // monitor and DPI do not exist in this remote display topology.
            log(
                &mut self.log,
                "placement_restore_deferred",
                json!({"owner":"lab remote-session runner","reason":"return to console before restoring the pre-session window geometry"}),
            )?;
        } else if cleanup.is_ok() {
            let restored = placement.restore();
            log(
                &mut self.log,
                "placement_restore",
                json!({"restored":restored.as_ref().ok(),"error":restored.err().map(|error|format!("{error:#}"))}),
            )?;
        }
        log(
            &mut self.log,
            "connection_cleanup",
            json!({"stage":"transport"}),
        )?;
        drop(io);
        log(
            &mut self.log,
            "connection_cleanup",
            json!({"stage":"auxiliary_captures"}),
        )?;
        self.surfaces.clear();
        log(
            &mut self.log,
            "connection_cleanup",
            json!({"stage":"root_capture"}),
        )?;
        drop(capture);
        log(
            &mut self.log,
            "connection_cleanup",
            json!({"stage":"complete"}),
        )?;
        result.and(cleanup)
    }

    fn install_geometry(
        &mut self,
        capture: &CapturePump,
        native: NativeGeometry,
        applied: Option<(ViewportSpec, window_placement::ViewportApplied)>,
    ) -> Result<()> {
        self.next_geometry_generation = self
            .next_geometry_generation
            .checked_add(1)
            .context("source geometry generation exhausted")?;
        let mut geometry = CaptureGeometry::new(
            native,
            self.native_geometry_revision.load(Ordering::Acquire),
            self.next_geometry_generation,
            self.geometry.as_ref().map(|v| &v.info),
        );
        if let Some((spec, applied)) = applied {
            geometry.info.applied_viewport_request_generation = spec.request_generation;
            geometry.info.requested_client_dpi = spec.client_dpi;
            geometry.info.constrained = applied.constrained;
            geometry.info.dpi_mismatch = geometry.native.dpi != spec.client_dpi;
            geometry.info.detail = applied.detail;
        }
        log(
            &mut self.log,
            "source_geometry",
            json!({"geometry":geometry.info,"native_revision":geometry.native_revision}),
        )?;
        capture.set_geometry(geometry.clone());
        let _ = log(
            &mut self.log,
            "geometry_installed",
            json!({
                "geometry_generation":geometry.info.generation,
                "viewport_generation":geometry.info.applied_viewport_request_generation,
                "native_revision":geometry.native_revision,
            }),
        );
        self.geometry = Some(geometry);
        self.geometry_unavailable = false;
        Ok(())
    }

    fn refresh_geometry(
        &mut self,
        capture: &CapturePump,
        placement: &mut window_placement::PlacementLease,
        force: bool,
    ) -> Result<bool> {
        let mut native = match NativeGeometry::read(self.target.hwnd, self.target.pid) {
            Ok(value) => value,
            Err(_) => {
                let changed = !self.geometry_unavailable;
                self.geometry_unavailable = true;
                if let Some(geometry) = &mut self.geometry {
                    geometry.info.pending_frame = true;
                }
                if self.pointer.state.any()
                    || !self.keyboard.owned.is_empty()
                    || self.unicode.pending.is_some()
                {
                    self.cleanup_owned_input()?;
                }
                return Ok(changed);
            }
        };
        let revision = self.native_geometry_revision.load(Ordering::Acquire);
        let changed = force
            || self.geometry_unavailable
            || self
                .geometry
                .as_ref()
                .is_none_or(|g| g.changed(&native, revision));
        if !changed {
            return Ok(false);
        }
        if self.pointer.state.any()
            && self.gestures.active.is_some()
            && let Some(geometry) = &mut self.geometry
            && geometry.native.same_surface(&native)
        {
            // Pure translation changes the screen anchor, not the image identity.
            // Keep an owned drag alive; crop offsets and DPI are unchanged.
            geometry.native = native;
            geometry.native_revision = revision;
            capture.set_geometry(geometry.clone());
            return Ok(true);
        }
        // A source reflow invalidates any gesture tied to the old pixel geometry.
        if self.pointer.state.any()
            || !self.keyboard.owned.is_empty()
            || self.unicode.pending.is_some()
        {
            self.cleanup_owned_input()?;
        }
        let mut applied = None;
        // Chromium may apply its WM_DPICHANGED layout after our SetWindowPos,
        // even after GetDpiForWindow already reports the new DPI. Permit one
        // event-driven correction before accepting the first new surface.
        let late_layout = self.reconcile_first_surface
            && self
                .geometry
                .as_ref()
                .is_some_and(|g| g.info.constrained || !g.native.same_surface(&native));
        if (late_layout
            || self
                .geometry
                .as_ref()
                .is_some_and(|g| g.native.dpi != native.dpi))
            && let Some(spec) = self.latest_viewport
            && ensure_unlocked().is_ok()
            && self.window_info()?.mode == spec.window_mode
        {
            self.reconcile_first_surface = false;
            self.update_window_agent(spec, native.dpi)?;
            placement.invalidate_viewport();
            let result = placement.apply_viewport(&placement_spec(spec))?;
            native = NativeGeometry::read(self.target.hwnd, self.target.pid)?;
            applied = Some((spec, result));
        }
        self.install_geometry(capture, native, applied)?;
        Ok(true)
    }

    fn apply_viewport(
        &mut self,
        spec: ViewportSpec,
        placement: &mut window_placement::PlacementLease,
        capture: &CapturePump,
    ) -> Result<()> {
        self.target.validate_identity()?;
        ensure_unlocked()?;
        ensure!(
            self.latest_viewport
                .is_none_or(|old| spec.request_generation > old.request_generation),
            "stale viewport request generation ignored"
        );
        ensure!(
            !self.pointer.state.any()
                && self.keyboard.owned.is_empty()
                && self.unicode.pending.is_none(),
            "release owned input before changing viewport"
        );
        for button in [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2] {
            ensure!(
                unsafe { GetAsyncKeyState(i32::from(button.0)) } >= 0,
                "local mouse button is held; viewport change rejected"
            );
        }
        if spec.window_mode == WindowMode::Minimized {
            self.reconcile_first_surface = false;
            placement.set_window_mode(WindowMode::Minimized)?;
            self.latest_viewport = Some(spec);
            self.refresh_geometry(capture, placement, true)?;
            return Ok(());
        }
        // Connecting to this APP or restoring its carrier is an explicit show
        // action in our dedicated remote session. A restored Chromium window
        // left behind another APP may stop rendering after a DPI change.
        // Do not reorder windows for ordinary resize or on the console path.
        let reveal_remote_app = self.sync_remote_display
            && (self.latest_viewport.is_none()
                || self.window_info()?.mode == WindowMode::Minimized);
        if self.sync_remote_display {
            let scale = if let Some(index) = self.remote_display_index {
                let scale = remote_display::request_monitor_dpi(index, spec.client_dpi)?;
                let monitor = window_placement::monitors()?
                    .into_iter()
                    .find(|m| m.monitor.left == index as i32 * 3840 && m.monitor.top == 0)
                    .context("assigned remote display is unavailable")?;
                let current = window_placement::geometry(self.target.hwnd, self.target.pid)?;
                if current.minimized {
                    placement.set_window_mode(WindowMode::Normal)?;
                }
                if current.monitor != monitor.monitor {
                    placement.move_to_monitor(&monitor)?;
                }
                scale
            } else {
                remote_display::request_dpi(spec.client_dpi)?
            };
            log(
                &mut self.log,
                "remote_display_scale_requested",
                json!({"dpi":spec.client_dpi,"scale_percent":scale,"display_index":self.remote_display_index,"viewport_generation":spec.request_generation}),
            )?;
        }
        let dpi = window_placement::geometry(self.target.hwnd, self.target.pid)?.dpi;
        self.update_window_agent(spec, dpi)?;
        let applied = placement.apply_viewport(&placement_spec(spec))?;
        if reveal_remote_app {
            window_activation::raise_preserving_topmost(self.target.hwnd, self.target.pid)?;
        }
        let native = NativeGeometry::read(self.target.hwnd, self.target.pid)?;
        self.latest_viewport = Some(spec);
        self.reconcile_first_surface = true;
        // Even a constrained/no-op viewport gets a new capture session and initial
        // image. A static APP cannot leave the client waiting for an absent redraw.
        self.install_geometry(capture, native, Some((spec, applied)))
    }

    fn update_window_agent(&self, spec: ViewportSpec, dpi: u32) -> Result<()> {
        if let Some(agent) = &self.agent {
            let scaled = |v: u32| {
                ((u64::from(v) * u64::from(dpi) + u64::from(spec.client_dpi / 2))
                    / u64::from(spec.client_dpi))
                .clamp(1, u64::from(remote_wire::MAX_DIMENSION)) as u32
            };
            agent.update(scaled(spec.physical_width), scaled(spec.physical_height))?;
        } else {
            ensure!(
                spec.window_mode != WindowMode::Maximized,
                "native maximize requires the window adapter"
            );
        }
        Ok(())
    }

    fn validate_pointer_geometry(&self, event: &InputEvent) -> Result<()> {
        let (generation, width, height) = match *event {
            InputEvent::Move {
                geometry_generation,
                width,
                height,
                ..
            }
            | InputEvent::Click {
                geometry_generation,
                width,
                height,
                ..
            }
            | InputEvent::PointerBegin {
                geometry_generation,
                width,
                height,
                ..
            }
            | InputEvent::Wheel {
                geometry_generation,
                width,
                height,
                ..
            } => (geometry_generation, width, height),
            _ => return Ok(()),
        };
        let geometry = self
            .geometry
            .as_ref()
            .context("source geometry has no frame yet")?;
        ensure!(
            !geometry.info.pending_frame && !self.geometry_unavailable,
            "source geometry is waiting for a fresh frame; pointer input rejected"
        );
        let live = NativeGeometry::read(self.target.hwnd, self.target.pid)?;
        ensure!(
            geometry.accepts(
                generation,
                self.native_geometry_revision.load(Ordering::Acquire),
                &live,
                width,
                height
            ),
            "stale source geometry generation; pointer input rejected"
        );
        Ok(())
    }

    fn process_request(
        &mut self,
        received: ReceivedRequest,
        placement: &mut window_placement::PlacementLease,
        capture: &CapturePump,
    ) -> Result<Response> {
        let input_started_us = elapsed_us(self.origin);
        self.guard_owned_pointer()?;
        let request = received.request;
        let mut input_results = Vec::with_capacity(request.events.len());
        let mut batch_halted = false;
        let mut events = request.events.iter().peekable();
        while let Some(event) = events.next() {
            if batch_halted {
                input_results.push(InputResult { accepted:false, detail:"remaining batch skipped after rejected input; reconcile keyboard state before retrying".into() });
                continue;
            }
            let (surface, event) = match event {
                InputEvent::Surface { key, event } => (Some(*key), event.as_ref()),
                event => (None, event),
            };
            if !matches!(
                event,
                InputEvent::CancelPointer
                    | InputEvent::KeyboardReset { .. }
                    | InputEvent::PointerFinish { .. }
                    | InputEvent::PointerButton { .. }
                    | InputEvent::KeyEvent { down: false, .. }
            ) && !(matches!(event, InputEvent::PointerMotion { .. })
                && surface.map(|s| s.id) == self.active_surface.map(|s| s.id))
                && let Err(error) = self.select_input_surface(surface)
            {
                batch_halted = true;
                let _ = self.cleanup_owned_input();
                input_results.push(InputResult {
                    accepted: false,
                    detail: bounded_input_detail(&format!("{error:#}")),
                });
                continue;
            }
            if let InputEvent::Text { utf16 } = *event {
                let mut units = vec![utf16];
                while let Some(next) = events.peek() {
                    let next = match next {
                        InputEvent::Surface { key, event } if Some(*key) == surface => {
                            event.as_ref()
                        }
                        event if surface.is_none() => event,
                        _ => break,
                    };
                    let InputEvent::Text { utf16 } = next else {
                        break;
                    };
                    units.push(*utf16);
                    events.next();
                }
                let outcome = self
                    .input_target
                    .as_ref()
                    .unwrap_or(&self.target)
                    .text_batch(&units, &self.keyboard, &mut self.unicode);
                let error = match outcome.result {
                    Ok(()) => None,
                    Err(error) => {
                        batch_halted = true;
                        let cleanup = self.cleanup_owned_input();
                        let detail = match privileged_input::last_error() {
                            Some(helper) => format!("{error:#}; input helper: {helper}"),
                            None => format!("{error:#}"),
                        };
                        log(
                            &mut self.log,
                            "unicode_batch_rejected",
                            json!({"units":units.len(),"accepted_complete_units":outcome.accepted_units,"error":detail,"cleanup_error":cleanup.err().map(|error|format!("{error:#}")),"unicode_cleanup_pending":self.unicode.pending.is_some()}),
                        )?;
                        Some(bounded_input_detail(&detail))
                    }
                };
                for index in 0..units.len() {
                    let accepted = index < outcome.accepted_units;
                    input_results.push(InputResult { accepted, detail:if accepted {
                        "Unicode DOWN/UP pair accepted; APP receipt and painting are asynchronous".into()
                    } else { error.clone().unwrap_or_else(|| "Unicode unit acceptance is unknown".into()) } });
                }
                self.input_accepted += outcome.accepted_units as u64;
                continue;
            }
            if self.keyboard.stale_event(event) {
                input_results.push(InputResult {
                    accepted: false,
                    detail: "stale keyboard epoch ignored without changing current owned keys"
                        .into(),
                });
                batch_halted = true;
                continue;
            }
            let gesture_id = match event {
                InputEvent::PointerMotion { gesture_id, .. }
                | InputEvent::PointerFinish { gesture_id, .. }
                | InputEvent::PointerButton { gesture_id, .. } => Some(*gesture_id),
                _ => None,
            };
            if let InputEvent::PointerButton {
                gesture_id,
                down: false,
                ..
            } = *event
                && self.gestures.already_finished(gesture_id)
                && !self.pointer.state.any()
            {
                input_results.push(InputResult {
                    accepted: true,
                    detail: "gesture was already released".into(),
                });
                self.input_accepted += 1;
                continue;
            }
            if gesture_id.is_some_and(|id| self.gestures.stale(id)) {
                input_results.push(InputResult {
                    accepted: false,
                    detail: "inactive pointer gesture ignored without changing current input"
                        .into(),
                });
                continue;
            }
            if let InputEvent::Ime { operation } = event {
                use anyremote_ime_bridge::model::Operation;
                let current = self
                    .ime
                    .as_ref()
                    .and_then(|ime| ime.context.as_ref())
                    .and_then(|c| c.composition);
                let stale = match operation {
                    Operation::Begin { composition, .. } => {
                        current.is_some_and(|id| id != *composition)
                    }
                    Operation::Update { composition, .. }
                    | Operation::Commit { composition, .. }
                    | Operation::Cancel { composition, .. } => current != Some(*composition),
                    _ => false,
                };
                if stale {
                    input_results.push(InputResult {
                        accepted: false,
                        detail: "stale IME transaction ignored".into(),
                    });
                    continue;
                }
            }
            let result = (|| -> Result<()> {
                if matches!(
                    event,
                    InputEvent::CancelPointer | InputEvent::KeyboardReset { .. }
                ) && let Some(ime) = &mut self.ime
                {
                    ime.cancel()?;
                }
                if let InputEvent::Ime { operation } = event {
                    if !matches!(
                        operation,
                        anyremote_ime_bridge::model::Operation::Cancel { .. }
                            | anyremote_ime_bridge::model::Operation::Abort { .. }
                    ) {
                        self.input_target
                            .as_ref()
                            .unwrap_or(&self.target)
                            .input_context(&self.keyboard)?;
                    }
                    return self
                        .ime
                        .as_mut()
                        .context("remote IME unavailable")?
                        .apply(operation.clone());
                }
                if let InputEvent::PointerMotion { gesture_id, dx, dy } = *event {
                    return self.pointer_motion(gesture_id, dx, dy);
                }
                if let InputEvent::PointerFinish { gesture_id, cancel } = *event {
                    return self.finish_pointer(gesture_id, cancel);
                }
                if let InputEvent::PointerButton { button, down, .. } = *event {
                    if down {
                        self.input_target
                            .as_ref()
                            .unwrap_or(&self.target)
                            .held_pointer_context(&self.keyboard)?;
                        self.pointer.press(button)?;
                    } else {
                        self.pointer.release_button(button)?;
                    }
                    if !self.pointer.state.any() {
                        self.gestures.finish();
                    }
                    return Ok(());
                }
                if let InputEvent::Viewport { spec } = *event {
                    return self.apply_viewport(spec, placement, capture);
                }
                if matches!(
                    event,
                    InputEvent::Move { .. }
                        | InputEvent::Click { .. }
                        | InputEvent::PointerBegin { .. }
                        | InputEvent::Wheel { .. }
                ) {
                    if let Some(key) = surface {
                        self.surfaces.target(key)?;
                    } else {
                        self.refresh_geometry(capture, placement, false)?;
                        self.validate_pointer_geometry(event)?;
                    }
                }
                if let InputEvent::PointerBegin {
                    x,
                    y,
                    width,
                    height,
                    ..
                }
                | InputEvent::Click {
                    x,
                    y,
                    width,
                    height,
                    ..
                } = *event
                    && !self.pointer.state.any()
                {
                    self.input_target
                        .as_ref()
                        .unwrap_or(&self.target)
                        .input_environment(&self.keyboard)?;
                    for button in [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2] {
                        ensure!(
                            unsafe { GetAsyncKeyState(i32::from(button.0)) } >= 0,
                            "local mouse button is held; window movement rejected"
                        );
                    }
                    if surface.is_none() && placement.ensure_point_visible(x, y, width, height)? {
                        log(
                            &mut self.log,
                            "placement_adjusted",
                            json!({"reason":"requested source pixel was outside all physical monitors"}),
                        )?;
                        self.refresh_geometry(capture, placement, true)?;
                        anyhow::bail!(
                            "source moved into the physical desktop; wait for its new geometry frame before clicking"
                        );
                    }
                }
                let gesture = if let InputEvent::PointerBegin {
                    gesture_id, x, y, ..
                } = *event
                {
                    ensure!(
                        self.gestures.can_begin(gesture_id),
                        "duplicate or unordered pointer down"
                    );
                    let input_target = self.input_target.as_ref().unwrap_or(&self.target);
                    let (p, _, _) = input_target.client_geometry()?;
                    let anchor = [p.x + x as i32, p.y + y as i32];
                    let hit = privileged_input::hit_test(
                        input_target.hwnd,
                        input_target.pid,
                        POINT {
                            x: anchor[0],
                            y: anchor[1],
                        },
                    )?;
                    Some(pointer_gesture::Gesture {
                        id: gesture_id,
                        anchor,
                        origin: [p.x, p.y],
                        hit,
                        system_hit: None,
                    })
                } else {
                    None
                };
                self.input_target.as_ref().unwrap_or(&self.target).apply(
                    event,
                    &mut self.pointer,
                    &mut self.keyboard,
                )?;
                if let Some(g) = gesture {
                    ensure!(self.gestures.begin(g), "pointer begin state changed");
                }
                if !self.pointer.state.any() {
                    self.gestures.finish();
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    self.input_accepted += 1;
                    input_results.push(InputResult { accepted:true, detail:if matches!(event, InputEvent::KeyboardReset { .. }) {
                        "old owned keys released; newer epoch synchronized without synthesized DOWN".into()
                    } else if matches!(event, InputEvent::Viewport {..}) {
                        "viewport applied; pointer input waits for pixels from its new geometry generation".into()
                    } else if matches!(event, InputEvent::CancelPointer) {
                        "connection-owned pointer cancelled or already unheld".into()
                    } else if matches!(event, InputEvent::Move { .. }) {
                        "hover processed; an obscured target is left unchanged without activation".into()
                    } else { "SendInput accepted the event; APP receipt and painting are asynchronous".into() } });
                }
                Err(error) => {
                    batch_halted = true;
                    let cleanup = self.cleanup_owned_input();
                    let detail = match privileged_input::last_error() {
                        Some(helper) => format!("{error:#}; input helper: {helper}"),
                        None => format!("{error:#}"),
                    };
                    log(
                        &mut self.log,
                        "input_rejected",
                        json!({"event":input_diagnostic(event),"error":detail,"cleanup_error":cleanup.err().map(|error|format!("{error:#}"))}),
                    )?;
                    input_results.push(InputResult {
                        accepted: false,
                        detail: bounded_input_detail(&detail),
                    });
                }
            }
        }
        let input_completed_us = elapsed_us(self.origin);
        Ok(Response {
            ime: self.ime.as_ref().and_then(|ime| ime.context.clone()),
            scene_revision: self.surfaces.revision,
            surfaces: self.surfaces.roster(),
            surface: None,
            window: Some(self.window_info()?),
            pointer_state: self.pointer_snapshot(),
            kind: ResponseKind::Ack,
            geometry: self.geometry.as_ref().map(|v| v.info.clone()),
            seq: request.seq,
            frame_id: self.frame_id,
            width: 0,
            height: 0,
            timestamp_100ns: 0,
            source_pid: self.target.pid,
            source_hwnd: self.target.hwnd.0 as usize as u64,
            status: "input acknowledged; rendering is asynchronous".into(),
            input_results,
            keyboard_state: self.keyboard.snapshot(),
            cursor: None,
            caret: None,
            text_style: None,
            host_timing: Some(HostTiming {
                request_received_us: Some(received.received_us),
                input_started_us: Some(input_started_us),
                input_completed_us: Some(input_completed_us),
                queued_us: elapsed_us(self.origin),
                ..HostTiming::default()
            }),
        })
    }

    fn publish_update(
        &mut self,
        outbox: &Outbox,
        sequence: u64,
        captured: Option<CapturedUpdate>,
        refresh_style: bool,
    ) -> Result<()> {
        self.guard_owned_pointer()?;
        let mut timing = HostTiming::default();
        let mut frame = None;
        let mut status = match self
            .target
            .client_geometry()
            .and_then(|(_, width, height)| {
                ensure!(
                    width <= remote_wire::MAX_DIMENSION && height <= remote_wire::MAX_DIMENSION,
                    "client image exceeds demo frame limits ({}x{}, maximum {} per side)",
                    width,
                    height,
                    remote_wire::MAX_DIMENSION
                );
                ensure_unlocked()
            }) {
            Ok(()) => "streaming".to_owned(),
            Err(error) => format!("capture paused: {error:#}"),
        };
        if let Some(captured) = captured {
            timing.capture_stages = captured.stages.clone();
            timing.capture_started_us = Some(captured.began_us);
            timing.capture_completed_us = Some(captured.completed_us);
            match captured.frame {
                Ok(value) if status == "streaming" => {
                    let live = NativeGeometry::read(self.target.hwnd, self.target.pid)?;
                    let revision = self.native_geometry_revision.load(Ordering::Acquire);
                    if let Some(geometry) = &mut self.geometry
                        && geometry.accepts(
                            captured.geometry.info.generation,
                            revision,
                            &live,
                            value.width,
                            value.height,
                        )
                        && captured.geometry.native_revision == geometry.native_revision
                    {
                        geometry.info.pending_frame = false;
                        self.reconcile_first_surface = false;
                        self.frame_id += 1;
                        frame = Some(value);
                    } else {
                        self.wake.notify(CONTEXT);
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if self
                        .geometry
                        .as_ref()
                        .is_some_and(|g| g.info.generation == captured.geometry.info.generation)
                    {
                        status = format!("capture paused: {error}");
                        if let Some(geometry) = &mut self.geometry {
                            geometry.info.pending_frame = true;
                        }
                        self.cleanup_owned_input()?;
                    }
                }
            }
        }
        if status == "streaming" && self.geometry.as_ref().is_some_and(|g| g.info.pending_frame) {
            status = "waiting for a fresh source frame".to_owned();
        }
        let healthy = status == "streaming";
        let (cursor, caret) = if healthy {
            self.target.pointer_and_caret().unwrap_or((None, None))
        } else {
            (None, None)
        };
        let text_style = self.text_style.sample_event(healthy, refresh_style);
        let tsf_caret = self
            .ime
            .as_ref()
            .and_then(|i| i.context.as_ref())
            .filter(|c| c.supported && !c.clipped)
            .and_then(|c| c.caret)
            .and_then(|r| {
                let (origin, w, h) = self.target.client_geometry().ok()?;
                let width = (r[2] - r[0]).max(1);
                let height = r[3] - r[1];
                if width > 4 || height <= 0 {
                    return None;
                }
                caret_rectangle(
                    POINT { x: r[0], y: r[1] },
                    RECT {
                        left: 0,
                        top: 0,
                        right: width,
                        bottom: height,
                    },
                    origin,
                    w,
                    h,
                )
            });
        let caret = tsf_caret.or(caret).or_else(|| self.text_style.caret());
        if self.text_style.status() != self.text_style_status {
            self.text_style_status = self.text_style.status().to_owned();
            log(
                &mut self.log,
                "text_style_status",
                json!({"status":self.text_style_status,"text_style":text_style}),
            )?;
        }
        timing.queued_us = elapsed_us(self.origin);
        let response = Response {
            ime: self.ime.as_ref().and_then(|ime| ime.context.clone()),
            scene_revision: self.surfaces.revision,
            surfaces: self.surfaces.roster(),
            surface: None,
            window: Some(self.window_info()?),
            pointer_state: self.pointer_snapshot(),
            kind: ResponseKind::Update,
            geometry: self.geometry.as_ref().map(|v| v.info.clone()),
            seq: sequence,
            frame_id: self.frame_id,
            width: frame.as_ref().map_or(0, |frame| frame.width),
            height: frame.as_ref().map_or(0, |frame| frame.height),
            timestamp_100ns: frame.as_ref().map_or(0, |frame| frame.timestamp_100ns),
            source_pid: self.target.pid,
            source_hwnd: self.target.hwnd.0 as usize as u64,
            status,
            input_results: vec![],
            keyboard_state: self.keyboard.snapshot(),
            cursor,
            caret,
            text_style,
            host_timing: Some(timing),
        };
        outbox.push(Outbound {
            response,
            pixels: frame.map_or_else(Default::default, |frame| frame.into_pixels()),
        })
    }
}

fn placement_spec(spec: ViewportSpec) -> window_placement::ViewportSpec {
    window_placement::ViewportSpec {
        window_mode: spec.window_mode,
        physical_width: spec.physical_width,
        physical_height: spec.physical_height,
        client_dpi: spec.client_dpi,
        request_generation: spec.request_generation,
    }
}

fn run(args: Arguments) -> Result<()> {
    if let Some(pipe) = &args.privileged_input_pipe {
        privileged_input::initialize(pipe)?;
    }
    ensure!(
        (1..=14400).contains(&args.seconds),
        "seconds must be 1..14400"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            .context("enable physical pixel coordinates")?;
    }
    let token = fs::read_to_string(&args.token_file).context("read local capability token")?;
    let token = token.trim();
    ensure!(
        (32..=128).contains(&token.len()) && token.is_ascii(),
        "capability token has invalid length or encoding"
    );
    let target = Target::new(args.hwnd, args.pid)?;
    let origin = Instant::now();
    let wake = Signal::new();
    let _desktop_watch = DesktopWatch::start_for_target(wake.clone(), target.hwnd)?;
    let _privileged_observer = privileged_input::observe(
        wake.clone(),
        _desktop_watch.window_revisions(),
        args.hwnd,
        _desktop_watch.geometry_revision(),
    )?;
    let style_wake = wake.clone();
    let text_style = TextStyleReader::new_with_notification(
        target.hwnd,
        target.pid,
        Some(Arc::new(move || style_wake.notify(STYLE))),
    )?;
    let capture = WindowCapture::new_with_cursor_capture(target.hwnd, false, false)?;
    let listener = if let Some(address) = args.listen {
        DemoListener::Quic(quic_transport::Listener::bind_with_congestion(
            address,
            args.tls_cert.as_deref().context("Missing --tls-cert")?,
            args.tls_key.as_deref().context("Missing --tls-key")?,
            args.quic_congestion,
        )?)
    } else {
        let service = GUID::try_from(args.service.as_deref().context("Missing --service")?)
            .context("parse Hyper-V service GUID")?;
        DemoListener::HyperV(
            if args.lab_loopback {
                HyperVListener::bind_lab_loopback(service)
            } else {
                HyperVListener::bind(service)
            }
            .context("bind guest Hyper-V socket")?,
        )
    };
    fs::create_dir_all(&args.out)?;
    let logfile = File::options()
        .write(true)
        .create_new(true)
        .open(args.out.join("host.jsonl"))?;
    let metadata = json!({ "privileged_input": args.privileged_input_pipe.is_some(), "host_pid": std::process::id(), "source_pid": args.pid, "source_hwnd": args.hwnd, "service": args.service, "transport": listener.description(), "capture": "WGC client-area BGRA", "cursor_capture_enabled": false, "cursor_transport": "standard shape metadata; custom shape reported as unsupported", "caret_transport": "native GetGUIThreadInfo plus asynchronous MSAA OBJID_CARET; physical client coordinates", "device_kind": capture.device_kind(), "scheduling": "event driven; no fixed pacing", "seconds": args.seconds, "session": session::snapshot() });
    fs::write(
        args.out.join("ready.json"),
        serde_json::to_vec_pretty(&metadata)?,
    )?;
    drop(capture);
    let mut host = Host {
        ime_path: args.ime_agent_dll,
        ime: None,
        compress: !args.raw_frames,
        surfaces: app_surfaces::Surfaces::new(_desktop_watch.window_revisions()),
        input_target: None,
        active_surface: None,
        agent_path: args.window_agent_dll,
        agent: None,
        gestures: pointer_gesture::Gestures::default(),
        target,
        deadline: Instant::now() + Duration::from_secs(args.seconds),
        frame_id: 0,
        requests: 0,
        input_accepted: 0,
        out: args.out,
        log: AsyncLog::new(logfile, origin)?,
        origin,
        wake,
        watch_alive: _desktop_watch.health(),
        native_geometry_revision: _desktop_watch.geometry_revision(),
        geometry: None,
        next_geometry_generation: 0,
        geometry_unavailable: false,
        latest_viewport: None,
        reconcile_first_surface: false,
        sync_remote_display: args.sync_remote_display,
        remote_display_index: args.remote_display_index,
        microphone_endpoint: args.microphone_endpoint.clone(),
        pointer: PointerLease::default(),
        keyboard: KeyboardLease::default(),
        unicode: UnicodeLease::default(),
        text_style,
        text_style_status: String::new(),
    };
    log(&mut host.log, "ready", metadata)?;
    while Instant::now() < host.deadline {
        if (host.pointer.state.any()
            || !host.keyboard.owned.is_empty()
            || host.unicode.pending.is_some())
            && host.cleanup_owned_input().is_err()
        {
            // Secure-desktop cleanup never injects there or transfers ownership
            // to a new client. Retry when the native Default desktop returns.
            host.wake.wait(Some(host.deadline));
            continue;
        }
        let Some(remaining) = host.deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if let Some(stream) = listener.accept_timeout(remaining)?
            && let Err(error) = host.serve(stream, token, &listener)
        {
            log(
                &mut host.log,
                "disconnected",
                json!({ "error": format!("{error:#}") }),
            )?;
        }
    }
    let terminal_cleanup = host.cleanup_owned_input();
    let cleanup_error = terminal_cleanup
        .as_ref()
        .err()
        .map(|error| format!("{error:#}"));
    let summary = json!({ "requests": host.requests, "frames": host.frame_id, "input_accepted": host.input_accepted, "source_pid": args.pid, "source_hwnd": args.hwnd, "session": session::snapshot(), "pointer_cleanup_pending":host.pointer.state.any(), "unicode_cleanup_pending":host.unicode.pending.is_some(), "keyboard_cleanup_pending":host.keyboard.snapshot().pressed, "keyboard_state":host.keyboard.snapshot(), "cleanup_error":cleanup_error });
    fs::write(
        host.out.join("summary.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    log(&mut host.log, "stopped", summary)?;
    host.log.finish()?;
    terminal_cleanup.context("host stopped with input cleanup still pending")
}

fn main() {
    let args = Arguments::parse();
    let out = args.out.clone();
    if let Err(error) = run(args) {
        let _ = fs::create_dir_all(&out);
        let _ = fs::write(
            out.join("error.json"),
            serde_json::to_vec_pretty(&json!({ "error": format!("{error:#}") }))
                .unwrap_or_default(),
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_physical_client_pixels_and_rejects_resize_or_negative_offsets() {
        let bounds = RECT {
            left: -100,
            top: 40,
            right: 548,
            bottom: 472,
        };
        let origin = POINT { x: -96, y: 68 };
        assert_eq!(
            crop_rectangle(648, 432, bounds, origin, 640, 400),
            Some((4, 28))
        );
        assert_eq!(crop_rectangle(640, 400, bounds, origin, 640, 400), None);
        assert_eq!(
            crop_rectangle(648, 432, bounds, POINT { x: -101, y: 68 }, 640, 400),
            None
        );
        assert_eq!(crop_rectangle(648, 432, bounds, origin, 640, 410), None);
    }

    #[test]
    fn virtual_screen_mapping_accepts_negative_monitors_but_never_outside_points() {
        assert_eq!(absolute_coordinate(-1920, -1920, 3840), Some(0));
        assert_eq!(absolute_coordinate(1919, -1920, 3840), Some(65535));
        assert_eq!(absolute_coordinate(-1921, -1920, 3840), None);
        assert_eq!(absolute_coordinate(1920, -1920, 3840), None);
    }

    #[test]
    fn whitelist_excludes_modifiers_windows_and_system_function_keys() {
        for key in [0x10, 0x11, 0x12, 0x5b, 0x5c, 0x70, 0x73, 0x7b] {
            assert!(!allowed_key(key));
        }
        for key in [0x08, 0x0d, 0x25, 0x41, 0x87] {
            assert!(allowed_key(key));
        }
    }

    #[test]
    fn pointer_bounds_exclude_other_windows_and_support_negative_screen_origin() {
        let origin = POINT { x: -400, y: -20 };
        assert!(point_in_client(POINT { x: -400, y: -20 }, origin, 400, 200));
        assert!(point_in_client(POINT { x: -1, y: 179 }, origin, 400, 200));
        assert!(!point_in_client(POINT { x: 0, y: 179 }, origin, 400, 200));
        assert!(!point_in_client(
            POINT { x: -401, y: -20 },
            origin,
            400,
            200
        ));
    }

    #[test]
    fn caret_mapping_uses_selected_client_coordinates_and_rejects_outside_rectangles() {
        let origin = POINT { x: -400, y: 50 };
        let rect = RECT {
            left: 10,
            top: 4,
            right: 12,
            bottom: 24,
        };
        assert_eq!(
            caret_rectangle(POINT { x: -390, y: 54 }, rect, origin, 400, 200),
            Some(CaretRect {
                x: 10,
                y: 4,
                width: 2,
                height: 20
            })
        );
        assert!(caret_rectangle(POINT { x: -401, y: 54 }, rect, origin, 400, 200).is_none());
        assert!(caret_rectangle(POINT { x: -1, y: 54 }, rect, origin, 400, 200).is_none());
        assert!(caret_rectangle(POINT { x: -390, y: 240 }, rect, origin, 400, 200).is_none());
    }

    #[derive(Default)]
    struct FakeKeyboard {
        secure: bool,
        held: Vec<u16>,
        accepted: std::collections::VecDeque<usize>,
        inserted: Vec<KeyStroke>,
        mapped_vk: Option<u16>,
    }
    impl KeyboardBackend for FakeKeyboard {
        fn ensure_default(&self) -> Result<()> {
            ensure!(!self.secure, "secure desktop");
            Ok(())
        }
        fn guest_virtual_key(&self, key: KeyIdentity) -> Result<u16> {
            Ok(self.mapped_vk.unwrap_or(key.virtual_key))
        }
        fn is_down(&self, key: u16) -> bool {
            self.held.contains(&key)
        }
        fn insert(&mut self, events: &[KeyStroke]) -> usize {
            let accepted = self
                .accepted
                .pop_front()
                .unwrap_or(events.len())
                .min(events.len());
            self.inserted.extend_from_slice(&events[..accepted]);
            accepted
        }
    }
    fn test_key(virtual_key: u16, scan_code: u16, extended: bool) -> KeyIdentity {
        KeyIdentity {
            virtual_key,
            scan_code,
            extended,
        }
    }
    fn synchronized_keyboard() -> (KeyboardLease, FakeKeyboard) {
        let mut keyboard = KeyboardLease::default();
        let mut backend = FakeKeyboard::default();
        keyboard.reset_with(1, &mut backend).unwrap();
        (keyboard, backend)
    }

    #[test]
    fn raw_press_repeat_and_up_use_one_lease_across_requests() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        let key = test_key(0x41, 0x1e, false);
        keyboard
            .transition_with(1, key, true, false, 2, &mut backend)
            .unwrap();
        keyboard
            .transition_with(1, key, true, true, 3, &mut backend)
            .unwrap();
        assert_eq!(keyboard.snapshot().pressed, vec![key]);
        assert_eq!(backend.inserted.len(), 5);
        // NumLock/layout can change VK without changing the physical release.
        let changed_vk = KeyIdentity {
            virtual_key: 0x42,
            ..key
        };
        keyboard
            .transition_with(1, changed_vk, false, false, 1, &mut backend)
            .unwrap();
        assert!(keyboard.snapshot().pressed.is_empty());
        assert_eq!(backend.inserted.last(), Some(&KeyStroke { key, up: true }));
        assert!(keyboard.synchronized);
    }

    #[test]
    fn unmatched_up_or_repeat_never_injects_another_sources_key() {
        let key = test_key(0x41, 0x1e, false);
        for down in [false, true] {
            let (mut keyboard, mut backend) = synchronized_keyboard();
            assert!(
                keyboard
                    .transition_with(1, key, down, down, 1, &mut backend)
                    .is_err()
            );
            assert!(backend.inserted.is_empty());
            assert!(!keyboard.synchronized);
        }
    }

    #[test]
    fn old_epoch_cannot_release_new_epoch_and_future_event_requires_reset() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        keyboard.reset_with(2, &mut backend).unwrap();
        let key = test_key(0xa2, 0x1d, false);
        keyboard
            .transition_with(2, key, true, false, 1, &mut backend)
            .unwrap();
        let prior = keyboard.snapshot();
        assert!(
            keyboard
                .transition_with(1, key, false, false, 1, &mut backend)
                .is_err()
        );
        assert!(keyboard.reset_with(1, &mut backend).is_err());
        assert!(keyboard.reset_with(2, &mut backend).is_err());
        assert_eq!(keyboard.snapshot(), prior);
        assert_eq!(backend.inserted.len(), 1);
        assert!(
            keyboard
                .transition_with(3, key, true, true, 1, &mut backend)
                .is_err()
        );
        assert!(!keyboard.synchronized);
        assert!(keyboard.owned.is_empty());
        assert_eq!(backend.inserted.last(), Some(&KeyStroke { key, up: true }));
    }

    #[test]
    fn secure_reset_keeps_old_epoch_and_keys_until_cleanup_succeeds() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        let key = test_key(0xa2, 0x1d, false);
        keyboard
            .transition_with(1, key, true, false, 1, &mut backend)
            .unwrap();
        backend.secure = true;
        assert!(keyboard.reset_with(2, &mut backend).is_err());
        assert_eq!(keyboard.epoch, 1);
        assert!(!keyboard.synchronized);
        assert_eq!(keyboard.snapshot().pressed, vec![key]);
        assert_eq!(backend.inserted.len(), 1);
        backend.secure = false;
        keyboard.reset_with(2, &mut backend).unwrap();
        assert_eq!(
            keyboard.snapshot(),
            KeyboardState {
                epoch: 2,
                synchronized: true,
                pressed: vec![]
            }
        );
        assert_eq!(
            backend.inserted,
            vec![KeyStroke { key, up: false }, KeyStroke { key, up: true }]
        );
    }

    #[test]
    fn partial_repeat_releases_once_and_partial_cleanup_retains_only_unreleased_keys() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        let ctrl = test_key(0xa2, 0x1d, false);
        let letter = test_key(0x41, 0x1e, false);
        keyboard
            .transition_with(1, ctrl, true, false, 1, &mut backend)
            .unwrap();
        backend.accepted.extend([2, 1]); // two of three A downs, then only A up
        assert!(
            keyboard
                .transition_with(1, letter, true, false, 3, &mut backend)
                .is_err()
        );
        assert!(!keyboard.synchronized);
        assert_eq!(keyboard.snapshot().pressed, vec![ctrl]);
        assert_eq!(
            backend
                .inserted
                .iter()
                .filter(|event| event.key == letter && event.up)
                .count(),
            1
        );
        keyboard.cancel_with(&mut backend).unwrap();
        assert!(keyboard.owned.is_empty());
        assert_eq!(
            backend.inserted.last(),
            Some(&KeyStroke {
                key: ctrl,
                up: true
            })
        );
    }

    #[test]
    fn physical_collision_checks_guest_layout_vk_without_releasing_local_key() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        backend.mapped_vk = Some(0x51);
        backend.held.push(0x51);
        assert!(
            keyboard
                .transition_with(1, test_key(0x41, 0x1e, false), true, false, 1, &mut backend)
                .is_err()
        );
        assert!(backend.inserted.is_empty());
        assert!(keyboard.owned.is_empty());
    }

    #[test]
    fn queued_scan_down_cannot_gain_second_lease_through_vk_fallback() {
        let (mut keyboard, mut backend) = synchronized_keyboard();
        let physical = test_key(0xa2, 0x1d, false);
        keyboard
            .transition_with(1, physical, true, false, 1, &mut backend)
            .unwrap();
        // Fake GetAsyncKeyState still says up: the first DOWN is queued. A
        // second spelling of that VK must not create two owned release claims.
        let fallback = test_key(0xa2, 0, false);
        assert!(
            keyboard
                .transition_with(1, fallback, true, false, 1, &mut backend)
                .is_err()
        );
        assert_eq!(
            backend.inserted,
            vec![
                KeyStroke {
                    key: physical,
                    up: false
                },
                KeyStroke {
                    key: physical,
                    up: true
                },
            ]
        );
        assert!(keyboard.owned.is_empty());
        assert!(!keyboard.synchronized);
    }

    #[test]
    fn raw_input_preserves_scan_extended_and_pause_fallback() {
        let physical = KeyStroke {
            key: test_key(0xa3, 0x1d, true),
            up: true,
        }
        .input();
        let input = unsafe { physical.Anonymous.ki };
        assert_eq!(input.wVk.0, 0);
        assert_eq!(input.wScan, 0x1d);
        assert_eq!(
            input.dwFlags,
            KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
        );
        let pause = KeyStroke {
            key: test_key(0x13, 0, false),
            up: false,
        }
        .input();
        let input = unsafe { pause.Anonymous.ki };
        assert_eq!(input.wVk, VK_PAUSE);
        assert_eq!(input.wScan, 0);
        assert_eq!(input.dwFlags, KEYBD_EVENT_FLAGS(0));
    }

    #[test]
    fn every_unicode_prefix_acknowledges_only_complete_pairs_and_releases_only_its_partial_down() {
        let units = [0x4e2d, 0xd83d, 0xde00, 0x6587];
        for inserted in 0..=units.len() * 2 {
            let mut lease = UnicodeLease::default();
            let accepted_units = lease.record_prefix(&units, inserted).unwrap();
            assert_eq!(accepted_units, inserted / 2);
            let expected_pending = (inserted % 2 == 1).then(|| units[inserted / 2]);
            assert_eq!(lease.pending, expected_pending);
            let mut released = Vec::new();
            lease
                .release_with(true, |unit| {
                    released.push(unit);
                    1
                })
                .unwrap();
            assert_eq!(released, expected_pending.into_iter().collect::<Vec<_>>());
            assert!(lease.pending.is_none());
            // A second cleanup cannot release anything from another source.
            lease
                .release_with(true, |_| panic!("no owned Unicode DOWN remains"))
                .unwrap();
        }
    }

    #[test]
    fn secure_desktop_and_failed_unicode_up_preserve_pending_until_success() {
        let mut lease = UnicodeLease::default();
        assert_eq!(lease.record_prefix(&[0x4e2d, 0x6587], 3).unwrap(), 1);
        assert!(
            lease
                .release_with(false, |_| panic!(
                    "secure desktop must not receive Unicode UP"
                ))
                .is_err()
        );
        assert_eq!(lease.pending, Some(0x6587));
        assert!(lease.record_prefix(&[0x41], 1).is_err());
        assert!(lease.release_with(true, |_| 0).is_err());
        assert_eq!(lease.pending, Some(0x6587));
        lease
            .release_with(true, |unit| {
                assert_eq!(unit, 0x6587);
                1
            })
            .unwrap();
        assert!(lease.pending.is_none());
    }

    #[test]
    fn impossible_unicode_count_is_not_reported_as_complete_acceptance() {
        let mut lease = UnicodeLease::default();
        assert!(lease.record_prefix(&[0x41], 3).is_err());
        assert!(lease.pending.is_none());
    }
}
