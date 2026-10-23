use crate::{Error, ProcessLifetimeIdentity, native, observer::wait_millis};
use std::{os::windows::io::OwnedHandle, sync::Arc, time::Duration};
use windows::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    },
};

/// A retained native process object, independent of user/session validation.
/// Clones retain the same handle. Drop only closes a handle and never terminates
/// or waits. This type does not prove that a process is authorized or unstarted.
#[derive(Clone, Debug)]
pub struct ProcessLifetime {
    pid: u32,
    handle: Arc<OwnedHandle>,
}

impl ProcessLifetime {
    pub(crate) fn new(pid: u32, handle: OwnedHandle) -> Self {
        Self {
            pid,
            handle: Arc::new(handle),
        }
    }

    /// Reopen exactly the recorded lifetime with query, synchronization and
    /// termination rights. The caller must independently authorize this operation
    /// and protect the record against replacement. No user/session is checked.
    /// Returns `None` only when the PID does not exist or its creation time differs;
    /// access denial and other native failures are errors, never absence proofs.
    pub fn open_checked(expected: &ProcessLifetimeIdentity) -> Result<Option<Self>, Error> {
        if expected.pid == 0 || expected.creation_time_100ns == 0 {
            return Err(Error::InvalidArgument("invalid process lifetime identity"));
        }
        // SAFETY: No inheritance; only the caller-selected PID is opened. It is
        // not acted on until its retained handle's creation time is verified.
        let handle = match unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                false,
                expected.pid,
            )
        } {
            Ok(handle) => native::own(handle),
            Err(error)
                if error.code()
                    == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(Error::native("open process lifetime", error)),
        };
        let process = Self::new(expected.pid, handle);
        Ok((process.identity()? == *expected).then_some(process))
    }

    /// PID of this retained object; do not use it alone for later recovery.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Query a serializable lifetime identity. Query failure does not release the
    /// retained handle: the caller can still wait or attempt explicit termination.
    pub fn identity(&self) -> Result<ProcessLifetimeIdentity, Error> {
        Ok(ProcessLifetimeIdentity {
            pid: self.pid,
            creation_time_100ns: creation_time(self.handle())?,
        })
    }

    /// Borrow the handle; never close it. Rights are those of its origin:
    /// a failed/new launch has creation-time rights, `open_checked` includes
    /// termination, and a lifetime borrowed from a reopened `Process` may be
    /// query/wait-only. Unsupported operations return the native error.
    pub fn handle(&self) -> HANDLE {
        native::handle(&self.handle)
    }

    /// Check exit without waiting or cancelling the process.
    pub fn try_wait(&self) -> Result<Option<u32>, Error> {
        self.wait(Duration::ZERO)
    }

    /// Wait at most `timeout` for this exact process to exit, not its descendants.
    /// `None` does not cancel it or establish that its side effects were undone.
    pub fn wait(&self, timeout: Duration) -> Result<Option<u32>, Error> {
        // SAFETY: This retained handle identifies one actual process object.
        let result = unsafe { WaitForSingleObject(self.handle(), wait_millis(timeout)) };
        if result == WAIT_TIMEOUT {
            return Ok(None);
        }
        if result != WAIT_OBJECT_0 {
            return Err(Error::native(
                "wait for process exit",
                windows::core::Error::from_thread(),
            ));
        }
        let mut code = 0;
        // SAFETY: Process is signaled; the exit-code output is writable.
        unsafe { GetExitCodeProcess(self.handle(), &mut code) }
            .map_err(|e| Error::native("query process exit code", e))?;
        Ok(Some(code))
    }

    /// Explicitly terminate this exact process and confirm exit within `timeout`.
    /// Requires termination rights. Success proves process exit only: already
    /// submitted OS requests, input and other external side effects are not undone.
    /// On timeout/error the handle remains usable for later confirmation. Native
    /// syscall entry itself is synchronous and has no caller-enforced deadline.
    pub fn terminate(&self, exit_code: u32, timeout: Duration) -> Result<u32, Error> {
        if let Some(code) = self.try_wait()? {
            return Ok(code);
        }
        // SAFETY: Acts on the retained object, never a freshly looked-up PID.
        if let Err(error) = unsafe { TerminateProcess(self.handle(), exit_code) } {
            // The process can exit between the first check and termination.
            if let Some(code) = self.try_wait()? {
                return Ok(code);
            }
            return Err(Error::native("terminate retained process", error));
        }
        self.wait(timeout)?.ok_or(Error::Timeout)
    }
}

pub(crate) fn creation_time(handle: HANDLE) -> Result<u64, Error> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: The caller retains a queryable process handle and writable outputs.
    unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
        .map_err(|e| Error::native("query process creation time", e))?;
    let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    if created == 0 {
        return Err(Error::InvalidData("process creation time is zero"));
    }
    Ok(created)
}

#[cfg(test)]
#[path = "process_lifetime_tests.rs"]
mod tests;
