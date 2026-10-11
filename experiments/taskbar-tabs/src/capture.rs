//! Controlled fixture interception only. Hooks stay pinned until process exit.
use crate::{bitmap, log};
use std::{
    ffi::c_void,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::HBITMAP,
        System::{Com::*, LibraryLoader::*, Memory::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HRESULT, Interface, PCWSTR, s, w},
};

type Pair = unsafe extern "system" fn(*mut c_void, HWND, HWND) -> HRESULT;
type Single = unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT;
type Active = unsafe extern "system" fn(*mut c_void, HWND, HWND, u32) -> HRESULT;
type Thumb = unsafe extern "system" fn(HWND, HBITMAP, u32) -> HRESULT;
type Peek = unsafe extern "system" fn(HWND, HBITMAP, *const POINT, u32) -> HRESULT;
static REGISTER: AtomicUsize = AtomicUsize::new(0);
static UNREGISTER: AtomicUsize = AtomicUsize::new(0);
static ORDER: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static THUMB: AtomicUsize = AtomicUsize::new(0);
static PEEK: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

unsafe fn title(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}
unsafe extern "system" fn register(this: *mut c_void, tab: HWND, parent: HWND) -> HRESULT {
    unsafe {
        let f: Pair = std::mem::transmute(REGISTER.load(Ordering::Acquire));
        let hr = f(this, tab, parent);
        log(
            serde_json::json!({"kind":"register","tab":tab.0 as usize,"parent":parent.0 as usize,"title":title(tab),"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn unregister(this: *mut c_void, tab: HWND) -> HRESULT {
    unsafe {
        let f: Single = std::mem::transmute(UNREGISTER.load(Ordering::Acquire));
        let hr = f(this, tab);
        log(serde_json::json!({"kind":"unregister","tab":tab.0 as usize,"hr":hr.0}));
        hr
    }
}
unsafe extern "system" fn order(this: *mut c_void, tab: HWND, before: HWND) -> HRESULT {
    unsafe {
        let f: Pair = std::mem::transmute(ORDER.load(Ordering::Acquire));
        let hr = f(this, tab, before);
        log(
            serde_json::json!({"kind":"order","tab":tab.0 as usize,"before":before.0 as usize,"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn active(
    this: *mut c_void,
    tab: HWND,
    parent: HWND,
    flags: u32,
) -> HRESULT {
    unsafe {
        let f: Active = std::mem::transmute(ACTIVE.load(Ordering::Acquire));
        let hr = f(this, tab, parent, flags);
        log(
            serde_json::json!({"kind":"active","tab":tab.0 as usize,"parent":parent.0 as usize,"flags":flags,"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn thumbnail(tab: HWND, bmp: HBITMAP, flags: u32) -> HRESULT {
    unsafe {
        let image = bitmap::copy(bmp);
        let f: Thumb = std::mem::transmute(THUMB.load(Ordering::Acquire));
        let hr = f(tab, bmp, flags);
        log(
            serde_json::json!({"kind":"thumbnail","tab":tab.0 as usize,"title":title(tab),"flags":flags,"image":image.as_ref().ok(),"error":image.as_ref().err().map(ToString::to_string),"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn peek(
    tab: HWND,
    bmp: HBITMAP,
    point: *const POINT,
    flags: u32,
) -> HRESULT {
    unsafe {
        let image = bitmap::copy(bmp);
        let offset = point.as_ref().map(|p| [p.x, p.y]);
        let f: Peek = std::mem::transmute(PEEK.load(Ordering::Acquire));
        let hr = f(tab, bmp, point, flags);
        log(
            serde_json::json!({"kind":"peek","tab":tab.0 as usize,"title":title(tab),"flags":flags,"offset":offset,"image":image.as_ref().ok(),"error":image.as_ref().err().map(ToString::to_string),"hr":hr.0}),
        );
        hr
    }
}
unsafe fn replace(slot: *const usize, new: usize, saved: &AtomicUsize) -> anyhow::Result<()> {
    unsafe {
        let mut old = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), PAGE_READWRITE, &mut old)?;
        let a = &*slot.cast::<AtomicUsize>();
        saved.store(a.load(Ordering::Acquire), Ordering::Release);
        a.store(new, Ordering::Release);
        let mut ignored = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), old, &mut ignored)?;
        Ok(())
    }
}
// PE32+ import lookup stays inside the already mapped, trusted fixture image.
unsafe fn patch_import(
    address: usize,
    replacement: usize,
    saved: &AtomicUsize,
) -> anyhow::Result<()> {
    unsafe {
        let base = GetModuleHandleW(None)?.0 as *const u8;
        let read32 = |at: usize| std::ptr::read_unaligned(base.add(at).cast::<u32>()) as usize;
        let nt = read32(0x3c);
        anyhow::ensure!(
            std::ptr::read_unaligned(base.add(nt + 24).cast::<u16>()) == 0x20b,
            "x64 fixture only"
        );
        let mut desc = read32(nt + 24 + 112 + 8);
        anyhow::ensure!(desc != 0, "missing imports");
        while read32(desc + 12) != 0 {
            let mut slot = base.add(read32(desc + 16)).cast::<usize>();
            while *slot != 0 {
                if *slot == address {
                    return replace(slot, replacement, saved);
                }
                slot = slot.add(1);
            }
            desc += 20;
        }
        anyhow::bail!("fixture import not found")
    }
}
unsafe fn install() -> anyhow::Result<()> {
    unsafe {
        anyhow::ensure!(
            std::env::current_exe()?
                .file_name()
                .is_some_and(|n| n == "tabs-fixture.exe"),
            "owned fixture only"
        );
        let mut own = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(tabs_hook as *const u16),
            &mut own,
        )?;
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let v = taskbar.vtable();
        replace(
            std::ptr::addr_of!(v.RegisterTab).cast(),
            register as *const () as usize,
            &REGISTER,
        )?;
        replace(
            std::ptr::addr_of!(v.UnregisterTab).cast(),
            unregister as *const () as usize,
            &UNREGISTER,
        )?;
        replace(
            std::ptr::addr_of!(v.SetTabOrder).cast(),
            order as *const () as usize,
            &ORDER,
        )?;
        replace(
            std::ptr::addr_of!(v.SetTabActive).cast(),
            active as *const () as usize,
            &ACTIVE,
        )?;
        let dwm = GetModuleHandleW(w!("dwmapi.dll"))?;
        let thumb = GetProcAddress(dwm, s!("DwmSetIconicThumbnail"))
            .ok_or_else(|| anyhow::anyhow!("thumbnail export"))?;
        let live = GetProcAddress(dwm, s!("DwmSetIconicLivePreviewBitmap"))
            .ok_or_else(|| anyhow::anyhow!("peek export"))?;
        patch_import(thumb as usize, thumbnail as *const () as usize, &THUMB)?;
        patch_import(live as usize, peek as *const () as usize, &PEEK)?;
        Ok(())
    }
}

/// # Safety
/// Windows hook ABI; install only on our fixture thread. The DLL cannot unload afterward.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn tabs_hook(code: i32, word: WPARAM, long: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let m = &*(long.0 as *const CWPSTRUCT);
            if m.message == RegisterWindowMessageW(w!("AnyRemote.TabsProbe.Install")) {
                let result = INSTALLED.get_or_init(|| install().map_err(|e| e.to_string()));
                log(
                    serde_json::json!({"kind":"installed","ok":result.is_ok(),"error":result.as_ref().err()}),
                );
            }
        }
        CallNextHookEx(None, code, word, long)
    }
}
