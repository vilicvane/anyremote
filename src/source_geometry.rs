//! Native geometry identity and generation barrier, independent from keyboard epochs.
use crate::{remote_wire::SourceGeometry, window_placement};
use anyhow::{Result, ensure};
use windows::Win32::Foundation::HWND;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeGeometry {
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub dpi: u32,
}
impl NativeGeometry {
    pub fn read(hwnd: HWND, pid: u32) -> Result<Self> {
        let value = window_placement::geometry(hwnd, pid)?;
        ensure!(
            !value.minimized,
            "source is minimized; geometry is unavailable"
        );
        let client = [
            value.client.left,
            value.client.top,
            value.client.right,
            value.client.bottom,
        ];
        ensure!(
            client[2] > client[0] && client[3] > client[1] && (48..=768).contains(&value.dpi),
            "invalid native client geometry/DPI"
        );
        Ok(Self {
            window: [
                value.window.left,
                value.window.top,
                value.window.right,
                value.window.bottom,
            ],
            client,
            dpi: value.dpi,
        })
    }
    pub fn width(&self) -> u32 {
        (self.client[2] - self.client[0]) as u32
    }
    pub fn same_surface(&self, other: &Self) -> bool {
        self.dpi == other.dpi
            && self.width() == other.width()
            && self.height() == other.height()
            && self.window[2] - self.window[0] == other.window[2] - other.window[0]
            && self.window[3] - self.window[1] == other.window[3] - other.window[1]
            && self.client[0] - self.window[0] == other.client[0] - other.window[0]
            && self.client[1] - self.window[1] == other.client[1] - other.window[1]
    }
    pub fn height(&self) -> u32 {
        (self.client[3] - self.client[1]) as u32
    }
}
#[derive(Clone, Debug)]
pub struct CaptureGeometry {
    pub native: NativeGeometry,
    pub native_revision: u64,
    pub info: SourceGeometry,
}
impl CaptureGeometry {
    pub fn accepts_surface(
        &self,
        revision: u64,
        native: &NativeGeometry,
        width: u32,
        height: u32,
    ) -> bool {
        self.native_revision == revision
            && self.native.same_surface(native)
            && self.info.physical_width == width
            && self.info.physical_height == height
    }
    pub fn changed(&self, native: &NativeGeometry, revision: u64) -> bool {
        self.native != *native || self.native_revision != revision
    }
    pub fn accepts(
        &self,
        generation: u64,
        revision: u64,
        native: &NativeGeometry,
        width: u32,
        height: u32,
    ) -> bool {
        self.info.generation == generation
            && self.native_revision == revision
            && self.native == *native
            && self.info.physical_width == width
            && self.info.physical_height == height
    }
    pub fn new(
        native: NativeGeometry,
        revision: u64,
        generation: u64,
        previous: Option<&SourceGeometry>,
    ) -> Self {
        let info = SourceGeometry {
            generation,
            physical_width: native.width(),
            physical_height: native.height(),
            actual_dpi: native.dpi,
            applied_viewport_request_generation: previous
                .map_or(0, |v| v.applied_viewport_request_generation),
            requested_client_dpi: previous.map_or(native.dpi, |v| v.requested_client_dpi),
            constrained: previous.is_some_and(|v| v.constrained),
            dpi_mismatch: previous.is_some_and(|v| v.requested_client_dpi != native.dpi),
            pending_frame: true,
            detail: "native geometry changed; waiting for a surface from the new capture session"
                .into(),
        };
        Self {
            native,
            native_revision: revision,
            info,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn native() -> NativeGeometry {
        NativeGeometry {
            window: [0, 0, 656, 440],
            client: [8, 32, 648, 432],
            dpi: 96,
        }
    }
    #[test]
    fn window_relative_capture_survives_translation_not_resize_dpi_or_aba() {
        let g = CaptureGeometry::new(native(), 4, 9, None);
        let mut moved = native();
        for i in [0, 2] {
            moved.window[i] += 70;
            moved.client[i] += 70;
        }
        assert!(g.accepts_surface(4, &moved, 640, 400));
        assert!(!g.accepts_surface(5, &moved, 640, 400));
        moved.client[2] += 1;
        assert!(!g.accepts_surface(4, &moved, 640, 400));
        moved = native();
        moved.dpi = 144;
        assert!(!g.accepts_surface(4, &moved, 640, 400));
    }
    #[test]
    fn same_size_aba_event_still_invalidates_old_image() {
        let original = CaptureGeometry::new(native(), 10, 1, None);
        assert!(original.changed(&native(), 12));
        let next = CaptureGeometry::new(native(), 12, 2, Some(&original.info));
        assert!(!next.accepts(1, 10, &native(), 640, 400));
        assert!(!next.accepts(2, 10, &native(), 640, 400));
        assert!(next.accepts(2, 12, &native(), 640, 400));
    }
    #[test]
    fn cross_dpi_or_position_race_cannot_be_relabelled_as_current_pixels() {
        let state = CaptureGeometry::new(native(), 3, 8, None);
        let mut other = native();
        other.dpi = 144;
        assert!(!state.accepts(8, 3, &other, 640, 400));
        other = native();
        other.client[0] += 10;
        assert!(!state.accepts(8, 3, &other, 640, 400));
        assert!(!state.accepts(8, 3, &native(), 641, 400));
    }
    #[test]
    fn identical_viewport_still_needs_pixels_from_its_new_capture_epoch() {
        let original = CaptureGeometry::new(native(), 3, 8, None);
        let next = CaptureGeometry::new(native(), 3, 9, Some(&original.info));
        assert!(next.info.pending_frame);
        assert!(!next.accepts(original.info.generation, 3, &native(), 640, 400));
        assert!(next.accepts(9, 3, &native(), 640, 400));
    }
}
