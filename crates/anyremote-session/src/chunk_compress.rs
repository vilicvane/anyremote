//! Bounded per-64 KiB chunk raw-deflate framing shared by `ARC1` virtual
//! clipboard streams and `ARX2` explicit file/text exchanges.
//!
//! Each uncompressed slice of length `expected_raw_len` (`1..=CHUNK_BYTES`) is
//! transmitted as:
//! ```text
//! [encoding: u8, wire_len: u32 LE, payload: [u8; wire_len]]
//! ```
//! where:
//! - `encoding == 0` (`ENCODING_RAW`): `wire_len == expected_raw_len`, raw bytes follow.
//! - `encoding == 1` (`ENCODING_DEFLATE`): `1 <= wire_len < expected_raw_len`,
//!   RFC 1951 raw deflate payload that must decompress to exact `expected_raw_len`
//!   bytes with zero trailing input.
//!
//! Because every chunk resets compression state and falls back to `ENCODING_RAW`
//! whenever deflate does not strictly shrink the chunk:
//! - Worst-case overhead on already-compressed/random data is 5 bytes / 64 KiB (0.0076%).
//! - Arbitrary `FetchFile { offset }` seeks work with zero block-alignment coupling.
//! - Malicious zip bombs are rejected in a single bounded 64 KiB inflate call.

use anyhow::{Context, Result, bail, ensure};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Maximum uncompressed bytes per framed chunk.
pub const CHUNK_BYTES: usize = 64 * 1024;
/// Uncompressed payload (`wire_len == expected_raw_len`).
pub const ENCODING_RAW: u8 = 0;
/// Raw RFC 1951 deflate payload (`1 <= wire_len < expected_raw_len`).
pub const ENCODING_DEFLATE: u8 = 1;
/// Size of the fixed chunk frame header (`encoding: u8` + `wire_len: u32 LE`).
pub const FRAME_HEADER_BYTES: usize = 5;

const DEFLATE_LEVEL: u32 = 3;
const MIN_COMPRESS_INPUT_BYTES: usize = 9;

/// Reusable per-stream chunk compressor (`zlib-rs` dynamic-Huffman level 3).
pub struct ChunkCompressor {
    compress: Compress,
    scratch: Vec<u8>,
}

impl Default for ChunkCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkCompressor {
    pub fn new() -> Self {
        Self {
            compress: Compress::new(Compression::new(DEFLATE_LEVEL), false),
            scratch: vec![0u8; CHUNK_BYTES],
        }
    }

    /// Encodes one uncompressed chunk (`1..=CHUNK_BYTES`) into a single framed
    /// wire buffer (`[encoding, wire_len_le, payload]`).
    pub fn encode_frame(&mut self, raw: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            !raw.is_empty() && raw.len() <= CHUNK_BYTES,
            "raw chunk length out of bounds"
        );
        if raw.len() >= MIN_COMPRESS_INPUT_BYTES {
            self.compress.reset();
            let max_compressed = raw.len() - 1;
            if let Ok(Status::StreamEnd) = self.compress.compress(
                raw,
                &mut self.scratch[..max_compressed],
                FlushCompress::Finish,
            ) {
                let wire_len = self.compress.total_out() as usize;
                if wire_len > 0 && wire_len < raw.len() {
                    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + wire_len);
                    frame.push(ENCODING_DEFLATE);
                    frame.extend_from_slice(&(wire_len as u32).to_le_bytes());
                    frame.extend_from_slice(&self.scratch[..wire_len]);
                    return Ok(frame);
                }
            }
        }
        let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + raw.len());
        frame.push(ENCODING_RAW);
        frame.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        frame.extend_from_slice(raw);
        Ok(frame)
    }

    /// Encodes an entire in-memory byte slice into concatenated 64 KiB frames.
    /// Empty slices produce an empty output buffer (0 chunk frames).
    pub fn encode_all(&mut self, raw: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for chunk in raw.chunks(CHUNK_BYTES) {
            out.extend_from_slice(&self.encode_frame(chunk)?);
        }
        Ok(out)
    }
}

/// Reusable per-stream chunk decompressor with strict per-chunk size bounds.
pub struct ChunkDecompressor {
    decompress: Decompress,
}

impl Default for ChunkDecompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkDecompressor {
    pub fn new() -> Self {
        Self {
            decompress: Decompress::new(false),
        }
    }

    /// Decodes a single validated chunk payload into exact `expected_raw_len` bytes.
    pub fn decode_frame(
        &mut self,
        encoding: u8,
        wire: &[u8],
        expected_raw_len: usize,
    ) -> Result<Vec<u8>> {
        ensure!(
            expected_raw_len > 0 && expected_raw_len <= CHUNK_BYTES,
            "expected raw chunk length out of bounds"
        );
        match encoding {
            ENCODING_RAW => {
                ensure!(
                    wire.len() == expected_raw_len,
                    "raw chunk length mismatch: got {}, expected {expected_raw_len}",
                    wire.len()
                );
                Ok(wire.to_vec())
            }
            ENCODING_DEFLATE => {
                ensure!(
                    !wire.is_empty() && wire.len() < expected_raw_len,
                    "compressed chunk length {} out of bounds for raw length {expected_raw_len}",
                    wire.len()
                );
                self.decompress.reset(false);
                let mut out = vec![0u8; expected_raw_len];
                let status = self
                    .decompress
                    .decompress(wire, &mut out, FlushDecompress::Finish)
                    .context("compressed chunk inflate failed")?;
                ensure!(
                    status == Status::StreamEnd
                        && self.decompress.total_in() as usize == wire.len()
                        && self.decompress.total_out() as usize == expected_raw_len,
                    "corrupt or mismatched compressed chunk"
                );
                Ok(out)
            }
            other => bail!("unsupported chunk encoding {other}"),
        }
    }
}

/// Validates a 5-byte chunk header before allocating any payload buffer.
pub fn validate_frame_header(
    encoding: u8,
    wire_len: u32,
    expected_raw_len: usize,
) -> Result<usize> {
    ensure!(
        expected_raw_len > 0 && expected_raw_len <= CHUNK_BYTES,
        "expected raw chunk length out of bounds"
    );
    let wire_len = wire_len as usize;
    match encoding {
        ENCODING_RAW => {
            ensure!(
                wire_len == expected_raw_len,
                "raw chunk header length {wire_len} != expected {expected_raw_len}"
            );
            Ok(wire_len)
        }
        ENCODING_DEFLATE => {
            ensure!(
                wire_len > 0 && wire_len < expected_raw_len,
                "compressed chunk header length {wire_len} out of bounds for expected {expected_raw_len}"
            );
            Ok(wire_len)
        }
        other => bail!("unsupported chunk encoding {other}"),
    }
}

/// Reads one validated chunk frame `(encoding, wire_payload)` from an async stream.
pub async fn read_chunk_frame(
    recv: &mut (impl AsyncRead + Unpin),
    expected_raw_len: usize,
) -> Result<(u8, Vec<u8>)> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header).await?;
    let encoding = header[0];
    let wire_len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let wire_len = validate_frame_header(encoding, wire_len, expected_raw_len)?;
    let mut payload = vec![0u8; wire_len];
    recv.read_exact(&mut payload).await?;
    Ok((encoding, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prng_bytes(len: usize, mut seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push((seed >> 33) as u8);
        }
        out
    }

    #[test]
    fn compressible_utf8_shrinks_and_incompressible_falls_back_to_raw_without_inflation() {
        let mut enc = ChunkCompressor::new();
        let mut dec = ChunkDecompressor::new();

        // Tiny inputs (1..=8 bytes) bypass compression cleanly.
        for len in 1..=8 {
            let src = vec![b'A'; len];
            let frame = enc.encode_frame(&src).unwrap();
            assert_eq!(frame[0], ENCODING_RAW);
            assert_eq!(frame.len(), FRAME_HEADER_BYTES + len);
            let out = dec
                .decode_frame(frame[0], &frame[FRAME_HEADER_BYTES..], len)
                .unwrap();
            assert_eq!(out, src);
        }

        // Compressible CJK / JSON log payload achieves >3x reduction.
        let mut log = Vec::new();
        for i in 0..700 {
            log.extend_from_slice(
                format!(
                    "{{\"seq\":{i},\"msg\":\"微信另存为与文件传输压缩测试\",\"level\":\"info\"}}\n"
                )
                .as_bytes(),
            );
        }
        log.truncate(CHUNK_BYTES);
        let frame = enc.encode_frame(&log).unwrap();
        assert_eq!(frame[0], ENCODING_DEFLATE);
        let wire_len = u32::from_le_bytes(frame[1..5].try_into().unwrap()) as usize;
        assert!(
            wire_len * 3 < log.len(),
            "expected >3x compression on UTF-8 JSON log, got {wire_len} / {}",
            log.len()
        );
        let decoded = dec
            .decode_frame(frame[0], &frame[FRAME_HEADER_BYTES..], log.len())
            .unwrap();
        assert_eq!(decoded, log);

        // Incompressible pseudo-random data falls back to raw with exact 5-byte overhead.
        let random = prng_bytes(CHUNK_BYTES, 0xDEAD_BEEF_CAFE_BABE);
        let frame = enc.encode_frame(&random).unwrap();
        assert_eq!(frame[0], ENCODING_RAW);
        assert_eq!(frame.len(), FRAME_HEADER_BYTES + random.len());
        let decoded = dec
            .decode_frame(frame[0], &frame[FRAME_HEADER_BYTES..], random.len())
            .unwrap();
        assert_eq!(decoded, random);
    }

    #[test]
    fn rejects_zip_bomb_truncation_trailing_garbage_and_bad_headers() {
        let mut enc = ChunkCompressor::new();
        let mut dec = ChunkDecompressor::new();

        // Compress 64 KiB of zeros into a tiny deflate payload (~70 bytes).
        let zeros = vec![0u8; CHUNK_BYTES];
        let bomb_frame = enc.encode_frame(&zeros).unwrap();
        assert_eq!(bomb_frame[0], ENCODING_DEFLATE);
        let bomb_wire = &bomb_frame[FRAME_HEADER_BYTES..];
        assert!(bomb_wire.len() < 1024);

        // Claiming expected_raw_len is smaller than actual decompressed output (zip bomb) fails.
        assert!(dec.decode_frame(ENCODING_DEFLATE, bomb_wire, 1024).is_err());

        // Claiming expected_raw_len is larger than actual decompressed output fails.
        let small = vec![b'x'; 2048];
        let small_frame = enc.encode_frame(&small).unwrap();
        let small_wire = &small_frame[FRAME_HEADER_BYTES..];
        assert!(
            dec.decode_frame(ENCODING_DEFLATE, small_wire, 4096)
                .is_err()
        );

        // Truncated deflate payload fails.
        assert!(
            dec.decode_frame(ENCODING_DEFLATE, &small_wire[..small_wire.len() - 1], 2048)
                .is_err()
        );

        // Trailing garbage byte after deflate BFINAL EOB fails (`total_in != wire.len()`).
        let mut with_trailer = small_wire.to_vec();
        with_trailer.push(0x42);
        assert!(
            dec.decode_frame(ENCODING_DEFLATE, &with_trailer, 2048)
                .is_err()
        );

        // Header validation rejects unsupported encodings, zero deflate len, and expansion.
        assert!(validate_frame_header(2, 10, 64).is_err());
        assert!(validate_frame_header(ENCODING_DEFLATE, 0, 64).is_err());
        assert!(validate_frame_header(ENCODING_DEFLATE, 64, 64).is_err());
        assert!(validate_frame_header(ENCODING_RAW, 63, 64).is_err());
        assert!(validate_frame_header(ENCODING_RAW, 65, 64).is_err());
        assert_eq!(validate_frame_header(ENCODING_RAW, 64, 64).unwrap(), 64);
        assert_eq!(validate_frame_header(ENCODING_DEFLATE, 32, 64).unwrap(), 32);
    }

    #[tokio::test]
    async fn read_chunk_frame_reads_valid_frames_and_rejects_oversized_before_eof() {
        let mut enc = ChunkCompressor::new();
        let mut dec = ChunkDecompressor::new();
        let src = b"repeat ".repeat(500);
        let frame = enc.encode_frame(&src).unwrap();

        let mut cursor = std::io::Cursor::new(frame);
        let (encoding, wire) = read_chunk_frame(&mut cursor, src.len()).await.unwrap();
        assert_eq!(encoding, ENCODING_DEFLATE);
        assert_eq!(dec.decode_frame(encoding, &wire, src.len()).unwrap(), src);

        // Malicious header claiming 100 MiB payload is rejected on the 5-byte header alone.
        let mut bad = vec![ENCODING_DEFLATE];
        bad.extend_from_slice(&(100_000_000u32).to_le_bytes());
        let mut bad_cursor = std::io::Cursor::new(bad);
        assert!(read_chunk_frame(&mut bad_cursor, 4096).await.is_err());
    }
}
