use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::windows::{io::AsHandle, process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{SystemTime, UNIX_EPOCH},
};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

const CHILD_MARKER: &str = "ANYREMOTE_PROCESS_LIFETIME_TEST";

// This is a harmless child of this test executable, with no workstation/session
// mutations. The marker stands for a delayed side effect after a release gate.
#[test]
fn gated_child() {
    let Some(marker) = std::env::var_os(CHILD_MARKER) else {
        return;
    };
    println!("READY");
    std::io::stdout().flush().unwrap();
    let mut gate = [0];
    if std::io::stdin().read_exact(&mut gate).is_ok() {
        std::fs::write(marker, b"executed").unwrap();
    }
}

struct Fixture {
    child: Child,
    process: ProcessLifetime,
    marker: PathBuf,
}
impl Fixture {
    fn new(suspended: bool) -> Self {
        let marker = std::env::temp_dir().join(format!(
            "anyremote-process-lifetime-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process_lifetime::tests::gated_child",
                "--nocapture",
            ])
            .env(CHILD_MARKER, &marker)
            .creation_flags(CREATE_NO_WINDOW.0 | if suspended { CREATE_SUSPENDED.0 } else { 0 })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let process =
            ProcessLifetime::new(child.id(), child.as_handle().try_clone_to_owned().unwrap());
        let output = child.stdout.take().unwrap();
        let fixture = Self {
            child,
            process,
            marker,
        };
        if !suspended {
            let (send, receive) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines() {
                    if line.is_ok_and(|line| line.ends_with("READY")) {
                        let _ = send.send(());
                        break;
                    }
                }
            });
            receive.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        fixture
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.process.terminate(1, Duration::from_secs(2));
        let _ = std::fs::remove_file(&self.marker);
    }
}

#[test]
fn timed_out_owned_helper_is_confirmed_dead_before_a_late_gate() {
    let mut fixture = Fixture::new(false);
    assert_eq!(
        fixture.process.wait(Duration::from_millis(1)).unwrap(),
        None
    );
    let retained = fixture.process.clone();
    assert_eq!(retained.terminate(47, Duration::from_secs(5)).unwrap(), 47);
    assert_eq!(fixture.process.try_wait().unwrap(), Some(47));
    let _ = fixture.child.stdin.take().unwrap().write_all(b"x");
    assert!(
        !fixture.marker.exists(),
        "terminated helper executed a late side effect"
    );
}

#[test]
fn wrong_creation_time_cannot_reopen_or_terminate_another_lifetime() {
    let fixture = Fixture::new(false);
    let identity = fixture.process.identity().unwrap();
    let mut stale = identity.clone();
    stale.creation_time_100ns += 1;
    assert!(ProcessLifetime::open_checked(&stale).unwrap().is_none());
    assert_eq!(fixture.process.try_wait().unwrap(), None);
    let reopened = ProcessLifetime::open_checked(&identity).unwrap().unwrap();
    assert_eq!(reopened.identity().unwrap(), identity);
    reopened.terminate(48, Duration::from_secs(5)).unwrap();
    assert_eq!(fixture.process.try_wait().unwrap(), Some(48));
}

#[test]
fn failed_pre_resume_cleanup_retains_unverified_object_and_native_denial() {
    let fixture = Fixture::new(true);
    // SAFETY: Open only our newly created suspended child's exact live PID.
    // Deliberately omit termination rights to exercise a real native rollback failure.
    let restricted = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            fixture.child.id(),
        )
    }
    .unwrap();
    let process = ProcessLifetime::new(fixture.child.id(), native::own(restricted));
    let error = crate::process::failed_launch(process, Error::StaleSession);
    let retained_error = error.clone();
    drop(error);
    let Error::LaunchCleanup {
        process,
        operation,
        cleanup,
    } = retained_error
    else {
        panic!("failed rollback must retain its native lifetime");
    };
    assert!(matches!(*operation, Error::StaleSession));
    assert!(matches!(*cleanup, Error::Native { source, .. }
        if source.code() == windows::core::HRESULT::from_win32(5)));
    assert_eq!(
        process.identity().unwrap(),
        fixture.process.identity().unwrap()
    );
    assert_eq!(process.try_wait().unwrap(), None);
    fixture
        .process
        .terminate(49, Duration::from_secs(5))
        .unwrap();
    assert_eq!(process.wait(Duration::ZERO).unwrap(), Some(49));
    assert!(!fixture.marker.exists(), "failed launch was never resumed");
}

#[test]
fn identity_query_failure_keeps_the_waitable_capability() {
    let fixture = Fixture::new(false);
    // SAFETY: Query only our owned child, retaining wait rights but no query rights.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, fixture.child.id()) }.unwrap();
    let wait_only = ProcessLifetime::new(fixture.child.id(), native::own(handle));
    assert!(matches!(wait_only.identity(), Err(Error::Native { .. })));
    assert_eq!(wait_only.try_wait().unwrap(), None);
    fixture
        .process
        .terminate(50, Duration::from_secs(5))
        .unwrap();
    // Waiting itself remains possible; asking for an exit code correctly preserves
    // the query-rights error rather than inventing an exit result.
    assert_eq!(
        // SAFETY: Fixture retains this valid waitable handle through the check.
        unsafe { WaitForSingleObject(wait_only.handle(), 0) },
        WAIT_OBJECT_0
    );
}
