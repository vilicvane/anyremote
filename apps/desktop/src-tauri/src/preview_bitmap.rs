//! Owned DWM previews for launcher tabs, bounded by the Shell's requested size.
use anyremote_debug_client::UiLocale;
use windows::{
    Win32::{
        Foundation::{COLORREF, E_INVALIDARG, ERROR_SUCCESS, RECT},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
            CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
            DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
            DeleteDC, DeleteObject, DrawTextW, FF_SWISS, FW_NORMAL, HBITMAP, HGDIOBJ,
            OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    },
    core::{Error, PCWSTR, Result, w},
};

const LIGHT_BACKGROUND: [u8; 3] = [248, 250, 252];
const DARK_BACKGROUND: [u8; 3] = [32, 32, 32];

fn read_personalize_dword(value_name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: reads an optional REG_DWORD from HKCU into our stack variable.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            value_name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
}

fn background_for_light_theme(light: bool) -> [u8; 3] {
    if light {
        LIGHT_BACKGROUND
    } else {
        DARK_BACKGROUND
    }
}

fn taskbar_is_light() -> bool {
    read_personalize_dword(w!("SystemUsesLightTheme"))
        .or_else(|| read_personalize_dword(w!("AppsUseLightTheme")))
        .is_none_or(|value| value != 0)
}

/// Matches the Windows taskbar hover card theme (`SystemUsesLightTheme`,
/// falling back to `AppsUseLightTheme` on older Windows builds).
fn taskbar_background() -> [u8; 3] {
    background_for_light_theme(taskbar_is_light())
}

/// An exclusively owned DIB. The handle remains valid until this value is dropped.
pub struct Bitmap {
    handle: HBITMAP,
}

impl Bitmap {
    /// Keep the remote aspect ratio, including portrait and ultrawide sources.
    /// Never enlarge the catalog capture into a larger intermediary DIB.
    pub fn from_thumbnail(
        image: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        Self::from_thumbnail_with_background(image, max_width, max_height, taskbar_background())
    }

    fn from_thumbnail_with_background(
        image: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        background: [u8; 3],
    ) -> Result<Self> {
        let (sw, sh) = (image.width(), image.height());
        if !(1..=anyremote_session::MAX_THUMBNAIL_WIDTH).contains(&sw)
            || !(1..=anyremote_session::MAX_THUMBNAIL_HEIGHT).contains(&sh)
            || image.rgba().len() != (sw * sh * 4) as usize
            || max_width == 0
            || max_height == 0
        {
            return Err(Error::new(E_INVALIDARG, "Invalid thumbnail dimensions"));
        }
        let scale = (f64::from(max_width) / f64::from(sw))
            .min(f64::from(max_height) / f64::from(sh))
            .min(1.0);
        let width = (f64::from(sw) * scale)
            .round()
            .clamp(1.0, f64::from(max_width)) as u32;
        let height = (f64::from(sh) * scale)
            .round()
            .clamp(1.0, f64::from(max_height)) as u32;
        let (bitmap, bits) = Self::allocate(width, height)?;
        // SAFETY: allocate returns a top-down 32-bit DIB with width*height pixels.
        let output = unsafe { std::slice::from_raw_parts_mut(bits, (width * height * 4) as usize) };
        if width == sw && height == sh {
            for (dst, src) in output
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(image.rgba().as_chunks::<4>().0)
            {
                let a = f64::from(src[3]) / 255.0;
                let rgb: [u8; 3] = std::array::from_fn(|channel| {
                    (f64::from(src[channel]) * a + f64::from(background[channel]) * (1.0 - a))
                        .round() as u8
                });
                *dst = [rgb[2], rgb[1], rgb[0], 255];
            }
            return Ok(bitmap);
        }
        let x_scale = f64::from(sw) / f64::from(width);
        let y_scale = f64::from(sh) / f64::from(height);
        for y in 0..height {
            let sy0 = f64::from(y) * y_scale;
            let sy1 = f64::from(y + 1) * y_scale;
            let iy0 = (sy0.floor() as u32).min(sh - 1);
            let iy1 = (sy1.ceil() as u32).min(sh);
            for x in 0..width {
                let sx0 = f64::from(x) * x_scale;
                let sx1 = f64::from(x + 1) * x_scale;
                let ix0 = (sx0.floor() as u32).min(sw - 1);
                let ix1 = (sx1.ceil() as u32).min(sw);
                let mut color = [0.0; 3];
                let mut alpha = 0.0;
                let mut weight_sum = 0.0;
                for sy in iy0..iy1 {
                    let wy = (f64::from(sy + 1).min(sy1) - f64::from(sy).max(sy0)).max(0.0);
                    for sx in ix0..ix1 {
                        let wx = (f64::from(sx + 1).min(sx1) - f64::from(sx).max(sx0)).max(0.0);
                        let w = wx * wy;
                        let offset = (sy as usize * sw as usize + sx as usize) * 4;
                        let rgba = &image.rgba()[offset..offset + 4];
                        let weighted_alpha = f64::from(rgba[3]) / 255.0 * w;
                        alpha += weighted_alpha;
                        for channel in 0..3 {
                            color[channel] += f64::from(rgba[channel]) * weighted_alpha;
                        }
                        weight_sum += w;
                    }
                }
                let inv = if weight_sum > 0.0 {
                    1.0 / weight_sum
                } else {
                    1.0
                };
                let avg_alpha = (alpha * inv).clamp(0.0, 1.0);
                let rgb: [u8; 3] = std::array::from_fn(|channel| {
                    (color[channel] * inv + f64::from(background[channel]) * (1.0 - avg_alpha))
                        .round()
                        .clamp(0.0, 255.0) as u8
                });
                let dst_offset = (y as usize * width as usize + x as usize) * 4;
                output[dst_offset..dst_offset + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            }
        }
        Ok(bitmap)
    }

    /// Creates a purpose-built miniature Launcher palette preview for the
    /// permanent Launcher card in the Windows 11 taskbar flyout.
    /// Shows a stylized search bar, selectable window list, preview pane, and
    /// accent action pill (without hardcoding any specific host name, since
    /// clicking opens the full Launcher).
    pub fn from_launcher_card(
        icon: &tauri::image::Image<'_>,
        accent_rgb: [u8; 3],
        locale: UiLocale,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        let light = taskbar_is_light();
        Self::from_launcher_card_for_theme(icon, accent_rgb, locale, max_width, max_height, light)
    }

    fn from_launcher_card_for_theme(
        icon: &tauri::image::Image<'_>,
        accent_rgb: [u8; 3],
        locale: UiLocale,
        max_width: u32,
        max_height: u32,
        light: bool,
    ) -> Result<Self> {
        let (width, height) = dimensions_for_aspect(max_width, max_height, Some((16, 10)))?;
        let (bitmap, bits) = Self::allocate(width, height)?;
        // SAFETY: CreateDIBSection returned a tightly packed 32-bit top-down DIB.
        let pixels =
            unsafe { std::slice::from_raw_parts_mut(bits, width as usize * height as usize * 4) };
        let wf = width as f32;
        let hf = height as f32;
        let accent = [
            f32::from(accent_rgb[0]),
            f32::from(accent_rgb[1]),
            f32::from(accent_rgb[2]),
        ];

        let (
            panel_bg,
            panel_border,
            divider,
            row_selected,
            glyph_bg,
            glyph_bg_sel,
            bar_strong,
            bar_muted,
            preview_bg,
            preview_border,
            search_icon_rgb,
            shadow_alpha,
        ) = if light {
            (
                [255.0f32, 255.0, 255.0],
                [206.0, 213.0, 226.0],
                [226.0, 231.0, 240.0],
                [236.0, 242.0, 251.0],
                [228.0, 233.0, 241.0],
                [218.0, 229.0, 246.0],
                [146.0, 155.0, 170.0],
                [194.0, 201.0, 214.0],
                [244.0, 247.0, 251.0],
                [216.0, 223.0, 234.0],
                [108.0, 117.0, 132.0],
                0.20f32,
            )
        } else {
            (
                [35.0f32, 38.0, 46.0],
                [64.0, 70.0, 84.0],
                [50.0, 55.0, 66.0],
                [49.0, 54.0, 66.0],
                [52.0, 57.0, 69.0],
                [60.0, 68.0, 84.0],
                [122.0, 131.0, 148.0],
                [82.0, 89.0, 104.0],
                [42.0, 46.0, 55.0],
                [62.0, 68.0, 82.0],
                [148.0, 158.0, 176.0],
                0.42f32,
            )
        };

        // 1. Fully transparent outer canvas (`GUID_WICPixelFormat32bppPBGRA` in
        //    Windows 11 `uDWM.dll` composites premultiplied alpha directly over
        //    the taskbar flyout's Acrylic surface without any rectangular box).
        pixels.fill(0);

        // 2. Floating rounded Launcher card with translucent drop shadow and crisp border.
        let px0 = (wf * 0.03).round().max(2.0);
        let py0 = (hf * 0.035).round().max(2.0);
        let px1 = (wf - px0).max(px0 + 8.0);
        let py1 = (hf - (hf * 0.055).round().max(3.0)).max(py0 + 8.0);
        let pw = (px1 - px0).max(8.0);
        let ph = (py1 - py0).max(8.0);
        let pr = (hf * 0.055).clamp(3.0, 12.0);
        let shadow_blur = (hf * 0.036).clamp(1.5, 9.0);
        let shadow_dy = (hf * 0.015).clamp(1.0, 3.5);
        draw_shadow_rounded_rect(
            pixels,
            width,
            height,
            px0,
            py0 + shadow_dy,
            px1,
            py1 + shadow_dy,
            pr,
            shadow_blur,
            shadow_alpha,
        );
        fill_rounded_rect(pixels, width, height, px0, py0, px1, py1, pr, panel_bg, 1.0);
        stroke_rounded_rect(
            pixels,
            width,
            height,
            px0,
            py0,
            px1,
            py1,
            pr,
            1.0,
            panel_border,
            1.0,
        );

        // 3. Layout bands inside the floating Launcher card.
        let search_h = (ph * 0.24).clamp(2.0, (ph * 0.30).max(2.0));
        let search_y1 = (py0 + search_h).round();
        let footer_h = (ph * 0.19).clamp(2.0, (ph * 0.24).max(2.0));
        let footer_y0 = (py1 - footer_h).round();
        let body_y0 = search_y1 + 2.0;
        let body_y1 = (footer_y0 - 1.0).max(body_y0 + 4.0);
        let body_h = body_y1 - body_y0;
        let inner_pad = (pw * 0.045).clamp(2.0, 18.0);
        let split_x = (px0 + pw * 0.58).round();

        // Accent divider line right under the search bar.
        let accent_line_h = (hf * 0.009).clamp(1.0, 2.0);
        fill_rect(
            pixels,
            width,
            height,
            px0 + 1.0,
            search_y1,
            px1 - 1.0,
            search_y1 + accent_line_h,
            accent,
            0.95,
        );

        // Subtle footer & column dividers.
        fill_rect(
            pixels,
            width,
            height,
            px0 + 1.0,
            footer_y0,
            px1 - 1.0,
            footer_y0 + 1.0,
            divider,
            1.0,
        );
        fill_rect(
            pixels,
            width,
            height,
            split_x,
            body_y0,
            split_x + 1.0,
            body_y1,
            divider,
            0.85,
        );

        // 4. Magnifying glass vector icon in the search bar.
        let search_cy = py0 + search_h * 0.5;
        let glass_r = (search_h * 0.21).clamp(2.2, 7.5);
        let glass_cx = px0 + inner_pad + glass_r + 1.0;
        let glass_stroke = (glass_r * 0.30).clamp(1.0, 2.0);
        draw_magnifying_glass(
            pixels,
            width,
            height,
            glass_cx,
            search_cy - glass_r * 0.08,
            glass_r,
            glass_stroke,
            search_icon_rgb,
        );

        // 5. Left column: stylized Launcher group header + 3 window rows.
        let left_x0 = px0 + inner_pad;
        let left_x1 = (split_x - inner_pad * 0.8).max(left_x0 + 8.0);
        let left_w = left_x1 - left_x0;
        let group_h = (body_h * 0.22).clamp(2.0, (body_h * 0.28).max(2.0));
        let badge_sz = (group_h * 0.72).clamp(3.0, 20.0).round() as u32;
        let badge_x = left_x0.round() as u32;
        let badge_y = (body_y0 + (group_h - badge_sz as f32) * 0.5).round() as u32;
        blit_icon_onto_bgra(pixels, width, height, icon, badge_x, badge_y, badge_sz);
        let header_bar_x0 = (badge_x + badge_sz) as f32 + (pw * 0.025).clamp(2.5, 8.0);
        let header_bar_w = (left_w * 0.44).min((left_x1 - header_bar_x0).max(4.0));
        let header_bar_h = (group_h * 0.28).clamp(1.8, 5.5);
        let header_bar_y0 = body_y0 + (group_h - header_bar_h) * 0.5;
        fill_rounded_rect(
            pixels,
            width,
            height,
            header_bar_x0,
            header_bar_y0,
            header_bar_x0 + header_bar_w,
            header_bar_y0 + header_bar_h,
            header_bar_h * 0.5,
            mix3(bar_strong, if light { [24.0; 3] } else { [242.0; 3] }, 0.55),
            0.92,
        );

        let rows_y0 = body_y0 + group_h + (body_h * 0.03).max(1.0);
        let rows_h = (body_y1 - rows_y0 - (body_h * 0.04).max(1.0)).max(6.0);
        let row_gap = (rows_h * 0.06).clamp(1.0, 4.0);
        let row_h = ((rows_h - row_gap * 2.0) / 3.0).max(2.0);
        let row_r = (row_h * 0.22).clamp(2.0, 6.0);
        let row_widths: [(f32, f32); 3] = [(0.62, 0.38), (0.50, 0.32), (0.56, 0.28)];
        for (idx, &(w_top, w_sub)) in row_widths.iter().enumerate() {
            let ry0 = rows_y0 + idx as f32 * (row_h + row_gap);
            let ry1 = ry0 + row_h;
            if idx == 0 {
                fill_rounded_rect(
                    pixels,
                    width,
                    height,
                    left_x0 - 2.0,
                    ry0,
                    left_x1 + 2.0,
                    ry1,
                    row_r,
                    row_selected,
                    1.0,
                );
                let pill_w = (pw * 0.008).clamp(1.5, 3.0);
                fill_rounded_rect(
                    pixels,
                    width,
                    height,
                    left_x0 - 1.5,
                    ry0 + row_h * 0.22,
                    left_x0 - 1.5 + pill_w,
                    ry1 - row_h * 0.22,
                    pill_w * 0.5,
                    accent,
                    0.95,
                );
            }
            let icon_s = (row_h * 0.58).clamp(3.0, 14.0);
            let ix0 = left_x0 + (pw * 0.015).clamp(2.0, 6.0);
            let iy0 = ry0 + (row_h - icon_s) * 0.5;
            fill_rounded_rect(
                pixels,
                width,
                height,
                ix0,
                iy0,
                ix0 + icon_s,
                iy0 + icon_s,
                (icon_s * 0.25).clamp(1.0, 3.5),
                if idx == 0 { glyph_bg_sel } else { glyph_bg },
                1.0,
            );
            let text_x = ix0 + icon_s + (pw * 0.024).clamp(3.0, 8.0);
            let avail = (left_x1 - text_x - 3.0).max(4.0);
            let bar1_h = (row_h * 0.22).clamp(1.5, 4.5);
            let bar2_h = (row_h * 0.16).clamp(1.2, 3.2);
            let bar1_y = ry0 + row_h * 0.26;
            let bar2_y = ry0 + row_h * 0.60;
            fill_rounded_rect(
                pixels,
                width,
                height,
                text_x,
                bar1_y,
                text_x + avail * w_top,
                bar1_y + bar1_h,
                bar1_h * 0.5,
                if idx == 0 {
                    mix3(bar_strong, if light { [30.0; 3] } else { [240.0; 3] }, 0.45)
                } else {
                    bar_strong
                },
                0.92,
            );
            fill_rounded_rect(
                pixels,
                width,
                height,
                text_x,
                bar2_y,
                text_x + avail * w_sub,
                bar2_y + bar2_h,
                bar2_h * 0.5,
                bar_muted,
                0.85,
            );
        }

        // 6. Right column: miniature window preview card.
        let right_x0 = split_x + inner_pad * 0.9;
        let right_x1 = (px1 - inner_pad).max(right_x0 + 8.0);
        let pcard_y0 = body_y0 + (body_h * 0.14).max(3.0);
        let pcard_y1 = (body_y1 - (body_h * 0.14).max(3.0)).max(pcard_y0 + 8.0);
        let pcard_r = (hf * 0.03).clamp(2.0, 7.0);
        fill_rounded_rect(
            pixels, width, height, right_x0, pcard_y0, right_x1, pcard_y1, pcard_r, preview_bg, 1.0,
        );
        stroke_rounded_rect(
            pixels,
            width,
            height,
            right_x0,
            pcard_y0,
            right_x1,
            pcard_y1,
            pcard_r,
            1.0,
            preview_border,
            1.0,
        );
        // Subtle window wireframe inside the right preview pane.
        let pcard_w = right_x1 - right_x0;
        let pcard_h = pcard_y1 - pcard_y0;
        let mini_w = (pcard_w * 0.42).clamp(10.0, 44.0);
        let mini_h = (mini_w * 0.72).min(pcard_h * 0.48).max(7.0);
        let mx0 = right_x0 + (pcard_w - mini_w) * 0.5;
        let my0 = pcard_y0 + (pcard_h - mini_h) * 0.5;
        let mr = (mini_h * 0.16).clamp(1.5, 4.0);
        stroke_rounded_rect(
            pixels,
            width,
            height,
            mx0,
            my0,
            mx0 + mini_w,
            my0 + mini_h,
            mr,
            1.3,
            bar_strong,
            0.78,
        );
        fill_rect(
            pixels,
            width,
            height,
            mx0 + 1.5,
            my0 + (mini_h * 0.28).max(2.0),
            mx0 + mini_w - 1.5,
            my0 + (mini_h * 0.28).max(2.0) + 1.2,
            bar_strong,
            0.65,
        );

        // 7. Footer bar: subtle brand indicator on left + accent action pill on right.
        let fdot = (footer_h * 0.36).clamp(3.0, 10.0);
        let fdot_y = footer_y0 + (footer_h - fdot) * 0.5;
        fill_rounded_rect(
            pixels,
            width,
            height,
            left_x0,
            fdot_y,
            left_x0 + fdot,
            fdot_y + fdot,
            (fdot * 0.28).clamp(1.0, 3.0),
            accent,
            0.85,
        );
        let flabel_h = (footer_h * 0.18).clamp(1.5, 3.5);
        let flabel_y = footer_y0 + (footer_h - flabel_h) * 0.5;
        fill_rounded_rect(
            pixels,
            width,
            height,
            left_x0 + fdot + (pw * 0.02).clamp(2.5, 6.0),
            flabel_y,
            left_x0 + fdot + (pw * 0.02).clamp(2.5, 6.0) + (pw * 0.14).max(12.0),
            flabel_y + flabel_h,
            flabel_h * 0.5,
            bar_muted,
            0.8,
        );

        let btn_w = (pw * 0.22).clamp(18.0, 82.0);
        let btn_h = (footer_h * 0.56).clamp(5.0, 22.0);
        let btn_x1 = px1 - inner_pad;
        let btn_x0 = btn_x1 - btn_w;
        let btn_y0 = footer_y0 + (footer_h - btn_h) * 0.5;
        let btn_r = (btn_h * 0.26).clamp(2.0, 6.0);
        fill_rounded_rect(
            pixels,
            width,
            height,
            btn_x0,
            btn_y0,
            btn_x1,
            btn_y0 + btn_h,
            btn_r,
            accent,
            1.0,
        );
        let btn_bar_h = (btn_h * 0.24).clamp(1.4, 3.5);
        let btn_bar_w = btn_w * 0.52;
        let btn_bar_x = btn_x0 + (btn_w - btn_bar_w) * 0.5;
        let btn_bar_y = btn_y0 + (btn_h - btn_bar_h) * 0.5;
        let btn_ink = if 0.299 * accent[0] + 0.587 * accent[1] + 0.114 * accent[2] > 186.0 {
            [24.0, 26.0, 30.0]
        } else {
            [255.0, 255.0, 255.0]
        };
        fill_rounded_rect(
            pixels,
            width,
            height,
            btn_bar_x,
            btn_bar_y,
            btn_bar_x + btn_bar_w,
            btn_bar_y + btn_bar_h,
            btn_bar_h * 0.5,
            btn_ink,
            0.9,
        );

        // 8. Native GDI text for the search bar prompt when the thumbnail is
        //    large enough to render readable typography.
        if width >= 120 && height >= 72 {
            let (face, search_prompt) = match locale {
                UiLocale::ZhCn => ("Microsoft YaHei UI", "搜索窗口或应用…"),
                UiLocale::En => ("Segoe UI", "Search windows or apps…"),
            };
            let search_text_x0 = (glass_cx + glass_r + (pw * 0.03).clamp(4.0, 10.0)).round() as i32;
            let search_text_rect = RECT {
                left: search_text_x0,
                top: (py0 + 2.0).round() as i32,
                right: (px1 - inner_pad).round() as i32,
                bottom: (search_y1 - 1.0).round() as i32,
            };
            let search_font_px = -((search_h * 0.37).round().clamp(9.0, 18.0) as i32);
            let search_color = if light {
                rgb_colorref([100, 110, 126])
            } else {
                rgb_colorref([156, 165, 182])
            };

            draw_gdi_labels(
                bitmap.handle(),
                face,
                &[(
                    search_prompt,
                    search_text_rect,
                    search_font_px,
                    FW_NORMAL.0 as i32,
                    search_color,
                )],
            );
            // GDI DrawTextW clears the alpha byte on pixels it touches.
            // Restore opaque alpha ONLY inside `search_text_rect` (which lies
            // strictly inside the opaque Launcher panel) so the outer margin,
            // drop shadow, and anti-aliased corners preserve premultiplied alpha.
            let rx0 = (search_text_rect.left.max(0) as u32).min(width);
            let ry0 = (search_text_rect.top.max(0) as u32).min(height);
            let rx1 = (search_text_rect.right.max(0) as u32).min(width);
            let ry1 = (search_text_rect.bottom.max(0) as u32).min(height);
            for y in ry0..ry1 {
                for x in rx0..rx1 {
                    let off = ((y * width + x) * 4) as usize;
                    pixels[off + 3] = 255;
                }
            }
        } else {
            // Tiny thumbnail fallback: clean search bar pill without text.
            let pill_x0 = glass_cx + glass_r + 3.0;
            let pill_h = (search_h * 0.24).clamp(1.5, 4.0);
            let pill_y0 = search_cy - pill_h * 0.5;
            fill_rounded_rect(
                pixels,
                width,
                height,
                pill_x0,
                pill_y0,
                (px1 - inner_pad * 2.0).max(pill_x0 + 6.0),
                pill_y0 + pill_h,
                pill_h * 0.5,
                bar_muted,
                0.75,
            );
        }

        Ok(bitmap)
    }

    /// Creates a restrained placeholder that fits the Shell's requested bounds.
    pub fn from_icon(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        Self::from_icon_with_aspect(icon, max_width, max_height, None)
    }

    /// Creates a placeholder sized to match `aspect` (the remote window's real
    /// aspect ratio when known, defaulting to 16:10), preventing Windows 11 DWM
    /// from stretching the real thumbnail into a mismatched placeholder box.
    pub fn from_icon_with_aspect(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        aspect: Option<(u32, u32)>,
    ) -> Result<Self> {
        Self::from_icon_with_background(icon, max_width, max_height, aspect, taskbar_background())
    }

    fn from_icon_with_background(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        aspect: Option<(u32, u32)>,
        background: [u8; 3],
    ) -> Result<Self> {
        let (width, height) = dimensions_for_aspect(max_width, max_height, aspect)?;
        let icon_width = icon.width() as usize;
        let icon_height = icon.height() as usize;
        let expected_length = icon_width
            .checked_mul(icon_height)
            .and_then(|length| length.checked_mul(4));

        if icon_width == 0 || icon_height == 0 || expected_length != Some(icon.rgba().len()) {
            return Err(Error::new(E_INVALIDARG, "Invalid preview icon dimensions"));
        }

        let (bitmap, bits) = Self::allocate(width, height)?;
        // SAFETY: CreateDIBSection succeeded. At 32 bits per pixel, every row is
        // DWORD aligned without padding, so this is the exact allocation size.
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(bits.cast::<u8>(), width as usize * height as usize * 4)
        };

        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[background[2], background[1], background[0], 255]);
        }

        let scale = (64.0 / icon_width.max(icon_height) as f64)
            .min((width / 2).max(1) as f64 / icon_width as f64)
            .min((height / 2).max(1) as f64 / icon_height as f64)
            .min(1.0);
        let drawn_width = (icon_width as f64 * scale).round().max(1.0) as u32;
        let drawn_height = (icon_height as f64 * scale).round().max(1.0) as u32;
        let left = (width - drawn_width) / 2;
        let top = (height - drawn_height) / 2;

        for y in 0..drawn_height {
            for x in 0..drawn_width {
                let source_x =
                    (f64::from(x) + 0.5) * icon_width as f64 / f64::from(drawn_width) - 0.5;
                let source_y =
                    (f64::from(y) + 0.5) * icon_height as f64 / f64::from(drawn_height) - 0.5;
                let pixel = sample_icon(icon, source_x, source_y, background);
                let offset = (((top + y) * width + left + x) * 4) as usize;
                pixels[offset..offset + 4].copy_from_slice(&pixel);
            }
        }

        Ok(bitmap)
    }

    fn allocate(width: u32, height: u32) -> Result<(Self, *mut u8)> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: both callers provide a bounded, nonempty top-down 32-bit DIB extent.
        let handle = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)? };
        Ok((Self { handle }, bits.cast::<u8>()))
    }

    pub fn handle(&self) -> HBITMAP {
        self.handle
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: this DIB is exclusively owned and never selected into a DC.
        unsafe {
            let _ = DeleteObject(self.handle.into());
        }
    }
}

#[cfg(test)]
fn dimensions(max_width: u32, max_height: u32) -> Result<(u32, u32)> {
    dimensions_for_aspect(max_width, max_height, None)
}

fn dimensions_for_aspect(
    max_width: u32,
    max_height: u32,
    aspect: Option<(u32, u32)>,
) -> Result<(u32, u32)> {
    if max_width == 0 || max_height == 0 {
        return Err(Error::new(E_INVALIDARG, "Preview bounds must be nonzero"));
    }

    let width = max_width.min(1024);
    let height = max_height.min(640);
    let (aw, ah) = aspect.filter(|&(w, h)| w > 0 && h > 0).unwrap_or((16, 10));

    let lhs = u64::from(width) * u64::from(ah);
    let rhs = u64::from(height) * u64::from(aw);
    Ok(if lhs <= rhs {
        let h = ((lhs / u64::from(aw)).max(1) as u32).min(height);
        (width, h)
    } else {
        let w = ((rhs / u64::from(ah)).max(1) as u32).min(width);
        (w, height)
    })
}

/// Interpolates premultiplied colors before compositing onto the opaque canvas,
/// so transparent icon edges do not introduce dark or colored fringes.
fn sample_icon(icon: &tauri::image::Image<'_>, x: f64, y: f64, background: [u8; 3]) -> [u8; 4] {
    let x = x.clamp(0.0, f64::from(icon.width() - 1));
    let y = y.clamp(0.0, f64::from(icon.height() - 1));
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(icon.width() - 1);
    let y1 = (y0 + 1).min(icon.height() - 1);
    let dx = x.fract();
    let dy = y.fract();
    let mut color = [0.0; 3];
    let mut alpha = 0.0;

    for (sx, sy, weight) in [
        (x0, y0, (1.0 - dx) * (1.0 - dy)),
        (x1, y0, dx * (1.0 - dy)),
        (x0, y1, (1.0 - dx) * dy),
        (x1, y1, dx * dy),
    ] {
        let offset = (sy as usize * icon.width() as usize + sx as usize) * 4;
        let rgba = &icon.rgba()[offset..offset + 4];
        let weighted_alpha = f64::from(rgba[3]) / 255.0 * weight;
        alpha += weighted_alpha;

        for channel in 0..3 {
            color[channel] += f64::from(rgba[channel]) * weighted_alpha;
        }
    }

    let rgb: [u8; 3] = std::array::from_fn(|channel| {
        (color[channel] + f64::from(background[channel]) * (1.0 - alpha)).round() as u8
    });

    // The canvas is opaque; its BGRA representation is also premultiplied.
    [rgb[2], rgb[1], rgb[0], 255]
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] * (1.0 - t) + b[0] * t,
        a[1] * (1.0 - t) + b[1] * t,
        a[2] * (1.0 - t) + b[2] * t,
    ]
}

fn rgb_colorref(rgb: [u8; 3]) -> COLORREF {
    COLORREF(u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16))
}

fn blend_pixel(pixels: &mut [u8], width: u32, x: u32, y: u32, rgb: [f32; 3], alpha: f32) {
    let sa = alpha.clamp(0.0, 1.0);
    if sa <= 0.001 {
        return;
    }
    let off = ((y * width + x) * 4) as usize;
    let dst = &mut pixels[off..off + 4];
    let inv = 1.0 - sa;
    let da = f32::from(dst[3]) / 255.0;
    let out_a = (sa + da * inv).clamp(0.0, 1.0);
    let out_a_u8 = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    let cap = f32::from(out_a_u8);
    dst[0] = (f32::from(dst[0]) * inv + rgb[2] * sa)
        .round()
        .clamp(0.0, cap) as u8;
    dst[1] = (f32::from(dst[1]) * inv + rgb[1] * sa)
        .round()
        .clamp(0.0, cap) as u8;
    dst[2] = (f32::from(dst[2]) * inv + rgb[0] * sa)
        .round()
        .clamp(0.0, cap) as u8;
    dst[3] = out_a_u8;
}

fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let r = r.min(hx).min(hy).max(0.0);
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [f32; 3],
    alpha: f32,
) {
    let ix0 = x0.floor().max(0.0) as u32;
    let iy0 = y0.floor().max(0.0) as u32;
    let ix1 = (x1.ceil().max(0.0) as u32).min(width);
    let iy1 = (y1.ceil().max(0.0) as u32).min(height);
    for y in iy0..iy1 {
        let cov_y = ((y as f32 + 1.0).min(y1) - (y as f32).max(y0)).clamp(0.0, 1.0);
        if cov_y <= 0.0 {
            continue;
        }
        for x in ix0..ix1 {
            let cov_x = ((x as f32 + 1.0).min(x1) - (x as f32).max(x0)).clamp(0.0, 1.0);
            if cov_x > 0.0 {
                blend_pixel(pixels, width, x, y, rgb, alpha * cov_x * cov_y);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rounded_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    rgb: [f32; 3],
    alpha: f32,
) {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.0);
    let hy = ((y1 - y0) * 0.5).max(0.0);
    if hx <= 0.0 || hy <= 0.0 {
        return;
    }
    let ix0 = (x0.floor() - 1.0).max(0.0) as u32;
    let iy0 = (y0.floor() - 1.0).max(0.0) as u32;
    let ix1 = ((x1.ceil() + 1.0).max(0.0) as u32).min(width);
    let iy1 = ((y1.ceil() + 1.0).max(0.0) as u32).min(height);
    for y in iy0..iy1 {
        let py = y as f32 + 0.5 - cy;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5 - cx;
            let d = sd_rounded_box(px, py, hx, hy, radius);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_pixel(pixels, width, x, y, rgb, alpha * cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    stroke: f32,
    rgb: [f32; 3],
    alpha: f32,
) {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.0);
    let hy = ((y1 - y0) * 0.5).max(0.0);
    let half_stroke = stroke * 0.5;
    let ix0 = (x0.floor() - stroke - 1.0).max(0.0) as u32;
    let iy0 = (y0.floor() - stroke - 1.0).max(0.0) as u32;
    let ix1 = ((x1.ceil() + stroke + 1.0).max(0.0) as u32).min(width);
    let iy1 = ((y1.ceil() + stroke + 1.0).max(0.0) as u32).min(height);
    for y in iy0..iy1 {
        let py = y as f32 + 0.5 - cy;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5 - cx;
            let d = sd_rounded_box(
                px,
                py,
                hx - half_stroke,
                hy - half_stroke,
                (radius - half_stroke).max(0.0),
            )
            .abs()
                - half_stroke;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_pixel(pixels, width, x, y, rgb, alpha * cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_shadow_rounded_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    blur: f32,
    alpha: f32,
) {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.0);
    let hy = ((y1 - y0) * 0.5).max(0.0);
    let blur = blur.max(1.0);
    let ix0 = (x0 - blur - 1.0).floor().max(0.0) as u32;
    let iy0 = (y0 - blur - 1.0).floor().max(0.0) as u32;
    let ix1 = ((x1 + blur + 1.0).ceil().max(0.0) as u32).min(width);
    let iy1 = ((y1 + blur + 1.0).ceil().max(0.0) as u32).min(height);
    for y in iy0..iy1 {
        let py = y as f32 + 0.5 - cy;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5 - cx;
            let d = sd_rounded_box(px, py, hx, hy, radius);
            if d <= blur {
                let t = (1.0 - (d.max(0.0) / blur)).clamp(0.0, 1.0);
                blend_pixel(pixels, width, x, y, [0.0, 0.0, 0.0], alpha * t * t);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_magnifying_glass(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    stroke: f32,
    rgb: [f32; 3],
) {
    let half_s = stroke * 0.5;
    let hx0 = cx + radius * 0.68;
    let hy0 = cy + radius * 0.68;
    let hx1 = cx + radius * 1.42;
    let hy1 = cy + radius * 1.42;
    let dx = hx1 - hx0;
    let dy = hy1 - hy0;
    let len_sq = (dx * dx + dy * dy).max(0.001);

    let ix0 = (cx - radius - stroke - 1.0).floor().max(0.0) as u32;
    let iy0 = (cy - radius - stroke - 1.0).floor().max(0.0) as u32;
    let ix1 = ((hx1 + stroke + 1.0).ceil().max(0.0) as u32).min(width);
    let iy1 = ((hy1 + stroke + 1.0).ceil().max(0.0) as u32).min(height);

    for y in iy0..iy1 {
        let py = y as f32 + 0.5;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5;
            let d_ring = ((px - cx).hypot(py - cy) - radius).abs() - half_s;
            let t = (((px - hx0) * dx + (py - hy0) * dy) / len_sq).clamp(0.0, 1.0);
            let d_handle = (px - (hx0 + dx * t)).hypot(py - (hy0 + dy * t)) - half_s * 1.05;
            let cov = (0.5 - d_ring.min(d_handle)).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_pixel(pixels, width, x, y, rgb, cov);
            }
        }
    }
}

fn blit_icon_onto_bgra(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    icon: &tauri::image::Image<'_>,
    dst_x: u32,
    dst_y: u32,
    edge: u32,
) {
    let iw = icon.width();
    let ih = icon.height();
    if iw == 0 || ih == 0 || edge == 0 || icon.rgba().len() != (iw * ih * 4) as usize {
        return;
    }
    for y in 0..edge {
        let ty = dst_y + y;
        if ty >= height {
            break;
        }
        let sy = (f64::from(y) + 0.5) * f64::from(ih) / f64::from(edge) - 0.5;
        let y0 = sy.clamp(0.0, f64::from(ih - 1)).floor() as u32;
        let y1 = (y0 + 1).min(ih - 1);
        let fy = sy.clamp(0.0, f64::from(ih - 1)).fract();
        for x in 0..edge {
            let tx = dst_x + x;
            if tx >= width {
                break;
            }
            let sx = (f64::from(x) + 0.5) * f64::from(iw) / f64::from(edge) - 0.5;
            let x0 = sx.clamp(0.0, f64::from(iw - 1)).floor() as u32;
            let x1 = (x0 + 1).min(iw - 1);
            let fx = sx.clamp(0.0, f64::from(iw - 1)).fract();

            let mut col = [0.0f64; 3];
            let mut alpha = 0.0f64;
            for (ix, iy, w) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x1, y0, fx * (1.0 - fy)),
                (x0, y1, (1.0 - fx) * fy),
                (x1, y1, fx * fy),
            ] {
                let off = (iy as usize * iw as usize + ix as usize) * 4;
                let rgba = &icon.rgba()[off..off + 4];
                let wa = f64::from(rgba[3]) / 255.0 * w;
                alpha += wa;
                for c in 0..3 {
                    col[c] += f64::from(rgba[c]) * wa;
                }
            }
            if alpha > 0.002 {
                let off = ((ty * width + tx) * 4) as usize;
                let inv = 1.0 - alpha;
                pixels[off] = (f64::from(pixels[off]) * inv + col[2])
                    .round()
                    .clamp(0.0, 255.0) as u8;
                pixels[off + 1] = (f64::from(pixels[off + 1]) * inv + col[1])
                    .round()
                    .clamp(0.0, 255.0) as u8;
                pixels[off + 2] = (f64::from(pixels[off + 2]) * inv + col[0])
                    .round()
                    .clamp(0.0, 255.0) as u8;
                pixels[off + 3] = 255;
            }
        }
    }
}

fn draw_gdi_labels(bitmap: HBITMAP, face: &str, labels: &[(&str, RECT, i32, i32, COLORREF)]) {
    let face_w: Vec<u16> = face.encode_utf16().chain(Some(0)).collect();
    // SAFETY: draws UTF-16 text into our exclusively owned 32-bit DIB via a
    // private memory DC, restoring and freeing all GDI handles before return.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return;
        }
        let prev_bmp = SelectObject(dc, HGDIOBJ(bitmap.0));
        let _ = SetBkMode(dc, TRANSPARENT);
        for &(text, rect, font_px, weight, color) in labels {
            if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
                continue;
            }
            let font = CreateFontW(
                font_px,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                PCWSTR(face_w.as_ptr()),
            );
            if !font.is_invalid() {
                let prev_font = SelectObject(dc, HGDIOBJ(font.0));
                let _ = SetTextColor(dc, color);
                let mut wide_text: Vec<u16> = text.encode_utf16().collect();
                let mut draw_rect = rect;
                let _ = DrawTextW(
                    dc,
                    &mut wide_text,
                    &mut draw_rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                );
                let _ = SelectObject(dc, prev_font);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }
        let _ = SelectObject(dc, prev_bmp);
        let _ = DeleteDC(dc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DIBSECTION, DeleteDC, GetDIBits, GetObjectW,
    };

    #[test]
    fn preview_respects_shell_bounds_and_allocation_limit() {
        for (bounds, expected) in [
            ((320, 200), (320, 200)),
            ((320, 100), (160, 100)),
            ((100, 200), (100, 62)),
            ((u32::MAX, u32::MAX), (1024, 640)),
            ((1, 1), (1, 1)),
            ((1, 200), (1, 1)),
            ((200, 1), (1, 1)),
        ] {
            assert_eq!(dimensions(bounds.0, bounds.1).unwrap(), expected);
        }

        assert!(dimensions(0, 100).is_err());
        assert!(dimensions(100, 0).is_err());
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((1000, 1000))).unwrap(),
            (240, 240)
        );
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((1920, 1080))).unwrap(),
            (400, 225)
        );
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((900, 1600))).unwrap(),
            (135, 240)
        );
    }

    #[test]
    fn transparent_icon_edges_do_not_bleed_color_into_preview() {
        let icon = tauri::image::Image::new_owned(vec![255, 0, 0, 0, 0, 0, 0, 255], 2, 1);

        assert_eq!(
            sample_icon(&icon, 0.0, 0.0, LIGHT_BACKGROUND),
            [252, 250, 248, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.5, 0.0, LIGHT_BACKGROUND),
            [126, 125, 124, 255]
        );
        assert_eq!(
            sample_icon(&icon, 1.0, 0.0, LIGHT_BACKGROUND),
            [0, 0, 0, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.0, 0.0, DARK_BACKGROUND),
            [32, 32, 32, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.5, 0.0, DARK_BACKGROUND),
            [16, 16, 16, 255]
        );
    }

    #[test]
    fn placeholder_background_follows_light_and_dark_taskbar_themes() {
        assert_eq!(background_for_light_theme(true), LIGHT_BACKGROUND);
        assert_eq!(background_for_light_theme(false), DARK_BACKGROUND);

        let icon = tauri::image::Image::new_owned(vec![20, 40, 60, 255], 1, 1);
        let dark = Bitmap::from_icon_with_background(&icon, 16, 10, None, DARK_BACKGROUND).unwrap();
        let mut dib = DIBSECTION::default();
        // SAFETY: dark owns a live DIB for the readback below.
        unsafe {
            assert_eq!(
                GetObjectW(
                    dark.handle().into(),
                    size_of::<DIBSECTION>() as i32,
                    Some((&mut dib as *mut DIBSECTION).cast()),
                ),
                size_of::<DIBSECTION>() as i32
            );
            let pixels = std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 16 * 10 * 4);
            assert_eq!(&pixels[..4], &[32, 32, 32, 255]);
        }
    }

    #[test]
    fn actual_portrait_thumbnail_fits_shell_bounds_and_preserves_image_pixels() {
        let image = tauri::image::Image::new_owned(
            [[30, 10, 5, 255].repeat(4), [81, 37, 22, 255].repeat(4)].concat(),
            2,
            4,
        );
        for (bound, w, h) in [(100, 2, 4), (2, 1, 2)] {
            let bitmap = Bitmap::from_thumbnail(&image, bound, bound).unwrap();
            let mut dib = DIBSECTION::default();
            // SAFETY: the owning bitmap outlives the metadata query and pixel read.
            unsafe {
                assert_eq!(
                    GetObjectW(
                        bitmap.handle().into(),
                        size_of::<DIBSECTION>() as i32,
                        Some((&mut dib as *mut DIBSECTION).cast())
                    ),
                    size_of::<DIBSECTION>() as i32
                );
                assert_eq!((dib.dsBm.bmWidth, dib.dsBm.bmHeight), (w, h));
                let pixels =
                    std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), (w * h * 4) as usize);
                assert_eq!(&pixels[..4], &[5, 10, 30, 255]);
                assert_eq!(&pixels[pixels.len() - 4..], &[22, 37, 81, 255]);
            }
        }
        assert!(Bitmap::from_thumbnail(&image, 0, 10).is_err());

        let hidpi = tauri::image::Image::new_owned([40, 80, 120, 255].repeat(640 * 360), 640, 360);
        let scaled = Bitmap::from_thumbnail(&hidpi, 200, 150).unwrap();
        let mut dib = DIBSECTION::default();
        // SAFETY: scaled owns its DIB for the metadata and pixel check below.
        unsafe {
            assert_eq!(
                GetObjectW(
                    scaled.handle().into(),
                    size_of::<DIBSECTION>() as i32,
                    Some((&mut dib as *mut DIBSECTION).cast())
                ),
                size_of::<DIBSECTION>() as i32
            );
            assert_eq!((dib.dsBm.bmWidth, dib.dsBm.bmHeight), (200, 113));
            let pixels = std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 200 * 113 * 4);
            assert_eq!(&pixels[..4], &[120, 80, 40, 255]);
        }
    }

    #[test]
    fn native_bitmap_has_top_down_bgra_pixels() {
        let icon = tauri::image::Image::new_owned(vec![20, 40, 60, 255, 70, 90, 110, 255], 1, 2);
        let bitmap =
            Bitmap::from_icon_with_background(&icon, 16, 10, None, LIGHT_BACKGROUND).unwrap();
        let mut dib = DIBSECTION::default();

        // SAFETY: bitmap owns a live DIB; dib is sized for the queried metadata.
        let bytes = unsafe {
            GetObjectW(
                bitmap.handle().into(),
                size_of::<DIBSECTION>() as i32,
                Some((&mut dib as *mut DIBSECTION).cast()),
            )
        };

        assert_eq!(bytes as usize, size_of::<DIBSECTION>());
        assert_eq!(dib.dsBmih.biWidth, 16);
        // GetObject normalizes this height to positive even for a top-down DIB
        // (Microsoft KB186586). Verify orientation through GDI readback below.
        assert_eq!(dib.dsBmih.biHeight, 10);
        assert_eq!(dib.dsBmih.biBitCount, 32);
        // SAFETY: the live bitmap owns 16 × 10 tightly packed 32-bit pixels.
        let pixels =
            unsafe { std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 16 * 10 * 4) };
        assert_eq!(&pixels[..4], &[252, 250, 248, 255]);
        let center = (4 * 16 + 7) * 4;
        assert_eq!(&pixels[center..center + 4], &[60, 40, 20, 255]);

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 16,
                biHeight: -10,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut top_down_pixels = [0u8; 16 * 10 * 4];
        // SAFETY: the private memory DC and live, unselected bitmap stay on this
        // thread. The output buffer exactly fits the requested top-down image.
        let rows = unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let rows = GetDIBits(
                dc,
                bitmap.handle(),
                0,
                10,
                Some(top_down_pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            rows
        };

        assert_eq!(rows, 10);
        // Different upper/lower colors detect inverted storage. GDI's BI_RGB
        // conversion does not promise to preserve the otherwise unused alpha.
        assert_eq!(&top_down_pixels[center..center + 3], &[60, 40, 20]);
        let below = center + 16 * 4;
        assert_eq!(&top_down_pixels[below..below + 3], &[110, 90, 70]);
    }

    #[test]
    fn launcher_card_renders_transparent_premultiplied_dark_and_light_previews() {
        let icon =
            crate::icons::render_remote_mark(&crate::profiles::RemoteAppearance::default(), 64);
        let accent = crate::profiles::RemoteAppearance::default().color_rgb();
        for &(light, w, h, locale) in &[
            (false, 400u32, 250u32, UiLocale::ZhCn),
            (true, 400, 250, UiLocale::ZhCn),
            (false, 200, 125, UiLocale::En),
            (false, 80, 50, UiLocale::ZhCn),
        ] {
            let bmp =
                Bitmap::from_launcher_card_for_theme(&icon, accent, locale, w, h, light).unwrap();
            let mut dib = DIBSECTION::default();
            // SAFETY: bmp owns a live DIB for this synchronous metadata & pixel check.
            unsafe {
                assert_eq!(
                    GetObjectW(
                        bmp.handle().into(),
                        size_of::<DIBSECTION>() as i32,
                        Some((&mut dib as *mut DIBSECTION).cast()),
                    ),
                    size_of::<DIBSECTION>() as i32
                );
                assert_eq!((dib.dsBm.bmWidth as u32, dib.dsBm.bmHeight as u32), (w, h));
                let pixels =
                    std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), (w * h * 4) as usize);
                // Outer corners stay completely transparent (no opaque backdrop box).
                assert_eq!(&pixels[..4], &[0, 0, 0, 0]);
                // Panel center stays opaque (including after GDI DrawTextW).
                let center = (((h / 2) * w + (w / 2)) * 4) as usize;
                assert_eq!(pixels[center + 3], 255);
                // Every pixel satisfies strict premultiplied PBGRA (B, G, R <= A).
                assert!(
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|px| px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3])
                );
            }
        }
    }
}
