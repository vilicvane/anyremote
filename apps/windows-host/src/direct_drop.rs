//! Direct coordinate-aware file delivery into an explicitly authorized open
//! Explorer view (`IShellView` -> `IDropTarget`), without moving the system
//! cursor or running a desktop-wide `DoDragDrop` loop.

use anyhow::{Context, Result, ensure};
use std::{os::windows::ffi::OsStrExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{HWND, POINTL, RECT},
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree, IDataObject, IServiceProvider,
            },
            Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, OleInitialize, OleUninitialize},
            SystemServices::{MK_CONTROL, MK_LBUTTON},
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                Common::ITEMIDLIST, ILFindLastID, IShellBrowser, IShellView, IShellWindows,
                IWebBrowserApp, SHCreateDataObject, SHParseDisplayName, SID_STopLevelBrowser,
                ShellWindows,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClassNameW, GetWindowRect, IsWindow, IsWindowVisible,
            },
        },
    },
    core::{Interface, PCWSTR},
};

struct OleApartment;
impl OleApartment {
    fn init() -> Result<Self> {
        // SAFETY: dedicated STA worker thread owns this balanced OleInitialize/OleUninitialize pair.
        unsafe { OleInitialize(None) }?;
        Ok(Self)
    }
}
impl Drop for OleApartment {
    fn drop(&mut self) {
        // SAFETY: paired with one successful OleInitialize on this thread.
        unsafe { OleUninitialize() };
    }
}

struct OwnedPidl(*mut ITEMIDLIST);
impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: SHParseDisplayName allocates with the COM task allocator.
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

fn parse_pidl(path: &std::path::Path) -> Result<OwnedPidl> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: wide is NUL-terminated; pidl ownership transfers to OwnedPidl on success.
    unsafe {
        SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None)?;
    }
    ensure!(!pidl.is_null(), "SHParseDisplayName returned null PIDL");
    Ok(OwnedPidl(pidl))
}

fn build_shell_data_object(paths: &[PathBuf]) -> Result<IDataObject> {
    ensure!(!paths.is_empty(), "empty drop path list");
    let parent = paths[0]
        .parent()
        .context("staged drop item lacks parent directory")?;
    for path in paths {
        ensure!(
            path.parent() == Some(parent),
            "staged drop items must share one staging directory"
        );
    }

    let parent_pidl = parse_pidl(parent)?;
    let mut item_pidls = Vec::with_capacity(paths.len());
    let mut child_ptrs: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
    for path in paths {
        let full = parse_pidl(path)?;
        // SAFETY: full.0 is a valid non-null PIDL kept alive in item_pidls throughout SHCreateDataObject.
        let last = unsafe { ILFindLastID(full.0) };
        ensure!(!last.is_null(), "cannot extract child PIDL");
        child_ptrs.push(last.cast_const());
        item_pidls.push(full);
    }

    // SAFETY: parent_pidl and every borrowed child PIDL in child_ptrs remain valid across the call.
    let data_obj: IDataObject =
        unsafe { SHCreateDataObject(Some(parent_pidl.0.cast_const()), Some(&child_ptrs), None) }?;
    drop(item_pidls);
    Ok(data_obj)
}

fn is_explorer_cabinet(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    // SAFETY: bounded read-only class name query into stack storage.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(class_name.as_str(), "CabinetWClass" | "ExploreWClass")
}

fn find_active_shell_view(root_hwnd: HWND) -> Result<Option<(IShellView, HWND)>> {
    // SAFETY: STA is initialized on this dedicated thread; all COM pointers stay thread-local.
    unsafe {
        if !IsWindow(Some(root_hwnd)).as_bool() || !is_explorer_cabinet(root_hwnd) {
            return Ok(None);
        }
        let all: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let count = all.Count()?;
        for index in 0..count {
            let item = VARIANT::from(index);
            let Ok(dispatch) = all.Item(&item) else {
                continue;
            };
            let Ok(browser_app) = dispatch.cast::<IWebBrowserApp>() else {
                continue;
            };
            let Ok(outer) = browser_app.HWND() else {
                continue;
            };
            if HWND(outer.0 as usize as *mut _) != root_hwnd {
                continue;
            }
            let Ok(services) = browser_app.cast::<IServiceProvider>() else {
                continue;
            };
            let Ok(shell_browser) = services.QueryService::<IShellBrowser>(&SID_STopLevelBrowser)
            else {
                continue;
            };
            let Ok(view) = shell_browser.QueryActiveShellView() else {
                continue;
            };
            let Ok(view_hwnd) = view.GetWindow() else {
                continue;
            };
            if !IsWindowVisible(view_hwnd).as_bool() || GetAncestor(view_hwnd, GA_ROOT) != root_hwnd
            {
                continue;
            }
            return Ok(Some((view, view_hwnd)));
        }
        Ok(None)
    }
}

fn view_still_bound(view: &IShellView, expected_view: HWND, expected_root: HWND) -> bool {
    // SAFETY: read-only HWND identity verification on the live IShellView.
    unsafe {
        view.GetWindow().is_ok_and(|live| {
            live == expected_view
                && IsWindowVisible(live).as_bool()
                && GetAncestor(live, GA_ROOT) == expected_root
        })
    }
}

pub(crate) fn deliver_to_shell_window(
    root_hwnd: HWND,
    screen_point: [i32; 2],
    paths: &[PathBuf],
) -> Result<bool> {
    let _medium = crate::applications::MediumUserImpersonation::enter()?;
    let _ole = OleApartment::init()?;
    let Some((view, view_hwnd)) = find_active_shell_view(root_hwnd)? else {
        return Ok(false);
    };
    let mut view_rect = RECT::default();
    // SAFETY: view_hwnd was just verified visible and owned by root_hwnd.
    unsafe { GetWindowRect(view_hwnd, &mut view_rect)? };
    ensure!(
        view_rect.right > view_rect.left && view_rect.bottom > view_rect.top,
        "Explorer shell view has empty bounds"
    );

    let inside_view = screen_point[0] >= view_rect.left
        && screen_point[0] < view_rect.right
        && screen_point[1] >= view_rect.top
        && screen_point[1] < view_rect.bottom;
    let target_pt = if inside_view {
        POINTL {
            x: screen_point[0],
            y: screen_point[1],
        }
    } else {
        POINTL {
            x: (view_rect.left + view_rect.right) / 2,
            y: (view_rect.top + view_rect.bottom) / 2,
        }
    };

    let data_object = build_shell_data_object(paths)?;
    let drop_target: IDropTarget = view.cast()?;
    let hover_keys = MK_CONTROL | MK_LBUTTON;

    // SAFETY: data_object and drop_target belong to this STA thread; view ownership
    // is re-verified before DragOver and before committing Drop.
    unsafe {
        let mut effect = DROPEFFECT_COPY;
        drop_target.DragEnter(&data_object, hover_keys, target_pt, &mut effect)?;
        let mut accepted = (effect & DROPEFFECT_COPY) != DROPEFFECT_NONE
            && view_still_bound(&view, view_hwnd, root_hwnd);
        if accepted {
            effect = DROPEFFECT_COPY;
            accepted = drop_target
                .DragOver(hover_keys, target_pt, &mut effect)
                .is_ok()
                && (effect & DROPEFFECT_COPY) != DROPEFFECT_NONE
                && view_still_bound(&view, view_hwnd, root_hwnd);
        }
        if !accepted {
            let _ = drop_target.DragLeave();
            return Ok(false);
        }
        effect = DROPEFFECT_COPY;
        drop_target.Drop(&data_object, MK_CONTROL, target_pt, &mut effect)?;
        Ok((effect & DROPEFFECT_COPY) != DROPEFFECT_NONE)
    }
}
