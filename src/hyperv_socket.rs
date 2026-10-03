//! Hyper-V sockets: a guest-only listener and an exact-VM host connector.
//!
//! Nonblocking sockets plus select deadlines avoid depending on SO_RCVTIMEO
//! support in the Hyper-V socket provider. No TCP socket or virtual NIC is used.
#![allow(dead_code)]

use std::{
    io::{self, Read, Write},
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::Networking::WinSock::{
    AF_HYPERV, FD_SET, FIONBIO, SEND_RECV_FLAGS, SO_ERROR, SOCK_STREAM, SOCKADDR, SOCKET,
    SOL_SOCKET, TIMEVAL,
};
use windows::Win32::Networking::WinSock::{
    SD_BOTH, WSACleanup, WSADATA, WSAEALREADY, WSAEINPROGRESS, WSAEINTR, WSAEWOULDBLOCK,
    WSAGetLastError, WSAStartup, accept, bind, closesocket, connect, getsockopt, ioctlsocket,
    listen, recv, select, send, shutdown, socket,
};
use windows_core::{GUID, PSTR};

// hvsocket.h (Windows SDK): these definitions are absent from windows metadata.
const HV_PROTOCOL_RAW: i32 = 1;
const HV_GUID_PARENT: GUID = GUID::from_u128(0xa42e7cda_d03f_480c_9cc2_a4de20abb878);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[repr(C)]
struct SockaddrHv {
    family: u16,
    reserved: u16,
    vm: GUID,
    service: GUID,
}

impl SockaddrHv {
    fn new(vm: GUID, service: GUID) -> Self {
        Self {
            family: AF_HYPERV,
            reserved: 0,
            vm,
            service,
        }
    }
    fn as_sockaddr(&self) -> *const SOCKADDR {
        (self as *const Self).cast()
    }
}

struct Winsock;

impl Winsock {
    fn start() -> io::Result<Arc<Self>> {
        let mut data = WSADATA::default();
        let error = unsafe { WSAStartup(0x0202, &mut data) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(Arc::new(Self))
    }
}

impl Drop for Winsock {
    fn drop(&mut self) {
        unsafe { WSACleanup() };
    }
}

struct OwnedSocket {
    socket: SOCKET,
    runtime: Arc<Winsock>,
}

impl OwnedSocket {
    fn create() -> io::Result<Self> {
        let runtime = Winsock::start()?;
        let socket = unsafe { socket(AF_HYPERV as i32, SOCK_STREAM, HV_PROTOCOL_RAW) }
            .map_err(|_| last_error())?;
        let owned = Self { socket, runtime };
        owned.nonblocking()?;
        Ok(owned)
    }

    fn nonblocking(&self) -> io::Result<()> {
        let mut enabled = 1;
        check(unsafe { ioctlsocket(self.socket, FIONBIO, &mut enabled) })
    }
}

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        unsafe { closesocket(self.socket) };
        // runtime is released after the socket has been closed.
    }
}

pub struct HyperVListener {
    socket: OwnedSocket,
}

impl HyperVListener {
    /// Bind inside the guest. Only this VM's parent partition may connect.
    pub fn bind(service: GUID) -> io::Result<Self> {
        Self::bind_partition(service, HV_GUID_PARENT)
    }
    pub fn bind_lab_loopback(service: GUID) -> io::Result<Self> {
        if std::env::var("COMPUTERNAME").as_deref() != Ok("ANYREMOTE-LAB") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "loopback lab listener is VM-only",
            ));
        }
        Self::bind_partition(service, GUID::zeroed())
    }
    fn bind_partition(service: GUID, partition: GUID) -> io::Result<Self> {
        validate_service(service)?;
        let socket = OwnedSocket::create()?;
        let address = SockaddrHv::new(partition, service);
        check(unsafe {
            bind(
                socket.socket,
                address.as_sockaddr(),
                size_of::<SockaddrHv>() as i32,
            )
        })?;
        check(unsafe { listen(socket.socket, 1) })?;
        Ok(Self { socket })
    }

    /// Wait for one parent connection; None means the deadline expired.
    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Option<HyperVStream>> {
        let deadline = make_deadline(timeout)?;
        loop {
            if !wait_ready(self.socket.socket, Interest::Read, deadline)? {
                return Ok(None);
            }
            match unsafe { accept(self.socket.socket, None, None) } {
                Ok(socket) => {
                    let socket = OwnedSocket {
                        socket,
                        runtime: self.socket.runtime.clone(),
                    };
                    socket.nonblocking()?;
                    return Ok(Some(HyperVStream {
                        socket: Arc::new(socket),
                        read_timeout: Some(DEFAULT_IO_TIMEOUT),
                        write_timeout: DEFAULT_IO_TIMEOUT,
                    }));
                }
                Err(_) => {
                    let error = last_error();
                    if !is_retryable(&error) {
                        return Err(error);
                    }
                }
            }
        }
    }
}

pub struct HyperVStream {
    socket: Arc<OwnedSocket>,
    read_timeout: Option<Duration>,
    write_timeout: Duration,
}

impl HyperVStream {
    /// Connect from the host to one VM and one registered service GUID.
    pub fn connect(vm: GUID, service: GUID, timeout: Duration) -> io::Result<Self> {
        validate_service(service)?;
        if [
            GUID::zeroed(),
            GUID::from_u128(u128::MAX),
            HV_GUID_PARENT,
            GUID::from_u128(0x90db8b89_0d35_4f79_8ce9_49ea0ac8b7cd),
            GUID::from_u128(0xe0e16197_dd56_4a10_9195_5ee7a155a838),
            GUID::from_u128(0x36bd0c5c_7276_4223_88ba_7d03b654c568),
        ]
        .contains(&vm)
            && !(vm == GUID::from_u128(0xe0e16197_dd56_4a10_9195_5ee7a155a838)
                && std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Host connector requires an exact VM GUID",
            ));
        }
        let deadline = make_deadline(timeout)?;
        let socket = OwnedSocket::create()?;
        let address = SockaddrHv::new(vm, service);
        if unsafe {
            connect(
                socket.socket,
                address.as_sockaddr(),
                size_of::<SockaddrHv>() as i32,
            )
        } != 0
        {
            let error = last_error();
            if !matches!(error.raw_os_error(), Some(n) if n == WSAEWOULDBLOCK.0 || n == WSAEINPROGRESS.0 || n == WSAEALREADY.0)
            {
                return Err(error);
            }
            if !wait_ready(socket.socket, Interest::Connect, deadline)? {
                return Err(timed_out());
            }
            let mut pending = 0i32;
            let mut length = size_of::<i32>() as i32;
            check(unsafe {
                getsockopt(
                    socket.socket,
                    SOL_SOCKET,
                    SO_ERROR,
                    PSTR((&mut pending as *mut i32).cast()),
                    &mut length,
                )
            })?;
            if pending != 0 {
                return Err(io::Error::from_raw_os_error(pending));
            }
        }
        Ok(Self {
            socket: Arc::new(socket),
            read_timeout: Some(DEFAULT_IO_TIMEOUT),
            write_timeout: DEFAULT_IO_TIMEOUT,
        })
    }

    /// Each read_exact/write_all has one total deadline, including partial I/O.
    pub fn set_timeouts(&mut self, timeout: Duration) -> io::Result<()> {
        make_deadline(timeout)?;
        self.read_timeout = Some(timeout);
        self.write_timeout = timeout;
        Ok(())
    }

    /// One reader and one writer may use the same full-duplex socket. Each half
    /// owns a reference; the native socket closes after both halves are dropped.
    /// Do not create concurrent readers or concurrent writers.
    pub fn split(self) -> (Self, Self) {
        let second = Self {
            socket: self.socket.clone(),
            read_timeout: self.read_timeout,
            write_timeout: self.write_timeout,
        };
        (self, second)
    }

    /// A control reference can shut down both directions to wake blocked I/O.
    /// It must not be used for concurrent reads/writes with the split halves.
    pub fn control_handle(&self) -> Self {
        Self {
            socket: self.socket.clone(),
            read_timeout: self.read_timeout,
            write_timeout: self.write_timeout,
        }
    }

    pub fn shutdown(&self) -> io::Result<()> {
        check(unsafe { shutdown(self.socket.socket, SD_BOTH) })
    }

    /// None means event-driven indefinite reads. Held-input liveness is enforced
    /// by the owner state machine, rather than disconnecting an idle static APP.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if let Some(timeout) = timeout {
            make_deadline(timeout)?;
        }
        self.read_timeout = timeout;
        Ok(())
    }

    fn read_until(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let length = buffer.len().min(i32::MAX as usize);
        loop {
            if !wait_ready_optional(self.socket.socket, Interest::Read, deadline)? {
                return Err(timed_out());
            }
            let count = unsafe {
                recv(
                    self.socket.socket,
                    &mut buffer[..length],
                    SEND_RECV_FLAGS(0),
                )
            };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = last_error();
            if !is_retryable(&error) {
                return Err(error);
            }
        }
    }

    fn write_until(&mut self, buffer: &[u8], deadline: Instant) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let length = buffer.len().min(i32::MAX as usize);
        loop {
            if !wait_ready(self.socket.socket, Interest::Write, deadline)? {
                return Err(timed_out());
            }
            let count = unsafe { send(self.socket.socket, &buffer[..length], SEND_RECV_FLAGS(0)) };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = last_error();
            if !is_retryable(&error) {
                return Err(error);
            }
        }
    }
}

impl Read for HyperVStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.read_until(buffer, self.read_timeout.map(make_deadline).transpose()?)
    }

    fn read_exact(&mut self, mut buffer: &mut [u8]) -> io::Result<()> {
        let deadline = self.read_timeout.map(make_deadline).transpose()?;
        while !buffer.is_empty() {
            let count = self.read_until(buffer, deadline)?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Hyper-V peer closed its stream",
                ));
            }
            buffer = &mut buffer[count..];
        }
        Ok(())
    }
}

impl Write for HyperVStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.write_until(buffer, make_deadline(self.write_timeout)?)
    }

    fn write_all(&mut self, mut buffer: &[u8]) -> io::Result<()> {
        let deadline = make_deadline(self.write_timeout)?;
        while !buffer.is_empty() {
            let count = self.write_until(buffer, deadline)?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Hyper-V peer accepted no bytes",
                ));
            }
            buffer = &buffer[count..];
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Interest {
    Read,
    Write,
    Connect,
}

fn wait_ready(socket: SOCKET, interest: Interest, deadline: Instant) -> io::Result<bool> {
    wait_ready_optional(socket, interest, Some(deadline))
}

fn wait_ready_optional(
    socket: SOCKET,
    interest: Interest,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    loop {
        let remaining = match deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(remaining) => Some(remaining),
                None => return Ok(false),
            },
            None => None,
        };
        let timeout = remaining.map(|remaining| TIMEVAL {
            tv_sec: remaining.as_secs().min(i32::MAX as u64) as i32,
            tv_usec: remaining.subsec_micros() as i32,
        });
        let mut ready = FD_SET {
            fd_count: 1,
            ..FD_SET::default()
        };
        ready.fd_array[0] = socket;
        let mut exception = ready;
        let result = unsafe {
            match interest {
                Interest::Read => select(
                    0,
                    Some(&mut ready),
                    None,
                    None,
                    timeout.as_ref().map(|v| v as *const _),
                ),
                Interest::Write => select(
                    0,
                    None,
                    Some(&mut ready),
                    None,
                    timeout.as_ref().map(|v| v as *const _),
                ),
                Interest::Connect => select(
                    0,
                    None,
                    Some(&mut ready),
                    Some(&mut exception),
                    timeout.as_ref().map(|v| v as *const _),
                ),
            }
        };
        if result >= 0 {
            return Ok(result > 0);
        }
        let error = last_error();
        if error.raw_os_error() != Some(WSAEINTR.0) {
            return Err(error);
        }
    }
}

fn make_deadline(timeout: Duration) -> io::Result<Instant> {
    if timeout.is_zero() || timeout > Duration::from_secs(24 * 60 * 60) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Socket timeout must be positive and at most 24 hours",
        ));
    }
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Socket deadline overflow"))
}

fn validate_service(service: GUID) -> io::Result<()> {
    if service == GUID::zeroed() || service == GUID::from_u128(u128::MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "A concrete Hyper-V service GUID is required",
        ));
    }
    Ok(())
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0)
}
fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Hyper-V socket deadline expired")
}
fn is_retryable(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(n) if n == WSAEWOULDBLOCK.0 || n == WSAEINTR.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sockaddr_matches_windows_sdk_layout() {
        assert_eq!(size_of::<SockaddrHv>(), 36);
        assert_eq!(std::mem::offset_of!(SockaddrHv, vm), 4);
        assert_eq!(std::mem::offset_of!(SockaddrHv, service), 20);
    }
    #[test]
    fn invalid_deadlines_are_rejected() {
        assert!(make_deadline(Duration::ZERO).is_err());
        assert!(make_deadline(Duration::MAX).is_err());
        assert!(make_deadline(Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn wildcard_host_destination_is_rejected_before_opening_socket() {
        let service = GUID::from_u128(0xb8f17f92_eba9_4ed8_871f_93601ed34276);
        for vm in [GUID::zeroed(), GUID::from_u128(u128::MAX), HV_GUID_PARENT] {
            let error = HyperVStream::connect(vm, service, Duration::from_secs(1))
                .err()
                .expect("wildcard destination must fail");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
