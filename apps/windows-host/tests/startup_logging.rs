//! Subprocess coverage for failures after native log-handle redirection.

#![cfg(windows)]

use std::{
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

#[test]
fn workspace_drag_requires_an_explicit_desktop_grant() {
    let output = Command::new(env!("CARGO_BIN_EXE_anyremote-windows-host"))
        .arg("--workspace-drag")
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--workspace-drag requires --desktop")
    );
}

#[test]
fn startup_failure_is_written_before_redirected_handles_close() {
    let directory = std::env::temp_dir().join(format!(
        "anyremote-startup-logging-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let logs = directory.join("logs");
    let missing_identity = directory.join("missing-identity.json");
    // The missing identity fails after log redirection, before native runtime
    // initialization. This subprocess creates no GUI, input or network listener.
    let output = Command::new(env!("CARGO_BIN_EXE_anyremote-windows-host"))
        .arg("--identity")
        .arg(&missing_identity)
        .arg("--log-directory")
        .arg(&logs)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .unwrap();
    let error = std::fs::read_to_string(logs.join("host.stderr.log")).unwrap();
    let events = std::fs::read_to_string(logs.join("host.stdout.jsonl")).unwrap();
    std::fs::remove_dir_all(&directory).unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(
        error.starts_with("Error: ") && error.contains("os error 2"),
        "startup failure was not persisted: {error:?}"
    );
    assert!(events.is_empty(), "failed startup must not report Ready");
}
