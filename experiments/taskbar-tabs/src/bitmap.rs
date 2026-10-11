use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use windows::Win32::Graphics::Gdi::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub width: i32,
    pub height: i32,
    pub bgra: String,
}

pub struct Bitmap(pub HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

impl Image {
    pub fn pixels(&self) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            self.width > 0 && self.height > 0 && self.width <= 1024 && self.height <= 768,
            "bounded bitmap"
        );
        let pixels = STANDARD.decode(&self.bgra)?;
        anyhow::ensure!(
            pixels.len() == self.width as usize * self.height as usize * 4,
            "bitmap size mismatch"
        );
        Ok(pixels)
    }
    pub fn bitmap(&self) -> anyhow::Result<Bitmap> {
        let pixels = self.pixels()?;
        unsafe {
            let info = info(self.width, self.height);
            let mut bits = std::ptr::null_mut();
            let bitmap = Bitmap(CreateDIBSection(
                None,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?);
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            Ok(bitmap)
        }
    }
}

fn info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Reads an owned copy while the caller's bitmap is still valid; no borrowed handles escape.
/// # Safety
/// The bitmap must remain valid and unselected in a DC for the entire call.
pub unsafe fn copy(bitmap: HBITMAP) -> anyhow::Result<Image> {
    unsafe {
        let mut object = BITMAP::default();
        anyhow::ensure!(
            GetObjectW(
                bitmap.into(),
                size_of::<BITMAP>() as i32,
                Some((&mut object as *mut BITMAP).cast())
            ) != 0,
            "GetObject"
        );
        let width = object.bmWidth;
        let height = object.bmHeight.abs();
        anyhow::ensure!(
            width > 0 && height > 0 && width <= 1024 && height <= 768,
            "bounded capture"
        );
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info(width, height),
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        anyhow::ensure!(lines == height, "GetDIBits");
        Ok(Image {
            width,
            height,
            bgra: STANDARD.encode(pixels),
        })
    }
}

pub fn fixture_image(tab: usize, generation: u32, width: i32, height: i32) -> Image {
    let colors = [[60, 70, 210], [80, 175, 55], [205, 110, 55]];
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            let stripe = ((x / 12 + y / 12 + generation as i32) % 2) == 0;
            let c = colors[tab % 3];
            for n in 0..3 {
                pixels[i + n] = if stripe { c[n] } else { c[n] / 2 };
            }
            pixels[i + 3] = 255;
        }
    }
    Image {
        width,
        height,
        bgra: STANDARD.encode(pixels),
    }
}
