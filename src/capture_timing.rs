//! Durations on the capture worker's monotonic clock, in microseconds.
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CaptureTiming {
    pub device: String,
    pub acquire_us: u64,
    pub copy_submit_us: u64,
    pub map_wait_us: u64,
    pub cpu_copy_us: u64,
    pub crop_us: u64,
    pub minimum_update_interval_100ns: Option<i64>,
}
