//! QUIC adapter for the synchronous demo workers. One connection owns the
//! visual lease and its paired streams. No application-side polling or queue.
use quinn::rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use quinn::{
    ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig,
};
use std::{
    fs,
    future::Future,
    io::{self, Read, Write},
    net::SocketAddr,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    sync::{Mutex, watch},
};

const ALPN: &[u8] = b"anyremote-demo-quic-1";
const SERVER_NAME: &str = "anyremote-demo";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone, Copy, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Congestion {
    #[default]
    Cubic,
    /// Quinn's experimental BBR controller, exposed for explicit lab comparison.
    Bbr,
}

/// Keep the propagation pipeline occupied without turning pending capture into
/// a FIFO. Two additional frames allow encoding/decoding overlap.
pub fn frame_window(base: u8, fps: u16, rtt: Duration) -> u8 {
    let fps = if fps == 0 { 60 } else { fps };
    ((rtt.as_secs_f64() * f64::from(fps)).ceil() + 2.0).clamp(f64::from(base.clamp(1, 16)), 16.0)
        as u8
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("anyremote-quic")
            .enable_all()
            .build()
            .expect("create QUIC I/O runtime")
    })
}
fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn config(congestion: Congestion) -> TransportConfig {
    let mut t = TransportConfig::default();
    if matches!(congestion, Congestion::Bbr) {
        t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    t.max_concurrent_bidi_streams(8u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .send_window(2 * 1024 * 1024)
        .stream_receive_window((4u32 * 1024 * 1024).into())
        .receive_window((8u32 * 1024 * 1024).into())
        .datagram_receive_buffer_size(None)
        .max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    t
}
async fn deadline<T>(
    duration: Option<Duration>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    match duration {
        Some(d) => tokio::time::timeout(d, work)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "QUIC I/O deadline expired"))?,
        None => work.await,
    }
}

pub struct Listener {
    endpoint: Endpoint,
    congestion: Congestion,
}
impl Listener {
    pub fn bind(address: SocketAddr, certificate: &Path, key: &Path) -> io::Result<Self> {
        Self::with_identity(address, fs::read(certificate)?, fs::read(key)?)
    }
    pub fn bind_with_congestion(
        address: SocketAddr,
        certificate: &Path,
        key: &Path,
        congestion: Congestion,
    ) -> io::Result<Self> {
        Self::identity_config(address, fs::read(certificate)?, fs::read(key)?, congestion)
    }
    fn with_identity(address: SocketAddr, certificate: Vec<u8>, key: Vec<u8>) -> io::Result<Self> {
        Self::identity_config(address, certificate, key, Congestion::default())
    }
    fn identity_config(
        address: SocketAddr,
        certificate: Vec<u8>,
        key: Vec<u8>,
        congestion: Congestion,
    ) -> io::Result<Self> {
        let mut tls = quinn::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(certificate)],
                PrivatePkcs8KeyDer::from(key).into(),
            )
            .map_err(error)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(error)?;
        let mut server = ServerConfig::with_crypto(Arc::new(crypto));
        server.transport_config(Arc::new(config(congestion)));
        let _guard = runtime().enter();
        Ok(Self {
            endpoint: Endpoint::server(server, address)?,
            congestion,
        })
    }
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }
    pub fn congestion(&self) -> Congestion {
        self.congestion
    }
    pub fn accept_timeout(&self, timeout: Duration) -> io::Result<Option<Stream>> {
        runtime().block_on(async {
            let accepted = tokio::time::timeout(timeout, async {
                // An invalid handshake must not terminate the listening APP.
                loop {
                    let incoming = self
                        .endpoint
                        .accept()
                        .await
                        .ok_or_else(|| error("QUIC listener closed"))?;
                    let connection = match deadline(Some(DEFAULT_TIMEOUT), async {
                        incoming.await.map_err(error)
                    })
                    .await
                    {
                        Ok(c) => c,
                        Err(_) => continue,
                    };
                    let pair = match deadline(Some(DEFAULT_TIMEOUT), async {
                        connection.accept_bi().await.map_err(error)
                    })
                    .await
                    {
                        Ok(p) => p,
                        Err(_) => {
                            connection.close(1u32.into(), b"missing visual stream");
                            continue;
                        }
                    };
                    let session = Arc::new(Session {
                        connection,
                        _endpoint: self.endpoint.clone(),
                        congestion: self.congestion,
                    });
                    return Ok(Stream::new(session, pair, true));
                }
            })
            .await;
            match accepted {
                Ok(result) => result.map(Some),
                Err(_) => Ok(None),
            }
        })
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"listener stopped");
    }
}

struct Session {
    connection: Connection,
    _endpoint: Endpoint,
    congestion: Congestion,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"session released");
    }
}
pub struct Client {
    session: Arc<Session>,
}
impl Client {
    pub fn connect(address: SocketAddr, certificate: &Path, timeout: Duration) -> io::Result<Self> {
        Self::with_certificate(address, fs::read(certificate)?, timeout)
    }
    pub fn connect_with_congestion(
        address: SocketAddr,
        certificate: &Path,
        timeout: Duration,
        congestion: Congestion,
    ) -> io::Result<Self> {
        Self::certificate_config(address, fs::read(certificate)?, timeout, congestion)
    }
    fn with_certificate(
        address: SocketAddr,
        certificate: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<Self> {
        Self::certificate_config(address, certificate, timeout, Congestion::default())
    }
    fn certificate_config(
        address: SocketAddr,
        certificate: Vec<u8>,
        timeout: Duration,
        congestion: Congestion,
    ) -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(certificate))
            .map_err(error)?;
        let mut tls = quinn::rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(error)?;
        let mut client = ClientConfig::new(Arc::new(crypto));
        let mut transport = config(congestion);
        // Required to preserve a static window's authenticated UDP mapping and
        // detect a dead peer. This is QUIC liveness, never media pacing.
        transport.keep_alive_interval(Some(Duration::from_secs(10)));
        client.transport_config(Arc::new(transport));
        runtime().block_on(async {
            let bind = if address.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let mut endpoint = Endpoint::client(bind.parse().unwrap())?;
            endpoint.set_default_client_config(client);
            let connecting = endpoint.connect(address, SERVER_NAME).map_err(error)?;
            let connection =
                deadline(Some(timeout), async { connecting.await.map_err(error) }).await?;
            Ok(Self {
                session: Arc::new(Session {
                    connection,
                    _endpoint: endpoint,
                    congestion,
                }),
            })
        })
    }
    pub fn open(&self, main: bool, priority: i32) -> io::Result<Stream> {
        runtime().block_on(async {
            let pair = deadline(Some(DEFAULT_TIMEOUT), async {
                self.session.connection.open_bi().await.map_err(error)
            })
            .await?;
            pair.0.set_priority(priority).map_err(error)?;
            Ok(Stream::new(self.session.clone(), pair, main))
        })
    }
}

struct Channel {
    send: Mutex<SendStream>,
    recv: Mutex<RecvStream>,
    closed: watch::Sender<bool>,
}
pub struct Stream {
    session: Arc<Session>,
    channel: Arc<Channel>,
    main: bool,
    read_timeout: Option<Duration>,
    write_timeout: Duration,
}
impl Stream {
    fn new(session: Arc<Session>, (send, recv): (SendStream, RecvStream), main: bool) -> Self {
        Self {
            session,
            channel: Arc::new(Channel {
                send: Mutex::new(send),
                recv: Mutex::new(recv),
                closed: watch::channel(false).0,
            }),
            main,
            read_timeout: Some(DEFAULT_TIMEOUT),
            write_timeout: DEFAULT_TIMEOUT,
        }
    }
    pub fn accept_peer(&self, timeout: Duration) -> io::Result<Self> {
        runtime().block_on(async {
            let pair = deadline(Some(timeout), async {
                self.session.connection.accept_bi().await.map_err(error)
            })
            .await?;
            // Audio/microphone/authentication precede bulk video when writable.
            pair.0.set_priority(10).map_err(error)?;
            Ok(Self::new(self.session.clone(), pair, false))
        })
    }
    pub fn rtt(&self) -> Duration {
        self.session.connection.rtt()
    }
    pub fn set_priority(&self, priority: i32) -> io::Result<()> {
        runtime().block_on(async {
            self.channel
                .send
                .lock()
                .await
                .set_priority(priority)
                .map_err(error)
        })
    }
    pub fn stats(&self) -> serde_json::Value {
        let s = self.session.connection.stats();
        serde_json::json!({"kind":"quic", "congestion":self.session.congestion,"peer":self.session.connection.remote_address(),
            "rtt_ms":self.rtt().as_secs_f64()*1000.0, "sent_bytes":s.udp_tx.bytes,
            "received_bytes":s.udp_rx.bytes, "lost_packets":s.path.lost_packets,
            "congestion_window":s.path.cwnd, "stream_id":self.channel.send.try_lock().ok().map(|s|s.id().index())})
    }
    pub fn control_handle(&self) -> Self {
        Self {
            session: self.session.clone(),
            channel: self.channel.clone(),
            main: self.main,
            read_timeout: self.read_timeout,
            write_timeout: self.write_timeout,
        }
    }
    pub fn split(self) -> (Self, Self) {
        let other = self.control_handle();
        (self, other)
    }
    pub fn set_timeouts(&mut self, timeout: Duration) -> io::Result<()> {
        if timeout.is_zero() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero timeout"));
        }
        self.read_timeout = Some(timeout);
        self.write_timeout = timeout;
        Ok(())
    }
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout.is_some_and(|d| d.is_zero()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero timeout"));
        }
        self.read_timeout = timeout;
        Ok(())
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.channel.closed.send_replace(true);
        if self.main {
            self.session
                .connection
                .close(0u32.into(), b"visual session ended");
        }
        let channel = self.channel.clone();
        runtime().spawn(async move {
            let _ = channel.send.lock().await.reset(0u32.into());
            let _ = channel.recv.lock().await.stop(0u32.into());
        });
        Ok(())
    }
    fn io<T>(
        &self,
        timeout: Option<Duration>,
        work: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let mut closed = self.channel.closed.subscribe();
        if *closed.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "QUIC stream closed",
            ));
        }
        let result = runtime().block_on(deadline(timeout, async {
            tokio::select! {
                result=work => result,
                _=closed.changed() => Err(io::Error::new(io::ErrorKind::ConnectionAborted,"QUIC stream closed")),
            }
        }));
        // Partial timed-out messages cannot be resumed on the same byte stream.
        if result.is_err() {
            let _ = self.shutdown();
        }
        result
    }
}
impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.io(self.read_timeout, async {
            self.channel
                .recv
                .lock()
                .await
                .read(buffer)
                .await
                .map(|n| n.unwrap_or(0))
                .map_err(error)
        })
    }
    fn read_exact(&mut self, buffer: &mut [u8]) -> io::Result<()> {
        self.io(self.read_timeout, async {
            self.channel
                .recv
                .lock()
                .await
                .read_exact(buffer)
                .await
                .map_err(error)
        })
    }
}
impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.io(Some(self.write_timeout), async {
            self.channel
                .send
                .lock()
                .await
                .write(buffer)
                .await
                .map_err(error)
        })
    }
    fn write_all(&mut self, buffer: &[u8]) -> io::Result<()> {
        self.io(Some(self.write_timeout), async {
            self.channel
                .send
                .lock()
                .await
                .write_all(buffer)
                .await
                .map_err(error)
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Generate once into a private directory. Share only certificate.der with the
/// client over a trusted path; never disable certificate verification.
pub fn create_identity(directory: &Path) -> io::Result<()> {
    fs::create_dir(directory)?;
    let identity = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).map_err(error)?;
    for (name, bytes) in [
        ("certificate.der", identity.cert.der().to_vec()),
        ("private-key.der", identity.signing_key.serialize_der()),
    ] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(name))?;
        file.write_all(&bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};
    #[test]
    fn credit_covers_rtt_but_remains_bounded() {
        assert_eq!(frame_window(2, 60, Duration::ZERO), 2);
        assert_eq!(frame_window(2, 60, Duration::from_millis(50)), 5);
        assert_eq!(frame_window(2, 60, Duration::from_millis(100)), 8);
        assert_eq!(frame_window(2, 240, Duration::from_secs(3)), 16);
    }
    fn identity() -> (Vec<u8>, Vec<u8>) {
        let i = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).unwrap();
        (i.cert.der().to_vec(), i.signing_key.serialize_der())
    }
    fn pair() -> (Listener, Client, Stream, Stream) {
        let (certificate, key) = identity();
        let listener =
            Listener::with_identity("127.0.0.1:0".parse().unwrap(), certificate.clone(), key)
                .unwrap();
        let address = listener.local_addr().unwrap();
        let accept = thread::spawn(move || {
            let mut server = listener.accept_timeout(DEFAULT_TIMEOUT).unwrap().unwrap();
            let mut first = [0];
            server.read_exact(&mut first).unwrap();
            assert_eq!(first, [42]);
            (listener, server)
        });
        let client = Client::with_certificate(address, certificate, DEFAULT_TIMEOUT).unwrap();
        let mut stream = client.open(true, 0).unwrap();
        stream.write_all(&[42]).unwrap();
        let (listener, server) = accept.join().unwrap();
        (listener, client, stream, server)
    }
    #[test]
    fn paired_streams_transfer_bytes_and_close_independently() {
        let (_listener, client, mut main, mut server) = pair();
        let mut auxiliary = client.open(false, 10).unwrap();
        auxiliary.write_all(b"paired").unwrap();
        let mut peer = server.accept_peer(DEFAULT_TIMEOUT).unwrap();
        let mut got = [0; 6];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"paired");
        assert_eq!(
            main.session.connection.stable_id(),
            auxiliary.session.connection.stable_id()
        );
        auxiliary.shutdown().unwrap();
        main.write_all(b"still open").unwrap();
        let mut got = [0; 10];
        server.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"still open");
        let (done_tx, done_rx) = mpsc::channel();
        peer.set_read_timeout(None).unwrap();
        let worker = thread::spawn(move || {
            done_tx.send(peer.read(&mut [0])).unwrap();
        });
        main.shutdown().unwrap();
        assert!(done_rx.recv_timeout(DEFAULT_TIMEOUT).unwrap().is_err());
        worker.join().unwrap();
    }
    #[test]
    fn shutdown_wakes_an_indefinite_read() {
        let (_listener, _client, mut main, _server) = pair();
        main.set_read_timeout(None).unwrap();
        let stop = main.control_handle();
        let (tx, rx) = mpsc::channel();
        let t = thread::spawn(move || {
            tx.send(main.read(&mut [0])).unwrap();
        });
        stop.shutdown().unwrap();
        assert!(rx.recv_timeout(DEFAULT_TIMEOUT).unwrap().is_err());
        t.join().unwrap();
    }

    #[test]
    fn auxiliary_stream_cannot_pair_with_another_connection() {
        let (certificate, key) = identity();
        let listener =
            Listener::with_identity("127.0.0.1:0".parse().unwrap(), certificate.clone(), key)
                .unwrap();
        let address = listener.local_addr().unwrap();
        let accept = thread::spawn(move || {
            let first = listener.accept_timeout(DEFAULT_TIMEOUT).unwrap().unwrap();
            let second = listener.accept_timeout(DEFAULT_TIMEOUT).unwrap().unwrap();
            (listener, first, second)
        });
        let first =
            Client::with_certificate(address, certificate.clone(), DEFAULT_TIMEOUT).unwrap();
        let mut main1 = first.open(true, 0).unwrap();
        main1.write_all(b"first").unwrap();
        let second = Client::with_certificate(address, certificate, DEFAULT_TIMEOUT).unwrap();
        let mut main2 = second.open(true, 0).unwrap();
        main2.write_all(b"second").unwrap();
        let (_listener, server1, server2) = accept.join().unwrap();
        let mut auxiliary2 = second.open(false, 10).unwrap();
        auxiliary2.write_all(b"second auxiliary").unwrap();
        assert!(server1.accept_peer(Duration::from_millis(50)).is_err());
        let mut auxiliary1 = first.open(false, 10).unwrap();
        auxiliary1.write_all(b"first auxiliary").unwrap();
        let mut got = [0; 15];
        server1
            .accept_peer(DEFAULT_TIMEOUT)
            .unwrap()
            .read_exact(&mut got)
            .unwrap();
        assert_eq!(&got, b"first auxiliary");
        let mut got = [0; 16];
        server2
            .accept_peer(DEFAULT_TIMEOUT)
            .unwrap()
            .read_exact(&mut got)
            .unwrap();
        assert_eq!(&got, b"second auxiliary");
    }
    #[test]
    fn read_timeout_is_terminal_and_wakes_peer() {
        let (_listener, _client, mut main, mut server) = pair();
        main.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(
            main.read_exact(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(main.write_all(b"cannot resume partial message").is_err());
        assert!(server.read_exact(&mut [0]).is_err());
    }
    #[test]
    fn untrusted_certificate_is_rejected() {
        let (certificate, key) = identity();
        let listener =
            Listener::with_identity("127.0.0.1:0".parse().unwrap(), certificate, key).unwrap();
        let address = listener.local_addr().unwrap();
        let t = thread::spawn(move || {
            assert!(
                listener
                    .accept_timeout(Duration::from_secs(2))
                    .unwrap()
                    .is_none()
            );
        });
        let (wrong, _) = identity();
        assert!(Client::with_certificate(address, wrong, DEFAULT_TIMEOUT).is_err());
        t.join().unwrap();
    }
    #[test]
    fn large_video_and_control_round_trip_on_separate_streams() {
        let (_listener, client, mut main, mut server) = pair();
        let mut control = client.open(false, 10).unwrap();
        control.write_all(b"control").unwrap();
        let mut peer = server.accept_peer(DEFAULT_TIMEOUT).unwrap();
        let mut label = [0; 7];
        peer.read_exact(&mut label).unwrap();
        let data = (0..8 * 1024 * 1024)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let expected = data.clone();
        let writer = thread::spawn(move || {
            server.write_all(&data).unwrap();
            server
        });
        control.write_all(b"request").unwrap();
        let mut message = [0; 7];
        peer.read_exact(&mut message).unwrap();
        peer.write_all(b"ack").unwrap();
        let mut ack = [0; 3];
        control.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"ack");
        let mut received = vec![0; expected.len()];
        main.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
        let _server = writer.join().unwrap();
        main.shutdown().unwrap();
    }

    #[test]
    fn retransmits_through_delayed_lossy_udp_path() {
        use std::{
            collections::VecDeque,
            sync::atomic::{AtomicUsize, Ordering},
        };
        let (certificate, key) = identity();
        let listener =
            Listener::with_identity("127.0.0.1:0".parse().unwrap(), certificate.clone(), key)
                .unwrap();
        let destination = listener.local_addr().unwrap();
        let socket = runtime()
            .block_on(tokio::net::UdpSocket::bind("127.0.0.1:0"))
            .unwrap();
        let proxy_address = socket.local_addr().unwrap();
        let dropped = Arc::new(AtomicUsize::new(0));
        let count = dropped.clone();
        // Timers here simulate network propagation only. Application media
        // production and transport writes remain event driven.
        let proxy = runtime().spawn(async move {
            let mut peer = None;
            let mut packets = 0u64;
            let mut queue = VecDeque::<(tokio::time::Instant, SocketAddr, Vec<u8>)>::new();
            let mut buffer = vec![0; 65536];
            loop {
                let next = queue.front().map(|p|p.0);
                tokio::select! {
                    packet = socket.recv_from(&mut buffer) => {
                        let (length, source) = packet.unwrap();
                        let target = if source == destination {
                            peer.unwrap()
                        } else {
                            peer = Some(source);
                            destination
                        };
                        packets += 1;
                        if packets.is_multiple_of(41) {
                            count.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        assert!(queue.len() < 4096, "network simulator queue exceeded its bound");
                        queue.push_back((tokio::time::Instant::now()+Duration::from_millis(25), target, buffer[..length].to_vec()));
                    }
                    _ = async { if let Some(at) = next {tokio::time::sleep_until(at).await} else {std::future::pending::<()>().await} } => {
                        let (_, target, bytes) = queue.pop_front().unwrap();
                        socket.send_to(&bytes, target).await.unwrap();
                    }
                }
            }
        });
        struct Stop(tokio::task::JoinHandle<()>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _stop = Stop(proxy);
        let data = (0..256 * 1024).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        let expected = data.clone();
        let server = thread::spawn(move || {
            let mut stream = listener.accept_timeout(DEFAULT_TIMEOUT).unwrap().unwrap();
            let mut request = vec![0; expected.len()];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, expected);
            stream.write_all(&request).unwrap();
            let mut ack = [0];
            stream.read_exact(&mut ack).unwrap();
            assert_eq!(ack, [1]);
        });
        let client = Client::with_certificate(proxy_address, certificate, DEFAULT_TIMEOUT).unwrap();
        let mut stream = client.open(true, 0).unwrap();
        stream.write_all(&data).unwrap();
        let mut received = vec![0; data.len()];
        stream.read_exact(&mut received).unwrap();
        assert_eq!(received, data);
        assert!(dropped.load(Ordering::Relaxed) > 0);
        assert!(stream.rtt() >= Duration::from_millis(40));
        assert!(frame_window(2, 60, stream.rtt()) >= 5);
        stream.write_all(&[1]).unwrap();
        server.join().unwrap();
    }
}
