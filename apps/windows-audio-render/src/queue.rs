use anyhow::{Result, ensure};
use std::collections::VecDeque;

pub(super) const FRAME_BYTES: usize = 4;
// 320 ms of stereo PCM gives the adaptive jitter buffer (60–160 ms target)
// ample headroom for Wi-Fi/Tailscale arrival bursts without hard-dropping audio.
pub(super) const CAPACITY_FRAMES: usize = 48 * 320;
const CAPACITY: usize = CAPACITY_FRAMES * FRAME_BYTES;

#[derive(Default)]
pub(super) struct Queue {
    bytes: VecDeque<u8>,
}

impl Queue {
    pub fn push(&mut self, pcm: &[u8]) -> Result<()> {
        ensure!(
            !pcm.is_empty() && pcm.len().is_multiple_of(FRAME_BYTES),
            "invalid stereo PCM packet"
        );
        let pcm = &pcm[pcm.len().saturating_sub(CAPACITY)..];
        let remove = self.bytes.len().saturating_sub(CAPACITY - pcm.len());
        self.bytes.drain(..remove);
        self.bytes.extend(pcm);
        Ok(())
    }

    pub fn frames(&self) -> usize {
        self.bytes.len() / FRAME_BYTES
    }

    pub fn peek_frame(&self, frame_index: usize) -> Option<[i16; 2]> {
        let offset = frame_index.checked_mul(FRAME_BYTES)?;
        if offset + FRAME_BYTES > self.bytes.len() {
            return None;
        }
        Some([
            i16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]]),
            i16::from_le_bytes([self.bytes[offset + 2], self.bytes[offset + 3]]),
        ])
    }

    pub fn pop_frame(&mut self) -> Option<[i16; 2]> {
        let frame = self.peek_frame(0)?;
        self.bytes.drain(..FRAME_BYTES);
        Some(frame)
    }

    pub fn peek_frames_into(&self, count: usize, dst: &mut Vec<[i16; 2]>) -> usize {
        let available = self.frames().min(count);
        dst.reserve(available);
        for i in 0..available {
            if let Some(frame) = self.peek_frame(i) {
                dst.push(frame);
            }
        }
        available
    }

    pub fn discard_frames(&mut self, count: usize) -> usize {
        let drop_frames = self.frames().min(count);
        self.bytes.drain(..drop_frames * FRAME_BYTES);
        drop_frames
    }

    pub fn fill(&mut self, buffer: &mut [u8]) {
        debug_assert!(buffer.len().is_multiple_of(FRAME_BYTES) && buffer.len() <= self.bytes.len());
        let (head, tail) = self.bytes.as_slices();
        let n = head.len().min(buffer.len());
        let (first, last) = buffer.split_at_mut(n);
        first.copy_from_slice(&head[..n]);
        last.copy_from_slice(&tail[..last.len()]);
        self.bytes.drain(..buffer.len());
    }
    pub fn clear(&mut self) {
        self.bytes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stall_keeps_latest_complete_stereo_frames_and_partial_reads_keep_order() {
        let mut queue = Queue::default();
        queue.push(&vec![1; CAPACITY - 4]).unwrap();
        queue.push(&[2; 12]).unwrap();
        assert_eq!(queue.frames() * 4, CAPACITY);
        let mut old = vec![0; CAPACITY - 12];
        queue.fill(&mut old);
        assert!(old.iter().all(|b| *b == 1));
        queue.push(&[3; 8]).unwrap();
        let mut rest = [0; 20];
        queue.fill(&mut rest);
        assert_eq!(&rest[..12], &[2; 12]);
        assert_eq!(&rest[12..], &[3; 8]);
        assert!(queue.push(&[1; 7]).is_err());
        queue.push(&vec![6; CAPACITY + 8]).unwrap();
        assert_eq!(queue.frames() * 4, CAPACITY);
        queue.clear();
        assert_eq!(queue.frames(), 0);
    }
}
