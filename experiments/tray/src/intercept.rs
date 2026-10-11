//! Patch only the owned fixture's normal x64 import. No Explorer or other APP hooks.
use crate::{images, log};
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Memory::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};
type Notify =
    unsafe extern "system" fn(NOTIFY_ICON_MESSAGE, *const NOTIFYICONDATAW) -> windows::core::BOOL;
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

unsafe extern "system" fn notify(
    operation: NOTIFY_ICON_MESSAGE,
    p: *const NOTIFYICONDATAW,
) -> windows::core::BOOL {
    unsafe {
        let d = &*p;
        // This bounded probe only accepts the full current structure used by the fixture.
        let fields = operation == NIM_ADD || operation == NIM_MODIFY;
        let snapshot = if d.cbSize as usize == size_of::<NOTIFYICONDATAW>() {
            let icon = if fields && d.uFlags.contains(NIF_ICON) && !d.hIcon.is_invalid() {
                images::copy_icon(d.hIcon).ok()
            } else {
                None
            };
            serde_json::json!({"kind":"capture","operation":operation.0,"hwnd":d.hWnd.0 as usize,"id":d.uID,
    "guid":d.uFlags.contains(NIF_GUID).then(||format!("{:?}",d.guidItem)),"flags":d.uFlags.0,
    "callback":(fields&&d.uFlags.contains(NIF_MESSAGE)).then_some(d.uCallbackMessage),
    "tip":(fields&&d.uFlags.contains(NIF_TIP)).then(||String::from_utf16_lossy(&d.szTip.iter().copied().take_while(|c|*c!=0).collect::<Vec<_>>())),
    "state":(fields&&d.uFlags.contains(NIF_STATE)).then_some(d.dwState.0),
    "state_mask":(fields&&d.uFlags.contains(NIF_STATE)).then_some(d.dwStateMask.0),
    "version":(operation==NIM_SETVERSION).then_some(d.Anonymous.uVersion),"icon":icon})
        } else {
            serde_json::json!({"kind":"unsupported_size","size":d.cbSize})
        };
        let original: Notify = std::mem::transmute(ORIGINAL.load(Ordering::Acquire));
        let result = original(operation, p);
        let mut snapshot = snapshot;
        snapshot["ok"] = result.as_bool().into();
        log(snapshot);
        result
    }
}

unsafe fn install() -> anyhow::Result<()> {
    unsafe {
        anyhow::ensure!(
            std::env::current_exe()?
                .file_name()
                .is_some_and(|n| n == "tray-fixture.exe"),
            "owned fixture only"
        );
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(tray_hook as *const u16),
            &mut module,
        )?;
        let base = GetModuleHandleW(None)?.0.cast::<u8>();
        anyhow::ensure!(*(base.cast::<u16>()) == 0x5a4d, "PE DOS signature");
        let nt = base.add(*(base.add(0x3c).cast::<u32>()) as usize);
        anyhow::ensure!(
            *(nt.cast::<u32>()) == 0x4550 && *(nt.add(24).cast::<u16>()) == 0x20b,
            "PE64 only"
        );
        let length = *(nt.add(24 + 56).cast::<u32>()) as usize;
        let imports = *(nt.add(24 + 120).cast::<u32>()) as usize;
        let mut patched = 0;
        for index in 0..256 {
            let offset = imports + index * 20;
            anyhow::ensure!(offset + 20 <= length, "import directory bounds");
            let descriptor = base.add(offset).cast::<u32>();
            let original_thunk = *descriptor as usize;
            let first_thunk = *descriptor.add(4) as usize;
            if first_thunk == 0 {
                break;
            }
            anyhow::ensure!(original_thunk != 0, "named normal imports required");
            for n in 0..4096 {
                anyhow::ensure!(
                    original_thunk + n * 8 + 8 <= length && first_thunk + n * 8 + 8 <= length,
                    "thunk bounds"
                );
                let lookup = *(base.add(original_thunk + n * 8).cast::<u64>());
                if lookup == 0 {
                    break;
                }
                if lookup >> 63 != 0 {
                    continue;
                }
                let offset = lookup as usize + 2;
                anyhow::ensure!(offset + 18 <= length, "import name bounds");
                if std::slice::from_raw_parts(base.add(offset), 18) != b"Shell_NotifyIconW\0" {
                    continue;
                }
                let slot = base.add(first_thunk + n * 8).cast::<AtomicUsize>();
                let mut protection = PAGE_PROTECTION_FLAGS::default();
                VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut protection)?;
                ORIGINAL.store((*slot).load(Ordering::Acquire), Ordering::Release);
                (*slot).store(notify as *const () as usize, Ordering::Release);
                let mut ignored = PAGE_PROTECTION_FLAGS::default();
                VirtualProtect(slot.cast(), 8, protection, &mut ignored)?;
                patched += 1;
            }
        }
        anyhow::ensure!(patched == 1, "expected one owned import, got {patched}");
        Ok(())
    }
}

/// # Safety
/// Windows invokes this only for the thread-scoped hook installed by tray-control.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn tray_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0
            && (*(lp.0 as *const CWPSTRUCT)).message
                == RegisterWindowMessageW(w!("AnyRemote.TrayProbe.Install"))
        {
            let result = INSTALLED.get_or_init(|| install().map_err(|e| e.to_string()));
            log(
                serde_json::json!({"kind":"installed","ok":result.is_ok(),"error":result.as_ref().err()}),
            );
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
