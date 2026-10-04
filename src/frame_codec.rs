//! Independent lossless BGRA blocks. Replacing a queued image never breaks a
//! decoder reference chain. Allocate only from already validated image bounds.
use std::io::{self, Read, Write};
use std::time::Instant;

use crate::frame_limits::MAX_FRAME_BYTES;

#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub raw_bytes: usize,
    pub wire_bytes: usize,
    pub encode_us: u64,
    pub compressed: bool,
}

pub fn write(writer: &mut impl Write, bgra: &[u8], compress: bool) -> io::Result<Stats> {
    if bgra.len() > MAX_FRAME_BYTES {
        return Err(invalid("image exceeds decoded size limit"));
    }
    let began = Instant::now();
    let encoded = if compress && !bgra.is_empty() {
        lz4_flex::block::compress(bgra)
    } else {
        Vec::new()
    };
    let compressed = !encoded.is_empty() && encoded.len() < bgra.len();
    let payload = if compressed { &encoded[..] } else { bgra };
    let encode_us = began.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    writer.write_all(&[u8::from(compressed)])?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    Ok(Stats {
        raw_bytes: bgra.len(),
        wire_bytes: payload.len() + 5,
        encode_us,
        compressed,
    })
}

pub fn read(reader: &mut impl Read, decoded_bytes: usize) -> io::Result<Vec<u8>> {
    read_timed(reader, decoded_bytes).map(|(pixels, _)| pixels)
}

/// Reports codec work only, excluding time waiting for the transport.
pub fn read_timed(reader: &mut impl Read, decoded_bytes: usize) -> io::Result<(Vec<u8>, u64)> {
    if decoded_bytes > MAX_FRAME_BYTES {
        return Err(invalid("image exceeds decoded size limit"));
    }
    let mut header = [0; 5];
    reader.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
    if length > MAX_FRAME_BYTES || length > decoded_bytes {
        return Err(invalid("encoded image exceeds bounded decoded size"));
    }
    match header[0] {
        0 if length == decoded_bytes => {
            let mut bgra = vec![0; length];
            reader.read_exact(&mut bgra)?;
            Ok((bgra, 0))
        }
        1 if length > 0 && length < decoded_bytes => {
            let mut encoded = vec![0; length];
            reader.read_exact(&mut encoded)?;
            let began = Instant::now();
            let mut bgra = vec![0; decoded_bytes];
            let actual = lz4_flex::block::decompress_into(&encoded, &mut bgra)
                .map_err(|_| invalid("invalid LZ4 image"))?;
            if actual != decoded_bytes {
                return Err(invalid("decoded image length mismatch"));
            }
            Ok((bgra, began.elapsed().as_micros() as u64))
        }
        _ => Err(invalid("invalid image codec or payload length")),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_frames_round_trip_and_leave_next_message_intact() {
        let frames = [
            vec![255; 640 * 480 * 4],
            (0..256).cycle().take(4000).map(|v| v as u8).collect(),
            vec![],
        ];
        let mut stream = vec![];
        for frame in &frames {
            write(&mut stream, frame, true).unwrap();
        }
        let mut reader = &stream[..];
        for frame in &frames {
            assert_eq!(read(&mut reader, frame.len()).unwrap(), *frame);
        }
        assert!(reader.is_empty());
        let mut selected = vec![];
        write(&mut selected, &frames[1], true).unwrap();
        assert_eq!(
            read(&mut &selected[..], frames[1].len()).unwrap(),
            frames[1]
        );
    }
    #[test]
    fn raw_mode_and_short_incompressible_payloads_are_exact() {
        for bytes in [vec![], vec![1, 2, 3, 4], vec![17; 4096]] {
            for compress in [false, true] {
                let mut stream = vec![];
                let stats = write(&mut stream, &bytes, compress).unwrap();
                assert_eq!(stats.raw_bytes, bytes.len());
                assert_eq!(stats.wire_bytes, stream.len());
                assert_eq!(read(&mut &stream[..], bytes.len()).unwrap(), bytes);
            }
        }
    }
    #[test]
    fn refuses_unbounded_truncated_and_malformed_images() {
        for header in [
            [2, 0, 0, 0, 0],
            [0, 255, 255, 255, 255],
            [0, 3, 0, 0, 0],
            [1, 0, 0, 0, 0],
            [1, 4, 0, 0, 0],
        ] {
            assert!(read(&mut &header[..], 4).is_err());
        }
        assert!(read(&mut &[0, 4, 0, 0, 0, 1][..], 4).is_err());
        assert!(read(&mut &[1, 1, 0, 0, 0, 255][..], 16).is_err());
        assert!(read(&mut &[][..], MAX_FRAME_BYTES + 1).is_err());
        let mut stream = vec![];
        write(&mut stream, &vec![0; 4096], true).unwrap();
        assert!(read(&mut &stream[..], 4097).is_err());
    }
}
