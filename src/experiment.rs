use crate::{
    capture::{CapturedFrame, WindowCapture},
    session,
};
#[path = "lock_input.rs"]
pub(crate) mod lock_input;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::ClientToScreen,
        },
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_F24,
            },
            WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GetForegroundWindow, GetWindow, GetWindowRect,
                GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
                SetForegroundWindow, WM_APP,
            },
        },
    },
    core::BOOL,
};

fn hwnd(value: usize) -> HWND {
    HWND(value as *mut _)
}
fn hwnd_id(value: HWND) -> usize {
    value.0 as usize
}
fn owned_by(window: HWND, expected_pid: u32) -> bool {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    pid == expected_pid
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}
fn qpc_100ns() -> Result<i64> {
    let (mut counter, mut frequency) = (0i64, 0i64);
    ensure!(
        unsafe { QueryPerformanceCounter(&mut counter) } != 0,
        "QPC failed"
    );
    ensure!(
        unsafe { QueryPerformanceFrequency(&mut frequency) } != 0 && frequency > 0,
        "QPC frequency failed"
    );
    Ok((i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64)
}
fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
fn write_json(path: &Path, value: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("write {}", path.display()))
}

fn read_state(path: &Path) -> Result<Value> {
    let start = Instant::now();
    loop {
        if let Ok(bytes) = fs::read(path)
            && let Ok(value) = serde_json::from_slice(&bytes)
        {
            return Ok(value);
        }
        if start.elapsed() > Duration::from_secs(3) {
            bail!("fixture state unavailable: {}", path.display());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn window_geometry(window: HWND) -> Value {
    unsafe {
        let mut bounds = RECT::default();
        let dwm = DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok();
        if !dwm {
            let _ = GetWindowRect(window, &mut bounds);
        }
        let mut origin = POINT::default();
        let origin_ok = ClientToScreen(window, &mut origin).as_bool();
        json!({"bounds":[bounds.left,bounds.top,bounds.right,bounds.bottom],
            "bounds_source":if dwm {"dwm_extended_frame_bounds"} else {"get_window_rect"},
            "client_origin":[origin.x,origin.y],"client_origin_ok":origin_ok,
            "client_offset":[origin.x-bounds.left,origin.y-bounds.top],
            "visible":IsWindowVisible(window).as_bool(), "minimized":IsIconic(window).as_bool()})
    }
}

fn windows_for_pid(pid: u32) -> Result<Vec<Value>> {
    struct Context {
        pid: u32,
        rows: Vec<Value>,
    }
    unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(param.0 as *mut Context) };
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut pid));
        }
        if pid == ctx.pid {
            let mut text = [0u16; 256];
            let len = unsafe { GetWindowTextW(window, &mut text) };
            let owner = unsafe { GetWindow(window, GW_OWNER) }.ok().map(hwnd_id);
            ctx.rows.push(json!({"hwnd":hwnd_id(window),"pid":pid,
                "title":String::from_utf16_lossy(&text[..len.max(0) as usize]),
                "owner":owner,"geometry":window_geometry(window)}));
        }
        BOOL(1)
    }
    let mut ctx = Context {
        pid,
        rows: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(visit), LPARAM((&mut ctx as *mut Context) as isize))?;
    }
    Ok(ctx.rows)
}

struct Fixture {
    child: Child,
    main: HWND,
    previous_foreground: HWND,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if !self.previous_foreground.0.is_null()
            && owned_by(self.main, self.child.id())
            && unsafe { GetForegroundWindow() } == self.main
        {
            unsafe {
                let _ = SetForegroundWindow(self.previous_foreground);
            }
        }
        if !self.main.0.is_null() && owned_by(self.main, self.child.id()) {
            unsafe {
                let _ = PostMessageW(Some(self.main), WM_APP + 1, WPARAM(10), LPARAM(0));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn fixture_command(window: HWND, command: usize) -> Result<()> {
    unsafe {
        PostMessageW(Some(window), WM_APP + 1, WPARAM(command), LPARAM(0))?;
    }
    thread::sleep(Duration::from_millis(250));
    Ok(())
}

fn start_fixture(out: &Path, activate: bool) -> Result<(Fixture, HWND, PathBuf, Value)> {
    let state_file = out.join("fixture-state.json");
    let exe = std::env::current_exe()?.with_file_name("anyremote-fixture.exe");
    ensure!(
        exe.exists(),
        "build both binaries first: cargo build --bins"
    );
    let previous_foreground = unsafe { GetForegroundWindow() };
    let mut command = Command::new(exe);
    command.arg("--state-file").arg(&state_file);
    if activate {
        command.arg("--activate");
    }
    let child = command.spawn()?;
    let mut fixture = Fixture {
        child,
        main: HWND::default(),
        previous_foreground,
    };
    let state = read_state(&state_file)?;
    ensure!(
        state["pid"].as_u64() == Some(u64::from(fixture.child.id())) && state["running"] == true,
        "fixture state is not from the spawned process: {state}"
    );
    let main = hwnd(state["main_hwnd"].as_u64().context("main_hwnd missing")? as usize);
    ensure!(
        owned_by(main, fixture.child.id()),
        "fixture HWND does not belong to the spawned process"
    );
    fixture.main = main;
    Ok((fixture, main, state_file, state))
}

fn pixel(frame: &CapturedFrame, x: i32, y: i32) -> Option<[u8; 3]> {
    if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
        return None;
    }
    let at = (y as usize * frame.width as usize + x as usize) * 4;
    let p = frame.bgra.get(at..at + 4)?;
    Some([p[2], p[1], p[0]])
}

/// Decode our fixture's 32-bit marker, rejecting colored/non-marker pixels.
fn marker(frame: &CapturedFrame, offset: [i32; 2], y: i32) -> Option<u32> {
    let sync = pixel(frame, offset[0] + 296, offset[1] + y + 8)?;
    if !(sync[0] > 220 && sync[1] < 35 && sync[2] > 220) {
        return None;
    }
    let mut result = 0;
    for bit in 0..32 {
        let p = pixel(frame, offset[0] + 16 + bit * 8 + 4, offset[1] + y + 8)?;
        let inverse = pixel(frame, offset[0] + 320 + bit * 8 + 4, offset[1] + y + 8)?;
        if p.iter().all(|x| *x > 220) && inverse.iter().all(|x| *x < 35) {
            result |= 1 << bit;
        } else if !(p.iter().all(|x| *x < 35) && inverse.iter().all(|x| *x > 220)) {
            return None;
        }
    }
    Some(result)
}

fn offset(geometry: &Value) -> [i32; 2] {
    [
        geometry["client_offset"][0].as_i64().unwrap_or(0) as i32,
        geometry["client_offset"][1].as_i64().unwrap_or(0) as i32,
    ]
}

fn image_properties(frame: &CapturedFrame) -> Value {
    let mut red = 0u64;
    let mut green = 0u64;
    let mut count = 0u64;
    for p in frame.bgra.as_chunks::<4>().0.iter().step_by(16) {
        count += 1;
        if p[2] > 140
            && u16::from(p[2]) > u16::from(p[1]) * 2
            && u16::from(p[2]) > u16::from(p[0]) * 2
        {
            red += 1;
        }
        if p[1] > 140
            && u16::from(p[1]) > u16::from(p[2]) * 2
            && u16::from(p[1]) > u16::from(p[0]) * 2
        {
            green += 1;
        }
    }
    json!({"sampled_red_fraction":red as f64/count.max(1) as f64,
        "sampled_green_fraction":green as f64/count.max(1) as f64})
}

fn save_png(path: &Path, frame: &CapturedFrame) -> Result<usize> {
    let mut rgba = frame.bgra.clone();
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
    }
    fs::write(path, &bytes)?;
    Ok(bytes.len())
}

fn measure(
    capture: &mut WindowCapture,
    window: HWND,
    seconds: u64,
    out: &Path,
    label: &str,
    fixture_markers: bool,
) -> Result<Value> {
    let mut events = BufWriter::new(File::create(out.join(format!("{label}.frames.jsonl")))?);
    let began = Instant::now();
    let source_cutoff = qpc_100ns()?;
    let mut pre_phase_frames = 0u64;
    let mut initial_queued_image = Value::Null;
    let mut frame_count = 0u64;
    let mut timestamps = BTreeSet::new();
    let mut ticks = BTreeSet::new();
    let mut dimensions = BTreeSet::new();
    let mut last_frame = None;
    let mut last_new_tick_at = None;
    let mut last_frame_at = None;
    let mut errors = Vec::new();
    let mut previous_session = Value::Null;
    let mut next_session_check = Instant::now();
    let mut readback_ms = Vec::new();
    while began.elapsed() < Duration::from_secs(seconds) {
        if Instant::now() >= next_session_check {
            let snapshot = session::snapshot();
            if snapshot != previous_session {
                writeln!(
                    events,
                    "{}",
                    json!({"event":"session","elapsed_ms":began.elapsed().as_millis(),"state":snapshot})
                )?;
                previous_session = snapshot;
            }
            next_session_check = Instant::now() + Duration::from_millis(250);
        }
        let before = Instant::now();
        match capture.try_next_frame() {
            Ok(Some(frame)) => {
                let received_qpc = qpc_100ns()?;
                if frame.timestamp_100ns < source_cutoff {
                    if initial_queued_image.is_null() {
                        let filename = format!("{label}.initial-queued.png");
                        let bytes = save_png(&out.join(&filename), &frame)?;
                        initial_queued_image = json!({"file":filename,"png_bytes":bytes,"source_timestamp_100ns":frame.timestamp_100ns,
                            "scope":"queued before measurement; excluded from new frame and tick counts"});
                    }
                    pre_phase_frames += 1;
                    continue;
                }
                readback_ms.push(before.elapsed().as_secs_f64() * 1000.0);
                let geometry = window_geometry(window);
                let marker_offset = offset(&geometry);
                let tick = fixture_markers
                    .then(|| marker(&frame, marker_offset, 80))
                    .flatten();
                let input = fixture_markers
                    .then(|| marker(&frame, marker_offset, 112))
                    .flatten();
                if let Some(tick) = tick
                    && ticks.insert(tick)
                {
                    last_new_tick_at = Some(began.elapsed());
                }
                frame_count += 1;
                timestamps.insert(frame.timestamp_100ns);
                dimensions.insert((frame.width, frame.height));
                last_frame_at = Some(began.elapsed());
                writeln!(
                    events,
                    "{}",
                    json!({"event":"frame","elapsed_ms":began.elapsed().as_millis(),
                    "source_timestamp_100ns":frame.timestamp_100ns,"host_received_qpc_100ns":received_qpc,
                    "source_age_signed_ms":(received_qpc-frame.timestamp_100ns) as f64/10_000.0,
                    "width":frame.width,"height":frame.height,
                    "fixture_tick":tick,"fixture_input_count":input,"geometry":geometry})
                )?;
                last_frame = Some(frame);
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(error) => {
                let text = format!("{error:#}");
                writeln!(
                    events,
                    "{}",
                    json!({"event":"capture_error","elapsed_ms":began.elapsed().as_millis(),"error":text})
                )?;
                if !errors.contains(&text) {
                    errors.push(text);
                }
                if capture.is_closed() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let elapsed = began.elapsed();
    readback_ms.sort_by(f64::total_cmp);
    let percentile = |q: f64| -> Option<f64> {
        readback_ms
            .get(((readback_ms.len().saturating_sub(1)) as f64 * q).round() as usize)
            .copied()
    };
    let image = if let Some(frame) = last_frame.as_ref() {
        let png_bytes = save_png(&out.join(format!("{label}.png")), frame)?;
        json!({"png_bytes":png_bytes,"raw_bgra_bytes":frame.bgra.len(),"colors":image_properties(frame)})
    } else {
        Value::Null
    };
    events.flush()?;
    Ok(
        json!({"phase":label,"duration_ms":elapsed.as_millis(),"frame_count":frame_count,
        "pre_phase_frames_discarded":pre_phase_frames,"source_cutoff_100ns":source_cutoff,
        "initial_queued_image":initial_queued_image,
        "unique_source_timestamps":timestamps.len(),"decoded_unique_fixture_ticks":ticks.len(),
        "first_fixture_tick":ticks.first(),"last_fixture_tick":ticks.last(),"dimensions":dimensions,
        "received_fps":frame_count as f64/elapsed.as_secs_f64(),
        "last_received_frame_age_ms":last_frame_at.map(|at|(elapsed-at).as_millis()),
        "last_new_fixture_tick_age_ms":last_new_tick_at.map(|at|(elapsed-at).as_millis()),
        "capture_readback_ms_p50":percentile(0.5),"capture_readback_ms_p95":percentile(0.95),
        "errors":errors,"capture_closed":capture.is_closed(),"last_image":image,"session_end":previous_session}),
    )
}

pub fn capture_window(id: usize, seconds: u64, out: &Path, include_secondary: bool) -> Result<()> {
    ensure!(id != 0, "HWND must not be zero");
    ensure!(seconds > 0, "seconds must be positive");
    ensure!(
        !out.exists() || fs::read_dir(out)?.next().is_none(),
        "output must be a new or empty directory"
    );
    fs::create_dir_all(out)?;
    let mut capture = WindowCapture::new(hwnd(id), include_secondary)?;
    let result = measure(&mut capture, hwnd(id), seconds, out, "capture", false)?;
    write_json(&out.join("summary.json"), &result)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn input_trial(
    capture: &mut WindowCapture,
    window: HWND,
    state_file: &Path,
    out: &Path,
    focus_wait_seconds: u64,
) -> Result<Value> {
    struct RestoreForeground {
        previous: HWND,
        fixture: HWND,
    }
    impl Drop for RestoreForeground {
        fn drop(&mut self) {
            if !self.previous.0.is_null() && unsafe { GetForegroundWindow() } == self.fixture {
                unsafe {
                    let _ = SetForegroundWindow(self.previous);
                }
            }
        }
    }
    let _restore = RestoreForeground {
        previous: unsafe { GetForegroundWindow() },
        fixture: window,
    };
    unsafe {
        let _ = SetForegroundWindow(window);
    }
    thread::sleep(Duration::from_millis(200));
    if focus_wait_seconds > 0 && unsafe { GetForegroundWindow() } != window {
        println!(
            "Click the AnyRemote Fixture Main window within {focus_wait_seconds}s to allow the F24 input test."
        );
        let wait = Instant::now();
        while wait.elapsed() < Duration::from_secs(focus_wait_seconds)
            && unsafe { GetForegroundWindow() } != window
        {
            thread::sleep(Duration::from_millis(100));
        }
    }
    if unsafe { GetForegroundWindow() } != window {
        return Ok(
            json!({"status":"skipped","reason":"fixture could not be foregrounded; no input injected"}),
        );
    }
    let mut results = Vec::new();
    for trial in 0..5 {
        // Read fixture state, then check foreground immediately before the paired injection.
        let baseline = read_state(state_file)?["input_count"]
            .as_u64()
            .context("input_count missing")?;
        if unsafe { GetForegroundWindow() } != window {
            results.push(json!({"trial":trial,"status":"aborted_focus_changed"}));
            break;
        }
        let key = KEYBDINPUT {
            wVk: VK_F24,
            ..Default::default()
        };
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: key },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        dwFlags: KEYEVENTF_KEYUP,
                        ..key
                    },
                },
            },
        ];
        let began = Instant::now();
        let source_cutoff = qpc_100ns()?;
        let inserted = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        let mut visible_ms = None;
        let mut error = None;
        if inserted == 2 {
            while began.elapsed() < Duration::from_secs(2) {
                match capture.try_next_frame() {
                    Ok(Some(frame)) => {
                        if frame.timestamp_100ns >= source_cutoff
                            && marker(&frame, offset(&window_geometry(window)), 112)
                                .is_some_and(|v| u64::from(v) == baseline + 1)
                        {
                            visible_ms = Some(began.elapsed().as_secs_f64() * 1000.0);
                            save_png(&out.join("input-confirmed.png"), &frame)?;
                            break;
                        }
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(2)),
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                        break;
                    }
                }
            }
        } else if inserted == 1 {
            // A partial insertion must not leave F24 pressed.
            unsafe {
                let _ = SendInput(&inputs[1..], size_of::<INPUT>() as i32);
            }
        }
        thread::sleep(Duration::from_millis(120));
        let after = read_state(state_file)?;
        let confirmed = inserted == 2
            && visible_ms.is_some()
            && after["input_count"].as_u64() == Some(baseline + 1)
            && after["last_input_hwnd"].as_u64() == Some(hwnd_id(window) as u64)
            && after["last_input"].as_str()
                == Some(format!("key vk={} hwnd={}", VK_F24.0, hwnd_id(window)).as_str());
        results.push(json!({"trial":trial,"send_input_inserted":inserted,"input_count_before":baseline,
            "input_count_after":after["input_count"],"last_input_hwnd":after["last_input_hwnd"],"last_input":after["last_input"],"confirmed":confirmed,
            "inject_to_captured_marker_ms":visible_ms,"error":error}));
    }
    Ok(
        json!({"status":"completed","method":"paired SendInput F24 keydown/key-up; fixture foreground checked before each pair", "trials":results,
        "metric_scope":"local injection to CPU-readback marker; no network, encoder or client display"}),
    )
}

pub fn scenario(
    out: &Path,
    seconds: u64,
    allow_input: bool,
    focus_wait_seconds: u64,
) -> Result<()> {
    ensure!(
        focus_wait_seconds <= 60,
        "focus-wait-seconds must not exceed 60"
    );
    ensure!(
        (1..=30).contains(&seconds),
        "phase-seconds must be between 1 and 30"
    );
    ensure!(
        !out.exists() || fs::read_dir(out)?.next().is_none(),
        "output must be a new or empty directory"
    );
    fs::create_dir_all(out)?;
    let out = fs::canonicalize(out)?;
    let (fixture, main, state_file, state) = start_fixture(&out, allow_input)?;
    let pid = fixture.child.id();
    write_json(&out.join("environment.json"), &session::snapshot())?;
    write_json(
        &out.join("windows-start.json"),
        &json!(windows_for_pid(pid)?),
    )?;
    let mut report = json!({"started_unix_ms":now_ms(),"fixture_pid":pid,"fixture_initial_state":state,
        "capture_path":"WGC -> D3D11 staging -> CPU BGRA (measurement path, not optimized media path)",
        "phases":[],"scope":"own Win32 GDI fixture only; no lock, UAC, RDP handoff or Windows setting changes"});
    write_json(&out.join("summary.json"), &report)?;
    let mut capture = WindowCapture::new(main, false)?;
    if allow_input {
        report["input_at_start"] =
            input_trial(&mut capture, main, &state_file, &out, focus_wait_seconds)?;
        write_json(&out.join("summary.json"), &report)?;
    }
    for (name, command) in [
        ("baseline", 0),
        ("popup_main_only", 1),
        ("occluded", 3),
        ("unoccluded", 4),
        ("resized", 5),
        ("minimized", 6),
        ("restored", 7),
        ("hidden", 8),
        ("shown", 9),
    ] {
        ensure!(
            owned_by(main, pid),
            "fixture window is no longer owned by its original process"
        );
        if name == "occluded" {
            fixture_command(main, 2)?;
        }
        if command != 0 {
            fixture_command(main, command)?;
        }
        let mut recovery = Value::Null;
        if matches!(name, "restored" | "shown") && capture.is_closed() {
            match WindowCapture::new(main, false) {
                Ok(replacement) => {
                    capture = replacement;
                    recovery = json!({"recreated":true});
                }
                Err(e) => recovery = json!({"recreated":false,"error":format!("{e:#}")}),
            }
        }
        println!("Measuring {name}...");
        let before = read_state(&state_file)?;
        let mut result = measure(&mut capture, main, seconds, &out, name, true)?;
        result["recovery"] = recovery;
        result["fixture_before"] = before;
        result["fixture_after"] = read_state(&state_file)?;
        result["windows"] = json!(windows_for_pid(pid)?);
        report["phases"].as_array_mut().unwrap().push(result);
        write_json(&out.join("summary.json"), &report)?;
        if name == "popup_main_only" {
            let state = read_state(&state_file)?;
            let popup = hwnd(state["popup_hwnd"].as_u64().context("popup_hwnd missing")? as usize);
            let mut popup_capture = WindowCapture::new(popup, false)?;
            let result = measure(
                &mut popup_capture,
                popup,
                seconds,
                &out,
                "popup_separate",
                false,
            )?;
            report["phases"].as_array_mut().unwrap().push(result);
            drop(popup_capture);
            // This API is optional and capability failure is recorded, not hidden.
            match WindowCapture::new(main, true) {
                Ok(mut secondary) => {
                    let result = measure(
                        &mut secondary,
                        main,
                        seconds,
                        &out,
                        "popup_include_secondary",
                        true,
                    )?;
                    report["phases"].as_array_mut().unwrap().push(result);
                }
                Err(e) => report["secondary_windows_error"] = json!(format!("{e:#}")),
            }
            write_json(&out.join("summary.json"), &report)?;
        }
    }
    report["input"] = if allow_input {
        input_trial(&mut capture, main, &state_file, &out, 0)?
    } else {
        json!({"status":"not_requested","enable":"--allow-input"})
    };
    report["fixture_final_state"] = read_state(&state_file)?;
    report["ended_unix_ms"] = json!(now_ms());
    write_json(&out.join("summary.json"), &report)?;
    drop(capture);
    drop(fixture);
    println!("Saved {}", out.join("summary.json").display());
    Ok(())
}

pub fn watch_fixture(seconds: u64, out: &Path) -> Result<()> {
    ensure!(
        (1..=600).contains(&seconds),
        "seconds must be between 1 and 600"
    );
    ensure!(
        !out.exists() || fs::read_dir(out)?.next().is_none(),
        "output must be a new or empty directory"
    );
    fs::create_dir_all(out)?;
    let out = fs::canonicalize(out)?;
    let (mut fixture, window, state_file, state) = start_fixture(&out, false)?;
    let mut report = json!({"started_unix_ms":now_ms(),"fixture_pid":fixture.child.id(),"fixture_initial_state":state,
        "environment":session::snapshot(),"observations":[],
        "scope":"Observes our fixture only. User performs transitions; this command does not lock, unlock, trigger UAC, inject input, or change session/settings."});
    write_json(&out.join("summary.json"), &report)?;
    let mut capture = WindowCapture::new(window, false)?;
    let began = Instant::now();
    let mut index = 0;
    let mut needs_recreate = false;
    println!(
        "Observing fixture PID {} HWND {} for {seconds}s; manual transitions can begin.",
        fixture.child.id(),
        hwnd_id(window)
    );
    while began.elapsed() < Duration::from_secs(seconds) {
        if fixture.child.try_wait()?.is_some() || !owned_by(window, fixture.child.id()) {
            report["stopped_reason"] = json!("fixture exited or window ownership changed");
            break;
        }
        let mut recovery = Value::Null;
        if capture.is_closed() || needs_recreate {
            match WindowCapture::new(window, false) {
                Ok(replacement) => {
                    capture = replacement;
                    recovery = json!({"recreated":true});
                }
                Err(e) => recovery = json!({"recreated":false,"error":format!("{e:#}")}),
            }
        }
        let before = read_state(&state_file)?;
        let started_ms = now_ms();
        let interval_start = Instant::now();
        let mut observation = measure(
            &mut capture,
            window,
            1,
            &out,
            &format!("observation-{index:04}"),
            true,
        )?;
        observation["started_unix_ms"] = json!(started_ms);
        observation["fixture_before"] = before;
        observation["fixture_after"] = read_state(&state_file)?;
        observation["recovery"] = recovery;
        needs_recreate = observation["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty());
        report["observations"]
            .as_array_mut()
            .unwrap()
            .push(observation);
        write_json(&out.join("summary.json"), &report)?;
        index += 1;
        // A terminal capture error must not create an unbounded retry loop.
        if let Some(remaining) = Duration::from_secs(1).checked_sub(interval_start.elapsed()) {
            thread::sleep(remaining);
        }
    }
    report["fixture_final_state"] = read_state(&state_file)?;
    report["ended_unix_ms"] = json!(now_ms());
    write_json(&out.join("summary.json"), &report)?;
    drop(capture);
    drop(fixture);
    println!("Saved {}", out.join("summary.json").display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_frames_cannot_confirm_input() {
        for fill in [0, 255] {
            let frame = CapturedFrame {
                gpu: None,
                width: 600,
                height: 180,
                bgra: vec![fill; 600 * 180 * 4],
                timestamp_100ns: 0,
            };
            assert_eq!(marker(&frame, [0, 0], 112), None);
        }
    }

    #[test]
    fn marker_requires_both_sync_and_inverse_bits() {
        for value in [0u32, 1, 0x13579BDF, u32::MAX] {
            let mut frame = CapturedFrame {
                gpu: None,
                width: 600,
                height: 180,
                bgra: vec![0; 600 * 180 * 4],
                timestamp_100ns: 0,
            };
            let mut put = |x: usize, rgb: [u8; 3]| {
                let p = (120 * 600 + x) * 4;
                frame.bgra[p..p + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            };
            put(296, [255, 0, 255]);
            for bit in 0..32 {
                let color = if value & (1 << bit) != 0 { 255 } else { 0 };
                put(20 + bit * 8, [color; 3]);
                put(324 + bit * 8, [255 - color; 3]);
            }
            assert_eq!(marker(&frame, [0, 0], 112), Some(value));
            let inverse_pixel = (120 * 600 + 324) * 4;
            frame.bgra[inverse_pixel..inverse_pixel + 3].fill(127);
            assert_eq!(marker(&frame, [0, 0], 112), None);
        }
    }
}
