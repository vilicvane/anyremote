//! `[MS-RDPEGFX]` dynamic virtual channel framing, RDP 8.0 (`ZGFX`) bulk
//! decompression, and `RDPGFX_FRAME_ACKNOWLEDGE_PDU` generation.
//!
//! Immediately acknowledging `RDPGFX_END_FRAME_PDU` keeps `rdpcorets`,
//! `RDPUDD`, and `dwm.exe` running at full 60 FPS during active motion (and
//! avoids WGC starvation, `DwmGetWindowAttribute` stalls during `MS-RDPEDISP`
//! layout changes, and 10 s `dxgkrnl` watchdog dumps on disconnect), while
//! emitting zero frames and consuming 0% CPU whenever the desktop is static.

use super::protocol::{build_dvc_data_packets, push_u16_le, push_u32_le, read_u16_le, read_u32_le};

const MAX_DVC_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SEGMENT_OUTPUT_BYTES: usize = 65_536;
const MAX_TOTAL_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const HISTORY_SIZE: usize = 2_500_000;

const ZGFX_SEGMENTED_SINGLE: u8 = 0xE0;
const ZGFX_SEGMENTED_MULTIPART: u8 = 0xE1;
const PACKET_COMPRESSED: u8 = 0x20;

const RDPGFX_CMDID_ENDFRAME: u16 = 0x000C;
const RDPGFX_CMDID_FRAMEACKNOWLEDGE: u16 = 0x000D;
const RDPGFX_CMDID_RESETGRAPHICS: u16 = 0x000E;

#[derive(Clone, Copy)]
struct ZgfxToken {
    prefix_len: u8,
    prefix_code: u16,
    value_bits: u8,
    is_match: bool,
    value_base: u32,
}

/// `[MS-RDPEGFX]` Section 3.1.9.1.2 static Huffman prefix table.
const ZGFX_TOKEN_TABLE: &[ZgfxToken] = &[
    ZgfxToken {
        prefix_len: 1,
        prefix_code: 0,
        value_bits: 8,
        is_match: false,
        value_base: 0,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 17,
        value_bits: 5,
        is_match: true,
        value_base: 0,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 18,
        value_bits: 7,
        is_match: true,
        value_base: 32,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 19,
        value_bits: 9,
        is_match: true,
        value_base: 160,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 20,
        value_bits: 10,
        is_match: true,
        value_base: 672,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 21,
        value_bits: 12,
        is_match: true,
        value_base: 1_696,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 24,
        value_bits: 0,
        is_match: false,
        value_base: 0x00,
    },
    ZgfxToken {
        prefix_len: 5,
        prefix_code: 25,
        value_bits: 0,
        is_match: false,
        value_base: 0x01,
    },
    ZgfxToken {
        prefix_len: 6,
        prefix_code: 44,
        value_bits: 14,
        is_match: true,
        value_base: 5_792,
    },
    ZgfxToken {
        prefix_len: 6,
        prefix_code: 45,
        value_bits: 15,
        is_match: true,
        value_base: 22_176,
    },
    ZgfxToken {
        prefix_len: 6,
        prefix_code: 52,
        value_bits: 0,
        is_match: false,
        value_base: 0x02,
    },
    ZgfxToken {
        prefix_len: 6,
        prefix_code: 53,
        value_bits: 0,
        is_match: false,
        value_base: 0x03,
    },
    ZgfxToken {
        prefix_len: 6,
        prefix_code: 54,
        value_bits: 0,
        is_match: false,
        value_base: 0xFF,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 92,
        value_bits: 18,
        is_match: true,
        value_base: 54_944,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 93,
        value_bits: 20,
        is_match: true,
        value_base: 317_088,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 110,
        value_bits: 0,
        is_match: false,
        value_base: 0x04,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 111,
        value_bits: 0,
        is_match: false,
        value_base: 0x05,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 112,
        value_bits: 0,
        is_match: false,
        value_base: 0x06,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 113,
        value_bits: 0,
        is_match: false,
        value_base: 0x07,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 114,
        value_bits: 0,
        is_match: false,
        value_base: 0x08,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 115,
        value_bits: 0,
        is_match: false,
        value_base: 0x09,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 116,
        value_bits: 0,
        is_match: false,
        value_base: 0x0A,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 117,
        value_bits: 0,
        is_match: false,
        value_base: 0x0B,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 118,
        value_bits: 0,
        is_match: false,
        value_base: 0x3A,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 119,
        value_bits: 0,
        is_match: false,
        value_base: 0x3B,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 120,
        value_bits: 0,
        is_match: false,
        value_base: 0x3C,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 121,
        value_bits: 0,
        is_match: false,
        value_base: 0x3D,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 122,
        value_bits: 0,
        is_match: false,
        value_base: 0x3E,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 123,
        value_bits: 0,
        is_match: false,
        value_base: 0x3F,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 124,
        value_bits: 0,
        is_match: false,
        value_base: 0x40,
    },
    ZgfxToken {
        prefix_len: 7,
        prefix_code: 125,
        value_bits: 0,
        is_match: false,
        value_base: 0x80,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 188,
        value_bits: 20,
        is_match: true,
        value_base: 1_365_664,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 189,
        value_bits: 21,
        is_match: true,
        value_base: 2_414_240,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 252,
        value_bits: 0,
        is_match: false,
        value_base: 0x0C,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 253,
        value_bits: 0,
        is_match: false,
        value_base: 0x38,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 254,
        value_bits: 0,
        is_match: false,
        value_base: 0x39,
    },
    ZgfxToken {
        prefix_len: 8,
        prefix_code: 255,
        value_bits: 0,
        is_match: false,
        value_base: 0x66,
    },
    ZgfxToken {
        prefix_len: 9,
        prefix_code: 380,
        value_bits: 22,
        is_match: true,
        value_base: 4_511_392,
    },
    ZgfxToken {
        prefix_len: 9,
        prefix_code: 381,
        value_bits: 23,
        is_match: true,
        value_base: 8_705_696,
    },
    ZgfxToken {
        prefix_len: 9,
        prefix_code: 382,
        value_bits: 24,
        is_match: true,
        value_base: 17_094_304,
    },
];

/// Compile-time 9-bit prefix lookup table mapping any 9-bit lookahead to its
/// `ZGFX_TOKEN_TABLE` index (`0xFF` for invalid prefixes), replacing the
/// per-token 40-entry linear bit-by-bit scan.
const ZGFX_LUT_INVALID: u8 = 0xFF;
const ZGFX_LUT: [u8; 512] = {
    let mut lut = [ZGFX_LUT_INVALID; 512];
    let mut i = 0usize;
    while i < ZGFX_TOKEN_TABLE.len() {
        let tok = ZGFX_TOKEN_TABLE[i];
        let shift = 9 - tok.prefix_len;
        let start = (tok.prefix_code as usize) << shift;
        let count = 1usize << shift;
        let mut j = 0usize;
        while j < count {
            lut[start + j] = i as u8;
            j += 1;
        }
        i += 1;
    }
    lut
};

struct BitReader<'a> {
    input: &'a [u8],
    pos: usize,
    bits_remaining: usize,
    bits_current: u64,
    nbits_current: u8,
}

impl<'a> BitReader<'a> {
    fn new(input: &'a [u8], unused_trailing_bits: u8) -> Option<Self> {
        let total_bits = input.len().checked_mul(8)?;
        let unused = usize::from(unused_trailing_bits);
        if unused > total_bits {
            return None;
        }
        Some(Self {
            input,
            pos: 0,
            bits_remaining: total_bits - unused,
            bits_current: 0,
            nbits_current: 0,
        })
    }

    fn ensure_bits(&mut self, nbits: u8) {
        while self.nbits_current < nbits && self.pos < self.input.len() {
            let byte = self.input[self.pos];
            self.pos += 1;
            self.bits_current = (self.bits_current << 8) | u64::from(byte);
            self.nbits_current += 8;
        }
    }

    fn decode_zgfx_token(&mut self) -> Option<ZgfxToken> {
        if self.bits_remaining == 0 {
            return None;
        }
        self.ensure_bits(9);
        let avail = self.nbits_current.min(self.bits_remaining.min(9) as u8);
        if avail == 0 {
            return None;
        }
        // Left-align the next `avail` bits into a 9-bit index (trailing bits 0).
        let top = (self.bits_current >> (self.nbits_current - avail)) as usize;
        let idx = (top << (9 - avail)) & 0x1FF;
        let entry = ZGFX_LUT[idx];
        if entry == ZGFX_LUT_INVALID {
            return None;
        }
        let tok = ZGFX_TOKEN_TABLE[usize::from(entry)];
        if usize::from(tok.prefix_len) > self.bits_remaining {
            return None;
        }
        self.bits_remaining -= usize::from(tok.prefix_len);
        self.nbits_current -= tok.prefix_len;
        if self.nbits_current == 0 {
            self.bits_current = 0;
        } else {
            self.bits_current &= (1u64 << self.nbits_current) - 1;
        }
        Some(tok)
    }

    fn read_bits(&mut self, nbits: u8) -> Option<u32> {
        if nbits == 0 {
            return Some(0);
        }
        let n = usize::from(nbits);
        if n > self.bits_remaining || nbits > 32 {
            return None;
        }
        while self.nbits_current < nbits {
            let byte = *self.input.get(self.pos)?;
            self.pos += 1;
            self.bits_current = (self.bits_current << 8) | u64::from(byte);
            self.nbits_current += 8;
        }
        self.bits_remaining -= n;
        self.nbits_current -= nbits;
        let value = (self.bits_current >> self.nbits_current) as u32;
        if self.nbits_current == 0 {
            self.bits_current = 0;
        } else {
            self.bits_current &= (1u64 << self.nbits_current) - 1;
        }
        Some(value)
    }

    fn read_unencoded_bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        // Discard remaining bits in the current partial byte to reach byte boundary.
        let discard = usize::from(self.nbits_current);
        if discard > self.bits_remaining {
            return None;
        }
        self.bits_remaining -= discard;
        self.nbits_current = 0;
        self.bits_current = 0;

        let need_bits = count.checked_mul(8)?;
        if need_bits > self.bits_remaining {
            return None;
        }
        let end = self.pos.checked_add(count)?;
        let slice = self.input.get(self.pos..end)?;
        self.pos = end;
        self.bits_remaining -= need_bits;
        Some(slice)
    }
}

struct ZgfxDecoder {
    history: Vec<u8>,
    history_index: usize,
    history_filled: usize,
}

impl Default for ZgfxDecoder {
    fn default() -> Self {
        Self {
            history: vec![0u8; HISTORY_SIZE],
            history_index: 0,
            history_filled: 0,
        }
    }
}

impl ZgfxDecoder {
    fn write_history(&mut self, src: &[u8]) {
        if src.is_empty() {
            return;
        }
        if src.len() >= HISTORY_SIZE {
            let tail = &src[src.len() - HISTORY_SIZE..];
            self.history.copy_from_slice(tail);
            self.history_index = 0;
            self.history_filled = HISTORY_SIZE;
            return;
        }
        let first = (HISTORY_SIZE - self.history_index).min(src.len());
        self.history[self.history_index..self.history_index + first].copy_from_slice(&src[..first]);
        let rem = src.len() - first;
        if rem > 0 {
            self.history[..rem].copy_from_slice(&src[first..]);
        }
        self.history_index = (self.history_index + src.len()) % HISTORY_SIZE;
        self.history_filled = self
            .history_filled
            .saturating_add(src.len())
            .min(HISTORY_SIZE);
    }

    fn read_history_match(&self, distance: usize, count: usize, out: &mut Vec<u8>) -> bool {
        if distance == 0 || distance > self.history_filled || count == 0 {
            return false;
        }
        let start_out = out.len();
        let initial = count.min(distance);
        let idx = (self.history_index + HISTORY_SIZE - distance) % HISTORY_SIZE;
        let first = (HISTORY_SIZE - idx).min(initial);
        out.extend_from_slice(&self.history[idx..idx + first]);
        let second = initial - first;
        if second > 0 {
            out.extend_from_slice(&self.history[..second]);
        }
        // Handle overlapping run-length matches where count > distance.
        while out.len() - start_out < count {
            let have = out.len() - start_out;
            let copy = have.min(count - have);
            let old_len = out.len();
            out.resize(old_len + copy, 0);
            out.copy_within(start_out..start_out + copy, old_len);
        }
        true
    }

    fn decompress_segment(&mut self, segment: &[u8], out: &mut Vec<u8>) -> bool {
        if segment.len() < 2 {
            return false;
        }
        let flags = segment[0];
        let body = &segment[1..];
        let seg_start = out.len();

        if (flags & PACKET_COMPRESSED) == 0 {
            if body.len() > MAX_SEGMENT_OUTPUT_BYTES {
                return false;
            }
            self.write_history(body);
            out.extend_from_slice(body);
            return true;
        }

        let Some((&unused_bits, compressed)) = body.split_last() else {
            return false;
        };
        let Some(mut reader) = BitReader::new(compressed, unused_bits) else {
            return false;
        };

        while reader.bits_remaining > 0 {
            let Some(token) = reader.decode_zgfx_token() else {
                return false;
            };

            if !token.is_match {
                let Some(val) = reader.read_bits(token.value_bits) else {
                    return false;
                };
                if out.len() - seg_start >= MAX_SEGMENT_OUTPUT_BYTES {
                    return false;
                }
                let byte = (token.value_base + val) as u8;
                self.history[self.history_index] = byte;
                let next_index = self.history_index + 1;
                self.history_index = if next_index == HISTORY_SIZE {
                    0
                } else {
                    next_index
                };
                if self.history_filled < HISTORY_SIZE {
                    self.history_filled += 1;
                }
                out.push(byte);
            } else {
                let Some(val) = reader.read_bits(token.value_bits) else {
                    return false;
                };
                let distance = (token.value_base + val) as usize;
                if distance != 0 {
                    let Some(first_len_bit) = reader.read_bits(1) else {
                        return false;
                    };
                    let count = if first_len_bit == 0 {
                        3usize
                    } else {
                        let mut base = 4usize;
                        let mut extra = 2u8;
                        loop {
                            let Some(bit) = reader.read_bits(1) else {
                                return false;
                            };
                            if bit == 0 {
                                break;
                            }
                            let Some(next_base) = base.checked_mul(2) else {
                                return false;
                            };
                            let Some(next_extra) = extra.checked_add(1) else {
                                return false;
                            };
                            base = next_base;
                            extra = next_extra;
                            if extra > 20 {
                                return false;
                            }
                        }
                        let Some(rem) = reader.read_bits(extra) else {
                            return false;
                        };
                        base + (rem as usize)
                    };
                    if count > MAX_SEGMENT_OUTPUT_BYTES.saturating_sub(out.len() - seg_start) {
                        return false;
                    }
                    let before = out.len();
                    if !self.read_history_match(distance, count, out) {
                        return false;
                    }
                    self.write_history(&out[before..]);
                } else {
                    let Some(raw_count) = reader.read_bits(15) else {
                        return false;
                    };
                    let count = raw_count as usize;
                    if count > MAX_SEGMENT_OUTPUT_BYTES.saturating_sub(out.len() - seg_start) {
                        return false;
                    }
                    let Some(raw) = reader.read_unencoded_bytes(count) else {
                        return false;
                    };
                    self.write_history(raw);
                    out.extend_from_slice(raw);
                }
            }
        }
        true
    }

    fn decompress_into(&mut self, src: &[u8], out: &mut Vec<u8>) -> bool {
        out.clear();
        let Some(&descriptor) = src.first() else {
            return false;
        };
        match descriptor {
            ZGFX_SEGMENTED_SINGLE => {
                out.reserve(src.len().min(MAX_SEGMENT_OUTPUT_BYTES));
                self.decompress_segment(&src[1..], out)
            }
            ZGFX_SEGMENTED_MULTIPART => {
                if src.len() < 7 {
                    return false;
                }
                let segment_count = usize::from(read_u16_le(src, 1));
                let uncompressed_size = read_u32_le(src, 3) as usize;
                if uncompressed_size > MAX_TOTAL_OUTPUT_BYTES {
                    return false;
                }
                out.reserve(uncompressed_size.min(256 * 1024));
                let mut off = 7usize;
                for _ in 0..segment_count {
                    if off + 4 > src.len() {
                        return false;
                    }
                    let seg_len = read_u32_le(src, off) as usize;
                    off += 4;
                    let Some(end) = off.checked_add(seg_len) else {
                        return false;
                    };
                    if end > src.len() {
                        return false;
                    }
                    if !self.decompress_segment(&src[off..end], out) {
                        return false;
                    }
                    if out.len() > uncompressed_size {
                        return false;
                    }
                    off = end;
                }
                out.len() == uncompressed_size
            }
            _ => false,
        }
    }
}

/// Events extracted from a server-to-client `Microsoft::Windows::RDS::Graphics` message.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GfxBatch {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) reset_graphics: bool,
    pub(crate) end_frame_ids: Vec<u32>,
}

const MAX_RETAINED_SCRATCH_BYTES: usize = 1024 * 1024;

/// Reassembles DVC fragments and decodes `[MS-RDPEGFX]` frames on the
/// `Microsoft::Windows::RDS::Graphics` dynamic virtual channel.
#[derive(Default)]
pub(crate) struct RdpGfxSink {
    decoder: ZgfxDecoder,
    dvc_buf: Vec<u8>,
    dvc_expected_len: Option<usize>,
    discarding_dvc: bool,
    pdu_tail: Vec<u8>,
    scratch_out: Vec<u8>,
}

impl RdpGfxSink {
    /// Feed one `DYNVC_DATA_FIRST` or `DYNVC_DATA` chunk and return any
    /// `RESET_GRAPHICS` / `END_FRAME` notifications parsed from completed segments.
    pub(crate) fn handle_dvc_chunk(
        &mut self,
        is_first: bool,
        first_total_len: Option<usize>,
        chunk: &[u8],
    ) -> GfxBatch {
        if is_first {
            self.dvc_buf.clear();
            self.discarding_dvc = false;
            let total = first_total_len.unwrap_or(chunk.len());
            if total > MAX_DVC_MESSAGE_BYTES {
                self.dvc_expected_len = Some(total);
                self.discarding_dvc = true;
                return GfxBatch::default();
            }
            if chunk.len() >= total {
                self.dvc_expected_len = None;
                return self.process_segmented(&chunk[..total]);
            }
            self.dvc_expected_len = Some(total);
            self.dvc_buf.extend_from_slice(chunk);
            return GfxBatch::default();
        }

        let Some(expected) = self.dvc_expected_len else {
            return self.process_segmented(chunk);
        };
        if self.discarding_dvc {
            let received = self.dvc_buf.len().saturating_add(chunk.len());
            if received >= expected {
                self.dvc_expected_len = None;
                self.discarding_dvc = false;
                self.dvc_buf.clear();
            } else {
                // Track byte progress cheaply without storing oversized payloads.
                self.dvc_buf.clear();
                self.dvc_expected_len = Some(expected.saturating_sub(chunk.len()));
            }
            return GfxBatch::default();
        }

        self.dvc_buf.extend_from_slice(chunk);
        if self.dvc_buf.len() < expected {
            return GfxBatch::default();
        }
        self.dvc_expected_len = None;
        let msg = std::mem::take(&mut self.dvc_buf);
        self.process_segmented(&msg[..expected])
    }

    fn process_segmented(&mut self, data: &[u8]) -> GfxBatch {
        if !self.decoder.decompress_into(data, &mut self.scratch_out) {
            // Reset any partial PDU tail on decompression error rather than
            // corrupting subsequent frames.
            self.pdu_tail.clear();
            self.scratch_out.clear();
            return GfxBatch::default();
        }

        let buf_storage;
        let buf: &[u8] = if self.pdu_tail.is_empty() {
            &self.scratch_out
        } else {
            let mut combined = std::mem::take(&mut self.pdu_tail);
            combined.extend_from_slice(&self.scratch_out);
            buf_storage = combined;
            &buf_storage
        };

        let mut batch = GfxBatch::default();
        let mut off = 0usize;
        while off + 8 <= buf.len() {
            let cmd_id = read_u16_le(buf, off);
            let pdu_len = read_u32_le(buf, off + 4) as usize;
            if !(8..=MAX_TOTAL_OUTPUT_BYTES).contains(&pdu_len) {
                // Corrupt length; discard remainder of this decompressed block.
                self.shrink_scratch_if_oversized();
                return batch;
            }
            if off + pdu_len > buf.len() {
                break;
            }
            match cmd_id {
                RDPGFX_CMDID_ENDFRAME if pdu_len >= 12 => {
                    let frame_id = read_u32_le(buf, off + 8);
                    batch.end_frame_ids.push(frame_id);
                }
                RDPGFX_CMDID_RESETGRAPHICS => {
                    batch.reset_graphics = true;
                }
                _ => {}
            }
            off += pdu_len;
        }
        if off < buf.len() && buf.len() - off <= MAX_DVC_MESSAGE_BYTES {
            self.pdu_tail.extend_from_slice(&buf[off..]);
        }
        self.shrink_scratch_if_oversized();
        batch
    }

    fn shrink_scratch_if_oversized(&mut self) {
        self.scratch_out.clear();
        if self.scratch_out.capacity() > MAX_RETAINED_SCRATCH_BYTES {
            self.scratch_out.shrink_to(MAX_RETAINED_SCRATCH_BYTES);
        }
    }
}

/// Build `RDPGFX_FRAME_ACKNOWLEDGE_PDU` (`0x000D`) wrapped in `drdynvc`.
pub(crate) fn build_rdpgfx_frame_ack(
    dvc_channel_id: u32,
    frame_id: u32,
    total_frames_decoded: u32,
    queue_depth: u32,
) -> Vec<u8> {
    let mut pdu = Vec::with_capacity(20);
    push_u16_le(&mut pdu, RDPGFX_CMDID_FRAMEACKNOWLEDGE);
    push_u16_le(&mut pdu, 0);
    push_u32_le(&mut pdu, 20);
    push_u32_le(&mut pdu, queue_depth);
    push_u32_le(&mut pdu, frame_id);
    push_u32_le(&mut pdu, total_frames_decoded);

    build_dvc_data_packets(dvc_channel_id, &pdu)
        .into_iter()
        .next()
        .expect("single 20-byte frame-ack packet")
}
