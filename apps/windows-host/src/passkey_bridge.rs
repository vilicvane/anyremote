//! Session-bound dynamic `WebAuthN_Channel` named-pipe listener and QUIC relay.
//!
//! Each accepted WTS dynamic virtual channel instance maps 1:1 to a
//! server-initiated `anyremote_session::passkey::Stream` (`ARPK`) directed to
//! the currently authorized controller connection.

use crate::runtime::{Bridge, Message};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::passkey::{Connection, MAX_CONCURRENT_CHANNELS, MAX_PACKET_BYTES, Stream};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use tokio::sync::{oneshot, watch};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
            ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE,
            HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
            WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_MESSAGE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                CreateEventW, GetCurrentProcess, GetCurrentProcessId, INFINITE, OpenProcessToken,
                SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

const WTS_FRAGMENT_BYTES: usize = 1600;
const CHANNEL_FLAG_FIRST: u32 = 1;
const CHANNEL_FLAG_LAST: u32 = 2;
const DENIED_HRESULT_WIRE: [u8; 4] = 0x8007_0005u32.to_le_bytes();

#[derive(Clone, Debug)]
pub(crate) struct PipeEndpoint {
    pub(crate) session_id: u32,
    pub(crate) user_sid: String,
    pub(crate) pipe_path: String,
}

struct OwnedHandle(HANDLE);
// SAFETY: Win32 kernel event/pipe handles are synchronized by the OS across threads.
unsafe impl Send for OwnedHandle {}
// SAFETY: No thread-affine Win32 handle type is wrapped in OwnedHandle.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: owned kernel handle closed once on drop.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: frees security descriptor allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

struct StopEvent {
    event: OwnedHandle,
    async_tx: watch::Sender<bool>,
}

impl StopEvent {
    fn new() -> Result<Arc<Self>> {
        // SAFETY: creates an unnamed manual-reset event owned by StopEvent.
        let handle = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Arc::new(Self {
            event: OwnedHandle(handle),
            async_tx: watch::channel(false).0,
        }))
    }

    fn signal(&self) {
        let _ = self.async_tx.send_replace(true);
        // SAFETY: signals the live manual-reset stop event.
        unsafe {
            let _ = SetEvent(self.event.0);
        }
    }

    fn is_set(&self) -> bool {
        // SAFETY: zero-timeout query on the retained manual-reset stop event.
        unsafe { WaitForSingleObject(self.event.0, 0) == WAIT_OBJECT_0 }
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.async_tx.subscribe()
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn current_session_id() -> Result<u32> {
    let mut id = 0u32;
    // SAFETY: queries the Windows session ID of the current process.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut id)?;
    }
    Ok(id)
}

fn current_user_sid() -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: opens read-only query handle to current process token.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    let token = OwnedHandle(token);
    let mut size = 0u32;
    // SAFETY: probes required buffer size for TokenUser.
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
    }
    ensure!(size > 0 && size <= 65_536, "unexpected TokenUser size");
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: buffer is aligned and sized for TOKEN_USER; ConvertSidToStringSidW buffer is LocalFree'd.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut text)?;
        let parsed = text.to_string();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(parsed?)
    }
}

#[derive(Clone)]
struct Pipe {
    handle: Arc<OwnedHandle>,
    stop: Arc<StopEvent>,
}

impl Pipe {
    fn create(
        path: &str,
        expected_session: u32,
        expected_sid: &str,
        first: bool,
        stop: Arc<StopEvent>,
    ) -> Result<Self> {
        ensure!(
            current_session_id()? == expected_session,
            "passkey pipe session mismatch"
        );
        let caller_sid = current_user_sid()?;
        ensure!(caller_sid == expected_sid, "passkey pipe user SID mismatch");
        // Allow only SYSTEM, NetworkService (TermService), and the authorized session user.
        let sddl = wide(&format!(
            "O:{caller_sid}D:P(A;;GA;;;SY)(A;;GRGWRC;;;NS)(A;;GA;;;{caller_sid})"
        ));
        let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
        // SAFETY: sddl is NUL-terminated; descriptor frees the returned allocation on drop.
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
        let wide_path = wide(path);
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: wide_path and sa remain valid across CreateNamedPipeW.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_path.as_ptr()),
                open_mode,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                32,
                MAX_PACKET_BYTES as u32,
                MAX_PACKET_BYTES as u32,
                0,
                Some(&sa),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(Self {
            handle: Arc::new(OwnedHandle(handle)),
            stop,
        })
    }

    fn operation(
        &self,
        call: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> windows::core::Result<usize> {
        if self.stop.is_set() {
            return Err(ERROR_OPERATION_ABORTED.into());
        }
        // SAFETY: unnamed manual-reset event exclusively owned for this single overlapped I/O.
        let io_event = OwnedHandle(unsafe { CreateEventW(None, true, false, None)? });
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        // SAFETY: overlapped and caller buffers stay pinned on this stack frame until
        // GetOverlappedResult drains completion (including after CancelIoEx).
        unsafe {
            match call(&mut overlapped) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(0),
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let wait =
                        WaitForMultipleObjects(&[self.stop.event.0, io_event.0], false, INFINITE);
                    if wait.0 != WAIT_OBJECT_0.0 + 1 {
                        let _ = CancelIoEx(self.handle.0, Some(&overlapped));
                        let mut drained = 0u32;
                        let _ = GetOverlappedResult(self.handle.0, &overlapped, &mut drained, true);
                        return Err(ERROR_OPERATION_ABORTED.into());
                    }
                }
                Err(e) => return Err(e),
            }
            let mut transferred = 0u32;
            GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, true)?;
            Ok(transferred as usize)
        }
    }

    fn accept(&self) -> windows::core::Result<()> {
        // SAFETY: overlapped ConnectNamedPipe on owned server pipe handle.
        self.operation(|ov| unsafe { ConnectNamedPipe(self.handle.0, Some(ov)) })
            .map(|_| ())
    }

    fn read_message(&self) -> windows::core::Result<Vec<u8>> {
        let mut buf = vec![0u8; MAX_PACKET_BYTES];
        // SAFETY: buf outlives operation() and is drained before returning on cancellation.
        let count = self
            .operation(|ov| unsafe { ReadFile(self.handle.0, Some(&mut buf), None, Some(ov)) })?;
        if count == 0 {
            return Err(ERROR_BROKEN_PIPE.into());
        }
        buf.truncate(count);
        Ok(buf)
    }

    fn write_message(&self, bytes: &[u8]) -> windows::core::Result<()> {
        // SAFETY: bytes slice outlives operation() and is drained before returning.
        let written =
            self.operation(|ov| unsafe { WriteFile(self.handle.0, Some(bytes), None, Some(ov)) })?;
        if written != bytes.len() {
            return Err(ERROR_BROKEN_PIPE.into());
        }
        Ok(())
    }
}

fn encode_wts_fragments(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_PACKET_BYTES,
        "invalid WTS virtual channel response size"
    );
    let total_len = (bytes.len() as u32).to_le_bytes();
    let count = bytes.len().div_ceil(WTS_FRAGMENT_BYTES);
    let mut fragments = Vec::with_capacity(count);
    for (index, chunk) in bytes.chunks(WTS_FRAGMENT_BYTES).enumerate() {
        let mut flags = 0u32;
        if index == 0 {
            flags |= CHANNEL_FLAG_FIRST;
        }
        if index + 1 == count {
            flags |= CHANNEL_FLAG_LAST;
        }
        let mut pdu = Vec::with_capacity(8 + chunk.len());
        pdu.extend_from_slice(&total_len);
        pdu.extend_from_slice(&flags.to_le_bytes());
        pdu.extend_from_slice(chunk);
        fragments.push(pdu);
    }
    Ok(fragments)
}

fn write_wts_response(pipe: &Pipe, bytes: &[u8]) -> Result<()> {
    for pdu in encode_wts_fragments(bytes)? {
        pipe.write_message(&pdu)
            .context("write WTS virtual channel fragment")?;
    }
    Ok(())
}

async fn resolve_authorized_connection(
    bridge: &Bridge,
    connections: &Mutex<HashMap<u64, Connection>>,
) -> Option<(u64, Connection)> {
    let (reply, rx) = oneshot::channel();
    bridge
        .send(Message::AuthorizePasskey { reply })
        .await
        .ok()?;
    let conn_id = rx.await.ok()??;
    let conn = connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&conn_id)
        .cloned()?;
    Some((conn_id, conn))
}

fn serve_wts_channel(
    pipe: Pipe,
    bridge: Bridge,
    connections: Arc<Mutex<HashMap<u64, Connection>>>,
    tokio_handle: tokio::runtime::Handle,
    stop: Arc<StopEvent>,
) {
    crate::diagnostic!("WebAuthn channel accepted");
    let mut bound: Option<(u64, Stream)> = None;
    while !stop.is_set() {
        let Ok(request_bytes) = pipe.read_message() else {
            break;
        };
        let authorized =
            tokio_handle.block_on(resolve_authorized_connection(&bridge, &connections));
        let Some((conn_id, quic_conn)) = authorized else {
            crate::diagnostic!(
                "WebAuthn request denied (no authorized connection, bytes={})",
                request_bytes.len()
            );
            bound = None;
            if write_wts_response(&pipe, &DENIED_HRESULT_WIRE).is_err() {
                break;
            }
            continue;
        };

        if bound
            .as_ref()
            .is_some_and(|(prev_id, _)| *prev_id != conn_id)
        {
            bound = None;
        }
        if bound.is_none() {
            match tokio_handle.block_on(Stream::open(&quic_conn)) {
                Ok(stream) => bound = Some((conn_id, stream)),
                Err(error) => {
                    crate::diagnostic!("WebAuthn open ARPK stream failed: {error:#}");
                    if write_wts_response(&pipe, &DENIED_HRESULT_WIRE).is_err() {
                        break;
                    }
                    continue;
                }
            }
        }

        let (_, stream) = bound.as_mut().expect("passkey stream initialized");
        let mut stop_rx = stop.subscribe();
        let relayed = tokio_handle.block_on(async {
            stream.write_packet(&request_bytes).await?;
            tokio::select! {
                biased;
                _ = stop_rx.wait_for(|stopped| *stopped) => bail!("passkey listener stopping"),
                reply = stream.read_packet() => reply,
            }
        });

        match relayed {
            Ok(Some(reply_bytes)) => {
                crate::diagnostic!(
                    "WebAuthn relayed conn={} req_bytes={} reply_bytes={}",
                    conn_id,
                    request_bytes.len(),
                    reply_bytes.len()
                );
                if write_wts_response(&pipe, &reply_bytes).is_err() {
                    break;
                }
            }
            Ok(None) | Err(_) => {
                crate::diagnostic!(
                    "WebAuthn relay ended/failed conn={} req_bytes={}",
                    conn_id,
                    request_bytes.len()
                );
                let _ = write_wts_response(&pipe, &DENIED_HRESULT_WIRE);
                break;
            }
        }
    }

    if let Some((_, mut stream)) = bound {
        let _ = stream.finish();
    }
}

pub(crate) struct Listener {
    stop: Arc<StopEvent>,
    worker: Option<JoinHandle<()>>,
}

impl Listener {
    pub(crate) fn start(
        endpoint: PipeEndpoint,
        bridge: Bridge,
        connections: Arc<Mutex<HashMap<u64, Connection>>>,
        tokio_handle: tokio::runtime::Handle,
    ) -> Result<Self> {
        let stop = StopEvent::new()?;
        let first = Pipe::create(
            &endpoint.pipe_path,
            endpoint.session_id,
            &endpoint.user_sid,
            true,
            Arc::clone(&stop),
        )
        .with_context(|| format!("create WebAuthn pipe {}", endpoint.pipe_path))?;

        let listener_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("passkey-wts-listener".into())
            .spawn(move || {
                let mut channels: Vec<JoinHandle<()>> = Vec::new();
                let mut next = first;
                while !listener_stop.is_set() {
                    let accepted = next.accept();
                    if listener_stop.is_set() {
                        break;
                    }
                    let current = next;
                    next = match Pipe::create(
                        &endpoint.pipe_path,
                        endpoint.session_id,
                        &endpoint.user_sid,
                        false,
                        Arc::clone(&listener_stop),
                    ) {
                        Ok(pipe) => pipe,
                        Err(error) => {
                            crate::diagnostic!("re-arm WebAuthn pipe failed: {error:#}");
                            break;
                        }
                    };
                    if let Err(error) = accepted {
                        if [ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, ERROR_BROKEN_PIPE]
                            .iter()
                            .any(|code| error.code() == code.to_hresult())
                        {
                            continue;
                        }
                        if !listener_stop.is_set() {
                            crate::diagnostic!("WebAuthn pipe accept stopped: {error:#}");
                        }
                        break;
                    }
                    channels.retain(|handle| !handle.is_finished());
                    if channels.len() >= MAX_CONCURRENT_CHANNELS {
                        drop(current);
                        continue;
                    }
                    let ch_bridge = bridge.clone();
                    let ch_conns = Arc::clone(&connections);
                    let ch_tokio = tokio_handle.clone();
                    let ch_stop = Arc::clone(&listener_stop);
                    if let Ok(handle) = thread::Builder::new()
                        .name("passkey-wts-channel".into())
                        .spawn(move || {
                            serve_wts_channel(current, ch_bridge, ch_conns, ch_tokio, ch_stop);
                        })
                    {
                        channels.push(handle);
                    }
                }
                listener_stop.signal();
                for handle in channels {
                    let _ = handle.join();
                }
            })?;

        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wts_response_fragments_carry_total_length_and_first_last_flags() {
        let small = encode_wts_fragments(&[1, 2, 3, 4]).unwrap();
        assert_eq!(small.len(), 1);
        assert_eq!(&small[0][..4], &4u32.to_le_bytes());
        assert_eq!(
            &small[0][4..8],
            &(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST).to_le_bytes()
        );
        assert_eq!(&small[0][8..], &[1, 2, 3, 4]);

        let payload = vec![0x5A; 3500];
        let fragments = encode_wts_fragments(&payload).unwrap();
        assert_eq!(fragments.len(), 3);
        assert_eq!(&fragments[0][..4], &3500u32.to_le_bytes());
        assert_eq!(&fragments[0][4..8], &CHANNEL_FLAG_FIRST.to_le_bytes());
        assert_eq!(fragments[0].len(), 8 + 1600);

        assert_eq!(&fragments[1][..4], &3500u32.to_le_bytes());
        assert_eq!(&fragments[1][4..8], &0u32.to_le_bytes());
        assert_eq!(fragments[1].len(), 8 + 1600);

        assert_eq!(&fragments[2][..4], &3500u32.to_le_bytes());
        assert_eq!(&fragments[2][4..8], &CHANNEL_FLAG_LAST.to_le_bytes());
        assert_eq!(fragments[2].len(), 8 + 300);

        assert!(encode_wts_fragments(&[]).is_err());
        assert!(encode_wts_fragments(&vec![0; MAX_PACKET_BYTES + 1]).is_err());
    }

    #[test]
    fn session_scoped_pipe_enforces_identity_and_cancels_pending_accept_cleanly() {
        let sid = current_session_id().unwrap();
        let owner = current_user_sid().unwrap();
        let path = format!(
            r"\\.\pipe\AnyRemote.WebAuthn.UnitTest.{}",
            std::process::id()
        );
        let stop = StopEvent::new().unwrap();

        assert!(Pipe::create(&path, sid.wrapping_add(1), &owner, true, Arc::clone(&stop)).is_err());
        assert!(Pipe::create(&path, sid, "S-1-5-18-wrong", true, Arc::clone(&stop)).is_err());

        let pipe = Pipe::create(&path, sid, &owner, true, Arc::clone(&stop)).unwrap();
        assert!(Pipe::create(&path, sid, &owner, true, Arc::clone(&stop)).is_err());

        let waiter = thread::spawn(move || pipe.accept());
        thread::sleep(std::time::Duration::from_millis(20));
        stop.signal();
        let err = waiter.join().unwrap().unwrap_err();
        assert_eq!(err.code(), ERROR_OPERATION_ABORTED.to_hresult());
    }
}
