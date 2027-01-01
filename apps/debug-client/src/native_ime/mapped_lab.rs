//! Optional end-to-end acceptance driver, built only by cargo test. The
//! independent native fixture writes observations of its own edit controls.
use super::super::*;
use crate::{EmbeddedClient, EmbeddedEvent, EmbeddedIntent};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::SetFocus,
    Shell::{DefSubclassProc, SetWindowSubclass},
};

use super::computer;
const PROBE: u32 = WM_APP + 181;
const FOCUS: u32 = WM_APP + 182;
const UPDATE: u32 = WM_APP + 183;

unsafe extern "system" fn probe(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let _scope = viewer::enter_window(hwnd);
    match msg {
        PROBE => read_local(|s| {
            LRESULT(match s.editor {
                Some(e)
                    if e.native_composition
                        && s.feed.as_ref().is_some_and(|feed| feed.text == [83, 124]) =>
                {
                    2
                }
                Some(e) if e.native_composition => 3,
                Some(_) => 1,
                None => 0,
            })
        }),
        FOCUS => {
            // SAFETY: called on this test's private viewer HWND owner thread.
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
            LRESULT(1)
        }
        UPDATE => {
            let Some(editor) = read_local(|s| s.editor) else {
                return LRESULT(0);
            };
            // Drive the same local adapter input as an IMM preedit snapshot;
            // IMM message handling and candidate positioning have independent
            // coverage. This deterministic input never queries or changes the
            // end user's installed IME or keyboard layout.
            viewer::enqueue(Event::Ime(
                editor,
                Edit::Update(Preedit {
                    text: "ni".encode_utf16().collect(),
                    attributes: vec![0, 0],
                    cursor: 2,
                }),
            ));
            LRESULT(1)
        }
        _ => {
            // SAFETY: forward all other original arguments to the native viewer.
            unsafe { DefSubclassProc(hwnd, msg, w, l) }
        }
    }
}

fn send(hwnd: HWND, msg: u32, value: usize) -> Result<usize> {
    let mut result = 0;
    // SAFETY: only this process's captured viewer HWND is used. These messages
    // contain no pointers, and the wait is bounded even if the viewer stops.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(value),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            3000,
            Some(&mut result),
        )
    };
    ensure!(ok.0 != 0, "viewer did not dispatch {msg:#x}");
    Ok(result)
}
fn until<T>(what: &str, mut test: impl FnMut() -> Option<T>) -> Result<T> {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = test() {
            return Ok(v);
        }
        ensure!(Instant::now() < end, "timeout waiting for {what}");
        std::thread::sleep(Duration::from_millis(40));
    }
}
fn expect_native(log: &Path, field: &str, text: &str, compositions: u64) -> Result<()> {
    until(
        &format!("{field} native content, {compositions} compositions"),
        || {
            let raw = fs::read_to_string(log).ok()?;
            let latest = raw
                .lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find_map(|event| event.get("state").cloned())?;
            (latest[field]["text"] == text
                && latest["tsf"]["compositions"].as_u64() == Some(compositions))
            .then_some(())
        },
    )
}
fn fixture(work: &Path, command: Value) -> Result<()> {
    let id = (0..1000)
        .find(|id| !work.join(format!("cmd-{id}.json")).exists())
        .context("fixture command space exhausted")?;
    let tmp = work.join(format!("cmd-{id}.tmp"));
    fs::write(&tmp, serde_json::to_vec(&command)?)?;
    fs::rename(&tmp, work.join(format!("cmd-{id}.json")))?;
    Ok(())
}

#[test]
#[ignore = "dedicated Windows text lab with an interactive fixture and a separate viewer desktop"]
fn mapped_viewer_edits_real_tsf_fixture() -> Result<()> {
    computer::require_text_lab(&[])?;
    let dir = PathBuf::from(
        std::env::var_os("ANYREMOTE_MAPPED_IME_LAB")
            .context("missing dedicated lab run directory")?,
    );
    let work = dir.join("work");
    let address: std::net::SocketAddr = fs::read_to_string(work.join("listen"))?.trim().parse()?;
    ensure!(address.ip().is_loopback(), "expected isolated VM loopback");
    let (tx, rx) = mpsc::sync_channel(32);
    let client = EmbeddedClient::start(
        address,
        dir.join("identity/client.json"),
        true,
        move |event| {
            let result = match event {
                EmbeddedEvent::Directory(d) if d.remote_allowed && d.windows.len() == 1 => Some((
                    d.connection_id,
                    d.windows.first().map(|w| w.window_id),
                    None,
                )),
                EmbeddedEvent::Presenting { hwnd, .. } => {
                    // SAFETY: Presenting executes on the owning thread with this
                    // client's live mapped top-level HWND and its sole surface.
                    let child = unsafe { GetWindow(HWND(hwnd as *mut _), GW_CHILD) }.ok();
                    // SAFETY: this is the viewer-owned child on its GUI thread.
                    let native = child
                        .filter(|h| unsafe { SetWindowSubclass(*h, Some(probe), 92, 0) }.as_bool());
                    Some((None, None, native.map(|h| h.0 as usize)))
                }
                EmbeddedEvent::Disconnected(reason) => {
                    eprintln!("disconnected: {reason}");
                    None
                }
                EmbeddedEvent::Stopped(error) => {
                    eprintln!("viewer stopped: {error:?}");
                    None
                }
                _ => None,
            };
            if let Some(result) = result {
                let _ = tx.try_send(result);
            }
        },
    )?;
    let (connection, window) = until("authorized fixture", || {
        let (c, w, _) = rx.try_recv().ok()?;
        Some((c?, w?))
    })?;
    client.select(1, connection, EmbeddedIntent::Open(window))?;
    let h = until("mapped video surface", || rx.try_recv().ok()?.2)?;
    let hwnd = HWND(h as *mut _);
    send(hwnd, FOCUS, 0)?;
    fixture(
        &work,
        json!({"id":98,"command":"seed","target":"rich","text":"S|","selection":[2,2]}),
    )?;
    fixture(&work, json!({"id":99,"command":"focus","target":"rich"}))?;
    until("mapped rich editor", || {
        (send(hwnd, PROBE, 0).ok()? == 2).then_some(())
    })?;
    let log = work.join("fixture.log");
    send(hwnd, WM_IME_STARTCOMPOSITION, 0)?;
    send(hwnd, UPDATE, 0)?;
    expect_native(&log, "rich", "S|ni", 1)?;
    send(hwnd, WM_IME_CHAR, 0x4f60)?;
    send(hwnd, WM_IME_ENDCOMPOSITION, 0)?;
    expect_native(&log, "rich", "S|你", 0)?;
    send(hwnd, WM_IME_STARTCOMPOSITION, 0)?;
    send(hwnd, UPDATE, 0)?;
    expect_native(&log, "rich", "S|你ni", 1)?;
    send(hwnd, WM_IME_ENDCOMPOSITION, 0)?;
    expect_native(&log, "rich", "S|你", 0)?;
    fixture(&work, json!({"id":100,"command":"focus","target":"edit"}))?;
    until("mapped native EDIT", || {
        (send(hwnd, PROBE, 0).ok()? == 3).then_some(())
    })?;
    send(hwnd, WM_IME_STARTCOMPOSITION, 0)?;
    send(hwnd, UPDATE, 0)?;
    expect_native(&log, "edit", "ni", 1)?;
    send(hwnd, WM_IME_ENDCOMPOSITION, 0)?;
    expect_native(&log, "edit", "", 0)?;
    send(hwnd, WM_IME_STARTCOMPOSITION, 0)?;
    send(hwnd, UPDATE, 0)?;
    send(hwnd, WM_IME_CHAR, 0xd83d)?;
    send(hwnd, WM_IME_CHAR, 0xde00)?;
    send(hwnd, WM_IME_ENDCOMPOSITION, 0)?;
    expect_native(&log, "edit", "😀", 0)?;
    drop(client);
    fs::write(
        work.join("verified"),
        "RichEdit and EDIT native preedit, cancellation, and supplementary character commit verified.\n",
    )?;
    Ok(())
}
