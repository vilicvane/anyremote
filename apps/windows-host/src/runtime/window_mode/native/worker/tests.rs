use super::*;
use std::time::{Duration, Instant};

fn receive(receiver: &Receiver<()>) {
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
}
fn signal() -> (mpsc::SyncSender<()>, Receiver<()>) {
    mpsc::sync_channel(1)
}
fn finished() -> Completion {
    Completion::Finished {
        result: Ok(()),
        observation: None,
    }
}
fn take(worker: &mut Worker) -> Completion {
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(result) = worker.try_complete() {
            return result;
        }
        assert!(Instant::now() < limit, "worker did not complete");
        thread::yield_now();
    }
}

#[test]
fn cancel_before_entry_prevents_the_write_and_still_requires_completion() {
    static GATE: AtomicBool = AtomicBool::new(false);
    let (preparing, entered) = signal();
    let (resume, paused) = signal();
    let writes = Arc::new(AtomicU8::new(0));
    let count = writes.clone();
    let mut worker = Worker::new(0);
    worker
        .start(
            &GATE,
            move |control| {
                run(
                    control,
                    || {
                        preparing.send(()).unwrap();
                        receive(&paused);
                        Ok(())
                    },
                    |_| {
                        count.fetch_add(1, Ordering::SeqCst);
                        finished()
                    },
                )
            },
            || {},
        )
        .unwrap();
    receive(&entered);
    worker.cancel();
    assert!(worker.busy());
    assert!(!worker.completed());
    assert!(worker.try_complete().is_none());
    resume.send(()).unwrap();
    assert!(matches!(take(&mut worker), Completion::Cancelled));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[test]
fn entered_write_keeps_the_lane_until_actual_return_despite_cancel_and_drop() {
    static GATE: AtomicBool = AtomicBool::new(false);
    let (writing, entered) = signal();
    let (resume, paused) = signal();
    let (done, returned) = signal();
    let mut worker = Worker::new(0);
    worker
        .start(
            &GATE,
            move |control| {
                run(
                    control,
                    || Ok(()),
                    |_| {
                        writing.send(()).unwrap();
                        receive(&paused);
                        finished()
                    },
                )
            },
            move || {
                let _ = done.send(());
            },
        )
        .unwrap();
    receive(&entered);
    worker.cancel();
    assert!(worker.busy());
    assert!(!worker.completed());
    assert!(worker.try_complete().is_none());
    drop(worker);
    let mut another = Worker::new(0);
    assert!(another.start(&GATE, |_| finished(), || {}).is_err());
    resume.send(()).unwrap();
    let limit = Instant::now() + Duration::from_secs(5);
    while GATE.load(Ordering::Acquire) {
        assert!(Instant::now() < limit);
        thread::yield_now();
    }
    // Dropped actors receive no completion wake; only the original thread may
    // free its lane. A new operation can now start and must itself complete.
    assert!(returned.try_recv().is_err());
    another.start(&GATE, |_| finished(), || {}).unwrap();
    assert!(matches!(
        take(&mut another),
        Completion::Finished { result: Ok(()), .. }
    ));
}

#[test]
fn failed_authority_never_claims_native_entry() {
    let control = Control::new();
    let result = run(
        &control,
        || -> Result<()> { anyhow::bail!("revoked grant") },
        |_| panic!("native entry"),
    );
    assert!(matches!(result, Completion::Rejected(_)));
    assert_eq!(control.phase.load(Ordering::Acquire), QUEUED);
}

#[test]
fn native_failure_and_postentry_panic_do_not_become_safe_prewrite_rejection() {
    static GATE: AtomicBool = AtomicBool::new(false);
    let (wake, woken) = signal();
    let mut worker = Worker::new(0);
    worker
        .start(
            &GATE,
            |control| run(control, || Ok(()), |_| panic!("controlled native failure")),
            move || {
                wake.send(()).unwrap();
            },
        )
        .unwrap();
    receive(&woken);
    assert!(worker.completed());
    assert!(matches!(
        take(&mut worker),
        Completion::Finished {
            result: Err(_),
            observation: None
        }
    ));
}

#[test]
fn cancelled_before_prepare_does_not_query_or_acquire_authority() {
    let control = Control::new();
    control.cancel();
    assert!(matches!(
        run(
            &control,
            || -> Result<()> { panic!("prepare") },
            |_| panic!("write")
        ),
        Completion::Cancelled
    ));
}

#[test]
fn completion_is_retained_until_consumed_and_no_native_replay_occurs() {
    static GATE: AtomicBool = AtomicBool::new(false);
    let (wake, woken) = signal();
    let mut worker = Worker::new(0);
    worker
        .start(
            &GATE,
            |control| run(control, || Ok(()), |_| finished()),
            move || {
                wake.send(()).unwrap();
            },
        )
        .unwrap();
    receive(&woken);
    assert!(worker.busy());
    assert!(worker.completed());
    assert!(
        worker
            .start(&GATE, |_| panic!("second write"), || {})
            .is_err()
    );
    assert!(matches!(
        take(&mut worker),
        Completion::Finished { result: Ok(()), .. }
    ));
    assert!(!worker.busy());
    assert!(worker.try_complete().is_none());
}
