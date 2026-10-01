//! Small pixel oracle shared by latency probes; never performs file IO while matching.
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::BufReader, path::Path};

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Rect {
    pub fn parse(value: &str) -> Result<Self> {
        let values = value
            .split(',')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(values.len() == 4, "ROI requires left,top,right,bottom");
        let rect = Self {
            left: values[0],
            top: values[1],
            right: values[2],
            bottom: values[3],
        };
        ensure!(
            rect.right > rect.left && rect.bottom > rect.top,
            "ROI must be nonempty"
        );
        Ok(rect)
    }
    fn contains(self, x: u32, y: u32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

pub struct PixelOracle {
    pub width: u32,
    pub height: u32,
    pub roi: Rect,
    expected: Vec<u8>,
    excluded: Option<Rect>,
}

pub fn read_png(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(BufReader::new(File::open(path).context("open APP PNG")?));
    let mut reader = decoder.read_info()?;
    let mut bytes = vec![
        0;
        reader
            .output_buffer_size()
            .context("image exceeds decoder limits")?
    ];
    let info = reader.next_frame(&mut bytes)?;
    ensure!(
        info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
        "image must be an 8-bit RGBA PNG from the APP client"
    );
    bytes.truncate(info.buffer_size());
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok((info.width, info.height, bytes))
}

impl PixelOracle {
    pub fn from_png(path: &Path, roi: Rect, excluded: Option<Rect>) -> Result<Self> {
        let (width, height, bytes) = read_png(path)?;
        Self::new(width, height, roi, excluded, bytes)
    }
    pub fn new(
        width: u32,
        height: u32,
        roi: Rect,
        excluded: Option<Rect>,
        expected: Vec<u8>,
    ) -> Result<Self> {
        ensure!(
            roi.right <= width && roi.bottom <= height,
            "ROI exceeds template dimensions"
        );
        ensure!(
            expected.len() == width as usize * height as usize * 4,
            "invalid template pixels"
        );
        let value = Self {
            width,
            height,
            roi,
            expected,
            excluded,
        };
        ensure!(
            value.dark_pixels() >= 40,
            "template ROI does not contain enough text pixels"
        );
        Ok(value)
    }
    fn ignored(&self, x: u32, y: u32, caret: Option<Rect>) -> bool {
        self.excluded.is_some_and(|rect| rect.contains(x, y))
            || caret.is_some_and(|rect| rect.contains(x, y))
    }
    pub fn dark_pixels(&self) -> usize {
        let mut dark = 0;
        for y in self.roi.top..self.roi.bottom {
            for x in self.roi.left..self.roi.right {
                let at = (y as usize * self.width as usize + x as usize) * 4;
                if !self.ignored(x, y, None)
                    && self.expected[at..at + 3].iter().any(|value| *value < 128)
                {
                    dark += 1;
                }
            }
        }
        dark
    }
    pub fn matches(&self, width: u32, height: u32, bgra: &[u8], caret: Option<Rect>) -> bool {
        if width != self.width || height != self.height || bgra.len() != self.expected.len() {
            return false;
        }
        for y in self.roi.top..self.roi.bottom {
            for x in self.roi.left..self.roi.right {
                if self.ignored(x, y, caret) {
                    continue;
                }
                let at = (y as usize * width as usize + x as usize) * 4;
                if bgra[at..at + 3] != self.expected[at..at + 3] {
                    return false;
                }
            }
        }
        true
    }
    pub fn is_blank(&self, width: u32, height: u32, bgra: &[u8], caret: Option<Rect>) -> bool {
        if width != self.width || height != self.height || bgra.len() != self.expected.len() {
            return false;
        }
        for y in self.roi.top..self.roi.bottom {
            for x in self.roi.left..self.roi.right {
                if self.ignored(x, y, caret) {
                    continue;
                }
                let at = (y as usize * width as usize + x as usize) * 4;
                if bgra[at..at + 3].iter().any(|value| *value < 245) {
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn oracle() -> PixelOracle {
        let mut pixels = vec![255; 20 * 10 * 4];
        for y in 1..9 {
            for x in 1..8 {
                let at = (y * 20 + x) * 4;
                pixels[at..at + 3].fill(0);
            }
        }
        PixelOracle::new(
            20,
            10,
            Rect {
                left: 0,
                top: 0,
                right: 20,
                bottom: 10,
            },
            None,
            pixels,
        )
        .unwrap()
    }
    #[test]
    fn partial_glyph_does_not_pass_just_because_pixels_changed() {
        let oracle = oracle();
        let mut partial = oracle.expected.clone();
        for y in 1..9 {
            let at = (y * 20 + 6) * 4;
            partial[at..at + 8].fill(255);
        }
        assert!(!oracle.matches(20, 10, &partial, None));
        assert!(!oracle.is_blank(20, 10, &partial, None));
        assert!(oracle.matches(20, 10, &oracle.expected, None));
    }
    #[test]
    fn caret_and_alpha_do_not_change_glyph_match() {
        let oracle = oracle();
        let mut actual = oracle.expected.clone();
        for pixel in actual.as_chunks_mut::<4>().0 {
            pixel[3] = 0;
        }
        for y in 0..10 {
            let at = (y * 20 + 16) * 4;
            actual[at..at + 3].fill(0);
        }
        assert!(!oracle.matches(20, 10, &actual, None));
        assert!(oracle.matches(
            20,
            10,
            &actual,
            Some(Rect {
                left: 16,
                top: 0,
                right: 17,
                bottom: 10
            })
        ));
    }
}
