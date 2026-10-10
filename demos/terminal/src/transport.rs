use std::{fs, io::Write, net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use quinn::rustls::{
    self,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use quinn::{ClientConfig, Connection, Endpoint, RecvStream, SendStream, TransportConfig};
use serde::{Deserialize, Serialize};

const ALPN: &[u8] = b"anyremote-terminal-demo-1";
const NAME: &str = "anyremote-terminal";
pub const MAX_INPUT: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Identity {
    certificate: Vec<u8>,
    key: Vec<u8>,
    authority: Vec<u8>,
}

impl Identity {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(
            &fs::read(path).context("read TLS identity")?,
        )?)
    }

    fn roots(&self) -> Result<rustls::RootCertStore> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(self.authority.clone()))?;
        Ok(roots)
    }

    fn key(&self) -> rustls::pki_types::PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(self.key.clone()).into()
    }
}

pub fn generate(directory: &Path) -> Result<()> {
    use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
    fs::create_dir_all(directory)?;
    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key)?;
    for (file, purpose) in [
        ("server.json", ExtendedKeyUsagePurpose::ServerAuth),
        ("client.json", ExtendedKeyUsagePurpose::ClientAuth),
    ] {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![NAME.to_owned()])?;
        params.extended_key_usages = vec![purpose];
        let cert = params.signed_by(&key, &ca, &ca_key)?;
        let identity = Identity {
            certificate: cert.der().to_vec(),
            key: key.serialize_der(),
            authority: ca.der().to_vec(),
        };
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(directory.join(file))?
            .write_all(&serde_json::to_vec_pretty(&identity)?)?;
    }
    Ok(())
}

fn transport() -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .send_window(128 * 1024)
        .stream_receive_window((128u32 * 1024).into())
        .receive_window((128u32 * 1024).into())
        .datagram_receive_buffer_size(None)
        // Liveness only: detect a disappeared peer while keeping an idle shell
        // connected. Neither deadline batches input or delays terminal output.
        .max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(10)));
    Arc::new(config)
}

#[cfg(target_os = "linux")]
pub fn listen(address: SocketAddr, identity: &Identity) -> Result<Endpoint> {
    let verifier =
        rustls::server::WebPkiClientVerifier::builder(Arc::new(identity.roots()?)).build()?;
    let mut tls = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    config.transport_config(transport());
    Ok(Endpoint::server(config, address)?)
}

pub struct Link {
    pub connection: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    _endpoint: Endpoint,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"detached");
    }
}

pub async fn connect(
    address: SocketAddr,
    identity: &Identity,
    columns: u16,
    rows: u16,
) -> Result<Link> {
    connect_pane(address, identity, columns, rows, None).await
}

pub async fn connect_pane(
    address: SocketAddr,
    identity: &Identity,
    columns: u16,
    rows: u16,
    pane: Option<u32>,
) -> Result<Link> {
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(identity.roots()?)
        .with_client_auth_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    config.transport_config(transport());
    let bind = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut endpoint = Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(config);
    tokio::time::timeout(Duration::from_secs(10), async {
        let connection = endpoint
            .connect(address, NAME)?
            .await
            .context("QUIC handshake")?;
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(&[b'A', b'T', 1]).await?;
        write_message(&mut send, &Message::Resize(columns, rows)).await?;
        write_message(&mut send, &Message::Select(pane)).await?;
        let mut accepted = [0];
        recv.read_exact(&mut accepted).await?;
        match accepted[0] {
            0 => (),
            1 => anyhow::bail!("pane already has an AnyRemote controller"),
            _ => anyhow::bail!("pane unavailable or unsupported split layout; inspect server log"),
        }
        Ok(Link {
            connection,
            send,
            recv,
            _endpoint: endpoint,
        })
    })
    .await
    .context("connect/attach deadline expired")?
}

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    Input(Vec<u8>),
    Resize(u16, u16),
    Detach,
    Select(Option<u32>),
}

pub async fn write_message<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    match message {
        Message::Input(bytes) => {
            anyhow::ensure!(
                !bytes.is_empty() && bytes.len() <= MAX_INPUT,
                "invalid input length"
            );
            writer.write_u8(1).await?;
            writer.write_u16(bytes.len() as u16).await?;
            writer.write_all(bytes).await?;
        }
        Message::Resize(columns, rows) => {
            anyhow::ensure!(*columns > 0 && *rows > 0, "invalid terminal dimensions");
            writer.write_u8(2).await?;
            writer.write_u16(*columns).await?;
            writer.write_u16(*rows).await?;
        }
        Message::Detach => writer.write_u8(3).await?,
        Message::Select(pane) => {
            writer.write_u8(4).await?;
            writer.write_u32(pane.unwrap_or(u32::MAX)).await?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub async fn read_message<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Result<Message> {
    use tokio::io::AsyncReadExt;
    Ok(match reader.read_u8().await? {
        1 => {
            let count = reader.read_u16().await? as usize;
            anyhow::ensure!(count > 0 && count <= MAX_INPUT, "invalid input length");
            let mut bytes = vec![0; count];
            reader.read_exact(&mut bytes).await?;
            Message::Input(bytes)
        }
        2 => {
            let columns = reader.read_u16().await?;
            let rows = reader.read_u16().await?;
            anyhow::ensure!(columns > 0 && rows > 0, "invalid terminal dimensions");
            Message::Resize(columns, rows)
        }
        3 => Message::Detach,
        4 => {
            let pane = reader.read_u32().await?;
            Message::Select((pane != u32::MAX).then_some(pane))
        }
        _ => anyhow::bail!("unknown terminal message"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn fragmented_messages_preserve_unicode_and_resize_order() -> Result<()> {
        let mut encoded = Vec::new();
        let messages = [
            Message::Input("中文😀".as_bytes().to_vec()),
            Message::Resize(120, 40),
            Message::Detach,
        ];
        for message in &messages {
            write_message(&mut encoded, message).await?;
        }
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let write = tokio::spawn(async move {
            for byte in encoded {
                writer.write_all(&[byte]).await.unwrap();
            }
        });
        for message in messages {
            assert_eq!(read_message(&mut reader).await?, message);
        }
        write.await?;
        Ok(())
    }

    #[tokio::test]
    async fn malformed_lengths_sizes_and_truncation_fail() {
        for bytes in [
            &[1, 255, 255][..],
            &[1, 0, 0],
            &[2, 0, 0, 0, 24],
            &[1, 0, 2, 65],
            &[9],
        ] {
            assert!(read_message(&mut &*bytes).await.is_err());
        }
    }
}
