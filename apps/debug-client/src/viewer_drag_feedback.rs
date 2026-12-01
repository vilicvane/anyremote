//! The bitmap is visual-only. The original viewer keeps native mouse capture
//! and resolves the actual window under each point, including through the layer.
use super::*;
use crate::drag::PressOrigin;
use anyhow::Context;
use anyremote_session::drag_feedback::{self, Packet};
use image::{ImageBuffer, Rgba, imageops};
use std::borrow::Cow;
use windows::Win32::Foundation::SIZE;

struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: this DIB is no longer selected into a DC.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}
struct Cursor(HCURSOR);
impl Drop for Cursor {
    fn drop(&mut self) {
        // SAFETY: CreateIconIndirect returned a private cursor, never a shared resource.
        unsafe {
            let _ = DestroyCursor(self.0);
        }
    }
}
fn dib(size: [u32; 2], bgra: &[u8]) -> Result<Bitmap> {
    let [w, h] = size;
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) * 4 == bgra.len() as u64,
        "invalid DIB pixels"
    );
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: the private top-down DIB has exactly the checked number of bytes.
    unsafe {
        let bmp = Bitmap(CreateDIBSection(
            None,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )?);
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast(), bgra.len());
        Ok(bmp)
    }
}
fn cursor(shape: drag_feedback::Cursor, color: &[u8], mask: &[u8]) -> Result<Cursor> {
    let [w, h] = shape.size;
    let color = if shape.color {
        Some(dib(shape.size, color)?)
    } else {
        None
    };
    let height = if shape.color { h } else { h * 2 };
    ensure!(
        mask.len() == (w.div_ceil(16) * 2 * height) as usize,
        "invalid cursor mask"
    );
    // SAFETY: monochrome rows are WORD-aligned, including both planes of an
    // XOR cursor. CreateIconIndirect copies both bitmaps before they are freed.
    unsafe {
        let and = Bitmap(CreateBitmap(
            w as i32,
            height as i32,
            1,
            1,
            Some(mask.as_ptr().cast()),
        ));
        ensure!(!and.0.is_invalid(), "cannot create cursor mask");
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: false.into(),
            xHotspot: shape.hotspot[0],
            yHotspot: shape.hotspot[1],
            hbmMask: and.0,
            hbmColor: color.as_ref().map(|c| c.0).unwrap_or_default(),
        })?;
        Ok(Cursor(HCURSOR(icon.0)))
    }
}
// The detached packet is already in physical source pixels, including any
// effect shown by Windows. Project it exactly like the source surface.
struct ProjectedSprite<'a> {
    size: [u32; 2],
    offset: [i32; 2],
    pixels: Cow<'a, [u8]>,
}

impl<'a> ProjectedSprite<'a> {
    fn new(
        origin: PressOrigin,
        native: [u32; 2],
        offset: [i32; 2],
        bgra: &'a [u8],
    ) -> Result<Self> {
        let project = |n: i32, axis: usize| {
            (f64::from(n) * f64::from(origin.extent[axis]) / f64::from(origin.pixels[axis])).round()
                as i32
        };
        let size = std::array::from_fn(|i| project(native[i] as i32, i).max(1) as u32);
        ensure!(
            u64::from(size[0]) * u64::from(size[1]) <= 16 * 1024 * 1024,
            "scaled drag visual exceeds bounds"
        );
        let pixels = if size == native {
            Cow::Borrowed(bgra)
        } else {
            // Resize all four premultiplied channels together. No conversion
            // of BGRA to straight-alpha RGBA is needed for this linear filter.
            let image = ImageBuffer::<Rgba<u8>, _>::from_raw(native[0], native[1], bgra)
                .context("invalid drag visual buffer")?;
            Cow::Owned(
                imageops::resize(&image, size[0], size[1], imageops::FilterType::Triangle)
                    .into_raw(),
            )
        };
        Ok(Self {
            size,
            offset: std::array::from_fn(|i| project(offset[i], i)),
            pixels,
        })
    }
}

/// Only the first nonempty image places the body relative to the local pointer.
#[derive(Default)]
struct SpriteAnchor {
    size: [u32; 2],
    offset: [i32; 2],
    samples: Vec<([i32; 2], [u8; 4])>,
}
impl SpriteAnchor {
    fn update(&mut self, size: [u32; 2], pixels: &[u8], initial: [i32; 2]) -> [i32; 2] {
        if self.size == size {
            return self.offset;
        }
        if self.size == [0, 0] {
            self.offset = initial;
        } else {
            // Effect badges can grow the trimmed bitmap on either edge. Keep
            // the shared body pixels anchored when the bitmap dimensions change.
            let [dx, dy] = [0, 1].map(|i| size[i] as i32 - self.size[i] as i32);
            let mut best = (0, [0, 0]);
            for y in [0, dy, dy / 2] {
                for x in [0, dx, dx / 2] {
                    let score = self
                        .samples
                        .iter()
                        .filter(|(p, c)| {
                            let (xx, yy) = (p[0] + x, p[1] + y);
                            if xx < 0 || yy < 0 || xx >= size[0] as i32 || yy >= size[1] as i32 {
                                return false;
                            }
                            let i = (yy as usize * size[0] as usize + xx as usize) * 4;
                            pixels[i..i + 4] == *c
                        })
                        .count();
                    if score > best.0 {
                        best = (score, [x, y]);
                    }
                }
            }
            for (axis, delta) in self.offset.iter_mut().zip(best.1) {
                *axis = axis.saturating_sub(delta);
            }
        }
        self.size = size;
        self.samples.clear();
        for y in (0..size[1]).step_by(size[1].div_ceil(32) as usize) {
            for x in (0..size[0]).step_by(size[0].div_ceil(48) as usize) {
                let i = (y as usize * size[0] as usize + x as usize) * 4;
                if pixels[i + 3] != 0 {
                    self.samples
                        .push(([x as i32, y as i32], pixels[i..i + 4].try_into().unwrap()));
                }
            }
        }
        self.offset
    }
}

#[derive(Default)]
pub(super) struct Feedback {
    bound: Option<(u64, u64, u64)>, // attachment, accepted DOWN, local physical contact
    sequence: u64,
    presented_press: Option<(u64, u64)>,
    scale: Option<PressOrigin>,
    window: HWND,
    offset: [i32; 2],
    cursor: Option<Cursor>,
    controlling_cursor: bool,
    anchor: SpriteAnchor,
}
impl Feedback {
    pub fn end(&mut self) {
        self.bound = None;
        self.sequence = 0;
        self.anchor = SpriteAnchor::default();
        // SAFETY: the layer belongs exclusively to this UI thread. It never
        // owns focus or mouse capture; removing it does not disturb either.
        unsafe {
            if !self.window.0.is_null() {
                let _ = DestroyWindow(self.window);
                self.window = HWND::default();
            }
            if self.controlling_cursor
                && GetCursor() == self.cursor.as_ref().map(|c| c.0).unwrap_or_default()
            {
                let _ = SetCursor(LoadCursorW(None, IDC_ARROW).ok());
            }
        }
        self.cursor = None;
        self.controlling_cursor = false;
    }
    pub fn sync_cursor(&self) -> bool {
        if self.controlling_cursor {
            // SAFETY: the cursor remains owned until after release or replacement.
            unsafe {
                SetCursor(self.cursor.as_ref().map(|c| c.0));
            }
        }
        self.controlling_cursor
    }
    pub fn follow_pointer(&self) {
        if !self.window.0.is_null() {
            // SAFETY: only move the input-transparent layer, with no activation.
            unsafe {
                let mut p = POINT::default();
                if GetCursorPos(&mut p).is_err() {
                    return;
                }
                let _ = SetWindowPos(
                    self.window,
                    None,
                    p.x.saturating_add(self.offset[0]),
                    p.y.saturating_add(self.offset[1]),
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    fn present(&mut self, packet: &Packet, raw: &[u8]) -> Result<()> {
        let head = packet.header;
        let [len, color, _] = head.lengths()?;
        let scale = self.scale.expect("feedback has a bound press");
        let [w, h] = head.sprite.size;
        if w == 0 {
            if !self.window.0.is_null() {
                // SAFETY: an empty preview can still have a visible system cursor.
                unsafe {
                    let _ = ShowWindow(self.window, SW_HIDE);
                }
            }
        } else {
            let offset = self.anchor.update([w, h], &raw[..len], head.sprite.offset);
            let sprite = ProjectedSprite::new(scale, [w, h], offset, &raw[..len])?;
            self.offset = sprite.offset;
            self.paint(sprite.size, &sprite.pixels)?;
        }
        let next = head
            .cursor
            .map(|s| cursor(s, &raw[len..len + color], &raw[len + color..]))
            .transpose()?;
        // SAFETY: replace the system's reference before dropping the old image.
        unsafe {
            SetCursor(next.as_ref().map(|c| c.0));
        }
        self.cursor = next;
        self.controlling_cursor = true;
        Ok(())
    }
    fn paint(&mut self, size: [u32; 2], pixels: &[u8]) -> Result<()> {
        let bmp = dib(size, pixels)?;
        // SAFETY: STATIC provides no input procedure of ours. The layered,
        // transparent top-level window passes mouse hit testing to windows below.
        unsafe {
            if self.window.0.is_null() {
                self.window = CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOPMOST
                        | WS_EX_NOACTIVATE
                        | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("AnyRemote Drag Feedback"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    None,
                    None,
                )?;
            }
            let mut pt = POINT::default();
            GetCursorPos(&mut pt)?;
            pt.x = pt.x.saturating_add(self.offset[0]);
            pt.y = pt.y.saturating_add(self.offset[1]);
            let dc = CreateCompatibleDC(None);
            ensure!(!dc.is_invalid(), "create feedback DC");
            let old = SelectObject(dc, bmp.0.into());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            let result = UpdateLayeredWindow(
                self.window,
                None,
                Some(&pt),
                Some(&SIZE {
                    cx: size[0] as i32,
                    cy: size[1] as i32,
                }),
                Some(dc),
                Some(&POINT::default()),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(dc, old);
            let _ = DeleteDC(dc);
            result?;
            let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }
}
impl Drop for Feedback {
    fn drop(&mut self) {
        self.end();
    }
}
impl Viewer {
    pub fn arm_feedback(
        &self,
        attachment: u64,
        down: u64,
        contact: u64,
        origin: crate::drag::PressOrigin,
    ) {
        let mut feedback = self.state.feedback.borrow_mut();
        feedback.end();
        feedback.presented_press = None;
        if self
            .state
            .left_press
            .get()
            .is_some_and(|(p, _)| p == contact)
            && self.state.cancelled_feedback_contact.get() != contact
        {
            feedback.bound = Some((attachment, down, contact));
            feedback.scale = Some(origin);
        }
    }
    pub fn presented_drag(&self, attachment: u64, press: u64) -> bool {
        self.state.feedback.borrow().presented_press == Some((attachment, press))
    }
    pub fn end_feedback(&self) {
        self.state.feedback.borrow_mut().end();
    }
    pub fn feedback(&self, p: &Packet) -> Result<()> {
        let mut feedback = self.state.feedback.borrow_mut();
        let Some((_, _, contact)) = feedback
            .bound
            .filter(|(a, d, _)| (*a, *d) == (p.header.attachment, p.header.press))
        else {
            return Ok(());
        };
        // SAFETY: read-only checks on the owned surface and physical button.
        let held = unsafe {
            GetCapture() == self.surface && GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
        };
        if p.header.sequence == drag_feedback::END
            || self.state.left_press.get().map(|v| v.0) != Some(contact)
            || !held
        {
            feedback.end();
            return Ok(());
        }
        if p.header.sequence > feedback.sequence {
            let raw = p.unpack()?;
            feedback.present(p, &raw)?;
            feedback.sequence = p.header.sequence;
            feedback.presented_press = Some((p.header.attachment, p.header.press));
        }
        Ok(())
    }
}

#[cfg(test)]
mod sprite_tests {
    use super::*;

    #[test]
    fn equal_physical_extents_preserve_the_native_effect_and_pixels() {
        let origin = PressOrigin {
            screen: [0; 2],
            local: [0; 2],
            image: [0; 2],
            pixels: [2200, 1200],
            extent: [2200, 1200],
        };
        for size in [[75, 37], [32, 32], [124, 56], [480, 79]] {
            let rgba = vec![128; 4 * size[0] as usize * size[1] as usize];
            let projected = ProjectedSprite::new(origin, size, [-38, -12], &rgba).unwrap();
            assert_eq!((projected.size, projected.offset), (size, [-38, -12]));
            assert!(std::ptr::eq(projected.pixels.as_ptr(), rgba.as_ptr()));
        }
    }

    #[test]
    fn native_hint_text_and_symbol_survive_a_one_to_one_projection_byte_for_byte() {
        let origin = PressOrigin {
            screen: [0; 2],
            local: [0; 2],
            image: [0; 2],
            pixels: [3840, 2160],
            extent: [3840, 2160],
        };
        for (size, bgra) in [
            (
                [75, 37],
                include_bytes!("../tests/native-hints/move.bgra").as_slice(),
            ),
            (
                [32, 32],
                include_bytes!("../tests/native-hints/forbidden.bgra").as_slice(),
            ),
        ] {
            let sprite = ProjectedSprite::new(origin, size, [-20, -40], bgra).unwrap();
            assert_eq!(sprite.pixels.as_ref(), bgra);
            assert_eq!((sprite.size, sprite.offset), (size, [-20, -40]));
        }
    }

    #[test]
    fn a_scaled_view_resamples_pixels_and_hotspot_together_once() {
        let origin = PressOrigin {
            screen: [0; 2],
            local: [0; 2],
            image: [0; 2],
            pixels: [800, 400],
            extent: [1200, 600],
        };
        let source = [0, 0, 0, 0, 240, 20, 4, 240];
        let scaled = ProjectedSprite::new(origin, [2, 1], [-2, 2], &source).unwrap();
        assert_eq!((scaled.size, scaled.offset), ([3, 2], [-3, 3]));
        assert_eq!(scaled.pixels[4..8], [120, 10, 2, 120]);
    }

    #[test]
    fn a_delayed_remote_cursor_cannot_move_the_body_or_its_effect_badge() {
        let body = [8, 17, 28, 216, 33, 54, 72, 255];
        let expanded = [101, 88, 44, 237, 8, 17, 28, 216, 33, 54, 72, 255];
        let mut anchor = SpriteAnchor::default();
        assert_eq!(anchor.update([2, 1], &body, [-8, 12]), [-8, 12]);
        assert_eq!(anchor.update([2, 1], &body, [-80, 2]), [-8, 12]);
        assert_eq!(anchor.update([3, 1], &expanded, [20, 2]), [-9, 12]);
        assert_eq!(anchor.update([2, 1], &body, [500, -120]), [-8, 12]);
    }
}
