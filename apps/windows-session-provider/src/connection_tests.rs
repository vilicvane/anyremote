use super::*;

fn events<const N: usize>() -> [Event; N] {
    std::array::from_fn(|_| {
        // SAFETY: Each test owns an unnamed manual-reset event, never an RDS object.
        Event(unsafe { CreateEventW(None, true, false, None).unwrap() })
    })
}

#[test]
fn hot_loaded_listener_needs_connect_without_service_start_notification() {
    let manager = Lifetime::new().unwrap();
    let events: [Event; 4] = events();
    let handles = [
        events[0].0,
        manager.0.0,
        events[1].0,
        events[2].0,
        events[3].0,
    ];
    assert_eq!(
        wait_for_connect(&handles, 0).unwrap_err().code(),
        HRESULT::from_win32(ERROR_TIMEOUT.0)
    );
    // SAFETY: Only a test-owned Connect event is signaled; no RDS call is made.
    unsafe { SetEvent(events[3].0).unwrap() };
    wait_for_connect(&handles, 0).unwrap();
    require_live(&handles[..4]).unwrap();
    manager.stop().unwrap();
    assert_eq!(wait_for_connect(&handles, 0).unwrap_err().code(), E_ABORT);
    assert_eq!(require_live(&handles[..4]).unwrap_err().code(), E_ABORT);
}

#[test]
fn manager_stop_is_irreversible_and_scoped_to_one_generation() {
    let manager = Lifetime::new().unwrap();
    let next = Lifetime::new().unwrap();
    manager.update(WTS_SERVICE_START).unwrap();
    require_live(&[manager.0.0]).unwrap();
    manager.update(WTS_SERVICE_STOP).unwrap();
    manager.update(WTS_SERVICE_START).unwrap();
    assert_eq!(require_live(&[manager.0.0]).unwrap_err().code(), E_ABORT);
    require_live(&[next.0.0]).unwrap();
}

#[test]
fn every_cancellation_wins_over_connect_and_is_rechecked_before_admission() {
    for cancelled in 0..4 {
        let events: [Event; 5] = events();
        let handles = events.each_ref().map(|event| event.0);
        // SAFETY: Test-owned events remain alive throughout both wait queries.
        unsafe { SetEvent(events[4].0).unwrap() };
        wait_for_connect(&handles, 0).unwrap();
        // SAFETY: This models cancellation arriving during credential checks.
        unsafe { SetEvent(events[cancelled].0).unwrap() };
        assert_eq!(require_live(&handles[..4]).unwrap_err().code(), E_ABORT);
        assert_eq!(wait_for_connect(&handles, 0).unwrap_err().code(), E_ABORT);
    }
}

#[test]
fn parked_connect_wait_wakes_on_connect_or_each_original_cancellation_handle() {
    use std::{sync::mpsc, time::Duration};

    struct CancelOnDrop(Arc<[Event; 5]>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            // SAFETY: Both the test and worker retain the test-owned stop event.
            unsafe { SetEvent(self.0[0].0).unwrap() };
        }
    }

    for signaled in 0..5 {
        let events = Arc::new(events::<5>());
        let _cancel = CancelOnDrop(events.clone());
        let worker_events = events.clone();
        let (started, starting) = mpsc::sync_channel(1);
        let (done, observed) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let handles = worker_events.each_ref().map(|event| event.0);
            started.send(()).unwrap();
            let result = wait_for_connect(&handles, INFINITE);
            let _ = done.send(result);
        });
        starting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            observed.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        // SAFETY: Only one of the five retained, unnamed test events is signaled.
        unsafe { SetEvent(events[signaled].0).unwrap() };
        let result = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        if signaled == 4 {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code(), E_ABORT);
        }
        worker.join().unwrap();
    }
}

#[test]
fn cancellation_or_close_wins_over_concurrent_logon_notification() {
    for cancelled in 0..5 {
        let events: [Event; 6] = events();
        // SAFETY: The test retains all events through the wait.
        unsafe {
            SetEvent(events[cancelled].0).unwrap();
            SetEvent(events[5].0).unwrap();
        }
        let handles = events.each_ref().map(|event| event.0);
        assert_eq!(wait_for_logon(&handles).unwrap_err().code(), E_ABORT);
    }
}

#[test]
fn callback_notification_releases_worker_without_waiting_for_query_completion() {
    let events = Arc::new(events::<6>());
    let worker_events = events.clone();
    let (done, observed) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let handles = worker_events.each_ref().map(|event| event.0);
        let result = wait_for_logon(&handles);
        done.send(result).unwrap();
    });
    // SAFETY: This models the callback's only completion notification. It does
    // not join the worker or invoke any native session query under the callback.
    unsafe { SetEvent(events[5].0).unwrap() };
    observed
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap()
        .unwrap();
    worker.join().unwrap();
}

fn activity_events() -> [Event; 6] {
    std::array::from_fn(|index| {
        // SAFETY: The test owns five termination events and one auto-reset
        // activity event. No desktop, native input or RDS service is accessed.
        Event(unsafe { CreateEventW(None, index != 5, false, None).unwrap() })
    })
}

#[test]
fn activity_is_coalesced_and_worker_remains_cancellable() {
    let events = Arc::new(activity_events());
    // Both arrivals precede consumption: the activity slot must stay bounded.
    // SAFETY: The test retains the event through both signals and the wait.
    unsafe {
        SetEvent(events[5].0).unwrap();
        SetEvent(events[5].0).unwrap();
    }
    let worker_events = events.clone();
    let (received, observed) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let handles = worker_events.each_ref().map(|event| event.0);
        wait_for_activity_or_end(&handles, || received.send(()).unwrap())
    });
    observed
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    // SAFETY: Cancellation is a local event, not a Windows session mutation.
    unsafe { SetEvent(events[0].0).unwrap() };
    assert_eq!(worker.join().unwrap().unwrap(), WAIT_OBJECT_0);
    assert!(observed.try_recv().is_err());
}

#[test]
fn activity_never_masks_concurrent_close_or_revoke() {
    for ended in 0..5 {
        let events = activity_events();
        // SAFETY: All signals target test-owned unnamed events.
        unsafe {
            SetEvent(events[ended].0).unwrap();
            SetEvent(events[5].0).unwrap();
        }
        let handles = events.each_ref().map(|event| event.0);
        let result = wait_for_activity_or_end(&handles, || {
            panic!("activity must not be consumed after a terminal notification")
        });
        assert_eq!(result.unwrap(), WAIT_EVENT(WAIT_OBJECT_0.0 + ended as u32));
    }
}

#[test]
fn idle_time_uses_connection_baseline_and_real_activity() {
    let activity = InputActivity {
        started: Instant::now() - std::time::Duration::from_secs(60),
        last_received_ms: AtomicU64::new(0),
    };
    assert!(activity.idle_ms() >= 60_000);
    activity.received();
    assert!(activity.idle_ms() < 60_000);
}
