//! Each root, video child and owned popup share one GUI-thread context. Nested
//! User32 callbacks can dispatch to a different mapping before returning.
use super::{
    FrameGesture, MappedView, Picture, cursor::RemoteCursor, fullscreen::DesktopMode, popup,
};
use crate::native_ime;
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
};
use windows::Win32::{
    Foundation::HWND,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

#[derive(Default)]
pub(crate) struct NativeState {
    pub(super) id: u64,
    pub(super) feedback: RefCell<super::feedback::Feedback>,
    pub(super) cancelled_feedback_contact: Cell<u64>,
    pub(super) primary: Cell<HWND>,
    pub(super) mapped_only: Cell<bool>,
    pub(super) desktop: Cell<DesktopMode>,
    pub(super) resume_minimized: Cell<bool>,
    pub(super) presented: RefCell<Option<Picture>>,
    pub(super) mapped_view: Cell<Option<MappedView>>,
    pub(super) frame: Cell<Option<anyremote_session::WindowFrame>>,
    pub(super) preserve_outer_on_first_frame: Cell<bool>,
    pub(super) restored_from_hint: Cell<bool>,
    pub(super) skip_layout_persist: Cell<bool>,
    pub(super) window_mode: Cell<Option<anyremote_session::WindowMode>>,
    pub(super) applying_mode: Cell<bool>,
    pub(super) releasing_capture: Cell<bool>,
    pub(super) exact_video_resize: Cell<bool>,
    pub(super) surface_empty: Cell<bool>,
    pub(super) modal_depth: Cell<u32>,
    pub(super) remote_resize: Cell<Option<super::resize::RemoteResize>>,
    pub(super) resize_anchor: Cell<Option<super::resize::ResizeAnchor>>,
    pub(super) swallow_sys_space_up: Cell<bool>,
    pub(super) swallowed_win_keys: RefCell<Vec<u16>>,
    pub(super) forwarded_down_keys: RefCell<Vec<u16>>,
    pub(crate) last_click: Cell<Option<[i32; 2]>>,
    pub(super) chorded_press: Cell<bool>,
    pub(super) non_drag_chord: Cell<bool>,
    pub(super) next_press: Cell<u64>,
    pub(super) contact: Cell<u64>,
    pub(super) left_press: Cell<Option<(u64, [i32; 2])>>,
    pub(super) frame_gesture: Cell<Option<FrameGesture>>,
    pub(super) last_frame_click: Cell<Option<super::frame::NativeFrameClick>>,
    pub(super) popup: popup::State,
    pub(super) remote_cursor: RefCell<RemoteCursor>,
    pub(super) iconic_thumbnail: Cell<bool>,
    pub(super) thumbnail_clip: Cell<Option<[i32; 4]>>,
    pub(super) drag_passthrough: Cell<bool>,
    pub(super) capture_carrier: Cell<bool>,
    pub(super) transient_popup: Cell<bool>,
    pub(super) transient_popup_anchor: Cell<Option<crate::embedded::PopupAnchor>>,
    pub(super) floating_overlay: Cell<bool>,
    pub(super) floating_frameless: Cell<bool>,
    pub(super) alpha_composed: Cell<bool>,
    pub(super) no_activate_overlay: Cell<bool>,
    pub(super) app_fullscreen: Cell<Option<super::fullscreen::AppFullscreen>>,
    pub ime: native_ime::SurfaceState,
}

impl NativeState {
    pub(super) fn is_app_fullscreen(&self) -> bool {
        self.app_fullscreen.get().is_some()
    }

    pub(super) fn is_resizable_layout_window(&self) -> bool {
        self.frame
            .get()
            .is_none_or(|f| f.can_resize && f.can_maximize)
    }
}

thread_local! {
    static CURRENT: RefCell<Rc<NativeState>> = RefCell::new(Rc::default());
    static WINDOWS: RefCell<BTreeMap<usize, Weak<NativeState>>> = const { RefCell::new(BTreeMap::new()) };
    static DPI: RefCell<Weak<Dpi>> = const { RefCell::new(Weak::new()) };
}

pub(crate) fn current() -> Rc<NativeState> {
    CURRENT.with_borrow(Rc::clone)
}

impl NativeState {
    pub fn new(mapped_only: bool) -> Rc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Rc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            mapped_only: Cell::new(mapped_only),
            surface_empty: Cell::new(true),
            ..Self::default()
        })
    }

    pub fn enter(self: &Rc<Self>) -> Scope {
        Scope(CURRENT.replace(self.clone()))
    }
}

pub(crate) struct Scope(Rc<NativeState>);
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set(self.0.clone());
    }
}

pub(super) fn registered(hwnd: HWND) -> Option<Rc<NativeState>> {
    WINDOWS.with_borrow(|windows| windows.get(&(hwnd.0 as usize)).and_then(Weak::upgrade))
}

pub(crate) fn enter_window(hwnd: HWND) -> Scope {
    registered(hwnd).unwrap_or_else(current).enter()
}

pub(super) fn dispatch_scope(hwnd: HWND, msg: u32) -> Scope {
    // CreateWindowEx dispatches synchronously inside the creating viewer's scope.
    if msg == WM_NCCREATE {
        WINDOWS
            .with_borrow_mut(|windows| windows.insert(hwnd.0 as usize, Rc::downgrade(&current())));
    }
    let scope = enter_window(hwnd);
    if msg == WM_NCDESTROY {
        WINDOWS.with_borrow_mut(|windows| windows.remove(&(hwnd.0 as usize)));
    }
    scope
}

pub(super) struct Dpi(DPI_AWARENESS_CONTEXT);
impl Dpi {
    pub fn acquire() -> Result<Rc<Self>> {
        if let Some(dpi) = DPI.with_borrow(Weak::upgrade) {
            return Ok(dpi);
        }
        // SAFETY: this lease restores this same GUI thread after its final HWND.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(
            !previous.0.is_null(),
            "cannot enter per-monitor DPI context"
        );
        let dpi = Rc::new(Self(previous));
        DPI.set(Rc::downgrade(&dpi));
        Ok(dpi)
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        // SAFETY: Rc confines this final drop to the original GUI thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

static CLASS_USERS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

pub(super) struct Classes;
impl Classes {
    pub fn acquire(parent: &WNDCLASSW, surface: &WNDCLASSW) -> Result<Self> {
        let mut count = CLASS_USERS.lock().expect("viewer class registry poisoned");
        if *count == 0 {
            // SAFETY: the procedures and names are static and local to this process.
            unsafe {
                ensure!(RegisterClassW(parent) != 0, "cannot register viewer class");
                if RegisterClassW(surface) == 0 {
                    let error = windows::core::Error::from_thread();
                    let _ = UnregisterClassW(parent.lpszClassName, None);
                    return Err(error.into());
                }
            }
        }
        *count += 1;
        Ok(Self)
    }
}
impl Drop for Classes {
    fn drop(&mut self) {
        let mut count = CLASS_USERS.lock().expect("viewer class registry poisoned");
        *count -= 1;
        if *count == 0 {
            // SAFETY: every viewer destroys its children, popup and root before
            // releasing this lease. Registration is serialized with this teardown.
            unsafe {
                let _ = UnregisterClassW(windows::core::w!("AnyRemoteDebugVideoSurface"), None);
                let _ = UnregisterClassW(windows::core::w!("AnyRemoteDebugViewer"), None);
            }
        }
    }
}
