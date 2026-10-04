//! Exact alpha, with opaque pixels implicit. Sparse frames transfer only tiles
//! containing transparency; dense transparency uses one bounded LZ4 plane.
use anyhow::{Result, ensure};
pub const TILE: u32 = 32;
pub const TILE_BYTES: usize = (TILE * TILE) as usize;
pub const MAX_TILES: usize = 512;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alpha {
    Opaque,
    Full(Vec<u8>),
    Tiles { indices: Vec<u32>, pixels: Vec<u8> },
}
impl Alpha {
    pub fn validate(&self, size: [u32; 2]) -> Result<()> {
        ensure!(
            size[0] > 0 && size[1] > 0 && size.iter().all(|&n| n <= 8192),
            "Invalid alpha dimensions"
        );
        match self {
            Self::Opaque => {}
            Self::Full(v) => ensure!(
                v.len() == size[0] as usize * size[1] as usize,
                "Invalid alpha plane"
            ),
            Self::Tiles { indices, pixels } => {
                let count = size[0].div_ceil(TILE) * size[1].div_ceil(TILE);
                ensure!(
                    !indices.is_empty()
                        && indices.len() <= MAX_TILES
                        && pixels.len() == indices.len() * TILE_BYTES
                        && indices.iter().all(|&i| i < count)
                        && indices.windows(2).all(|p| p[0] < p[1]),
                    "Invalid sparse alpha tiles"
                );
            }
        }
        Ok(())
    }
    pub fn encode(&self, size: [u32; 2]) -> Result<(u8, u32, Vec<u8>)> {
        self.validate(size)?;
        let (layout, raw) = match self {
            Self::Opaque => return Ok((0, 0, vec![])),
            Self::Full(v) if v.iter().all(|&a| a == 255) => return Ok((0, 0, vec![])),
            Self::Full(v) => (1, v.clone()),
            Self::Tiles { indices, pixels } => {
                let mut raw = Vec::with_capacity(indices.len() * (4 + TILE_BYTES));
                for (&index, tile) in indices.iter().zip(pixels.as_chunks::<TILE_BYTES>().0) {
                    raw.extend(index.to_le_bytes());
                    raw.extend(tile);
                }
                (2, raw)
            }
        };
        Ok((layout, raw.len() as u32, lz4_flex::block::compress(&raw)))
    }
    pub fn decode(layout: u8, raw_len: u32, encoded: &[u8], size: [u32; 2]) -> Result<Self> {
        let n = raw_len as usize;
        ensure!(
            size[0] > 0 && size[1] > 0 && size.iter().all(|&n| n <= 8192),
            "Invalid alpha dimensions"
        );
        match layout {
            0 => {
                ensure!(n == 0 && encoded.is_empty(), "Opaque alpha has a payload");
                return Ok(Self::Opaque);
            }
            1 => ensure!(
                n == size[0] as usize * size[1] as usize,
                "Invalid full alpha size"
            ),
            2 => ensure!(
                n > 0 && n <= (4 + TILE_BYTES) * MAX_TILES && n.is_multiple_of(4 + TILE_BYTES),
                "Invalid sparse alpha size"
            ),
            _ => anyhow::bail!("Unknown alpha layout"),
        }
        ensure!(
            encoded.len() <= lz4_flex::block::get_maximum_output_size(n),
            "Alpha payload too large"
        );
        let mut raw = vec![0; n];
        ensure!(
            lz4_flex::block::decompress_into(encoded, &mut raw)? == n,
            "Alpha decoded length differs"
        );
        let alpha = if layout == 1 {
            Self::Full(raw)
        } else {
            let mut indices = vec![];
            let mut pixels = vec![];
            for tile in raw.as_chunks::<{ 4 + TILE_BYTES }>().0 {
                indices.push(u32::from_le_bytes(tile[..4].try_into().unwrap()));
                pixels.extend_from_slice(&tile[4..]);
            }
            Self::Tiles { indices, pixels }
        };
        alpha.validate(size)?;
        Ok(alpha)
    }
    pub fn full(&self, size: [u32; 2]) -> Result<Option<Vec<u8>>> {
        self.validate(size)?;
        Ok(match self {
            Self::Opaque => None,
            Self::Full(v) => Some(v.clone()),
            Self::Tiles { indices, pixels } => {
                let mut out = vec![255; size[0] as usize * size[1] as usize];
                for (&index, tile) in indices.iter().zip(pixels.as_chunks::<TILE_BYTES>().0) {
                    let x = (index % size[0].div_ceil(TILE)) * TILE;
                    let y = (index / size[0].div_ceil(TILE)) * TILE;
                    let width = (size[0] - x).min(TILE) as usize;
                    for row in 0..(size[1] - y).min(TILE) as usize {
                        let start = (y as usize + row) * size[0] as usize + x as usize;
                        out[start..start + width].copy_from_slice(
                            &tile[row * TILE as usize..row * TILE as usize + width],
                        );
                    }
                }
                Some(out)
            }
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_alpha_preserves_odd_edges_and_rejects_overlapping_or_unbounded_tiles() {
        let size = [65, 33];
        let alpha = Alpha::Tiles {
            indices: vec![0, 5],
            pixels: [vec![128; TILE_BYTES], vec![17; TILE_BYTES]].concat(),
        };
        let (layout, n, bytes) = alpha.encode(size).unwrap();
        let decoded = Alpha::decode(layout, n, &bytes, size).unwrap();
        assert_eq!(alpha, decoded);
        let full = decoded.full(size).unwrap().unwrap();
        assert_eq!(full[0], 128);
        assert_eq!(full[32], 255);
        assert_eq!(full[32 * 65 + 64], 17);
        assert!(
            Alpha::Tiles {
                indices: vec![0, 0],
                pixels: vec![1; 2 * TILE_BYTES]
            }
            .encode(size)
            .is_err()
        );
        assert!(
            Alpha::Tiles {
                indices: vec![6],
                pixels: vec![1; TILE_BYTES]
            }
            .encode(size)
            .is_err()
        );
        assert!(Alpha::decode(2, u32::MAX, &[], size).is_err());
        assert!(Alpha::decode(0, 0, &[0], size).is_err());
        assert!(Alpha::decode(layout, n, &bytes[..bytes.len() - 1], size).is_err());
    }
}
