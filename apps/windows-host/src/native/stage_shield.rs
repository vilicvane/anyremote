//! Inert 1x1 physical-pixel shields isolating blank or locally occluded client
//! drag coordinates from unmapped remote windows and the desktop shell.
//!
//! Two thread-owned popups cover both endpoints (`cursor` and `target`) of a
//! single movement step without overlapping any adjacent mapped destination.
//! Neither popup registers an OLE drop target or accepts activation, so system
//! data drags report `DROPEFFECT_NONE` over blank space while tab tear-outs
//! complete cleanly at the released screen pixel.

use super::PhysicalPixels;
use anyhow::{Result, ensure};
use anyremote_windows_control::{ScreenPoint, TrackedWindow, WindowId, WindowTracker};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, w},
};

const CLASS_NAME: PCWSTR = w!("AnyRemoteStageShield");

unsafe extern "system" fn shield_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        // SAFETY: forward unhandled messages to the standard window procedure.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn ensure_class() -> Result<HINSTANCE> {
    static REGISTERED: OnceLock<std::result::Result<usize, String>> = OnceLock::new();
    let result = REGISTERED.get_or_init(|| {
        // SAFETY: borrow the current executable module handle without incrementing refcount.
        let module = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
        let hinstance = HINSTANCE(module.0);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(shield_wnd_proc),
            hInstance: hinstance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        // SAFETY: class points to a live initialized WNDCLASSEXW with a static class name.
        let atom = unsafe { RegisterClassExW(&class) };
        if atom == 0 {
            return Err(windows::core::Error::from_thread().to_string());
        }
        Ok(hinstance.0 as usize)
    });

    match result {
        Ok(raw) => Ok(HINSTANCE(*raw as *mut _)),
        Err(message) => anyhow::bail!("register stage shield class: {message}"),
    }
}

struct Slot {
    hwnd: HWND,
    tracked: TrackedWindow,
    shown_at: Option<ScreenPoint>,
}

impl Slot {
    fn create(tracker: &WindowTracker, point: ScreenPoint) -> Result<Self> {
        let hinstance = ensure_class()?;
        // SAFETY: create an unowned 1x1 layered tool popup on the current UI thread's desktop.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TOPMOST,
                CLASS_NAME,
                w!(""),
                WS_POPUP,
                point.x,
                point.y,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };
        // Alpha 1 is visually imperceptible on a single pixel while keeping
        // kernel WindowFromPoint hit-testing solid (alpha 0 passes hits through).
        // SAFETY: configure layered opacity on the newly created HWND.
        if let Err(error) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA) } {
            // SAFETY: destroy the partially initialized owned HWND before returning.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(error.into());
        }
        match tracker.track(hwnd) {
            Ok(tracked) => Ok(Self {
                hwnd,
                tracked,
                shown_at: None,
            }),
            Err(error) => {
                // SAFETY: destroy the untracked owned HWND on failure.
                let _ = unsafe { DestroyWindow(hwnd) };
                Err(error.into())
            }
        }
    }

    fn show_at(&mut self, point: ScreenPoint) -> Result<()> {
        self.tracked.validate()?;
        // SAFETY: reposition and reveal the 1x1 shield without changing focus or activation.
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                point.x,
                point.y,
                1,
                1,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )?;
        }
        self.shown_at = Some(point);
        Ok(())
    }

    fn hide(&mut self) {
        if self.shown_at.take().is_some() {
            // SAFETY: hide the owned popup without triggering focus transfer.
            let _ = unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW
                        | SWP_NOACTIVATE
                        | SWP_NOMOVE
                        | SWP_NOSIZE
                        | SWP_NOZORDER
                        | SWP_NOOWNERZORDER,
                )
            };
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Slot uniquely owns this thread-affine popup HWND.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

#[derive(Default)]
pub(crate) struct StageShield {
    slots: [Option<Slot>; 2],
    retiring_until: Option<Instant>,
}

impl StageShield {
    pub(crate) fn tracked_ids(&self) -> [Option<WindowId>; 2] {
        [
            self.slots[0]
                .as_ref()
                .filter(|s| s.shown_at.is_some())
                .map(|s| s.tracked.id()),
            self.slots[1]
                .as_ref()
                .filter(|s| s.shown_at.is_some())
                .map(|s| s.tracked.id()),
        ]
    }

    #[cfg(test)]
    pub(crate) fn owns(&self, window: &TrackedWindow) -> bool {
        self.tracked_ids().contains(&Some(window.id()))
    }

    pub(crate) fn hide(&mut self) {
        self.retiring_until = None;
        for slot in self.slots.iter_mut().flatten() {
            slot.hide();
        }
    }

    /// Keep the 1x1 blank-space shield in place until the drag source thread
    /// processes its queued button-up and releases capture (or 150 ms elapses).
    pub(crate) fn retire_after_release(&mut self, endpoint: ScreenPoint) {
        self.finish_blank_move(endpoint);
        if self.slots.iter().flatten().any(|s| s.shown_at.is_some()) {
            self.retiring_until = Some(Instant::now() + Duration::from_millis(150));
            self.poll_retire();
        }
    }

    pub(crate) fn retire_deadline(&self) -> Option<Instant> {
        self.retiring_until
    }

    pub(crate) fn poll_retire(&mut self) {
        let Some(deadline) = self.retiring_until else {
            return;
        };
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: read-only check of whether the foreground queue still holds mouse capture.
        let capture_ended =
            unsafe { GetGUIThreadInfo(0, &mut gui).is_ok() && gui.hwndCapture.is_invalid() };
        if capture_ended || Instant::now() >= deadline {
            self.hide();
        }
    }

    /// Cover `target` for a blank-space drag step while keeping `cursor`
    /// covered if a previous step already placed a shield there.
    pub(crate) fn prepare_blank(
        &mut self,
        tracker: &WindowTracker,
        cursor: Option<ScreenPoint>,
        target: ScreenPoint,
    ) -> Result<TrackedWindow> {
        self.retiring_until = None;
        let _pixels = PhysicalPixels::new()?;
        let native = POINT {
            x: target.x,
            y: target.y,
        };

        for index in 0..2 {
            let reusable = self.slots[index].as_ref().is_some_and(|slot| {
                slot.shown_at == Some(target)
                    && slot.tracked.validate().is_ok()
                    // SAFETY: read-only physical desktop hit query.
                    && unsafe { GetAncestor(WindowFromPoint(native), GA_ROOT) } == slot.hwnd
            });
            if reusable {
                let other = 1 - index;
                if (cursor.is_none()
                    || self.slots[other].as_ref().and_then(|s| s.shown_at) != cursor)
                    && let Some(slot) = &mut self.slots[other]
                {
                    slot.hide();
                }
                return Ok(self.slots[index].as_ref().unwrap().tracked.clone());
            }
        }

        let pick = usize::from(
            cursor.is_some() && self.slots[0].as_ref().and_then(|s| s.shown_at) == cursor,
        );
        let other = 1 - pick;
        if (cursor.is_none() || self.slots[other].as_ref().and_then(|s| s.shown_at) != cursor)
            && let Some(slot) = &mut self.slots[other]
        {
            slot.hide();
        }

        let needs_create = self.slots[pick]
            .as_ref()
            .is_none_or(|slot| slot.tracked.validate().is_err());
        if needs_create {
            self.slots[pick] = None;
            self.slots[pick] = Some(Slot::create(tracker, target)?);
        }

        let slot = self.slots[pick].as_mut().expect("initialized shield slot");
        slot.show_at(target)?;
        // SAFETY: verify physical hit-test coverage at the exact target pixel.
        let hit_root = unsafe { GetAncestor(WindowFromPoint(native), GA_ROOT) };
        ensure!(
            hit_root == slot.hwnd,
            "stage shield did not cover target pixel"
        );
        Ok(slot.tracked.clone())
    }

    /// Retire any previous-pixel shield after a blank-space move has landed.
    pub(crate) fn finish_blank_move(&mut self, landed: ScreenPoint) {
        for slot in self.slots.iter_mut().flatten() {
            if slot.shown_at != Some(landed) {
                slot.hide();
            }
        }
    }

    /// Expose `target` on a mapped window while preserving a shield at `cursor`
    /// when transitioning back from blank space (`cursor != Some(target)`).
    pub(crate) fn prepare_mapped(&mut self, cursor: Option<ScreenPoint>, target: ScreenPoint) {
        self.retiring_until = None;
        for slot in self.slots.iter_mut().flatten() {
            if slot.shown_at.is_some()
                && (cursor.is_none() || slot.shown_at != cursor || slot.shown_at == Some(target))
            {
                slot.hide();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::native_test_desktop;

    #[test]
    fn stage_shield_isolates_exact_pixels_across_blank_and_mapped_transitions() {
        native_test_desktop::run(|| {
            let _pixels = PhysicalPixels::new().unwrap();
            // SAFETY: create a visible background fixture on this private test desktop.
            let unmapped = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("BUTTON"),
                    w!("unmapped background"),
                    WS_POPUP | WS_VISIBLE,
                    100,
                    100,
                    200,
                    200,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let tracker = WindowTracker::new().unwrap();
            let unmapped_tracked = tracker.track(unmapped).unwrap();
            let mut shield = StageShield::default();

            let hit_root = |x, y| {
                // SAFETY: read-only physical hit query on this test desktop.
                unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }
            };
            assert_eq!(hit_root(140, 140), unmapped);

            let p1 = ScreenPoint { x: 140, y: 140 };
            let s1 = shield.prepare_blank(&tracker, None, p1).unwrap();
            assert!(shield.owns(&s1));
            assert!(!shield.owns(&unmapped_tracked));
            assert_eq!(hit_root(140, 140), s1.hwnd());
            assert_eq!(hit_root(141, 140), unmapped);
            assert_eq!(hit_root(140, 141), unmapped);

            // Disjoint blank-to-blank step keeps p1 covered while covering p2.
            let p2 = ScreenPoint { x: 180, y: 180 };
            let s2 = shield.prepare_blank(&tracker, Some(p1), p2).unwrap();
            assert!(shield.owns(&s2));
            assert_ne!(s1.id(), s2.id());
            assert_eq!(hit_root(140, 140), s1.hwnd());
            assert_eq!(hit_root(180, 180), s2.hwnd());

            shield.finish_blank_move(p2);
            assert_eq!(hit_root(140, 140), unmapped);
            assert_eq!(hit_root(180, 180), s2.hwnd());

            // Transitioning from p2 onto a mapped pixel p3 keeps p2 covered until move finishes.
            let p3 = ScreenPoint { x: 190, y: 190 };
            shield.prepare_mapped(Some(p2), p3);
            assert_eq!(hit_root(180, 180), s2.hwnd());
            assert_eq!(hit_root(190, 190), unmapped);

            // Same-pixel mapped transition uncovers immediately.
            shield.prepare_mapped(Some(p2), p2);
            assert_eq!(hit_root(180, 180), unmapped);

            // Directory discovery never lists StageShield as an ordinary window.
            let _ = shield.prepare_blank(&tracker, None, p1).unwrap();
            let snapshot = tracker.discover().unwrap();
            let discovered =
                crate::native::desktop_windows::roots(&tracker, &snapshot, |_| false).unwrap();
            assert!(!discovered.contains(&s1.id().value()));
            assert!(!discovered.contains(&s2.id().value()));

            shield.hide();
            assert_eq!(hit_root(140, 140), unmapped);

            drop(shield);
            // SAFETY: destroy the test-owned background fixture HWND.
            unsafe { DestroyWindow(unmapped).unwrap() };
        });
    }
}
