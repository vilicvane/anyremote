use anyremote_tray_probe::*;
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*},
        UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{s, w},
};
fn main() -> anyhow::Result<()> {
    let a: Vec<_> = std::env::args().collect();
    let target = hwnd(
        a.get(2)
            .ok_or_else(|| anyhow::anyhow!("command HWND"))?
            .parse()?,
    );
    unsafe {
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(target, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut path = [0u16; 1024];
        let mut len = 1024;
        let query = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        CloseHandle(process)?;
        query?;
        anyhow::ensure!(
            String::from_utf16_lossy(&path[..len as usize]).ends_with("\\tray-fixture.exe"),
            "owned fixture only"
        );
        match a[1].as_str() {
            "attach" => {
                let dll = std::env::current_exe()?.with_file_name("anyremote_tray_probe.dll");
                let module = LoadLibraryW(text(&wide(&dll.to_string_lossy())))?;
                let hook_proc = GetProcAddress(module, s!("tray_hook"))
                    .ok_or_else(|| anyhow::anyhow!("export"))?;
                let hook = SetWindowsHookExW(
                    WH_CALLWNDPROC,
                    Some(std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                    >(hook_proc)),
                    Some(module.into()),
                    thread,
                )?;
                let result = send(
                    target,
                    RegisterWindowMessageW(w!("AnyRemote.TrayProbe.Install")),
                    0,
                    0,
                );
                UnhookWindowsHookEx(hook)?;
                result?;
            }
            "action" => {
                send(target, ACTION, a[3].parse()?, 0)?;
            }
            "close" => {
                send(target, WM_CLOSE, 0, 0)?;
            }
            "rect" => {
                let identity = NOTIFYICONIDENTIFIER {
                    cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                    hWnd: target,
                    uID: ICON_ID,
                    guidItem: if a.iter().any(|s| s == "guid") {
                        ICON_GUID
                    } else {
                        windows::core::GUID::zeroed()
                    },
                };
                let result = Shell_NotifyIconGetRect(&identity);
                println!(
                    "{}",
                    match result {
                        Ok(r) =>
                            serde_json::json!({"ok":true,"rect":[r.left,r.top,r.right,r.bottom]}),
                        Err(e) => serde_json::json!({"ok":false,"hr":e.code().0}),
                    }
                );
            }
            "callback" => {
                let version: u32 = a[3].parse()?;
                let event: u32 = a[4].parse()?;
                let x: i16 = a[5].parse()?;
                let y: i16 = a[6].parse()?;
                let (wp, lp) = if version == 4 {
                    (
                        (x as u16 as usize) | ((y as u16 as usize) << 16),
                        ((ICON_ID << 16) | event) as isize,
                    )
                } else {
                    (ICON_ID as usize, event as isize)
                };
                PostMessageW(Some(target), CALLBACK, WPARAM(wp), LPARAM(lp))?;
            }
            "cancel-menu" => {
                PostMessageW(Some(target), WM_CANCELMODE, WPARAM(0), LPARAM(0))?;
            }
            "key" => {
                let key: usize = a[3].parse()?;
                PostMessageW(Some(target), WM_KEYDOWN, WPARAM(key), LPARAM(0))?;
                PostMessageW(Some(target), WM_KEYUP, WPARAM(key), LPARAM(0))?;
            }
            "menu-info" | "menu-input" | "menu-pointer" => {
                let mut info = GUITHREADINFO {
                    cbSize: size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                GetGUIThreadInfo(thread, &mut info)?;
                if a[1] == "menu-info" {
                    println!(
                        "{}",
                        serde_json::json!({"flags":info.flags.0,"active":info.hwndActive.0 as usize,"focus":info.hwndFocus.0 as usize,"menu_owner":info.hwndMenuOwner.0 as usize,"foreground":GetForegroundWindow().0 as usize})
                    );
                } else {
                    anyhow::ensure!(
                        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
                        "dedicated VM input only"
                    );
                    anyhow::ensure!(
                        info.hwndMenuOwner == target,
                        "owned fixture must own a menu"
                    );
                    let index: usize = a[if a[1] == "menu-pointer" { 4 } else { 3 }].parse()?;
                    anyhow::ensure!(index < 2, "two owned fixture items only");
                    for key in [VK_SHIFT, VK_CONTROL, VK_MENU] {
                        anyhow::ensure!(
                            GetAsyncKeyState(key.0 as i32) >= 0,
                            "modifier held; refusing menu input"
                        );
                    }
                    if a[1] == "menu-pointer" {
                        let menu = HMENU(a[3].parse::<usize>()? as *mut _);
                        let mut rect = RECT::default();
                        GetMenuItemRect(Some(target), menu, index as u32, &mut rect)?;
                        let point = POINT {
                            x: (rect.left + rect.right) / 2,
                            y: (rect.top + rect.bottom) / 2,
                        };
                        let hit = WindowFromPoint(point);
                        let mut hit_pid = 0;
                        GetWindowThreadProcessId(hit, Some(&mut hit_pid));
                        let mut class = [0u16; 32];
                        let len = GetClassNameW(hit, &mut class);
                        anyhow::ensure!(
                            hit_pid == pid
                                && String::from_utf16_lossy(&class[..len as usize]) == "#32768",
                            "pointer does not hit the owned native menu"
                        );
                        SetCursorPos(point.x, point.y)?;
                        let inputs =
                            [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| INPUT {
                                r#type: INPUT_MOUSE,
                                Anonymous: INPUT_0 {
                                    mi: MOUSEINPUT {
                                        dwFlags: flags,
                                        ..Default::default()
                                    },
                                },
                            });
                        anyhow::ensure!(
                            SendInput(&inputs, size_of::<INPUT>() as i32) == 2,
                            "menu click rejected"
                        );
                        println!(
                            "{}",
                            serde_json::json!({"menu_window":hit.0 as usize,"menu":menu.0 as usize,"item":index,"point":[point.x,point.y]})
                        );
                        return Ok(());
                    }
                    anyhow::ensure!(
                        GetForegroundWindow() == target,
                        "owned fixture must own the foreground menu"
                    );
                    let keys = std::iter::once(VK_HOME)
                        .chain(std::iter::repeat_n(VK_DOWN, index))
                        .chain(std::iter::once(VK_RETURN));
                    let inputs: Vec<_> = keys
                        .flat_map(|key| {
                            [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
                                r#type: INPUT_KEYBOARD,
                                Anonymous: INPUT_0 {
                                    ki: KEYBDINPUT {
                                        wVk: key,
                                        dwFlags: flags,
                                        ..Default::default()
                                    },
                                },
                            })
                        })
                        .collect();
                    anyhow::ensure!(
                        SendInput(&inputs, size_of::<INPUT>() as i32) as usize == inputs.len(),
                        "menu input rejected"
                    );
                }
            }
            _ => anyhow::bail!("unknown command"),
        }
    }
    Ok(())
}
unsafe fn send(target: HWND, msg: u32, wp: usize, lp: isize) -> anyhow::Result<()> {
    unsafe {
        let mut result = 0;
        anyhow::ensure!(
            SendMessageTimeoutW(
                target,
                msg,
                WPARAM(wp),
                LPARAM(lp),
                SMTO_ABORTIFHUNG,
                5000,
                Some(&mut result)
            )
            .0 != 0,
            "message timeout"
        );
        anyhow::ensure!(result != usize::MAX, "fixture action failed");
        Ok(())
    }
}
