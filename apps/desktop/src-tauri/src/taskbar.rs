//! UI-thread-owned Windows taskbar integration. The Shell sends actual button
//! commands to this HWND; both these commands and renderer actions use Host state.
use crate::{
    host::Host,
    model::{MediaAction, MediaSession, Progress, ProgressState},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tauri::{AppHandle, Manager};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Shell::{
                DefSubclassProc, GetWindowSubclass, ITaskbarList3, RemoveWindowSubclass,
                SetWindowSubclass, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL,
                TBPF_PAUSED, THB_FLAGS, THB_ICON, THB_TOOLTIP, THBF_ENABLED, THBN_CLICKED,
                THUMBBUTTON, TaskbarList,
            },
            WindowsAndMessaging::{
                CreateIcon, DestroyIcon, HICON, RegisterWindowMessageW, WM_COMMAND, WM_NCDESTROY,
            },
        },
    },
    core::{Error, Result, w},
};

const SUBCLASS_ID: usize = 0x4153;
const PREVIOUS: u32 = 0xa101;
const TOGGLE: u32 = 0xa102;
const NEXT: u32 = 0xa103;

pub(super) struct Icon(HICON);
impl Icon {
    pub(super) fn raw(&self) -> HICON {
        self.0
    }
}
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: this is an exclusively owned icon created by CreateIcon.
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

struct Toolbar {
    taskbar: ITaskbarList3,
    created_message: u32,
    ready: Cell<bool>,
    playing: Cell<bool>,
    revision: Cell<u64>,
    icons: Option<[Icon; 4]>,
    app: AppHandle,
    session_id: Option<String>,
    progress: RefCell<Option<Progress>>,
}

impl Toolbar {
    fn buttons(&self) -> Option<[THUMBBUTTON; 3]> {
        let icons = self.icons.as_ref()?;
        let playing = self.playing.get();
        let zh = anyremote_debug_client::ui_locale().is_zh();
        let (prev_tip, toggle_tip, next_tip) = if zh {
            ("上一曲", if playing { "暂停" } else { "播放" }, "下一曲")
        } else {
            ("Previous", if playing { "Pause" } else { "Play" }, "Next")
        };
        Some(
            [
                (PREVIOUS, prev_tip, 0),
                (TOGGLE, toggle_tip, if playing { 2 } else { 1 }),
                (NEXT, next_tip, 3),
            ]
            .map(|(id, tooltip, icon)| {
                let mut button = THUMBBUTTON {
                    dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
                    iId: id,
                    hIcon: icons[icon].0,
                    dwFlags: THBF_ENABLED,
                    ..Default::default()
                };
                for (slot, code) in button.szTip.iter_mut().zip(tooltip.encode_utf16()) {
                    *slot = code;
                }
                button
            }),
        )
    }

    fn attach(&self, hwnd: HWND) -> Result<()> {
        self.ready.set(false);
        // SAFETY: invoked only after TaskbarButtonCreated for this live HWND.
        // Windows copies the supplied icons; this object additionally owns them.
        if let Some(buttons) = self.buttons() {
            // SAFETY: Windows copies the icons and this window owns the toolbar.
            unsafe {
                self.taskbar.ThumbBarAddButtons(hwnd, &buttons)?;
            }
        }
        self.ready.set(true);
        self.apply_progress(hwnd)?;
        diagnostic!(
            "Taskbar ready: media={}, progress={}",
            self.session_id.is_some(),
            self.progress.borrow().is_some()
        );
        Ok(())
    }

    fn update(&self, hwnd: HWND, playing: bool, revision: u64) -> Result<()> {
        if revision < self.revision.get() {
            return Ok(());
        }
        self.revision.set(revision);
        self.playing.set(playing);
        if self.ready.get()
            && let Some(buttons) = self.buttons()
        {
            // SAFETY: this toolbar was added to this HWND and button IDs are stable.
            unsafe {
                self.taskbar.ThumbBarUpdateButtons(hwnd, &buttons)?;
            }
        }
        Ok(())
    }

    fn apply_progress(&self, hwnd: HWND) -> Result<()> {
        let progress = self.progress.borrow().clone();
        // SAFETY: called after TaskbarButtonCreated on the HWND's owning thread.
        // Do not hold a RefCell borrow across a potentially reentrant COM call.
        unsafe {
            let Some(progress) = progress else {
                return self.taskbar.SetProgressState(hwnd, TBPF_NOPROGRESS);
            };
            if matches!(progress.state, ProgressState::Indeterminate) {
                return self.taskbar.SetProgressState(hwnd, TBPF_INDETERMINATE);
            }
            self.taskbar
                .SetProgressValue(hwnd, u64::from(progress.value), 100)?;
            let state = match progress.state {
                ProgressState::Normal => TBPF_NORMAL,
                ProgressState::Paused => TBPF_PAUSED,
                ProgressState::Error => TBPF_ERROR,
                ProgressState::Indeterminate => TBPF_INDETERMINATE,
            };
            self.taskbar.SetProgressState(hwnd, state)
        }
    }
}

/// Install before showing the window, on its owning COM/UI thread.
pub(super) fn install(
    hwnd: HWND,
    app: AppHandle,
    session: Option<&MediaSession>,
    progress: Option<Progress>,
) -> Result<()> {
    // SAFETY: Tauri owns the live HWND and initializes COM on this UI thread.
    unsafe {
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let created_message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if created_message == 0 {
            return Err(Error::from_thread());
        }
        let toolbar = Rc::new(Toolbar {
            taskbar,
            created_message,
            ready: Cell::new(false),
            playing: Cell::new(session.is_some_and(|media| media.playing)),
            revision: Cell::new(0),
            icons: if session.is_some() {
                Some([make_icon(0)?, make_icon(1)?, make_icon(2)?, make_icon(3)?])
            } else {
                None
            },
            app,
            session_id: session.map(|media| media.id.clone()),
            progress: RefCell::new(progress),
        });
        let data = Box::into_raw(Box::new(toolbar));
        if !SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(Error::new(E_FAIL, "Cannot install thumbnail toolbar"));
        }
        Ok(())
    }
}

/// The caller dispatches onto the window's UI thread.
pub(super) fn update(hwnd: HWND, playing: bool, revision: u64) -> Result<()> {
    let mut data = 0;
    // SAFETY: the registered subclass exclusively owns this Box<Rc<Toolbar>>.
    // Clone before a COM call so reentrant destruction cannot invalidate it.
    unsafe {
        if GetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, Some(&mut data)).as_bool() {
            let toolbar = Rc::clone(&*(data as *const Rc<Toolbar>));
            toolbar.update(hwnd, playing, revision)?;
        }
    }
    Ok(())
}

fn media_action(wparam: WPARAM) -> Option<MediaAction> {
    if ((wparam.0 >> 16) & 0xffff) as u32 != THBN_CLICKED {
        return None;
    }
    match (wparam.0 & 0xffff) as u32 {
        PREVIOUS => Some(MediaAction::Previous),
        TOGGLE => Some(MediaAction::Toggle),
        NEXT => Some(MediaAction::Next),
        _ => None,
    }
}

pub(super) fn set_progress(hwnd: HWND, progress: Progress) -> Result<()> {
    let mut data = 0;
    // SAFETY: this subclass's Box<Rc<Toolbar>> is accessed on its UI thread.
    // An independent Rc keeps it alive across reentrant COM calls.
    unsafe {
        if !GetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, Some(&mut data)).as_bool() {
            return Err(Error::new(E_FAIL, "Taskbar window has been closed"));
        }
        let toolbar = Rc::clone(&*(data as *const Rc<Toolbar>));
        let previous = toolbar.progress.replace(Some(progress));
        if toolbar.ready.get()
            && let Err(error) = toolbar.apply_progress(hwnd)
        {
            toolbar.progress.replace(previous);
            let _ = toolbar.apply_progress(hwnd);
            return Err(error);
        }
        Ok(())
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: the subclass owns this box until WM_NCDESTROY. Keep an independent
    // Rc during dispatch, including calls that may synchronously reenter Win32.
    let toolbar = unsafe { Rc::clone(&*(data as *const Rc<Toolbar>)) };
    let result = if message == toolbar.created_message {
        toolbar.attach(hwnd).map_err(|e| e.to_string())
    } else if message == WM_COMMAND
        && let Some(action) = media_action(wparam)
        && let Some(session_id) = &toolbar.session_id
    {
        toolbar
            .app
            .state::<Host>()
            .apply_media_action(&toolbar.app, session_id, action)
    } else {
        Ok(())
    };
    if let Err(error) = result {
        diagnostic!("Thumbnail toolbar failed: {error}");
    }
    if message == WM_NCDESTROY {
        // SAFETY: remove once before releasing the subclass's owning Rc. The local
        // Rc keeps COM interfaces/icons alive until this callback has returned.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID);
            drop(Box::from_raw(data as *mut Rc<Toolbar>));
        }
    }
    // SAFETY: forward the original message unchanged to the remaining chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

pub(super) fn make_icon(kind: u8) -> Result<Icon> {
    // Supply an active-state glyph; Explorer applies disabled/hover treatment.
    // White fill with a dark outline stays legible on light, dark and contrast
    // themes without coupling these Shell assets to the WebView's theme.
    // https://learn.microsoft.com/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbarsetimagelist
    const SIZE: usize = 32;
    let contains = |x: i32, y: i32| {
        let (x, y) = (x / 2, y / 2);
        (3..13).contains(&x)
            && (3..13).contains(&y)
            && match kind {
                0 => x <= 4 || (x >= 6 && (x - 6) >= (y - 7).abs()),
                1 => x <= 12 - (y - 7).abs() && x >= 5,
                2 => (4..7).contains(&x) || (10..13).contains(&x),
                _ => x >= 11 || (x <= 9 && (9 - x) >= (y - 7).abs()),
            }
    };
    let mut pixels = [0u8; SIZE * SIZE * 4];
    let mut mask = [0xffu8; SIZE * SIZE / 8];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let foreground = contains(x as i32, y as i32);
            let outline = !foreground
                && (-1..=1).any(|dy| (-1..=1).any(|dx| contains(x as i32 + dx, y as i32 + dy)));
            if foreground || outline {
                let tone = if foreground { 255 } else { 0 };
                let offset = (y * SIZE + x) * 4;
                pixels[offset..offset + 4].copy_from_slice(&[tone, tone, tone, 255]);
                mask[y * (SIZE / 8) + x / 8] &= !(0x80 >> (x % 8));
            }
        }
    }
    // SAFETY: the buffers contain the full 32x32 AND (1bpp) and XOR (32bpp)
    // images. CreateIcon copies both buffers and returns an owned HICON.
    unsafe { CreateIcon(None, 32, 32, 1, 32, mask.as_ptr(), pixels.as_ptr()).map(Icon) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_thumbnail_notifications_dispatch_media_commands() {
        assert!(media_action(WPARAM(TOGGLE as usize)).is_none());
        assert!(media_action(WPARAM(((THBN_CLICKED as usize) << 16) | 99)).is_none());
        assert!(matches!(
            media_action(WPARAM(((THBN_CLICKED as usize) << 16) | TOGGLE as usize)),
            Some(MediaAction::Toggle)
        ));
    }
}
