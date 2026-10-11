use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
#[cfg(feature = "source")]
use anyhow::bail;
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, watch};

#[cfg(feature = "source")]
use crate::source::Controller;
use crate::{AppView, Command, Surface, Update, WindowInfo};

const ALPN: &[u8] = b"anyremote-shell-preview-lab";
const MAX_JSON: usize = 64 * 1024;
const MAX_PIXELS: usize = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct FrameHeader {
    unavailable: Option<String>,
    app: Option<AppHeader>,
    source_dpi: u32,
    sequence: u64,
    surface: Option<Surface>,
    width: u32,
    height: u32,
    capture_timestamp_100ns: i64,
    foreground: u64,
    pointer_pressed: bool,
    input_ack: u64,
    message: String,
}

#[derive(Serialize, Deserialize)]
struct AppHeader {
    info: WindowInfo,
    width: u32,
    height: u32,
    capture_timestamp_100ns: i64,
}

pub fn certificates(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    ensure!(
        !directory.join("key.der").exists(),
        "refusing to replace an existing private key"
    );
    let cert = rcgen::generate_simple_self_signed(vec!["shell-preview.local".into()])?;
    std::fs::write(directory.join("cert.der"), cert.cert.der())?;
    std::fs::write(directory.join("key.der"), cert.signing_key.serialize_der())?;
    Ok(())
}

fn limits() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(0_u8.into());
    transport.max_concurrent_bidi_streams(1_u8.into());
    transport.stream_receive_window((1024 * 1024_u32).into());
    transport.receive_window((2 * 1024 * 1024_u32).into());
    transport.send_window(1024 * 1024);
    // Peer failure detection; this is not a capture or rendering timer.
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    // A static thumbnail may have no media traffic. Maintain its live control lease.
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    Arc::new(transport)
}

pub fn listen(address: SocketAddr, cert: &Path, key: &Path) -> Result<Endpoint> {
    let mut crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(std::fs::read(cert)?)],
            PrivatePkcs8KeyDer::from(std::fs::read(key)?).into(),
        )?;
    crypto.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?,
    ));
    config.transport_config(limits());
    Ok(Endpoint::server(config, address)?)
}

pub async fn connect(address: SocketAddr, cert: &Path) -> Result<(Endpoint, Connection)> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(std::fs::read(cert)?))?;
    let mut crypto = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    crypto.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
    ));
    config.transport_config(limits());
    let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(config);
    let connection = endpoint.connect(address, "shell-preview.local")?.await?;
    Ok((endpoint, connection))
}

async fn write_json<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_JSON, "control/header exceeds limit");
    send.write_all(&(data.len() as u32).to_le_bytes()).await?;
    send.write_all(&data).await?;
    Ok(())
}

async fn read_json<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let mut size = [0; 4];
    recv.read_exact(&mut size).await?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(size <= MAX_JSON, "control/header exceeds limit");
    let mut data = vec![0; size];
    recv.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

#[cfg(feature = "source")]
async fn write_update(send: &mut SendStream, update: &Update) -> Result<()> {
    // Validate both surfaces before writing any part of this snapshot.
    ensure!(
        update.bgra.len() == pixel_bytes(update.width, update.height)?,
        "invalid preview frame length"
    );
    if let Some(app) = &update.app {
        ensure!(
            app.bgra.len() == pixel_bytes(app.width, app.height)?,
            "invalid app frame length"
        );
    }
    let header = FrameHeader {
        unavailable: update.unavailable.clone(),
        app: update.app.as_ref().map(|app| AppHeader {
            info: app.info.clone(),
            width: app.width,
            height: app.height,
            capture_timestamp_100ns: app.capture_timestamp_100ns,
        }),
        source_dpi: update.source_dpi,
        sequence: update.sequence,
        surface: update.surface.clone(),
        width: update.width,
        height: update.height,
        capture_timestamp_100ns: update.capture_timestamp_100ns,
        foreground: update.foreground,
        pointer_pressed: update.pointer_pressed,
        input_ack: update.input_ack,
        message: update.message.clone(),
    };
    write_json(send, &header).await?;
    write_pixels(send, &update.bgra).await?;
    if let Some(app) = &update.app {
        write_pixels(send, &app.bgra).await?;
    }
    Ok(())
}

#[cfg(feature = "source")]
async fn write_pixels(send: &mut SendStream, bgra: &[u8]) -> Result<()> {
    ensure!(bgra.len() <= MAX_PIXELS, "frame exceeds limit");
    // Each image is encoded only when the preceding write yields capacity.
    // The two independent lossless blocks belong to one immutable snapshot;
    // only complete unsent snapshots may be replaced by the latest watch value.
    let compressed = if bgra.is_empty() {
        Vec::new()
    } else {
        lz4_flex::compress_prepend_size(bgra)
    };
    send.write_all(&(compressed.len() as u32).to_le_bytes())
        .await?;
    send.write_all(&compressed).await?;
    Ok(())
}

fn pixel_bytes(width: u32, height: u32) -> Result<usize> {
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(4))
        .context("frame dimensions overflow")?;
    ensure!(size <= MAX_PIXELS as u64, "frame exceeds limit");
    ensure!((width == 0) == (height == 0), "invalid empty frame");
    Ok(size as usize)
}

async fn read_pixels(recv: &mut RecvStream, expected: usize) -> Result<Vec<u8>> {
    ensure!(expected <= MAX_PIXELS, "frame exceeds limit");
    let mut size = [0; 4];
    recv.read_exact(&mut size).await?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(
        size <= expected + expected / 255 + 64,
        "compressed frame exceeds limit"
    );
    if expected == 0 {
        ensure!(size == 0, "empty frame contains data");
        return Ok(Vec::new());
    }
    ensure!(size >= 4, "missing frame size");
    let mut compressed = vec![0; size];
    recv.read_exact(&mut compressed).await?;
    ensure!(
        u32::from_le_bytes(compressed[..4].try_into().unwrap()) as usize == expected,
        "decompressed size differs from geometry"
    );
    let data = lz4_flex::decompress_size_prepended(&compressed)?;
    ensure!(data.len() == expected, "invalid decoded frame length");
    Ok(data)
}

pub async fn read_update(recv: &mut RecvStream) -> Result<Update> {
    let header: FrameHeader = read_json(recv).await?;
    // Reject oversized metadata for either image before allocating pixel blocks.
    let expected = pixel_bytes(header.width, header.height)?;
    let app_expected = header
        .app
        .as_ref()
        .map(|app| pixel_bytes(app.width, app.height))
        .transpose()?;
    let bgra = read_pixels(recv, expected).await?;
    let app = if let Some(app) = header.app {
        Some(AppView {
            info: app.info,
            width: app.width,
            height: app.height,
            bgra: read_pixels(recv, app_expected.context("missing app dimensions")?).await?,
            capture_timestamp_100ns: app.capture_timestamp_100ns,
        })
    } else {
        None
    };
    Ok(Update {
        unavailable: header.unavailable,
        app,
        source_dpi: header.source_dpi,
        sequence: header.sequence,
        surface: header.surface,
        width: header.width,
        height: header.height,
        bgra,
        capture_timestamp_100ns: header.capture_timestamp_100ns,
        foreground: header.foreground,
        pointer_pressed: header.pointer_pressed,
        input_ack: header.input_ack,
        message: header.message,
    })
}

pub async fn open(connection: &Connection, token: &str) -> Result<(SendStream, RecvStream)> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_json(&mut send, &token).await?;
    let accepted: bool = read_json(&mut recv).await?;
    ensure!(accepted, "source rejected control lease");
    Ok((send, recv))
}

pub async fn send_command(send: &mut SendStream, command: &Command) -> Result<()> {
    write_json(send, command).await
}

#[cfg(feature = "source")]
async fn stream_updates(
    send: &mut SendStream,
    mut updates: watch::Receiver<Arc<Update>>,
) -> Result<()> {
    loop {
        let update = updates.borrow_and_update().clone();
        write_update(send, &update).await?;
        if update.unavailable.is_some() {
            send.finish()?;
            // Give QUIC the chance to acknowledge the final bytes before closing
            // the connection. This bounds terminal delivery, not frame pacing.
            tokio::time::timeout(Duration::from_secs(10), send.stopped())
                .await
                .context("terminal snapshot delivery timed out")??;
            return Ok(());
        }
        updates.changed().await?;
    }
}

#[cfg(feature = "source")]
async fn stream_with_commands(
    send: &mut SendStream,
    updates: watch::Receiver<Arc<Update>>,
    commands: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let frames = stream_updates(send, updates.clone());
    tokio::pin!(frames);
    tokio::select! {
        biased;
        result = &mut frames => result,
        result = commands => {
            if updates.borrow().unavailable.is_some() {
                // Source publishes loss before rejecting input. Do not cancel a
                // partly-written old frame and append a new header into its body.
                // Finish that frame, then the latest terminal snapshot, then FIN.
                tokio::time::timeout(Duration::from_secs(10), &mut frames)
                    .await.context("terminal snapshot drain timed out")?
            } else {
                result
            }
        }
    }
}

#[cfg(feature = "source")]
pub async fn serve(
    endpoint: Endpoint,
    token: String,
    controller: Controller,
    updates: watch::Receiver<Arc<Update>>,
) -> Result<()> {
    let lease = Arc::new(tokio::sync::Mutex::new(()));
    while let Some(incoming) = endpoint.accept().await {
        let controller = controller.clone();
        let updates = updates.clone();
        let token = token.clone();
        let lease = lease.clone();
        tokio::spawn(async move {
            let result = async {
                let connection = incoming.await?;
                let guard = match lease.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        connection.close(1_u8.into(), b"preview already controlled");
                        bail!("preview busy");
                    }
                };
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let (mut send, mut recv) =
                    tokio::time::timeout_at(deadline, connection.accept_bi()).await??;
                let hello: String =
                    tokio::time::timeout_at(deadline, read_json(&mut recv)).await??;
                if hello.trim() != token.trim() {
                    connection.close(2_u8.into(), b"authentication failed");
                    bail!("preview authentication failed");
                }
                let readiness = tokio::time::timeout_at(deadline, async {
                    tokio::select! {
                        result = controller.wait_for_connection() => result,
                        error = connection.closed() => Err(error.into()),
                    }
                })
                .await
                .context("source restoration exceeded the 10-second handshake deadline")
                .and_then(|result| result);
                if let Err(error) = readiness {
                    connection.close(3_u8.into(), error.to_string().as_bytes());
                    return Err(error);
                }
                write_json(&mut send, &true).await?;
                let commands = async {
                    loop {
                        controller.send(read_json::<Command>(&mut recv).await?)?;
                    }
                    #[allow(unreachable_code)]
                    Ok::<(), anyhow::Error>(())
                };
                let result = stream_with_commands(&mut send, updates, commands).await;
                controller.disconnect();
                connection.close(0_u8.into(), b"preview ended");
                drop(guard);
                result
            }
            .await;
            if let Err(error) = result {
                eprintln!("preview connection: {error:#}");
            }
        });
    }
    Ok(())
}

pub async fn client_io(
    connection: Connection,
    token: String,
    mut commands: mpsc::Receiver<Command>,
    updates: watch::Sender<Arc<Update>>,
) -> Result<()> {
    let (mut send, mut recv) = open(&connection, &token).await?;
    let outbound = async {
        while let Some(command) = commands.recv().await {
            send_command(&mut send, &command).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let inbound = async {
        loop {
            updates.send_replace(Arc::new(read_update(&mut recv).await?));
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::select! { r = outbound => r, r = inbound => r };
    connection.close(0_u8.into(), b"client closed");
    result.context("preview stream ended")
}

#[cfg(all(test, feature = "source"))]
mod tests {
    use super::*;

    fn window_info() -> WindowInfo {
        WindowInfo {
            hwnd: 99,
            pid: 123,
            title: "Remote app 窗口".into(),
            rect: [-800, 40, 400, 840],
            dpi: 144,
            requested_dpi: 192,
            dpi_error: Some("test DPI diagnostic".into()),
            active: false,
            focus_transition: true,
            minimized: false,
            closed: false,
            focus_revision: 7,
            focus_ack: 6,
            focus_ack_revision: 5,
            generation: 11,
        }
    }

    #[tokio::test]
    async fn quic_preserves_both_surfaces_and_window_commands() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "anyremote-preview-wire-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        certificates(&directory)?;
        let cert = directory.join("cert.der");
        let key = directory.join("key.der");
        let server = listen("127.0.0.1:0".parse()?, &cert, &key)?;
        let address = server.local_addr()?;
        let task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap().await?;
            let (mut send, mut recv) = connection.accept_bi().await?;
            let token: String = read_json(&mut recv).await?;
            ensure!(token == "test control lease");
            write_json(&mut send, &true).await?;
            let frame = Update {
                unavailable: None,
                app: Some(AppView {
                    info: window_info(),
                    width: 1,
                    height: 2,
                    bgra: vec![80, 40, 20, 255, 0, 0, 0, 0],
                    capture_timestamp_100ns: 67890,
                }),
                source_dpi: 144,
                sequence: 8,
                surface: Some(Surface {
                    generation: 3,
                    hwnd: 42,
                    rect: [-2, 4, 0, 5],
                    class_name: "test".into(),
                    capture_mode: "window".into(),
                }),
                width: 2,
                height: 1,
                bgra: vec![0, 20, 255, 255, 60, 180, 90, 255],
                capture_timestamp_100ns: 12345,
                foreground: 99,
                pointer_pressed: false,
                input_ack: 41,
                message: "native frame".into(),
            };
            write_update(&mut send, &frame).await?;

            // An app can have metadata but no image while the preview remains.
            let mut empty_app = frame.clone();
            empty_app.sequence = 9;
            let app = empty_app.app.as_mut().unwrap();
            app.width = 0;
            app.height = 0;
            app.bgra.clear();
            app.info.minimized = true;
            write_update(&mut send, &empty_app).await?;

            // No app and no preview still form a complete next snapshot.
            write_update(
                &mut send,
                &Update {
                    source_dpi: 144,
                    sequence: 10,
                    input_ack: 41,
                    message: "surfaces closed".into(),
                    ..Default::default()
                },
            )
            .await?;
            let command: Command = read_json(&mut recv).await?;
            ensure!(matches!(
                command,
                Command::Button {
                    generation: 3,
                    x: 1,
                    y: 0,
                    down: true
                }
            ));
            ensure!(matches!(
                read_json::<Command>(&mut recv).await?,
                Command::Configure { dpi: 192 }
            ));
            ensure!(matches!(
                read_json::<Command>(&mut recv).await?,
                Command::WindowFocus {
                    active: true,
                    request: 81
                }
            ));
            ensure!(matches!(
                read_json::<Command>(&mut recv).await?,
                Command::Barrier { request: 42 }
            ));
            write_json(&mut send, &true).await?;
            connection.closed().await;
            Ok::<_, anyhow::Error>(())
        });
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let (client, connection) = connect(address, &cert).await?;
            let (mut send, mut recv) = open(&connection, "test control lease").await?;
            let frame = read_update(&mut recv).await?;
            ensure!(frame.sequence == 8 && frame.capture_timestamp_100ns == 12345);
            ensure!(frame.source_dpi == 144);
            ensure!(frame.input_ack == 41 && !frame.pointer_pressed);
            ensure!(frame.bgra == [0, 20, 255, 255, 60, 180, 90, 255]);
            ensure!(frame.surface.unwrap().rect == [-2, 4, 0, 5]);
            let app = frame.app.context("app image missing")?;
            ensure!(app.info == window_info());
            ensure!(app.width == 1 && app.height == 2);
            ensure!(app.capture_timestamp_100ns == 67890);
            ensure!(app.bgra == [80, 40, 20, 255, 0, 0, 0, 0]);

            let frame = read_update(&mut recv).await?;
            ensure!(frame.sequence == 9 && frame.source_dpi == 144);
            ensure!(frame.bgra == [0, 20, 255, 255, 60, 180, 90, 255]);
            let app = frame.app.context("empty app metadata missing")?;
            ensure!(app.width == 0 && app.height == 0 && app.bgra.is_empty());
            ensure!(app.info.minimized && app.info.generation == 11);

            let frame = read_update(&mut recv).await?;
            ensure!(frame.sequence == 10 && frame.source_dpi == 144);
            ensure!(frame.input_ack == 41);
            ensure!(frame.app.is_none() && frame.surface.is_none());
            ensure!(frame.width == 0 && frame.height == 0 && frame.bgra.is_empty());
            ensure!(frame.message == "surfaces closed");
            send_command(
                &mut send,
                &Command::Button {
                    generation: 3,
                    x: 1,
                    y: 0,
                    down: true,
                },
            )
            .await?;
            send_command(&mut send, &Command::Configure { dpi: 192 }).await?;
            send_command(
                &mut send,
                &Command::WindowFocus {
                    active: true,
                    request: 81,
                },
            )
            .await?;
            send_command(&mut send, &Command::Barrier { request: 42 }).await?;
            ensure!(read_json::<bool>(&mut recv).await?);
            connection.close(0_u8.into(), b"test complete");
            task.await??;
            client.wait_idle().await;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        std::fs::remove_file(cert)?;
        std::fs::remove_file(key)?;
        std::fs::remove_dir(directory)?;
        result??;
        Ok(())
    }

    #[test]
    fn dimensions_are_bounded_before_allocating_network_pixels() {
        assert!(pixel_bytes(u32::MAX, u32::MAX).is_err());
        assert!(pixel_bytes(0, 1).is_err());
        assert!(pixel_bytes(1, 0).is_err());
        assert!(pixel_bytes(4096, 4097).is_err());
        assert_eq!(pixel_bytes(4096, 4096).unwrap(), MAX_PIXELS);
        assert_eq!(pixel_bytes(0, 0).unwrap(), 0);
        assert_eq!(pixel_bytes(640, 480).unwrap(), 1_228_800);
    }

    #[tokio::test]
    async fn terminal_loss_drains_inflight_frame_before_rejecting_commands() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "anyremote-terminal-wire-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        certificates(&directory)?;
        let cert = directory.join("cert.der");
        let key = directory.join("key.der");
        let server = listen("127.0.0.1:0".parse()?, &cert, &key)?;
        let address = server.local_addr()?;
        // Incompressible data exceeds both the send and receive stream windows.
        // Reading the header below proves the frame has begun before loss occurs.
        let mut seed = 0x61e5_203d_u32;
        let mut pixels = Vec::with_capacity(4 * 1024 * 1024);
        for _ in 0..1024 * 1024 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            pixels.extend_from_slice(&seed.to_le_bytes());
        }
        let initial = Update {
            sequence: 1,
            width: 1024,
            height: 1024,
            bgra: pixels.clone(),
            ..Default::default()
        };
        let (publish, updates) = watch::channel(Arc::new(initial));
        let reject = Arc::new(tokio::sync::Notify::new());
        let rejected = reject.clone();
        let task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap().await?;
            let (mut send, mut recv) = connection.accept_bi().await?;
            ensure!(read_json::<String>(&mut recv).await? == "terminal test");
            write_json(&mut send, &true).await?;
            stream_with_commands(&mut send, updates, async {
                rejected.notified().await;
                bail!("source stopped")
            })
            .await?;
            connection.closed().await;
            Ok::<_, anyhow::Error>(())
        });
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            let (client, connection) = connect(address, &cert).await?;
            let (_send, mut recv) = open(&connection, "terminal test").await?;
            let first: FrameHeader = read_json(&mut recv).await?;
            ensure!(first.sequence == 1);
            let reason = "Original remote IDD disappeared; restart source";
            publish.send_replace(Arc::new(Update {
                unavailable: Some(reason.into()),
                sequence: 2,
                message: reason.into(),
                ..Default::default()
            }));
            reject.notify_one();
            ensure!(read_pixels(&mut recv, pixels.len()).await? == pixels);
            let terminal = read_update(&mut recv).await?;
            ensure!(terminal.sequence == 2 && terminal.unavailable.as_deref() == Some(reason));
            ensure!(terminal.app.is_none() && terminal.surface.is_none());
            ensure!(terminal.bgra.is_empty() && terminal.width == 0 && terminal.height == 0);
            let mut byte = [0];
            ensure!(
                recv.read(&mut byte).await?.is_none(),
                "terminal stream lacks FIN"
            );
            connection.close(0_u8.into(), b"terminal received");
            task.await??;
            client.wait_idle().await;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        std::fs::remove_file(cert)?;
        std::fs::remove_file(key)?;
        std::fs::remove_dir(directory)?;
        result??;
        Ok(())
    }
}
