use super::*;
use std::{io, sync::mpsc};

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Output {
    fn rows(&self) -> Vec<Value> {
        let data = self.0.lock().unwrap();
        assert!(data.is_empty() || data.ends_with(b"\n"));
        std::str::from_utf8(&data)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

struct GatedWriter {
    output: Output,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    blocked: bool,
}
impl Write for GatedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.blocked {
            self.blocked = true;
            self.entered.send(()).unwrap();
            self.release.recv().unwrap();
        }
        self.output.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn gated() -> (Journal, Output, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let output = Output::default();
    let (entered, ready) = mpsc::channel();
    let (release, receive) = mpsc::channel();
    let journal = Journal::with_writer(GatedWriter {
        output: output.clone(),
        entered,
        release: receive,
        blocked: false,
    })
    .unwrap();
    (journal, output, ready, release)
}

#[test]
fn stalled_writer_never_blocks_record_and_finish_drains_in_enqueue_order() {
    let (journal, output, entered, release) = gated();
    journal.record(json!({"event":"first","seq":1})).unwrap();
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    // The disk writer is still held closed when record returns successfully.
    let producer = journal.clone();
    let (produced, received) = mpsc::channel();
    let producer = thread::spawn(move || {
        produced
            .send(producer.record(json!({"event":"second","seq":2})))
            .unwrap()
    });
    let recorded = received.recv_timeout(Duration::from_secs(2));
    if recorded.is_err() {
        // Release the fake disk even on regression so test teardown cannot hang.
        release.send(()).unwrap();
    }
    recorded.unwrap().unwrap();
    producer.join().unwrap();
    assert!(output.rows().is_empty());
    let finishing = journal.clone();
    let (done, completion) = mpsc::channel();
    let thread = thread::spawn(move || done.send(finishing.finish()).unwrap());
    assert!(completion.try_recv().is_err());
    release.send(()).unwrap();
    completion
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    thread.join().unwrap();
    let rows: Vec<_> = output
        .rows()
        .into_iter()
        .filter(|row| row["event"] != "journal_stall")
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["seq"], 1);
    assert_eq!(rows[1]["seq"], 2);
    assert!(journal.record(json!({"event":"after_finish"})).is_err());
    journal.finish().unwrap();
}

#[test]
fn record_and_byte_capacity_include_inflight_write_and_fail_stickily() {
    for large in [false, true] {
        let (journal, output, entered, release) = gated();
        journal.record(json!({"event":"first"})).unwrap();
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut accepted = 1;
        let data = if large {
            "x".repeat(3 * 1024 * 1024)
        } else {
            String::new()
        };
        loop {
            match journal.record(json!({"event":"queued","data":data})) {
                Ok(()) => accepted += 1,
                Err(error) => {
                    assert!(error.to_string().contains("capacity exceeded"));
                    break;
                }
            }
        }
        assert_eq!(accepted, if large { 3 } else { MAX_RECORDS });
        let state = journal.0.shared.state.lock().unwrap();
        assert!(state.pending_bytes <= MAX_BYTES);
        assert!(state.pending_records <= MAX_RECORDS);
        drop(state);
        assert!(journal.check().is_err());
        assert!(journal.record(json!({"event":"must_stay_failed"})).is_err());
        release.send(()).unwrap();
        assert!(journal.finish().is_err());
        assert_eq!(
            output
                .rows()
                .iter()
                .filter(|row| row["event"] != "journal_stall")
                .count(),
            accepted
        );
    }
}

struct BrokenWriter {
    fail_flush: bool,
}
impl Write for BrokenWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.fail_flush {
            Ok(bytes.len())
        } else {
            Err(io::Error::other("injected write error"))
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("injected flush error"))
    }
}

#[test]
fn writer_failure_wakes_ui_without_another_record_and_finish_reports_write_or_flush() {
    for fail_flush in [false, true] {
        let journal = Journal::with_writer(BrokenWriter { fail_flush }).unwrap();
        let (wake, received) = mpsc::channel();
        journal.set_wake(Arc::new(move || {
            wake.send(()).unwrap();
        }));
        journal
            .record(json!({"event":"accepted_before_error"}))
            .unwrap();
        if !fail_flush {
            received.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                journal
                    .check()
                    .unwrap_err()
                    .to_string()
                    .contains("write error")
            );
        }
        let error = journal.finish().unwrap_err().to_string();
        assert!(error.contains(if fail_flush {
            "flush error"
        } else {
            "write error"
        }));
        assert!(journal.record(json!({"event":"later"})).is_err());
    }
}

#[test]
fn last_owner_drop_drains_without_a_writer_reference_cycle() {
    let output = Output::default();
    let journal = Journal::with_writer(output.clone()).unwrap();
    let weak = Arc::downgrade(&journal.0);
    journal.record(json!({"event":"last"})).unwrap();
    drop(journal);
    assert!(weak.upgrade().is_none());
    assert_eq!(output.rows()[0]["event"], "last");
}

#[test]
fn slow_journal_diagnostic_preserves_primary_and_separates_background_delay() {
    let output = Output::default();
    let journal = Journal::with_writer(output.clone()).unwrap();
    let mut original = json!({"event":"decoded","meta":{"seq":42,"payload":"never repeat"}});
    journal
        .record_measured(&mut original, Duration::ZERO)
        .unwrap();
    journal.finish().unwrap();
    let rows = output.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], original);
    let diagnostic = &rows[1];
    assert_eq!(diagnostic["event"], "journal_stall");
    assert_eq!(diagnostic["seq"], 42);
    assert!(!diagnostic.to_string().contains("never repeat"));
    let timestamp = |name: &str| diagnostic[name].as_u64().unwrap();
    assert!(timestamp("original_client_monotonic_ns") <= timestamp("serialize_start_ns"));
    assert!(timestamp("serialize_start_ns") <= timestamp("serialize_end_ns"));
    assert!(timestamp("serialize_end_ns") <= timestamp("enqueue_ns"));
    assert!(timestamp("enqueue_ns") <= timestamp("write_start_ns"));
    assert!(timestamp("write_start_ns") <= timestamp("write_complete_ns"));
    assert!(
        timestamp("total_us")
            >= timestamp("serialize_us")
                + timestamp("enqueue_lock_wait_us")
                + timestamp("queue_wait_us")
                + timestamp("write_us")
    );
    assert_eq!(
        timestamp("record_bytes") as usize,
        serde_json::to_vec(&original).unwrap().len() + 1
    );
}

#[test]
fn concurrent_producers_preserve_complete_lines_and_per_producer_order() {
    let directory = tempfile::tempdir().unwrap();
    let journal = Journal::new(directory.path(), "concurrent.jsonl").unwrap();
    let threads: Vec<_> = (0..4).map(|producer| {
        let journal = journal.clone();
        thread::spawn(move || {
            for seq in 0..24 {
                journal.record(json!({"event":"test_record","producer":producer,"seq":seq,"text":"完整日志\n下一行😀".repeat(128)})).unwrap();
            }
        })
    }).collect();
    for thread in threads {
        thread.join().unwrap();
    }
    journal.finish().unwrap();
    let text = fs::read_to_string(directory.path().join("concurrent.jsonl")).unwrap();
    let mut next = [0; 4];
    for line in text.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        if row["event"] == "journal_stall" {
            continue;
        }
        let producer = row["producer"].as_u64().unwrap() as usize;
        assert_eq!(row["seq"], next[producer]);
        assert_eq!(row["text"], "完整日志\n下一行😀".repeat(128));
        next[producer] += 1;
    }
    assert_eq!(next, [24; 4]);
}
