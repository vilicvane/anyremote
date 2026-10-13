use crate::identity::{Identity, SERVER_NAME};
use anyhow::{Context, Result};
use std::{net::SocketAddr, sync::Arc, time::Duration};

pub fn config() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(2u32.into())
        .send_window(8 * 1024 * 1024)
        .stream_receive_window((4u32 * 1024 * 1024).into())
        .receive_window((8u32 * 1024 * 1024).into())
        .datagram_receive_buffer_size(None)
        // Liveness recovery only; never a frame or input batching timer.
        .max_idle_timeout(Some(Duration::from_secs(12).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(3)));
    Arc::new(config)
}

pub async fn connect(
    address: SocketAddr,
    identity: &Identity,
) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let bind = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut endpoint = quinn::Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(identity.client_config()?);
    let connection = tokio::time::timeout(
        Duration::from_secs(10),
        endpoint.connect(address, SERVER_NAME)?,
    )
    .await
    .context("QUIC handshake deadline")??;
    Ok((endpoint, connection))
}

pub struct CloseOnDrop(pub quinn::Connection);
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"experiment session ended");
    }
}
