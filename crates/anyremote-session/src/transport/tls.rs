use crate::pairing::{PAIRING_ALPN, ServerTrust};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use quinn::{Connection, rustls};
use rustls::{
    DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{fs, io::Write, path::Path, sync::Arc};

mod base64_bytes {
    use super::*;
    use serde::de::{self, SeqAccess, Visitor};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        struct BytesOrBase64;

        impl<'de> Visitor<'de> for BytesOrBase64 {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a base64 string or legacy byte array")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
                BASE64
                    .decode(value.trim())
                    .map_err(|err| E::custom(format!("invalid base64: {err}")))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(byte) = seq.next_element::<u8>()? {
                    bytes.push(byte);
                }
                Ok(bytes)
            }
        }

        deserializer.deserialize_any(BytesOrBase64)
    }
}

pub(crate) const NAME: &str = "anyremote-session";

pub(crate) fn session_alpn() -> Vec<u8> {
    format!("anyremote-session-{}", crate::PROTOCOL_VERSION).into_bytes()
}

/// Private credential plus the trusted peer authority. No Debug implementation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    #[serde(with = "base64_bytes")]
    certificate: Vec<u8>,
    #[serde(with = "base64_bytes")]
    key: Vec<u8>,
    #[serde(with = "base64_bytes")]
    authority: Vec<u8>,
}

impl Identity {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            fs::metadata(path)?.len() <= 1024 * 1024,
            "TLS identity file is too large"
        );
        Self::from_json_bytes(&fs::read(path).context("read TLS identity")?)
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let identity: Self = serde_json::from_slice(bytes).context("parse TLS identity")?;
        ensure!(
            !identity.certificate.is_empty()
                && !identity.key.is_empty()
                && !identity.authority.is_empty(),
            "TLS identity fields must not be empty"
        );
        Ok(identity)
    }

    pub fn save_new(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("identity path needs a parent")?;
        fs::create_dir_all(parent)?;
        let temp = parent.join(format!(
            ".identity-{}-{}.tmp",
            std::process::id(),
            crate::pairing::random_hex(8)?
        ));
        let write_result = (|| -> Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }

    /// Generates a standalone self-signed server credential suitable for dynamic
    /// multi-client pairing (`authority == certificate`).
    pub fn generate_server() -> Result<Self> {
        use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![NAME.to_owned()])?;
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let cert = params.self_signed(&key)?;
        let der = cert.der().to_vec();
        Ok(Self {
            certificate: der.clone(),
            key: key.serialize_der(),
            authority: der,
        })
    }

    /// Generates a self-signed client credential pinned to `authority_der`
    /// (pass an empty slice only for a transient pre-pairing handshake keypair).
    pub fn generate_client(authority_der: Vec<u8>) -> Result<Self> {
        use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![NAME.to_owned()])?;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.self_signed(&key)?;
        let der = cert.der().to_vec();
        Ok(Self {
            authority: if authority_der.is_empty() {
                der.clone()
            } else {
                authority_der
            },
            certificate: der,
            key: key.serialize_der(),
        })
    }

    pub fn with_authority(mut self, authority_der: Vec<u8>) -> Self {
        self.authority = authority_der;
        self
    }

    pub fn certificate_der(&self) -> &[u8] {
        &self.certificate
    }

    pub fn authority_der(&self) -> &[u8] {
        &self.authority
    }

    pub fn has_separate_ca(&self) -> bool {
        self.authority != self.certificate
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.certificate)
    }

    pub(crate) fn roots(&self) -> Result<rustls::RootCertStore> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(self.authority.clone()))?;
        Ok(roots)
    }

    pub(crate) fn key(&self) -> rustls::pki_types::PrivateKeyDer<'static> {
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
        identity.save_new(&directory.join(file))?;
    }
    Ok(())
}

#[derive(Debug)]
struct DynamicClientVerifier {
    trust: Arc<ServerTrust>,
    legacy_ca: Option<Arc<dyn ClientCertVerifier>>,
}

impl ClientCertVerifier for DynamicClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        if self.trust.is_certificate_authorized(end_entity.as_ref()) {
            return Ok(ClientCertVerified::assertion());
        }
        if let Some(legacy) = &self.legacy_ca
            && legacy
                .verify_client_cert(end_entity, intermediates, now)
                .is_ok()
        {
            return Ok(ClientCertVerified::assertion());
        }
        if self.trust.has_active_pairing_window() {
            // Only allows the TLS handshake to finish so `Server::accept` can
            // inspect ALPN; non-pairing ALPNs immediately re-check authorization.
            return Ok(ClientCertVerified::assertion());
        }
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct PairingServerVerifier {
    expected_fingerprint: Option<String>,
}

impl ServerCertVerifier for PairingServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.expected_fingerprint
            && !fingerprint(end_entity.as_ref()).eq_ignore_ascii_case(expected)
        {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub(super) fn server_config_with_trust(trust: Arc<ServerTrust>) -> Result<quinn::ServerConfig> {
    let identity = trust.server_identity();
    let legacy_ca = if identity.has_separate_ca() {
        Some(rustls::server::WebPkiClientVerifier::builder(Arc::new(identity.roots()?)).build()?)
    } else {
        None
    };
    let verifier = Arc::new(DynamicClientVerifier {
        trust: trust.clone(),
        legacy_ca,
    });
    let mut tls = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = if trust.allows_pairing_protocol() {
        vec![session_alpn(), PAIRING_ALPN.to_vec()]
    } else {
        vec![session_alpn()]
    };
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    config.transport_config(super::transport_config());
    Ok(config)
}

pub(super) fn client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    client_with_alpn(identity, session_alpn())
}

#[derive(Debug)]
struct PinnedOrCaServerVerifier {
    pinned_der: Vec<u8>,
    ca_verifier: Option<Arc<dyn ServerCertVerifier>>,
}

impl ServerCertVerifier for PinnedOrCaServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.pinned_der.as_slice() {
            return Ok(ServerCertVerified::assertion());
        }
        if let Some(verifier) = &self.ca_verifier {
            return verifier.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            );
        }
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn client_with_alpn(identity: &Identity, alpn: Vec<u8>) -> Result<quinn::ClientConfig> {
    let ca_verifier = identity
        .roots()
        .ok()
        .and_then(|roots| {
            rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
                .build()
                .ok()
        })
        .map(|v| v as Arc<dyn ServerCertVerifier>);
    let verifier = Arc::new(PinnedOrCaServerVerifier {
        pinned_der: identity.authority.clone(),
        ca_verifier,
    });
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.certificate.clone().into()], identity.key())?;
    tls.alpn_protocols = vec![alpn];
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    config.transport_config(super::transport_config());
    Ok(config)
}

pub(crate) fn pairing_client_config(
    client_identity: &Identity,
    expected_fingerprint: Option<String>,
) -> Result<quinn::ClientConfig> {
    let verifier = Arc::new(PairingServerVerifier {
        expected_fingerprint,
    });
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![client_identity.certificate.clone().into()],
            client_identity.key(),
        )?;
    tls.alpn_protocols = vec![PAIRING_ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    config.transport_config(super::transport_config());
    Ok(config)
}

pub(crate) fn peer_certificate_der(connection: &Connection) -> Result<Vec<u8>> {
    let identity = connection
        .peer_identity()
        .context("missing authenticated certificate")?;
    let chain = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("unexpected peer certificate type"))?;
    Ok(chain
        .first()
        .context("empty peer certificate chain")?
        .as_ref()
        .to_vec())
}

pub(crate) fn negotiated_alpn(connection: &Connection) -> Option<Vec<u8>> {
    let data = connection.handshake_data()?;
    let handshake = data
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()?;
    handshake.protocol
}

pub(super) fn peer_identity(connection: &Connection) -> Result<String> {
    Ok(fingerprint(&peer_certificate_der(connection)?))
}

pub fn fingerprint(certificate: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, certificate).as_ref() {
        write!(result, "{byte:02x}").expect("String write cannot fail");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn older_peer_is_rejected_before_session_channels_open() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-session-alpn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        generate_identity_pair(&dir)?;
        let server_id = Identity::load(&dir.join("server.json"))?;
        let client_id = Identity::load(&dir.join("client.json"))?;
        for file in ["server.json", "client.json"] {
            fs::remove_file(dir.join(file))?;
        }
        fs::remove_dir(dir)?;

        let server = crate::Server::bind("127.0.0.1:0".parse()?, &server_id)?;
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        let legacy = client_with_alpn(&client_id, b"anyremote-session-3".to_vec())?;
        let pending = endpoint.connect_with(legacy, server.local_addr()?, NAME)?;
        let (client, host) = tokio::join!(pending, server.accept());
        let client_err = client.expect_err("v3 peer must be rejected by v4 server");
        assert!(
            crate::transport::is_alpn_protocol_mismatch(&client_err),
            "expected ALPN mismatch classification, got: {client_err:#}"
        );
        let error = host.err().context("v3 peer established session channels")?;
        assert!(
            format!("{error:#}").to_lowercase().contains("protocol"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn identity_serializes_as_base64_and_reads_legacy_byte_arrays() -> Result<()> {
        let original = Identity::generate_server()?;
        let json = serde_json::to_vec_pretty(&original)?;
        let value: serde_json::Value = serde_json::from_slice(&json)?;
        for field in ["certificate", "key", "authority"] {
            assert!(
                value[field].is_string(),
                "expected base64 string for {field}, got {}",
                value[field]
            );
        }
        let roundtrip = Identity::from_json_bytes(&json)?;
        assert_eq!(roundtrip.certificate_der(), original.certificate_der());
        assert_eq!(roundtrip.authority_der(), original.authority_der());

        // Legacy byte-array identity files already on disk continue to load seamlessly.
        let legacy = serde_json::json!({
            "certificate": original.certificate,
            "key": original.key,
            "authority": original.authority,
        });
        let loaded_legacy = Identity::from_json_bytes(&serde_json::to_vec(&legacy)?)?;
        assert_eq!(loaded_legacy.certificate_der(), original.certificate_der());
        assert_eq!(loaded_legacy.authority_der(), original.authority_der());

        assert!(
            Identity::from_json_bytes(
                br#"{"certificate":"not!valid!b64","key":"AQID","authority":"AQID"}"#
            )
            .is_err()
        );
        Ok(())
    }
}
