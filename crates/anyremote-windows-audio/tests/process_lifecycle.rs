//! Real WASAPI lifecycle acceptance, restricted to the dedicated lab VM.
#![cfg(windows)]

use anyremote_windows_audio::{Cancellation, Capture, Processing, Source, StopReason};
use std::{
    num::NonZeroU32,
    ops::ControlFlow,
    process::{Child, Command, Stdio},
};

struct Fixture(Child);
impl Fixture {
    fn new() -> Self {
        // A pipe held open by Child keeps this owned process alive until cleanup.
        // No audio is rendered and no microphone is opened by this fixture.
        Self(
            Command::new("cmd.exe")
                .args(["/d", "/q", "/c", "set /p ANYREMOTE_FIXTURE_WAIT="])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn source(&self) -> Source {
        Source::ProcessTree(NonZeroU32::new(self.0.id()).unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires the dedicated ANYREMOTE-LAB VM with Windows audio services"]
fn process_capture_cancel_exit_and_reopen() {
    assert_eq!(
        std::env::var("COMPUTERNAME").as_deref(),
        Ok("ANYREMOTE-LAB")
    );
    let mut fixture = Fixture::new();
    let mut capture = Capture::open(fixture.source(), Processing::Communications).unwrap();
    assert!(capture.endpoint_info().is_none());
    let cancel = Cancellation::new().unwrap();
    cancel.cancel().unwrap();
    assert_eq!(
        capture
            .run(&cancel, |_| panic!("pre-cancel must win over data"))
            .unwrap(),
        StopReason::Cancelled
    );
    drop(capture);

    // Reopening exercises balanced COM and WASAPI cleanup on the same thread.
    let mut capture = Capture::open(fixture.source(), Processing::Communications).unwrap();
    let cancel = Cancellation::new().unwrap();
    fixture.0.kill().unwrap();
    fixture.0.wait().unwrap();
    assert_eq!(
        capture.run(&cancel, |_| ControlFlow::Continue(())).unwrap(),
        StopReason::ProcessExited
    );
}
