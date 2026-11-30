//! The bitmap is visual-only. The original viewer keeps native mouse capture
//! and resolves the actual window under each point, including through the layer.
use super::*;
use anyremote_session::drag_feedback::{self, Packet};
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
#[derive(Default)]
pub(super) struct Feedback {
    bound: Option<(u64, u64, u64)>, // attachment, accepted DOWN, local physical contact
    sequence: u64,
    scale: Option<crate::drag::PressOrigin>,
    window: HWND,
    offset: [i32; 2],
    cursor: Option<Cursor>,
    controlling_cursor: bool,
}
impl Feedback {
    pub fn end(&mut self) {
        self.bound = None;
        self.sequence = 0;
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
    pub fn move_to(&self, p: [i32; 2]) {
        if !self.window.0.is_null() {
            // SAFETY: only move the input-transparent layer, with no activation.
            unsafe {
                let _ = SetWindowPos(
                    self.window,
                    None,
                    p[0].saturating_add(self.offset[0]),
                    p[1].saturating_add(self.offset[1]),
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
        let project = |n: i32, axis: usize| {
            (f64::from(n) * f64::from(scale.extent[axis]) / f64::from(scale.pixels[axis])).round()
                as i32
        };
        let [w, h] = head.sprite.size;
        if w == 0 {
            if !self.window.0.is_null() {
                // SAFETY: an empty preview can still have a visible system cursor.
                unsafe {
                    let _ = ShowWindow(self.window, SW_HIDE);
                }
            }
        } else {
            let size = [
                project(w as i32, 0).max(1) as u32,
                project(h as i32, 1).max(1) as u32,
            ];
            ensure!(
                u64::from(size[0]) * u64::from(size[1]) <= 16 * 1024 * 1024,
                "scaled drag visual exceeds bounds"
            );
            let scaled;
            let pixels = if size == [w, h] {
                &raw[..len]
            } else {
                scaled = (0..size[1])
                    .flat_map(|y| {
                        (0..size[0]).map(move |x| {
                            let src = ((u64::from(y) * u64::from(h) / u64::from(size[1]))
                                * u64::from(w)
                                + u64::from(x) * u64::from(w) / u64::from(size[0]))
                                as usize
                                * 4;
                            <[u8; 4]>::try_from(&raw[src..src + 4]).unwrap()
                        })
                    })
                    .flatten()
                    .collect::<Vec<_>>();
                &scaled
            };
            self.offset = [
                project(head.sprite.offset[0], 0),
                project(head.sprite.offset[1], 1),
            ];
            self.paint(size, pixels)?;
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
        }
        Ok(())
    }
}
