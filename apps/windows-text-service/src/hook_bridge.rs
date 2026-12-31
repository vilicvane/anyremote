//! Architecture-matched out-of-process `WH_CALLWNDPROC` hook bridge.
//!
//! Windows requires the process calling `SetWindowsHookExW` to match the
//! target UI thread's architecture (for example a 32-bit x86 helper hooking a
//! 32-bit WoW64 application when the AnyRemote host is 64-bit). Once the hook
//! is active, the 64-bit host communicates directly with the hooked target
//! thread via cross-bitness `SendMessageTimeoutW`, global atoms, and `#[repr(C)]`
//! named shared memory while this helper sleeps on the stop and parent-process
//! handles with zero polling.

use anyhow::{Context, Result, bail, ensure};
use std::{mem::transmute, path::PathBuf};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, s},
};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: uniquely owned Win32 handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct ModuleGuard(HMODULE);
impl Drop for ModuleGuard {
    fn drop(&mut self) {
        // SAFETY: module was acquired via LoadLibraryExW on this thread.
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

struct HookGuard(HHOOK);
impl Drop for HookGuard {
    fn drop(&mut self) {
        // SAFETY: hook was installed via SetWindowsHookExW on this process.
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut tid: Option<u32> = None;
    let mut dll: Option<PathBuf> = None;
    let mut ready_event: Option<String> = None;
    let mut stop_event: Option<String> = None;
    let mut parent_pid: Option<u32> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tid" => {
                let raw = args.next().context("--tid value missing")?;
                tid = Some(raw.parse::<u32>().context("invalid --tid")?);
            }
            "--dll" => {
                dll = Some(PathBuf::from(args.next().context("--dll path missing")?));
            }
            "--ready-event" => {
                ready_event = Some(args.next().context("--ready-event missing")?);
            }
            "--stop-event" => {
                stop_event = Some(args.next().context("--stop-event missing")?);
            }
            "--parent-pid" => {
                let raw = args.next().context("--parent-pid value missing")?;
                parent_pid = Some(raw.parse::<u32>().context("invalid --parent-pid")?);
            }
            other => bail!("unknown hook-bridge argument {other}"),
        }
    }

    let tid = tid.context("--tid is required")?;
    ensure!(tid != 0, "--tid must be nonzero");
    let dll = dll.context("--dll is required")?;
    ensure!(dll.is_absolute(), "--dll must be an absolute path");
    let ready_name = ready_event.context("--ready-event is required")?;
    let stop_name = stop_event.context("--stop-event is required")?;
    let parent_pid = parent_pid.context("--parent-pid is required")?;
    ensure!(parent_pid != 0, "--parent-pid must be nonzero");

    let dll_str = dll.to_str().context("--dll path is not valid UTF-8")?;

    // SAFETY: All Win32 handles, loaded modules, and hooks are guarded by RAII
    // wrappers in strict LIFO drop order (unhook before FreeLibrary).
    unsafe {
        let ready = HandleGuard(
            OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                PCWSTR(wide(&ready_name).as_ptr()),
            )
            .context("open hook-bridge ready event")?,
        );
        let stop = HandleGuard(
            OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE,
                false,
                PCWSTR(wide(&stop_name).as_ptr()),
            )
            .context("open hook-bridge stop event")?,
        );
        let parent = HandleGuard(
            OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid)
                .context("open hook-bridge parent process")?,
        );

        let module = ModuleGuard(
            LoadLibraryExW(
                PCWSTR(wide(dll_str).as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
            .context("load companion TIP DLL")?,
        );
        let version = GetProcAddress(module.0, s!("AnyRemoteTextAbiVersion"))
            .context("companion TIP ABI export missing")?;
        ensure!(
            transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn() -> u32>(
                version
            )() == anyremote_windows_text::service_support::ABI_VERSION,
            "companion TIP ABI version mismatch"
        );
        let entry = GetProcAddress(module.0, s!("AnyRemoteTextHook"))
            .context("companion TIP hook export missing")?;
        let _hook = HookGuard(
            SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                >(entry)),
                Some(HINSTANCE(module.0.0)),
                tid,
            )
            .context("install companion WH_CALLWNDPROC hook")?,
        );

        SetEvent(ready.0).context("signal hook-bridge ready")?;
        let handles = [stop.0, parent.0];
        let _ = WaitForMultipleObjects(&handles, false, INFINITE);
    }
    Ok(())
}
