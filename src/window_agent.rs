//! Scoped, same-bitness native window adapter. The DLL is an explicit lab dependency.
use anyhow::{Result, ensure};
use std::{mem::transmute, path::Path, time::Instant};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Diagnostics::Debug::*, LibraryLoader::*, SystemInformation::IMAGE_FILE_MACHINE,
            Threading::*,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, s, w},
};
pub struct Agent {
    hwnd: HWND,
    hook: HHOOK,
    module: HMODULE,
    message: u32,
}
impl Agent {
    pub fn attach(hwnd: HWND, pid: u32, dll: &Path) -> Result<Self> {
        unsafe {
            let mut actual = 0;
            let thread = GetWindowThreadProcessId(hwnd, Some(&mut actual));
            ensure!(thread != 0 && actual == pid, "window-agent target changed");
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
            let architecture = (|| -> Result<_> {
                let mut target = IMAGE_FILE_MACHINE::default();
                let mut current = IMAGE_FILE_MACHINE::default();
                IsWow64Process2(process, &mut target, None)?;
                IsWow64Process2(GetCurrentProcess(), &mut current, None)?;
                Ok((target, current))
            })();
            let _ = CloseHandle(process);
            let (target, current) = architecture?;
            ensure!(
                target == current,
                "window-agent requires the same process architecture"
            );
            let path: Vec<u16> = dll
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(Some(0))
                .collect();
            // A missing dependency must produce an error, not a hidden loader
            // dialog that can leave the host waiting for desktop interaction.
            let old_mode = THREAD_ERROR_MODE(GetThreadErrorMode());
            SetThreadErrorMode(
                old_mode | SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX,
                None,
            )?;
            let loaded = LoadLibraryExW(
                PCWSTR(path.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            );
            let _ = SetThreadErrorMode(old_mode, None);
            let module = loaded?;
            let Some(proc) = GetProcAddress(module, s!("AnyRemoteWindowHook")) else {
                let _ = FreeLibrary(module);
                anyhow::bail!("window-agent export unavailable");
            };
            let hook = match SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                >(proc)),
                Some(HINSTANCE(module.0)),
                thread,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = FreeLibrary(module);
                    return Err(e.into());
                }
            };
            let agent = Self {
                hwnd,
                hook,
                module,
                message: RegisterWindowMessageW(w!("AnyRemote.WindowAgent.v1")),
            };
            agent.update(800, 500)?;
            Ok(agent)
        }
    }
    fn send(&self, owner: usize, size: isize) -> Result<()> {
        unsafe {
            let mut result = 0;
            let started = Instant::now();
            SetLastError(ERROR_SUCCESS);
            let sent = SendMessageTimeoutW(
                self.hwnd,
                self.message,
                WPARAM(owner),
                LPARAM(size),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                2000,
                Some(&mut result),
            );
            let error = GetLastError();
            ensure!(
                sent.0 != 0,
                "window-agent message failed: hwnd={} owner={} error={} hung={} elapsed_ms={}",
                self.hwnd.0 as usize,
                owner,
                error.0,
                IsHungAppWindow(self.hwnd).as_bool(),
                started.elapsed().as_millis(),
            );
            ensure!(result == 0x41525731, "window-agent did not acknowledge");
            Ok(())
        }
    }
    pub fn update(&self, width: u32, height: u32) -> Result<()> {
        ensure!(
            (1..=4096).contains(&width) && (1..=4096).contains(&height),
            "window-agent size out of range"
        );
        self.send(
            std::process::id() as usize,
            ((height << 16) | width) as isize,
        )
    }
}
impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            let _ = self.send(0, 0);
            let _ = UnhookWindowsHookEx(self.hook);
            let _ = FreeLibrary(self.module);
        }
    }
}
