//! Opt-in live interactive Windows 10/11 end-to-end acceptance tests for
//! Issues #1 and #2:
//! 1. Real Win10 Notepad (`HMENU` menu bar, `#32768` File/Edit dropdown menus,
//!    hover switching, hold-slide-release, menu wrapping, `#32770` Save modal
//!    dialog capture + `×` close button click + title-bar drag cleanup).
//! 2. Real classic `cmd.exe` (`ConsoleWindowClass` top-level `WS_VSCROLL`
//!    scrollbar inclusion and drag via `HeldPointerBounds::OrdinaryWindow`).
//! 3. Real hidden-owner captioned dialog without `WS_EX_APPWINDOW` (HeidiSQL /
//!    Delphi pattern) and `0x0` visible `TApplication` sibling modal dialog
//!    binding a managed launch `Catalog` grant on the interactive desktop.
//! 4. Real hardware/WARP `media_worker` pipeline probe verification.
#![cfg(windows)]

use super::*;
use anyremote_input::Button;
use anyremote_session::{Attachment, ViewTarget, WindowRole};
use anyremote_windows_control::{
    ClientPoint, InputController, SourcePointerMove, WindowTracker, hover_pointer,
};
use anyremote_windows_graphics::{Device, DevicePolicy, PixelFormat};
use std::{
    collections::HashSet,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{LPARAM, POINT, RECT, WPARAM},
        System::Threading::{GetCurrentThreadId, OpenProcess, PROCESS_TERMINATE, TerminateProcess},
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, GetCapture, VK_ESCAPE, VK_LBUTTON},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMenuBarInfo,
                GetTitleBarInfo, GetWindowTextW, GetWindowThreadProcessId, IsWindow,
                IsWindowVisible, MENUBARINFO, MSG, MWMO_INPUTAVAILABLE,
                MsgWaitForMultipleObjectsEx, OBJID_MENU, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
                PostMessageW, QS_ALLINPUT, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER,
                SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow, SetWindowPos, ShowWindow,
                TITLEBARINFO, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CHAR, WM_CLOSE,
                WS_CAPTION, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
                WS_VSCROLL,
            },
        },
    },
    core::w,
};

fn save_bgra_bmp(path: &Path, bgra: &[u8], width: u32, height: u32) {
    let row_bytes = width as usize * 4;
    let pixel_bytes = row_bytes * height as usize;
    let file_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes, negative height = top-down BGRA32)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&bgra[..pixel_bytes]);
    let _ = std::fs::write(path, out);
}

fn screenshot_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("ANYREMOTE_E2E_OUT").map(std::path::PathBuf::from)
}

fn pump_brief(ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        let mut msg = MSG::default();
        // SAFETY: pumps and dispatches messages on our own thread if any exist.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_window_for_pid(
    tracker: &WindowTracker,
    pid: u32,
    class_filter: Option<&str>,
    timeout: Duration,
) -> (anyremote_windows_control::TrackedWindow, WindowSnapshot) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(desktop) = tracker.discover_visible() {
            for w in desktop.windows {
                if w.snapshot.pid == pid
                    && w.snapshot.visible
                    && !w.snapshot.minimized
                    && w.snapshot.window.width() >= 100
                    && w.snapshot.window.height() >= 80
                    && class_filter.is_none_or(|cls| w.class_name == cls)
                {
                    return (w.target, w.snapshot);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for window pid={pid} class={class_filter:?}");
}

fn wait_popup_on_thread(
    tracker: &WindowTracker,
    tid: u32,
    class_name: &str,
    timeout: Duration,
) -> Option<(anyremote_windows_control::TrackedWindow, WindowSnapshot)> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(desktop) = tracker.discover_visible() {
            for w in desktop.windows {
                if w.snapshot.thread_id == tid
                    && w.class_name == class_name
                    && w.snapshot.visible
                    && w.snapshot.window.width() > 0
                    && w.snapshot.window.height() > 0
                {
                    return Some((w.target, w.snapshot));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    None
}

fn kill_pid(pid: u32) {
    // SAFETY: terminates only the test child process we spawned.
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(handle, 0);
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
    }
}

fn snapshot_retry(target: &TrackedWindow) -> WindowSnapshot {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match target.snapshot_settled() {
            Ok(s) => return s,
            Err(anyremote_windows_control::Error::StateChanged) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => panic!("snapshot_settled failed: {e:?}"),
        }
    }
}

fn capture_and_dump_cropped(
    label: &str,
    filename: &str,
    device: &std::sync::Arc<Device>,
    root_target: &TrackedWindow,
    root_snap: &WindowSnapshot,
    extras: &[(&TrackedWindow, &WindowSnapshot, WindowRole)],
) -> u32 {
    eprintln!("[e2e:{label}] begin capture (extras={})", extras.len());
    // SAFETY: ensure message queue exists before MediaStream wakes.
    let tid = unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let mut encoder = crate::encoder_worker::EncoderWorker::new_supervised(
        device.clone(),
        device.kind() == anyremote_windows_graphics::DeviceKind::Warp,
        tid,
        WM_APP + 60,
        false,
        |_, _| Ok(()),
    )
    .expect("create encoder worker");

    let mut members = Vec::new();
    for (idx, (t, s, role)) in extras.iter().enumerate() {
        members.push(crate::family::Member {
            target: (*t).clone(),
            snapshot: (*s).clone(),
            app_id: 1,
            app_name: None,
            app_group_id: None,
            parent: Some(root_target.id().value()),
            role: *role,
            no_activate: false,
            click_through: false,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            z_order: idx as u32,
        });
    }
    members.push(crate::family::Member {
        target: root_target.clone(),
        snapshot: root_snap.clone(),
        app_id: 1,
        app_name: None,
        app_group_id: None,
        parent: None,
        role: WindowRole::Independent,
        no_activate: false,
        click_through: false,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        z_order: extras.len() as u32,
    });

    eprintln!("[e2e:{label}] creating MediaStream...");
    let mut stream = crate::media_stream::MediaStream::new(
        Attachment {
            id: 1,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 1,
                window_id: root_target.id().value(),
            },
        },
        1,
        root_target,
        &members,
        device.clone(),
        (tid, WM_APP + 61),
        crate::media_stream::MediaStreamOptions {
            diagnostics: true,
            allow_translation: false,
            preserve_alpha: false,
            video_tier: crate::media_ipc::VideoTier::Active,
        },
    )
    .expect("create MediaStream");
    eprintln!("[e2e:{label}] MediaStream created; polling...");

    let expected_ids: Vec<u64> = std::iter::once(root_target.id().value())
        .chain(extras.iter().map(|(t, _, _)| t.id().value()))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_all_surfaces = false;
    let mut last_seen_ids: Vec<u64> = Vec::new();
    while Instant::now() < deadline {
        if let Err(err) = stream.poll(&encoder) {
            eprintln!("[e2e:{label}] stream.poll error: {err:#}");
        }
        while let Ok(Some(comp)) = encoder.take(Some(1)) {
            if let Ok(Some((_, frame))) = stream.complete(comp) {
                stream.sent(true);
                if let anyremote_session::media::ViewMapping::Window { surfaces, .. } =
                    &frame.header.mapping
                {
                    last_seen_ids = surfaces.iter().map(|s| s.window_id).collect();
                    if expected_ids
                        .iter()
                        .all(|id| surfaces.iter().any(|s| s.window_id == *id))
                    {
                        saw_all_surfaces = true;
                        break;
                    }
                }
            }
        }
        if saw_all_surfaces {
            break;
        }
        let wait = stream.pending_wait_ms().unwrap_or(50).min(50);
        // SAFETY: pumps messages on this test thread only.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {}
        }
    }
    drop(stream);
    let _ = encoder.shutdown();
    assert!(
        saw_all_surfaces,
        "[e2e:{label}] MediaStream never produced an encoded frame containing all surfaces {expected_ids:?} (last_seen={last_seen_ids:?})"
    );

    // Dump exact client-cropped pixels (`root_content_rect`, unioned with any popup/dialog)
    // via PrintWindow + Compositor for visual inspection.
    let mut comp = crate::compositor::Compositor::new(device.clone()).unwrap();
    let mut layers = Vec::new();
    for (t, s, _) in extras {
        let mut pw =
            crate::media_stream::print_window::PrintWindowCapture::new(t.hwnd(), device.clone());
        if let Ok(Some((im, orig, _))) = pw.capture_now(s, true) {
            layers.push((im, orig));
        }
    }
    let mut pw_root = crate::media_stream::print_window::PrintWindowCapture::new(
        root_target.hwnd(),
        device.clone(),
    );
    let (im, orig, _) = pw_root
        .capture_now(root_snap, true)
        .unwrap()
        .expect("PrintWindow root");
    layers.push((im, orig));
    let (composed, comp_orig) = comp.compose(&layers).unwrap();
    let raw = composed.readback().unwrap();
    let sz = composed.size();
    eprintln!(
        "[e2e:{label}] MediaStream encoded ALL {expected_ids:?} surfaces; composed screenshot size={sz:?} orig={comp_orig:?}"
    );
    if let Some(dir) = screenshot_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let content = root_content_rect(root_snap);
        let mut crop_l = content.left;
        let mut crop_t = content.top;
        let mut crop_r = content.right;
        let mut crop_b = content.bottom;
        for (_, s, _) in extras {
            crop_l = crop_l.min(s.window.left);
            crop_t = crop_t.min(s.window.top);
            crop_r = crop_r.max(s.window.right);
            crop_b = crop_b.max(s.window.bottom);
        }
        let ox = (crop_l - comp_orig[0]).clamp(0, sz[0] as i32) as u32;
        let oy = (crop_t - comp_orig[1]).clamp(0, sz[1] as i32) as u32;
        let cw = ((crop_r - comp_orig[0]).clamp(0, sz[0] as i32) as u32).saturating_sub(ox);
        let ch = ((crop_b - comp_orig[1]).clamp(0, sz[1] as i32) as u32).saturating_sub(oy);
        if cw > 0 && ch > 0 {
            let mut cropped = Vec::with_capacity((cw * ch * 4) as usize);
            for y in oy..oy + ch {
                let row_start = (y * sz[0] + ox) as usize * 4;
                cropped.extend_from_slice(&raw[row_start..row_start + cw as usize * 4]);
            }
            save_bgra_bmp(&dir.join(filename), &cropped, cw, ch);
        }
    }
    raw.as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
        .count() as u32
}

#[test]
#[ignore = "live interactive Win10/Win11 E2E acceptance test for Issues #1 and #2"]
fn live_win10_acceptance_notepad_conhost_hidden_owner_and_gpu_probe() {
    let _dpi = native::PhysicalPixels::new().expect("enter PMv2 physical pixels");
    let tracker = WindowTracker::new().expect("WindowTracker");

    // -------------------------------------------------------------------------
    // Check 1: Hardware / WARP D3D11 pipeline probe (Issue #1 hardening)
    // -------------------------------------------------------------------------
    let device = Device::new(DevicePolicy::HardwareOrWarp).expect("D3D11 device");
    let max_dim = device.max_texture_dimension();
    eprintln!(
        "[e2e:gpu] device={:?} max_texture_dimension={max_dim}",
        device.kind()
    );
    assert!(max_dim >= 8_192);
    {
        let mut comp = crate::compositor::Compositor::new(device.clone()).expect("Compositor");
        let conv = anyremote_windows_graphics::ColorConverter::new(device.clone())
            .expect("ColorConverter");
        let src = device
            .upload(PixelFormat::Bgra8, [16, 16], &vec![128u8; 16 * 16 * 4], 64)
            .expect("upload");
        let (composed, _) = comp
            .compose(&[(src.clone(), [0, 0]), (src, [0, 0])])
            .expect("2-layer compose");
        let nv12 = conv.to_nv12(&composed, [16, 16]).expect("to_nv12");
        assert!(!nv12.readback().expect("nv12 readback").is_empty());
    }
    eprintln!("[e2e:gpu] PASS");

    // -------------------------------------------------------------------------
    // Check 2: Real Win10 Notepad HMENU menu bar + #32768 + hover + wrap + #32770 close & drag
    // -------------------------------------------------------------------------
    let mut notepad_child = Command::new("notepad.exe").spawn().expect("spawn notepad");
    let notepad_pid = notepad_child.id();
    let (notepad_target, _) = wait_window_for_pid(
        &tracker,
        notepad_pid,
        Some("Notepad"),
        Duration::from_secs(10),
    );
    let notepad_hwnd = notepad_target.hwnd();

    // Position and focus Notepad cleanly at (80, 80, 640x440).
    // SAFETY: moves and focuses our newly spawned Notepad test window.
    unsafe {
        let _ = ShowWindow(notepad_hwnd, SW_RESTORE);
        let _ = SetWindowPos(
            notepad_hwnd,
            None,
            80,
            80,
            640,
            440,
            SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(notepad_hwnd);
    }
    pump_brief(250);

    let (snap, frame) = settled_read(&tracker, &notepad_target);
    let content = root_content_rect(&snap);
    let menu_band_h = snap.client.top - content.top;
    eprintln!(
        "[e2e:notepad] window={:?} client={:?} content={content:?} menu_band_h={menu_band_h} frame={frame:?}",
        snap.window, snap.client
    );
    assert_eq!(frame.map(|f| f.system_caption), Some(true));
    assert!(
        menu_band_h >= 16,
        "classic Win10 Notepad HMENU band must be included in content (got {menu_band_h}px)"
    );
    assert_eq!(
        native::client_outer_extent(&snap, [content.width(), content.height()]).unwrap(),
        [snap.window.width() as i32, snap.window.height() as i32]
    );

    // Dump client-cropped screenshot of Notepad showing the menu bar right below top edge.
    let non_black = capture_and_dump_cropped(
        "notepad-menubar",
        "01-notepad-menubar.bmp",
        &device,
        &notepad_target,
        &snap,
        &[],
    );
    assert!(non_black > 1000, "expected rendered Notepad pixels");

    // Read real File (item 1) and Edit (item 2) menu bar item rectangles.
    let menu_item_center = |item_index: u32| -> [i32; 2] {
        let mut mbi = MENUBARINFO {
            cbSize: size_of::<MENUBARINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: read-only Win32 menu bar geometry query on our live Notepad HWND.
        unsafe {
            GetMenuBarInfo(notepad_hwnd, OBJID_MENU, item_index as i32, &mut mbi)
                .expect("GetMenuBarInfo");
        }
        [
            (mbi.rcBar.left + mbi.rcBar.right) / 2,
            (mbi.rcBar.top + mbi.rcBar.bottom) / 2,
        ]
    };
    let file_screen = menu_item_center(1);
    let edit_screen = menu_item_center(2);
    assert!(content.contains(file_screen[0], file_screen[1]));
    assert!(content.contains(edit_screen[0], edit_screen[1]));
    assert!(
        file_screen[1] < snap.client.top,
        "File menu must have y < client.top"
    );

    let file_pt = ClientPoint {
        x: file_screen[0] - snap.client.left,
        y: file_screen[1] - snap.client.top,
    };
    let edit_pt = ClientPoint {
        x: edit_screen[0] - snap.client.left,
        y: edit_screen[1] - snap.client.top,
    };
    assert!(file_pt.y < 0 && edit_pt.y < 0);

    // Click File menu via real InputController!
    let mut input = InputController::new(notepad_target.clone()).expect("InputController");
    let state = input
        .begin_click(1, 1, &snap, file_pt, Button::Left)
        .expect("begin_click on Notepad File HMENU (y < 0)");
    assert!(input.owns_button(Button::Left));
    pump_brief(60);
    input
        .button(state.epoch, &snap, file_pt, Button::Left, false)
        .expect("release click on Notepad File HMENU");
    assert!(!input.owns_button(Button::Left));

    let (menu_target, menu_snap) =
        wait_popup_on_thread(&tracker, snap.thread_id, "#32768", Duration::from_secs(3))
            .expect("clicking Notepad File HMENU must open #32768 popup menu");
    let file_menu_left = menu_snap.window.left;
    eprintln!(
        "[e2e:notepad] #32768 File menu opened: window={:?} client={:?}",
        menu_snap.window, menu_snap.client
    );
    capture_and_dump_cropped(
        "notepad-file-menu",
        "02-notepad-file-menu.bmp",
        &device,
        &notepad_target,
        &snap,
        &[(&menu_target, &menu_snap, WindowRole::Menu)],
    );

    // Hover horizontally onto Edit menu (y < 0) via hover_pointer -> menu must switch right!
    let cur_snap = snapshot_retry(&notepad_target);
    hover_pointer(&notepad_target, &cur_snap, edit_pt)
        .expect("hover_pointer on Notepad Edit HMENU (y < 0)");
    pump_brief(250);
    let (_, edit_menu_snap) =
        wait_popup_on_thread(&tracker, snap.thread_id, "#32768", Duration::from_secs(2))
            .expect("hovering Edit must keep #32768 open");
    eprintln!(
        "[e2e:notepad] #32768 after hover Edit: window={:?} (was left={file_menu_left})",
        edit_menu_snap.window
    );
    assert!(
        edit_menu_snap.window.left > file_menu_left,
        "hovering Edit HMENU must switch dropdown right: file_left={file_menu_left} edit_left={}",
        edit_menu_snap.window.left
    );

    // Press-hold on Edit menu while #32768 menu loop holds Win32 capture (uses
    // `button(..., true)`, matching how an already-foreground client sends clicks
    // while a menu is open), slide back left to File menu via OrdinaryWindow held
    // move, then release!
    let cur_snap = snapshot_retry(&notepad_target);
    input
        .button(state.epoch, &cur_snap, edit_pt, Button::Left, true)
        .expect("button DOWN on Edit for hold-slide while menu is open");
    pump_brief(50);
    let moved_snap = snapshot_retry(&notepad_target);
    let move_res = input
        .try_move_held_pointer_in_source(state.epoch, &moved_snap, file_pt)
        .expect("hold-slide across HMENU via OrdinaryWindow");
    eprintln!("[e2e:notepad] hold-slide across HMENU result={move_res:?}");
    if let SourcePointerMove::Submitted(pt) = move_res {
        assert!(
            pt.y < moved_snap.client.top,
            "OrdinaryWindow must NOT clamp held HMENU slide down into native client (pt={pt:?}, client.top={})",
            moved_snap.client.top
        );
    }
    pump_brief(80);
    input
        .button(state.epoch, &moved_snap, file_pt, Button::Left, false)
        .expect("release hold-slide");
    // Dismiss any still-open menu via Escape.
    // SAFETY: releases menu loop if still open on our test Notepad.
    unsafe {
        let _ = PostMessageW(
            Some(notepad_hwnd),
            WM_CHAR,
            WPARAM(VK_ESCAPE.0 as usize),
            LPARAM(0),
        );
        let _ = PostMessageW(
            Some(notepad_hwnd),
            windows::Win32::UI::WindowsAndMessaging::WM_CANCELMODE,
            WPARAM(0),
            LPARAM(0),
        );
    }
    pump_brief(200);
    assert!(!input.owns_button(Button::Left));
    // SAFETY: read-only check that no stuck mouse capture or physical LBUTTON remains.
    unsafe {
        assert!(GetCapture().0.is_null());
        assert!(GetAsyncKeyState(i32::from(VK_LBUTTON.0)) >= 0);
    }
    eprintln!("[e2e:notepad:hmenu] PASS");

    // Narrow Notepad to trigger wrapped 2-row menu bar!
    // SAFETY: resizes our own test Notepad.
    unsafe {
        let _ = SetWindowPos(
            notepad_hwnd,
            None,
            80,
            80,
            180,
            440,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    pump_brief(200);
    let (narrow_snap, narrow_frame) = settled_read(&tracker, &notepad_target);
    let narrow_content = root_content_rect(&narrow_snap);
    eprintln!(
        "[e2e:notepad:wrap] narrow client_top_inset={} wide_client_top_inset={} content_top_inset={} wide_content_top_inset={} frame={narrow_frame:?}",
        narrow_snap.client.top - narrow_snap.window.top,
        snap.client.top - snap.window.top,
        narrow_content.top - narrow_snap.window.top,
        content.top - snap.window.top
    );
    assert!(
        narrow_snap.client.top - narrow_snap.window.top > snap.client.top - snap.window.top,
        "narrowing real Win10 Notepad must wrap HMENU to 2+ rows"
    );
    assert_eq!(
        narrow_content.top - narrow_snap.window.top,
        content.top - snap.window.top,
        "wrapped real Notepad HMENU must keep content top inset invariant"
    );
    assert_eq!(narrow_frame.map(|f| f.system_caption), Some(true));

    // Restore Notepad, dirty buffer, trigger #32770 Save modal dialog!
    // SAFETY: restores and sends one character to Notepad's Edit child, then closes.
    unsafe {
        let _ = SetWindowPos(
            notepad_hwnd,
            None,
            80,
            80,
            640,
            440,
            SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(notepad_hwnd);
        let edit_child = FindWindowExW(Some(notepad_hwnd), None, w!("Edit"), None).unwrap();
        let _ = SendMessageW(
            edit_child,
            WM_CHAR,
            Some(WPARAM('x' as usize)),
            Some(LPARAM(0)),
        );
        let _ = PostMessageW(Some(notepad_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let (dlg_target, dlg_snap) =
        wait_popup_on_thread(&tracker, snap.thread_id, "#32770", Duration::from_secs(4))
            .expect("closing dirty Notepad must open #32770 Save modal dialog");
    let dlg_hwnd = dlg_target.hwnd();
    let dlg_content = owned_content_rect(&dlg_snap);
    eprintln!(
        "[e2e:notepad:dialog] #32770 window={:?} client={:?} owned_content={dlg_content:?}",
        dlg_snap.window, dlg_snap.client
    );
    assert!(
        dlg_content.top < dlg_snap.client.top,
        "owned_content_rect must include dialog title bar / X button"
    );
    assert!(
        dlg_content.left > dlg_snap.window.left,
        "owned_content_rect must trim ~7px invisible DWM shadow border on Win10"
    );
    let notepad_snap_bg = snapshot_retry(&notepad_target);
    capture_and_dump_cropped(
        "notepad-save-dialog",
        "03-notepad-save-dialog.bmp",
        &device,
        &notepad_target,
        &notepad_snap_bg,
        &[(&dlg_target, &dlg_snap, WindowRole::Owned)],
    );

    // Scope InputController to [notepad, dialog] and CLICK the dialog's X close button!
    input
        .set_targets(&[notepad_target.clone(), dlg_target.clone()])
        .expect("set_targets with modal dialog");
    let mut tbi = TITLEBARINFO {
        cbSize: size_of::<TITLEBARINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only title bar geometry query on our live Notepad Save dialog.
    unsafe {
        GetTitleBarInfo(dlg_hwnd, &mut tbi).expect("GetTitleBarInfo");
    }
    let close_x = tbi.rcTitleBar.right - 14;
    let close_y = (tbi.rcTitleBar.top + tbi.rcTitleBar.bottom) / 2;
    assert!(
        dlg_content.contains(close_x, close_y),
        "dialog close button ({close_x},{close_y}) must lie inside owned_content={dlg_content:?}"
    );
    let close_pt = ClientPoint {
        x: close_x - dlg_snap.client.left,
        y: close_y - dlg_snap.client.top,
    };
    assert!(close_pt.y < 0);
    let dlg_live = snapshot_retry(&dlg_target);
    let st_close = input
        .begin_click(3, 3, &dlg_live, close_pt, Button::Left)
        .expect("begin_click on #32770 close button (y < 0)");
    pump_brief(50);
    input
        .button(st_close.epoch, &dlg_live, close_pt, Button::Left, false)
        .expect("release click on #32770 close button");
    assert!(!input.owns_button(Button::Left));
    let close_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < close_deadline {
        // SAFETY: read-only live window check.
        if unsafe { !IsWindow(Some(dlg_hwnd)).as_bool() || !IsWindowVisible(dlg_hwnd).as_bool() } {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    // SAFETY: read-only check that dialog closed via X button!
    let dlg_closed =
        unsafe { !IsWindow(Some(dlg_hwnd)).as_bool() || !IsWindowVisible(dlg_hwnd).as_bool() };
    assert!(
        dlg_closed,
        "clicking #32770 X close button must dismiss the modal dialog"
    );
    eprintln!("[e2e:notepad:dialog_close_x] PASS");

    // Re-open Save dialog and test dragging its title bar + releasing leaves ZERO stuck state!
    // SAFETY: re-triggers Save modal dialog on our dirty test Notepad.
    unsafe {
        let _ = PostMessageW(Some(notepad_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let (dlg2_target, dlg2_snap) =
        wait_popup_on_thread(&tracker, snap.thread_id, "#32770", Duration::from_secs(4))
            .expect("re-open #32770 Save modal dialog");
    input
        .set_targets(&[notepad_target.clone(), dlg2_target.clone()])
        .expect("set_targets for drag test");
    let mut tbi2 = TITLEBARINFO {
        cbSize: size_of::<TITLEBARINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only title bar query.
    unsafe {
        GetTitleBarInfo(dlg2_target.hwnd(), &mut tbi2).expect("GetTitleBarInfo 2");
    }
    let cap_x = (tbi2.rcTitleBar.left + tbi2.rcTitleBar.right) / 2;
    let cap_y = (tbi2.rcTitleBar.top + tbi2.rcTitleBar.bottom) / 2;
    let cap_pt = ClientPoint {
        x: cap_x - dlg2_snap.client.left,
        y: cap_y - dlg2_snap.client.top,
    };
    let dlg2_live = snapshot_retry(&dlg2_target);
    let st_drag = input
        .begin_click(4, 4, &dlg2_live, cap_pt, Button::Left)
        .expect("begin_click on #32770 title bar");
    pump_brief(60);
    let drag_pt = ClientPoint {
        x: cap_pt.x + 30,
        y: cap_pt.y + 20,
    };
    let dlg2_after_down = snapshot_retry(&dlg2_target);
    let _ = input.try_move_held_pointer_in_source(st_drag.epoch, &dlg2_after_down, drag_pt);
    pump_brief(60);
    let _ = input.button(
        st_drag.epoch,
        &dlg2_after_down,
        drag_pt,
        Button::Left,
        false,
    );
    pump_brief(120);
    assert!(
        !input.owns_button(Button::Left),
        "title-bar drag+release on owned dialog must not leave owned button"
    );
    // SAFETY: verify no stuck capture or physical left mouse button!
    unsafe {
        assert!(GetCapture().0.is_null(), "must not leave Win32 capture");
        assert!(
            GetAsyncKeyState(i32::from(VK_LBUTTON.0)) >= 0,
            "must not leave physical VK_LBUTTON held"
        );
    }
    eprintln!("[e2e:notepad:dialog_drag_cleanup] PASS");

    drop(input);
    kill_pid(notepad_pid);
    let _ = notepad_child.wait();

    // -------------------------------------------------------------------------
    // Check 3: Real Win10 classic cmd.exe (conhost, top-level WS_VSCROLL)
    // -------------------------------------------------------------------------
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let mut cmd_child = Command::new("cmd.exe")
        .args([
            "/c",
            "title AnyRemote-Conhost-E2E & (for /L %i in (1,1,120) do @echo line-%i) > CONOUT$ & ping -n 60 127.0.0.1 > NUL",
        ])
        .creation_flags(CREATE_NEW_CONSOLE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn isolated conhost cmd.exe");
    let cmd_pid = cmd_child.id();
    // Classic conhost window belongs to conhost.exe rather than cmd.exe; locate
    // our isolated ConsoleWindowClass by title so we never touch the test
    // runner's own console window.
    let deadline = Instant::now() + Duration::from_secs(8);
    let (con_target, _con_snap) = loop {
        if let Ok(desktop) = tracker.discover_visible()
            && let Some(w) = desktop.windows.into_iter().find(|w| {
                if w.class_name != "ConsoleWindowClass"
                    || !w.snapshot.visible
                    || w.snapshot.minimized
                    || w.snapshot.window.width() < 200
                {
                    return false;
                }
                let mut title = [0u16; 128];
                // SAFETY: read-only window title query on a live ConsoleWindowClass HWND.
                let len = unsafe { GetWindowTextW(w.target.hwnd(), &mut title) } as usize;
                String::from_utf16_lossy(&title[..len]).contains("AnyRemote-Conhost-E2E")
            })
        {
            break (w.target, w.snapshot);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for isolated AnyRemote-Conhost-E2E ConsoleWindowClass"
        );
        std::thread::sleep(Duration::from_millis(60));
    };
    // SAFETY: position & focus classic conhost test window cleanly.
    unsafe {
        let _ = SetWindowPos(
            con_target.hwnd(),
            None,
            100,
            100,
            640,
            400,
            SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(con_target.hwnd());
    }
    pump_brief(300);
    let con_snap = snapshot_retry(&con_target);
    let con_style = style(con_target.hwnd(), GWL_STYLE).unwrap_or(0);
    let con_content = root_content_rect(&con_snap);
    eprintln!(
        "[e2e:conhost] style=0x{con_style:08x} vscroll={} window={:?} client={:?} content={con_content:?}",
        con_style & WS_VSCROLL.0 != 0,
        con_snap.window,
        con_snap.client
    );
    assert!(
        con_style & WS_VSCROLL.0 != 0,
        "classic Win10 conhost must have WS_VSCROLL"
    );
    assert!(
        con_content.right > con_snap.client.right,
        "conhost root_content_rect must include top-level WS_VSCROLL strip"
    );
    capture_and_dump_cropped(
        "conhost-vscroll",
        "04-conhost-vscroll.bmp",
        &device,
        &con_target,
        &con_snap,
        &[],
    );

    // Drag the top-level WS_VSCROLL scrollbar via InputController!
    let sb_x = (con_snap.client.right + con_content.right) / 2;
    let sb_y_start = con_snap.client.bottom - 30;
    let sb_y_end = con_snap.client.top + 60;
    let sb_start = ClientPoint {
        x: sb_x - con_snap.client.left,
        y: sb_y_start - con_snap.client.top,
    };
    let sb_end = ClientPoint {
        x: sb_x - con_snap.client.left,
        y: sb_y_end - con_snap.client.top,
    };
    assert!(sb_start.x >= con_snap.client.width() as i32);
    let mut con_input = InputController::new(con_target.clone()).expect("conhost InputController");
    let st_sb = con_input
        .begin_click(1, 1, &con_snap, sb_start, Button::Left)
        .expect("begin_click on conhost WS_VSCROLL");
    pump_brief(50);
    let con_after_down = snapshot_retry(&con_target);
    let moved = con_input
        .try_move_held_pointer_in_source(st_sb.epoch, &con_after_down, sb_end)
        .expect("drag conhost WS_VSCROLL");
    eprintln!("[e2e:conhost] WS_VSCROLL drag result={moved:?}");
    if let SourcePointerMove::Submitted(pt) = moved {
        assert!(
            pt.x >= con_after_down.client.right,
            "OrdinaryWindow must NOT clamp WS_VSCROLL drag into native client (pt={pt:?}, client.right={})",
            con_after_down.client.right
        );
    }
    pump_brief(50);
    con_input
        .button(st_sb.epoch, &con_after_down, sb_end, Button::Left, false)
        .expect("release conhost WS_VSCROLL");
    assert!(!con_input.owns_button(Button::Left));
    drop(con_input);
    // SAFETY: close conhost & kill cmd child cleanly.
    unsafe {
        let _ = PostMessageW(Some(con_target.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    kill_pid(cmd_pid);
    let _ = cmd_child.wait();
    eprintln!("[e2e:conhost:vscroll] PASS");

    // -------------------------------------------------------------------------
    // Check 4: Real Win10 HeidiSQL/Delphi hidden-owner dialog + 0x0 TApplication
    // -------------------------------------------------------------------------
    eprintln!("[e2e:hidden_owner] start");
    // SAFETY: creates and destroys live Win10 interactive test windows in this process.
    unsafe {
        let hidden_owner = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("HiddenMainForm"),
            WS_OVERLAPPEDWINDOW,
            40,
            40,
            300,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let heidi_dialog = CreateWindowExW(
            WINDOW_EX_STYLE(0), // NO WS_EX_APPWINDOW!
            w!("STATIC"),
            w!("Session Manager"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            120,
            120,
            360,
            220,
            Some(hidden_owner),
            None,
            None,
            None,
        )
        .unwrap();
        let tapplication = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("TApplication"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let delphi_main = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("Delphi MainForm"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            160,
            160,
            360,
            220,
            Some(tapplication),
            None,
            None,
            None,
        )
        .unwrap();
        let _ = WS_EX_APPWINDOW;
        pump_brief(150);

        let desktop = tracker.discover().expect("discover");
        let grant = crate::native::desktop_windows::eligible(&tracker, &desktop, |_| false)
            .expect("eligible");
        let heidi_id = desktop
            .windows
            .iter()
            .find(|w| w.target.hwnd() == heidi_dialog)
            .expect("heidi_dialog discovered")
            .target
            .id()
            .value();
        let delphi_id = desktop
            .windows
            .iter()
            .find(|w| w.target.hwnd() == delphi_main)
            .expect("delphi_main discovered")
            .target
            .id()
            .value();
        assert!(grant.roots.contains(&heidi_id) && !grant.overlays.contains(&heidi_id));
        assert!(grant.roots.contains(&delphi_id) && !grant.overlays.contains(&delphi_id));

        let mut catalog = crate::family::Catalog::default();
        let launch_app = catalog.reserve_managed().unwrap();
        catalog
            .update_managed(
                launch_app,
                vec![crate::native::ProcessLease::open(std::process::id()).unwrap()],
            )
            .unwrap();
        let obs = catalog
            .observe(desktop, Some(&grant), &HashSet::new())
            .unwrap();
        catalog.apply(obs);
        for (name, id) in [("heidi_dialog", heidi_id), ("delphi_main", delphi_id)] {
            let m = &catalog.members[&id];
            assert_eq!(
                m.app_id, launch_app,
                "{name} must bind managed launch app_id"
            );
            assert_eq!(m.role, WindowRole::Independent);
            assert!(!m.floating_overlay, "{name} must not be floating_overlay");
            let mut title_buf = [0u16; 64];
            let len = GetWindowTextW(m.target.hwnd(), &mut title_buf) as usize;
            eprintln!(
                "[e2e:hidden_owner] {name} ('{}') bound launch_app={launch_app} role={:?} overlay={}",
                String::from_utf16_lossy(&title_buf[..len]),
                m.role,
                m.floating_overlay
            );
        }

        let _ = DestroyWindow(delphi_main);
        let _ = DestroyWindow(tapplication);
        let _ = DestroyWindow(heidi_dialog);
        let _ = DestroyWindow(hidden_owner);
    }
    eprintln!("[e2e:hidden_owner] PASS");
    let _ = (POINT::default(), RECT::default(), GetWindowThreadProcessId);
    eprintln!("[e2e:ALL] ALL WIN10 ACCEPTANCE CHECKS PASSED");
}
