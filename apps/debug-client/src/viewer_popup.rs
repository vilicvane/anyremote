//! One owned, nonactivating HWND displays just the parts of a remote window
//! family that extend outside the mapped client. Keyboard/IME focus and mouse
//! capture remain with the primary video surface.
use super::{client_extent, point};
use crate::viewport::{Crop, Popup};
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

#[derive(Default)]
pub(super) struct State {
    window: Cell<HWND>,
    scene: RefCell<Option<Rc<Scene>>>,
}
impl State {
    pub(super) fn is_surface(&self, hwnd: HWND) -> bool {
        self.window.get() == hwnd && self.scene.borrow().is_some()
    }

    pub(super) fn hwnd(&self) -> HWND {
        self.window.get()
    }

    fn scene(&self) -> Option<Rc<Scene>> {
        self.scene.borrow().clone()
    }
}
struct Scene {
    primary: HWND,
    root: Crop,
    popup: Popup,
    region_extent: Cell<Option<[u32; 2]>>,
    position: Cell<Option<[i32; 4]>>,
}

pub(super) fn window(owner: HWND) -> Result<HWND> {
    let _scope = super::enter_window(owner);
    if !super::current().popup.window.get().0.is_null() {
        return Ok(super::current().popup.window.get());
    }
    // SAFETY: hidden, borderless DirectComposition-ready popup owned and
    // destroyed by this viewer thread. The class is registered for the
    // lifetime of the primary surface.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            w!("AnyRemoteDebugVideoSurface"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(owner),
            None,
            None,
            None,
        )?
    };
    super::current().popup.window.set(hwnd);
    super::transient_dismiss::sync_owned_popup(owner, hwnd);
    Ok(hwnd)
}

pub(super) fn clear() {
    super::current().popup.scene.replace(None);
    if !super::current().popup.window.get().0.is_null() {
        // SAFETY: we keep the owned HWND and its swapchain for reuse.
        unsafe {
            let _ = ShowWindow(super::current().popup.window.get(), SW_HIDE);
        }
    }
}

pub(super) fn destroy() {
    clear();
    let hwnd = super::current().popup.window.get();
    if !hwnd.0.is_null() {
        // SAFETY: only our viewer thread can create and destroy this HWND.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        super::current().popup.window.set(HWND::default());
    }
}

pub(super) fn update(owner: HWND, primary: HWND, root: Crop, popup: Option<Popup>) -> Result<()> {
    let Some(popup) = popup else {
        if super::current().popup.scene.borrow().is_some() {
            clear();
        }
        return Ok(());
    };
    let same = super::current()
        .popup
        .scene
        .borrow()
        .as_ref()
        .is_some_and(|s| s.root == root && s.popup == popup);
    if !same {
        super::current().popup.scene.replace(Some(Rc::new(Scene {
            primary,
            root,
            popup,
            region_extent: Cell::new(None),
            position: Cell::new(None),
        })));
    }
    if !same
        || super::current()
            .popup
            .scene
            .borrow()
            .as_ref()
            .is_some_and(|s| s.position.get().is_none())
    {
        reposition(owner)?;
    }
    Ok(())
}

pub(super) fn reposition(owner: HWND) -> Result<()> {
    // Do not hold a TLS borrow across User32 calls that dispatch messages.
    let Some(scene) = super::current().popup.scene() else {
        return Ok(());
    };
    let hwnd = super::current().popup.window.get();
    if let Err(error) = place(&scene, owner, hwnd) {
        scene.position.set(None);
        // SAFETY: a stale shape must not receive input while placement fails.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return Err(error);
    }
    Ok(())
}

fn place(scene: &Scene, owner: HWND, hwnd: HWND) -> Result<()> {
    let extent = client_extent(scene.primary)?;
    let [l, t, r, b] = scene.popup.bounds(scene.root, extent);
    // SAFETY: all handles are live on the current GUI thread; this window is
    // never topmost and repositioning must not activate it or change z order.
    unsafe {
        if !IsWindowVisible(owner).as_bool() || IsIconic(owner).as_bool() || r <= l || b <= t {
            scene.position.set(None);
            if IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return Ok(());
        }
        if scene.region_extent.get() != Some(extent) {
            set_region(hwnd, scene.popup.region(scene.root, extent))?;
            scene.region_extent.set(Some(extent));
        }
        let mut origin = POINT { x: l, y: t };
        ensure!(
            ClientToScreen(scene.primary, &mut origin).as_bool(),
            "cannot position mapped popup"
        );
        let target = [origin.x, origin.y, r - l, b - t];
        if scene.position.get() != Some(target) {
            SetWindowPos(
                hwnd,
                None,
                target[0],
                target[1],
                target[2],
                target[3],
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            )?;
            scene.position.set(Some(target));
        }
    }
    Ok(())
}

struct Region(HRGN);
impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: only locally owned, untransferred GDI objects are dropped.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}
fn set_region(hwnd: HWND, rectangles: impl Iterator<Item = [i32; 4]>) -> Result<()> {
    // SAFETY: on success User32 takes ownership of the final region. Temporary
    // regions are deleted on every path. Coordinates are local physical pixels.
    unsafe {
        let union = Region(CreateRectRgn(0, 0, 0, 0));
        ensure!(!union.0.is_invalid(), "cannot create mapped popup region");
        for [l, t, r, b] in rectangles {
            let part = Region(CreateRectRgn(l, t, r, b));
            ensure!(
                !part.0.is_invalid()
                    && CombineRgn(Some(union.0), Some(union.0), Some(part.0), RGN_OR).0 != 0,
                "cannot compose mapped popup region"
            );
        }
        ensure!(
            SetWindowRgn(hwnd, Some(union.0), true) != 0,
            "cannot set mapped popup region"
        );
        std::mem::forget(union);
    }
    Ok(())
}

pub(super) fn image_point(local: [i32; 2], root: Crop, extent: [u32; 2]) -> Option<[i32; 2]> {
    super::current()
        .popup
        .scene
        .borrow()
        .as_ref()
        .filter(|s| s.root == root && s.position.get().is_some())?
        .popup
        .point(local, root, extent)
}

pub(super) fn press_origin(
    mut press: crate::drag::PressOrigin,
    root: Crop,
) -> Option<crate::drag::PressOrigin> {
    let scene = super::current().popup.scene()?;
    if scene.root != root || scene.position.get().is_none() {
        return None;
    }
    let [left, top, right, bottom] = scene.popup.bounds(root, press.extent);
    press.local = [
        press.local[0].checked_sub(left)?,
        press.local[1].checked_sub(top)?,
    ];
    press.extent = [
        u32::try_from(right.checked_sub(left)?).ok()?,
        u32::try_from(bottom.checked_sub(top)?).ok()?,
    ];
    press.pixels = scene.popup.crop.size;
    (scene.popup.crop.point(press.local, press.extent) == Some(press.image)).then_some(press)
}

pub(super) fn caret(rect: [i32; 4], root: Crop, extent: [u32; 2]) -> Option<[i32; 4]> {
    super::current()
        .popup
        .scene
        .borrow()
        .as_ref()
        .filter(|s| s.root == root && s.position.get().is_some())?
        .popup
        .caret(rect, root, extent)
}

pub(super) fn message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    if hwnd != super::current().popup.window.get() {
        return None;
    }
    // SAFETY: forward only the mouse messages of this owned popup to the
    // primary surface; there is no raw-pointer payload or cross-thread call.
    unsafe {
        Some(match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP
            | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN
            | WM_XBUTTONUP => {
                let Some(scene) = super::current().popup.scene() else {
                    return Some(LRESULT(0));
                };
                let l = if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
                    l
                } else {
                    let [x, y] = point(l);
                    let mut pt = POINT { x, y };
                    if !ClientToScreen(hwnd, &mut pt).as_bool()
                        || !ScreenToClient(scene.primary, &mut pt).as_bool()
                    {
                        return Some(LRESULT(0));
                    }
                    let (Ok(x), Ok(y)) = (i16::try_from(pt.x), i16::try_from(pt.y)) else {
                        return Some(LRESULT(0));
                    };
                    LPARAM((u32::from(x as u16) | (u32::from(y as u16) << 16)) as i32 as isize)
                };
                if matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                ) && let Ok(owner) = GetWindow(hwnd, GW_OWNER)
                    && GetForegroundWindow() != owner
                {
                    let _ = SetForegroundWindow(owner);
                }
                SendMessageW(scene.primary, msg, Some(w), Some(l))
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        })
    }
}
