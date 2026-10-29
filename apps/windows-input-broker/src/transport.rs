//! Authenticated local broker pipe, irreversible run events and bounded framing.
//!
//! Pipe I/O belongs to Tokio tasks, never to a native input actor. Dropping a
//! read/write future does not make an operation safe to replay: after any write
//! attempt its outcome is uncertain until the native controller reports it.
use crate::{
    broker_peer::{self, Descriptor, LinkedLogin, Peer},
    broker_protocol::MAX_FRAME_BYTES,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fmt,
    io::{self, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf},
    net::windows::named_pipe::{NamedPipeClient, NamedPipeServer},
};
use windows::{
    Win32::{
        Foundation::*,
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SE_KERNEL_OBJECT,
            },
            *,
        },
        Storage::FileSystem::*,
        System::{Pipes::*, Threading::*},
    },
    core::{PCWSTR, PWSTR},
};

// Read/write data and attributes, READ_CONTROL and SYNCHRONIZE. Deliberately
// excludes bit 0x4 (FILE_CREATE_PIPE_INSTANCE), which FILE_GENERIC_WRITE includes.
const CLIENT_ACCESS: u32 = 0x0012_0183;

fn validate_nonce(nonce: &str) -> Result<()> {
    ensure!(
        nonce.len() == 64
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "broker nonce must encode 32 random bytes as lowercase hexadecimal"
    );
    Ok(())
}

pub fn pipe_name(nonce: &str) -> Result<String> {
    purpose_pipe_name(nonce, PipePurpose::Owner)
}

/// Closed internal roles; a bootstrap frame can never reach the owner endpoint.
#[derive(Clone, Copy, Debug)]
pub enum PipePurpose {
    Bootstrap,
    Owner,
}

fn purpose_pipe_name(nonce: &str, purpose: PipePurpose) -> Result<String> {
    validate_nonce(nonce)?;
    let prefix = match purpose {
        PipePurpose::Bootstrap => "AnyRemote.InputBootstrap",
        PipePurpose::Owner => "AnyRemote.InputBroker",
    };
    Ok(format!(r"\\.\pipe\{prefix}.{nonce}"))
}

/// Both objects are created by the Medium host before requesting elevation.
#[derive(Clone, Copy, Debug)]
pub enum EventKind {
    BootstrapReady,
    Ready,
    Revoke,
}

fn event_name(nonce: &str, kind: EventKind) -> Result<String> {
    validate_nonce(nonce)?;
    let suffix = match kind {
        EventKind::BootstrapReady => "BootstrapReady",
        EventKind::Ready => "Ready",
        EventKind::Revoke => "Revoke",
    };
    Ok(format!(r"Local\AnyRemote.InputBroker.{nonce}.{suffix}"))
}

fn validate_logon_sid(sid: &str) -> Result<()> {
    let parts: Vec<_> = sid.split('-').collect();
    ensure!(
        parts.len() == 6
            && parts[..4] == ["S", "1", "5", "5"]
            && parts[4..].iter().all(|part| !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && part.parse::<u32>().is_ok()),
        "pipe ACL requires an exact native logon SID"
    );
    Ok(())
}

fn descriptor(sddl: &str) -> Result<Descriptor> {
    let text = broker_peer::wide(sddl)?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Terminated SDDL remains valid; Windows allocates the returned descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            1,
            &mut descriptor,
            None,
        )?;
    }
    Ok(Descriptor(descriptor))
}

fn attributes(descriptor: &Descriptor) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    }
}

/// Clone shares a retained event handle. Signaling is irreversible for this run;
/// this module deliberately exposes no reset method.
#[derive(Clone)]
pub struct Event(Arc<OwnedHandle>);

impl Event {
    pub fn create(nonce: &str, kind: EventKind, medium_logon_sid: &str) -> Result<Self> {
        validate_logon_sid(medium_logon_sid)?;
        let name = broker_peer::wide(event_name(nonce, kind)?)?;
        // Owner Rights prevents another logon of the same user from obtaining
        // implicit WRITE_DAC merely because the Medium creator owns the event.
        let descriptor = descriptor(&format!(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100002;;;{medium_logon_sid})(A;;RC;;;OW)S:(ML;;NW;;;ME)"
        ))?;
        let attrs = attributes(&descriptor);
        // SAFETY: Creation arguments remain live; requesting only signal/wait
        // rights also works with the deliberately narrow creator DACL.
        let handle = unsafe {
            SetLastError(WIN32_ERROR(0));
            CreateEventExW(
                Some(&attrs),
                PCWSTR(name.as_ptr()),
                CREATE_EVENT_MANUAL_RESET,
                (EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0,
            )?
        };
        // SAFETY: Read the creation status before another Win32 call; success
        // transfers exactly one owned event handle even for an existing name.
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: Successful event creation transferred one owned handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        ensure!(!existing, "broker event name was already present");
        Ok(Self(Arc::new(owned)))
    }

    pub fn open(nonce: &str, kind: EventKind) -> Result<Self> {
        let name = broker_peer::wide(event_name(nonce, kind)?)?;
        let access = match kind {
            EventKind::BootstrapReady | EventKind::Ready => {
                EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE
            }
            EventKind::Revoke => SYNCHRONIZATION_SYNCHRONIZE,
        };
        // SAFETY: Opens only the nonce-bound event created before local elevation.
        let handle = unsafe { OpenEventW(access, false, PCWSTR(name.as_ptr()))? };
        // SAFETY: OpenEvent transfers the returned handle exactly once.
        Ok(Self(Arc::new(unsafe {
            OwnedHandle::from_raw_handle(handle.0)
        })))
    }

    pub fn handle(&self) -> HANDLE {
        broker_peer::raw(&self.0)
    }

    pub fn signal(&self) -> Result<()> {
        // SAFETY: The event is retained; Windows enforces EVENT_MODIFY_STATE.
        unsafe {
            SetEvent(self.handle())?;
        }
        Ok(())
    }

    pub fn is_signaled(&self) -> Result<bool> {
        // SAFETY: Nonblocking observation borrows the retained waitable handle.
        match unsafe { WaitForSingleObject(self.handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(windows::core::Error::from_thread().into()),
        }
    }

    /// Bounded startup wait on a dedicated waiter, not a poll loop or actor wait.
    pub async fn wait(&self, timeout: Duration) -> Result<()> {
        ensure!(
            broker_peer::wait_handle(self.0.clone(), Some(timeout)).await?,
            "broker readiness deadline elapsed"
        );
        Ok(())
    }
}

/// Exactly one High-created instance. A wrong client consumes and faults the
/// endpoint rather than causing an unauthenticated reconnect loop.
pub struct Server(NamedPipeServer);

impl Server {
    /// Diagnostic snapshot of this already-owned kernel pipe. It neither opens
    /// another instance nor grants an input operation or extra peer authority.
    pub fn security_descriptor(&self) -> Result<String> {
        let fields = OWNER_SECURITY_INFORMATION
            | GROUP_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION
            | LABEL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The live duplex server handle includes READ_CONTROL. Querying
        // the mandatory label needs READ_CONTROL, not ACCESS_SYSTEM_SECURITY;
        // auditing SACLs and security privilege are intentionally not requested.
        unsafe {
            GetSecurityInfo(
                HANDLE(self.0.as_raw_handle()),
                SE_KERNEL_OBJECT,
                fields,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
            .ok()?;
        }
        let descriptor = Descriptor(descriptor);
        let mut text = PWSTR::null();
        // SAFETY: Convert exactly the queried fields. SACL_SECURITY_INFORMATION
        // selects audit ACEs and filters out the separately selected label.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                1,
                fields,
                &mut text,
                None,
            )?;
        }
        // SAFETY: Conversion returned terminated LocalAlloc UTF-16 storage.
        let result = unsafe { text.to_string() };
        // SAFETY: Free the one conversion allocation after copying the string.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        }
        Ok(result?)
    }

    pub fn create(nonce: &str, login: &LinkedLogin) -> Result<Self> {
        Self::create_for(nonce, PipePurpose::Owner, login)
    }

    pub fn create_for(nonce: &str, purpose: PipePurpose, login: &LinkedLogin) -> Result<Self> {
        validate_logon_sid(&login.logon_sid)?;
        let name = broker_peer::wide(purpose_pipe_name(nonce, purpose)?)?;
        let descriptor = descriptor(&format!(
            "O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{CLIENT_ACCESS:08x};;;{})S:(ML;;NW;;;ME)",
            login.logon_sid
        ))?;
        let attrs = attributes(&descriptor);
        // SAFETY: This is a local, first-instance-only, overlapped byte pipe;
        // descriptor and name remain valid until creation returns.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                MAX_FRAME_BYTES as u32 + 4,
                MAX_FRAME_BYTES as u32 + 4,
                0,
                Some(&attrs),
            )
        };
        ensure!(
            !handle.is_invalid(),
            "create exclusive broker pipe: {}",
            windows::core::Error::from_thread()
        );
        // SAFETY: Tokio takes this newly created overlapped pipe handle even if
        // I/O registration fails; there is exactly one owner after this call.
        Ok(Self(unsafe { NamedPipeServer::from_raw_handle(handle.0)? }))
    }

    pub async fn accept(self, expected_host: &Arc<Peer>, timeout: Duration) -> Result<Connection> {
        tokio::time::timeout(timeout, self.0.connect())
            .await
            .context("broker accept deadline elapsed")??;
        let mut pid = 0;
        // SAFETY: The retained connected pipe is a server endpoint.
        unsafe {
            GetNamedPipeClientProcessId(HANDLE(self.0.as_raw_handle()), &mut pid)?;
        }
        ensure!(
            pid == expected_host.identity().pid && expected_host.is_alive()?,
            "foreign/expired broker pipe client"
        );
        Ok(Connection {
            stream: Pipe::Server(self.0),
            _peer: expected_host.clone(),
        })
    }
}

pub struct Client;
impl Client {
    /// Called once after Ready. No retry polling and no adoption of another server.
    pub async fn connect(nonce: &str, expected_broker: &Arc<Peer>) -> Result<Connection> {
        Self::connect_for(nonce, PipePurpose::Owner, expected_broker).await
    }

    pub async fn connect_for(
        nonce: &str,
        purpose: PipePurpose,
        expected_broker: &Arc<Peer>,
    ) -> Result<Connection> {
        let name = broker_peer::wide(purpose_pipe_name(nonce, purpose)?)?;
        ensure!(
            expected_broker.is_alive()?,
            "broker exited before pipe open"
        );
        // SAFETY: Opening an already-created local endpoint does not wait for a
        // server. Identification-only SQOS prevents peer impersonation authority.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                CLIENT_ACCESS,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )?
        };
        // SAFETY: Tokio becomes the sole owner of this overlapped client handle.
        let client = unsafe { NamedPipeClient::from_raw_handle(handle.0)? };
        let mut pid = 0;
        // SAFETY: The connected client pipe is retained for the kernel query.
        unsafe {
            GetNamedPipeServerProcessId(HANDLE(client.as_raw_handle()), &mut pid)?;
        }
        ensure!(
            pid == expected_broker.identity().pid && expected_broker.is_alive()?,
            "foreign/expired broker pipe server"
        );
        Ok(Connection {
            stream: Pipe::Client(client),
            _peer: expected_broker.clone(),
        })
    }
}

enum Pipe {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

/// One authenticated pipe; split halves share its lifetime. Dropping both closes
/// IPC and asks the surviving helper to revoke and drain native ownership.
pub struct Connection {
    stream: Pipe,
    _peer: Arc<Peer>,
}
impl Connection {
    pub fn into_split(self) -> (ReadHalf<Self>, WriteHalf<Self>) {
        tokio::io::split(self)
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Pipe::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Pipe::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().stream {
            Pipe::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Pipe::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Pipe::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Pipe::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Pipe::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Pipe::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// `None` means an idle connection remains event-driven without a heartbeat.
pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    timeout: Option<Duration>,
) -> Result<T> {
    let read = async {
        let size = reader.read_u32_le().await? as usize;
        ensure!(
            size > 0 && size <= MAX_FRAME_BYTES,
            "invalid broker frame length"
        );
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes).await?;
        Ok(serde_json::from_slice(&bytes)?)
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, read)
            .await
            .context("broker frame deadline elapsed")?,
        None => read.await,
    }
}

/// After actual B exit, any remaining byte is an extra/out-of-order startup
/// record, including a truncated one. EOF alone never establishes adoption.
pub async fn require_eof(reader: &mut (impl AsyncRead + Unpin), timeout: Duration) -> Result<()> {
    let mut byte = [0];
    let count = tokio::time::timeout(timeout, reader.read(&mut byte))
        .await
        .context("bootstrap EOF deadline elapsed")??;
    ensure!(count == 0, "unexpected extra bootstrap data after handoff");
    Ok(())
}

/// The distinction is only before/after beginning the write. A partial/timeout
/// write cannot establish whether the helper applied any command.
#[derive(Debug)]
pub struct WriteError {
    pub may_have_been_sent: bool,
    source: anyhow::Error,
}
impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "broker write (may have been sent={}): {}",
            self.may_have_been_sent, self.source
        )
    }
}
impl std::error::Error for WriteError {}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
    timeout: Duration,
) -> std::result::Result<(), WriteError> {
    let frame = encode_frame(value).map_err(|source| WriteError {
        may_have_been_sent: false,
        source,
    })?;
    frame.write(writer, timeout).await
}

/// A bounded, already serialized private frame. No local preparation remains
/// when an owner marks the following write as possibly admitted by its peer.
pub struct EncodedFrame(Vec<u8>);

impl EncodedFrame {
    pub async fn write(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        timeout: Duration,
    ) -> std::result::Result<(), WriteError> {
        tokio::time::timeout(timeout, async {
            writer
                .write_all(&(self.0.len() as u32).to_le_bytes())
                .await?;
            writer.write_all(&self.0).await?;
            writer.flush().await
        })
        .await
        .context("broker write deadline elapsed")
        .and_then(|result| result.context("broker pipe write failed"))
        .map_err(|source| WriteError {
            may_have_been_sent: true,
            source,
        })
    }
}

pub fn encode_frame(value: &impl Serialize) -> Result<EncodedFrame> {
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_FRAME_BYTES - self.0.len() {
                return Err(io::Error::other("broker frame exceeds bound"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bounded(Vec::new());
    serde_json::to_writer(&mut bytes, value)?;
    Ok(EncodedFrame(bytes.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_acl_reject_injected_namespace_or_rights() {
        assert!(pipe_name(&"a".repeat(64)).is_ok());
        assert!(pipe_name(&"A".repeat(64)).is_err());
        assert!(pipe_name(r"..\foreign").is_err());
        assert!(validate_logon_sid("S-1-5-5-100-200").is_ok());
        assert!(validate_logon_sid("S-1-5-21-1-2-3-1000").is_err());
        assert!(validate_logon_sid("S-1-5-5-1-2)(A;;GA;;;WD)").is_err());
        assert_eq!(CLIENT_ACCESS & 4, 0);
        assert_ne!(
            purpose_pipe_name(&"a".repeat(64), PipePurpose::Bootstrap).unwrap(),
            pipe_name(&"a".repeat(64)).unwrap()
        );
        assert_ne!(
            event_name(&"a".repeat(64), EventKind::BootstrapReady).unwrap(),
            event_name(&"a".repeat(64), EventKind::Ready).unwrap()
        );
    }
    #[tokio::test]
    async fn rejects_oversized_prefix_before_waiting_for_payload() {
        let (mut writer, mut reader) = tokio::io::duplex(8);
        writer
            .write_u32_le(MAX_FRAME_BYTES as u32 + 1)
            .await
            .unwrap();
        assert!(
            read_frame::<serde_json::Value>(&mut reader, Some(Duration::from_secs(1)))
                .await
                .unwrap_err()
                .to_string()
                .contains("length")
        );
    }
    #[tokio::test]
    async fn partial_frame_eof_and_malformed_json_are_faults() {
        for bytes in [vec![4, 0, 0, 0, b'{'], vec![1, 0, 0, 0, b'{']] {
            let (mut writer, mut reader) = tokio::io::duplex(32);
            writer.write_all(&bytes).await.unwrap();
            drop(writer);
            assert!(
                read_frame::<serde_json::Value>(&mut reader, None)
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn bootstrap_exit_rejects_even_one_trailing_byte() {
        for bytes in [vec![], vec![0], vec![1, 0, 0, 0, b'{']] {
            let (mut writer, mut reader) = tokio::io::duplex(32);
            writer.write_all(&bytes).await.unwrap();
            drop(writer);
            assert_eq!(
                require_eof(&mut reader, Duration::from_secs(1))
                    .await
                    .is_ok(),
                bytes.is_empty()
            );
        }
    }
    #[tokio::test]
    async fn timeout_is_uncertain_but_local_bound_failure_is_unsent() {
        let (mut writer, _reader) = tokio::io::duplex(1);
        let local = write_frame(
            &mut writer,
            &"x".repeat(MAX_FRAME_BYTES),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(!local.may_have_been_sent);
        let pending = write_frame(&mut writer, &true, Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(pending.may_have_been_sent);
    }
}
