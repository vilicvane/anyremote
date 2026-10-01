//! Bounded F24 routing experiment. Never locks/unlocks, changes desktops, or elevates.
//! Locked trials intentionally observe global SendInput routing; it has no HWND target.
use super::{
    hwnd_id, marker, now_ms, offset, owned_by, qpc_100ns, read_state, save_png, start_fixture,
    window_geometry, write_json,
};
use crate::{capture::WindowCapture, session};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, GetLastError, HWND, LPARAM, SetLastError, WIN32_ERROR, WPARAM},
    System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
            SendInput, VK_CONTROL, VK_F24, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
            GetWindowThreadProcessId, PostMessageW, WM_APP,
        },
    },
};
use windows::core::PWSTR;

fn cue(window: HWND, phase: usize) -> Result<()> {
    unsafe { PostMessageW(Some(window), WM_APP + 3, WPARAM(phase), LPARAM(0)) }?;
    Ok(())
}

fn gui(thread_id: u32) -> Value {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    match unsafe { GetGUIThreadInfo(thread_id, &mut info) } {
        Ok(()) => {
            json!({"active":hwnd_id(info.hwndActive),"focus":hwnd_id(info.hwndFocus),"flags":info.flags.0})
        }
        Err(error) => json!({"error":error.to_string()}),
    }
}

fn context(window: HWND) -> Value {
    let before = qpc_100ns().ok();
    let state = session::snapshot();
    let foreground = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    let tid = unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
    let fixture_tid = unsafe { GetWindowThreadProcessId(window, None) };
    let mut class = [0u16; 128];
    let count = unsafe { GetClassNameW(foreground, &mut class) }.max(0) as usize;
    let image = if pid == 0 {
        Value::Null
    } else {
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => {
                let mut path = vec![0u16; 1024];
                let mut length = path.len() as u32;
                let result = unsafe {
                    QueryFullProcessImageNameW(
                        handle,
                        PROCESS_NAME_WIN32,
                        PWSTR(path.as_mut_ptr()),
                        &mut length,
                    )
                };
                let _ = unsafe { CloseHandle(handle) };
                match result {
                    Ok(()) => json!(String::from_utf16_lossy(&path[..length as usize])),
                    Err(e) => json!({"error":e.to_string()}),
                }
            }
            Err(e) => json!({"error":e.to_string()}),
        }
    };
    json!({"unix_ms":now_ms(),"qpc_before_100ns":before,"qpc_after_100ns":qpc_100ns().ok(),
        "session":state,"foreground":{"hwnd":hwnd_id(foreground),"pid":pid,"tid":tid,
            "class":String::from_utf16_lossy(&class[..count]),"image":image},
        "foreground_gui":gui(0),"fixture_gui":gui(fixture_tid)})
}

fn locked(state: &Value) -> Option<bool> {
    state["session"]["process_session"]["lock"]["locked"].as_bool()
}
fn input_name(state: &Value) -> Option<&str> {
    state["session"]["input_desktop"]["name"].as_str()
}
fn modifiers() -> Vec<u16> {
    [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN, VK_F24]
        .into_iter()
        .filter(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
        .map(|k| k.0)
        .collect()
}
fn unlocked_focus(state: &Value, window: HWND) -> bool {
    locked(state) == Some(false)
        && input_name(state) == Some("Default")
        && state["foreground"]["hwnd"].as_u64() == Some(hwnd_id(window) as u64)
        && state["fixture_gui"]["focus"].as_u64() == Some(hwnd_id(window) as u64)
}
fn input_pair(nonce: usize) -> [INPUT; 2] {
    let key = KEYBDINPUT {
        wVk: VK_F24,
        dwExtraInfo: nonce,
        ..Default::default()
    };
    [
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
    ]
}

fn read_events(path: &Path) -> Result<Vec<Value>> {
    let text = fs::read_to_string(path)?;
    // A reader may see the final record while it is being written; only consume
    // newline-terminated records and reject malformed complete records.
    text.split_inclusive('\n')
        .filter(|s| s.ends_with('\n') && !s.trim().is_empty())
        .map(|s| serde_json::from_str(s).context("invalid complete fixture input event"))
        .collect()
}

fn classify(trial: &Value, events: &[Value], fixture_pid: u32, window: usize) -> Value {
    let matching: Vec<_> = events
        .iter()
        .filter(|e| {
            e["extra_info"] == trial["nonce"] && e["pid"] == fixture_pid && e["hwnd"] == window
        })
        .collect();
    let downs: Vec<_> = matching
        .iter()
        .filter(|e| e["event"] == "f24_keydown")
        .collect();
    let ups: Vec<_> = matching
        .iter()
        .filter(|e| e["event"] == "f24_keyup")
        .collect();
    let wanted = trial["expected_locked"].as_bool();
    let paired = downs.len() == 1 && ups.len() == 1;
    let receive_same_phase = paired
        && matching
            .iter()
            .all(|e| e["process_session"]["lock"]["locked"].as_bool() == wanted);
    let sender_same_phase = locked(&trial["before"]) == wanted && locked(&trial["after"]) == wanted;
    let pixel = trial["pixel_confirmation"].is_object();
    let status = if trial["inserted_count"] != 2 {
        "injection_incomplete"
    } else if !sender_same_phase {
        "sender_transition_ambiguous"
    } else if paired && receive_same_phase && pixel {
        "delivered_and_visible_in_phase"
    } else if paired && receive_same_phase {
        "delivered_without_confirmed_pixels"
    } else if paired
        && wanted == Some(true)
        && matching
            .iter()
            .all(|e| e["process_session"]["lock"]["locked"] == false)
    {
        "delivered_after_unlock"
    } else if matching.is_empty() {
        "target_delivery_not_observed"
    } else {
        "partial_or_transition_ambiguous"
    };
    json!({"status":status,"matched_downs":downs.len(),"matched_ups":ups.len(),
        "sender_stayed_in_phase":sender_same_phase,"received_in_expected_phase":receive_same_phase,
        "pixel_confirmed_in_expected_phase":pixel,"events":matching})
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TrialCounts {
    baseline: usize,
    locked: usize,
    recovery: usize,
}

impl TrialCounts {
    fn remaining(self, phase: &str) -> usize {
        match phase {
            "baseline" => 2usize.saturating_sub(self.baseline),
            "locked" => 3usize.saturating_sub(self.locked),
            "recovery" => 2usize.saturating_sub(self.recovery),
            _ => 0,
        }
    }

    /// Charge an attempted pair once, irrespective of delivery or later relocks.
    fn reserve(&mut self, phase: &str) -> Option<usize> {
        let (count, limit) = match phase {
            "baseline" => (&mut self.baseline, 2),
            "locked" => (&mut self.locked, 3),
            "recovery" => (&mut self.recovery, 2),
            _ => return None,
        };
        if *count >= limit {
            return None;
        }
        let index = *count;
        *count += 1;
        Some(index)
    }
}

fn ready_for_trial(
    phase: &str,
    counts: TrialCounts,
    lock: Option<bool>,
    lock_stable: bool,
    unlock_stable: bool,
    inputs_stopped: bool,
) -> bool {
    if inputs_stopped || counts.remaining(phase) == 0 {
        return false;
    }
    match phase {
        "baseline" => lock == Some(false),
        "locked" => lock == Some(true) && lock_stable,
        "recovery" => lock == Some(false) && unlock_stable,
        _ => false,
    }
}

#[derive(Default)]
struct TransitionTiming {
    locked_since: Option<Duration>,
    unlocked_since: Option<Duration>,
}

impl TransitionTiming {
    fn observe(&mut self, now: Duration, lock: Option<bool>) {
        match lock {
            Some(true) => {
                self.locked_since.get_or_insert(now);
                self.unlocked_since = None;
            }
            Some(false) => {
                self.locked_since = None;
                self.unlocked_since.get_or_insert(now);
            }
            None => {
                self.locked_since = None;
                self.unlocked_since = None;
            }
        }
    }

    fn locked_stable(&self, now: Duration) -> bool {
        self.locked_since
            .is_some_and(|since| now.saturating_sub(since) >= Duration::from_millis(1500))
    }

    fn unlocked_stable(&self, now: Duration) -> bool {
        self.unlocked_since
            .is_some_and(|since| now.saturating_sub(since) >= Duration::from_secs(2))
    }
}

/// Partial insertion and deferred key release take precedence over all budgets;
/// no relock can restart trials after input has been stopped.
fn advance_phase(
    phase: &'static str,
    counts: TrialCounts,
    lock: Option<bool>,
    lock_stable: bool,
    unlock_stable: bool,
    inputs_stopped: bool,
    deferred_release: bool,
) -> &'static str {
    if inputs_stopped {
        return if !deferred_release {
            "complete"
        } else if lock == Some(false) {
            "recovery"
        } else {
            "await_unlock"
        };
    }
    match phase {
        "baseline" if counts.baseline >= 2 => "await_lock",
        "await_lock" if lock == Some(true) && lock_stable => {
            if counts.locked < 3 {
                "locked"
            } else {
                "await_unlock"
            }
        }
        "await_lock" if lock == Some(false) && counts.locked > 0 && counts.recovery < 2 => {
            "unlock_observation"
        }
        "locked" if lock == Some(false) => "unlock_observation",
        "locked" if lock.is_none() => "await_lock",
        "locked" if counts.locked >= 3 => "await_unlock",
        "await_unlock" if lock == Some(false) => "unlock_observation",
        "unlock_observation" | "recovery" if lock == Some(true) => {
            if counts.locked < 3 {
                "await_lock"
            } else {
                "await_unlock"
            }
        }
        "unlock_observation" if lock == Some(false) && unlock_stable => "recovery",
        "recovery" if lock.is_none() => "unlock_observation",
        "recovery" if counts.recovery >= 2 => {
            if counts.locked >= 3 {
                "complete"
            } else {
                "await_lock"
            }
        }
        _ => phase,
    }
}

pub fn run(out: &Path, seconds: u64, allow_input: bool, observe_only: bool) -> Result<()> {
    ensure!(
        allow_input != observe_only,
        "choose --allow-input or --observe-only explicitly"
    );
    ensure!(
        if observe_only {
            (1..=10).contains(&seconds)
        } else {
            (30..=150).contains(&seconds)
        },
        "invalid observation duration"
    );
    ensure!(!out.exists(), "use a new output directory");
    let environment = session::snapshot();
    ensure!(
        environment["thread_desktop"]["name"] == "Default",
        "launch from the real Default desktop"
    );
    ensure!(
        environment["process_token"]["integrity"]["name"] == "medium"
            && environment["process_token"]["elevated"] == false,
        "this experiment requires an unelevated Medium sender"
    );
    fs::create_dir_all(out)?;
    let out = fs::canonicalize(out)?;
    let (mut fixture, window, state_file, initial_state) = start_fixture(&out, false)?;
    let fixture_pid = fixture.child.id();
    let mut report = json!({"started_unix_ms":now_ms(),"environment":environment,"fixture_pid":fixture_pid,
        "fixture_hwnd":hwnd_id(window),"fixture_initial_state":initial_state,"observe_only":observe_only,
        "maximum_seconds":seconds,"deadline_kind":"cooperative; external script watchdog handles a stalled process",
        "scope":"Own fixture and up to 7 tagged F24 pairs (2 baseline, 3 locked, 2 recovery). No text, elevation, lock/unlock, desktop or policy changes.",
        "trials":[],"phases":[],"capture_errors":[],"release_cleanup":[]});
    write_json(&out.join("summary.json"), &report)?;
    let outcome = (|| -> Result<()> {
        let mut capture = WindowCapture::new(window, false)?;
        let mut capture_available = true;
        let mut next_capture_rebuild = Instant::now();
        let mut timeline = BufWriter::new(File::create(out.join("timeline.jsonl"))?);
        let mut frames = BufWriter::new(File::create(out.join("frames.jsonl"))?);
        let began = Instant::now();
        let deadline = began + Duration::from_secs(seconds);
        let event_path = out.join("input-events.jsonl");
        let nonce_base = 0x4152_0000_0000_0000u64 | (((now_ms() as u64) & 0xffff_ffff) << 8);
        let mut trials: Vec<Value> = Vec::new();
        let mut events = Vec::new();
        let mut phase = if observe_only {
            "observe_only"
        } else {
            "baseline"
        };
        let mut trial_counts = TrialCounts::default();
        let mut transition_timing = TransitionTiming::default();
        let mut pending: Option<(usize, Instant)> = None;
        let mut next_send = began;
        let mut next_sample = began;
        let mut last_context = context(window);
        let mut total_frames = 0u64;
        let mut locked_frames = 0u64;
        let mut last_frame = None;
        let mut deferred_release: Option<usize> = None;
        let mut inputs_stopped = false;
        let mut saw_locked = false;
        let mut saw_unlocked_again = false;
        if !observe_only {
            cue(window, 1)?;
        }
        while Instant::now() < deadline {
            ensure!(
                fixture.child.try_wait()?.is_none() && owned_by(window, fixture_pid),
                "fixture exited or HWND identity changed"
            );
            let now = Instant::now();
            if now >= next_sample {
                last_context = context(window);
                ensure!(
                    last_context["session"]["process_session"]["id"]
                        == environment["process_session"]["id"]
                        && last_context["session"]["thread_desktop"]["name"] == "Default",
                    "sender session or desktop changed"
                );
                ensure!(
                    last_context["session"]["active_console_session_id"]
                        == environment["process_session"]["id"]
                        && last_context["session"]["process_session"]["connection"]["state"]["value"]
                            == 0,
                    "console session disconnected or moved; stopping this console-only experiment"
                );
                if event_path.exists() {
                    events = read_events(&event_path)?;
                }
                writeln!(
                    timeline,
                    "{}",
                    json!({"elapsed_ms":began.elapsed().as_millis(),"phase":phase,"context":last_context})
                )?;
                timeline.flush()?;
                next_sample = now + Duration::from_millis(100);
            }
            // Observe transitions even while a previous trial awaits its receipt.
            // Every relock starts a fresh stability interval; every unlock starts
            // a fresh silent observation interval. Neither resets trial budgets.
            transition_timing.observe(began.elapsed(), locked(&last_context));
            match locked(&last_context) {
                Some(true) => {
                    saw_locked = true;
                }
                Some(false) => {
                    saw_unlocked_again |= saw_locked;
                }
                None => {}
            }
            if !capture_available && now >= next_capture_rebuild {
                match WindowCapture::new(window, false) {
                    Ok(replacement) => {
                        capture = replacement;
                        capture_available = true;
                        writeln!(
                            timeline,
                            "{}",
                            json!({"event":"capture_recreated","unix_ms":now_ms()})
                        )?;
                    }
                    Err(error) => {
                        report["capture_errors"].as_array_mut().unwrap().push(json!({"stage":"recreate","unix_ms":now_ms(),"error":format!("{error:#}")}));
                    }
                }
                next_capture_rebuild = now + Duration::from_secs(1);
            }
            let captured = if capture_available {
                capture.try_next_frame()
            } else {
                Ok(None)
            };
            match captured {
                Ok(Some(frame)) => {
                    let position = offset(&window_geometry(window));
                    let tag = marker(&frame, position, 176);
                    let input_count = marker(&frame, position, 112);
                    let tick = marker(&frame, position, 80);
                    let frame_lock = locked(&last_context);
                    let received_qpc = qpc_100ns()?;
                    total_frames += 1;
                    if frame_lock == Some(true) {
                        locked_frames += 1;
                    }
                    writeln!(
                        frames,
                        "{}",
                        json!({"unix_ms":now_ms(),"received_qpc_100ns":received_qpc,
                        "source_qpc_100ns":frame.timestamp_100ns,"phase":phase,"last_session_sample_unix_ms":last_context["unix_ms"],
                        "locked":frame_lock,"f24_down_tag":tag,"input_count":input_count,"tick":tick})
                    )?;
                    for (index, trial) in trials.iter_mut().enumerate() {
                        if trial["pixel_confirmation"].is_null()
                            && tag.map(u64::from) == trial["pixel_tag"].as_u64()
                            && frame_lock == trial["expected_locked"].as_bool()
                            && frame.timestamp_100ns
                                >= trial["send_qpc_before_100ns"].as_i64().unwrap_or(i64::MAX)
                        {
                            let verified_environment = session::snapshot();
                            if verified_environment["process_session"]["lock"]["locked"].as_bool()
                                != trial["expected_locked"].as_bool()
                            {
                                continue;
                            }
                            let filename = format!("trial-{index:02}-confirmed.png");
                            save_png(&out.join(&filename), &frame)?;
                            trial["pixel_confirmation"] = json!({"file":filename,"received_qpc_100ns":received_qpc,
                                "source_qpc_100ns":frame.timestamp_100ns,"locked":frame_lock,"tag":tag,"input_count":input_count,
                                "verified_environment_after_readback":verified_environment});
                        }
                    }
                    last_frame = Some(frame);
                }
                Ok(None) => {}
                Err(error) => {
                    report["capture_errors"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"unix_ms":now_ms(),"error":format!("{error:#}")}));
                    capture_available = false;
                    next_capture_rebuild = now + Duration::from_secs(1);
                }
            }
            if observe_only {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            if let Some((index, started)) = pending {
                let assessment = classify(&trials[index], &events, fixture_pid, hwnd_id(window));
                if started.elapsed() >= Duration::from_secs(2)
                    || assessment["status"] == "delivered_and_visible_in_phase"
                {
                    trials[index]["initial_assessment"] = assessment;
                    pending = None;
                    next_send = Instant::now()
                        + if phase == "locked" {
                            Duration::from_secs(4)
                        } else {
                            Duration::from_millis(400)
                        };
                    report["trials"] = json!(trials);
                    write_json(&out.join("summary.json"), &report)?;
                }
            }
            if pending.is_none() {
                let old_phase = phase;
                if !inputs_stopped
                    && phase == "baseline"
                    && trial_counts.baseline == 2
                    && !trials.iter().all(|t| {
                        t["initial_assessment"]["status"] == "delivered_and_visible_in_phase"
                    })
                {
                    report["stopped_reason"] = json!("baseline_not_confirmed");
                    break;
                }
                phase = advance_phase(
                    phase,
                    trial_counts,
                    locked(&last_context),
                    transition_timing.locked_stable(began.elapsed()),
                    transition_timing.unlocked_stable(began.elapsed()),
                    inputs_stopped,
                    deferred_release.is_some(),
                );
                if old_phase != phase {
                    match phase {
                        "await_lock" if locked(&last_context) != Some(true) => cue(window, 2)?,
                        "unlock_observation" => cue(window, 3)?,
                        "complete" => cue(window, 4)?,
                        _ => {}
                    }
                    report["phases"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"phase":phase,"unix_ms":now_ms(),"context":last_context}));
                    report["current_phase"] = json!(phase);
                    write_json(&out.join("summary.json"), &report)?;
                }
                if phase == "complete" {
                    break;
                }
                if phase == "recovery"
                    && unlocked_focus(&last_context, window)
                    && let Some(nonce) = deferred_release
                {
                    let release_context = context(window);
                    if !unlocked_focus(&release_context, window)
                        || !owned_by(window, fixture_pid)
                        || release_context["session"]["process_session"]["id"]
                            != environment["process_session"]["id"]
                    {
                        continue;
                    }
                    deferred_release = None;
                    let pair = input_pair(nonce);
                    let inserted = unsafe { SendInput(&pair[1..], size_of::<INPUT>() as i32) };
                    report["release_cleanup"].as_array_mut().unwrap().push(json!({"nonce":nonce,"inserted":inserted,"phase":"recovery","context":release_context}));
                    if inserted != 1 {
                        deferred_release = Some(nonce);
                        report["stopped_reason"] = json!("release_unconfirmed");
                        break;
                    }
                }
                let wanted_lock = phase == "locked";
                let eligible = ready_for_trial(
                    phase,
                    trial_counts,
                    locked(&last_context),
                    transition_timing.locked_stable(began.elapsed()),
                    transition_timing.unlocked_stable(began.elapsed()),
                    inputs_stopped,
                ) && now >= next_send
                    && (wanted_lock || unlocked_focus(&last_context, window));
                if eligible {
                    // Re-read everything immediately before the call. Unknown input
                    // desktop during locked trials is retained as an observation.
                    let before = context(window);
                    let before_lock = locked(&before);
                    if before_lock != locked(&last_context) {
                        writeln!(
                            timeline,
                            "{}",
                            json!({"event":"transition_observation","source":"before_send",
                            "unix_ms":before["unix_ms"],"qpc_before_100ns":before["qpc_before_100ns"],
                            "qpc_after_100ns":before["qpc_after_100ns"],"previous_locked":locked(&last_context),"locked":before_lock})
                        )?;
                        timeline.flush()?;
                    }
                    transition_timing.observe(began.elapsed(), before_lock);
                    last_context = before.clone();
                    if !ready_for_trial(
                        phase,
                        trial_counts,
                        before_lock,
                        transition_timing.locked_stable(began.elapsed()),
                        transition_timing.unlocked_stable(began.elapsed()),
                        inputs_stopped,
                    ) || (!wanted_lock && !unlocked_focus(&before, window))
                    {
                        continue;
                    }
                    if !modifiers().is_empty() {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    ensure!(trials.len() < 7, "global input budget exceeded");
                    let nonce = usize::try_from(nonce_base | (trials.len() as u64 + 1))?;
                    let pair = input_pair(nonce);
                    let send_qpc = qpc_100ns()?;
                    let phase_index = trial_counts
                        .reserve(phase)
                        .context("phase input budget exceeded")?;
                    unsafe {
                        SetLastError(WIN32_ERROR(0));
                    }
                    let inserted = unsafe { SendInput(&pair, size_of::<INPUT>() as i32) };
                    let error = unsafe { GetLastError() }.0;
                    let after = context(window);
                    let after_lock = locked(&after);
                    transition_timing.observe(began.elapsed(), after_lock);
                    last_context = after.clone();
                    let mut cleanup = Value::Null;
                    if inserted == 1 {
                        inputs_stopped = true;
                        if input_name(&before) == Some("Default")
                            && input_name(&before) == input_name(&after)
                            && before["foreground"]["hwnd"]
                                .as_u64()
                                .is_some_and(|hwnd| hwnd != 0)
                            && before["foreground"] == after["foreground"]
                            && locked(&after) == Some(wanted_lock)
                        {
                            let release =
                                unsafe { SendInput(&pair[1..], size_of::<INPUT>() as i32) };
                            cleanup = json!({"attempted":true,"inserted":release});
                            if release != 1 {
                                deferred_release = Some(nonce);
                            }
                        } else {
                            deferred_release = Some(nonce);
                            cleanup = json!({"deferred_until_unlocked_fixture_focus":true});
                        }
                    }
                    // Attempt immediate release before any fallible timeline I/O.
                    if after_lock != before_lock {
                        writeln!(
                            timeline,
                            "{}",
                            json!({"event":"transition_observation","source":"after_send",
                            "unix_ms":after["unix_ms"],"qpc_before_100ns":after["qpc_before_100ns"],
                            "qpc_after_100ns":after["qpc_after_100ns"],"previous_locked":before_lock,"locked":after_lock})
                        )?;
                        timeline.flush()?;
                    }
                    let trial = json!({"phase":phase,"phase_index":phase_index,"nonce":nonce,"nonce_hex":format!("0x{nonce:016X}"),
                        "pixel_tag":nonce as u32,"expected_locked":wanted_lock,"before":before,"after":after,
                        "send_qpc_before_100ns":send_qpc,"inserted_count":inserted,"requested_count":2,
                        "last_error_raw":error,"last_error_note":"not a UIPI diagnosis; may be zero even when blocked",
                        "modifier_check_note":"zero does not prove released when caller desktop is inactive",
                        "release_cleanup":cleanup,"pixel_confirmation":null});
                    trials.push(trial);
                    report["trials"] = json!(trials);
                    report["trial_counts"] = json!({"baseline":trial_counts.baseline,"locked":trial_counts.locked,"recovery":trial_counts.recovery});
                    report["deferred_release_nonce"] = json!(deferred_release);
                    write_json(&out.join("summary.json"), &report)?;
                    pending = Some((trials.len() - 1, Instant::now()));
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        if event_path.exists() {
            events = read_events(&event_path)?;
        }
        for trial in &mut trials {
            trial["final_assessment"] = classify(trial, &events, fixture_pid, hwnd_id(window));
        }
        if let Some(frame) = last_frame {
            save_png(&out.join("last-frame.png"), &frame)?;
        }
        frames.flush()?;
        timeline.flush()?;
        report["trials"] = json!(trials);
        report["trial_counts"] = json!({"baseline":trial_counts.baseline,"locked":trial_counts.locked,"recovery":trial_counts.recovery});
        report["remaining_trials"] = json!({"baseline":2usize.saturating_sub(trial_counts.baseline),
            "locked":3usize.saturating_sub(trial_counts.locked),"recovery":2usize.saturating_sub(trial_counts.recovery)});
        report["pending_trial_index"] = json!(pending.map(|(index, _)| index));
        report["current_phase"] = json!(phase);
        report["saw_locked"] = json!(saw_locked);
        report["saw_unlocked_again"] = json!(saw_unlocked_again);
        report["frame_count"] = json!(total_frames);
        report["frames_sampled_while_locked"] = json!(locked_frames);
        report["deferred_release_nonce"] = json!(deferred_release);
        report["all_fixture_f24_events"] = json!(events);
        report["deadline_reached"] = json!(Instant::now() >= deadline);
        if !observe_only {
            report["trial_plan_complete"] = json!(
                phase == "complete"
                    && !inputs_stopped
                    && trial_counts
                        == TrialCounts {
                            baseline: 2,
                            locked: 3,
                            recovery: 2
                        }
            );
            if report["stopped_reason"].is_null() {
                if inputs_stopped {
                    report["stopped_reason"] = json!("input_stopped_after_partial_insertion");
                } else if phase != "complete" && Instant::now() >= deadline {
                    report["stopped_reason"] = json!("deadline_before_sequence_complete");
                }
            }
        }
        report["fixture_final_state"] = read_state(&state_file)?;
        Ok(())
    })();
    if let Err(error) = &outcome {
        report["error"] = json!(format!("{error:#}"));
    }
    report["ended_unix_ms"] = json!(now_ms());
    drop(fixture);
    report["fixture_closed"] = json!(!owned_by(window, fixture_pid));
    write_json(&out.join("summary.json"), &report)?;
    println!("Saved {}", out.join("summary.json").display());
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(
        phase: &mut &'static str,
        counts: TrialCounts,
        timing: &mut TransitionTiming,
        elapsed_ms: u64,
        lock: Option<bool>,
    ) {
        let elapsed = Duration::from_millis(elapsed_ms);
        timing.observe(elapsed, lock);
        *phase = advance_phase(
            phase,
            counts,
            lock,
            timing.locked_stable(elapsed),
            timing.unlocked_stable(elapsed),
            false,
            false,
        );
    }

    #[test]
    fn hello_unlock_then_relock_resumes_remaining_trials() {
        let mut counts = TrialCounts::default();
        assert_eq!(counts.reserve("baseline"), Some(0));
        assert_eq!(counts.reserve("baseline"), Some(1));
        let mut phase = "baseline";
        let mut timing = TransitionTiming::default();
        step(&mut phase, counts, &mut timing, 0, Some(false));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 100, Some(true));
        step(&mut phase, counts, &mut timing, 1599, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 1600, Some(true));
        assert_eq!(phase, "locked");
        assert_eq!(counts.reserve(phase), Some(0));

        // Windows Hello unlocks after a 3.8-second first lock interval.
        step(&mut phase, counts, &mut timing, 3900, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 5899, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 5900, Some(false));
        assert_eq!(phase, "recovery");
        assert_eq!(counts.reserve(phase), Some(0));

        // A second, 51-second lock must resume at locked trial index 1.
        step(&mut phase, counts, &mut timing, 6400, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 7899, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 7900, Some(true));
        assert_eq!(phase, "locked");
        assert_eq!(counts.reserve(phase), Some(1));
        step(&mut phase, counts, &mut timing, 12000, Some(true));
        assert_eq!(counts.reserve(phase), Some(2));
        step(&mut phase, counts, &mut timing, 12100, Some(true));
        assert_eq!(phase, "await_unlock");
        step(&mut phase, counts, &mut timing, 57400, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 59399, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 59400, Some(false));
        assert_eq!(phase, "recovery");
        assert_eq!(counts.reserve(phase), Some(1));
        step(&mut phase, counts, &mut timing, 59500, Some(false));
        assert_eq!(phase, "complete");
        assert_eq!(
            counts,
            TrialCounts {
                baseline: 2,
                locked: 3,
                recovery: 2
            }
        );
        for phase in ["baseline", "locked", "recovery"] {
            assert_eq!(counts.reserve(phase), None);
        }
    }

    #[test]
    fn completed_recovery_budget_survives_further_locks() {
        let mut counts = TrialCounts {
            baseline: 2,
            locked: 1,
            recovery: 2,
        };
        let mut phase = "recovery";
        let mut timing = TransitionTiming::default();
        step(&mut phase, counts, &mut timing, 0, Some(false));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 10_000, Some(false));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 11_000, Some(true));
        step(&mut phase, counts, &mut timing, 12_500, Some(true));
        assert_eq!(phase, "locked");
        assert_eq!(counts.reserve(phase), Some(1));
        assert_eq!(counts.reserve(phase), Some(2));
        step(&mut phase, counts, &mut timing, 17_000, Some(true));
        assert_eq!(phase, "await_unlock");
        step(&mut phase, counts, &mut timing, 20_000, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 21_999, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 22_000, Some(false));
        assert_eq!(phase, "recovery");
        // No additional recovery input may be reserved after the last unlock.
        assert!(!ready_for_trial(
            phase,
            counts,
            Some(false),
            false,
            true,
            false
        ));
        assert_eq!(counts.reserve("recovery"), None);
        step(&mut phase, counts, &mut timing, 22_001, Some(false));
        assert_eq!(phase, "complete");
        assert_eq!(counts.baseline + counts.locked + counts.recovery, 7);
    }

    #[test]
    fn unknown_state_and_relock_reset_stability_intervals() {
        let counts = TrialCounts {
            baseline: 2,
            locked: 1,
            recovery: 0,
        };
        let mut timing = TransitionTiming::default();
        let mut phase = "unlock_observation";
        step(&mut phase, counts, &mut timing, 0, Some(false));
        step(&mut phase, counts, &mut timing, 1999, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 3498, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 3499, None);
        assert!(!timing.locked_stable(Duration::from_secs(100)));
        assert!(!timing.unlocked_stable(Duration::from_secs(100)));
        step(&mut phase, counts, &mut timing, 3500, Some(true));
        step(&mut phase, counts, &mut timing, 4999, Some(true));
        assert_eq!(phase, "await_lock");
        step(&mut phase, counts, &mut timing, 5000, Some(true));
        assert_eq!(phase, "locked");
        step(&mut phase, counts, &mut timing, 6000, Some(false));
        step(&mut phase, counts, &mut timing, 7999, None);
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 8000, Some(false));
        step(&mut phase, counts, &mut timing, 9999, Some(false));
        assert_eq!(phase, "unlock_observation");
        step(&mut phase, counts, &mut timing, 10_000, Some(false));
        assert_eq!(phase, "recovery");
    }

    #[test]
    fn partial_insertion_cleanup_precedes_remaining_budgets() {
        let counts = TrialCounts {
            baseline: 2,
            locked: 1,
            recovery: 0,
        };
        for phase in ["locked", "await_lock", "recovery"] {
            for lock in [Some(true), Some(false), None] {
                assert_eq!(
                    advance_phase(phase, counts, lock, true, true, true, false),
                    "complete"
                );
                assert_eq!(
                    advance_phase(phase, counts, lock, true, true, true, true),
                    if lock == Some(false) {
                        "recovery"
                    } else {
                        "await_unlock"
                    }
                );
                assert!(!ready_for_trial(phase, counts, lock, true, true, true));
            }
        }
        // Clearing the pending key release ends cleanup even with unused trials.
        assert_eq!(
            advance_phase("recovery", counts, Some(false), false, true, true, false),
            "complete"
        );
    }

    #[test]
    fn pending_trials_cannot_skip_new_lock_or_unlock_waits() {
        let counts = TrialCounts {
            baseline: 2,
            locked: 1,
            recovery: 1,
        };
        for interruption in [Some(false), None] {
            let mut timing = TransitionTiming::default();
            timing.observe(Duration::ZERO, Some(true));
            timing.observe(Duration::from_secs(2), interruption);
            timing.observe(Duration::from_secs(3), Some(true));
            // The phase can still be locked while its prior receipt was pending.
            assert!(!ready_for_trial(
                "locked",
                counts,
                Some(true),
                timing.locked_stable(Duration::from_millis(4499)),
                false,
                false
            ));
            assert!(ready_for_trial(
                "locked",
                counts,
                Some(true),
                timing.locked_stable(Duration::from_millis(4500)),
                false,
                false
            ));
        }
        for interruption in [Some(true), None] {
            let mut timing = TransitionTiming::default();
            timing.observe(Duration::ZERO, Some(false));
            timing.observe(Duration::from_secs(2), interruption);
            timing.observe(Duration::from_secs(3), Some(false));
            // Likewise, retaining recovery cannot bypass the new silent window.
            assert!(!ready_for_trial(
                "recovery",
                counts,
                Some(false),
                false,
                timing.unlocked_stable(Duration::from_millis(4999)),
                false
            ));
            assert!(ready_for_trial(
                "recovery",
                counts,
                Some(false),
                false,
                timing.unlocked_stable(Duration::from_millis(5000)),
                false
            ));
        }
    }

    #[test]
    fn fresh_send_context_cannot_reuse_stability_after_a_transition() {
        let counts = TrialCounts {
            baseline: 2,
            locked: 1,
            recovery: 1,
        };
        for (phase, expected, stable_ms) in [("locked", true, 1500), ("recovery", false, 2000)] {
            for observed in [Some(!expected), None] {
                let mut timing = TransitionTiming::default();
                timing.observe(Duration::ZERO, Some(expected));
                let first = Duration::from_millis(stable_ms);
                assert!(ready_for_trial(
                    phase,
                    counts,
                    Some(expected),
                    timing.locked_stable(first),
                    timing.unlocked_stable(first),
                    false
                ));
                // A fresh before/after-send read sees a short transition that the
                // next regular 100ms sample could otherwise miss entirely.
                timing.observe(first + Duration::from_millis(1), observed);
                let returned = first + Duration::from_millis(10);
                timing.observe(returned, Some(expected));
                let too_early = returned + Duration::from_millis(stable_ms - 1);
                assert!(!ready_for_trial(
                    phase,
                    counts,
                    Some(expected),
                    timing.locked_stable(too_early),
                    timing.unlocked_stable(too_early),
                    false
                ));
                let stable_again = returned + Duration::from_millis(stable_ms);
                assert!(ready_for_trial(
                    phase,
                    counts,
                    Some(expected),
                    timing.locked_stable(stable_again),
                    timing.unlocked_stable(stable_again),
                    false
                ));
            }
        }
    }

    fn trial() -> Value {
        json!({"nonce":42,"inserted_count":2,"expected_locked":true,
        "before":{"session":{"process_session":{"lock":{"locked":true}}}},
        "after":{"session":{"process_session":{"lock":{"locked":true}}}},"pixel_confirmation":{"tag":42}})
    }
    fn events(tag: u64, locked: bool) -> Vec<Value> {
        ["f24_keydown","f24_keyup"].iter().map(|kind|
        json!({"event":kind,"extra_info":tag,"pid":9,"hwnd":10,"process_session":{"lock":{"locked":locked}}})).collect()
    }
    #[test]
    fn accepted_input_count_does_not_prove_target_delivery() {
        assert_eq!(
            classify(&trial(), &[], 9, 10)["status"],
            "target_delivery_not_observed"
        );
        assert_eq!(
            classify(&trial(), &events(43, true), 9, 10)["status"],
            "target_delivery_not_observed"
        );
    }
    #[test]
    fn delayed_delivery_is_not_locked_success() {
        assert_eq!(
            classify(&trial(), &events(42, false), 9, 10)["status"],
            "delivered_after_unlock"
        );
        assert_eq!(
            classify(&trial(), &events(42, true), 9, 10)["status"],
            "delivered_and_visible_in_phase"
        );
    }
}
