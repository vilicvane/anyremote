use anyhow::{Context, Result, bail, ensure};
use anyremote_session::exchange::{MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS_RGBA};
use std::io::Cursor;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_PNG: u32 = 5;
const BI_ALPHABITFIELDS: u32 = 6;
const BITMAPINFOHEADER_SIZE: usize = 40;
const BITMAPV5HEADER_SIZE: usize = 124;
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;
const PROFILE_LINKED: u32 = 0x4C49_4E4B;
const PROFILE_EMBEDDED: u32 = 0x4D42_4544;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardImage {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    pub rgba: Vec<u8>,
}

/// Walks PNG chunk framing from the 8-byte signature through `IEND` and returns
/// the exact PNG byte length, discarding trailing `GlobalSize` /
/// `CreateStreamOnHGlobal` heap slack.
pub(crate) fn exact_png_len(bytes: &[u8]) -> Result<usize> {
    ensure!(
        bytes.len() >= PNG_SIGNATURE.len() && bytes[..8] == PNG_SIGNATURE,
        "missing PNG signature"
    );
    let max_len = (MAX_IMAGE_BYTES as usize).min(bytes.len());
    let mut pos = PNG_SIGNATURE.len();
    while pos + 12 <= max_len {
        let chunk_len =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let next = pos
            .checked_add(12)
            .and_then(|end| end.checked_add(chunk_len))
            .context("PNG chunk length overflow")?;
        ensure!(
            next <= max_len,
            "clipboard PNG chunk truncated or oversized"
        );
        pos = next;
        if chunk_type == b"IEND" {
            ensure!(chunk_len == 0, "clipboard PNG IEND chunk must be empty");
            return Ok(pos);
        }
    }
    bail!("clipboard PNG missing IEND terminator")
}

pub(crate) fn decode_png(bytes: &[u8]) -> Result<ClipboardImage> {
    ensure!(
        (1..=MAX_IMAGE_BYTES).contains(&(bytes.len() as u64)),
        "clipboard PNG byte size out of range"
    );
    let exact_len = exact_png_len(bytes)?;
    let trimmed = &bytes[..exact_len];

    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(trimmed),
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
        png: trimmed.to_vec(),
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

    let all_opaque = rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255);
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        if all_opaque {
            encoder.set_color(png::ColorType::Rgb);
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for px in rgba.as_chunks::<4>().0 {
                rgb.extend_from_slice(&px[..3]);
            }
            let mut writer = encoder.write_header().context("write PNG header")?;
            writer
                .write_image_data(&rgb)
                .context("encode clipboard PNG")?;
        } else {
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().context("write PNG header")?;
            writer
                .write_image_data(&rgba)
                .context("encode clipboard PNG")?;
        }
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

fn resolve_dib_pixels_offset(
    dib: &[u8],
    header_size: usize,
    base_offset: usize,
    palette_bytes: usize,
    pixel_bytes: usize,
    true_color: bool,
) -> Result<usize> {
    let mut offset = base_offset
        .checked_add(palette_bytes)
        .context("DIB offset overflow")?;
    // Some writers set `bV5ClrUsed` (e.g. 3) on true-color DIBV4/V5 headers
    // whose bitfield masks already live inside the header without appending a
    // separate palette table.
    if true_color
        && palette_bytes > 0
        && header_size >= 52
        && offset
            .checked_add(pixel_bytes)
            .is_none_or(|end| end > dib.len())
        && base_offset
            .checked_add(pixel_bytes)
            .is_some_and(|end| end <= dib.len())
    {
        offset = base_offset;
    }

    // Wide-gamut / Display-P3 BITMAPV5HEADER bitmaps may embed an ICC color
    // profile between the 124-byte header and the pixel array. Check against
    // `base_offset` so an overlapping bogus `bV5ClrUsed` value never hides an
    // embedded profile placed directly at offset `124`.
    if header_size >= BITMAPV5HEADER_SIZE {
        let cs_type = read_u32(dib, 56)?;
        if cs_type == PROFILE_EMBEDDED || cs_type == PROFILE_LINKED {
            let profile_data = read_u32(dib, 112)? as usize;
            let profile_size = read_u32(dib, 116)? as usize;
            let pixel_end = offset.saturating_add(pixel_bytes);
            if profile_size > 0 && profile_data >= base_offset && profile_data < pixel_end {
                let aligned_end = profile_data
                    .checked_add((profile_size + 3) & !3)
                    .context("DIB profile offset overflow")?;
                let exact_end = profile_data
                    .checked_add(profile_size)
                    .context("DIB profile offset overflow")?;
                if aligned_end
                    .checked_add(pixel_bytes)
                    .is_some_and(|end| end <= dib.len())
                {
                    offset = aligned_end;
                } else if exact_end
                    .checked_add(pixel_bytes)
                    .is_some_and(|end| end <= dib.len())
                {
                    offset = exact_end;
                }
            }
        }
    }

    let needed = offset
        .checked_add(pixel_bytes)
        .context("DIB size overflow")?;
    ensure!(dib.len() >= needed, "clipboard DIB pixels truncated");
    Ok(offset)
}

fn read_bitfield_masks(
    dib: &[u8],
    header_size: usize,
    compression: u32,
    default_masks: (u32, u32, u32, u32),
) -> Result<((u32, u32, u32, u32), usize)> {
    let (raw_masks, base_offset) =
        if compression == BI_BITFIELDS || compression == BI_ALPHABITFIELDS {
            if header_size >= 56 {
                (
                    (
                        read_u32(dib, 40)?,
                        read_u32(dib, 44)?,
                        read_u32(dib, 48)?,
                        read_u32(dib, 52)?,
                    ),
                    header_size,
                )
            } else if header_size >= 52 {
                (
                    (
                        read_u32(dib, 40)?,
                        read_u32(dib, 44)?,
                        read_u32(dib, 48)?,
                        0,
                    ),
                    header_size,
                )
            } else if compression == BI_ALPHABITFIELDS {
                ensure!(
                    dib.len() >= header_size + 16,
                    "DIB alphabitfields truncated"
                );
                (
                    (
                        read_u32(dib, header_size)?,
                        read_u32(dib, header_size + 4)?,
                        read_u32(dib, header_size + 8)?,
                        read_u32(dib, header_size + 12)?,
                    ),
                    header_size + 16,
                )
            } else {
                ensure!(dib.len() >= header_size + 12, "DIB bitfields truncated");
                (
                    (
                        read_u32(dib, header_size)?,
                        read_u32(dib, header_size + 4)?,
                        read_u32(dib, header_size + 8)?,
                        0,
                    ),
                    header_size + 12,
                )
            }
        } else {
            (default_masks, header_size)
        };
    let masks = if raw_masks.0 == 0 && raw_masks.1 == 0 && raw_masks.2 == 0 {
        default_masks
    } else {
        raw_masks
    };
    Ok((masks, base_offset))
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

    if compression == BI_PNG {
        let palette_bytes = clr_used.checked_mul(4).context("DIB palette overflow")?;
        let png_offset = header_size
            .checked_add(palette_bytes)
            .context("DIB offset overflow")?;
        ensure!(png_offset < dib.len(), "clipboard BI_PNG payload truncated");
        return decode_png(&dib[png_offset..]);
    }

    let mut rgba = vec![0u8; expected_rgba as usize];

    match (bpp, compression) {
        (32, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) => {
            let (masks, base_offset) = read_bitfield_masks(
                dib,
                header_size,
                compression,
                (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000),
            )?;
            let palette_bytes = if base_offset == header_size {
                clr_used.checked_mul(4).context("DIB palette overflow")?
            } else {
                0
            };
            let row_bytes = (width as usize) * 4;
            let pixel_bytes = row_bytes
                .checked_mul(height as usize)
                .context("DIB size overflow")?;
            let pixels_offset = resolve_dib_pixels_offset(
                dib,
                header_size,
                base_offset,
                palette_bytes,
                pixel_bytes,
                true,
            )?;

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
            let palette_bytes = clr_used.checked_mul(4).context("DIB palette overflow")?;
            let stride = ((width as usize) * 3 + 3) & !3;
            let pixel_bytes = stride
                .checked_mul(height as usize)
                .context("DIB size overflow")?;
            let pixels_offset = resolve_dib_pixels_offset(
                dib,
                header_size,
                header_size,
                palette_bytes,
                pixel_bytes,
                true,
            )?;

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
        (16, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) => {
            let (masks, base_offset) =
                read_bitfield_masks(dib, header_size, compression, (0x7C00, 0x03E0, 0x001F, 0))?;
            let palette_bytes = if base_offset == header_size {
                clr_used.checked_mul(4).context("DIB palette overflow")?
            } else {
                0
            };
            let stride = ((width as usize) * 2 + 3) & !3;
            let pixel_bytes = stride
                .checked_mul(height as usize)
                .context("DIB size overflow")?;
            let pixels_offset = resolve_dib_pixels_offset(
                dib,
                header_size,
                base_offset,
                palette_bytes,
                pixel_bytes,
                true,
            )?;

            let dst_row_bytes = (width as usize) * 4;
            let mut any_nonzero_alpha = false;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize) - 1 - y
                };
                let src_row = &dib[pixels_offset + src_y * stride
                    ..pixels_offset + src_y * stride + (width as usize) * 2];
                let dst_row = &mut rgba[y * dst_row_bytes..(y + 1) * dst_row_bytes];
                for (px16, dst_px) in src_row
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    let raw = u32::from(u16::from_le_bytes(*px16));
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
                    *dst_px = [r, g, b, a];
                }
            }
            if !any_nonzero_alpha {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        (1 | 4 | 8, BI_RGB) => {
            let max_entries = 1usize << bpp;
            let palette_entries = if clr_used == 0 { max_entries } else { clr_used };
            ensure!(
                palette_entries <= max_entries,
                "invalid paletted DIB palette size"
            );
            let palette_bytes = palette_entries * 4;
            let palette_end = header_size
                .checked_add(palette_bytes)
                .context("DIB offset overflow")?;
            ensure!(dib.len() >= palette_end, "clipboard DIB palette truncated");
            let palette = &dib[header_size..palette_end];

            let bits_per_row = (width as usize)
                .checked_mul(usize::from(bpp))
                .context("DIB stride overflow")?;
            let stride = (bits_per_row.div_ceil(8) + 3) & !3;
            let pixel_bytes = stride
                .checked_mul(height as usize)
                .context("DIB size overflow")?;
            let pixels_offset = resolve_dib_pixels_offset(
                dib,
                header_size,
                header_size,
                palette_bytes,
                pixel_bytes,
                false,
            )?;

            let dst_row_bytes = (width as usize) * 4;
            for y in 0..height as usize {
                let src_y = if top_down {
                    y
                } else {
                    (height as usize) - 1 - y
                };
                let src_row =
                    &dib[pixels_offset + src_y * stride..pixels_offset + (src_y + 1) * stride];
                let dst_row = &mut rgba[y * dst_row_bytes..(y + 1) * dst_row_bytes];
                for (x, dst_px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let entry = match bpp {
                        8 => usize::from(src_row[x]),
                        4 => {
                            let byte = src_row[x / 2];
                            usize::from(if x % 2 == 0 { byte >> 4 } else { byte & 0x0F })
                        }
                        1 => usize::from((src_row[x / 8] >> (7 - (x % 8))) & 1),
                        _ => unreachable!(),
                    };
                    ensure!(entry < palette_entries, "DIB palette index out of range");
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

/// Encodes standard 40-byte `BITMAPINFOHEADER` (`BI_RGB`, 32-bpp bottom-up BGRA)
/// for explicit `CF_DIB` delayed rendering so Win32/Qt/legacy consumers never
/// rely on Windows's error-prone `BI_BITFIELDS` `CF_DIBV5 -> CF_DIB` synthesis.
pub(crate) fn encode_dib(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_IMAGE_DIMENSION).contains(&width) && (1..=MAX_IMAGE_DIMENSION).contains(&height),
        "clipboard image dimensions out of range"
    );
    let image_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("DIB size overflow")?;
    ensure!(rgba.len() == image_bytes, "invalid RGBA buffer for DIB");

    let mut out = vec![0u8; BITMAPINFOHEADER_SIZE + image_bytes];
    write_u32(&mut out, 0, BITMAPINFOHEADER_SIZE as u32);
    write_i32(&mut out, 4, width as i32);
    write_i32(&mut out, 8, height as i32);
    write_u16(&mut out, 12, 1);
    write_u16(&mut out, 14, 32);
    write_u32(&mut out, 16, BI_RGB);
    write_u32(&mut out, 20, image_bytes as u32);

    let row_bytes = (width as usize) * 4;
    for y in 0..height as usize {
        let dst_y = (height as usize) - 1 - y;
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_row = &mut out[BITMAPINFOHEADER_SIZE + dst_y * row_bytes
            ..BITMAPINFOHEADER_SIZE + (dst_y + 1) * row_bytes];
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
    write_u32(&mut out, 108, LCS_GM_IMAGES);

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

    #[test]
    fn decode_png_trims_trailing_hglobal_slack_and_encode_png_uses_rgb_for_opaque() {
        let opaque = vec![
            10, 20, 30, 255, 40, 50, 60, 255, // row 0
            70, 80, 90, 255, 100, 110, 120, 255, // row 1
        ];
        let encoded = encode_png(2, 2, opaque.clone()).unwrap();
        // Opaque screenshots encode as 3-channel RGB (`color_type == 2` at IHDR byte 25).
        assert_eq!(encoded.png[25], 2);

        let mut padded = encoded.png.clone();
        padded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0]);
        let decoded = decode_png(&padded).unwrap();
        assert_eq!(decoded.png.len(), encoded.png.len());
        assert_eq!(decoded.png, encoded.png);
        assert_eq!(decoded.rgba, opaque);
    }

    #[test]
    fn encode_dib_and_dibv5_embedded_profile_and_16bpp_round_trip() {
        // Explicit 40-byte BI_RGB CF_DIB round-trips pixels cleanly.
        let rgba = vec![
            255, 10, 20, 255, 30, 200, 40, 255, // top row
            50, 60, 210, 255, 120, 130, 140, 255, // bottom row
        ];
        let dib = encode_dib(2, 2, &rgba).unwrap();
        assert_eq!(read_u32(&dib, 0).unwrap(), 40);
        assert_eq!(read_u32(&dib, 16).unwrap(), BI_RGB);
        let from_dib = decode_dib(&dib).unwrap();
        assert_eq!(from_dib.rgba, rgba);

        // BITMAPV5HEADER with PROFILE_EMBEDDED placed before pixels (wide-gamut Win11 display)
        // plus non-zero bV5ClrUsed quirk and LCS_GM_IMAGES intent check.
        let mut dibv5 = encode_dibv5(2, 2, &rgba).unwrap();
        assert_eq!(read_u32(&dibv5, 108).unwrap(), LCS_GM_IMAGES);
        let fake_profile = vec![0x55u8; 20];
        let mut with_profile = Vec::new();
        with_profile.extend_from_slice(&dibv5[..BITMAPV5HEADER_SIZE]);
        write_u32(&mut with_profile, 32, 3); // bogus clr_used=3 quirk
        write_u32(&mut with_profile, 56, PROFILE_EMBEDDED);
        write_u32(&mut with_profile, 112, BITMAPV5HEADER_SIZE as u32);
        write_u32(&mut with_profile, 116, fake_profile.len() as u32);
        with_profile.extend_from_slice(&fake_profile);
        with_profile.extend_from_slice(&dibv5[BITMAPV5HEADER_SIZE..]);
        let decoded_profiled = decode_dib(&with_profile).unwrap();
        assert_eq!(decoded_profiled.rgba, rgba);

        // 16-bpp BI_BITFIELDS (RGB565) DIB decoding.
        let mut dib16 = vec![0u8; 40 + 12 + 4];
        write_u32(&mut dib16, 0, 40);
        write_i32(&mut dib16, 4, 2);
        write_i32(&mut dib16, 8, -1);
        write_u16(&mut dib16, 12, 1);
        write_u16(&mut dib16, 14, 16);
        write_u32(&mut dib16, 16, BI_BITFIELDS);
        write_u32(&mut dib16, 40, 0xF800);
        write_u32(&mut dib16, 44, 0x07E0);
        write_u32(&mut dib16, 48, 0x001F);
        dib16[52..54].copy_from_slice(&0xF800u16.to_le_bytes()); // pure red
        dib16[54..56].copy_from_slice(&0x001Fu16.to_le_bytes()); // pure blue
        let decoded16 = decode_dib(&dib16).unwrap();
        assert_eq!(decoded16.rgba, vec![255, 0, 0, 255, 0, 0, 255, 255]);

        // Zero masks in BI_BITFIELDS fall back cleanly to default BGRA instead of all-black.
        write_u32(&mut dibv5, 40, 0);
        write_u32(&mut dibv5, 44, 0);
        write_u32(&mut dibv5, 48, 0);
        write_u32(&mut dibv5, 52, 0);
        let decoded_zero_mask = decode_dib(&dibv5).unwrap();
        assert_eq!(decoded_zero_mask.rgba, rgba);
    }
}
