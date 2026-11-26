//! A separate host helper owns redirected pipes; the test runner never changes
//! its own standard handles. Its APP must retain console I/O after host exit.
use super::super::*;
use std::{
    io::{Read, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, FILETIME, WAIT_OBJECT_0},
    System::Console::{
        CONSOLE_MODE, GetConsoleMode, GetConsoleWindow, GetStdHandle, STD_OUTPUT_HANDLE,
    },
};

const DIRECTORY: &str = "ANYREMOTE_APP_STDIO_TEST_DIRECTORY";
const MIDDLE: &str = "applications::tests::stdio::middle";
const CHILD: &str = "applications::tests::stdio::child";

fn event_name(directory: &Path, suffix: &str) -> Vec<u16> {
    wide(OsStr::new(&format!(
        "Local\\AnyRemote.{}.{}",
        directory.file_name().unwrap().to_string_lossy(),
        suffix
    )))
    .unwrap()
}

fn creation_time(process: HANDLE) -> u64 {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: retained process handle and correctly sized output structures.
    unsafe {
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).unwrap();
    }
    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
}

struct Cleanup {
    directory: PathBuf,
    release: Handle,
    processes: Vec<Handle>,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        // SAFETY: these events/retained process handles belong only to the two
        // helpers created by this test. Normal event release precedes rollback.
        unsafe {
            let _ = SetEvent(self.release.0);
            for process in &self.processes {
                if WaitForSingleObject(process.0, 5000) == WAIT_TIMEOUT {
                    let _ = TerminateProcess(process.0, 1);
                    let _ = WaitForSingleObject(process.0, 3000);
                }
            }
        }
        let _ = std::fs::remove_file(self.directory.join("child.json"));
        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[test]
fn managed_app_stdio_is_independent_of_host_pipes() {
    let directory = std::env::temp_dir().join(format!(
        "app-stdio-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let release_name = event_name(&directory, "Release");
    let ready_name = event_name(&directory, "Ready");
    // SAFETY: unique names create events owned by this test alone.
    let (release, _ready) = unsafe {
        (
            Handle(CreateEventW(None, true, false, PCWSTR(release_name.as_ptr())).unwrap()),
            Handle(CreateEventW(None, true, false, PCWSTR(ready_name.as_ptr())).unwrap()),
        )
    };
    let mut cleanup = Cleanup {
        directory: directory.clone(),
        release,
        processes: Vec::new(),
    };
    let mut middle = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            MIDDLE,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIRECTORY, &directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .unwrap();
    let mut owned_middle = HANDLE::default();
    // SAFETY: duplicate this exact newly spawned process, not a PID lookup.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            HANDLE(middle.as_raw_handle()),
            GetCurrentProcess(),
            &mut owned_middle,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .unwrap();
    }
    cleanup.processes.push(Handle(owned_middle));
    let (send, recv) = mpsc::channel();
    let readers = [
        Box::new(middle.stdout.take().unwrap()) as Box<dyn Read + Send>,
        Box::new(middle.stderr.take().unwrap()) as Box<dyn Read + Send>,
    ]
    .into_iter()
    .map(|mut pipe| {
        let send = send.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = send.send(result);
        })
    })
    .collect::<Vec<_>>();
    drop(send);
    assert_eq!(
        // SAFETY: the exact retained process handle is independent of pipe EOF.
        unsafe { WaitForSingleObject(owned_middle, 10_000) },
        WAIT_OBJECT_0
    );
    assert!(
        middle.wait().unwrap().success(),
        "isolated host helper failed"
    );
    let identity: (u32, u64) =
        serde_json::from_slice(&std::fs::read(directory.join("child.json")).unwrap()).unwrap();
    // SAFETY: open only the child identity emitted by our isolated host helper.
    let child = Handle(unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            false,
            identity.0,
        )
        .unwrap()
    });
    assert_eq!(creation_time(child.0), identity.1, "helper PID was reused");
    cleanup.processes.push(child);
    let child = cleanup.processes.last().unwrap().0;
    // SAFETY: retained child handle; it must stay alive until its release event.
    assert_eq!(unsafe { WaitForSingleObject(child, 0) }, WAIT_TIMEOUT);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut before_release = Vec::new();
    while before_release.len() < 2 {
        match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(output) => before_release.push(output.unwrap()),
            Err(_) => break,
        }
    }
    // Release even when the EOF assertion would fail, so reverting the fix
    // yields a bounded regression failure rather than orphaning an APP.
    // SAFETY: only this child waits on our private event.
    unsafe {
        SetEvent(cleanup.release.0).unwrap();
        assert_eq!(WaitForSingleObject(child, 5000), WAIT_OBJECT_0);
    }
    let mut code = 1;
    // SAFETY: the same retained process has exited.
    unsafe {
        GetExitCodeProcess(child, &mut code).unwrap();
    }
    assert_eq!(code, 0);
    let before_count = before_release.len();
    while before_release.len() < 2 {
        before_release.push(recv.recv_timeout(Duration::from_secs(5)).unwrap().unwrap());
    }
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(
        before_count, 2,
        "live APP retained its host's standard pipes after host exit"
    );
    for output in before_release {
        assert!(!String::from_utf8_lossy(&output).contains("app-console-sentinel"));
    }
}

#[test]
#[ignore = "private subprocess entry used by managed_app_stdio_is_independent_of_host_pipes"]
fn middle() {
    let directory = PathBuf::from(std::env::var_os(DIRECTORY).expect("test subprocess only"));
    let ready_name = event_name(&directory, "Ready");
    // SAFETY: open the parent-created event, with read/wait access only.
    let ready = Handle(unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(ready_name.as_ptr()),
        )
        .unwrap()
    });
    let mut apps = Applications::new(None, 0, 0, Default::default()).unwrap();
    apps.launchers.insert(
        "stdio-test".into(),
        Launcher {
            id: "stdio-test".into(),
            label: "Standard pipe isolation test".into(),
            executable: std::env::current_exe().unwrap(),
            arguments: [
                "--exact",
                CHILD,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            directory: None,
        },
    );
    let launched = apps
        .launch(1, LaunchSource::Launcher("stdio-test"))
        .unwrap();
    let identity = (
        launched.process_id.unwrap(),
        creation_time(apps.apps[&1].root.0),
    );
    std::fs::write(
        directory.join("child.json"),
        serde_json::to_vec(&identity).unwrap(),
    )
    .unwrap();
    // SAFETY: child explicitly signals readiness after checking its own console.
    assert_eq!(unsafe { WaitForSingleObject(ready.0, 5000) }, WAIT_OBJECT_0);
    drop(apps);
}

#[test]
#[ignore = "private subprocess entry used by managed_app_stdio_is_independent_of_host_pipes"]
fn child() {
    let directory = PathBuf::from(std::env::var_os(DIRECTORY).expect("test subprocess only"));
    let ready_name = event_name(&directory, "Ready");
    let release_name = event_name(&directory, "Release");
    // SAFETY: these names are supplied only by the isolated test parent.
    let (ready, release) = unsafe {
        (
            Handle(OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ready_name.as_ptr())).unwrap()),
            Handle(
                OpenEventW(
                    SYNCHRONIZATION_SYNCHRONIZE,
                    false,
                    PCWSTR(release_name.as_ptr()),
                )
                .unwrap(),
            ),
        )
    };
    let mut mode = CONSOLE_MODE::default();
    // SAFETY: only this child's own console/stdout is queried; no
    // test-runner standard handles or other console/input queues are changed.
    unsafe {
        assert!(!GetConsoleWindow().is_invalid());
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE).unwrap();
        GetConsoleMode(stdout, &mut mode).unwrap();
    }
    std::io::stdout()
        .write_all(b"app-console-sentinel\r\n")
        .unwrap();
    std::io::stdout().flush().unwrap();
    // SAFETY: only our parent uses these private event names.
    unsafe {
        SetEvent(ready.0).unwrap();
        assert_eq!(WaitForSingleObject(release.0, 20_000), WAIT_OBJECT_0);
    }
}
