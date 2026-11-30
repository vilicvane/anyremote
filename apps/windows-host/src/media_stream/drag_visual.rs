//! A press-scoped visual-only WGC source. Losing it never retires the application stream.
mod plane;
mod process;
pub(crate) use process::feedback_worker;
mod worker;
use crate::{media_ipc::DragVisualSpec, native};
use anyremote_windows_capture::{Capture, Frame, Options, Target};
use anyremote_windows_graphics::Device;
use std::sync::Arc;
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    },
};
pub(crate) use worker::VisualWorker;

pub(super) struct DragVisual {
    subscription: worker::Subscription,
    frame: Option<Frame>,
    origin: [i32; 2],
    ended: std::cell::Cell<bool>,
}

impl DragVisual {
    pub fn open(spec: DragVisualSpec, worker: &VisualWorker) -> Self {
        Self {
            subscription: worker.subscribe(spec),
            frame: None,
            origin: [0, 0],
            ended: Default::default(),
        }
    }

    pub fn spec(&self) -> DragVisualSpec {
        self.subscription.binding.spec
    }
}

impl DragVisualSpec {
    fn hwnd(self) -> HWND {
        HWND(self.hwnd as usize as *mut _)
    }

    fn bounds(self) -> Option<RECT> {
        let hwnd = self.hwnd();
        let mut pid = 0;
        let mut class = [0u16; 64];
        let mut rect = RECT::default();
        // SAFETY: these queries write into local buffers on the physical-pixel worker thread.
        unsafe {
            if GetWindowThreadProcessId(hwnd, Some(&mut pid)) != self.thread_id
                || pid != self.pid
                || !IsWindowVisible(hwnd).as_bool()
            {
                return None;
            }
            let n = GetClassNameW(hwnd, &mut class) as usize;
            if !class[..n]
                .iter()
                .copied()
                .eq("DragVisualWindow".encode_utf16())
            {
                return None;
            }
            GetWindowRect(hwnd, &mut rect).ok()?;
        }
        Some(rect)
    }
}

impl DragVisual {
    pub fn poll(&mut self) -> bool {
        let binding = &self.subscription.binding;
        let Some(rect) = self.spec().bounds().filter(|_| !binding.closed()) else {
            self.subscription.revoke();
            return self.frame.take().is_some();
        };
        let incoming = binding.take_frame();
        let origin = [rect.left, rect.top];
        let dirty = incoming.is_some() || origin != self.origin;
        if let Some(frame) = incoming {
            self.frame = Some(frame);
        }
        self.origin = origin;
        if self
            .frame
            .as_ref()
            .is_some_and(|f| !matches_extent(rect, f.size()))
        {
            self.frame = None;
            return true;
        }
        dirty && self.frame.is_some()
    }

    pub fn take_feedback(&self) -> Option<anyremote_session::drag_feedback::Packet> {
        let binding = &self.subscription.binding;
        let spec = binding.spec;
        let attachment = spec.detached?;
        if binding.closed() || spec.bounds().is_none() {
            return (!self.ended.replace(true))
                .then(|| anyremote_session::drag_feedback::Packet::end(attachment, spec.press));
        }
        if self.ended.get() {
            return None;
        }
        binding.detached.lock().unwrap().take()
    }

    pub fn pixels(&self) -> Option<(&Frame, [i32; 2], DragVisualSpec)> {
        Some((self.frame.as_ref()?, self.origin, self.spec()))
    }

    /// An encode can finish after the native drag finishes but before the
    /// capture's closed notification or next scene command reaches this worker.
    pub fn live_at(&self, origin: [i32; 2], size: [u32; 2]) -> bool {
        !self.subscription.binding.closed()
            && self
                .spec()
                .bounds()
                .is_some_and(|r| [r.left, r.top] == origin && matches_extent(r, size))
    }
}

fn matches_extent(rect: RECT, size: [u32; 2]) -> bool {
    i64::from(rect.right) - i64::from(rect.left) == i64::from(size[0])
        && i64::from(rect.bottom) - i64::from(rect.top) == i64::from(size[1])
}
