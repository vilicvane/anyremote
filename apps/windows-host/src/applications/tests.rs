use super::*;
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        UI::Shell::CommandLineToArgvW,
    },
    core::PCWSTR,
};

#[path = "stdio_tests.rs"]
mod stdio;

#[path = "job_fixture.rs"]
mod job_fixture;

#[test]
fn configured_arguments_roundtrip_through_windows_parser() {
    let values = [
        "",
        "plain",
        "with spaces",
        "中文😀",
        "trailing\\",
        "a\\\"b",
        "\\\\",
        "line\nvalue",
    ];
    let executable = PathBuf::from(r"C:\Test Directory\fixture.exe");
    let arguments: Vec<String> = values.iter().map(|s| (*s).to_owned()).collect();
    let command = command_line(&executable, &arguments).unwrap();
    let mut count = 0;
    // SAFETY: command is null terminated; native output is freed exactly once.
    unsafe {
        let result = CommandLineToArgvW(PCWSTR(command.as_ptr()), &mut count);
        assert!(!result.is_null());
        let args = std::slice::from_raw_parts(result, count as usize)
            .iter()
            .map(|p| p.to_string().unwrap())
            .collect::<Vec<_>>();
        let _ = LocalFree(Some(HLOCAL(result.cast())));
        assert_eq!(args[0], r"C:\Test Directory\fixture.exe");
        assert_eq!(args[1..], values);
    }
}

#[test]
fn command_line_rejects_nul_and_oversized_launches() {
    let executable = PathBuf::from(r"C:\fixture.exe");
    assert!(command_line(&executable, &["a\0b".into()]).is_err());
    assert!(command_line(&executable, &["a".repeat(32767)]).is_err());
}

#[test]
fn direct_launch_preserves_the_literal_file_and_uses_its_own_job() {
    let directory = std::env::temp_dir().join(format!(
        "AnyRemote O'Brien {} {}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("路径 fixture.exe"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let fixture = Fixture(directory);
    let executable = fixture.0.join("路径 fixture.exe");
    // This private, hidden console fixture exits without any arguments or UI.
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    std::fs::copy(system.join("hostname.exe"), &executable).unwrap();
    let path = executable.to_str().unwrap();
    let mut apps = Applications::new(
        None,
        0,
        0,
        LaunchGrants {
            app_search: false,
            launch_by_path: true,
        },
    )
    .unwrap();
    let info = apps.launch(41, LaunchSource::Path(path)).unwrap();
    info.validate().unwrap();
    assert_eq!(
        (info.app_id, info.launcher_id, info.label.as_str()),
        (41, None, "路径 fixture")
    );
    assert!(info.process_id.is_some());
    assert!(apps.launchers().is_empty());
    let app = &apps.apps[&41];
    let mut belongs = windows::core::BOOL(0);
    // SAFETY: the new APP owns both retained handles through this assertion.
    unsafe {
        IsProcessInJob(app.root_handle(), Some(app.job_handle()), &mut belongs).unwrap();
        assert_eq!(
            WaitForSingleObject(app.root_handle(), 10_000),
            windows::Win32::Foundation::WAIT_OBJECT_0
        );
    }
    assert!(belongs.as_bool());
    assert_eq!(app.exit_code(), Some(0));
}

/// The APP lifetime follows its actual job, including a child left behind by
/// the root. Closing our job handle must not destroy that user's process.
#[test]
fn job_tracks_children_after_root_exit_and_preserves_them_on_host_drop() {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    struct Release(Handle);
    impl Drop for Release {
        fn drop(&mut self) {
            // SAFETY: release only the isolated helper created by this test.
            unsafe {
                let _ = SetEvent(self.0.0);
            }
        }
    }
    let executable = std::env::current_exe().unwrap();
    let launcher = Launcher::executable(
        "job-test".into(),
        "Job test".into(),
        executable.clone(),
        job_fixture::arguments("root"),
        None,
    );
    // This test does not create or activate windows; the completion worker's
    // wake target is deliberately unused and queries below use native handles.
    let mut apps = Applications::new(None, 0, 0, Default::default()).unwrap();
    apps.launchers.insert(launcher.id.clone(), launcher);
    let launched = apps.launch(1, LaunchSource::Launcher("job-test")).unwrap();
    let prefix = job_fixture::prefix(launched.process_id.unwrap(), apps.apps[&1].root_handle());
    let receipt = job_fixture::ChildReceipt::new(&prefix);
    let release = Release(job_fixture::event(&prefix, "Release"));
    let ready = job_fixture::event(&prefix, "Ready");
    // SAFETY: handles are retained throughout both bounded process/event waits.
    unsafe {
        assert_eq!(
            WaitForSingleObject(ready.0, 10_000),
            WAIT_OBJECT_0,
            "native child did not signal Ready; root exit={:?}",
            apps.apps[&1].exit_code()
        );
        assert_eq!(
            WaitForSingleObject(apps.apps[&1].root_handle(), 10_000),
            WAIT_OBJECT_0
        );
    }
    assert_eq!(apps.apps[&1].exit_code(), Some(0));
    let (child_pid, child_creation) = receipt.read();
    assert_ne!(child_pid, launched.process_id.unwrap());
    assert_ne!(child_pid, 0);
    assert_ne!(child_creation, 0);
    let mut observed = apps.observe(true).unwrap();
    assert!(observed.exited.is_empty());
    assert_eq!(observed.members.len(), 1);
    let members = observed.members.pop().unwrap().1;
    // Job membership may include Windows console infrastructure whose image
    // name is not queryable through a read/wait-only ProcessLease. Identify the
    // self-created child from its root's exact spawn receipt, never by assuming
    // that every ancillary member is queryable or by relaxing process access.
    let children: Vec<_> = members
        .iter()
        .filter(|member| member.pid() == child_pid)
        .collect();
    assert_eq!(
        children.len(),
        1,
        "the child keeps the APP alive after its root exits"
    );
    let child = children[0];
    assert_eq!(job_fixture::creation(child.handle()), child_creation);
    let mut belongs = windows::core::BOOL(0);
    // SAFETY: both the observed child and original APP Job handles are retained.
    unsafe {
        assert_eq!(GetProcessId(child.handle()), child_pid);
        IsProcessInJob(
            child.handle(),
            Some(apps.apps[&1].job_handle()),
            &mut belongs,
        )
        .unwrap();
    }
    assert!(belongs.as_bool());
    assert!(child.alive());
    drop(apps);
    assert!(child.alive(), "host teardown must preserve APPs");
    // SAFETY: only our retained helper lifetime receives the release signal.
    unsafe {
        SetEvent(release.0.0).unwrap();
        assert_eq!(WaitForSingleObject(child.handle(), 10_000), WAIT_OBJECT_0);
        let mut code = u32::MAX;
        GetExitCodeProcess(child.handle(), &mut code).unwrap();
        assert_eq!(
            code, 7,
            "child must observe release, not its fallback timeout"
        );
    }
    // Failed or stale mailboxes remain diagnostic evidence; remove only the
    // fresh root's receipt after every lifetime assertion has succeeded.
    receipt.remove();
}

#[test]
fn squirrel_process_start_resolves_target_executable_and_rejects_invalid_names() {
    let updater = Path::new(r"C:\Users\alice\AppData\Local\Discord\Update.exe");
    assert_eq!(
        squirrel_process_start_target(updater, &["--processStart".into(), "Discord.exe".into()]),
        Some(PathBuf::from(
            r"C:\Users\alice\AppData\Local\Discord\Discord.exe"
        ))
    );
    assert_eq!(
        squirrel_process_start_target(updater, &["--processStart=Slack.exe".into()]),
        Some(PathBuf::from(
            r"C:\Users\alice\AppData\Local\Discord\Slack.exe"
        ))
    );
    assert_eq!(
        squirrel_process_start_target(
            Path::new(r"C:\Users\alice\AppData\Local\Discord\Discord.exe"),
            &["--processStart".into(), "Discord.exe".into()]
        ),
        None
    );
    assert_eq!(
        squirrel_process_start_target(updater, &["--processStart".into(), r"..\evil.exe".into()]),
        None
    );
    assert_eq!(
        squirrel_process_start_target(updater, &["--processStart".into(), "script.cmd".into()]),
        None
    );
}
