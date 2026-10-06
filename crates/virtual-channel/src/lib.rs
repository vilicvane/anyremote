//! Session-bound, cancellable message pipes used by an RDS protocol provider.
//! The provider opens the APP host's pipe and transfers the file handle to WTS.
use std::sync::Arc;
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{IO::*, Pipes::*, RemoteDesktop::*, Threading::*},
    },
    core::*,
};
pub const MAX_MESSAGE: usize = 256 * 1024;
struct Owned(HANDLE);
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
pub struct Stop(Owned);
impl Stop {
    pub fn wait_for_process(&self, process: HANDLE) {
        unsafe {
            let _ = WaitForMultipleObjects(&[self.0.0, process], false, INFINITE);
        }
        self.signal();
    }
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self(Owned(unsafe {
            CreateEventW(None, true, false, None)?
        }))))
    }
    pub fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0.0);
        }
    }
    pub fn is_set(&self) -> bool {
        unsafe { WaitForSingleObject(self.0.0, 0) == WAIT_OBJECT_0 }
    }
    pub fn wait(&self, milliseconds: u32) -> bool {
        unsafe { WaitForSingleObject(self.0.0, milliseconds) == WAIT_OBJECT_0 }
    }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn session_id() -> Result<u32> {
    let mut id = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut id)?;
    }
    Ok(id)
}
pub fn name(session: u32) -> String {
    format!(r"\\.\pipe\AnyRemote.WebAuthn.{session}")
}
struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}
fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
    }
    let result = unsafe { text.to_string() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
    }
    Ok(result?)
}
pub fn current_user_sid() -> Result<String> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    let token = Owned(token);
    let mut size = 0;
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
    }
    if size == 0 || size > 65536 {
        return Err(E_ACCESSDENIED.into());
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        sid_text((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}
#[derive(Clone)]
pub struct Pipe {
    handle: Arc<Owned>,
    stop: Arc<Stop>,
}
impl Pipe {
    /// Local, one-client privileged helper. The caller separately binds the
    /// kernel-reported peer PID to a held process handle before serving requests.
    pub fn create_scoped(
        path: &str,
        session: u32,
        user_sid: &str,
        stop: Arc<Stop>,
    ) -> Result<Self> {
        let caller = current_user_sid()?;
        if caller != user_sid && caller != "S-1-5-18" {
            return Err(E_ACCESSDENIED.into());
        }
        let mut parsed = PSID::default();
        let text = wide(user_sid);
        unsafe {
            ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut parsed)?;
        }
        let canonical = sid_text(parsed);
        unsafe {
            let _ = LocalFree(Some(HLOCAL(parsed.0)));
        }
        if canonical? != user_sid {
            return Err(E_INVALIDARG.into());
        }
        Self::create_with_security(
            path,
            session,
            true,
            stop,
            1,
            &format!("O:{caller}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)"),
        )
    }
    pub fn connect_scoped(path: &str, session: u32, owner: &str, stop: Arc<Stop>) -> Result<Self> {
        let handle = Owned(open_at(path, session, owner)?);
        unsafe {
            SetNamedPipeHandleState(handle.0, Some(&PIPE_READMODE_MESSAGE), None, None)?;
        }
        Ok(Self {
            handle: Arc::new(handle),
            stop,
        })
    }
    pub fn client_pid(&self) -> Result<u32> {
        let mut pid = 0;
        unsafe {
            GetNamedPipeClientProcessId(self.handle.0, &mut pid)?;
        }
        Ok(pid)
    }
    pub fn server_pid(&self) -> Result<u32> {
        let mut pid = 0;
        unsafe {
            GetNamedPipeServerProcessId(self.handle.0, &mut pid)?;
        }
        Ok(pid)
    }
    pub fn create(session: u32, first: bool, stop: Arc<Stop>) -> Result<Self> {
        Self::create_at(&name(session), session, first, stop)
    }
    fn create_at(path: &str, session: u32, first: bool, stop: Arc<Stop>) -> Result<Self> {
        let sid = current_user_sid()?;
        Self::create_with_security(
            path,
            session,
            first,
            stop,
            32,
            &format!("O:{sid}D:P(A;;GA;;;SY)(A;;GRGWRC;;;NS)(A;;GA;;;{sid})"),
        )
    }
    fn create_with_security(
        path: &str,
        session: u32,
        first: bool,
        stop: Arc<Stop>,
        instances: u32,
        sddl: &str,
    ) -> Result<Self> {
        if session != session_id()? {
            return Err(E_ACCESSDENIED.into());
        }
        // Network Service hosts the provider. Only it, SYSTEM, and this user
        // can open the endpoint; there is no network or cross-user access.
        let sddl = wide(sddl);
        let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut descriptor.0,
                None,
            )?;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        let path = wide(path);
        let mut flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                PCWSTR(path.as_ptr()),
                flags,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                instances,
                65536,
                65536,
                0,
                Some(&sa),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(Error::from_thread());
        }
        Ok(Self {
            handle: Arc::new(Owned(h)),
            stop,
        })
    }
    fn operation(&self, call: impl FnOnce(*mut OVERLAPPED) -> Result<()>) -> Result<usize> {
        self.operation_timeout(INFINITE, call)
    }
    fn operation_timeout(
        &self,
        timeout: u32,
        call: impl FnOnce(*mut OVERLAPPED) -> Result<()>,
    ) -> Result<usize> {
        if self.stop.is_set() {
            return Err(ERROR_OPERATION_ABORTED.into());
        }
        let event = Owned(unsafe { CreateEventW(None, true, false, None)? });
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        unsafe {
            match call(&mut ov) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(0),
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let wait = WaitForMultipleObjects(&[self.stop.0.0, event.0], false, timeout);
                    if wait.0 != WAIT_OBJECT_0.0 + 1 {
                        let _ = CancelIoEx(self.handle.0, Some(&ov));
                        let mut count = 0;
                        let _ = GetOverlappedResult(self.handle.0, &ov, &mut count, true);
                        return Err(if wait == WAIT_TIMEOUT {
                            ERROR_TIMEOUT
                        } else {
                            ERROR_OPERATION_ABORTED
                        }
                        .into());
                    }
                }
                Err(e) => return Err(e),
            }
            let mut count = 0;
            GetOverlappedResult(self.handle.0, &ov, &mut count, true)?;
            Ok(count as usize)
        }
    }
    pub fn accept(&self) -> Result<()> {
        self.operation(|ov| unsafe { ConnectNamedPipe(self.handle.0, Some(ov)) })
            .map(|_| ())
    }
    pub fn read_message(&self) -> Result<Vec<u8>> {
        self.read_message_timeout(INFINITE)
    }
    pub fn read_message_timeout(&self, timeout: u32) -> Result<Vec<u8>> {
        let mut bytes = vec![0; MAX_MESSAGE];
        let n = self.operation_timeout(timeout, |ov| unsafe {
            ReadFile(self.handle.0, Some(&mut bytes), None, Some(ov))
        })?;
        if n == 0 {
            return Err(ERROR_BROKEN_PIPE.into());
        }
        bytes.truncate(n);
        Ok(bytes)
    }
    pub fn write_message(&self, bytes: &[u8]) -> Result<()> {
        self.write_message_timeout(bytes, INFINITE)
    }
    pub fn write_message_timeout(&self, bytes: &[u8], timeout: u32) -> Result<()> {
        if bytes.is_empty() || bytes.len() > MAX_MESSAGE {
            return Err(E_INVALIDARG.into());
        }
        let n = self.operation_timeout(timeout, |ov| unsafe {
            WriteFile(self.handle.0, Some(bytes), None, Some(ov))
        })?;
        if n != bytes.len() {
            return Err(E_UNEXPECTED.into());
        }
        Ok(())
    }
}
/// The returned handle's ownership is transferred to WTS by CreateVirtualChannel.
/// Never connect to another session or a pipe owned by another principal.
pub fn open_for_wts(session: u32, user_sid: &str) -> Result<HANDLE> {
    open_at(&name(session), session, user_sid)
}
fn open_at(path: &str, session: u32, user_sid: &str) -> Result<HANDLE> {
    let path = wide(path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let h = loop {
        match unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0 | READ_CONTROL.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        } {
            Ok(h) => break Owned(h),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // Windows opens capability, cancellation and authentication
                // channels concurrently. Wait on pipe availability, never poll
                // or fail just because the listener is re-arming an instance.
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(ERROR_SEM_TIMEOUT.into());
                }
                unsafe {
                    WaitNamedPipeW(PCWSTR(path.as_ptr()), left.as_millis().max(1) as u32).ok()?;
                }
            }
            Err(e) => return Err(e),
        }
    };
    let mut actual = 0;
    unsafe {
        GetNamedPipeServerSessionId(h.0, &mut actual)?;
    }
    if actual != session {
        return Err(E_ACCESSDENIED.into());
    }
    let mut owner = PSID::default();
    let mut sd = Descriptor(PSECURITY_DESCRIPTOR::default());
    unsafe {
        GetSecurityInfo(
            h.0,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd.0),
        )
        .ok()?;
    }
    if sid_text(owner)? != user_sid {
        return Err(E_ACCESSDENIED.into());
    }
    let raw = h.0;
    std::mem::forget(h);
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn scoped_pipe_authenticates_kernel_pids_and_cancels_a_timed_out_read() {
        let session = session_id().unwrap();
        let owner = current_user_sid().unwrap();
        let pid = unsafe { GetCurrentProcessId() };
        let path = format!(r"\\.\pipe\AnyRemote.Input.Test.{pid}");
        let server = Pipe::create_scoped(&path, session, &owner, Stop::new().unwrap()).unwrap();
        assert!(Pipe::create_scoped(&path, session, &owner, Stop::new().unwrap()).is_err());
        let client = Pipe::connect_scoped(&path, session, &owner, Stop::new().unwrap()).unwrap();
        server.accept().unwrap();
        assert_eq!(server.client_pid().unwrap(), pid);
        assert_eq!(client.server_pid().unwrap(), pid);
        assert_eq!(
            client.read_message_timeout(5).unwrap_err().code(),
            ERROR_TIMEOUT.to_hresult()
        );
        // The overlapped read was cancelled and drained, so it cannot consume a
        // later reply or write through the already-freed receive buffer.
        server.write_message(b"after cancellation").unwrap();
        assert_eq!(
            client.read_message_timeout(1000).unwrap(),
            b"after cancellation"
        );
        drop(client);
        assert_eq!(
            server.read_message().unwrap_err().code(),
            ERROR_BROKEN_PIPE.to_hresult()
        );
    }

    #[test]
    fn concurrent_channels_messages_identity_and_pending_read_cancellation() {
        let sid = session_id().unwrap();
        let owner = current_user_sid().unwrap();
        let path = format!(r"\\.\pipe\AnyRemote.WebAuthn.Test.{}", unsafe {
            GetCurrentProcessId()
        });
        let stop = Stop::new().unwrap();
        let watchdog_stop = stop.clone();
        let watchdog = thread::spawn(move || {
            if !watchdog_stop.wait(10000) {
                watchdog_stop.signal();
            }
        });
        let first = Pipe::create_at(&path, sid, true, stop.clone()).unwrap();
        assert!(Pipe::create_at(&path, sid, true, stop.clone()).is_err());
        // A caller in another session, or with another owner, cannot hijack it.
        assert!(open_at(&path, sid.wrapping_add(1), &owner).is_err());
        drop(first);
        let first = Pipe::create_at(&path, sid, true, stop.clone()).unwrap();
        assert!(open_at(&path, sid, "S-1-5-18-invalid").is_err());
        drop(first);
        let first = Pipe::create_at(&path, sid, true, stop.clone()).unwrap();
        let client = Pipe {
            handle: Arc::new(Owned(open_at(&path, sid, &owner).unwrap())),
            stop: stop.clone(),
        };
        unsafe {
            SetNamedPipeHandleState(client.handle.0, Some(&PIPE_READMODE_MESSAGE), None, None)
                .unwrap();
        }
        first.accept().unwrap();
        // This open must wait for the next server instance, not return PIPE_BUSY.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let next_path = path.clone();
        let next_owner = owner.clone();
        let next_open = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            open_at(&next_path, sid, &next_owner).map(|h| Owned(h))
        });
        ready_rx.recv().unwrap();
        let second = Pipe::create_at(&path, sid, false, stop.clone()).unwrap();
        let second_client = next_open.join().unwrap().unwrap();
        second.accept().unwrap();
        let server = first.clone();
        let exchange = thread::spawn(move || {
            let large = server.read_message().unwrap();
            assert_eq!(large, vec![0xa5; 90000]);
            server.write_message(b"reply").unwrap();
            assert_eq!(
                server.read_message().unwrap_err().code(),
                ERROR_OPERATION_ABORTED.to_hresult()
            );
        });
        client.write_message(&vec![0xa5; 90000]).unwrap();
        assert_eq!(client.read_message().unwrap(), b"reply");
        stop.signal();
        exchange.join().unwrap();
        watchdog.join().unwrap();
        drop((first, client, second, second_client));
        // WTS/client handles and all server clones release the pipe name.
        assert!(Pipe::create_at(&path, sid, true, Stop::new().unwrap()).is_ok());
    }
}
