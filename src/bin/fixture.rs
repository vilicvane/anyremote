#![windows_subsystem = "windows"]
#![recursion_limit = "512"]

use std::{
    ffi::c_void,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::Parser;
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW,
            CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, EndPaint, FW_BOLD,
            FW_NORMAL, FillRect, HDC, HGDIOBJ, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
            SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW, UpdateWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::VK_F24,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

#[allow(dead_code)]
#[path = "../session.rs"]
mod session;

const CONTROL: u32 = WM_APP + 1;
const SET_MESSAGE_SEQUENCE: u32 = WM_APP + 2;
const SET_LOCK_INPUT_PHASE: u32 = WM_APP + 3;
const TIMER_ID: usize = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

struct Fixture {
    state_file: PathBuf,
    input_events_file: PathBuf,
    input_events: BufWriter<File>,
    input_events_error: Option<String>,
    main: HWND,
    popup: HWND,
    occluder: HWND,
    tick: u32,
    paint_count: u64,
    last_painted_tick: u32,
    input_count: u32,
    f24_down_count: u64,
    f24_up_count: u64,
    last_f24_extra_info: Option<usize>,
    last_f24_down_tag: u32,
    lock_input_phase: usize,
    main_input_count: u32,
    popup_input_count: u32,
    occluder_input_count: u32,
    last_input_hwnd: HWND,
    message_count: u64,
    last_message_sequence: u32,
    last_input: String,
    running: bool,
    large: bool,
    started: Instant,
    last_publish: Instant,
    last_state_error: Option<String>,
}

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    state_file: PathBuf,
    /// Request foreground activation at startup for an explicitly enabled input test.
    #[arg(long)]
    activate: bool,
}

fn atomic_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn qpc_snapshot() -> serde_json::Value {
    let mut counter = 0_i64;
    let mut frequency = 0_i64;
    if unsafe { QueryPerformanceCounter(&mut counter) } == 0 {
        return json!({"error": "QueryPerformanceCounter failed"});
    }
    if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
        return json!({"counter": counter, "error": "QueryPerformanceFrequency failed"});
    }
    json!({
        "counter": counter,
        "frequency": frequency,
        "units_100ns": (i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64,
    })
}

struct F24Receipt {
    extra_info: usize,
    unix_ms: u64,
    qpc: serde_json::Value,
    message_time_ms: i32,
}

impl F24Receipt {
    unsafe fn read() -> Self {
        unsafe {
            let extra_info = GetMessageExtraInfo().0 as usize;
            let unix_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let qpc = qpc_snapshot();
            let message_time_ms = GetMessageTime();
            Self {
                extra_info,
                unix_ms,
                qpc,
                message_time_ms,
            }
        }
    }
}

fn lock_input_title(phase: usize) -> PCWSTR {
    match phase {
        1 => w!("CLICK TO START - AnyRemote Lock Input"),
        2 => w!("READY - AnyRemote Lock Input"),
        3 => w!("UNLOCK - AnyRemote Lock Input"),
        4 => w!("COMPLETE - AnyRemote Lock Input"),
        _ => w!("AnyRemote Fixture Main"),
    }
}

fn lock_input_copy(phase: usize) -> Option<(&'static str, &'static str)> {
    match phase {
        1 => Some(("CLICK TO START", "Click anywhere inside this window.")),
        2 => Some(("READY", "Press Win+L. Stay locked 25s, then unlock.")),
        3 => Some(("UNLOCK", "Unlock Windows, then click this same window.")),
        4 => Some((
            "COMPLETE",
            "Experiment finished. You may close this window.",
        )),
        _ => None,
    }
}

/// Only F24 reaches this function. Extra info and clocks are sampled before the
/// read-only session queries; these observations are not an atomic OS snapshot.
unsafe fn record_f24(
    state: *mut Fixture,
    hwnd: HWND,
    message: u32,
    lparam: LPARAM,
    receipt: &F24Receipt,
) {
    unsafe {
        let extra_info = receipt.extra_info;
        let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        if down {
            (*state).f24_down_count = (*state).f24_down_count.wrapping_add(1);
            (*state).last_f24_down_tag = extra_info as u32;
        } else {
            (*state).f24_up_count = (*state).f24_up_count.wrapping_add(1);
        }
        (*state).last_f24_extra_info = Some(extra_info);
        let snapshot = session::snapshot();
        let event = json!({
            "schema_version": 1,
            "event": if down { "f24_keydown" } else { "f24_keyup" },
            "pid": std::process::id(),
            "hwnd": hwnd.0 as usize,
            "vk": VK_F24.0,
            "message": message,
            "extra_info": extra_info,
            "extra_info_hex": format!("0x{extra_info:016x}"),
            "unix_ms": receipt.unix_ms,
            "qpc": receipt.qpc,
            "message_time_ms": receipt.message_time_ms,
            "message_time_ms_u32": receipt.message_time_ms as u32,
            "repeat_count": lparam.0 as u16,
            "previous_key_state": (lparam.0 as usize & (1 << 30)) != 0,
            "input_count": (*state).input_count,
            "f24_down_count": (*state).f24_down_count,
            "f24_up_count": (*state).f24_up_count,
            "last_f24_down_tag": (*state).last_f24_down_tag,
            "lock_input_phase": (*state).lock_input_phase,
            "process_session": {
                "id": snapshot["process_session"]["id"],
                "lock": snapshot["process_session"]["lock"],
                "error": snapshot["process_session"]["error"],
            },
            "input_desktop": snapshot["input_desktop"],
            "thread_desktop": snapshot["thread_desktop"],
        });
        let result = (|| -> Result<()> {
            // Encode a complete line before writing, then flush every event.
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            (*state).input_events.write_all(&line)?;
            (*state).input_events.flush()?;
            Ok(())
        })();
        if let Err(error) = result {
            // Keep the failure visible even if a later append succeeds.
            (*state).input_events_error = Some(format!("{error:#}"));
        }
    }
}

unsafe fn rect_json(hwnd: HWND) -> serde_json::Value {
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return serde_json::Value::Null;
        }
        json!({"left": rect.left, "top": rect.top, "right": rect.right, "bottom": rect.bottom})
    }
}

unsafe fn publish(state: *mut Fixture) {
    unsafe {
        let main = (*state).main;
        let mut origin = POINT::default();
        let mut client = RECT::default();
        let origin_valid = ClientToScreen(main, &mut origin).as_bool();
        let client_valid = GetClientRect(main, &mut client).is_ok();
        let value = json!({
            "schema_version": 1,
            "pid": std::process::id(),
            "running": (*state).running,
            "main_hwnd": main.0 as usize,
            "popup_hwnd": (*state).popup.0 as usize,
            "occluder_hwnd": (*state).occluder.0 as usize,
            "occluder_kind": "same_process_unowned_test_surface",
            "tick": (*state).tick,
            "paint_count": (*state).paint_count,
            "last_painted_tick": (*state).last_painted_tick,
            "input_count": (*state).input_count,
            "f24_down_count": (*state).f24_down_count,
            "f24_up_count": (*state).f24_up_count,
            "last_f24_extra_info": (*state).last_f24_extra_info,
            "last_f24_down_tag": (*state).last_f24_down_tag,
            "last_f24_extra_info_hex": (*state).last_f24_extra_info.map(|value| format!("0x{value:016x}")),
            "input_events_file": (*state).input_events_file,
            "input_events_error": (*state).input_events_error,
            "lock_input_phase": (*state).lock_input_phase,
            "main_input_count": (*state).main_input_count,
            "popup_input_count": (*state).popup_input_count,
            "occluder_input_count": (*state).occluder_input_count,
            "last_input_hwnd": (*state).last_input_hwnd.0 as usize,
            "last_input_sequence": (*state).input_count,
            "input_count_source": "WM_KEYDOWN and WM_LBUTTONDOWN; custom WM_APP messages do not count",
            "last_input": (*state).last_input,
            "message_count": (*state).message_count,
            "last_message_sequence": (*state).last_message_sequence,
            "client_screen_origin": {"x": origin.x, "y": origin.y},
            "client_screen_origin_valid": origin_valid,
            "client_size": {"width": client.right, "height": client.bottom},
            "client_size_valid": client_valid,
            "main_rect": rect_json(main),
            "popup_rect": rect_json((*state).popup),
            "occluder_rect": rect_json((*state).occluder),
            "main_visible": IsWindowVisible(main).as_bool(),
            "main_minimized": IsIconic(main).as_bool(),
            "popup_visible": IsWindowVisible((*state).popup).as_bool(),
            "occluder_visible": IsWindowVisible((*state).occluder).as_bool(),
            "foreground_hwnd": GetForegroundWindow().0 as usize,
            "uptime_ms": (*state).started.elapsed().as_millis() as u64,
            "unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            "last_state_error": (*state).last_state_error,
            "markers": {
                "format": "32 bits, least significant bit on the left, white=1 black=0",
                "bit_width": 8,
                "height": 16,
                "sync": {"x": 288, "width": 16, "rgb": [255, 0, 255]},
                "inverse_x": 320,
                "tick": {"x": 16, "y": 80},
                "input_count": {"x": 16, "y": 112},
                "message_sequence": {"x": 16, "y": 144},
                "f24_down_tag": {"x": 16, "y": 176}
            }
        });
        let result = atomic_json(&(*state).state_file, &value);
        (*state).last_state_error = result.err().map(|e| format!("{e:#}"));
        (*state).last_publish = Instant::now();
    }
}

unsafe fn text(hdc: HDC, x: i32, y: i32, value: &str) {
    let wide: Vec<u16> = value.encode_utf16().collect();
    unsafe {
        let _ = TextOutW(hdc, x, y, &wide);
    }
}

unsafe fn status_text(hdc: HDC, y: i32, height: i32, bold: bool, value: &str) {
    unsafe {
        // Explicit pixel sizes keep both lines inside the 60-pixel header even
        // at high DPI; the capture markers retain their fixed pixel positions.
        let font = CreateFontW(
            -height,
            0,
            0,
            0,
            if bold { FW_BOLD.0 } else { FW_NORMAL.0 } as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            w!("Segoe UI"),
        );
        if font.0.is_null() {
            text(hdc, 16, y, value);
            return;
        }
        let previous = SelectObject(hdc, HGDIOBJ(font.0));
        text(hdc, 16, y, value);
        if !previous.0.is_null() {
            let _ = SelectObject(hdc, previous);
        }
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

unsafe fn marker(hdc: HDC, x: i32, y: i32, value: u32) {
    unsafe {
        let black = CreateSolidBrush(COLORREF(0));
        let white = CreateSolidBrush(COLORREF(0x00ff_ffff));
        let magenta = CreateSolidBrush(COLORREF(0x00ff_00ff));
        let sync = RECT {
            left: 288,
            top: y,
            right: 304,
            bottom: y + 16,
        };
        let _ = FillRect(hdc, &sync, magenta);
        for bit in 0..32 {
            let left = x + bit * 8;
            let rect = RECT {
                left,
                top: y,
                right: left + 8,
                bottom: y + 16,
            };
            let brush = if value & (1u32 << bit) != 0 {
                white
            } else {
                black
            };
            let _ = FillRect(hdc, &rect, brush);
            let inverse_left = 320 + bit * 8;
            let inverse_rect = RECT {
                left: inverse_left,
                top: y,
                right: inverse_left + 8,
                bottom: y + 16,
            };
            let inverse_brush = if value & (1u32 << bit) != 0 {
                black
            } else {
                white
            };
            let _ = FillRect(hdc, &inverse_rect, inverse_brush);
        }
        let _ = DeleteObject(HGDIOBJ(black.0));
        let _ = DeleteObject(HGDIOBJ(white.0));
        let _ = DeleteObject(HGDIOBJ(magenta.0));
    }
}

unsafe fn paint(hwnd: HWND, state: *mut Fixture) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut paint);
        let painted_tick = (*state).tick;
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (kind, color) = if hwnd == (*state).main {
            ("MAIN", COLORREF(0x00a0_5018)) // RGB(24, 80, 160)
        } else if hwnd == (*state).popup {
            ("OWNED POPUP", COLORREF(0x002d_23b4)) // RGB(180, 35, 45)
        } else {
            ("UNOWNED OCCLUDER (same process)", COLORREF(0x003c_a023))
        };
        let brush = CreateSolidBrush(color);
        let _ = FillRect(hdc, &client, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(0x00ff_ffff));
        let status = if hwnd == (*state).main {
            lock_input_copy((*state).lock_input_phase)
        } else {
            None
        };
        if let Some((heading, instruction)) = status {
            let header = RECT {
                left: 0,
                top: 0,
                right: client.right,
                bottom: 60,
            };
            let header_brush = CreateSolidBrush(COLORREF(0x0020_2018));
            let _ = FillRect(hdc, &header, header_brush);
            let _ = DeleteObject(HGDIOBJ(header_brush.0));
            let _ = SetTextColor(hdc, COLORREF(0x0000_ffff));
            status_text(hdc, 4, 24, true, heading);
            let _ = SetTextColor(hdc, COLORREF(0x00ff_ffff));
            status_text(hdc, 34, 16, false, instruction);
        } else {
            text(hdc, 16, 12, &format!("AnyRemote fixture: {kind}"));
        }
        text(
            hdc,
            16,
            if status.is_some() { 202 } else { 36 },
            &format!(
                "frame={} input={} control={}",
                painted_tick,
                (*state).input_count,
                (*state).message_count
            ),
        );
        if hwnd == (*state).main {
            text(hdc, 16, 62, "Frame counter (32-bit little-endian marker)");
            marker(hdc, 16, 80, painted_tick);
            text(hdc, 16, 96, "Window keyboard/mouse input count");
            marker(hdc, 16, 112, (*state).input_count);
            text(hdc, 16, 128, "WM_APP message sequence (not input)");
            marker(hdc, 16, 144, (*state).last_message_sequence);
            text(hdc, 16, 160, "Last F24 down tag (extra info low 32 bits)");
            marker(hdc, 16, 176, (*state).last_f24_down_tag);
            text(
                hdc,
                16,
                if status.is_some() { 226 } else { 202 },
                &format!("Last input: {}", (*state).last_input),
            );
            if status.is_none() {
                text(
                    hdc,
                    16,
                    226,
                    "Click or press a key to update the input marker.",
                );
            }
        }
        let _ = EndPaint(hwnd, &paint);
        if hwnd == (*state).main {
            (*state).paint_count = (*state).paint_count.wrapping_add(1);
            (*state).last_painted_tick = painted_tick;
            // The regular timer publishes these fields; painting does not write
            // the state file or invalidate any window.
        }
    }
}

unsafe fn repaint_all(state: *mut Fixture) {
    unsafe {
        for hwnd in [(*state).main, (*state).popup, (*state).occluder] {
            if !hwnd.0.is_null() {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }
}

unsafe fn close_all(state: *mut Fixture) {
    unsafe {
        if !(*state).running {
            return;
        }
        (*state).running = false;
        // Preserve the last useful geometry before destroying the HWNDs.
        publish(state);
        for hwnd in [(*state).popup, (*state).occluder, (*state).main] {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

unsafe fn control(state: *mut Fixture, command: usize) {
    unsafe {
        let main = (*state).main;
        match command {
            1 => {
                let mut bounds = RECT::default();
                if GetWindowRect(main, &mut bounds).is_ok() {
                    let _ = SetWindowPos(
                        (*state).popup,
                        Some(HWND_TOP),
                        bounds.right - 60,
                        bounds.top + 70,
                        280,
                        190,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
            2 => {
                let _ = ShowWindow((*state).popup, SW_HIDE);
            }
            3 => {
                // No owner: this is an unrelated surface simulated in the fixture PID.
                let _ = SetWindowPos(
                    (*state).occluder,
                    Some(HWND_TOPMOST),
                    110,
                    145,
                    420,
                    280,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            4 => {
                let _ = ShowWindow((*state).occluder, SW_HIDE);
            }
            5 => {
                (*state).large = !(*state).large;
                let (width, height) = if (*state).large {
                    (800, 480)
                } else {
                    (640, 400)
                };
                let _ = SetWindowPos(
                    main,
                    None,
                    80,
                    100,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            6 => {
                let _ = ShowWindow(main, SW_SHOWMINNOACTIVE);
            }
            7 => {
                let _ = ShowWindow(main, SW_SHOWNOACTIVATE);
            }
            8 => {
                let _ = ShowWindow(main, SW_HIDE);
            }
            9 => {
                let _ = ShowWindow(main, SW_SHOWNOACTIVATE);
            }
            10 => {
                close_all(state);
                return;
            }
            _ => {}
        }
        repaint_all(state);
        publish(state);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        // Read current-message metadata before dispatch, state changes or any
        // session queries. Other keys never create an evidence record.
        let f24_receipt = if wparam.0 == usize::from(VK_F24.0)
            && matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
        {
            Some(F24Receipt::read())
        } else {
            None
        };
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Fixture;
        if state.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        match message {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint(hwnd, state);
                LRESULT(0)
            }
            WM_TIMER if hwnd == (*state).main && wparam.0 == TIMER_ID => {
                (*state).tick = (*state).tick.wrapping_add(1);
                repaint_all(state);
                if (*state).last_publish.elapsed() >= Duration::from_millis(100) {
                    publish(state);
                }
                LRESULT(0)
            }
            CONTROL => {
                (*state).message_count += 1;
                control(state, wparam.0);
                LRESULT(0)
            }
            SET_MESSAGE_SEQUENCE => {
                (*state).message_count += 1;
                (*state).last_message_sequence = wparam.0 as u32;
                repaint_all(state);
                publish(state);
                LRESULT(0)
            }
            SET_LOCK_INPUT_PHASE => {
                if wparam.0 <= 4 {
                    (*state).lock_input_phase = wparam.0;
                    let _ = SetWindowTextW((*state).main, lock_input_title(wparam.0));
                    repaint_all(state);
                    publish(state);
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_LBUTTONDOWN => {
                (*state).input_count = (*state).input_count.wrapping_add(1);
                (*state).last_input_hwnd = hwnd;
                if hwnd == (*state).main {
                    (*state).main_input_count = (*state).main_input_count.wrapping_add(1);
                } else if hwnd == (*state).popup {
                    (*state).popup_input_count = (*state).popup_input_count.wrapping_add(1);
                } else if hwnd == (*state).occluder {
                    (*state).occluder_input_count = (*state).occluder_input_count.wrapping_add(1);
                }
                (*state).last_input = if message == WM_KEYDOWN {
                    format!("key vk={} hwnd={}", wparam.0, hwnd.0 as usize)
                } else {
                    let x = lparam.0 as u16 as i16;
                    let y = ((lparam.0 as usize >> 16) as u16) as i16;
                    format!("left click ({x},{y}) hwnd={}", hwnd.0 as usize)
                };
                if let Some(receipt) = &f24_receipt {
                    record_f24(state, hwnd, message, lparam, receipt);
                }
                repaint_all(state);
                publish(state);
                LRESULT(0)
            }
            WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP if wparam.0 == usize::from(VK_F24.0) => {
                if let Some(receipt) = &f24_receipt {
                    record_f24(state, hwnd, message, lparam, receipt);
                }
                if message == WM_SYSKEYDOWN {
                    repaint_all(state);
                }
                publish(state);
                // Preserve prior default handling and input_count behavior.
                // Only the dedicated F24 marker changes for WM_SYSKEYDOWN.
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_CLOSE => {
                if hwnd == (*state).main {
                    close_all(state);
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    publish(state);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                if hwnd == (*state).main {
                    if (*state).running {
                        (*state).running = false;
                        publish(state);
                    }
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn run(state_file: PathBuf, activate: bool) -> Result<()> {
    let input_events_file = state_file.with_file_name("input-events.jsonl");
    if let Some(parent) = input_events_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let input_events = BufWriter::new(
        File::options()
            .write(true)
            .create_new(true)
            .open(&input_events_file)
            .with_context(|| format!("create F24 event log {}", input_events_file.display()))?,
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            .context("set per-monitor DPI awareness")?;
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        for class_name in [
            w!("AnyRemoteFixtureMain"),
            w!("AnyRemoteFixturePopup"),
            w!("AnyRemoteFixtureOccluder"),
        ] {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: cursor,
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(windows::core::Error::from_thread().into());
            }
        }
        let now = Instant::now();
        let mut state = Box::new(Fixture {
            state_file,
            input_events_file,
            input_events,
            input_events_error: None,
            main: HWND::default(),
            popup: HWND::default(),
            occluder: HWND::default(),
            tick: 0,
            paint_count: 0,
            last_painted_tick: 0,
            input_count: 0,
            f24_down_count: 0,
            f24_up_count: 0,
            last_f24_extra_info: None,
            last_f24_down_tag: 0,
            lock_input_phase: 0,
            main_input_count: 0,
            popup_input_count: 0,
            occluder_input_count: 0,
            last_input_hwnd: HWND::default(),
            message_count: 0,
            last_message_sequence: 0,
            last_input: "none".into(),
            running: true,
            large: false,
            started: now,
            last_publish: now,
            last_state_error: None,
        });
        let pointer = &mut *state as *mut Fixture;
        let parameter = Some(pointer as *const c_void);
        state.main = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("AnyRemoteFixtureMain"),
            w!("AnyRemote Fixture Main"),
            WS_OVERLAPPEDWINDOW,
            80,
            100,
            640,
            400,
            None,
            None,
            Some(instance),
            parameter,
        )?;
        state.popup = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("AnyRemoteFixturePopup"),
            w!("AnyRemote Fixture Owned Popup"),
            WS_POPUPWINDOW | WS_CAPTION,
            660,
            170,
            280,
            190,
            Some(state.main),
            None,
            Some(instance),
            parameter,
        )?;
        state.occluder = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("AnyRemoteFixtureOccluder"),
            w!("AnyRemote Fixture Unowned Occluder"),
            WS_OVERLAPPEDWINDOW,
            110,
            145,
            420,
            280,
            None,
            None,
            Some(instance),
            parameter,
        )?;
        if activate {
            let _ = ShowWindow(state.main, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(state.main);
        } else {
            let _ = ShowWindow(state.main, SW_SHOWNOACTIVATE);
        }
        let _ = UpdateWindow(state.main);
        if SetTimer(Some(state.main), TIMER_ID, 33, None) == 0 {
            return Err(windows::core::Error::from_thread().into());
        }
        publish(pointer);
        let mut message = MSG::default();
        loop {
            let result = GetMessageW(&mut message, None, 0, 0).0;
            if result == -1 {
                return Err(windows::core::Error::from_thread().into());
            }
            if result == 0 {
                break;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        Ok(())
    }
}

fn main() {
    let arguments = match Arguments::try_parse() {
        Ok(arguments) => arguments,
        Err(_) => std::process::exit(2),
    };
    let path = arguments.state_file;
    if let Err(error) = run(path.clone(), arguments.activate) {
        let _ = atomic_json(
            &path,
            &json!({
                "pid": std::process::id(), "running": false, "error": format!("{error:#}")
            }),
        );
        std::process::exit(1);
    }
}
