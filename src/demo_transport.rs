//! Small concrete switch for the capability demo, not a product transport API.
use crate::{
    hyperv_socket::{HyperVListener, HyperVStream},
    quic_transport,
};
use std::{
    io::{self, Read, Write},
    time::Duration,
};

pub enum Stream {
    HyperV(HyperVStream),
    Quic(quic_transport::Stream),
}
pub enum Listener {
    HyperV(HyperVListener),
    Quic(quic_transport::Listener),
}
impl Listener {
    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Option<Stream>> {
        match self {
            Self::HyperV(l) => l.accept_timeout(timeout).map(|s| s.map(Stream::HyperV)),
            Self::Quic(l) => l.accept_timeout(timeout).map(|s| s.map(Stream::Quic)),
        }
    }
    pub fn description(&self) -> serde_json::Value {
        match self {
            Self::HyperV(_) => serde_json::json!({"kind":"hyperv"}),
            Self::Quic(l) => {
                serde_json::json!({"kind":"quic","listen":l.local_addr().ok(),"congestion":l.congestion()})
            }
        }
    }
}
impl Stream {
    pub fn set_priority(&self, priority: i32) -> io::Result<()> {
        match self {
            Self::Quic(s) => s.set_priority(priority),
            Self::HyperV(_) => Ok(()),
        }
    }
    pub fn accept_peer(&self, listener: &Listener, timeout: Duration) -> io::Result<Self> {
        match self {
            Self::HyperV(_) => listener
                .accept_timeout(timeout)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "channel pairing deadline")),
            Self::Quic(s) => s.accept_peer(timeout).map(Self::Quic),
        }
    }
    pub fn stats(&self) -> serde_json::Value {
        match self {
            Self::HyperV(_) => serde_json::json!({"kind":"hyperv"}),
            Self::Quic(s) => s.stats(),
        }
    }
    pub fn rtt(&self) -> Option<Duration> {
        match self {
            Self::HyperV(_) => None,
            Self::Quic(s) => Some(s.rtt()),
        }
    }
    pub fn control_handle(&self) -> Self {
        match self {
            Self::HyperV(s) => Self::HyperV(s.control_handle()),
            Self::Quic(s) => Self::Quic(s.control_handle()),
        }
    }
    pub fn split(self) -> (Self, Self) {
        let other = self.control_handle();
        (self, other)
    }
    pub fn shutdown(&self) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.shutdown(),
            Self::Quic(s) => s.shutdown(),
        }
    }
    pub fn set_timeouts(&mut self, d: Duration) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.set_timeouts(d),
            Self::Quic(s) => s.set_timeouts(d),
        }
    }
    pub fn set_read_timeout(&mut self, d: Option<Duration>) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.set_read_timeout(d),
            Self::Quic(s) => s.set_read_timeout(d),
        }
    }
}
impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::HyperV(s) => s.read(b),
            Self::Quic(s) => s.read(b),
        }
    }
    fn read_exact(&mut self, b: &mut [u8]) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.read_exact(b),
            Self::Quic(s) => s.read_exact(b),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Self::HyperV(s) => s.write(b),
            Self::Quic(s) => s.write(b),
        }
    }
    fn write_all(&mut self, b: &[u8]) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.write_all(b),
            Self::Quic(s) => s.write_all(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::HyperV(s) => s.flush(),
            Self::Quic(s) => s.flush(),
        }
    }
}
