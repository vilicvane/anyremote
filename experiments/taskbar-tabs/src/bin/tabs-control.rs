use anyremote_taskbar_tabs_probe::*;
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{s, w},
};

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let target = hwnd(
        args.get(2)
            .ok_or_else(|| anyhow::anyhow!("command HWND [value]"))?
            .parse()?,
    );
    unsafe {
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(target, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        let query = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut length,
        );
        CloseHandle(process)?;
        query?;
        let path = String::from_utf16_lossy(&path[..length as usize]);
        anyhow::ensure!(
            path.ends_with("\\tabs-fixture.exe")
                || (args[1] != "attach" && path.ends_with("\\tabs-mirror.exe")),
            "owned fixture only: {path}"
        );
        if args[1] == "attach" {
            let dll = std::env::current_exe()?.with_file_name("anyremote_taskbar_tabs_probe.dll");
            let module = LoadLibraryW(text(&wide(&dll.to_string_lossy())))?;
            let proc = GetProcAddress(module, s!("tabs_hook"))
                .ok_or_else(|| anyhow::anyhow!("missing hook export"))?;
            let hook = SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                >(proc)),
                Some(module.into()),
                thread,
            )?;
            let result = send(
                target,
                RegisterWindowMessageW(w!("AnyRemote.TabsProbe.Install")),
                0,
            );
            UnhookWindowsHookEx(hook)?;
            result?;
        } else {
            let (message, word) = match args[1].as_str() {
                "publish" => (PUBLISH, 0),
                "reorder" => (REORDER, 0),
                "change" => (CHANGE, 0),
                "minimize" => (MINIMIZE, 0),
                "restore" => (RESTORE, 0),
                "activate" => (WM_ACTIVATE, 1),
                "close" => (WM_CLOSE, 0),
                "peek" => (WM_DWMSENDICONICLIVEPREVIEWBITMAP, 0),
                "thumbnail" => {
                    println!(
                        "{}",
                        send_pair(target, WM_DWMSENDICONICTHUMBNAIL, 0, (160 << 16) | 100)?
                    );
                    return Ok(());
                }
                _ => anyhow::bail!("unknown command"),
            };
            let result = send(target, message, word)?;
            println!("{result}");
        }
    }
    Ok(())
}

unsafe fn send(target: HWND, message: u32, word: usize) -> anyhow::Result<usize> {
    unsafe { send_pair(target, message, word, 0) }
}

unsafe fn send_pair(target: HWND, message: u32, word: usize, long: isize) -> anyhow::Result<usize> {
    unsafe {
        let mut result = 0;
        anyhow::ensure!(
            SendMessageTimeoutW(
                target,
                message,
                WPARAM(word),
                LPARAM(long),
                SMTO_ABORTIFHUNG,
                5000,
                Some(&mut result)
            )
            .0 != 0,
            "message timeout/failure"
        );
        Ok(result)
    }
}
