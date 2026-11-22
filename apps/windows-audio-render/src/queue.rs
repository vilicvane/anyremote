use anyhow::{Result, ensure};
use std::collections::VecDeque;

pub(super) const FRAME_BYTES: usize = 4;
// Sixty milliseconds of stereo PCM. Losing the oldest unrendered frames
// keeps a stalled endpoint from adding ever more interactive latency.
const CAPACITY: usize = 48 * 60 * FRAME_BYTES;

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
