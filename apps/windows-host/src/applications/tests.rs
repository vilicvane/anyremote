use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        UI::Shell::CommandLineToArgvW,
    },
    core::PCWSTR,
};

#[path = "stdio_tests.rs"]
mod stdio;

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
    let launcher = Launcher {
        id: "fixture".into(),
        label: "Fixture".into(),
        executable: PathBuf::from(r"C:\Test Directory\fixture.exe"),
        arguments: values.iter().map(|s| (*s).to_owned()).collect(),
        directory: None,
    };
    let command = command_line(&launcher.executable, &launcher.arguments).unwrap();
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
    let mut launcher = Launcher {
        id: "fixture".into(),
        label: "Fixture".into(),
        executable: PathBuf::from(r"C:\fixture.exe"),
        arguments: vec!["a\0b".into()],
        directory: None,
    };
    assert!(command_line(&launcher.executable, &launcher.arguments).is_err());
    launcher.arguments = vec!["a".repeat(32767)];
    assert!(command_line(&launcher.executable, &launcher.arguments).is_err());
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
        IsProcessInJob(app.root.0, Some(app.job.0), &mut belongs).unwrap();
        assert_eq!(
            WaitForSingleObject(app.root.0, 10_000),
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
    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let release_name = format!("Local\\AnyRemote.AppJobTest.{unique}.Release");
    let ready_name = format!("Local\\AnyRemote.AppJobTest.{unique}.Ready");
    let event = |name: &str| {
        let value = wide(OsStr::new(name)).unwrap();
        // SAFETY: creates a new process-scoped test event with a unique name.
        Handle(unsafe { CreateEventW(None, true, false, PCWSTR(value.as_ptr())).unwrap() })
    };
    let release = Release(event(&release_name));
    let ready = event(&ready_name);
    let child = format!(
        "$r=[Threading.EventWaitHandle]::OpenExisting('{ready_name}'); $e=[Threading.EventWaitHandle]::OpenExisting('{release_name}'); $r.Set()|Out-Null; $e.WaitOne(15000)|Out-Null; exit 7"
    );
    let encoded = STANDARD.encode(
        child
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let script = format!(
        "Start-Process -FilePath \"$PSHOME\\powershell.exe\" -WindowStyle Hidden -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand','{encoded}') | Out-Null"
    );
    let launcher = Launcher {
        id: "job-test".into(),
        label: "Job test".into(),
        executable: PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        arguments: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-WindowStyle".into(),
            "Hidden".into(),
            "-Command".into(),
            script,
        ],
        directory: None,
    };
    // This test does not create or activate windows; the completion worker's
    // wake target is deliberately unused and queries below use native handles.
    let mut apps = Applications::new(None, 0, 0, Default::default()).unwrap();
    apps.launchers.insert(launcher.id.clone(), launcher);
    apps.launch(1, LaunchSource::Launcher("job-test")).unwrap();
    // SAFETY: handles are retained throughout both bounded process/event waits.
    unsafe {
        assert_eq!(WaitForSingleObject(ready.0, 10_000), WAIT_OBJECT_0);
        assert_eq!(
            WaitForSingleObject(apps.apps[&1].root.0, 10_000),
            WAIT_OBJECT_0
        );
    }
    let mut observed = apps.observe(true).unwrap();
    assert!(observed.exited.is_empty());
    assert_eq!(observed.members.len(), 1);
    let members = observed.members.pop().unwrap().1;
    let mut children = Vec::new();
    for member in &members {
        let mut name = [0u16; 32768];
        let mut size = name.len() as u32;
        // SAFETY: read-only query of each retained member into sized storage.
        unsafe {
            QueryFullProcessImageNameW(
                member.handle(),
                PROCESS_NAME_WIN32,
                PWSTR(name.as_mut_ptr()),
                &mut size,
            )
            .unwrap();
        }
        let path = PathBuf::from(String::from_utf16_lossy(&name[..size as usize]));
        let name = path.file_name().unwrap().to_string_lossy().to_lowercase();
        if name == "powershell.exe" {
            children.push(member);
        } else {
            assert_eq!(
                name, "conhost.exe",
                "the only ancillary member is the child's Windows console host"
            );
        }
    }
    // A hidden PowerShell console also creates conhost.exe in the same job;
    // neither an exact process count nor the root PID defines APP lifetime.
    assert_eq!(
        children.len(),
        1,
        "the child keeps the APP alive after its root exits"
    );
    let child = children[0];
    drop(apps);
    assert!(child.alive(), "host teardown must preserve APPs");
    // SAFETY: only our retained helper lifetime receives the release signal.
    unsafe {
        SetEvent(release.0.0).unwrap();
        assert_eq!(WaitForSingleObject(child.handle(), 10_000), WAIT_OBJECT_0);
    }
}
