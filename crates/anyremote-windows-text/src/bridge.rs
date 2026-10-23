//! Worker-thread bridge. No caller-side method waits on the target UI thread.
use crate::ipc::{Command, Mapping, WaitError, wide};
use anyhow::{Context, Result, ensure};
use anyremote_text::{Operation, Reply};
use anyremote_windows_control::TrackedWindow;
use std::{
    mem::transmute,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::Win32::System::DataExchange::{GlobalAddAtomW, GlobalDeleteAtom};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::CoCreateGuid, LibraryLoader::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, s, w},
};

pub(crate) fn message() -> u32 {
    // SAFETY: the constant is a null-terminated stable namespace.
    unsafe { RegisterWindowMessageW(w!("AnyRemote.Text.v1")) }
}
pub(crate) fn unique() -> Result<[u64; 2]> {
    // SAFETY: CoCreateGuid has no caller-owned pointers or apartment requirement.
    let guid = unsafe { CoCreateGuid()? };
    let value = guid.to_u128();
    Ok([(value >> 64) as u64, value as u64])
}
pub(crate) struct Bridge {
    target: TrackedWindow,
    pid: u32,
    tid: u32,
    hook: HHOOK,
    module: HMODULE,
    lease: [u64; 2],
    marker: Vec<u16>,
    marker_value: u64,
    stop: HANDLE,
    timeout: Duration,
    process: Process,
}
struct Process(HANDLE);
impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the bridge exclusively owns this process handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
impl Bridge {
    pub(crate) fn attach(
        target: TrackedWindow,
        dll: &Path,
        lease: [u64; 2],
        notice: &str,
        stop: HANDLE,
        timeout: Duration,
        dispatched: &AtomicBool,
    ) -> Result<(Self, Reply)> {
        let snapshot = target.snapshot()?;
        // SAFETY: native arguments are owned and live. Handles are closed on
        // failure paths; no COM interface leaves the target's own UI thread.
        unsafe {
            ensure!(
                GetAncestor(target.hwnd(), GA_ROOT) == target.hwnd(),
                "text target must be an explicit top-level window"
            );
            let process = Process(OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                snapshot.pid,
            )?);
            let (mut target_arch, mut caller_arch) = (Default::default(), Default::default());
            let checked = IsWow64Process2(process.0, &mut target_arch, None)
                .and_then(|_| IsWow64Process2(GetCurrentProcess(), &mut caller_arch, None));
            checked?;
            ensure!(
                target_arch == caller_arch,
                "text service requires matching target architecture"
            );
            let module = LoadLibraryExW(
                PCWSTR(wide(&dll.canonicalize()?.to_string_lossy()).as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )?;
            let hook = (|| -> Result<HHOOK> {
                let version = GetProcAddress(module, s!("AnyRemoteTextAbiVersion"))
                    .context("text service ABI export missing")?;
                ensure!(
                    transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn() -> u32,
                    >(version)()
                        == crate::service_support::ABI_VERSION,
                    "text service ABI version mismatch"
                );
                let entry = GetProcAddress(module, s!("AnyRemoteTextHook"))
                    .context("text service DLL export missing")?;
                Ok(SetWindowsHookExW(
                    WH_CALLWNDPROC,
                    Some(transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                    >(entry)),
                    Some(HINSTANCE(module.0)),
                    snapshot.thread_id,
                )?)
            })();
            let hook = match hook {
                Ok(hook) => hook,
                Err(error) => {
                    let _ = FreeLibrary(module);
                    return Err(error);
                }
            };
            let marker_name = format!("AnyRemote.Text.Target.{:016x}{:016x}", lease[0], lease[1]);
            let marker = wide(&marker_name);
            let marker_value = (lease[0] as usize).max(1) as u64;
            let this = Self {
                target,
                pid: snapshot.pid,
                tid: snapshot.thread_id,
                hook,
                module,
                lease,
                marker,
                marker_value,
                stop,
                timeout,
                process,
            };
            this.target.validate()?;
            SetPropW(
                this.target.hwnd(),
                PCWSTR(this.marker.as_ptr()),
                Some(HANDLE(marker_value as usize as *mut _)),
            )?;
            this.target.validate()?;
            let reply = this.command(
                Command::Attach {
                    notice: notice.into(),
                    lease,
                    marker: marker_name,
                    value: marker_value,
                },
                true,
                Some(dispatched),
            )?;
            Ok((this, reply))
        }
    }
    pub(crate) fn invoke(&self, operation: Operation) -> Result<Reply> {
        operation.validate()?;
        self.command(
            Command::Invoke {
                lease: self.lease,
                operation,
            },
            true,
            None,
        )
    }
    pub(crate) fn detach(&self) -> Result<Reply> {
        self.command(Command::Detach { lease: self.lease }, false, None)
    }
    pub(crate) fn process_ended(&self) -> bool {
        // SAFETY: the original process handle is retained, so PID reuse cannot
        // turn an unrelated process exit into a cleanup acknowledgement.
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_OBJECT_0 }
    }
    fn command(
        &self,
        command: Command,
        cancellable: bool,
        dispatched: Option<&AtomicBool>,
    ) -> Result<Reply> {
        let deadline = Instant::now() + self.timeout;
        self.target.validate()?;
        let id = unique()?;
        let name = format!(
            "Local\\AnyRemote.Text.{}.{:016x}{:016x}",
            std::process::id(),
            id[0],
            id[1]
        );
        let mapping = Mapping::create(&name, self.pid, self.tid, &command)?;
        // SAFETY: the atom identifies an owned mapping, never a cross-process
        // pointer. The target opens its own mapping before returning dispatch.
        unsafe {
            let atom = GlobalAddAtomW(PCWSTR(wide(&name).as_ptr()));
            ensure!(atom != 0, "allocate text request atom");
            if cancellable {
                let status = WaitForSingleObject(self.stop, 0);
                let error = match status {
                    WAIT_TIMEOUT => None,
                    WAIT_OBJECT_0 => Some(WaitError::Cancelled),
                    WAIT_FAILED => Some(WaitError::Native(windows::core::Error::from_thread())),
                    _ => Some(WaitError::Native(windows::core::Error::new(
                        E_UNEXPECTED,
                        format!("unexpected text revocation wait status {:#x}", status.0),
                    ))),
                };
                if let Some(error) = error {
                    let _ = GlobalDeleteAtom(atom);
                    return Err(error.into());
                }
            }
            if let Some(dispatched) = dispatched {
                dispatched.store(true, Ordering::Release);
            }
            SetLastError(ERROR_SUCCESS);
            let dispatched = SendMessageTimeoutW(
                self.target.hwnd(),
                message(),
                WPARAM(std::process::id() as usize),
                LPARAM(atom as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .max(1)
                    .min(u128::from(u32::MAX)) as u32,
                None,
            );
            let error = GetLastError();
            let _ = GlobalDeleteAtom(atom);
            if dispatched.0 == 0 {
                mapping.cancel();
                if error != ERROR_SUCCESS {
                    return Err(windows::core::Error::from_hresult(error.to_hresult()).into());
                }
                anyhow::bail!("text dispatch deadline; outcome unknown");
            }
        }
        mapping.wait_or_stop(
            cancellable.then_some(self.stop),
            deadline.saturating_duration_since(Instant::now()),
        )
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        // SAFETY: only this exact lease marker is removed; the hook and module
        // are owned by the bridge. No synchronous target callback occurs here.
        unsafe {
            if self.target.validate().is_ok()
                && GetPropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr())).0 as u64
                    == self.marker_value
            {
                let _ = RemovePropW(self.target.hwnd(), PCWSTR(self.marker.as_ptr()));
            }
            let _ = UnhookWindowsHookEx(self.hook);
            let _ = FreeLibrary(self.module);
        }
    }
}
