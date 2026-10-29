use super::join_failed_startup;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

#[test]
fn service_failure_survives_a_second_failure_during_native_teardown() {
    let primary = std::io::Error::from(std::io::ErrorKind::AddrInUse);
    let error = super::complete_runtime(
        Err(primary.into()),
        Err(anyhow::anyhow!("input cleanup unavailable")),
    )
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::AddrInUse
    );
    assert!(format!("{error:#}").contains("input cleanup unavailable"));
}

#[test]
fn reported_failure_waits_for_thread_teardown_without_replacing_its_cause() {
    struct Teardown(Arc<AtomicBool>);
    impl Drop for Teardown {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let torn_down = Arc::new(AtomicBool::new(false));
    let marker = torn_down.clone();
    let (release, released) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let _teardown = Teardown(marker);
        released.recv().unwrap();
        anyhow::bail!("worker copy of initialization failure")
    });
    let (entered, entering) = mpsc::sync_channel(1);
    let (completed, completion) = mpsc::sync_channel(1);
    let waiter = std::thread::spawn(move || {
        entered.send(()).unwrap();
        let error = std::io::Error::from(std::io::ErrorKind::InvalidData);
        completed
            .send(join_failed_startup(worker, Some(error.into())))
            .unwrap();
    });
    entering.recv_timeout(Duration::from_secs(3)).unwrap();
    // The worker is deliberately gated. Only this test timeout is elapsed;
    // production startup waits for the actual retained thread lifetime.
    assert!(matches!(
        completion.recv_timeout(Duration::from_millis(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release.send(()).unwrap();
    let error = completion.recv_timeout(Duration::from_secs(3)).unwrap();
    waiter.join().unwrap();
    assert!(torn_down.load(Ordering::Acquire));
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn disconnected_readiness_surfaces_the_actual_initialization_failure() {
    let worker = std::thread::spawn(|| anyhow::bail!("native apartment initialization failed"));
    let error = join_failed_startup(worker, None);
    assert_eq!(
        format!("{error:#}"),
        "Windows host initialization stopped before readiness: native apartment initialization failed"
    );
}

#[test]
fn teardown_panic_retains_the_reported_startup_failure() {
    let worker = std::thread::spawn(|| panic!("isolated startup teardown panic"));
    let primary = std::io::Error::from(std::io::ErrorKind::InvalidData);
    let error = join_failed_startup(worker, Some(primary.into()));
    assert!(
        error
            .to_string()
            .contains("initialization thread panicked during teardown")
    );
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
}
