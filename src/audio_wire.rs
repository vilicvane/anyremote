//! Independently framed PCM stream. One authenticated socket is one generation.
#![allow(dead_code)]
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
};

pub const RATE: u32 = 48_000;
pub const ALIGN: usize = 4;
pub const MAX_PACKET_FRAMES: usize = 4_800;
pub const QUEUE_FRAMES: usize = 4_800; // 100 ms hard ceiling, never a prebuffer delay.

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub pid: u32,
    pub hwnd: u64,
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
}
#[derive(Debug)]
pub struct Packet {
    pub first_frame: u64,
    pub qpc_100ns: u64,
    pub flags: u32,
    pub pcm: Vec<u8>,
}
impl Packet {
    pub fn frames(&self) -> usize {
        self.pcm.len() / ALIGN
    }
}
#[derive(Debug)]
pub enum Message {
    Ready(Ready),
    Pcm(Packet),
    End(String),
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn write(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    let (tag, bytes) = match message {
        Message::Ready(value) => (1, serde_json::to_vec(value).map_err(io::Error::other)?),
        Message::Pcm(p) => {
            if p.frames() == 0
                || p.frames() > MAX_PACKET_FRAMES
                || !p.pcm.len().is_multiple_of(ALIGN)
            {
                return Err(invalid("Invalid PCM size"));
            }
            let mut data = Vec::with_capacity(20 + p.pcm.len());
            data.extend_from_slice(&p.first_frame.to_le_bytes());
            data.extend_from_slice(&p.qpc_100ns.to_le_bytes());
            data.extend_from_slice(&p.flags.to_le_bytes());
            data.extend_from_slice(&p.pcm);
            (2, data)
        }
        Message::End(value) => (3, value.as_bytes().to_vec()),
    };
    if bytes.len()
        > if tag == 2 {
            MAX_PACKET_FRAMES * ALIGN + 20
        } else {
            4096
        }
    {
        return Err(invalid("Audio message too large"));
    }
    writer.write_all(&[b'A', b'R', 1, tag])?;
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)
}
pub fn read(reader: &mut impl Read) -> io::Result<Message> {
    let mut header = [0; 8];
    reader.read_exact(&mut header)?;
    if header[..3] != [b'A', b'R', 1] || !(1..=3).contains(&header[3]) {
        return Err(invalid("Invalid audio header"));
    }
    let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let tag = header[3];
    if length == 0
        || length
            > if tag == 2 {
                MAX_PACKET_FRAMES * ALIGN + 20
            } else {
                4096
            }
    {
        return Err(invalid("Audio message exceeds limit"));
    }
    if tag == 2 && (length <= 20 || !(length - 20).is_multiple_of(ALIGN)) {
        return Err(invalid("Unaligned PCM data"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    Ok(match tag {
        1 => {
            let ready: Ready = serde_json::from_slice(&data).map_err(io::Error::other)?;
            if ready.pid == 0
                || ready.hwnd == 0
                || ready.rate != RATE
                || ready.channels != 2
                || ready.bits != 16
            {
                return Err(invalid("Unsupported audio format or source"));
            }
            Message::Ready(ready)
        }
        2 => Message::Pcm(Packet {
            first_frame: u64::from_le_bytes(data[..8].try_into().unwrap()),
            qpc_100ns: u64::from_le_bytes(data[8..16].try_into().unwrap()),
            flags: u32::from_le_bytes(data[16..20].try_into().unwrap()),
            pcm: data.split_off(20),
        }),
        _ => Message::End(String::from_utf8(data).map_err(io::Error::other)?),
    })
}

/// Drop complete oldest packets under backpressure. Samples never accumulate
/// an unbounded delay, and first_frame makes the discontinuity observable.
#[derive(Default)]
pub struct Queue {
    packets: VecDeque<Packet>,
    pub frames: usize,
    pub dropped: u64,
}
impl Queue {
    pub fn push(&mut self, packet: Packet) {
        let count = packet.frames();
        if count > QUEUE_FRAMES {
            self.dropped += count as u64;
            return;
        }
        while self.frames + count > QUEUE_FRAMES {
            if let Some(p) = self.pop() {
                self.dropped += p.frames() as u64;
            }
        }
        self.frames += count;
        self.packets.push_back(packet);
    }
    pub fn pop(&mut self) -> Option<Packet> {
        let packet = self.packets.pop_front()?;
        self.frames -= packet.frames();
        Some(packet)
    }
    pub fn clear(&mut self) {
        self.packets.clear();
        self.frames = 0;
    }
    pub fn copy_into(&mut self, dst: &mut [u8]) -> usize {
        let mut written = 0;
        while written < dst.len() {
            let Some(front) = self.packets.front_mut() else {
                break;
            };
            let n = (dst.len() - written).min(front.pcm.len());
            dst[written..written + n].copy_from_slice(&front.pcm[..n]);
            front.pcm.drain(..n);
            front.first_frame += (n / ALIGN) as u64;
            self.frames -= n / ALIGN;
            written += n;
            if front.pcm.is_empty() {
                self.packets.pop_front();
            }
        }
        written / ALIGN
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(first: u64, frames: usize) -> Packet {
        Packet {
            first_frame: first,
            qpc_100ns: 42,
            flags: 0,
            pcm: vec![7; frames * ALIGN],
        }
    }
    #[test]
    fn wire_roundtrip_and_truncation() {
        let mut bytes = vec![];
        write(&mut bytes, &Message::Pcm(packet(480, 480))).unwrap();
        let Message::Pcm(p) = read(&mut &bytes[..]).unwrap() else {
            panic!()
        };
        assert_eq!(p.first_frame, 480);
        assert_eq!(p.frames(), 480);
        for n in [0, 7, 8, 27, bytes.len() - 1] {
            assert!(read(&mut &bytes[..n]).is_err());
        }
    }
    #[test]
    fn rejects_length_before_allocating() {
        assert!(read(&mut &b"AR\x01\x02\xff\xff\xff\xff"[..]).is_err());
        assert!(read(&mut &b"AR\x01\x02\x15\x00\x00\x00"[..]).is_err());
    }
    #[test]
    fn queue_bounds_latency_and_preserves_sample_order() {
        let mut q = Queue::default();
        for n in 0..12 {
            q.push(packet(n * 480, 480));
        }
        assert_eq!(q.frames, 4800);
        assert_eq!(q.dropped, 960);
        assert_eq!(q.pop().unwrap().first_frame, 960);
        let mut dst = vec![0; 100 * ALIGN];
        assert_eq!(q.copy_into(&mut dst), 100);
        assert_eq!(q.pop().unwrap().first_frame, 1540);
        q.clear();
        assert_eq!(q.frames, 0);
        assert!(q.pop().is_none());
    }
}
