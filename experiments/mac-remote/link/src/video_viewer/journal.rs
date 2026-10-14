//! Complete JSONL records, serialized by callers and written by one bounded worker.
use crate::{client::Wake, transport::monotonic_ns};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::Write,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

// Absorb short filesystem stalls without blocking capture/decode/UI. Both
// limits include the record currently being written; they are not batch sizes.
const MAX_RECORDS: usize = 128;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const STALL: Duration = Duration::from_millis(10);

struct Record {
    bytes: Vec<u8>,
    event: Value,
    seq: Option<u64>,
    original_ns: u64,
    started: Instant,
    serialize_start_ns: u64,
    serialize_end_ns: u64,
    serialize_us: u64,
    enqueue_lock_wait_us: u64,
    enqueued: Instant,
    enqueue_ns: u64,
    producer_us: u64,
    threshold: Duration,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Record>,
    pending_records: usize,
    pending_bytes: usize,
    closing: bool,
    error: Option<String>,
    wake: Option<Wake>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

struct Owner {
    shared: Arc<Shared>,
    writer: Mutex<Option<thread::JoinHandle<()>>>,
    start: Instant,
}

impl Owner {
    fn finish(&self) -> Result<()> {
        // Serialize finish callers, but never hold the queue lock across join.
        let mut thread = self.writer.lock().unwrap();
        self.shared.state.lock().unwrap().closing = true;
        self.shared.ready.notify_one();
        if let Some(thread) = thread.take()
            && thread.join().is_err()
        {
            self.shared.fail("journal writer panicked".into());
        }
        self.shared.check()
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // The writer owns Shared, never Owner: last-Journal drop cannot form a
        // reference cycle or try to join the writer from its own thread.
        if let Err(error) = self.finish() {
            eprintln!("journal finalization failed: {error:#}");
        }
    }
}

impl Shared {
    fn check(&self) -> Result<()> {
        let state = self.state.lock().unwrap();
        match &state.error {
            Some(error) => Err(anyhow!(error.clone())),
            None => Ok(()),
        }
    }

    fn fail(&self, error: String) {
        let wake = {
            let mut state = self.state.lock().unwrap();
            if let Some(previous) = &mut state.error {
                // A terminal I/O error can follow one capacity error. The
                // writer exits after this, so this diagnostic stays bounded.
                previous.push_str("; ");
                previous.push_str(&error);
            } else {
                state.error = Some(error.clone());
            }
            state.wake.clone()
        };
        if let Some(wake) = wake {
            wake();
        }
        eprintln!("journal failed: {error}");
    }
}

#[derive(Clone)]
pub(super) struct Journal(Arc<Owner>);

impl Journal {
    pub fn new(directory: &Path, name: &str) -> Result<Self> {
        fs::create_dir_all(directory)?;
        Self::with_writer(File::create_new(directory.join(name))?)
    }

    fn with_writer(writer: impl Write + Send + 'static) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let start = Instant::now();
        let inner = shared.clone();
        let thread = thread::Builder::new()
            .name("mac-video-journal".into())
            .spawn(move || {
                if let Err(error) = write_loop(writer, &inner, start) {
                    inner.fail(format!(
                        "journal writer I/O failed; log may be incomplete: {error:#}"
                    ));
                }
            })?;
        Ok(Self(Arc::new(Owner {
            shared,
            writer: Mutex::new(Some(thread)),
            start,
        })))
    }

    pub fn set_wake(&self, wake: Wake) {
        let failed = {
            let mut state = self.0.shared.state.lock().unwrap();
            state.wake = Some(wake.clone());
            state.error.is_some()
        };
        if failed {
            wake();
        }
    }

    pub fn elapsed_us(&self) -> u64 {
        self.0.start.elapsed().as_micros() as u64
    }

    pub fn check(&self) -> Result<()> {
        self.0.shared.check()
    }

    pub fn record(&self, mut value: Value) -> Result<()> {
        self.record_measured(&mut value, STALL)
    }

    fn record_measured(&self, value: &mut Value, threshold: Duration) -> Result<()> {
        let started = Instant::now();
        self.check()?;
        // Primary timestamps still describe the caller, before serialization
        // and enqueue, not write completion or decoder output publication.
        value["local_elapsed_us"] = json!(self.elapsed_us());
        let original_ns = monotonic_ns();
        value["client_monotonic_ns"] = json!(original_ns);
        let serialize_started = Instant::now();
        let serialize_start_ns = monotonic_ns();
        let mut bytes = serde_json::to_vec(&*value)?;
        bytes.push(b'\n');
        let serialize_us = serialize_started.elapsed().as_micros() as u64;
        let serialize_end_ns = monotonic_ns();
        let lock_started = Instant::now();
        let mut state = self.0.shared.state.lock().unwrap();
        let enqueue_lock_wait_us = lock_started.elapsed().as_micros() as u64;
        if let Some(error) = &state.error {
            bail!(error.clone());
        }
        ensure!(!state.closing, "journal is already finished");
        if state.pending_records == MAX_RECORDS || state.pending_bytes + bytes.len() > MAX_BYTES {
            let error = format!(
                "journal queue capacity exceeded ({} records, {} bytes pending); record rejected, log incomplete",
                state.pending_records, state.pending_bytes
            );
            state.error = Some(error.clone());
            let wake = state.wake.clone();
            drop(state);
            if let Some(wake) = wake {
                wake();
            }
            bail!(error);
        }
        state.pending_records += 1;
        state.pending_bytes += bytes.len();
        let enqueued = Instant::now();
        let enqueue_ns = monotonic_ns();
        let producer_us = started.elapsed().as_micros() as u64;
        state.queue.push_back(Record {
            bytes,
            event: value["event"].clone(),
            seq: value["meta"]["seq"]
                .as_u64()
                .or_else(|| value["seq"].as_u64()),
            original_ns,
            started,
            serialize_start_ns,
            serialize_end_ns,
            serialize_us,
            enqueue_lock_wait_us,
            enqueued,
            enqueue_ns,
            producer_us,
            threshold,
        });
        drop(state);
        self.0.shared.ready.notify_one();
        Ok(())
    }

    /// Stop accepting records, drain accepted rows, flush, join, and report any
    /// sticky capacity/write/flush failure, including one after the final record.
    /// This waits for synchronous filesystem calls to return; the bounded queue
    /// is a memory bound, not a hard shutdown deadline for a stalled filesystem.
    pub fn finish(&self) -> Result<()> {
        self.0.finish()
    }

    pub fn finish_result<T>(&self, result: Result<T>) -> Result<T> {
        match (result, self.finish()) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(journal)) => {
                Err(anyhow!("{error:#}; journal finalization: {journal:#}"))
            }
        }
    }
}

fn write_loop(mut writer: impl Write, shared: &Shared, start: Instant) -> Result<()> {
    loop {
        let record = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if let Some(record) = state.queue.pop_front() {
                    break Some(record);
                }
                if state.closing {
                    break None;
                }
                state = shared.ready.wait(state).unwrap();
            }
        };
        let Some(record) = record else {
            break;
        };
        let write_start_ns = monotonic_ns();
        let write_started = Instant::now();
        let queue_wait_us = write_started.duration_since(record.enqueued).as_micros() as u64;
        writer.write_all(&record.bytes)?;
        let written = Instant::now();
        let write_complete_ns = monotonic_ns();
        let total = written.duration_since(record.started);
        if total >= record.threshold {
            // The writer emits its own diagnostic directly, never re-enqueues
            // or recursively logs. No frame body is copied into this row.
            let diagnostic = json!({"event":"journal_stall","original_event":record.event,
                "seq":record.seq,"original_client_monotonic_ns":record.original_ns,
                "serialize_start_ns":record.serialize_start_ns,"serialize_end_ns":record.serialize_end_ns,
                "enqueue_ns":record.enqueue_ns,"write_start_ns":write_start_ns,"write_complete_ns":write_complete_ns,
                "serialize_us":record.serialize_us,"enqueue_lock_wait_us":record.enqueue_lock_wait_us,
                "producer_us":record.producer_us,"queue_wait_us":queue_wait_us,
                "write_us":written.duration_since(write_started).as_micros() as u64,
                "total_us":total.as_micros() as u64,"record_bytes":record.bytes.len(),
                "client_monotonic_ns":monotonic_ns(),"local_elapsed_us":start.elapsed().as_micros() as u64,
                "scope":"background writer: queue_wait_us and write_us do not block decoder/UI; file call is not disk throughput",
                "producer_scope":"record entry through enqueue timestamp sample; excludes remaining push/notify/return instructions",
                "total_scope":"record entry through background primary write_all return; diagnostic excluded"});
            let mut bytes = serde_json::to_vec(&diagnostic)?;
            bytes.push(b'\n');
            writer.write_all(&bytes)?;
        }
        let mut state = shared.state.lock().unwrap();
        state.pending_records -= 1;
        state.pending_bytes -= record.bytes.len();
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests;
