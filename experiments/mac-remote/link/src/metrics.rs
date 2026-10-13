//! Bounded experiment measurements. Network delay is reported as clock-offset
//! bounds; neither ACK nor Present return is a physical display measurement.
use crate::{client::Client, identity::Identity, transport::monotonic_ns};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

#[derive(Default)]
struct Samples(BTreeMap<&'static str, Vec<f64>>);
impl Samples {
    fn add(&mut self, name: &'static str, value: f64) {
        let values = self.0.entry(name).or_default();
        // At most 600 seconds * 60 Hz plus room for independent diagnostics.
        if values.len() < 100_000 && value.is_finite() {
            values.push(value);
        }
    }
    fn interval(&mut self, name: &'static str, object: &Value, start: &str, end: &str) {
        if let (Some(start), Some(end)) = (object[start].as_u64(), object[end].as_u64()) {
            if let Some(ns) = end.checked_sub(start) {
                self.add(name, ns as f64 / 1_000_000.0);
            }
        }
    }
    fn summary(mut self) -> Value {
        let mut result = serde_json::Map::new();
        for (name, values) in &mut self.0 {
            values.sort_by(f64::total_cmp);
            let at = |percent: usize| {
                values[(values.len() * percent)
                    .div_ceil(100)
                    .saturating_sub(1)
                    .min(values.len() - 1)]
            };
            if !values.is_empty() {
                result.insert((*name).to_owned(), json!({"count":values.len(),"min":values[0],"p50":at(50),"p95":at(95),"p99":at(99),"max":values[values.len()-1]}));
            }
        }
        Value::Object(result)
    }
}

fn network_bounds(meta: &Value, clock: &Value) -> Option<(f64, f64)> {
    let received = i128::from(meta["transport"]["client_complete_ns"].as_u64()?);
    let sent = i128::from(meta["transport"]["host_send_ns"].as_u64()?);
    let lower = i128::from(clock["offset_lower_ns"].as_i64()?);
    let upper = i128::from(clock["offset_upper_ns"].as_i64()?);
    if lower > upper {
        return None;
    }
    // server - client = offset, so elapsed = client_receive - server_send + offset.
    let low = received - sent + lower;
    let high = received - sent + upper;
    if high < 0 {
        return None;
    }
    Some((low.max(0) as f64 / 1_000_000.0, high as f64 / 1_000_000.0))
}

/// This receiver deliberately does not decode, display, claim, activate or inject
/// input. It is useful for stage attribution, not input-to-photon acceptance.
pub async fn measure(
    address: SocketAddr,
    identity: PathBuf,
    pid: i64,
    window_id: u64,
    output: PathBuf,
    duration: u64,
) -> Result<()> {
    ensure!(
        (1..=600).contains(&duration),
        "measurement duration must be 1..=600 seconds"
    );
    ensure!(
        pid > 0 && window_id > 0,
        "a target PID and window ID are required"
    );
    fs::create_dir_all(&output)?;
    let mut log = File::options()
        .write(true)
        .create_new(true)
        .open(output.join("measure-events.jsonl"))?;
    let mut summary_file = File::options()
        .write(true)
        .create_new(true)
        .open(output.join("measure-summary.json"))?;
    let mut client = Client::connect(address, &Identity::load(&identity)?, Arc::new(|| {})).await?;
    client.send(json!({"id":1,"op":"attach","pid":pid,"window_id":window_id,"mode":"window"}))?;
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(duration);
    // One-second ping is diagnostic clock calibration only, never frame pacing.
    let mut pings = tokio::time::interval(Duration::from_secs(1));
    pings.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut next_id = 2;
    let mut clock: Option<Value> = None;
    let mut samples = Samples::default();
    let mut observed = 0_u64;
    let mut bytes = 0_u64;
    let mut attached = false;
    let mut codec_counts = BTreeMap::<String, u64>::new();
    let mut failure: Option<anyhow::Error> = None;
    loop {
        let step: Result<bool> = async {
            tokio::select! {
                value = client.events.recv() => {
                    let value = value.context("measurement event channel ended")?;
                    writeln!(log, "{value}")?;
                    if value["id"] == 1 {
                        ensure!(value["ok"] == true, "attach rejected: {value}");
                        attached = true;
                    }
                    ensure!(value["event"] != "link_closed", "connection ended: {value}");
                    if value["result"]["clock_sample"].is_object() {
                        let next = &value["result"]["clock_sample"];
                        if let Some(rtt) = next["rtt_ns"].as_u64() {
                            samples.add("ping_rtt_ms", rtt as f64 / 1_000_000.0);
                            // Keep the tightest recent interval, expiring it after 5s.
                            let replace = clock.as_ref().is_none_or(|old| {
                                let age = monotonic_ns().saturating_sub(old["client_receive_ns"].as_u64().unwrap_or(0));
                                age > 5_000_000_000 || rtt < old["rtt_ns"].as_u64().unwrap_or(u64::MAX)
                            });
                            if replace { clock = Some(next.clone()); }
                        }
                    }
                }
                changed = client.frames.changed() => {
                    changed.context("measurement media channel ended")?;
                    let frame = client.frames.borrow_and_update().clone();
                    if let Some(frame) = frame {
                        observed += 1;
                        bytes += frame.payload.len() as u64;
                        *codec_counts.entry(frame.codec().to_owned()).or_default() += 1;
                        let meta = &frame.meta;
                        samples.add("payload_bytes", frame.payload.len() as f64);
                        samples.interval("capture_callback_delay_ms", &meta["timings"], "capture_pts_ns", "capture_callback_ns");
                        samples.interval("capture_to_encode_start_ms", &meta["timings"], "capture_callback_ns", "encode_start_ns");
                        samples.interval("encode_ms", &meta["timings"], "encode_start_ns", "encode_end_ns");
                        samples.interval("host_queue_ms", &meta["transport"], "host_receive_ns", "host_send_ns");
                        samples.interval("receive_ms", &meta["transport"], "client_first_byte_ns", "client_complete_ns");
                        let bounds = clock.as_ref().filter(|c| monotonic_ns().saturating_sub(c["client_receive_ns"].as_u64().unwrap_or(0)) <= 5_000_000_000).and_then(|c| network_bounds(meta,c));
                        if let Some((low, high)) = bounds {
                            samples.add("host_send_to_receive_lower_ms",low);
                            samples.add("host_send_to_receive_upper_ms",high);
                        }
                        writeln!(log,"{}",json!({"event":"measure_frame","meta":meta,"payload_bytes":frame.payload.len(),"host_send_to_receive_bounds_ms":bounds,"clock_sample":clock}))?;
                    }
                }
                _ = pings.tick() => {
                    client.ping(next_id)?;
                    next_id += 1;
                }
                _ = tokio::time::sleep_until(deadline) => return Ok(false),
                _ = tokio::signal::ctrl_c() => return Ok(false),
            }
            Ok(true)
        }.await;
        match step {
            Ok(true) => (),
            Ok(false) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let received = client.received_frame_count();
    client.close();
    if failure.is_none() && (!attached || observed == 0) {
        failure = Some(anyhow::anyhow!(
            "no captured frames or attach acknowledgement; inspect measurement evidence"
        ));
    }
    let result = json!({"event":"measurement_summary","attached":attached,"duration_seconds":elapsed,"observed_frames":observed,"received_frames":received,"codec_counts":codec_counts,"observed_frames_per_second":observed as f64/elapsed,"observed_payload_mbps":bytes as f64*8.0/elapsed/1_000_000.0,"samples":samples.summary(),"failure":failure.as_ref().map(|e|format!("{e:#}")),"scope":"latest-slot receiver; no decode/display/input. Static scenes may produce fewer updates. Payload rate excludes protocol overhead and unseen overwritten frames. Clock bounds assume negligible drift across at most 5 seconds and do not assume symmetric paths. Native and Rust host clocks are distinct; no capture-to-display claim."});
    writeln!(log, "{result}")?;
    log.flush()?;
    serde_json::to_writer_pretty(&mut summary_file, &result)?;
    println!("{result}");
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn network_bounds_use_server_minus_client_offset() {
        let meta = json!({"transport":{"host_send_ns":10_000_000,"client_complete_ns":4_000_000}});
        let clock = json!({"offset_lower_ns":7_000_000,"offset_upper_ns":9_000_000});
        assert_eq!(network_bounds(&meta, &clock), Some((1.0, 3.0)));
        assert_eq!(
            network_bounds(&meta, &json!({"offset_lower_ns":1,"offset_upper_ns":2})),
            None
        );
    }
    #[test]
    fn reversed_stages_are_not_reported_as_fast() {
        let mut samples = Samples::default();
        samples.interval("encode_ms", &json!({"start":20,"end":10}), "start", "end");
        assert_eq!(samples.summary(), json!({}));
    }
}
