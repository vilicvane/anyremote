//! Each native HWND owns its HICON and Explorer progress on the viewer STA.
//! Remote updates carry a connection-qualified window identity.
use super::windows::Icon;
use anyremote_session::{TaskbarProgress, TaskbarState, WindowAsset, WindowAssetKind};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass,
                TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TBPFLAG,
                TaskbarList,
            },
            WindowsAndMessaging::{
                FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GA_ROOTOWNER, GetAncestor,
                GetForegroundWindow, IsWindowVisible, RegisterWindowMessageW, WM_NCDESTROY,
            },
        },
    },
    core::{Error, Result, w},
};

const SUBCLASS: usize = 0x4156;
thread_local! {
    static MAPPED: RefCell<BTreeMap<isize,Rc<Mapped>>> = const { RefCell::new(BTreeMap::new()) };
}

struct Mapped {
    hwnd: HWND,
    created_message: u32,
    key: RefCell<Option<String>>,
    fallback: Rc<Icon>,
    icon: RefCell<Option<Rc<Icon>>>,
    taskbar: RefCell<Option<ITaskbarList3>>,
    progress: Cell<Option<TaskbarProgress>>,
}

fn progress_value(progress: Option<TaskbarProgress>) -> (TBPFLAG, Option<(u64, u64)>) {
    let Some(progress) = progress else {
        return (TBPF_NOPROGRESS, None);
    };
    let state = match progress.state {
        TaskbarState::None => return (TBPF_NOPROGRESS, None),
        TaskbarState::Indeterminate => return (TBPF_INDETERMINATE, None),
        TaskbarState::Normal => TBPF_NORMAL,
        TaskbarState::Paused => TBPF_PAUSED,
        TaskbarState::Error => TBPF_ERROR,
    };
    match progress.value {
        Some(value) if value.total > 0 && value.completed <= value.total => {
            (state, Some((value.completed, value.total)))
        }
        _ => (TBPF_NOPROGRESS, None),
    }
}

impl Mapped {
    fn set_icon(&self, icon: Option<Rc<Icon>>) {
        let new_icon = icon.as_ref().unwrap_or(&self.fallback).clone();
        // Both prior handles stay owned until both WM_SETICON calls return.
        new_icon.set_on(self.hwnd);
        self.icon.replace(icon);
    }

    fn update_progress(&self) -> Result<()> {
        let Some(taskbar) = self.taskbar.borrow().clone() else {
            return Ok(());
        };
        let (state, fraction) = progress_value(self.progress.get());
        // SAFETY: Explorer announced this button. The HWND and COM interface
        // belong to this viewer STA. The original u64 fraction is preserved.
        unsafe {
            if let Some((done, total)) = fraction {
                taskbar.SetProgressValue(self.hwnd, done, total)?;
            }
            taskbar.SetProgressState(self.hwnd, state)
        }
    }

    fn button_created(&self) -> Result<()> {
        self.taskbar.take();
        // SAFETY: this is the owning STA responding to TaskbarButtonCreated.
        let taskbar: ITaskbarList3 = unsafe {
            let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
            list.HrInit()?;
            list
        };
        self.taskbar.replace(Some(taskbar));
        self.update_progress()
    }
}

pub(super) fn bind(hwnd: HWND, key: Option<&str>) -> Result<()> {
    let existing = MAPPED.with_borrow(|windows| windows.get(&(hwnd.0 as isize)).cloned());
    let mapped = if let Some(mapped) = existing {
        if mapped.key.borrow().as_deref() == key {
            return Ok(());
        }
        mapped
    } else {
        // SAFETY: identity is installed on the viewer thread before its first show.
        let created_message = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
        if created_message == 0 {
            return Err(Error::from_thread());
        }
        let mapped = Rc::new(Mapped {
            hwnd,
            created_message,
            key: Default::default(),
            icon: Default::default(),
            fallback: Rc::new(Icon::from_image(
                &crate::icons::mapped(&crate::icons::fallback()).expect("embedded fallback icon"),
            )?),
            taskbar: Default::default(),
            progress: Cell::new(None),
        });
        // SAFETY: the subclass uses thread-local ownership and no raw Rust pointer.
        if !unsafe { SetWindowSubclass(hwnd, Some(proc), SUBCLASS, 0) }.as_bool() {
            return Err(Error::new(
                E_FAIL,
                "Cannot observe the mapped taskbar button",
            ));
        }
        MAPPED.with_borrow_mut(|windows| windows.insert(hwnd.0 as isize, mapped.clone()));
        mapped
    };
    mapped.key.replace(key.map(str::to_owned));
    mapped.set_icon(None);
    mapped.progress.set(None);
    mapped.update_progress()
}

fn bound(key: &str) -> Option<Rc<Mapped>> {
    MAPPED.with_borrow(|windows| {
        windows
            .values()
            .find(|m| m.key.borrow().as_deref() == Some(key))
            .cloned()
    })
}

pub(super) fn attention(key: &str) {
    let Some(mapped) = bound(key) else {
        return;
    };
    // SAFETY: mapped belongs to this STA and remains registered through WM_NCDESTROY.
    // The source event carries no duration. Use one native pulse at the system
    // cadence. Its return value is the previous activation state.
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground != mapped.hwnd
            && GetAncestor(foreground, GA_ROOTOWNER) != mapped.hwnd
            && IsWindowVisible(mapped.hwnd).as_bool()
        {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd: mapped.hwnd,
                dwFlags: FLASHW_TRAY,
                uCount: 1,
                dwTimeout: 0,
            });
        }
    }
}

pub(super) fn apply(key: &str, asset: &WindowAsset) -> Result<()> {
    let Some(mapped) = bound(key) else {
        return Ok(());
    };
    match asset {
        WindowAsset::Icon(bitmap) => {
            let source = tauri::image::Image::new(&bitmap.rgba, bitmap.width, bitmap.height);
            let image = crate::icons::mapped(&source).ok_or_else(|| {
                Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "Invalid remote icon",
                )
            })?;
            mapped.set_icon(Some(Rc::new(Icon::from_image(&image)?)));
        }
        WindowAsset::Unavailable(WindowAssetKind::Icon) => mapped.set_icon(None),
        WindowAsset::TaskbarProgress(progress) => {
            mapped.progress.set(Some(*progress));
            mapped.update_progress()?;
        }
        WindowAsset::Unavailable(WindowAssetKind::TaskbarProgress) => {
            mapped.progress.set(None);
            mapped.update_progress()?;
        }
        _ => {}
    }
    Ok(())
}

unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let current = MAPPED.with_borrow(|windows| windows.get(&(hwnd.0 as isize)).cloned());
    if let Some(mapped) = &current {
        if msg == mapped.created_message
            && let Err(error) = mapped.button_created()
        {
            diagnostic!("Cannot restore mapped taskbar progress: {error}");
        } else if msg == WM_NCDESTROY {
            // SAFETY: remove this subclass before the HWND can be reused.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(proc), id);
            }
            MAPPED.with_borrow_mut(|windows| windows.remove(&(hwnd.0 as isize)));
        }
    }
    // SAFETY: forward original arguments. The local Rc retains both HICONs
    // until all remaining window procedures finish WM_NCDESTROY.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{TaskbarValue, WindowBitmap};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, ICON_BIG, SendMessageW, WM_GETICON, WS_POPUP,
    };

    #[test]
    fn progress_preserves_exact_fraction_and_clears_unknown_values() {
        let progress = |state, value| Some(TaskbarProgress { state, value });
        assert_eq!(
            progress_value(progress(
                TaskbarState::Paused,
                Some(TaskbarValue {
                    completed: 4,
                    total: u64::MAX
                })
            )),
            (TBPF_PAUSED, Some((4, u64::MAX)))
        );
        assert_eq!(
            progress_value(progress(TaskbarState::Error, None)),
            (TBPF_NOPROGRESS, None)
        );
        assert_eq!(
            progress_value(progress(TaskbarState::Indeterminate, None)),
            (TBPF_INDETERMINATE, None)
        );
        assert_eq!(progress_value(None), (TBPF_NOPROGRESS, None));
    }

    #[test]
    fn hidden_viewer_rebind_discards_previous_window_assets_and_restores_its_icon() {
        let make = || {
            // SAFETY: create a private hidden HWND, without registering a taskbar button.
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!("asset fixture"),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap()
        };
        let hwnd = make();
        let second = make();
        let icon = || {
            // SAFETY: synchronous read of the test's own HWND on this thread.
            unsafe { SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None) }
        };
        bind(hwnd, Some("w-1-5-2")).unwrap();
        let fallback = icon();
        bind(second, Some("w-1-5-3")).unwrap();
        // SAFETY: this other hidden HWND belongs to the same test thread.
        let second_icon =
            || unsafe { SendMessageW(second, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None) };
        let second_fallback = second_icon();
        let asset = WindowAsset::Icon(WindowBitmap {
            width: 2,
            height: 2,
            rgba: [5, 10, 20, 255].repeat(4),
        });
        apply("w-1-5-2", &asset).unwrap();
        assert_ne!(icon(), fallback);
        assert_eq!(second_icon(), second_fallback);
        apply("w-1-5-3", &asset).unwrap();
        let second_real = second_icon();
        assert_ne!(second_real, second_fallback);
        let progress = TaskbarProgress {
            state: TaskbarState::Indeterminate,
            value: None,
        };
        apply("w-1-5-3", &WindowAsset::TaskbarProgress(progress)).unwrap();
        MAPPED.with_borrow(|m| {
            assert_eq!(m[&(second.0 as isize)].progress.get(), Some(progress));
            assert_eq!(m[&(hwnd.0 as isize)].progress.get(), None);
        });
        bind(hwnd, Some("w-1-6-2")).unwrap();
        assert_eq!(icon(), fallback);
        apply("w-1-5-2", &asset).unwrap();
        assert_eq!(icon(), fallback);
        apply("w-1-6-2", &asset).unwrap();
        assert_ne!(icon(), fallback);
        apply("w-1-6-2", &WindowAsset::Unavailable(WindowAssetKind::Icon)).unwrap();
        assert_eq!(icon(), fallback);
        bind(hwnd, None).unwrap();
        apply("w-1-6-2", &asset).unwrap();
        assert_eq!(icon(), fallback);
        // SAFETY: this hidden HWND is still live and belongs to this thread.
        unsafe { DestroyWindow(hwnd) }.unwrap();
        assert_eq!(second_icon(), second_real);
        apply("w-1-5-3", &WindowAsset::Unavailable(WindowAssetKind::Icon)).unwrap();
        assert_eq!(second_icon(), second_fallback);
        // SAFETY: this test owns the remaining hidden HWND.
        unsafe { DestroyWindow(second) }.unwrap();
        assert!(MAPPED.with_borrow(|m| m.is_empty()));
    }
}
