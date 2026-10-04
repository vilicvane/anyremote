//! BT.709 limited-range NV12, with runtime SIMD dispatch and exact alpha.
use anyhow::{Result, ensure};
use yuv::{
    BufferStoreMut, YuvBiPlanarImage, YuvBiPlanarImageMut, YuvConversionMode, YuvRange,
    YuvStandardMatrix,
};

pub fn to_nv12(bgra: &[u8], w: u32, h: u32, size: [u32; 2]) -> Result<Vec<u8>> {
    ensure!(
        size == crate::video_codec::coded_size(w, h)? && bgra.len() == w as usize * h as usize * 4,
        "Invalid BGRA conversion geometry"
    );
    let [cw, ch] = size.map(|v| v as usize);
    let mut output = vec![0; cw * ch * 3 / 2];
    let (y, uv) = output.split_at_mut(cw * ch);
    let mut straight = Vec::new();
    // Only copy strips containing transparency. A rounded window must not
    // require another full BGRA allocation for its mostly opaque interior.
    for first in (0..h as usize).step_by(64) {
        let rows = (h as usize - first).min(64);
        let source = &bgra[first * w as usize * 4..(first + rows) * w as usize * 4];
        let input = if source.as_chunks::<4>().0.iter().any(|p| p[3] != 255) {
            straight.clear();
            straight.extend_from_slice(source);
            // Windows normally has only a small transparent perimeter. Avoid scalar
            // division over the opaque interior, including when alpha is present.
            for block in straight.chunks_mut(1024) {
                if block.as_chunks::<4>().0.iter().all(|p| p[3] == 255) {
                    continue;
                }
                for p in block.as_chunks_mut::<4>().0 {
                    let a = u32::from(p[3]);
                    if a != 255 {
                        for c in &mut p[..3] {
                            *c = (u32::from(*c) * 255).checked_div(a).unwrap_or(0).min(255) as u8;
                        }
                    }
                }
            }
            &straight[..]
        } else {
            source
        };
        let mut image = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut y[first * cw..(first + rows) * cw]),
            y_stride: size[0],
            uv_plane: BufferStoreMut::Borrowed(
                &mut uv[first / 2 * cw..(first / 2 + rows.div_ceil(2)) * cw],
            ),
            uv_stride: size[0],
            width: w,
            height: rows as u32,
        };
        yuv::bgra_to_yuv_nv12(
            &mut image,
            input,
            w * 4,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )?;
    }
    // Replicate valid edge samples into the encoder's macroblock padding. The
    // conversion sees the true width/height, so odd edges are handled correctly.
    for row in y.chunks_exact_mut(cw).take(h as usize) {
        let edge = row[w as usize - 1];
        row[w as usize..].fill(edge);
    }
    for row in h as usize..ch {
        y.copy_within((h as usize - 1) * cw..h as usize * cw, row * cw);
    }
    let chroma_width = w.div_ceil(2) as usize * 2;
    let chroma_height = h.div_ceil(2) as usize;
    for row in uv.chunks_exact_mut(cw).take(chroma_height) {
        let edge = [row[chroma_width - 2], row[chroma_width - 1]];
        for pair in row[chroma_width..].as_chunks_mut::<2>().0 {
            *pair = edge;
        }
    }
    for row in chroma_height..ch / 2 {
        uv.copy_within((chroma_height - 1) * cw..chroma_height * cw, row * cw);
    }
    Ok(output)
}

pub fn from_nv12(
    nv12: &[u8],
    w: u32,
    h: u32,
    size: [u32; 2],
    alpha: Option<&[u8]>,
) -> Result<Vec<u8>> {
    ensure!(
        size == crate::video_codec::coded_size(w, h)?,
        "Invalid NV12 conversion geometry"
    );
    let [cw, ch] = size.map(|v| v as usize);
    ensure!(nv12.len() == cw * ch * 3 / 2, "Invalid NV12 image");
    ensure!(
        alpha.is_none_or(|a| a.len() == w as usize * h as usize),
        "Invalid alpha size"
    );
    let (y, uv) = nv12.split_at(cw * ch);
    let image = YuvBiPlanarImage {
        y_plane: &y[..cw * h as usize],
        y_stride: size[0],
        uv_plane: &uv[..cw * h.div_ceil(2) as usize],
        uv_stride: size[0],
        width: w,
        height: h,
    };
    let mut output = vec![0; w as usize * h as usize * 4];
    yuv::yuv_nv12_to_bgra(
        &image,
        &mut output,
        w * 4,
        YuvRange::Limited,
        YuvStandardMatrix::Bt709,
        YuvConversionMode::Balanced,
    )?;
    if let Some(alpha) = alpha {
        for (block, a) in output.chunks_mut(1024).zip(alpha.chunks(256)) {
            if a.iter().all(|&v| v == 255) {
                continue;
            }
            for (p, &a) in block.as_chunks_mut::<4>().0.iter_mut().zip(a) {
                if a != 255 {
                    for c in &mut p[..3] {
                        *c = ((u32::from(*c) * u32::from(a) + 127) / 255) as u8;
                    }
                }
                p[3] = a;
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn range_color_odd_edges_and_transparent_pixels_survive_simd_conversion() {
        for (w, h) in [(1, 1), (3, 5), (65, 49), (640, 360)] {
            let size = crate::video_codec::coded_size(w, h).unwrap();
            for rgb in [
                [0u8, 0, 0],
                [255, 255, 255],
                [0, 0, 255],
                [0, 255, 0],
                [255, 0, 0],
                [27, 130, 207],
            ] {
                for a in [0, 64, 128, 255] {
                    let pixel = [
                        (u32::from(rgb[0]) * a / 255) as u8,
                        (u32::from(rgb[1]) * a / 255) as u8,
                        (u32::from(rgb[2]) * a / 255) as u8,
                        a as u8,
                    ];
                    let bgra = pixel.repeat(w as usize * h as usize);
                    let nv12 = to_nv12(&bgra, w, h, size).unwrap();
                    let alpha = vec![a as u8; w as usize * h as usize];
                    let decoded = from_nv12(&nv12, w, h, size, Some(&alpha)).unwrap();
                    for p in decoded.as_chunks::<4>().0 {
                        assert_eq!(p[3], a as u8);
                        for c in 0..3 {
                            assert!(p[c].abs_diff(pixel[c]) <= 3, "{p:?} != {pixel:?}");
                        }
                    }
                    let full = from_nv12(&nv12, size[0], size[1], size, None).unwrap();
                    assert_eq!(
                        &full[..4],
                        &full[full.len() - 4..],
                        "Padding must replicate the image edge"
                    );
                }
            }
        }
    }
}
