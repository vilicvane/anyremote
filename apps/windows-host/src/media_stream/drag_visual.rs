//! A press-scoped visual-only WGC source. Losing it never retires the application stream.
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

pub(super) struct DragVisual {
    pub spec: DragVisualSpec,
    capture: Option<Capture>,
    frame: Option<Frame>,
    origin: [i32; 2],
}

impl DragVisual {
    pub fn open(spec: DragVisualSpec, device: Arc<Device>, wake: (u32, u32)) -> Self {
        let mut visual = Self {
            spec,
            capture: None,
            frame: None,
            origin: [0, 0],
        };
        if spec.bounds().is_some() {
            match Capture::start_with_device(
                device,
                Target::Window(spec.hwnd()),
                Options::default(),
                move || native::wake_thread(wake.0, wake.1),
            ) {
                Ok(capture) => visual.capture = Some(capture),
                Err(error) => crate::diagnostic!("drag visual capture unavailable: {error}"),
            }
        }
        visual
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
        let Some(capture) = &mut self.capture else {
            return false;
        };
        let Some(rect) = self.spec.bounds() else {
            return self.retire();
        };
        let incoming = match capture.try_frame() {
            Ok(frame) => frame,
            Err(error) => {
                if !capture.is_closed() {
                    crate::diagnostic!("retiring drag visual capture: {error}");
                }
                return self.retire();
            }
        };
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

    fn retire(&mut self) -> bool {
        self.capture = None;
        self.frame.take().is_some()
    }

    pub fn pixels(&self) -> Option<(&Frame, [i32; 2])> {
        Some((self.frame.as_ref()?, self.origin))
    }

    /// An encode can finish after the native drag finishes but before the
    /// capture's closed notification or next scene command reaches this worker.
    pub fn live_at(&self, origin: [i32; 2], size: [u32; 2]) -> bool {
        self.capture.as_ref().is_some_and(|c| !c.is_closed())
            && self
                .spec
                .bounds()
                .is_some_and(|r| [r.left, r.top] == origin && matches_extent(r, size))
    }
}

fn matches_extent(rect: RECT, size: [u32; 2]) -> bool {
    i64::from(rect.right) - i64::from(rect.left) == i64::from(size[0])
        && i64::from(rect.bottom) - i64::from(rect.top) == i64::from(size[1])
}
