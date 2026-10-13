use super::*;
use std::{sync::Barrier, time::Duration};

#[test]
fn cancellation_wakes_an_unsignaled_native_event_wait() {
    let cancellation = Cancellation::new().unwrap();
    let other = cancellation.clone();
    let start = Arc::new(Barrier::new(2));
    let worker_start = start.clone();
    let worker = std::thread::spawn(move || {
        worker_start.wait();
        other.cancel().unwrap();
    });
    let event = Event::new(false).unwrap();
    let wait = Wait {
        deadline: Instant::now() + Duration::from_secs(2),
        cancellation: &cancellation,
    };
    start.wait();
    let error = wait.ready(&event).unwrap_err();
    assert_eq!(error.downcast_ref::<Failure>(), Some(&Failure::Cancelled));
    worker.join().unwrap();
    assert!(cancellation.is_cancelled());
    // Cancellation remains sticky even when work is already available.
    event.signal().unwrap();
    assert_eq!(
        wait.ready(&event).unwrap_err().downcast_ref::<Failure>(),
        Some(&Failure::Cancelled)
    );
}

#[test]
fn deadline_rejects_ready_work_and_bounds_unsignaled_wait() {
    let cancellation = Cancellation::new().unwrap();
    let event = Event::new(false).unwrap();
    event.signal().unwrap();
    let expired = Wait {
        deadline: Instant::now(),
        cancellation: &cancellation,
    };
    assert_eq!(
        expired.ready(&event).unwrap_err().downcast_ref::<Failure>(),
        Some(&Failure::Deadline)
    );
    // Consume the still-signaled event before testing a real bounded wait.
    let available = Wait {
        deadline: Instant::now() + Duration::from_secs(2),
        cancellation: &cancellation,
    };
    available.ready(&event).unwrap();
    let bounded = Wait {
        deadline: Instant::now() + Duration::from_millis(2),
        cancellation: &cancellation,
    };
    assert_eq!(
        bounded.ready(&event).unwrap_err().downcast_ref::<Failure>(),
        Some(&Failure::Deadline)
    );
}
