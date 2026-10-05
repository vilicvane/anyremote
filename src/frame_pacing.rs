//! Capture rate policy. Native WGC pacing is preferred; older Windows only
//! waits for a deadline when a real frame is pending. No periodic wakeups.
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_FPS: u16 = 60;
pub const MAX_FPS: u16 = 240;

pub fn interval_100ns(max_fps: u16) -> Result<i64> {
    ensure!(
        max_fps <= MAX_FPS,
        "Capture frame rate must be 0..=240 (0 is unlimited)"
    );
    // Floor to the API's 100 ns precision so a nominal 60 Hz source is not
    // rejected because its period is 0.1 us shorter than a rounded-up interval.
    Ok(if max_fps == 0 {
        0
    } else {
        10_000_000 / i64::from(max_fps)
    })
}

pub struct FramePacer {
    interval: Duration,
    next: Option<Instant>,
}
impl FramePacer {
    pub fn new(max_fps: u16) -> Result<Self> {
        Ok(Self {
            interval: Duration::from_nanos(interval_100ns(max_fps)? as u64 * 100),
            next: None,
        })
    }
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.next.filter(|next| *next > now)
    }
    pub fn captured(&mut self, now: Instant) {
        self.next = (!self.interval.is_zero()).then_some(now + self.interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_idle_and_unlimited_never_wait() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(60).unwrap();
        assert_eq!(pacer.deadline(now), None);
        pacer.captured(now);
        assert_eq!(pacer.deadline(now + Duration::from_secs(1)), None);
        let mut unlimited = FramePacer::new(0).unwrap();
        unlimited.captured(now);
        assert_eq!(unlimited.deadline(now), None);
    }

    #[test]
    fn pending_last_frame_keeps_its_deadline_without_another_arrival() {
        let now = Instant::now();
        let mut pacer = FramePacer::new(60).unwrap();
        pacer.captured(now);
        let due = now + Duration::from_nanos(16_666_600);
        for us in [1, 5_000, 8_333, 16_666] {
            assert_eq!(pacer.deadline(now + Duration::from_micros(us)), Some(due));
        }
        assert_eq!(pacer.deadline(due), None);
        // A late acquisition starts a new interval; missed frames are not repaid.
        let late = due + Duration::from_millis(50);
        pacer.captured(late);
        assert_eq!(
            pacer.deadline(late),
            Some(late + Duration::from_nanos(16_666_600))
        );
    }

    #[test]
    fn invalid_rates_are_rejected_and_native_intervals_are_bounded() {
        assert!(FramePacer::new(241).is_err());
        for (fps, interval) in [
            (0, 0),
            (1, 10_000_000),
            (30, 333_333),
            (60, 166_666),
            (120, 83_333),
            (240, 41_666),
        ] {
            assert_eq!(interval_100ns(fps).unwrap(), interval);
        }
    }
}
