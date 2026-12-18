use anyhow::{Context, Result, bail, ensure};
use anyremote_session::exchange::{MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS_RGBA};
use std::io::Cursor;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BITMAPV5HEADER_SIZE: usize = 124;
const LCS_SRGB: u32 = 0x7352_4742;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardImage {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    pub rgba: Vec<u8>,
}

pub(crate) fn decode_png(bytes: &[u8]) -> Result<ClipboardImage> {
    ensure!(
        (1..=MAX_IMAGE_BYTES).contains(&(bytes.len() as u64)),
        "clipboard PNG byte size out of range"
    );

    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: MAX_IMAGE_PIXELS_RGBA as usize,
        },
    );
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );

    let mut reader = decoder
        .read_info()
        .context("invalid clipboard PNG header")?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    ensure!(
        (1..=MAX_IMAGE_DIMENSION).contains(&width) && (1..=MAX_IMAGE_DIMENSION).contains(&height),
        "clipboard PNG dimensions out of range"
    );

    let expected_rgba = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .context("clipboard PNG size overflow")?;
    ensure!(
        expected_rgba <= MAX_IMAGE_PIXELS_RGBA,
        "clipboard PNG pixel count exceeds limit"
    );

    let buf_size = reader.output_buffer_size();
    ensure!(
        buf_size <= MAX_IMAGE_PIXELS_RGBA as usize,
        "clipboard PNG decoded buffer exceeds limit"
    );
    let mut raw = vec![0u8; buf_size];
    let out = reader
        .next_frame(&mut raw)
        .context("corrupt clipboard PNG image data")?;
    let slice = &raw[..out.buffer_size()];

    let rgba = match (out.color_type, out.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => {
            ensure!(
                slice.len() == expected_rgba as usize,
                "unexpected RGBA PNG frame length"
            );
            slice.to_vec()
        }
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => {
            ensure!(
                slice.len() == (width as usize) * (height as usize) * 2,
                "unexpected GrayscaleAlpha PNG frame length"
            );
            let mut rgba = Vec::with_capacity(expected_rgba as usize);
            for ga in slice.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            rgba
        }
        other => bail!("unsupported decoded PNG pixel format: {other:?}"),
    };

    Ok(ClipboardImage {
        width,
        height,
        png: bytes.to_vec(),
        rgba,
    })
}

pub(crate) fn encode_png(width: u32, height: u32, rgba: Vec<u8>) -> Result<ClipboardImage> {
    ensure!(
        (1..=MAX_IMAGE_DIMENSION).contains(&width) && (1..=MAX_IMAGE_DIMENSION).contains(&height),
        "clipboard image dimensions out of range"
    );
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .context("clipboard image size overflow")?;
    ensure!(
        expected <= MAX_IMAGE_PIXELS_RGBA && rgba.len() == expected as usize,
        "invalid RGBA pixel buffer length"
    );

    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().context("write PNG header")?;
        writer
            .write_image_data(&rgba)
            .context("encode clipboard PNG")?;
    }
    ensure!(
        (1..=MAX_IMAGE_BYTES).contains(&(png.len() as u64)),
        "encoded clipboard PNG exceeds byte limit"
    );

    Ok(ClipboardImage {
        width,
        height,
        png,
        rgba,
    })
}

pub(crate) fn decode_dib(dib: &[u8]) -> Result<ClipboardImage> {
    ensure!(dib.len() >= 40, "clipboard DIB header truncated");
    let header_size = read_u32(dib, 0)? as usize;
    ensure!(
        (40..=dib.len()).contains(&header_size),
        "invalid clipboard DIB header size"
    );

    let raw_width = read_i32(dib, 4)?;
    let raw_height = read_i32(dib, 8)?;
    let planes = read_u16(dib, 12)?;
    let bpp = read_u16(dib, 14)?;
    let compression = read_u32(dib, 16)?;
    let clr_used = read_u32(dib, 32)? as usize;

    ensure!(
        raw_width > 0
            && (raw_width as u32) <= MAX_IMAGE_DIMENSION
            && raw_height != 0
            && raw_height != i32::MIN
            && raw_height.unsigned_abs() <= MAX_IMAGE_DIMENSION
            && planes == 1,
        "unsupported clipboard DIB dimensions"
    );

    let width = raw_width as u32;
    let height = raw_height.unsigned_abs();
    let top_down = raw_height < 0;
    let expected_rgba = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .context("clipboard DIB size overflow")?;
    ensure!(
        expected_rgba <= MAX_IMAGE_PIXELS_RGBA,
        "clipboard DIB pixel count exceeds limit"
    );

    let mut rgba = vec![0u8; expected_rgba as usize];

    match (bpp, compression) {
        (32, BI_RGB | BI_BITFIELDS) => {
            let (masks, pixels_offset) = if compression == BI_BITFIELDS {
                if header_size >= 56 {
                    let masks = (
                        read_u32(dib, 40)?,
                        read_u32(dib, 44)?,
                        read_u32(dib, 48)?,
                        read_u32(dib, 52)?,
                    );
                    (
                        masks,
                        header_size
                            .checked_add(clr_used.checked_mul(4).context("DIB palette overflow")?)
                            .context("DIB offset overflow")?,
                    )
                } else if header_size >= 52 {
                    let masks = (
                        read_u32(dib, 40)?,
                        read_u32(dib, 44)?,
                        read_u32(dib, 48)?,
                        0,
                    );
                    (
                        masks,
                        header_size
                            .checked_add(clr_used.checked_mul(4).context("DIB palette overflow")?)
                            .context("DIB offset overflow")?,
                    )
                } else {
                    ensure!(dib.len() >= header_size + 12, "DIB bitfields truncated");
                    let masks = (
                        read_u32(dib, header_size)?,
                        read_u32(dib, header_size + 4)?,
                        read_u32(dib, header_size + 8)?,
                        0,
                    );
                    (masks, header_size + 12)
                }
            } else {
                (
                    (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000),
                    header_size
                        .checked_add(clr_used.checked_mul(4).context("DIB palette overflow")?)
                        .context("DIB offset overflow")?,
                )
            };

            let row_bytes = (width as usize) * 4;
            let needed = pixels_offset
                .checked_add(
                    row_bytes
                        .checked_mul(height as usize)
                        .context("DIB size overflow")?,
                )
                .context("DIB size overflow")?;
            ensure!(dib.len() >= needed, "clipboard 32-bpp DIB pixels truncated");

            let mut any_nonzero_alpha = false;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize) - 1 - y
                };
                let src_row = &dib
                    [pixels_offset + src_y * row_bytes..pixels_offset + (src_y + 1) * row_bytes];
                let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    let raw = u32::from_le_bytes(*src_px);
                    let r = extract_channel(raw, masks.0);
                    let g = extract_channel(raw, masks.1);
                    let b = extract_channel(raw, masks.2);
                    let a = if masks.3 != 0 {
                        extract_channel(raw, masks.3)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_px.copy_from_slice(&[r, g, b, a]);
                }
            }
            // Standard GDI 32-bpp BI_RGB / XRGB bitmaps leave every alpha byte 0.
            if !any_nonzero_alpha {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        (24, BI_RGB) => {
            let pixels_offset = header_size
                .checked_add(clr_used.checked_mul(4).context("DIB palette overflow")?)
                .context("DIB offset overflow")?;
            let stride = ((width as usize) * 3 + 3) & !3;
            let needed = pixels_offset
                .checked_add(
                    stride
                        .checked_mul(height as usize)
                        .context("DIB size overflow")?,
                )
                .context("DIB size overflow")?;
            ensure!(dib.len() >= needed, "clipboard 24-bpp DIB pixels truncated");

            let dst_row_bytes = (width as usize) * 4;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize) - 1 - y
                };
                let src_row = &dib[pixels_offset + src_y * stride
                    ..pixels_offset + src_y * stride + (width as usize) * 3];
                let dst_row = &mut rgba[y * dst_row_bytes..(y + 1) * dst_row_bytes];
                for (bgr, dst_px) in src_row
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    *dst_px = [bgr[2], bgr[1], bgr[0], 255];
                }
            }
        }
        (8, BI_RGB) => {
            let palette_entries = if clr_used == 0 { 256 } else { clr_used };
            ensure!(palette_entries <= 256, "invalid 8-bpp DIB palette size");
            let palette_bytes = palette_entries * 4;
            let pixels_offset = header_size
                .checked_add(palette_bytes)
                .context("DIB offset overflow")?;
            ensure!(
                dib.len() >= pixels_offset,
                "clipboard 8-bpp DIB palette truncated"
            );
            let palette = &dib[header_size..pixels_offset];

            let stride = ((width as usize) + 3) & !3;
            let needed = pixels_offset
                .checked_add(
                    stride
                        .checked_mul(height as usize)
                        .context("DIB size overflow")?,
                )
                .context("DIB size overflow")?;
            ensure!(dib.len() >= needed, "clipboard 8-bpp DIB pixels truncated");

            let dst_row_bytes = (width as usize) * 4;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize) - 1 - y
                };
                let src_row = &dib[pixels_offset + src_y * stride
                    ..pixels_offset + src_y * stride + (width as usize)];
                let dst_row = &mut rgba[y * dst_row_bytes..(y + 1) * dst_row_bytes];
                for (&idx, dst_px) in src_row.iter().zip(dst_row.as_chunks_mut::<4>().0) {
                    let entry = usize::from(idx);
                    ensure!(
                        entry < palette_entries,
                        "8-bpp DIB palette index out of range"
                    );
                    let bgra = &palette[entry * 4..entry * 4 + 4];
                    *dst_px = [bgra[2], bgra[1], bgra[0], 255];
                }
            }
        }
        other => bail!(
            "unsupported clipboard DIB format: bpp={} compression={}",
            other.0,
            other.1
        ),
    }

    encode_png(width, height, rgba)
}

pub(crate) fn encode_dibv5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_IMAGE_DIMENSION).contains(&width) && (1..=MAX_IMAGE_DIMENSION).contains(&height),
        "clipboard image dimensions out of range"
    );
    let image_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("DIBV5 size overflow")?;
    ensure!(rgba.len() == image_bytes, "invalid RGBA buffer for DIBV5");

    let mut out = vec![0u8; BITMAPV5HEADER_SIZE + image_bytes];
    write_u32(&mut out, 0, BITMAPV5HEADER_SIZE as u32);
    write_i32(&mut out, 4, width as i32);
    // Bottom-up height maximizes compatibility with classic Win32 GDI consumers.
    write_i32(&mut out, 8, height as i32);
    write_u16(&mut out, 12, 1);
    write_u16(&mut out, 14, 32);
    write_u32(&mut out, 16, BI_BITFIELDS);
    write_u32(&mut out, 20, image_bytes as u32);
    write_u32(&mut out, 40, 0x00FF_0000);
    write_u32(&mut out, 44, 0x0000_FF00);
    write_u32(&mut out, 48, 0x0000_00FF);
    write_u32(&mut out, 52, 0xFF00_0000);
    write_u32(&mut out, 56, LCS_SRGB);

    let row_bytes = (width as usize) * 4;
    for y in 0..height as usize {
        let dst_y = (height as usize) - 1 - y;
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_row = &mut out[BITMAPV5HEADER_SIZE + dst_y * row_bytes
            ..BITMAPV5HEADER_SIZE + (dst_y + 1) * row_bytes];
        for (rgba_px, bgra_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0)
        {
            *bgra_px = [rgba_px[2], rgba_px[1], rgba_px[0], rgba_px[3]];
        }
    }

    Ok(out)
}

fn extract_channel(value: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let shifted_mask = mask >> shift;
    let raw = (value & mask) >> shift;
    if shifted_mask == 0xFF {
        raw as u8
    } else {
        ((u64::from(raw) * 255 + u64::from(shifted_mask / 2)) / u64::from(shifted_mask)) as u8
    }
}

fn read_u16(buf: &[u8], offset: usize) -> Result<u16> {
    let slice = buf
        .get(offset..offset + 2)
        .context("DIB field out of bounds")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf
        .get(offset..offset + 4)
        .context("DIB field out of bounds")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32(buf: &[u8], offset: usize) -> Result<i32> {
    let slice = buf
        .get(offset..offset + 4)
        .context("DIB field out of bounds")?;
    Ok(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn write_u16(buf: &mut [u8], offset: usize, val: u16) {
    buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_i32(buf: &mut [u8], offset: usize, val: i32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_and_dibv5_round_trip_preserves_rgba_and_row_order() {
        // 3x2 asymmetric RGBA image including translucent alpha.
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 64, // top row
            10, 20, 30, 255, 200, 150, 100, 0, 99, 88, 77, 240, // bottom row
        ];
        let encoded = encode_png(3, 2, rgba.clone()).unwrap();
        let from_png = decode_png(&encoded.png).unwrap();
        assert_eq!((from_png.width, from_png.height), (3, 2));
        assert_eq!(from_png.rgba, rgba);

        let dibv5 = encode_dibv5(3, 2, &rgba).unwrap();
        let from_dib = decode_dib(&dibv5).unwrap();
        assert_eq!((from_dib.width, from_dib.height), (3, 2));
        assert_eq!(from_dib.rgba, rgba);
    }

    #[test]
    fn gdi_opaque_xrgb_32bpp_dib_promotes_zero_alpha_to_opaque() {
        let mut dib = vec![0u8; 40 + 8];
        write_u32(&mut dib, 0, 40);
        write_i32(&mut dib, 4, 2);
        write_i32(&mut dib, 8, 1);
        write_u16(&mut dib, 12, 1);
        write_u16(&mut dib, 14, 32);
        write_u32(&mut dib, 16, BI_RGB);
        // Two BGRA pixels with alpha = 0 (classic GDI XRGB).
        dib[40..44].copy_from_slice(&[0x33, 0x22, 0x11, 0x00]);
        dib[44..48].copy_from_slice(&[0x66, 0x55, 0x44, 0x00]);

        let decoded = decode_dib(&dib).unwrap();
        assert_eq!(
            decoded.rgba,
            vec![0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF]
        );
    }
}
