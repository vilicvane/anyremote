//! Local IMM preedit rendering. All offsets are UTF-16 code units, never Rust chars.
//! https://learn.microsoft.com/en-us/windows/win32/intl/composition-string

use crate::remote_wire::TextStyle;
use anyhow::{Result, ensure};
use std::ops::Range;
use windows::Win32::{
    Foundation::{COLORREF, HWND, RECT, SIZE},
    Graphics::Gdi::*,
    UI::Input::Ime::*,
};

pub const MAX_UNITS: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composition {
    pub text: Vec<u16>,
    pub attributes: Vec<u8>,
    pub clauses: Vec<usize>,
    pub cursor: Option<usize>,
}

fn utf16_boundary(text: &[u16], position: usize) -> usize {
    let position = position.min(text.len());
    if position > 0
        && position < text.len()
        && (0xd800..=0xdbff).contains(&text[position - 1])
        && (0xdc00..=0xdfff).contains(&text[position])
    {
        position - 1
    } else {
        position
    }
}

impl Composition {
    pub fn new(
        text: Vec<u16>,
        mut attributes: Vec<u8>,
        clauses: Vec<u32>,
        cursor: i32,
    ) -> Result<Self> {
        ensure!(
            text.len() <= MAX_UNITS,
            "IME preedit exceeds {MAX_UNITS} UTF-16 units"
        );
        if attributes.is_empty() {
            attributes.resize(text.len(), ATTR_INPUT as u8);
        }
        ensure!(
            attributes.len() == text.len(),
            "IME attribute length differs from UTF-16 length"
        );
        for i in 1..text.len() {
            if utf16_boundary(&text, i) != i {
                attributes[i] = attributes[i - 1];
            }
        }
        ensure!(
            cursor >= -1 && (cursor < 0 || cursor as usize <= text.len()),
            "IME cursor outside preedit"
        );
        let mut boundaries = if clauses.is_empty() {
            vec![0, text.len()]
        } else {
            ensure!(
                clauses.first() == Some(&0) && clauses.last().copied() == Some(text.len() as u32),
                "IME clauses do not cover the string"
            );
            ensure!(
                clauses.windows(2).all(|pair| pair[0] <= pair[1]),
                "IME clauses are not monotonic"
            );
            ensure!(
                clauses.iter().all(|offset| *offset as usize <= text.len()),
                "IME clause outside string"
            );
            clauses
                .into_iter()
                .map(|offset| utf16_boundary(&text, offset as usize))
                .collect()
        };
        boundaries.dedup();
        let cursor = (cursor >= 0).then(|| utf16_boundary(&text, cursor as usize));
        Ok(Self {
            text,
            attributes,
            clauses: boundaries,
            cursor,
        })
    }

    fn runs(&self) -> Vec<(Range<usize>, u8)> {
        let mut boundaries = self.clauses.clone();
        for i in 1..self.text.len() {
            if self.attributes[i] != self.attributes[i - 1] && utf16_boundary(&self.text, i) == i {
                boundaries.push(i);
            }
        }
        boundaries.extend([0, self.text.len()]);
        boundaries.sort_unstable();
        boundaries.dedup();
        boundaries
            .windows(2)
            .filter(|pair| pair[0] < pair[1])
            .map(|pair| (pair[0]..pair[1], self.attributes[pair[0]] & 0x0f))
            .collect()
    }
}

unsafe fn read_bytes(
    context: HIMC,
    kind: IME_COMPOSITION_STRING,
    limit: usize,
    optional: bool,
) -> Result<Vec<u8>> {
    unsafe {
        let length = ImmGetCompositionStringW(context, kind, None, 0);
        if length == -1 && optional {
            return Ok(Vec::new());
        }
        ensure!(
            length >= 0 && length as usize <= limit,
            "IME data length invalid: {length}"
        );
        let mut bytes = vec![0_u8; length as usize];
        if length > 0 {
            let read = ImmGetCompositionStringW(
                context,
                kind,
                Some(bytes.as_mut_ptr().cast()),
                length as u32,
            );
            ensure!(read == length, "IME data changed during retrieval");
        }
        Ok(bytes)
    }
}

pub unsafe fn read(hwnd: HWND) -> Result<Composition> {
    unsafe {
        let context = ImmGetContext(hwnd);
        ensure!(!context.0.is_null(), "IME input context unavailable");
        let result = (|| -> Result<Composition> {
            let bytes = read_bytes(context, GCS_COMPSTR, MAX_UNITS * 2, false)?;
            ensure!(bytes.len() % 2 == 0, "IME composition has odd byte length");
            let text: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| u16::from_le_bytes(*bytes))
                .collect();
            if text.is_empty() {
                return Ok(Composition::default());
            }
            let attributes = read_bytes(context, GCS_COMPATTR, MAX_UNITS, true)?;
            let raw_clauses = read_bytes(context, GCS_COMPCLAUSE, (MAX_UNITS + 1) * 4, true)?;
            ensure!(raw_clauses.len() % 4 == 0, "IME clause byte length invalid");
            let clauses = raw_clauses
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| u32::from_le_bytes(*bytes))
                .collect();
            let cursor = ImmGetCompositionStringW(context, GCS_CURSORPOS, None, 0);
            Composition::new(text, attributes, clauses, cursor)
        })();
        let _ = ImmReleaseContext(hwnd, context);
        result
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontStyle {
    pub family: String,
    pub em_pixels: i32,
    pub weight: i32,
    pub italic: bool,
    pub foreground_rgb: u32,
    pub background_rgb: u32,
    pub approximate: bool,
}

impl FontStyle {
    pub fn resolve(remote: Option<&TextStyle>, scale: f32, fallback_em: i32) -> Self {
        match remote {
            Some(style) => {
                let height = (style.em_height_px * scale).round();
                Self {
                    family: style.font_family.clone(),
                    em_pixels: height.clamp(1.0, 2048.0) as i32,
                    weight: i32::from(style.weight),
                    italic: style.italic,
                    foreground_rgb: style.foreground_rgb.unwrap_or(0x000000),
                    background_rgb: style.background_rgb.unwrap_or(0xffffff),
                    approximate: style.foreground_rgb.is_none()
                        || style.background_rgb.is_none()
                        || style.font_family.encode_utf16().count() > 31
                        || !(1.0..=2048.0).contains(&height),
                }
            }
            None => Self {
                family: "Segoe UI".into(),
                em_pixels: fallback_em.clamp(1, 2048),
                weight: 400,
                italic: false,
                foreground_rgb: 0,
                background_rgb: 0xffffff,
                approximate: true,
            },
        }
    }

    pub fn logfont(&self) -> LOGFONTW {
        let mut font = LOGFONTW {
            lfHeight: -self.em_pixels,
            lfWeight: self.weight,
            lfItalic: u8::from(self.italic),
            lfCharSet: DEFAULT_CHARSET,
            lfQuality: CLEARTYPE_QUALITY,
            ..Default::default()
        };
        let mut units: Vec<_> = self.family.encode_utf16().take(31).collect();
        if units
            .last()
            .is_some_and(|unit| (0xd800..=0xdbff).contains(unit))
        {
            units.pop();
        }
        font.lfFaceName[..units.len()].copy_from_slice(&units);
        font
    }
}

pub struct Layout {
    pub bounds: [i32; 4],
    pub caret: Option<[i32; 4]>,
    pub actual_font: String,
    pub ascent: i32,
    pub line_height: i32,
    pub font_substituted: bool,
    advances: Vec<i32>,
}

struct SelectedFont {
    dc: HDC,
    font: HFONT,
    previous: HGDIOBJ,
}
impl SelectedFont {
    unsafe fn new(dc: HDC, style: &FontStyle) -> Result<Self> {
        unsafe {
            let font = CreateFontIndirectW(&style.logfont());
            ensure!(!font.0.is_null(), "Create preedit font failed");
            let previous = SelectObject(dc, font.into());
            if previous.0.is_null() || previous.0 as isize == -1 {
                let _ = DeleteObject(font.into());
                anyhow::bail!("Select preedit font failed");
            }
            Ok(Self { dc, font, previous })
        }
    }
}
impl Drop for SelectedFont {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.font.into());
        }
    }
}

unsafe fn measure_selected(
    dc: HDC,
    style: &FontStyle,
    composition: &Composition,
    anchor: [i32; 4],
    clip: RECT,
) -> Result<Layout> {
    unsafe {
        let mut metrics = TEXTMETRICW::default();
        ensure!(
            GetTextMetricsW(dc, &mut metrics).as_bool(),
            "Measure preedit font failed"
        );
        let mut face = [0_u16; 128];
        let count = GetTextFaceW(dc, Some(&mut face));
        let actual_font =
            String::from_utf16_lossy(&face[..(count.max(0) as usize).min(face.len())])
                .trim_end_matches('\0')
                .to_owned();
        let mut advances = vec![0; composition.text.len() + 1];
        for (i, advance) in advances.iter_mut().enumerate().skip(1) {
            let boundary = utf16_boundary(&composition.text, i);
            let mut size = SIZE::default();
            if boundary > 0 {
                ensure!(
                    GetTextExtentPoint32W(dc, &composition.text[..boundary], &mut size).as_bool(),
                    "Measure preedit text failed"
                );
            }
            *advance = size.cx;
        }
        let left = anchor[0].clamp(clip.left, clip.right.saturating_sub(1));
        let top = anchor[1].clamp(clip.top, clip.bottom.saturating_sub(1));
        let right = (left
            .saturating_add(*advances.last().unwrap_or(&0))
            .saturating_add(3))
        .min(clip.right);
        let bottom = top
            .saturating_add(metrics.tmHeight.max(1))
            .saturating_add(2)
            .min(clip.bottom);
        let caret = composition.cursor.map(|position| {
            let x = left
                .saturating_add(advances[position])
                .min(clip.right.saturating_sub(1));
            [
                x,
                top,
                (x + 1).min(clip.right),
                top.saturating_add(metrics.tmHeight.max(1)).min(clip.bottom),
            ]
        });
        Ok(Layout {
            bounds: [left, top, right, bottom],
            caret,
            font_substituted: !actual_font.eq_ignore_ascii_case(&style.family),
            actual_font,
            ascent: metrics.tmAscent,
            line_height: metrics.tmHeight,
            advances,
        })
    }
}

pub unsafe fn measure(
    dc: HDC,
    style: &FontStyle,
    composition: &Composition,
    anchor: [i32; 4],
    clip: RECT,
) -> Result<Layout> {
    ensure!(
        clip.right > clip.left && clip.bottom > clip.top,
        "Empty preedit viewport"
    );
    unsafe {
        let _font = SelectedFont::new(dc, style)?;
        measure_selected(dc, style, composition, anchor, clip)
    }
}

fn color(rgb: u32) -> COLORREF {
    COLORREF(((rgb >> 16) & 0xff) | (rgb & 0xff00) | ((rgb & 0xff) << 16))
}

unsafe fn fill(dc: HDC, rect: RECT, rgb: u32) {
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        let _ = FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

pub unsafe fn render(
    dc: HDC,
    style: &FontStyle,
    composition: &Composition,
    anchor: [i32; 4],
    clip: RECT,
) -> Result<Layout> {
    unsafe {
        ensure!(
            clip.right > clip.left && clip.bottom > clip.top,
            "Empty preedit viewport"
        );
        let _font = SelectedFont::new(dc, style)?;
        let layout = measure_selected(dc, style, composition, anchor, clip)?;
        let saved = SaveDC(dc);
        ensure!(saved != 0, "Save preedit drawing context failed");
        IntersectClipRect(dc, clip.left, clip.top, clip.right, clip.bottom);
        let [left, top, right, bottom] = layout.bounds;
        fill(
            dc,
            RECT {
                left,
                top,
                right,
                bottom,
            },
            style.background_rgb,
        );
        SetBkMode(dc, TRANSPARENT);
        for (range, attribute) in composition.runs() {
            let x = left.saturating_add(layout.advances[range.start]);
            let end = left.saturating_add(layout.advances[range.end]);
            let selected = matches!(
                u32::from(attribute),
                ATTR_TARGET_CONVERTED | ATTR_TARGET_NOTCONVERTED
            );
            if selected {
                fill(
                    dc,
                    RECT {
                        left: x,
                        top,
                        right: end,
                        bottom,
                    },
                    0x2b579a,
                );
            }
            SetTextColor(
                dc,
                color(if selected {
                    0xffffff
                } else {
                    style.foreground_rgb
                }),
            );
            let _ = TextOutW(dc, x, top, &composition.text[range.clone()]);
            let underline_y = (top + layout.line_height).min(bottom - 1);
            let ink = if attribute == ATTR_INPUT_ERROR as u8 {
                0xd02020
            } else if selected {
                0xffffff
            } else {
                style.foreground_rgb
            };
            let thickness = if selected { 2 } else { 1 };
            if attribute == ATTR_INPUT as u8 {
                for part in (x..end.saturating_sub(1)).step_by(4) {
                    fill(
                        dc,
                        RECT {
                            left: part,
                            top: underline_y,
                            right: (part + 2).min(end),
                            bottom: (underline_y + 1).min(bottom),
                        },
                        ink,
                    );
                }
            } else {
                fill(
                    dc,
                    RECT {
                        left: x,
                        top: underline_y - thickness + 1,
                        right: (end - 1).max(x),
                        bottom: (underline_y + 1).min(bottom),
                    },
                    ink,
                );
            }
        }
        if let Some([left, top, right, bottom]) = layout.caret {
            fill(
                dc,
                RECT {
                    left,
                    top,
                    right,
                    bottom,
                },
                style.foreground_rgb,
            );
        }
        let _ = RestoreDC(dc, saved);
        Ok(layout)
    }
}

/// Offscreen GDI evidence only. No window, input context, or remote connection is used.
pub fn write_preview(out: &std::path::Path) -> Result<()> {
    use serde_json::json;
    const WIDTH: i32 = 1000;
    const HEIGHT: i32 = 360;
    unsafe {
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.0.is_null(), "Create preview memory DC failed");
        let mut bitmap = HBITMAP::default();
        let mut previous = HGDIOBJ::default();
        let result = (|| -> Result<()> {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: WIDTH,
                    biHeight: -HEIGHT,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            ensure!(!bits.is_null(), "Preview DIB pixels unavailable");
            previous = SelectObject(dc, bitmap.into());
            ensure!(
                !previous.0.is_null() && previous.0 as isize != -1,
                "Select preview bitmap failed"
            );
            fill(
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: WIDTH,
                    bottom: HEIGHT,
                },
                0xe9edf2,
            );
            let mut samples = Vec::new();
            for (index, scale) in [1.0_f32, 1.5].into_iter().enumerate() {
                let remote = TextStyle {
                    font_family: "Segoe UI".into(),
                    em_height_px: 19.0,
                    weight: 400,
                    italic: false,
                    foreground_rgb: Some(0x16202a),
                    background_rgb: Some(0xffffff),
                };
                let style = FontStyle::resolve(Some(&remote), scale, 16);
                let text: Vec<_> = "中文预编辑 🙂 input".encode_utf16().collect();
                let mut attributes = vec![ATTR_INPUT as u8; text.len()];
                attributes[..2].fill(ATTR_CONVERTED as u8);
                attributes[2..5].fill(ATTR_TARGET_CONVERTED as u8);
                let composition = Composition::new(
                    text.clone(),
                    attributes,
                    vec![0, 2, 5, text.len() as u32],
                    5,
                )?;
                let top = 55 + index as i32 * 145;
                let clip = RECT {
                    left: 24,
                    top,
                    right: WIDTH - 24,
                    bottom: top + 80,
                };
                fill(dc, clip, 0xffffff);
                let label: Vec<_> = format!(
                    "Synthetic preedit | remote EM 19px | scale {scale:.1} | local EM {}px",
                    style.em_pixels
                )
                .encode_utf16()
                .collect();
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, color(0x16202a));
                let _ = TextOutW(dc, 24, top - 29, &label);
                let layout = render(dc, &style, &composition, [36, top + 20, 37, top + 45], clip)?;
                samples.push(json!({"scale":scale,"remote_em_px":19,"local_em_px":style.em_pixels,
                    "requested_family":style.family,"actual_family":layout.actual_font,"font_substituted":layout.font_substituted,
                    "utf16":text,"cursor_utf16":composition.cursor,"bounds":layout.bounds,"caret":layout.caret,
                    "ascent":layout.ascent,"line_height":layout.line_height}));
            }
            ensure!(GdiFlush().as_bool(), "Flush preview drawing failed");
            let mut rgba =
                std::slice::from_raw_parts(bits.cast::<u8>(), (WIDTH * HEIGHT * 4) as usize)
                    .to_vec();
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            let mut encoder = png::Encoder::new(
                std::fs::File::create(out.join("ime-style-preview.png"))?,
                WIDTH as u32,
                HEIGHT as u32,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header()?.write_image_data(&rgba)?;
            std::fs::write(
                out.join("ime-style-preview.json"),
                serde_json::to_vec_pretty(&json!({
                "kind":"synthetic_offscreen_preedit_renderer","real_ime_exercised":false,
                "system_candidates_exercised":false,"samples":samples,
                "limitations":["baseline estimated from local font metrics","single line clipped to app viewport","does not reflow following remote text"]}))?,
            )?;
            Ok(())
        })();
        if !previous.0.is_null() && previous.0 as isize != -1 {
            let _ = SelectObject(dc, previous);
        }
        if !bitmap.0.is_null() {
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(dc);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_offsets_never_split_surrogate_pairs() {
        let text: Vec<_> = "中🙂文".encode_utf16().collect();
        let composition = Composition::new(text, vec![0, 1, 2, 2], vec![0, 2, 4], 2).unwrap();
        assert_eq!(composition.cursor, Some(1));
        assert_eq!(composition.clauses, vec![0, 1, 4]);
        assert_eq!(composition.attributes, vec![0, 1, 1, 2]);
        assert!(
            composition
                .runs()
                .iter()
                .all(|(r, _)| r.start != 2 && r.end != 2)
        );
    }
    #[test]
    fn malformed_ime_ranges_are_rejected() {
        assert!(Composition::new(vec![0x61, 0x62], vec![0], vec![0, 2], 1).is_err());
        assert!(Composition::new(vec![0x61, 0x62], vec![0, 0], vec![0, 2, 1, 2], 1).is_err());
        assert!(Composition::new(vec![0x61], vec![0], vec![0, 1], 2).is_err());
        assert!(Composition::new(vec![0x61; MAX_UNITS + 1], vec![], vec![], 0).is_err());
    }
    #[test]
    fn font_uses_remote_em_once_and_keeps_unknown_style_explicit() {
        let remote = TextStyle {
            font_family: "Segoe UI".into(),
            em_height_px: 12.0,
            weight: 600,
            italic: true,
            foreground_rgb: Some(0x112233),
            background_rgb: Some(0xffffff),
        };
        let style = FontStyle::resolve(Some(&remote), 1.5, 99);
        assert_eq!(style.logfont().lfHeight, -18);
        assert_eq!(style.weight, 600);
        assert!(!style.approximate);
        assert!(FontStyle::resolve(None, 1.5, 16).approximate);
    }
}
