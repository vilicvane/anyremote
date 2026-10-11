#![windows_subsystem = "windows"]
use anyremote_thumbbar_probe::{images::*, *};
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{Interface, w},
};

struct Fixture {
    taskbar: ITaskbarList3,
    mode: String,
    automatic: bool,
    replay: bool,
    ready: bool,
    published: bool,
    changed: bool,
    replaced: bool,
}

thread_local! { static FIXTURE: RefCell<Option<Fixture>> = const { RefCell::new(None) }; }

fn button(id: u32, tip: &str, flags: THUMBBUTTONFLAGS) -> THUMBBUTTON {
    let mut b = THUMBBUTTON {
        iId: id,
        dwMask: THB_FLAGS | THB_TOOLTIP,
        dwFlags: flags,
        ..Default::default()
    };
    for (out, c) in b.szTip.iter_mut().zip(tip.encode_utf16()) {
        *out = c;
    }
    b
}

unsafe fn publish(f: &mut Fixture, hwnd: HWND) -> anyhow::Result<()> {
    unsafe {
        let mut buttons = [
            button(701, "Play 播放", THBF_ENABLED),
            button(11, "Next", THBF_DISABLED),
            button(4093, "Hidden", THBF_HIDDEN),
        ];
        let mut icons = Vec::new();
        if f.mode == "icons" {
            for (i, b) in buttons.iter_mut().enumerate() {
                let icon = colored_icon(60 + i as u8 * 40)?;
                log(
                    serde_json::json!({"kind":"oracle_icon","id":b.iId,"handle":icon.0.0 as usize,"pixels":copy_icon(icon.0)?}),
                );
                b.hIcon = icon.0;
                b.dwMask |= THB_ICON;
                icons.push(icon);
            }
        } else {
            let list = colored_list(40)?;
            log(
                serde_json::json!({"kind":"oracle_list","handle":list.0.0 as usize,"images":copy_list(list.0)?}),
            );
            let result = f.taskbar.ThumbBarSetImageList(hwnd, list.0);
            log(serde_json::json!({"kind":"fixture_set_list","ok":result.is_ok()}));
            result?;
            drop(list); // Original HIMAGELIST dies before AddButtons.
            for (i, b) in buttons.iter_mut().enumerate() {
                b.iBitmap = i as u32;
                b.dwMask |= THB_BITMAP;
            }
        }
        let result = f.taskbar.ThumbBarAddButtons(hwnd, &buttons);
        log(
            serde_json::json!({"kind":"fixture_add","ok":result.is_ok(),"error":result.as_ref().err().map(ToString::to_string),"ids":[701,11,4093]}),
        );
        drop(icons); // All original HICONs die as soon as Add returns.
        log(serde_json::json!({"kind":"originals_destroyed"}));
        result?;
        f.published = true;
        Ok(())
    }
}

unsafe fn change(f: &mut Fixture, hwnd: HWND) -> anyhow::Result<()> {
    unsafe {
        // Unordered delta, poison the fields absent from dwMask.
        let changed = !f.changed;
        let mut tips = button(
            701,
            if changed {
                "Pause 暂停"
            } else {
                "Play 播放"
            },
            THBF_DISABLED,
        );
        tips.dwMask = THB_TOOLTIP;
        tips.iBitmap = 0xffff_ffff;
        tips.hIcon = HICON(std::ptr::dangling_mut());
        let hidden = THUMBBUTTON {
            iId: 4093,
            dwMask: THB_FLAGS,
            dwFlags: if changed { THBF_ENABLED } else { THBF_HIDDEN },
            ..Default::default()
        };
        let enabled = THUMBBUTTON {
            iId: 11,
            dwMask: THB_FLAGS,
            dwFlags: if changed { THBF_ENABLED } else { THBF_DISABLED },
            ..Default::default()
        };
        f.taskbar
            .ThumbBarUpdateButtons(hwnd, &[hidden, tips, enabled])?;
        f.changed = changed;
        Ok(())
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        if msg == WM_COMMAND {
            log(
                serde_json::json!({"kind":"click","id":wp.0 & 0xffff,"notification":(wp.0 >> 16)&0xffff,"lparam":lp.0}),
            );
            return LRESULT(0);
        }
        if msg == READY {
            return FIXTURE
                .with(|state| LRESULT(state.borrow().as_ref().is_some_and(|s| s.ready) as isize));
        }
        if msg == EXTRA_WINDOW {
            let window = CreateWindowExW(
                WS_EX_APPWINDOW,
                w!("AnyRemoteThumbbarFixture"),
                w!("AnyRemote second progress window"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                780,
                140,
                400,
                250,
                None,
                None,
                Some(GetModuleHandleW(None).unwrap().into()),
                None,
            )
            .unwrap();
            log(serde_json::json!({"kind":"extra_window","hwnd":window.0 as usize}));
            return LRESULT(window.0 as isize);
        }
        if msg == PROGRESS_STATE || msg == PROGRESS_VALUE {
            return FIXTURE.with(|state| {
                let state = state.borrow();
                let f = state.as_ref().unwrap();
                let result = if msg == PROGRESS_STATE {
                    f.taskbar.SetProgressState(hwnd, TBPFLAG(wp.0 as i32))
                } else {
                    f.taskbar.SetProgressValue(hwnd, wp.0 as u64, lp.0 as u64)
                };
                let hr=result.as_ref().err().map_or(0,|e| e.code().0);
                log(serde_json::json!({"kind":"fixture_progress","hwnd":hwnd.0 as usize,
                    "state_call":msg==PROGRESS_STATE,"a":wp.0.to_string(),"b":(lp.0 as u64).to_string(),"hr":hr}));
                LRESULT(hr as isize)
            });
        }
        let created = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if msg == created || [PUBLISH, UPDATE, REPLACE_LIST, REPLAY].contains(&msg) {
            FIXTURE.with(|state| {
                let mut state = state.borrow_mut();
                if let Some(f) = state.as_mut() {
                    let result = if msg == created {
                        f.ready = true;
                        log(serde_json::json!({"kind":"taskbar_created","published":f.published}));
                        if (f.automatic && !f.published) || (f.replay && f.published) { publish(f, hwnd) } else { Ok(()) }
                    } else if msg == PUBLISH { publish(f, hwnd) }
                    else if msg == UPDATE { change(f, hwnd) }
                    else if msg == REPLACE_LIST {
                        (|| -> anyhow::Result<()> {
                            let list = colored_list(if f.replaced {40} else {90})?;
                            log(serde_json::json!({"kind":"oracle_replacement","images":copy_list(list.0)?}));
                            f.taskbar.ThumbBarSetImageList(hwnd, list.0)?;
                            f.replaced = !f.replaced;
                            Ok(())
                        })()
                    } else { Ok(()) };
                    if let Err(error) = result { log(serde_json::json!({"kind":"fixture_error","error":error.to_string()})); }
                }
            });
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn main() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    let args: Vec<_> = std::env::args().collect();
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        log(
            serde_json::json!({"kind":"fixture_com","vtable":taskbar.vtable() as *const _ as usize}),
        );
        FIXTURE.with(|f| {
            *f.borrow_mut() = Some(Fixture {
                taskbar,
                mode: args.get(1).cloned().unwrap_or("icons".into()),
                automatic: args.iter().any(|a| a == "auto"),
                replay: args.iter().any(|a| a == "replay"),
                ready: false,
                published: false,
                changed: false,
                replaced: false,
            })
        });
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("AnyRemoteThumbbarFixture"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        anyhow::ensure!(RegisterClassW(&wc) != 0, "RegisterClassW");
        let window = CreateWindowExW(
            WS_EX_APPWINDOW,
            wc.lpszClassName,
            w!("AnyRemote Thumbbar Fixture"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120,
            140,
            640,
            400,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        log(serde_json::json!({"kind":"window","hwnd":window.0 as usize,"pid":std::process::id()}));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        FIXTURE.with(|f| *f.borrow_mut() = None);
        CoUninitialize();
    }
    Ok(())
}
