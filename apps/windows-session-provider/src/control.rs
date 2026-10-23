//! One immutable run and its pre-created synchronization handles.

use crate::model::{Config, Signal};
use std::{path::Path, sync::Arc};
use windows::{
    Win32::{
        Foundation::*,
        System::{RemoteDesktop::*, Threading::*},
    },
    core::*,
};

pub(super) struct Handle(pub HANDLE);
// SAFETY: These owned kernel handles permit cross-thread waits and signaling.
unsafe impl Send for Handle {}
// SAFETY: Kernel handle operations are synchronized by Windows.
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns one valid handle and closes it once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub(super) struct Control {
    pub config: Config,
    pub receipt: crate::provider_receipt::Writer,
    pub connect: Handle,
    pub revoke: Handle,
    pub controller: Handle,
    pub input_activity: Handle,
    ready: Handle,
    display: Handle,
    done: Handle,
    failed: Handle,
}

impl Control {
    pub fn load(directory: &Path) -> Result<Arc<Self>> {
        let path = directory.join(crate::model::CONFIG_FILE);
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| Error::from(E_ACCESSDENIED))?;
        if !metadata.is_file() || metadata.len() > 16_384 {
            return Err(E_INVALIDARG.into());
        }
        let config: Config =
            serde_json::from_slice(&std::fs::read(&path).map_err(|_| Error::from(E_ACCESSDENIED))?)
                .map_err(|_| Error::from(E_INVALIDARG))?;
        config.validate().map_err(|_| Error::from(E_INVALIDARG))?;
        let open = |signal: Signal, access| -> Result<Handle> {
            let name: Vec<u16> = config
                .event_name(signal)
                .encode_utf16()
                .chain(Some(0))
                .collect();
            // SAFETY: The terminated name lives for this call; the controller owns the ACL.
            Ok(Handle(unsafe {
                OpenEventW(access, false, PCWSTR(name.as_ptr()))?
            }))
        };
        // SAFETY: Only query and wait rights are requested for the explicit controller PID.
        let controller = Handle(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                config.controller_pid,
            )?
        });
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: All output pointers are valid, and controller is a live process handle.
        unsafe {
            GetProcessTimes(
                controller.0,
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )?;
        }
        let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        // SAFETY: A zero-duration wait only queries the referenced process lifetime.
        if created != config.controller_created_100ns
            // SAFETY: The process handle remains owned throughout this zero-duration query.
            || unsafe { WaitForSingleObject(controller.0, 0) } != WAIT_TIMEOUT
        {
            return Err(E_ACCESSDENIED.into());
        }
        let result = Self {
            receipt: crate::provider_receipt::Writer::open(
                &directory.join(crate::provider_receipt::FILE_NAME),
                crate::provider_receipt::Binding {
                    run_id: config.run_id.clone(),
                    generation: config.generation,
                    target_session_id: config.target_session_id,
                    target_logon_time_100ns: config.target_logon_time_100ns,
                    target_authentication_id: config.target_authentication_id,
                    user_sid: config.user_sid.clone(),
                    controller_pid: config.controller_pid,
                    controller_created_100ns: config.controller_created_100ns,
                },
            )
            .map_err(io_error)?,
            connect: open(Signal::Connect, SYNCHRONIZATION_SYNCHRONIZE)?,
            revoke: open(Signal::Revoke, SYNCHRONIZATION_SYNCHRONIZE)?,
            ready: open(Signal::Ready, EVENT_MODIFY_STATE)?,
            display: open(Signal::DisplayReady, EVENT_MODIFY_STATE)?,
            done: open(Signal::Done, EVENT_MODIFY_STATE)?,
            failed: open(Signal::Failed, EVENT_MODIFY_STATE)?,
            input_activity: open(Signal::InputActivity, SYNCHRONIZATION_SYNCHRONIZE)?,
            controller,
            config,
        };
        Ok(Arc::new(result))
    }

    pub fn signal(&self, signal: Signal) -> Result<()> {
        let handle = match signal {
            Signal::Ready => &self.ready,
            Signal::DisplayReady => &self.display,
            Signal::Done => &self.done,
            Signal::Failed => &self.failed,
            Signal::Connect | Signal::Revoke | Signal::InputActivity => {
                return Err(E_ACCESSDENIED.into());
            }
        };
        // SAFETY: The selected event was opened with EVENT_MODIFY_STATE.
        unsafe { SetEvent(handle.0) }
    }

    /// Callback-safe authorization: no RDS call may reenter TermService here.
    pub fn require_callback_session(&self, session: u32) -> Result<()> {
        if session != self.config.target_session_id {
            return Err(E_ACCESSDENIED.into());
        }
        // SAFETY: These retained handles permit a local, nonblocking state check.
        unsafe {
            if WaitForSingleObject(self.revoke.0, 0) != WAIT_TIMEOUT
                || WaitForSingleObject(self.controller.0, 0) != WAIT_TIMEOUT
            {
                return Err(E_ABORT.into());
            }
        }
        Ok(())
    }

    /// Worker-only RDS query. Windows invokes provider callbacks under internal
    /// session locks; querying WTS from those callbacks can deadlock the service.
    pub fn validate_session(&self, session: u32) -> Result<()> {
        self.require_callback_session(session)?;
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        // SAFETY: Windows allocates the output buffer; it is freed after validation below.
        unsafe {
            WTSQuerySessionInformationW(None, session, WTSSessionInfo, &mut buffer, &mut bytes)?;
        }
        struct Allocation(PWSTR);
        impl Drop for Allocation {
            fn drop(&mut self) {
                // SAFETY: The WTS query allocated this pointer.
                unsafe {
                    WTSFreeMemory(self.0.0.cast());
                }
            }
        }
        let buffer = Allocation(buffer);
        if buffer.0.is_null() || (bytes as usize) < std::mem::size_of::<WTSINFOW>() {
            return Err(E_UNEXPECTED.into());
        }
        // SAFETY: The query returned at least one complete WTSINFOW.
        let info = unsafe { &*buffer.0.0.cast::<WTSINFOW>() };
        let wide = |s: &[u16]| {
            String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
        };
        if info.SessionId != session
            || info.LogonTime != self.config.target_logon_time_100ns
            || !wide(&info.UserName).eq_ignore_ascii_case(&self.config.user_name)
            || !wide(&info.Domain).eq_ignore_ascii_case(&self.config.domain)
        {
            return Err(E_ACCESSDENIED.into());
        }
        Ok(())
    }
}

pub(super) fn io_error(error: std::io::Error) -> Error {
    HRESULT::from_win32(
        error
            .raw_os_error()
            .map_or(ERROR_WRITE_FAULT.0, |e| e as u32),
    )
    .into()
}
