use anyhow::{Context, Result, ensure};
use quinn::{Connection, rustls};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path, sync::Arc};

const ALPN: &[u8] = b"anyremote-session-2";
pub(super) const NAME: &str = "anyremote-session";

/// Private credential plus the trusted peer authority. No Debug implementation.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    certificate: Vec<u8>,
    key: Vec<u8>,
    authority: Vec<u8>,
}
impl Identity {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            fs::metadata(path)?.len() <= 1024 * 1024,
            "TLS identity file is too large"
        );
        serde_json::from_slice(&fs::read(path).context("read TLS identity")?)
            .context("parse TLS identity")
    }
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.certificate)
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

/// Creates server.json/client.json with distinct keys. Never replaces files.
/// The CA private key is discarded. Keep both files private; transfer the client
/// credential through a trusted path. Windows uses the directory's inherited ACL.
pub fn generate_identity_pair(directory: &Path) -> Result<()> {
    use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
    ensure!(
        !directory.join("server.json").exists() && !directory.join("client.json").exists(),
        "identity files already exist"
    );
    fs::create_dir_all(directory)?;
    let ca_key = KeyPair::generate()?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = params.self_signed(&ca_key)?;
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

pub(super) fn server_config(identity: &Identity) -> Result<quinn::ServerConfig> {
    let verifier =
        rustls::server::WebPkiClientVerifier::builder(Arc::new(identity.roots()?)).build()?;
    let mut tls = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    config.transport_config(super::transport_config());
    Ok(config)
}
pub(super) fn client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(identity.roots()?)
        .with_client_auth_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    config.transport_config(super::transport_config());
    Ok(config)
}
pub(super) fn peer_identity(connection: &Connection) -> Result<String> {
    let identity = connection
        .peer_identity()
        .context("missing authenticated certificate")?;
    let chain = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("unexpected peer certificate type"))?;
    Ok(fingerprint(
        chain
            .first()
            .context("empty peer certificate chain")?
            .as_ref(),
    ))
}
fn fingerprint(certificate: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, certificate).as_ref() {
        write!(result, "{byte:02x}").expect("String write cannot fail");
    }
    result
}
