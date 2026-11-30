//! A single, privately configured capture helper in its own kill-on-close job.
use anyhow::{Context, Result, ensure};
use std::{
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
    time::Duration,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::{
        JobObjects::*,
        Threading::{CREATE_NO_WINDOW, WaitForSingleObject},
    },
};
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) struct ChildOwner {
    pub(crate) child: Child,
    _job: OwnedHandle,
}
impl ChildOwner {
    pub(crate) fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill().context("terminate this capture worker")?;
        }
        // SAFETY: the exact original Child handle remains retained for this wait.
        let wait = unsafe {
            WaitForSingleObject(
                HANDLE(self.child.as_raw_handle()),
                EXIT_TIMEOUT.as_millis() as u32,
            )
        };
        ensure!(
            wait == WAIT_OBJECT_0,
            "capture worker termination is unconfirmed: {wait:?}"
        );
        self.child.wait()?;
        Ok(())
    }
}
impl Drop for ChildOwner {
    fn drop(&mut self) {
        // Normal completion already reaped the child. Panic/error containment
        // kills only this process; the job also covers parent-process death.
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.stop();
        }
    }
}

pub(crate) fn start(mut command: Command) -> Result<ChildOwner> {
    // SAFETY: a new unnamed job, owned by this one capture worker.
    let job = unsafe { CreateJobObjectW(None, None) }?;
    // SAFETY: the new kernel job handle is transferred to one RAII owner.
    let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: exact initialized structure and owned job match this information class.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    }?;
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("start capture worker")?;
    let mut owned = ChildOwner { child, _job: job };
    // The fixed worker waits for the private request before opening capture.
    // SAFETY: these handles refer only to this request's live child and job.
    if let Err(error) = unsafe {
        AssignProcessToJobObject(
            HANDLE(owned._job.as_raw_handle()),
            HANDLE(owned.child.as_raw_handle()),
        )
    } {
        owned.stop()?;
        return Err(error.into());
    }
    Ok(owned)
}
