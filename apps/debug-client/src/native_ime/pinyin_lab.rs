//! Foreground acceptance on a dedicated lab console. Inject only into the
//! test's own focused window, using the already active Microsoft IME.
use super::{computer, editor, *};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        System::Com::*,
        UI::{Input::KeyboardAndMouse::*, TextServices::*},
    },
    core::GUID,
};

#[derive(Default)]
struct Observed {
    updates: Vec<String>,
    commits: Vec<u16>,
    raw: usize,
    starts: usize,
    ends: usize,
}

fn pump(surface: HWND, duration: Duration, observed: &mut Observed) {
    let until = Instant::now() + duration;
    // SAFETY: service the current thread's queue just as the mapped viewer does.
    unsafe {
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                if m.hwnd == surface {
                    dispatch(&m);
                } else {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
            for e in viewer::drain() {
                match e {
                    Event::Ime(_, Edit::Start) => observed.starts += 1,
                    Event::Ime(_, Edit::Update(p)) => {
                        observed.updates.push(String::from_utf16_lossy(&p.text));
                    }
                    Event::Ime(_, Edit::Result(units)) => observed.commits.extend(units),
                    Event::Ime(_, Edit::End) => observed.ends += 1,
                    Event::Key(_) => observed.raw += 1,
                    _ => (),
                }
            }
            MsgWaitForMultipleObjectsEx(
                None,
                left.as_millis() as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
        }
    }
}

fn type_key(viewer: &viewer::Viewer, key: VIRTUAL_KEY) -> Result<()> {
    // SAFETY: send only a paired down/up, after checking both the foreground
    // root and the focused surface against windows created by this test.
    unsafe {
        ensure!(
            GetForegroundWindow() == viewer.hwnd() && GetFocus() == viewer.surface_hwnd(),
            "lab viewer lost foreground"
        );
        let keys = [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    wScan: MapVirtualKeyW(key.0.into(), MAPVK_VK_TO_VSC) as u16,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        });
        ensure!(
            SendInput(&keys, size_of::<INPUT>() as i32) == 2,
            "SendInput failed"
        );
    }
    Ok(())
}

thread_local! { static CANDIDATE_NOTIFICATIONS: Cell<u32> = const { Cell::new(0) }; }

unsafe extern "system" fn observe_candidates(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_IME_NOTIFY && matches!(w.0 as u32, IMN_OPENCANDIDATE | IMN_CHANGECANDIDATE) {
        CANDIDATE_NOTIFICATIONS.set(CANDIDATE_NOTIFICATIONS.get() + 1);
    }
    // SAFETY: all arguments pass straight through the test observation hook.
    unsafe { windows::Win32::UI::Shell::DefSubclassProc(hwnd, msg, w, l) }
}

#[test]
#[ignore = "takes the dedicated lab VM foreground and types with installed Microsoft Pinyin"]
fn microsoft_pinyin_selects_a_candidate_on_the_mapped_surface() -> Result<()> {
    computer::require_text_lab(&[])?;
    ensure!(
        std::env::var("ANYREMOTE_VERIFY_PINYIN").as_deref() == Ok("1"),
        "requires explicit lab foreground reservation"
    );
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balanced initialization on this test GUI thread.
            unsafe { CoUninitialize() };
        }
    }
    // SAFETY: initialize the same apartment as the embedded mapped viewer.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apartment = Apartment;
    let viewer = viewer::Viewer::new(false, true)?;
    let _scope = viewer::enter_window(viewer.hwnd());
    viewer.title("AnyRemote · Microsoft Pinyin input acceptance")?;
    viewer.show_mapping();
    viewer.focus_surface()?;
    let hwnd = viewer.surface_hwnd();
    // SAFETY: subclass only this test's surface on its own thread.
    let watching = unsafe {
        windows::Win32::UI::Shell::SetWindowSubclass(hwnd, Some(observe_candidates), 4, 0).as_bool()
    };
    ensure!(
        watching,
        "could not observe this surface's candidate messages"
    );
    let mut observed = Observed::default();
    sync(
        hwnd,
        Some(editor()),
        Some(&Context::default()),
        Some(ImePlacement {
            caret: [65, 60, 67, 82],
            document: [0, 0, 300, 200],
        }),
    );
    pump(hwnd, Duration::from_millis(350), &mut observed);
    let input = InputContext::get(hwnd).expect("focused mapped input context");
    // SAFETY: inspect the currently selected local profile without changing it.
    unsafe {
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let mut p = TF_INPUTPROCESSORPROFILE::default();
        profiles.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut p)?;
        ensure!(
            p.langid == 0x0804
                && p.clsid == GUID::from_u128(0x81d4e9c9_1d3b_41bc_9e6c_4b40bf79e35e)
                && p.guidProfile == GUID::from_u128(0xfa550b04_5ad7_411f_a5ac_ca038ec515d7),
            "Select Microsoft Pinyin on the lab console before this test"
        );
    }
    let native_mode = || {
        let mut mode = IME_CONVERSION_MODE::default();
        // SAFETY: query only this window's held input context.
        unsafe {
            ImmGetConversionStatus(input.1, Some(&mut mode), None).as_bool()
                && mode.0 & IME_CMODE_NATIVE.0 != 0
        }
    };
    // Shift is the user-facing Microsoft Pinyin Chinese/English toggle. The
    // guard restores it only if the pressed key changed the observed mode.
    let toggled = if native_mode() {
        false
    } else {
        type_key(&viewer, VK_SHIFT)?;
        pump(hwnd, Duration::from_millis(350), &mut observed);
        observed.raw = 0;
        native_mode()
    };
    struct RestoreMode<'a>(&'a viewer::Viewer, bool);
    impl Drop for RestoreMode<'_> {
        fn drop(&mut self) {
            if self.1 {
                let _ = type_key(self.0, VK_SHIFT);
                pump(
                    self.0.surface_hwnd(),
                    Duration::from_millis(150),
                    &mut Observed::default(),
                );
            }
        }
    }
    let _restore = RestoreMode(&viewer, toggled);
    for key in [VK_N, VK_I, VK_H, VK_A, VK_O] {
        type_key(&viewer, key)?;
        pump(hwnd, Duration::from_millis(85), &mut observed);
    }
    pump(hwnd, Duration::from_millis(350), &mut observed);
    eprintln!(
        "preedit={:?} starts={} raw={}",
        observed.updates, observed.starts, observed.raw
    );
    ensure!(
        observed.starts > 0 && !observed.updates.is_empty(),
        "system did not deliver a preedit"
    );
    type_key(&viewer, VK_SPACE)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while observed.ends == 0 && Instant::now() < deadline {
        pump(hwnd, Duration::from_millis(100), &mut observed);
    }
    eprintln!(
        "selection UTF16={:?} ends={} raw={}",
        observed.commits, observed.ends, observed.raw
    );
    ensure!(
        observed.commits == [0x4f60, 0x597d],
        "expected one nihao candidate"
    );
    ensure!(
        observed.raw == 0 && observed.ends > 0,
        "IME leaked a raw key or failed to end"
    );
    ensure!(
        CANDIDATE_NOTIFICATIONS.get() > 0,
        "no system candidate notification"
    );
    let mut cancelled = Observed::default();
    for key in [VK_N, VK_I] {
        type_key(&viewer, key)?;
        pump(hwnd, Duration::from_millis(100), &mut cancelled);
    }
    ensure!(
        cancelled.starts > 0 && !cancelled.updates.is_empty(),
        "system did not start cancellation case"
    );
    type_key(&viewer, VK_ESCAPE)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while cancelled.ends == 0 && Instant::now() < deadline {
        pump(hwnd, Duration::from_millis(100), &mut cancelled);
    }
    eprintln!(
        "cancel commits={:?} ends={} raw={}, candidate notifications={}",
        cancelled.commits,
        cancelled.ends,
        cancelled.raw,
        CANDIDATE_NOTIFICATIONS.get()
    );
    ensure!(
        cancelled.ends > 0 && cancelled.commits.is_empty() && cancelled.raw == 0,
        "Escape did not cancel exactly once"
    );
    Ok(())
}
