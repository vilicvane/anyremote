use anyremote_thumbbar_probe::*;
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
            path.ends_with("\\thumbbar-fixture.exe"),
            "owned fixture only: {path}"
        );
        if args[1] == "value" {
            let completed: u64 = args
                .get(3)
                .ok_or_else(|| anyhow::anyhow!("completed"))?
                .parse()?;
            let total: u64 = args
                .get(4)
                .ok_or_else(|| anyhow::anyhow!("total"))?
                .parse()?;
            println!(
                "{}",
                send_pair(target, PROGRESS_VALUE, completed as usize, total as isize)?
            );
            return Ok(());
        }
        if args[1] == "attach" {
            let dll = std::env::current_exe()?.with_file_name("anyremote_thumbbar_probe.dll");
            let module = LoadLibraryW(text(&wide(&dll.to_string_lossy())))?;
            let proc = GetProcAddress(module, s!("thumbbar_hook"))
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
                RegisterWindowMessageW(w!("AnyRemote.ThumbbarProbe.Install")),
                0,
            );
            UnhookWindowsHookEx(hook)?;
            result?;
        } else {
            let (message, word) = match args[1].as_str() {
                "publish" => (PUBLISH, 0),
                "update" => (UPDATE, 0),
                "list" => (REPLACE_LIST, 0),
                "replay" => (RegisterWindowMessageW(w!("TaskbarButtonCreated")), 0),
                "ready" => (READY, 0),
                "extra" => (EXTRA_WINDOW, 0),
                "state" => (
                    PROGRESS_STATE,
                    args.get(3)
                        .ok_or_else(|| anyhow::anyhow!("state flag"))?
                        .parse()?,
                ),
                "close" => (WM_CLOSE, 0),
                "click" => {
                    let id: u16 = args
                        .get(3)
                        .ok_or_else(|| anyhow::anyhow!("click ID"))?
                        .parse()?;
                    (WM_COMMAND, (0x1800 << 16) | id as usize)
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
