//! Native test-executable children: no PowerShell startup inside Job assertions.
use super::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::{io::IntoRawHandle, process::CommandExt},
    process::Stdio,
};
use windows::Win32::Foundation::{FILETIME, WAIT_OBJECT_0};

pub(super) fn arguments(role: &str) -> Vec<String> {
    // libtest's filter omits the crate prefix included by module_path!().
    let module = module_path!().split_once("::").unwrap().1;
    vec![
        "--ignored".into(),
        "--exact".into(),
        format!("{module}::{role}"),
        "--nocapture".into(),
    ]
}

fn require_exact(role: &str) {
    assert_eq!(
        std::env::args().skip(1).collect::<Vec<_>>(),
        arguments(role),
        "this fixture runs only as the exact private child"
    );
}

pub(super) fn prefix(pid: u32, process: HANDLE) -> String {
    format!("Local\\AnyRemote.AppJobTest.{pid}-{}", creation(process))
}

pub(super) fn creation(process: HANDLE) -> u64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the caller retains the process handle and all outputs are valid.
    unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user).unwrap() };
    (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
}

/// One root-lifetime mailbox, written only from its actual spawn handle. A
/// stale file makes the root fail CreateNew; the parent also requires exit 0.
pub(super) struct ChildReceipt(PathBuf);
impl ChildReceipt {
    pub(super) fn new(prefix: &str) -> Self {
        let leaf = prefix.strip_prefix("Local\\AnyRemote.AppJobTest.").unwrap();
        assert!(
            leaf.bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
        );
        Self(std::env::temp_dir().join(format!("AnyRemote.AppJobTest.{leaf}.child")))
    }

    fn write(&self, pid: u32, process: HANDLE) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.0)
            .unwrap();
        file.write_all(&pid.to_le_bytes()).unwrap();
        file.write_all(&creation(process).to_le_bytes()).unwrap();
        file.sync_all().unwrap();
    }

    pub(super) fn read(&self) -> (u32, u64) {
        let mut bytes = Vec::new();
        File::open(&self.0)
            .unwrap()
            .take(13)
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes.len(), 12, "exact child PID and creation-time receipt");
        (
            u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            u64::from_le_bytes(bytes[4..].try_into().unwrap()),
        )
    }

    pub(super) fn remove(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) fn event(prefix: &str, role: &str) -> Handle {
    let name = wide(OsStr::new(&format!("{prefix}.{role}"))).unwrap();
    // SAFETY: the parent and exact root lifetime atomically rendezvous on the
    // same manual-reset event; its name includes the retained creation time.
    Handle(unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())).unwrap() })
}

#[test]
#[ignore = "private exact APP Job root fixture"]
fn root() {
    require_exact("root");
    // SAFETY: the current process pseudo handle is valid for this query.
    let prefix = prefix(std::process::id(), unsafe { GetCurrentProcess() });
    let _ready = event(&prefix, "Ready");
    let _release = event(&prefix, "Release");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(arguments("child"))
        .env("ANYREMOTE_PRIVATE_APP_JOB_PREFIX", &prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .unwrap();
    let child_pid = child.id();
    // Transfer the exact Windows process handle. The outer test owns the Job
    // and will wait for this child after this fixture root has already exited.
    let child = Handle(HANDLE(child.into_raw_handle()));
    ChildReceipt::new(&prefix).write(child_pid, child.0);
    // Wait until the child holds the events before the root's last local event
    // handles close. The parent independently observes this same native Ready.
    // SAFETY: the event is retained across the fixed setup wait.
    let ready = unsafe { WaitForSingleObject(_ready.0, 10_000) };
    if ready != WAIT_OBJECT_0 {
        // Failure containment is limited to our exact test child.
        // SAFETY: the original child handle remains owned through termination
        // and the bounded native exit wait; no PID lookup or unrelated process.
        unsafe {
            TerminateProcess(child.0, 1).unwrap();
            assert_eq!(WaitForSingleObject(child.0, 10_000), WAIT_OBJECT_0);
        }
    }
    assert_eq!(
        ready, WAIT_OBJECT_0,
        "native child initialization timed out"
    );
    // Closing this handle does not terminate the child: Job membership, not
    // this root's lifetime, must keep the APP observable by the parent test.
}

#[test]
#[ignore = "private exact APP Job retained child fixture"]
fn child() {
    require_exact("child");
    let prefix = std::env::var("ANYREMOTE_PRIVATE_APP_JOB_PREFIX").unwrap();
    assert!(prefix.starts_with("Local\\AnyRemote.AppJobTest."));
    let ready = event(&prefix, "Ready");
    let release = event(&prefix, "Release");
    // SAFETY: the exact test child owns both handles. It cannot outlive a lost
    // parent indefinitely; a timeout is a failed fixture, never successful exit.
    unsafe {
        SetEvent(ready.0).unwrap();
        assert_eq!(WaitForSingleObject(release.0, 15_000), WAIT_OBJECT_0);
    }
    // Preserve the original fixture's distinctive release receipt. A libtest
    // success without this branch or a timeout cannot impersonate it.
    std::process::exit(7);
}
