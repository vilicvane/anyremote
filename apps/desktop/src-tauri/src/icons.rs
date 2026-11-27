//! Native app artwork. Only presented remote windows carry the AnyRemote badge.
use image::{RgbaImage, imageops};
use tauri::image::Image;

pub fn fallback() -> tauri::image::Image<'static> {
    tauri::include_image!("icons/remote-window.png")
}

pub fn brand() -> tauri::image::Image<'static> {
    tauri::include_image!("icons/128x128.png")
}

/// Composite onto an owned copy. Launcher results and previews share the
/// original remote artwork, including its alpha channel and padding.
pub fn mapped(source: &Image<'_>) -> Option<Image<'static>> {
    let (w, h) = (source.width(), source.height());
    if !(1..=1024).contains(&w)
        || !(1..=1024).contains(&h)
        || source.rgba().len() != (w * h * 4) as usize
    {
        return None;
    }
    let mut canvas = RgbaImage::from_raw(w, h, source.rgba().to_vec())?;
    let mark = brand();
    let mark = image::ImageBuffer::from_raw(mark.width(), mark.height(), mark.rgba())?;
    let edge = (w.min(h) * 7).div_ceil(16);
    let badge = imageops::resize(&mark, edge, edge, imageops::FilterType::Triangle);
    imageops::overlay(&mut canvas, &badge, (w - edge).into(), (h - edge).into());
    Some(Image::new_owned(canvas.into_raw(), w, h))
}

pub fn mapped_application(id: &str) -> Image<'static> {
    mapped(&application(id)).expect("embedded application icon has valid RGBA pixels")
}

pub fn application(id: &str) -> tauri::image::Image<'static> {
    match id {
        "code" => tauri::include_image!("../public/app-icons/code.png"),
        "edge" => tauri::include_image!("../public/app-icons/edge.png"),
        "music" => tauri::include_image!("../public/app-icons/music.png"),
        "terminal" => tauri::include_image!("../public/app-icons/terminal.png"),
        "files" => tauri::include_image!("../public/app-icons/files.png"),
        "design" => tauri::include_image!("../public/app-icons/design.png"),
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_badge_preserves_pixels_outside_its_corner_and_updates_with_the_source() {
        for (w, h) in [(16, 16), (24, 24), (32, 32), (48, 48), (64, 40), (256, 256)] {
            let edge = (w.min(h) * 7u32).div_ceil(16);
            for base in [[238, 120, 4, 255], [111, 99, 77, 0]] {
                let rgba = base.repeat((w * h) as usize);
                let source = Image::new(&rgba, w, h);
                let result = mapped(&source).unwrap();
                for y in 0..h {
                    for x in 0..w {
                        let i = ((y * w + x) * 4) as usize;
                        if x < w - edge || y < h - edge {
                            assert_eq!(result.rgba()[i..i + 4], base);
                        }
                    }
                }
                let center = (((h - edge / 2) * w + w - edge / 2) * 4) as usize;
                assert_ne!(result.rgba()[center..center + 4], base);
                assert_eq!(result.rgba()[center + 3], 255);
            }
        }
        assert!(mapped(&Image::new(&[], 2, 2)).is_none());
    }
}
