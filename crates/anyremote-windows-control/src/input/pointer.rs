//! Native Windows synthetic multi-touch (`PT_TOUCH`) and stylus/pen (`PT_PEN`)
//! input injection via `CreateSyntheticPointerDevice` /
//! `InjectSyntheticPointerInput`.
//!
//! Windows requires every `PT_TOUCH` frame submitted to
//! `InjectSyntheticPointerInput` to contain **all** currently active touch
//! contacts atomically. [`SyntheticPointers`] owns the synthetic device
//! handles, tracks live contacts, synthesizes missing state transitions so
//! minor coalescing never causes `ERROR_INVALID_PARAMETER`, and guarantees a
//! clean `POINTER_FLAG_UP | POINTER_FLAG_CANCELED` release on `release_all` or
//! `Drop`.

use crate::{Error, ScreenPoint, input::DpiScope};
use std::collections::BTreeMap;
use windows::Win32::{
    Foundation::{POINT, RECT},
    UI::{
        Controls::{
            CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
            POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
        },
        Input::Pointer::{
            InjectSyntheticPointerInput, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN,
            POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_NONE, POINTER_FLAG_UP,
            POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
        },
        WindowsAndMessaging::{
            PEN_FLAG_BARREL, PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE,
            PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y, POINTER_INPUT_TYPE, PT_PEN,
            PT_TOUCH, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_PRESSURE,
        },
    },
};

/// Maximum simultaneous touch contacts supported by one synthetic touch device.
pub const MAX_TOUCH_CONTACTS: usize = 10;

/// Allowed Windows pen state flag bits (`PEN_FLAG_BARREL | INVERTED | ERASER`).
pub const ALLOWED_PEN_FLAGS: u32 = PEN_FLAG_BARREL | PEN_FLAG_INVERTED | PEN_FLAG_ERASER;

/// Target synthetic pointer device class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticPointerDevice {
    /// Direct multi-touch digitizer (`PT_TOUCH`).
    Touch,
    /// Stylus / pen digitizer (`PT_PEN`).
    Pen,
}

/// Lifecycle transition of one contact within a pointer frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerContactPhase {
    /// Pen hovering in range above the digitizer without surface contact.
    Hover,
    /// Contact just touched down on the surface.
    Down,
    /// Contact moved or updated properties while remaining in contact.
    Update,
    /// Contact lifted cleanly off the surface.
    Up,
    /// Contact cancelled (focus loss, palm rejection, capture loss, or cleanup).
    Cancel,
}

/// One validated contact sample in physical screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerContactInput {
    /// Stable contact identifier assigned by the source digitizer.
    pub id: u32,
    /// Lifecycle transition for this contact in the current frame.
    pub phase: PointerContactPhase,
    /// Physical screen pixel coordinates under Per-Monitor-V2 DPI awareness.
    pub screen: ScreenPoint,
    /// Optional touch contact rectangle `[width, height]` in physical pixels.
    pub contact_size: Option<[u32; 2]>,
    /// Optional normalized contact pressure (`0..=1024`).
    pub pressure: Option<u32>,
    /// Optional pen tilt `[tilt_x, tilt_y]` in degrees (`-90..=90`).
    pub tilt: Option<[i32; 2]>,
    /// Optional pen barrel rotation in degrees (`0..=359`).
    pub rotation: Option<u32>,
    /// Bitmask of `PEN_FLAG_*` bits (`BARREL | INVERTED | ERASER`).
    pub pen_flags: u32,
}

#[derive(Clone, Copy, Debug)]
struct ActiveContact {
    screen: ScreenPoint,
    contact_size: Option<[u32; 2]>,
    pressure: Option<u32>,
    tilt: Option<[i32; 2]>,
    rotation: Option<u32>,
    pen_flags: u32,
    in_contact: bool,
}

struct OwnedSyntheticDevice(HSYNTHETICPOINTERDEVICE);

impl OwnedSyntheticDevice {
    fn create(kind: POINTER_INPUT_TYPE, max_count: u32) -> Result<Self, Error> {
        // SAFETY: user32 allocates an isolated synthetic pointer device handle
        // for this process; Drop destroys it via DestroySyntheticPointerDevice.
        let handle =
            unsafe { CreateSyntheticPointerDevice(kind, max_count, POINTER_FEEDBACK_DEFAULT) }
                .map_err(|_| Error::InputRejected)?;
        Ok(Self(handle))
    }

    fn inject(&self, records: &[POINTER_TYPE_INFO]) -> Result<(), Error> {
        if records.is_empty() {
            return Ok(());
        }
        // SAFETY: `self.0` is a live handle owned by `Self` and `records` is a
        // valid slice of initialized `POINTER_TYPE_INFO` structures matching its type.
        unsafe { InjectSyntheticPointerInput(self.0, records) }.map_err(|_| Error::InputRejected)
    }
}

impl Drop for OwnedSyntheticDevice {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is owned exclusively by this struct and not reused.
            unsafe {
                DestroySyntheticPointerDevice(self.0);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct SyntheticPointers {
    touch_device: Option<OwnedSyntheticDevice>,
    pen_device: Option<OwnedSyntheticDevice>,
    active_touch: BTreeMap<u32, ActiveContact>,
    active_pen: Option<(u32, ActiveContact)>,
}

impl SyntheticPointers {
    pub(super) fn has_active_contacts(&self) -> bool {
        !self.active_touch.is_empty() || self.active_pen.is_some()
    }

    pub(super) fn inject(
        &mut self,
        device: SyntheticPointerDevice,
        contacts: &[PointerContactInput],
    ) -> Result<(), Error> {
        if contacts.is_empty() {
            return Ok(());
        }
        let _dpi = DpiScope::new()?;
        match device {
            SyntheticPointerDevice::Touch => self.inject_touch(contacts),
            SyntheticPointerDevice::Pen => self.inject_pen(contacts),
        }
    }

    fn inject_touch(&mut self, contacts: &[PointerContactInput]) -> Result<(), Error> {
        let mut frame: BTreeMap<u32, (ActiveContact, POINTER_FLAGS)> = BTreeMap::new();
        // Start with every currently active touch contact carrying UPDATE so
        // Windows receives the full simultaneous contact set atomically.
        for (&id, &active) in &self.active_touch {
            frame.insert(
                id,
                (
                    active,
                    POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                ),
            );
        }

        let mut changed = false;
        let mut removals = Vec::new();
        let mut next_active = self.active_touch.clone();

        for sample in contacts {
            let currently_active = self.active_touch.contains_key(&sample.id);
            let record = ActiveContact {
                screen: sample.screen,
                contact_size: sample.contact_size,
                pressure: sample.pressure,
                tilt: None,
                rotation: None,
                pen_flags: 0,
                in_contact: true,
            };
            match sample.phase {
                PointerContactPhase::Hover => {
                    // Touchscreens have no hover contact state; ignore safely.
                }
                PointerContactPhase::Down => {
                    if !currently_active && next_active.len() >= MAX_TOUCH_CONTACTS {
                        continue;
                    }
                    let flags = if currently_active {
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    } else {
                        POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    };
                    frame.insert(sample.id, (record, flags));
                    next_active.insert(sample.id, record);
                    changed = true;
                }
                PointerContactPhase::Update => {
                    if !currently_active && next_active.len() >= MAX_TOUCH_CONTACTS {
                        continue;
                    }
                    let flags = if currently_active {
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    } else {
                        POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    };
                    frame.insert(sample.id, (record, flags));
                    next_active.insert(sample.id, record);
                    changed = true;
                }
                PointerContactPhase::Up => {
                    if currently_active {
                        frame.insert(sample.id, (record, POINTER_FLAG_UP));
                        removals.push(sample.id);
                        changed = true;
                    }
                }
                PointerContactPhase::Cancel => {
                    if currently_active {
                        frame.insert(sample.id, (record, POINTER_FLAG_UP | POINTER_FLAG_CANCELED));
                        removals.push(sample.id);
                        changed = true;
                    }
                }
            }
        }

        if !changed || frame.is_empty() {
            return Ok(());
        }

        if self.touch_device.is_none() {
            self.touch_device = Some(OwnedSyntheticDevice::create(
                PT_TOUCH,
                MAX_TOUCH_CONTACTS as u32,
            )?);
        }

        let records: Vec<POINTER_TYPE_INFO> = frame
            .iter()
            .map(|(&id, &(contact, flags))| build_touch_info(id, contact, flags))
            .collect();

        let result = self
            .touch_device
            .as_ref()
            .expect("touch device initialized")
            .inject(&records);

        for id in removals {
            next_active.remove(&id);
        }
        if result.is_ok() {
            self.active_touch = next_active;
        }
        result
    }

    fn inject_pen(&mut self, contacts: &[PointerContactInput]) -> Result<(), Error> {
        let Some(sample) = contacts.last().copied() else {
            return Ok(());
        };
        let prev = self.active_pen;
        let same_id = prev.is_some_and(|(id, _)| id == sample.id);
        let was_in_contact = same_id && prev.is_some_and(|(_, c)| c.in_contact);

        let contact = ActiveContact {
            screen: sample.screen,
            contact_size: None,
            pressure: sample.pressure,
            tilt: sample.tilt,
            rotation: sample.rotation,
            pen_flags: sample.pen_flags & ALLOWED_PEN_FLAGS,
            in_contact: matches!(
                sample.phase,
                PointerContactPhase::Down | PointerContactPhase::Update
            ),
        };

        let (flags, next_state) = match sample.phase {
            PointerContactPhase::Hover => {
                if was_in_contact {
                    (
                        POINTER_FLAG_UP | POINTER_FLAG_INRANGE,
                        Some((sample.id, contact)),
                    )
                } else {
                    (
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE,
                        Some((sample.id, contact)),
                    )
                }
            }
            PointerContactPhase::Down => {
                let f = if was_in_contact {
                    POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                } else {
                    POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                };
                (f, Some((sample.id, contact)))
            }
            PointerContactPhase::Update => {
                let f = if was_in_contact {
                    POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                } else {
                    POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                };
                (f, Some((sample.id, contact)))
            }
            PointerContactPhase::Up => {
                if was_in_contact {
                    (POINTER_FLAG_UP, None)
                } else if same_id {
                    // Leaving hover range cleanly.
                    (POINTER_FLAG_UPDATE, None)
                } else {
                    return Ok(());
                }
            }
            PointerContactPhase::Cancel => {
                if was_in_contact {
                    (POINTER_FLAG_UP | POINTER_FLAG_CANCELED, None)
                } else if same_id {
                    (POINTER_FLAG_UPDATE | POINTER_FLAG_CANCELED, None)
                } else {
                    return Ok(());
                }
            }
        };

        if self.pen_device.is_none() {
            self.pen_device = Some(OwnedSyntheticDevice::create(PT_PEN, 1)?);
        }

        // If pen ID switched while a previous pen contact was active, cancel
        // the old contact first so Windows never rejects the new pen ID.
        if let Some((old_id, old_contact)) = prev
            && old_id != sample.id
        {
            let cancel_flags = if old_contact.in_contact {
                POINTER_FLAG_UP | POINTER_FLAG_CANCELED
            } else {
                POINTER_FLAG_UPDATE
            };
            let cancel = [build_pen_info(old_id, old_contact, cancel_flags)];
            let _ = self
                .pen_device
                .as_ref()
                .expect("pen device initialized")
                .inject(&cancel);
            self.active_pen = None;
        }

        let record = [build_pen_info(sample.id, contact, flags)];
        let result = self
            .pen_device
            .as_ref()
            .expect("pen device initialized")
            .inject(&record);
        if result.is_ok() {
            self.active_pen = next_state;
        }
        result
    }

    pub(super) fn release_all(&mut self) -> Result<(), Error> {
        let mut first_error = None;
        if !self.active_touch.is_empty() {
            let _dpi = DpiScope::new().ok();
            let records: Vec<POINTER_TYPE_INFO> = self
                .active_touch
                .iter()
                .map(|(&id, &contact)| {
                    build_touch_info(id, contact, POINTER_FLAG_UP | POINTER_FLAG_CANCELED)
                })
                .collect();
            if let Some(device) = &self.touch_device
                && let Err(error) = device.inject(&records)
            {
                first_error.get_or_insert(error);
            }
            self.active_touch.clear();
        }
        if let Some((id, contact)) = self.active_pen.take() {
            let _dpi = DpiScope::new().ok();
            let flags = if contact.in_contact {
                POINTER_FLAG_UP | POINTER_FLAG_CANCELED
            } else {
                POINTER_FLAG_UPDATE
            };
            let record = [build_pen_info(id, contact, flags)];
            if let Some(device) = &self.pen_device
                && let Err(error) = device.inject(&record)
            {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for SyntheticPointers {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

fn build_touch_info(id: u32, contact: ActiveContact, flags: POINTER_FLAGS) -> POINTER_TYPE_INFO {
    let mut touch_mask = 0u32;
    let mut rc_contact = RECT::default();
    if let Some([w, h]) = contact.contact_size {
        let w = w.clamp(2, 512) as i32;
        let h = h.clamp(2, 512) as i32;
        let left = contact.screen.x.saturating_sub(w / 2);
        let top = contact.screen.y.saturating_sub(h / 2);
        rc_contact = RECT {
            left,
            top,
            right: left.saturating_add(w),
            bottom: top.saturating_add(h),
        };
        touch_mask |= TOUCH_MASK_CONTACTAREA;
    }
    let pressure = contact.pressure.map(|p| p.min(1024)).unwrap_or(0);
    if contact.pressure.is_some() {
        touch_mask |= TOUCH_MASK_PRESSURE;
    }

    let touch_info = POINTER_TOUCH_INFO {
        pointerInfo: POINTER_INFO {
            pointerType: PT_TOUCH,
            pointerId: id,
            pointerFlags: flags,
            ptPixelLocation: POINT {
                x: contact.screen.x,
                y: contact.screen.y,
            },
            ..Default::default()
        },
        touchFlags: 0,
        touchMask: touch_mask,
        rcContact: rc_contact,
        rcContactRaw: rc_contact,
        orientation: 0,
        pressure,
    };
    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 {
            touchInfo: touch_info,
        },
    }
}

fn build_pen_info(id: u32, contact: ActiveContact, flags: POINTER_FLAGS) -> POINTER_TYPE_INFO {
    let mut pen_mask = 0u32;
    let pressure = contact.pressure.map(|p| p.min(1024)).unwrap_or(0);
    if contact.pressure.is_some() {
        pen_mask |= PEN_MASK_PRESSURE;
    }
    let (tilt_x, tilt_y) = if let Some([tx, ty]) = contact.tilt {
        pen_mask |= PEN_MASK_TILT_X | PEN_MASK_TILT_Y;
        (tx.clamp(-90, 90), ty.clamp(-90, 90))
    } else {
        (0, 0)
    };
    let rotation = if let Some(rot) = contact.rotation {
        pen_mask |= PEN_MASK_ROTATION;
        rot % 360
    } else {
        0
    };

    let pen_info = POINTER_PEN_INFO {
        pointerInfo: POINTER_INFO {
            pointerType: PT_PEN,
            pointerId: id,
            pointerFlags: if flags == POINTER_FLAG_NONE {
                POINTER_FLAG_UPDATE
            } else {
                flags
            },
            ptPixelLocation: POINT {
                x: contact.screen.x,
                y: contact.screen.y,
            },
            ..Default::default()
        },
        penFlags: contact.pen_flags & ALLOWED_PEN_FLAGS,
        penMask: pen_mask,
        pressure,
        rotation,
        tiltX: tilt_x,
        tiltY: tilt_y,
    };
    POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 { penInfo: pen_info },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, WPARAM},
            UI::{
                Input::Pointer::{GetPointerInfo, GetPointerPenInfo},
                WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                    GetWindowRect, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
                    SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow, TranslateMessage,
                    WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE, WNDCLASSW, WS_EX_TOPMOST,
                    WS_POPUP, WS_VISIBLE,
                },
            },
        },
        core::w,
    };

    #[derive(Debug)]
    struct ReceivedPointer {
        msg: u32,
        kind: POINTER_INPUT_TYPE,
        point: POINT,
        pen_pressure: Option<u32>,
    }

    thread_local! {
        static RECEIVED: RefCell<Vec<ReceivedPointer>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn test_pointer_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if matches!(msg, WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP) {
            let pid = (wparam.0 & 0xffff) as u32;
            let mut info = POINTER_INFO::default();
            // SAFETY: read-only pointer metadata query for active WM_POINTER message.
            if unsafe { GetPointerInfo(pid, &mut info) }.is_ok() {
                let pen_pressure = if info.pointerType == PT_PEN {
                    let mut pen = POINTER_PEN_INFO::default();
                    // SAFETY: read-only pen info query for confirmed PT_PEN pointer.
                    unsafe { GetPointerPenInfo(pid, &mut pen) }
                        .ok()
                        .map(|()| pen.pressure)
                } else {
                    None
                };
                RECEIVED.with(|log| {
                    log.borrow_mut().push(ReceivedPointer {
                        msg,
                        kind: info.pointerType,
                        point: info.ptPixelLocation,
                        pen_pressure,
                    });
                });
                return LRESULT(0);
            }
        }
        // SAFETY: standard default window procedure.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn pump_for(duration: Duration) {
        let end = Instant::now() + duration;
        while Instant::now() < end {
            // SAFETY: thread-local message pump for test window.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    #[ignore = "live interactive desktop synthetic touch & pen Win32 WM_POINTER delivery test"]
    fn synthetic_touch_and_pen_deliver_real_wm_pointer_to_window() {
        let _dpi = DpiScope::new().expect("PMv2 DPI scope");
        RECEIVED.with(|log| log.borrow_mut().clear());

        // SAFETY: register temporary test class and create topmost visible popup HWND.
        let hwnd = unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(test_pointer_proc),
                lpszClassName: w!("AnyRemoteSyntheticPointerTest"),
                ..Default::default()
            };
            let _ = RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST,
                w!("AnyRemoteSyntheticPointerTest"),
                w!("AnyRemote Pointer Test"),
                WS_POPUP | WS_VISIBLE,
                160,
                160,
                320,
                320,
                None,
                None,
                None,
                None,
            )
            .expect("create pointer test window");
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            hwnd
        };
        pump_for(Duration::from_millis(80));

        let mut rect = RECT::default();
        // SAFETY: query live test window screen bounds.
        unsafe { GetWindowRect(hwnd, &mut rect).unwrap() };
        let cx = (rect.left + rect.right) / 2;
        let cy = (rect.top + rect.bottom) / 2;

        let mut pointers = SyntheticPointers::default();

        // 1. Multi-touch: 2-finger pinch (finger 1 down -> finger 2 down -> move both -> up both).
        pointers
            .inject(
                SyntheticPointerDevice::Touch,
                &[PointerContactInput {
                    id: 1,
                    phase: PointerContactPhase::Down,
                    screen: ScreenPoint { x: cx - 30, y: cy },
                    contact_size: Some([12, 12]),
                    pressure: Some(512),
                    tilt: None,
                    rotation: None,
                    pen_flags: 0,
                }],
            )
            .expect("touch finger 1 down");
        pump_for(Duration::from_millis(25));
        pointers
            .inject(
                SyntheticPointerDevice::Touch,
                &[PointerContactInput {
                    id: 2,
                    phase: PointerContactPhase::Down,
                    screen: ScreenPoint { x: cx + 30, y: cy },
                    contact_size: Some([12, 12]),
                    pressure: Some(512),
                    tilt: None,
                    rotation: None,
                    pen_flags: 0,
                }],
            )
            .expect("touch finger 2 down");
        pump_for(Duration::from_millis(25));
        pointers
            .inject(
                SyntheticPointerDevice::Touch,
                &[
                    PointerContactInput {
                        id: 1,
                        phase: PointerContactPhase::Update,
                        screen: ScreenPoint { x: cx - 50, y: cy },
                        contact_size: Some([12, 12]),
                        pressure: Some(512),
                        tilt: None,
                        rotation: None,
                        pen_flags: 0,
                    },
                    PointerContactInput {
                        id: 2,
                        phase: PointerContactPhase::Update,
                        screen: ScreenPoint { x: cx + 50, y: cy },
                        contact_size: Some([12, 12]),
                        pressure: Some(512),
                        tilt: None,
                        rotation: None,
                        pen_flags: 0,
                    },
                ],
            )
            .expect("touch 2-finger update");
        pump_for(Duration::from_millis(25));
        pointers
            .inject(
                SyntheticPointerDevice::Touch,
                &[
                    PointerContactInput {
                        id: 1,
                        phase: PointerContactPhase::Up,
                        screen: ScreenPoint { x: cx - 50, y: cy },
                        contact_size: Some([12, 12]),
                        pressure: Some(0),
                        tilt: None,
                        rotation: None,
                        pen_flags: 0,
                    },
                    PointerContactInput {
                        id: 2,
                        phase: PointerContactPhase::Up,
                        screen: ScreenPoint { x: cx + 50, y: cy },
                        contact_size: Some([12, 12]),
                        pressure: Some(0),
                        tilt: None,
                        rotation: None,
                        pen_flags: 0,
                    },
                ],
            )
            .expect("touch 2-finger up");
        pump_for(Duration::from_millis(40));
        assert!(!pointers.has_active_contacts());

        // 2. Pen stroke with pressure + tilt.
        pointers
            .inject(
                SyntheticPointerDevice::Pen,
                &[PointerContactInput {
                    id: 10,
                    phase: PointerContactPhase::Down,
                    screen: ScreenPoint { x: cx, y: cy - 20 },
                    contact_size: None,
                    pressure: Some(768),
                    tilt: Some([15, -10]),
                    rotation: Some(45),
                    pen_flags: 0,
                }],
            )
            .expect("pen down");
        pump_for(Duration::from_millis(25));
        pointers
            .inject(
                SyntheticPointerDevice::Pen,
                &[PointerContactInput {
                    id: 10,
                    phase: PointerContactPhase::Update,
                    screen: ScreenPoint {
                        x: cx + 20,
                        y: cy + 20,
                    },
                    contact_size: None,
                    pressure: Some(820),
                    tilt: Some([12, -8]),
                    rotation: Some(45),
                    pen_flags: 0,
                }],
            )
            .expect("pen update");
        pump_for(Duration::from_millis(25));
        pointers
            .inject(
                SyntheticPointerDevice::Pen,
                &[PointerContactInput {
                    id: 10,
                    phase: PointerContactPhase::Up,
                    screen: ScreenPoint {
                        x: cx + 20,
                        y: cy + 20,
                    },
                    contact_size: None,
                    pressure: Some(0),
                    tilt: Some([12, -8]),
                    rotation: Some(45),
                    pen_flags: 0,
                }],
            )
            .expect("pen up");
        pump_for(Duration::from_millis(50));
        assert!(!pointers.has_active_contacts());

        // SAFETY: destroy temporary test window.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        RECEIVED.with(|log| {
            let events = log.borrow();
            let touch_downs = events
                .iter()
                .filter(|e| e.kind == PT_TOUCH && e.msg == WM_POINTERDOWN)
                .count();
            let touch_ups = events
                .iter()
                .filter(|e| e.kind == PT_TOUCH && e.msg == WM_POINTERUP)
                .count();
            let pen_downs = events
                .iter()
                .filter(|e| e.kind == PT_PEN && e.msg == WM_POINTERDOWN)
                .count();
            let pen_pressure_ok = events
                .iter()
                .any(|e| e.kind == PT_PEN && e.pen_pressure.is_some_and(|p| p >= 700));
            let coords_ok = events
                .iter()
                .all(|e| e.point.x >= rect.left && e.point.x <= rect.right && e.point.y >= rect.top && e.point.y <= rect.bottom);
            eprintln!(
                "SYNTHETIC_POINTER_TEST total={} touch_downs={} touch_ups={} pen_downs={} pen_pressure_ok={} coords_ok={}",
                events.len(),
                touch_downs,
                touch_ups,
                pen_downs,
                pen_pressure_ok,
                coords_ok
            );
            assert!(touch_downs >= 2, "expected >=2 PT_TOUCH DOWNs, got {events:?}");
            assert!(touch_ups >= 2, "expected >=2 PT_TOUCH UPs, got {events:?}");
            assert!(pen_downs >= 1, "expected >=1 PT_PEN DOWN, got {events:?}");
            assert!(pen_pressure_ok, "expected PT_PEN pressure >=700, got {events:?}");
            assert!(coords_ok, "expected all pointer coords inside test window, got {events:?}");
        });
    }
}
