use crate::{
    ipc::{Command, Mapping, wide},
    model::{Operation, Reply},
};
use anyhow::{Result, ensure};
use std::{
    mem::transmute,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, s, w},
};
static NEXT: AtomicU64 = AtomicU64::new(1);
pub fn message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("AnyRemote.Ime.v1")) }
}
pub struct Bridge {
    hwnd: HWND,
    pid: u32,
    tid: u32,
    hook: HHOOK,
    module: HMODULE,
    notice: HANDLE,
    gone: HANDLE,
    attached: bool,
}
// A read-only IPC endpoint contains no COM pointer or owned hook. The Bridge
// lease must outlive its worker; snapshot requests cannot modify APP text.
pub struct SnapshotReader {
    hwnd: usize,
    pid: u32,
    tid: u32,
}
impl SnapshotReader {
    pub fn read(&self, stop: HANDLE) -> Result<Reply> {
        command(
            HWND(self.hwnd as *mut _),
            self.pid,
            self.tid,
            Command::Invoke(Operation::Snapshot),
            Some(stop),
        )
    }
}
impl Bridge {
    pub fn attach(hwnd: HWND, pid: u32, dll: &Path) -> Result<Self> {
        unsafe {
            let mut actual = 0;
            let tid = GetWindowThreadProcessId(hwnd, Some(&mut actual));
            ensure!(tid != 0 && actual == pid, "IME target identity changed");
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
            let mut a = Default::default();
            let mut b = Default::default();
            let checked = IsWow64Process2(p, &mut a, None)
                .and_then(|_| IsWow64Process2(GetCurrentProcess(), &mut b, None));
            let _ = CloseHandle(p);
            checked?;
            ensure!(a == b, "IME bridge requires matching process architecture");
            let module = LoadLibraryExW(
                PCWSTR(wide(&dll.canonicalize()?.to_string_lossy()).as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )?;
            let hook = (|| -> Result<HHOOK> {
                let p = GetProcAddress(module, s!("AnyRemoteImeHook"))
                    .ok_or_else(windows::core::Error::from_thread)?;
                Ok(SetWindowsHookExW(
                    WH_CALLWNDPROC,
                    Some(transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                    >(p)),
                    Some(HINSTANCE(module.0)),
                    tid,
                )?)
            })();
            let hook = match hook {
                Ok(h) => h,
                Err(e) => {
                    let _ = FreeLibrary(module);
                    return Err(e);
                }
            };
            let notice_name = format!("{}.notice", Mapping::name(std::process::id(), nonce()));
            let notice = match create_event(&notice_name, false) {
                Ok(h) => h,
                Err(e) => {
                    let _ = UnhookWindowsHookEx(hook);
                    let _ = FreeLibrary(module);
                    return Err(e);
                }
            };
            let gone_name = notice_name.replace(".notice", ".gone");
            let gone = match create_event(&gone_name, true) {
                Ok(h) => h,
                Err(error) => {
                    let _ = CloseHandle(notice);
                    let _ = UnhookWindowsHookEx(hook);
                    let _ = FreeLibrary(module);
                    return Err(error);
                }
            };
            let mut this = Self {
                hwnd,
                pid,
                tid,
                hook,
                module,
                notice,
                gone,
                // An attach timeout has an unknown outcome. Drop must still attempt
                // owner-checked cleanup; a rejected attach cannot detach another owner.
                attached: true,
            };
            let reply = this.command(Command::Attach {
                notice: notice_name,
            })?;
            ensure!(reply.accepted, "IME attach: {}", reply.detail);
            this.attached = true;
            Ok(this)
        }
    }
    pub fn notice(&self) -> HANDLE {
        self.notice
    }
    pub fn snapshot_reader(&self) -> SnapshotReader {
        SnapshotReader {
            hwnd: self.hwnd.0 as usize,
            pid: self.pid,
            tid: self.tid,
        }
    }
    pub fn invoke(&self, op: Operation) -> Result<Reply> {
        op.validate()?;
        self.command(Command::Invoke(op))
    }
    fn command(&self, cmd: Command) -> Result<Reply> {
        command(self.hwnd, self.pid, self.tid, cmd, None)
    }
    pub fn detach(&mut self) -> Result<Reply> {
        let reply = self.command(Command::Detach)?;
        if reply.accepted {
            self.attached = false;
        }
        Ok(reply)
    }
}
fn command(hwnd: HWND, pid: u32, tid: u32, cmd: Command, stop: Option<HANDLE>) -> Result<Reply> {
    let nonce = nonce();
    let map = Mapping::create(&Mapping::name(std::process::id(), nonce), pid, tid, &cmd)?;
    let mut actual = 0;
    ensure!(
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut actual)) } == tid && actual == pid,
        "IME window expired"
    );
    let dispatched = unsafe {
        SetLastError(ERROR_SUCCESS);
        SendMessageTimeoutW(
            hwnd,
            message(),
            WPARAM(std::process::id() as usize),
            LPARAM(nonce as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            3000,
            None,
        )
    };
    if dispatched.0 == 0 {
        let error = unsafe { GetLastError() };
        map.cancel();
        if error != ERROR_SUCCESS {
            return Err(
                anyhow::Error::new(windows::core::Error::from_hresult(error.to_hresult()))
                    .context("IME dispatcher failed; do not retry text"),
            );
        }
        anyhow::bail!("IME dispatcher timeout; do not retry text");
    }
    map.wait_or_stop(stop)
}
fn create_event(name: &str, manual: bool) -> Result<HANDLE> {
    unsafe {
        let event = CreateEventW(None, manual, false, PCWSTR(wide(name).as_ptr()))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(event);
            anyhow::bail!("IME lease event collision");
        }
        Ok(event)
    }
}
fn nonce() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64)
        ^ NEXT.fetch_add(1, Ordering::Relaxed)
}
impl Drop for Bridge {
    fn drop(&mut self) {
        if self.attached {
            let _ = self.detach();
        }
        unsafe {
            // A hung UI may grant the cancelled edit later. The independent lease
            // signal remains observable after this hook/mapping has gone away.
            let _ = SetEvent(self.gone);
            let _ = UnhookWindowsHookEx(self.hook);
            let _ = FreeLibrary(self.module);
            let _ = CloseHandle(self.notice);
            let _ = CloseHandle(self.gone);
        }
    }
}
