//! Lossless, press-scoped feedback. The hotspot and bitmap use physical source
//! pixels. Each sample replaces the whole visual, including the native cursor.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const MAGIC: [u8; 4] = *b"ARD1";
const MAX_RAW: usize = 16 * 1024 * 1024;
pub const MAX_WIRE: usize = MAX_RAW + MAX_RAW / 255 + 32;
pub const END: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sprite {
    pub size: [u32; 2],
    /// Upper left relative to the cursor, including a possibly external hotspot.
    pub offset: [i32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub size: [u32; 2],
    pub hotspot: [u32; 2],
    /// Color cursors have one BGRA bitmap and a monochrome AND mask.
    /// Monochrome cursors have only the double-height AND/XOR mask.
    pub color: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub attachment: u64,
    pub press: u64,
    pub sequence: u64,
    pub sprite: Sprite,
    pub cursor: Option<Cursor>,
}

impl Header {
    pub fn lengths(self) -> Result<[usize; 3]> {
        ensure!(
            self.attachment != 0 && self.press != 0 && self.sequence != 0,
            "unbound drag feedback"
        );
        let [w, h] = self.sprite.size;
        ensure!(
            (w == 0) == (h == 0) && w <= 16384 && h <= 16384,
            "invalid drag visual extent"
        );
        let visual = (u64::from(w) * u64::from(h) * 4) as usize;
        let (color, mask) = match self.cursor {
            None => (0, 0),
            Some(cursor) => {
                let [w, h] = cursor.size;
                ensure!(
                    (1..=512).contains(&w)
                        && (1..=512).contains(&h)
                        && cursor.hotspot[0] < w
                        && cursor.hotspot[1] < h,
                    "invalid cursor extent"
                );
                let mask = w.div_ceil(16) * 2 * h;
                if cursor.color {
                    ((w * h * 4) as usize, mask as usize)
                } else {
                    (0, (mask * 2) as usize)
                }
            }
        };
        ensure!(
            visual + color + mask <= MAX_RAW
                && (self.sequence != END || visual + color + mask == 0),
            "invalid visual payload"
        );
        Ok([visual, color, mask])
    }
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub header: Header,
    pub compressed: Arc<[u8]>,
}
impl Packet {
    pub fn pack(header: Header, raw: &[u8]) -> Result<Self> {
        ensure!(
            header.lengths()?.iter().sum::<usize>() == raw.len(),
            "feedback length mismatch"
        );
        Ok(Self {
            header,
            compressed: if raw.is_empty() {
                Arc::default()
            } else {
                lz4_flex::block::compress(raw).into()
            },
        })
    }
    pub fn end(attachment: u64, press: u64) -> Self {
        Self {
            header: Header {
                attachment,
                press,
                sequence: END,
                sprite: Sprite::default(),
                cursor: None,
            },
            compressed: Arc::default(),
        }
    }
    pub fn unpack(&self) -> Result<Vec<u8>> {
        let bytes = self.header.lengths()?.iter().sum::<usize>();
        self.check_wire(self.compressed.len())?;
        if bytes == 0 {
            return Ok(Vec::new());
        }
        let mut raw = vec![0; bytes];
        ensure!(
            lz4_flex::block::decompress_into(&self.compressed, &mut raw)? == bytes,
            "incomplete visual"
        );
        Ok(raw)
    }
    pub fn check_wire(&self, len: usize) -> Result<()> {
        check_wire(self.header, len)
    }
}

pub fn check_wire(header: Header, len: usize) -> Result<()> {
    let raw = header.lengths()?.iter().sum::<usize>();
    ensure!(
        (raw == 0) == (len == 0)
            && len <= MAX_WIRE
            && len <= lz4_flex::block::get_maximum_output_size(raw),
        "invalid compressed drag visual"
    );
    Ok(())
}

pub(crate) async fn write(w: &mut (impl AsyncWrite + Unpin), p: &Packet) -> Result<()> {
    p.check_wire(p.compressed.len())?;
    let header = serde_json::to_vec(&p.header)?;
    w.write_all(&MAGIC).await?;
    w.write_u16(header.len() as u16).await?;
    w.write_all(&header).await?;
    w.write_u32(p.compressed.len() as u32).await?;
    w.write_all(&p.compressed).await?;
    Ok(())
}
pub(crate) async fn read(r: &mut (impl AsyncRead + Unpin)) -> Result<Packet> {
    let count = r.read_u16().await? as usize;
    ensure!(
        (1..=1024).contains(&count),
        "invalid feedback header length"
    );
    let mut meta = vec![0; count];
    r.read_exact(&mut meta).await?;
    let header = serde_json::from_slice(&meta)?;
    let len = r.read_u32().await? as usize;
    check_wire(header, len)?;
    let mut data = vec![0; len];
    r.read_exact(&mut data).await?;
    Ok(Packet {
        header,
        compressed: data.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn translucent_image_and_cursor_mask_round_trip_with_external_hotspot() {
        let header = Header {
            attachment: 8,
            press: 12,
            sequence: 4,
            sprite: Sprite {
                size: [2, 1],
                offset: [-190, 32],
            },
            cursor: Some(Cursor {
                size: [1, 2],
                hotspot: [0, 1],
                color: false,
            }),
        };
        let raw = [1, 2, 3, 4, 90, 80, 70, 128, 0x80, 0, 0, 0, 0, 0, 0x80, 0];
        let packet = Packet::pack(header, &raw).unwrap();
        let mut encoded = Vec::new();
        write(&mut encoded, &packet).await.unwrap();
        assert_eq!(&encoded[..4], &MAGIC);
        let decoded = read(&mut &encoded[4..]).await.unwrap();
        assert_eq!(decoded.header, header);
        assert_eq!(decoded.unpack().unwrap(), raw);
        let end = Packet::end(8, 12);
        assert!(end.unpack().unwrap().is_empty());
        assert!(
            check_wire(
                Header {
                    sequence: END,
                    ..header
                },
                16
            )
            .is_err()
        );
        assert!(
            check_wire(
                Header {
                    sprite: Sprite {
                        size: [8192, 8192],
                        offset: [0, 0]
                    },
                    ..header
                },
                1
            )
            .is_err()
        );
    }
}
