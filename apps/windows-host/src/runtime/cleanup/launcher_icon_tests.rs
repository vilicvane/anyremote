//! Configured launcher reads use the real actor, bounded worker channel and
//! completion event. Only executable resource acquisition is replaced. The
//! runtime runs on a private non-input desktop and never launches the config.
use super::*;
use anyremote_session::{InputDesktopState, WindowBitmap};
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc as channel,
    },
};
use windows::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};

const BUDGET: Duration = Duration::from_secs(5);

struct Config(PathBuf);
impl Config {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "anyremote-launcher-icons-{}-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!([{
            "id": "editor", "label": label,
            "executable": std::env::current_exe().unwrap(),
            "arguments": ["--this-must-never-be-launched"], "directory": null,
        }]))
        .unwrap();
        file.write_all(&bytes).unwrap();
        Self(path)
    }
    fn install(&self, runtime: &mut Runtime) {
        runtime.applications =
            Applications::new(Some(&self.0), 0, WAKE, Default::default()).unwrap();
    }
}
impl Drop for Config {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

struct Started {
    launcher: crate::applications::Launcher,
    cancel: crate::window_thumbnail::Cancellation,
    finish: channel::SyncSender<Result<Option<WindowBitmap>>>,
}
fn gates(runtime: &mut Runtime) -> channel::Receiver<Started> {
    let (send, receive) = channel::sync_channel(8);
    runtime
        .assets
        .test_launcher_reader(Arc::new(move |launcher, cancel| {
            let (finish, result) = channel::sync_channel(1);
            send.send(Started {
                launcher: launcher.clone(),
                cancel: cancel.clone(),
                finish,
            })?;
            result.recv_timeout(BUDGET)?
        }));
    receive
}
fn idle() -> (Runtime, mpsc::Receiver<Outbound>, u64) {
    let (mut runtime, peer, events, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    // The shared fixture begins an input release. This test has no input owner;
    // establish a fresh empty session while preserving its real client queues.
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime
        .state
        .connect("launcher icon oracle".into())
        .unwrap();
    assert!(runtime.clients.contains_key(&connection));
    (runtime, events, connection)
}
fn control(runtime: &mut Runtime, connection: u64, id: u64, command: Command) {
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command,
        },
    });
}
fn request(runtime: &mut Runtime, connection: u64, id: u64, launcher: &str) {
    control(
        runtime,
        connection,
        id,
        Command::ReadLauncherIcon {
            launcher_id: launcher.into(),
        },
    );
}
fn drain(events: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| match event {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}
fn complete(runtime: &mut Runtime, remaining: usize) {
    let deadline = Instant::now() + BUDGET;
    while runtime.assets.test_pending_len() != remaining {
        let wait = deadline.saturating_duration_since(Instant::now());
        assert!(!wait.is_zero(), "asset worker completion expired");
        // SAFETY: Runtime owns this actual completion event throughout the wait.
        let observed =
            unsafe { WaitForSingleObject(runtime.assets.event(), wait.as_millis().max(1) as u32) };
        assert_eq!(observed, WAIT_OBJECT_0);
        runtime.complete_assets();
    }
}
fn image() -> Option<WindowBitmap> {
    Some(WindowBitmap {
        width: 1,
        height: 1,
        rgba: vec![4, 8, 16, 255],
    })
}
fn rejected(events: &[ServerEvent], id: u64, expected: Option<ErrorCode>) {
    assert!(
        events.iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, attachment: None, error }
            if request_id.get() == id && expected.is_none_or(|code| code == error.code))),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(event,
        ServerEvent::LauncherIcon { request_id, .. } if request_id.get() == id)),
        "{events:?}"
    );
}
fn run(name: &str, body: fn()) {
    if !super::native_test_desktop::isolated(&format!(
        "runtime::cleanup::tests::launcher_icon_tests::{name}"
    )) {
        super::native_test_desktop::run(body);
    }
}

#[test]
fn configured_icons_are_correlated_without_launching_or_blocking_status() {
    run(
        "configured_icons_are_correlated_without_launching_or_blocking_status",
        || {
            let config = Config::new("Editor");
            let (mut runtime, mut events, connection) = idle();
            config.install(&mut runtime);
            let jobs = gates(&mut runtime);
            control(&mut runtime, connection, 1, Command::ListLaunchers);
            assert!(drain(&mut events).iter().any(|e| matches!(e,
            ServerEvent::Launchers { launcher_icons: true, launchers, .. }
                if launchers.len() == 1 && launchers[0].id == "editor")));
            // Configured file metadata does not depend on catalog observation or an
            // attached window. A separate catalog fault must not trigger discovery.
            runtime.catalog_fault = Some(Runtime::failure(
                ErrorCode::Platform,
                "unrelated directory observation",
            ));
            request(&mut runtime, connection, 2, "editor");
            let job = jobs.recv_timeout(BUDGET).unwrap();
            assert_eq!(
                job.launcher.target,
                crate::applications::LauncherTarget::Executable {
                    executable: std::env::current_exe().unwrap(),
                    arguments: vec!["--this-must-never-be-launched".into()],
                    directory: None,
                }
            );
            control(&mut runtime, connection, 3, Command::Status);
            assert!(
                matches!(&drain(&mut events)[..], [ServerEvent::Status { request_id, status }]
            if request_id.get() == 3 && status.attachments.is_empty() && status.lease == LeaseState::Available)
            );
            job.finish.send(Ok(image())).unwrap();
            complete(&mut runtime, 0);
            assert!(
                matches!(&drain(&mut events)[..], [ServerEvent::LauncherIcon { request_id, launcher_id, image: Some(actual) }]
            if request_id.get() == 2 && launcher_id == "editor" && Some(actual.clone()) == image())
            );
            runtime.complete_assets();
            assert!(drain(&mut events).is_empty());
            assert!(runtime.applications.apps().is_empty());
            assert!(runtime.active.is_none());
        },
    );
}

#[test]
fn unknown_unsupported_and_failed_icons_have_distinct_correlated_results() {
    run(
        "unknown_unsupported_and_failed_icons_have_distinct_correlated_results",
        || {
            let config = Config::new("Editor");
            let (mut runtime, mut events, connection) = idle();
            config.install(&mut runtime);
            let jobs = gates(&mut runtime);
            request(&mut runtime, connection, 10, "unknown");
            rejected(&drain(&mut events), 10, Some(ErrorCode::UnknownLauncher));
            assert_eq!(runtime.assets.test_pending_len(), 0);
            assert!(jobs.try_recv().is_err());
            for (id, result) in [
                (11, Ok(None)),
                (
                    12,
                    Err(windows::core::Error::from_hresult(
                        windows::Win32::Foundation::E_ACCESSDENIED,
                    )
                    .into()),
                ),
                (
                    13,
                    Ok(Some(WindowBitmap {
                        width: anyremote_session::MAX_ICON_WIDTH + 1,
                        height: 1,
                        rgba: vec![0; (anyremote_session::MAX_ICON_WIDTH as usize + 1) * 4],
                    })),
                ),
            ] {
                request(&mut runtime, connection, id, "editor");
                jobs.recv_timeout(BUDGET)
                    .unwrap()
                    .finish
                    .send(result)
                    .unwrap();
                complete(&mut runtime, 0);
                let replies = drain(&mut events);
                match id {
                    11 => assert!(
                        matches!(&replies[..], [ServerEvent::LauncherIcon { request_id, launcher_id, image: None }]
                    if request_id.get() == id && launcher_id == "editor")
                    ),
                    12 => rejected(&replies, id, Some(ErrorCode::Platform)),
                    _ => rejected(&replies, id, Some(ErrorCode::InvalidRequest)),
                }
            }
        },
    );
}

#[test]
fn cancelled_reads_keep_capacity_and_same_connection_ids_until_worker_exit() {
    run(
        "cancelled_reads_keep_capacity_and_same_connection_ids_until_worker_exit",
        || {
            let config = Config::new("Editor");
            let (mut runtime, mut events, connection) = idle();
            config.install(&mut runtime);
            let jobs = gates(&mut runtime);
            let mut started = Vec::new();
            request(&mut runtime, connection, 20, "editor");
            started.push(jobs.recv_timeout(BUDGET).unwrap());
            request(&mut runtime, connection, 20, "editor");
            rejected(&drain(&mut events), 20, Some(ErrorCode::InvalidRequest));
            for id in 21..28 {
                request(&mut runtime, connection, id, "editor");
                started.push(jobs.recv_timeout(BUDGET).unwrap());
            }
            runtime.assets.cancel(Some(connection), None);
            assert!(started.iter().all(|job| job.cancel.cancelled()));
            request(&mut runtime, connection, 28, "editor");
            rejected(&drain(&mut events), 28, Some(ErrorCode::InvalidRequest));
            assert_eq!(runtime.assets.test_pending_len(), 8);
            for job in started {
                job.finish.send(Ok(image())).unwrap();
            }
            complete(&mut runtime, 0);
            let replies = drain(&mut events);
            assert_eq!(replies.len(), 8);
            for id in 20..28 {
                rejected(&replies, id, None);
            }
            request(&mut runtime, connection, 20, "editor");
            jobs.recv_timeout(BUDGET)
                .unwrap()
                .finish
                .send(Ok(None))
                .unwrap();
            complete(&mut runtime, 0);
            assert!(
                matches!(&drain(&mut events)[..], [ServerEvent::LauncherIcon { request_id, image: None, .. }] if request_id.get() == 20)
            );
        },
    );
}

#[test]
fn return_and_desktop_interruption_fence_late_icons() {
    run("return_and_desktop_interruption_fence_late_icons", || {
        let config = Config::new("Editor");
        for return_local in [false, true] {
            let (mut runtime, mut events, connection) = idle();
            config.install(&mut runtime);
            let jobs = gates(&mut runtime);
            request(&mut runtime, connection, 30, "editor");
            let job = jobs.recv_timeout(BUDGET).unwrap();
            if return_local {
                let expected_revision = runtime.authority.info().revision;
                control(
                    &mut runtime,
                    connection,
                    31,
                    Command::ReturnLocal { expected_revision },
                );
            } else {
                runtime
                    .input_desktop
                    .test_set_state(InputDesktopState::Unknown);
                runtime.observe_input_desktop(false).unwrap();
            }
            assert!(job.cancel.cancelled());
            request(&mut runtime, connection, 32, "editor");
            rejected(&drain(&mut events), 32, Some(ErrorCode::SessionUnavailable));
            if !return_local {
                runtime
                    .input_desktop
                    .test_set_state(InputDesktopState::DefaultActive);
                runtime.observe_input_desktop(false).unwrap();
                runtime.confirm_input_desktop();
                assert!(runtime.ordinary_desktop_ready());
            }
            job.finish.send(Ok(image())).unwrap();
            complete(&mut runtime, 0);
            rejected(&drain(&mut events), 30, None);
            assert!(jobs.try_recv().is_err());
        }
    });
}

#[test]
fn disconnected_and_reconfigured_launchers_never_publish_old_pixels() {
    run(
        "disconnected_and_reconfigured_launchers_never_publish_old_pixels",
        || {
            let config = Config::new("Editor");
            let replacement = Config::new("Changed local configuration");
            for case in 0..3 {
                let (mut runtime, mut events, connection) = idle();
                config.install(&mut runtime);
                let jobs = gates(&mut runtime);
                request(&mut runtime, connection, 40, "editor");
                let job = jobs.recv_timeout(BUDGET).unwrap();
                match case {
                    0 => runtime.message(Message::Disconnect { connection }),
                    1 => replacement.install(&mut runtime),
                    _ => {
                        runtime.applications =
                            Applications::new(None, 0, WAKE, Default::default()).unwrap()
                    }
                }
                assert_eq!(job.cancel.cancelled(), case == 0);
                assert_eq!(runtime.assets.test_pending_len(), 1);
                drain(&mut events);
                job.finish.send(Ok(image())).unwrap();
                complete(&mut runtime, 0);
                let replies = drain(&mut events);
                if case == 0 {
                    assert!(replies.is_empty());
                } else {
                    rejected(&replies, 40, Some(ErrorCode::InvalidRequest));
                }
            }
        },
    );
}
