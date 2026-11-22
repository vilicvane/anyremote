//! Real broken-pipe coverage, isolated from the test runner's own stderr and
//! process-wide native cleanup registry. No visible HWND, input, capture or VM.

use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Command as ProcessCommand, Stdio},
    sync::mpsc as std_mpsc,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject},
    },
    core::w,
};

const CHILD: &str = "ANYREMOTE_HOST_CLOSED_STDERR_CHILD";
const ENTRY: &str = "runtime::cleanup::tests::closed_stderr::closed_stderr_host_child";
const READY: &str = "host-closed-stderr:ready";

fn receipt(value: &str) {
    let mut output = std::io::stdout().lock();
    writeln!(output, "\nhost-closed-stderr:{value}").unwrap();
    output.flush().unwrap();
}

#[test]
fn closed_stderr_preserves_host_observation_runtime_and_cleanup() {
    let mut child = ProcessCommand::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            ENTRY,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .unwrap();
    let output = child.stdout.take().unwrap();
    let (sender, receiver) = std_mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if sender.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let line = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("Host test child did not become ready");
        if line == READY {
            break;
        }
    }
    // This is the original anonymous pipe's last parent read handle. The child
    // waits for the byte before performing any of the diagnostics under test.
    drop(child.stderr.take().unwrap());
    child.stdin.take().unwrap().write_all(&[1]).unwrap();

    let mut stages = Vec::new();
    while let Ok(line) = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let Some(stage) = line.strip_prefix("host-closed-stderr:") {
            stages.push(stage.to_owned());
        }
    }
    // SAFETY: the retained Child owns this exact process handle; the bounded
    // wait confirms its actual exit, never substitutes a missing PID or a kill.
    let waited = unsafe {
        WaitForSingleObject(
            HANDLE(child.as_raw_handle()),
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32,
        )
    };
    if waited != WAIT_OBJECT_0 {
        // Failed tests must not leave their own Host subprocess alive. This
        // exact Child is terminated only after the normal-exit deadline failed;
        // termination can never satisfy the successful lifecycle oracle below.
        let killed = child.kill();
        let exited = child.wait();
        let _ = reader.join();
        panic!(
            "Host test child did not finish: wait={waited:?}, kill={killed:?}, exit={exited:?}; observed stages: {stages:?}"
        );
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert!(status.success(), "Host child failed: {status}; {stages:?}");
    assert_eq!(
        stages,
        [
            "broken-pipe-confirmed",
            "observation-fault-reported",
            "runtime-cleanup-complete",
            "media-drained-and-exited",
            "coordinated-late-cleanup-complete",
        ]
    );
}

#[test]
#[ignore = "fixed input-free subprocess entry for the closed-stderr regression"]
fn closed_stderr_host_child() {
    assert_eq!(std::env::var(CHILD).as_deref(), Ok("1"));
    receipt("ready");
    let mut go = [0];
    if std::io::stdin().read_exact(&mut go).is_err() {
        return; // Parent failure/EOF leaves no native actor behind.
    }
    assert_eq!(go, [1]);
    assert_eq!(
        std::io::stderr()
            .lock()
            .write_all(b"confirm parent closed Host stderr\n")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    receipt("broken-pipe-confirmed");

    observation_and_runtime_cleanup();
    crate::media_process::tests::closed_stderr_worker_lifecycle();
    receipt("media-drained-and-exited");
    // Exercises the actual deadline diagnostic, late Stopped, retained peer
    // process exit, Cleaned and Stop path under the same broken stderr sink.
    coordinated_shutdown_retains_late_stopped_and_actual_exit_until_stop();
    receipt("coordinated-late-cleanup-complete");
}

fn observation_and_runtime_cleanup() {
    let _apartment = native::Apartment::new().unwrap();
    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: this hidden test HWND is destroyed on its owning thread.
            unsafe { DestroyWindow(self.0).unwrap() };
        }
    }
    let window = Window(unsafe {
        // SAFETY: create only this child's hidden standard control. No show,
        // focus or global input operations are performed by this fixture.
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("AnyRemote closed stderr test"),
            WS_OVERLAPPEDWINDOW,
            40,
            40,
            300,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let (mut runtime, peer, mut events, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    // A live target from a different tracker cannot match the new discovery's
    // window identities. This deterministically exercises the real catalog
    // StateChanged failure after its original observation budget has expired.
    let prior_tracker = WindowTracker::new().unwrap();
    let prior_target = prior_tracker.track(window.0).unwrap();
    runtime.catalog.authorize(prior_target, false).unwrap();
    runtime.observation_recovery = Some(ObservationRecovery::new(
        Instant::now() - Duration::from_secs(3),
    ));
    runtime.observe();
    assert!(runtime.catalog_fault.is_some());
    crate::logging::write_diagnostic(|_| {
        panic!("the actual observation diagnostic already proved this stderr sink is closed")
    });
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            Outbound::Control(ServerEvent::Fault {
                attachment: None,
                error: Failure {
                    code: ErrorCode::Platform,
                    ..
                }
            })
        ))
    );
    receipt("observation-fault-reported");

    let connection = *runtime.clients.keys().next().unwrap();
    runtime.disconnect(connection); // Includes the real runtime diagnostic.
    assert!(runtime.clients.is_empty());
    runtime.retire_for_shutdown().unwrap();
    runtime
        .finish_cleanup_until(Instant::now() + Duration::from_secs(3))
        .unwrap();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert_eq!(runtime.authority.info().cleanup, CleanupResult::Complete);
    assert!(!runtime.authority.allowed());
    drop(runtime); // Run real runtime/media/observer destructors before receipt.
    drop(prior_tracker);
    drop(window);
    receipt("runtime-cleanup-complete");
}
