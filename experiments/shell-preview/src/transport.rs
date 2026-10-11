use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, watch};

use crate::{Command, Surface, Update, source::Controller};

const ALPN: &[u8] = b"anyremote-shell-preview-lab";
const MAX_JSON: usize = 64 * 1024;
const MAX_PIXELS: usize = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct FrameHeader {
    sequence: u64,
    surface: Option<Surface>,
    width: u32,
    height: u32,
    capture_timestamp_100ns: i64,
    foreground: u64,
    pointer_pressed: bool,
    message: String,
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

async fn write_update(send: &mut SendStream, update: &Update) -> Result<()> {
    let expected = pixel_bytes(update.width, update.height)?;
    ensure!(update.bgra.len() == expected, "invalid source frame length");
    // A frame is encoded only when the preceding write yields transport capacity.
    // Independent lossless images let the latest watch value replace any unsent image.
    let compressed = if expected == 0 {
        Vec::new()
    } else {
        lz4_flex::compress_prepend_size(&update.bgra)
    };
    let header = FrameHeader {
        sequence: update.sequence,
        surface: update.surface.clone(),
        width: update.width,
        height: update.height,
        capture_timestamp_100ns: update.capture_timestamp_100ns,
        foreground: update.foreground,
        pointer_pressed: update.pointer_pressed,
        message: update.message.clone(),
    };
    write_json(send, &header).await?;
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

pub async fn read_update(recv: &mut RecvStream) -> Result<Update> {
    let header: FrameHeader = read_json(recv).await?;
    let expected = pixel_bytes(header.width, header.height)?;
    let mut size = [0; 4];
    recv.read_exact(&mut size).await?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(
        size <= MAX_PIXELS + MAX_PIXELS / 255 + 64,
        "compressed frame exceeds limit"
    );
    let mut compressed = vec![0; size];
    recv.read_exact(&mut compressed).await?;
    let bgra = if expected == 0 {
        ensure!(compressed.is_empty(), "empty frame contains data");
        Vec::new()
    } else {
        ensure!(compressed.len() >= 4, "missing frame size");
        ensure!(
            u32::from_le_bytes(compressed[..4].try_into().unwrap()) as usize == expected,
            "decompressed size differs from geometry"
        );
        let data = lz4_flex::decompress_size_prepended(&compressed)?;
        ensure!(data.len() == expected, "invalid decoded frame length");
        data
    };
    Ok(Update {
        sequence: header.sequence,
        surface: header.surface,
        width: header.width,
        height: header.height,
        bgra,
        capture_timestamp_100ns: header.capture_timestamp_100ns,
        foreground: header.foreground,
        pointer_pressed: header.pointer_pressed,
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

pub async fn serve(
    endpoint: Endpoint,
    token: String,
    controller: Controller,
    updates: watch::Receiver<Arc<Update>>,
) -> Result<()> {
    let lease = Arc::new(tokio::sync::Mutex::new(()));
    while let Some(incoming) = endpoint.accept().await {
        let controller = controller.clone();
        let mut updates = updates.clone();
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
                let (mut send, mut recv) =
                    tokio::time::timeout(Duration::from_secs(10), connection.accept_bi()).await??;
                let hello: String =
                    tokio::time::timeout(Duration::from_secs(10), read_json(&mut recv)).await??;
                if hello.trim() != token.trim() {
                    connection.close(2_u8.into(), b"authentication failed");
                    bail!("preview authentication failed");
                }
                write_json(&mut send, &true).await?;
                let commands = async {
                    loop {
                        controller.send(read_json::<Command>(&mut recv).await?)?;
                    }
                    #[allow(unreachable_code)]
                    Ok::<(), anyhow::Error>(())
                };
                let frames = async {
                    loop {
                        let update = updates.borrow_and_update().clone();
                        write_update(&mut send, &update).await?;
                        updates.changed().await?;
                    }
                    #[allow(unreachable_code)]
                    Ok::<(), anyhow::Error>(())
                };
                let result = tokio::select! { r = commands => r, r = frames => r };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quic_preserves_native_pixels_and_generation_tagged_input() -> Result<()> {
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
                message: "native frame".into(),
            };
            write_update(&mut send, &frame).await?;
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
            write_json(&mut send, &true).await?;
            connection.closed().await;
            Ok::<_, anyhow::Error>(())
        });
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let (client, connection) = connect(address, &cert).await?;
            let (mut send, mut recv) = open(&connection, "test control lease").await?;
            let frame = read_update(&mut recv).await?;
            ensure!(frame.sequence == 8 && frame.capture_timestamp_100ns == 12345);
            ensure!(frame.bgra == [0, 20, 255, 255, 60, 180, 90, 255]);
            ensure!(frame.surface.unwrap().rect == [-2, 4, 0, 5]);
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
        assert_eq!(pixel_bytes(0, 0).unwrap(), 0);
        assert_eq!(pixel_bytes(640, 480).unwrap(), 1_228_800);
    }
}
