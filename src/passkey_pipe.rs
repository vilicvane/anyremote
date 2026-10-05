//! Local, session-scoped native-messaging pipe. Pending overlapped operations are
//! cancelled and drained before their buffers or OVERLAPPED storage are dropped.
#![allow(dead_code)]
use crate::audio_capture::Event;
use anyhow::{Result, ensure};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Pipes::*, RemoteDesktop::ProcessIdToSessionId, Threading::*},
    },
    core::PCWSTR,
};
pub fn name() -> Result<String> {
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
    }
    Ok(format!(r"\\.\pipe\AnyRemote.Passkey.{session}"))
}
struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
#[derive(Clone)]
pub struct Pipe {
    handle: Arc<Handle>,
    stop: Arc<Event>,
}
impl Pipe {
    pub fn create(stop: Arc<Event>) -> Result<Self> {
        Self::create_at(&name()?, stop)
    }
    fn create_at(name: &str, stop: Arc<Event>) -> Result<Self> {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                None,
            )
        };
        ensure!(
            handle != INVALID_HANDLE_VALUE,
            "Cannot create Passkey pipe: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            handle: Arc::new(Handle(handle)),
            stop,
        })
    }
    pub fn open(stop: Arc<Event>) -> Result<Self> {
        Self::open_at(&name()?, stop)
    }
    fn open_at(name: &str, stop: Arc<Event>) -> Result<Self> {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // A synchronous duplex handle serializes a blocked read with a write
        // from another thread. Both peers must use overlapped I/O.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )?
        };
        Ok(Self {
            handle: Arc::new(Handle(handle)),
            stop,
        })
    }
    fn operation(
        &self,
        call: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        unsafe {
            if WaitForSingleObject(self.stop.handle(), 0) == WAIT_OBJECT_0 {
                return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
            }
            let event = Event::new().map_err(io::Error::other)?;
            let mut ov = OVERLAPPED {
                hEvent: event.handle(),
                ..Default::default()
            };
            match call(&mut ov) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let wait = WaitForMultipleObjects(
                        &[self.stop.handle(), event.handle()],
                        false,
                        INFINITE,
                    );
                    if wait.0 != WAIT_OBJECT_0.0 + 1 {
                        let _ = CancelIoEx(self.handle.0, Some(&ov));
                        let mut ignored = 0;
                        let _ = GetOverlappedResult(self.handle.0, &ov, &mut ignored, true);
                        return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
                    }
                }
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(0),
                Err(e) => return Err(io::Error::other(e)),
            }
            let mut bytes = 0;
            GetOverlappedResult(self.handle.0, &ov, &mut bytes, true).map_err(io::Error::other)?;
            Ok(bytes as usize)
        }
    }
    pub fn accept(&self) -> io::Result<()> {
        self.operation(|ov| unsafe { ConnectNamedPipe(self.handle.0, Some(ov)) })
            .map(|_| ())
    }
}
impl Read for Pipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.operation(|ov| unsafe { ReadFile(self.handle.0, Some(bytes), None, Some(ov)) })
    }
}
impl Write for Pipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.operation(|ov| unsafe { WriteFile(self.handle.0, Some(bytes), None, Some(ov)) })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};
    #[test]
    fn duplex_requests_progress_with_a_response_read_pending_and_stop_drains_io() {
        let stop = Arc::new(Event::manual().unwrap());
        let name = format!(r"\\.\pipe\AnyRemote.Passkey.Test.{}", std::process::id());
        let mut server = Pipe::create_at(&name, stop.clone()).unwrap();
        let mut client = Pipe::open_at(&name, stop.clone()).unwrap();
        server.accept().unwrap();
        let mut request_writer = client.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let response = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let mut byte = [0];
            let r = client.read_exact(&mut byte);
            let _ = done_tx.send((r.is_ok(), byte));
            // This read must be cancelled by the stop event, even when idle.
            client.read_exact(&mut byte).is_err()
        });
        ready_rx.recv().unwrap();
        let request = thread::spawn(move || {
            request_writer.write_all(&[41])?;
            let mut byte = [0];
            server.read_exact(&mut byte)?;
            server.write_all(&[byte[0] + 1])
        });
        let received = done_rx.recv_timeout(Duration::from_secs(2));
        stop.signal();
        let sent = request.join().unwrap();
        let drained = response.join().unwrap();
        assert_eq!(received.unwrap(), (true, [42]));
        assert!(sent.is_ok());
        assert!(drained);
    }
}
