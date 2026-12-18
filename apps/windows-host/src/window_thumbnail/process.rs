//! Supervises just this request's child. All blocking pipe operations live on a
//! disposable I/O thread; a pending pipe read never blocks the process deadline.
use super::*;
use std::{process::Command, sync::Mutex, thread};
use windows::Win32::{
    Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, WAIT_FAILED, WAIT_TIMEOUT},
    System::Threading::{GetCurrentProcess, WaitForMultipleObjects},
};

use crate::capture_child::{ChildOwner, start};

pub(super) fn capture(request: Request, cancel: &Cancellation, deadline: Instant) -> Result<Reply> {
    if cancel.cancelled() {
        return Ok(Reply::Cancelled);
    }
    let executable = std::env::current_exe().context("locate fixed thumbnail executable")?;
    // Unit-test binaries have a different entrypoint. Only the opt-in native
    // fixture can supply the explicitly built Host image; production never
    // reads this variable or accepts an executable path in its request.
    #[cfg(test)]
    let executable = std::env::var_os("ANYREMOTE_THUMBNAIL_NATIVE_HOST")
        .map(std::path::PathBuf::from)
        .unwrap_or(executable);
    let mut command = Command::new(executable);
    command.arg("--catalog-thumbnail-worker").env_clear();
    for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "LOCALAPPDATA"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut owned = start(command)?;
    let outcome = exchange(&mut owned, request, cancel, deadline);
    if owned.child.try_wait()?.is_none() {
        UNHEALTHY.store(true, Ordering::Release);
        owned
            .stop()
            .context("confirm thumbnail cleanup after IPC/setup failure")?;
        ensure!(
            outcome.is_err(),
            "thumbnail result arrived without native worker exit"
        );
    }
    outcome
}

fn exchange(
    owned: &mut ChildOwner,
    mut request: Request,
    cancel: &Cancellation,
    deadline: Instant,
) -> Result<Reply> {
    let mut child_cancel = HANDLE::default();
    // SAFETY: duplicate only synchronization rights to the private cancellation
    // event into this retained child. The child owns/closes the resulting handle.
    let duplicate = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            cancel.handle(),
            HANDLE(owned.child.as_raw_handle()),
            &mut child_cancel,
            0x0010_0000,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
    };
    if let Err(error) = duplicate {
        owned.stop()?;
        return Err(error.into());
    }
    request.cancellation = child_cancel.0 as u64;
    let mut input = owned
        .child
        .stdin
        .take()
        .context("thumbnail worker has no stdin")?;
    let mut output = owned
        .child
        .stdout
        .take()
        .context("thumbnail worker has no stdout")?;
    let ready = Cancellation::new()?;
    let writer_ready = ready.clone();
    let result = Arc::new(Mutex::new(None));
    let writer_result = result.clone();
    let io = thread::Builder::new()
        .name("catalog-thumbnail-io".into())
        .spawn(move || {
            let response = (|| -> Result<Reply> {
                write_packet(&mut input, &request, MAX_REQUEST)?;
                drop(input);
                read_packet(&mut output, MAX_REPLY)
            })();
            *writer_result.lock().unwrap_or_else(|e| e.into_inner()) = Some(response);
            let _ = writer_ready.cancel();
        })
        .context("start bounded thumbnail pipe reader")?;
    let outcome = wait(owned, cancel, &ready, deadline, &result, &UNHEALTHY);
    // Never join a pipe thread while it is still running. Native exit closes its
    // pipes; at most this bounded read remains owned by the detached thread.
    if io.is_finished() {
        let _ = io.join();
    }
    outcome
}

fn wait(
    owned: &mut ChildOwner,
    cancel: &Cancellation,
    ready: &Cancellation,
    deadline: Instant,
    result: &Mutex<Option<Result<Reply>>>,
    unhealthy: &AtomicBool,
) -> Result<Reply> {
    let mut cancelling = None;
    let mut exited = false;
    let mut received = false;
    loop {
        if cancel.cancelled() && cancelling.is_none() {
            // Give the child process enough time to finish OS loader / D3D11 / WGC
            // startup under multi-window CPU load and exit cooperatively; never
            // extend the original task deadline.
            cancelling = Some((Instant::now() + Duration::from_millis(2500)).min(deadline));
        }
        let limit = cancelling.unwrap_or(deadline);
        if exited && received {
            let status = owned.child.wait()?;
            if !status.success() {
                unhealthy.store(true, Ordering::Release);
                anyhow::bail!("thumbnail worker exited abnormally: {status}");
            }
            let reply = result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .context("thumbnail reply missing after completion")??;
            return Ok(reply);
        }
        let remaining = limit.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            unhealthy.store(true, Ordering::Release);
            owned.stop()?;
            anyhow::bail!(
                "thumbnail {} required forced termination; capture lane disabled",
                if cancelling.is_some() {
                    "cancellation"
                } else {
                    "deadline"
                }
            );
        }
        let mut handles = Vec::with_capacity(3);
        if cancelling.is_none() {
            handles.push(cancel.handle());
        }
        if !exited {
            handles.push(HANDLE(owned.child.as_raw_handle()));
        }
        if !received {
            handles.push(ready.handle());
        }
        // SAFETY: all events and the exact process handle are retained for the
        // entire finite wait. No input, window messages or other process is touched.
        let status =
            unsafe { WaitForMultipleObjects(&handles, false, remaining.as_millis().max(1) as u32) };
        if status == WAIT_FAILED {
            let error = windows::core::Error::from_thread();
            unhealthy.store(true, Ordering::Release);
            owned.stop()?;
            return Err(error.into());
        }
        if status == WAIT_TIMEOUT {
            continue;
        }
        // SAFETY: zero-time queries of handles retained by this stack frame.
        exited |=
            unsafe { WaitForSingleObject(HANDLE(owned.child.as_raw_handle()), 0) == WAIT_OBJECT_0 };
        received |= ready.cancelled();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(script: &str) -> ChildOwner {
        let path = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let mut command = Command::new(path);
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        start(command).unwrap()
    }

    #[test]
    fn completed_pipe_reply_does_not_replace_actual_child_exit() {
        let mut owned = child("$null = [Console]::OpenStandardInput().ReadByte(); exit 0");
        let mut input = owned.child.stdin.take().unwrap();
        let ready = Cancellation::new().unwrap();
        ready.cancel().unwrap();
        let cancel = Cancellation::new().unwrap();
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let result = Mutex::new(Some(Ok(Reply::Cancelled)));
            let health = AtomicBool::new(false);
            let outcome = wait(
                &mut owned,
                &cancel,
                &ready,
                Instant::now() + TASK_TIMEOUT,
                &result,
                &health,
            );
            sent.send((
                outcome.is_ok(),
                owned.child.wait().unwrap().success(),
                health.load(Ordering::Acquire),
            ))
            .unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(40)).is_err());
        input.write_all(&[1]).unwrap();
        drop(input);
        assert_eq!(
            received.recv_timeout(TASK_TIMEOUT).unwrap(),
            (true, true, false)
        );
        worker.join().unwrap();
    }

    #[test]
    fn deadline_terminates_only_the_retained_worker_and_fences_the_lane() {
        let mut owned = child("[Threading.Thread]::Sleep(30000)");
        let ready = Cancellation::new().unwrap();
        let cancel = Cancellation::new().unwrap();
        let health = AtomicBool::new(false);
        let started = Instant::now();
        let outcome = wait(
            &mut owned,
            &cancel,
            &ready,
            started + Duration::from_millis(50),
            &Mutex::new(None),
            &health,
        );
        assert!(outcome.unwrap_err().to_string().contains("deadline"));
        assert!(health.load(Ordering::Acquire));
        assert!(owned.child.try_wait().unwrap().is_some());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn uncooperative_cancellation_cannot_publish_a_completed_pixel_reply() {
        let mut owned = child("[Threading.Thread]::Sleep(30000)");
        let ready = Cancellation::new().unwrap();
        ready.cancel().unwrap();
        let cancel = Cancellation::new().unwrap();
        cancel.cancel().unwrap();
        let health = AtomicBool::new(false);
        let result = Mutex::new(Some(Ok(Reply::Pixels {
            marker: "stale".into(),
            image: Thumbnail {
                width: 1,
                height: 1,
                rgba: vec![1; 4],
            },
        })));
        let outcome = wait(
            &mut owned,
            &cancel,
            &ready,
            Instant::now() + TASK_TIMEOUT,
            &result,
            &health,
        );
        assert!(outcome.unwrap_err().to_string().contains("cancellation"));
        assert!(health.load(Ordering::Acquire));
        assert!(owned.child.try_wait().unwrap().is_some());
    }
}
