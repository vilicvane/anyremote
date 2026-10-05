//! Four-timestamp clock estimates from existing input/frame acknowledgements.
//! No UTC assumptions or periodic probes. Submission and display are separate endpoints.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockReply {
    pub client_send_us: u64,
    pub server_receive_us: u64,
}

#[derive(Clone)]
struct Sample {
    client_receive_us: u64,
    offset_us: f64,
    rtt_us: u64,
}

#[derive(Clone, Default)]
pub struct ClockEstimate {
    samples: VecDeque<Sample>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FrameLatency {
    pub frame_id: u64,
    pub capture_to_submit_ms: f64,
    pub clock_uncertainty_ms: f64,
    pub clock_rtt_ms: f64,
    pub clock_sample_age_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayLatency {
    pub frame_id: u64,
    pub source_to_display_ms: f64,
    pub submit_to_display_ms: f64,
    pub server_source_us: i64,
    pub client_display_us: u64,
    pub clock_uncertainty_ms: f64,
}

impl ClockEstimate {
    pub fn display(
        &self,
        frame_id: u64,
        server_source_us: i64,
        client_submit_us: u64,
        client_display_us: u64,
    ) -> Option<DisplayLatency> {
        let display_wait = client_display_us.checked_sub(client_submit_us)?;
        let sample = self.frame(frame_id, server_source_us, client_display_us)?;
        Some(DisplayLatency {
            frame_id,
            source_to_display_ms: sample.capture_to_submit_ms,
            submit_to_display_ms: display_wait as f64 / 1000.,
            server_source_us,
            client_display_us,
            clock_uncertainty_ms: sample.clock_uncertainty_ms,
        })
    }
    pub fn observe(&mut self, reply: ClockReply, server_send_us: u64, client_receive_us: u64) {
        let Some(elapsed) = client_receive_us.checked_sub(reply.client_send_us) else {
            return;
        };
        let Some(residence) = server_send_us.checked_sub(reply.server_receive_us) else {
            return;
        };
        let Some(rtt) = elapsed.checked_sub(residence) else {
            return;
        };
        if rtt > 1_000_000 {
            return;
        }
        let offset = ((i128::from(reply.server_receive_us) - i128::from(reply.client_send_us))
            + (i128::from(server_send_us) - i128::from(client_receive_us)))
            as f64
            / 2.0;
        self.samples.push_back(Sample {
            client_receive_us,
            offset_us: offset,
            rtt_us: rtt,
        });
        while self.samples.len() > 32 {
            self.samples.pop_front();
        }
    }

    pub fn frame(
        &self,
        frame_id: u64,
        server_capture_us: i64,
        client_submit_us: u64,
    ) -> Option<FrameLatency> {
        // Minimum residual RTT reduces asymmetric queueing bias. Refresh on real
        // traffic; old samples expire instead of claiming permanent clock sync.
        let sample = self
            .samples
            .iter()
            .filter(|s| {
                client_submit_us
                    .checked_sub(s.client_receive_us)
                    .is_some_and(|age| age <= 10_000_000)
            })
            .min_by_key(|s| s.rtt_us)?;
        let age = client_submit_us - sample.client_receive_us;
        let latency = client_submit_us as f64 + sample.offset_us - server_capture_us as f64;
        if latency < 0.0 {
            return None;
        }
        Some(FrameLatency {
            frame_id,
            capture_to_submit_ms: latency / 1000.0,
            // Half residual RTT bounds path asymmetry under stable clocks. Add
            // an explicit 100 ppm drift allowance plus timestamp quantization.
            clock_uncertainty_ms: (sample.rtt_us as f64 / 2.0 + age as f64 * 0.0001 + 2.0) / 1000.0,
            clock_rtt_ms: sample.rtt_us as f64 / 1000.0,
            clock_sample_age_ms: age as f64 / 1000.0,
        })
    }
}

/// Convert WGC's QPC-derived 100 ns timestamp onto the host's Instant origin.
/// Both clocks are local to this process/machine; remote clocks are never mixed.
pub struct CaptureClock {
    offset_us: i128,
    frequency: i64,
}
impl CaptureClock {
    pub fn new(origin: std::time::Instant) -> anyhow::Result<Self> {
        use windows::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let mut frequency = 0;
        let mut counter = 0;
        unsafe {
            QueryPerformanceFrequency(&mut frequency)?;
        }
        anyhow::ensure!(frequency > 0, "Invalid QPC frequency");
        let before = origin.elapsed().as_micros() as i128;
        unsafe {
            QueryPerformanceCounter(&mut counter)?;
        }
        let after = origin.elapsed().as_micros() as i128;
        Ok(Self {
            frequency,
            offset_us: i128::from(counter) * 1_000_000 / i128::from(frequency)
                - (before + after) / 2,
        })
    }
    pub fn counter_us(&self, counter: i64) -> Option<i64> {
        (counter > 0)
            .then(|| {
                i64::try_from(
                    i128::from(counter) * 1_000_000 / i128::from(self.frequency) - self.offset_us,
                )
                .ok()
            })
            .flatten()
    }
    pub fn source_us(&self, timestamp_100ns: i64) -> Option<i64> {
        (timestamp_100ns > 0)
            .then(|| i64::try_from(i128::from(timestamp_100ns) / 10 - self.offset_us).ok())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_latency_includes_refresh_wait_and_uses_source_frame_time() {
        let mut clock = ClockEstimate::default();
        clock.observe(
            ClockReply {
                client_send_us: 0,
                server_receive_us: 1_000_100,
            },
            1_000_100,
            200,
        );
        let result = clock.display(3, 1_001_000, 6000, 16000).unwrap();
        assert_eq!(result.source_to_display_ms, 15.0);
        assert_eq!(result.submit_to_display_ms, 10.0);
        assert!(clock.display(3, 1_020_000, 6000, 16000).is_none());
        assert!(clock.display(3, 1_001_000, 17000, 16000).is_none());
    }
    #[test]
    fn offset_and_server_residence_do_not_become_frame_latency() {
        let mut clock = ClockEstimate::default();
        // Server is 1 second ahead, each network leg takes 100 us; 5 ms
        // residence must be removed from the network RTT.
        clock.observe(
            ClockReply {
                client_send_us: 10_000,
                server_receive_us: 1_010_100,
            },
            1_015_100,
            15_200,
        );
        let frame = clock.frame(7, 1_012_000, 20_000).unwrap();
        assert_eq!(frame.capture_to_submit_ms, 8.0);
        assert_eq!(frame.clock_rtt_ms, 0.2);
        assert!(frame.clock_uncertainty_ms < 0.11);
    }
    #[test]
    fn best_recent_sample_rejects_queueing_and_expires() {
        let mut clock = ClockEstimate::default();
        clock.observe(
            ClockReply {
                client_send_us: 0,
                server_receive_us: 100,
            },
            100,
            200,
        );
        clock.observe(
            ClockReply {
                client_send_us: 1000,
                server_receive_us: 1100,
            },
            1100,
            5000,
        );
        assert_eq!(
            clock.frame(1, 6000, 7000).unwrap().capture_to_submit_ms,
            1.0
        );
        assert!(clock.frame(2, 12_000_000, 13_000_000).is_none());
    }
    #[test]
    fn impossible_or_negative_samples_never_produce_a_fake_zero() {
        let mut clock = ClockEstimate::default();
        clock.observe(
            ClockReply {
                client_send_us: 100,
                server_receive_us: 1000,
            },
            900,
            200,
        );
        clock.observe(
            ClockReply {
                client_send_us: 100,
                server_receive_us: 1000,
            },
            2000,
            200,
        );
        assert!(clock.frame(1, 0, 300).is_none());
        clock.observe(
            ClockReply {
                client_send_us: 0,
                server_receive_us: 100,
            },
            100,
            200,
        );
        assert!(clock.frame(1, 2000, 300).is_none());
    }
    #[test]
    fn capture_clock_converts_local_qpc_to_host_origin() {
        let origin = std::time::Instant::now();
        let clock = CaptureClock::new(origin).unwrap();
        use windows::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let (mut counter, mut frequency) = (0, 0);
        unsafe {
            QueryPerformanceFrequency(&mut frequency).unwrap();
            QueryPerformanceCounter(&mut counter).unwrap();
        }
        let timestamp = (i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64;
        let converted = clock.source_us(timestamp).unwrap();
        assert!(converted >= -100);
        assert!(converted <= origin.elapsed().as_micros() as i64 + 100);
        assert_eq!(clock.source_us(0), None);
    }
}
