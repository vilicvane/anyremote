//! Shared limits for native layout and the uncompressed BGRA transport.
// A maximized APP can fill the lab's 4K display, independently of the viewer size.
pub const MAX_DIMENSION: u32 = 4096;
pub const MAX_FRAME_BYTES: usize = MAX_DIMENSION as usize * MAX_DIMENSION as usize * 4;
