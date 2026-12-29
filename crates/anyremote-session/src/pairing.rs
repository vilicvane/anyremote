//! Multi-client trust registry, single-file pairing bundles, and online
//! one-time QUIC pairing over `anyremote-pair-1`.

use crate::transport::{
    Identity, read_message_with_timeout,
    tls::{NAME, fingerprint, negotiated_alpn, pairing_client_config, peer_certificate_der},
    write_message,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use quinn::{Connection, Endpoint};
use ring::rand::SecureRandom as _;
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const PAIRING_ALPN: &[u8] = b"anyremote-pair-1";
pub const PAIRING_BUNDLE_FORMAT: &str = "anyremote-pairing-bundle-v1";
const PAIRING_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_ATTEMPTS: u8 = 5;
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let rng = ring::rand::SystemRandom::new();
    let mut out = [0u8; N];
    rng.fill(&mut out)
        .map_err(|_| anyhow::anyhow!("system CSPRNG unavailable"))?;
    Ok(out)
}

pub(crate) fn random_hex(byte_len: usize) -> Result<String> {
    use std::fmt::Write as _;
    let rng = ring::rand::SystemRandom::new();
    let mut bytes = vec![0u8; byte_len];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("system CSPRNG unavailable"))?;
    let mut hex = String::with_capacity(byte_len * 2);
    for b in bytes {
        write!(hex, "{b:02x}").expect("string write");
    }
    Ok(hex)
}

pub fn normalize_pairing_code(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(12);
    for ch in raw.chars() {
        if ch == '-' || ch.is_ascii_whitespace() {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        ensure!(
            CODE_ALPHABET.contains(&(upper as u8)),
            "配对码包含无效字符：{ch}"
        );
        out.push(upper);
    }
    ensure!(
        out.len() == 12,
        "配对码长度应为 12 位（例如 ABCD-EFGH-JKLM）。"
    );
    Ok(out)
}

fn generate_human_code() -> Result<(String, String)> {
    let bytes = random_bytes::<12>()?;
    let mut normalized = String::with_capacity(12);
    let mut formatted = String::with_capacity(14);
    for (i, b) in bytes.into_iter().enumerate() {
        if i == 4 || i == 8 {
            formatted.push('-');
        }
        let ch = CODE_ALPHABET[usize::from(b & 31)] as char;
        normalized.push(ch);
        formatted.push(ch);
    }
    Ok((normalized, formatted))
}

fn derive_pairing_key(server_fingerprint: &str, normalized_code: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(96);
    input.extend_from_slice(b"anyremote-pair-key-v1:");
    input.extend_from_slice(server_fingerprint.to_ascii_lowercase().as_bytes());
    input.push(b':');
    input.extend_from_slice(normalized_code.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &input);
    let mut key = [0u8; 32];
    key.copy_from_slice(digest.as_ref());
    key
}

fn proof_payload(
    label: &[u8],
    server_cert: &[u8],
    client_cert: &[u8],
    client_nonce: &[u8],
    client_name: Option<&str>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(
        label.len() + server_cert.len() + client_cert.len() + client_nonce.len() + 64,
    );
    let push_chunk = |out: &mut Vec<u8>, data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    };
    push_chunk(&mut buf, label);
    push_chunk(&mut buf, server_cert);
    push_chunk(&mut buf, client_cert);
    push_chunk(&mut buf, client_nonce);
    if let Some(name) = client_name {
        push_chunk(&mut buf, name.as_bytes());
    }
    buf
}

fn compute_hmac(key: &[u8; 32], payload: &[u8]) -> Vec<u8> {
    let signing_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&signing_key, payload).as_ref().to_vec()
}

fn verify_hmac(key: &[u8; 32], payload: &[u8], tag: &[u8]) -> bool {
    let verify_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::verify(&verify_key, payload, tag).is_ok()
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("path requires a parent directory")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}-{}-{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("state"),
        std::process::id(),
        random_hex(6)?
    ));
    let bytes = serde_json::to_vec_pretty(value)?;
    let written = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    let mut last_error = None;
    for attempt in 0..16u32 {
        match fs::rename(&temp, path) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(5 | 32)) =>
            {
                last_error = Some(error);
                if attempt < 15 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        10 + u64::from(attempt).min(4) * 5,
                    ));
                }
            }
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(error.into());
            }
        }
    }
    let _ = fs::remove_file(&temp);
    Err(last_error
        .unwrap_or_else(|| std::io::Error::other("rename failed"))
        .into())
}

pub fn sanitize_device_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizedClient {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub certificate_base64: String,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedClients {
    clients: Vec<AuthorizedClient>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivePairingRecord {
    id: String,
    key_base64: String,
    expires_at_ms: u64,
    remaining_attempts: u8,
}

impl ActivePairingRecord {
    fn is_live(&self, now_ms: u64) -> bool {
        now_ms < self.expires_at_ms && self.remaining_attempts > 0
    }

    fn key(&self) -> Result<[u8; 32]> {
        let decoded = BASE64
            .decode(&self.key_base64)
            .context("decode pairing key")?;
        decoded
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid pairing key length"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedPairingCode {
    pub code: String,
    pub server_fingerprint: String,
    pub expires_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingBundle {
    pub format: String,
    pub name: String,
    pub addresses: Vec<String>,
    pub identity: Identity,
}

impl PairingBundle {
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        write_json_atomic(path, self)
    }
}

pub enum ImportedCredential {
    Bundle(PairingBundle),
    Identity(Identity),
}

impl ImportedCredential {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            fs::metadata(path)?.len() <= 1024 * 1024,
            "身份或配对包文件过大"
        );
        let bytes = fs::read(path).context("读取身份或配对包文件")?;
        Self::from_json_bytes(&bytes)
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).context("解析 JSON 身份或配对包")?;
        if value.get("format").and_then(serde_json::Value::as_str) == Some(PAIRING_BUNDLE_FORMAT) {
            let bundle: PairingBundle = serde_json::from_value(value).context("配对包内容无效")?;
            ensure!(!bundle.name.trim().is_empty(), "配对包缺少远端名称");
            ensure!(
                !bundle.identity.certificate_der().is_empty()
                    && !bundle.identity.authority_der().is_empty(),
                "配对包中的证书无效"
            );
            Ok(Self::Bundle(bundle))
        } else {
            Ok(Self::Identity(Identity::from_json_bytes(bytes)?))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPairingUri {
    pub address: SocketAddr,
    pub server_fingerprint: Option<String>,
    pub code: String,
    pub name: Option<String>,
}

fn percent_encode(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").expect("write hex");
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            ensure!(i + 2 < bytes.len(), "连接串中的转义格式无效");
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .context("连接串中的十六进制字符无效")?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .context("连接串中的十六进制字符无效")?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("连接串包含非 UTF-8 文本")
}

pub fn format_pairing_uri(
    address: &str,
    server_fingerprint: &str,
    code: &str,
    server_name: &str,
) -> String {
    format!(
        "anyremote://pair?addr={}&fp={}&code={}&name={}",
        percent_encode(address),
        percent_encode(server_fingerprint),
        percent_encode(code),
        percent_encode(server_name),
    )
}

pub fn parse_pairing_uri(raw: &str) -> Result<ParsedPairingUri> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("anyremote://pair?")
        .or_else(|| trimmed.strip_prefix("ANYREMOTE://PAIR?"))
        .context("配对链接应以 anyremote://pair? 开头")?;
    let mut addr = None;
    let mut fp = None;
    let mut code = None;
    let mut name = None;
    for part in rest.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=').context("配对链接查询参数格式无效")?;
        let decoded = percent_decode(v)?;
        match k {
            "addr" => addr = Some(decoded),
            "fp" => fp = Some(decoded),
            "code" => code = Some(decoded),
            "name" => {
                let clean = decoded.trim().to_owned();
                if !clean.is_empty() && !clean.chars().any(char::is_control) {
                    name = Some(clean);
                }
            }
            _ => {}
        }
    }
    let address: SocketAddr = addr
        .context("配对链接缺少 addr 参数")?
        .parse()
        .ok()
        .filter(|a: &SocketAddr| a.port() != 0)
        .context("配对链接中的地址无效")?;
    let normalized_code = normalize_pairing_code(&code.context("配对链接缺少 code 参数")?)?;
    if let Some(ref fingerprint) = fp {
        ensure!(
            fingerprint.len() == 64 && fingerprint.chars().all(|c| c.is_ascii_hexdigit()),
            "配对链接中的服务器指纹无效"
        );
    }
    Ok(ParsedPairingUri {
        address,
        server_fingerprint: fp.map(|s| s.to_ascii_lowercase()),
        code: format!(
            "{}-{}-{}",
            &normalized_code[0..4],
            &normalized_code[4..8],
            &normalized_code[8..12]
        ),
        name,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

struct TrustState {
    server_name: String,
    clients: Vec<AuthorizedClient>,
    active_pairing: Option<ActivePairingRecord>,
    clients_stamp: Option<FileStamp>,
    pairing_stamp: Option<FileStamp>,
}

pub struct ServerTrust {
    identity: Identity,
    fingerprint: String,
    allows_pairing: bool,
    state_dir: Option<PathBuf>,
    state: Mutex<TrustState>,
}

impl fmt::Debug for ServerTrust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerTrust")
            .field("fingerprint", &self.fingerprint)
            .field("allows_pairing", &self.allows_pairing)
            .finish()
    }
}

impl ServerTrust {
    pub fn legacy_identity(identity: Identity) -> Arc<Self> {
        let fingerprint = identity.fingerprint();
        Arc::new(Self {
            identity,
            fingerprint,
            allows_pairing: false,
            state_dir: None,
            state: Mutex::new(TrustState {
                server_name: "AnyRemote".into(),
                clients: Vec::new(),
                active_pairing: None,
                clients_stamp: None,
                pairing_stamp: None,
            }),
        })
    }

    pub fn in_memory(identity: Identity, server_name: impl Into<String>) -> Arc<Self> {
        let fingerprint = identity.fingerprint();
        Arc::new(Self {
            identity,
            fingerprint,
            allows_pairing: true,
            state_dir: None,
            state: Mutex::new(TrustState {
                server_name: server_name.into(),
                clients: Vec::new(),
                active_pairing: None,
                clients_stamp: None,
                pairing_stamp: None,
            }),
        })
    }

    pub fn open_directory(
        identity: Identity,
        server_name: impl Into<String>,
        state_dir: PathBuf,
    ) -> Result<Arc<Self>> {
        fs::create_dir_all(&state_dir)?;
        let fingerprint = identity.fingerprint();
        let trust = Arc::new(Self {
            identity,
            fingerprint,
            allows_pairing: true,
            state_dir: Some(state_dir),
            state: Mutex::new(TrustState {
                server_name: server_name.into(),
                clients: Vec::new(),
                active_pairing: None,
                clients_stamp: None,
                pairing_stamp: None,
            }),
        });
        trust.reload_from_disk()?;
        Ok(trust)
    }

    pub fn server_identity(&self) -> &Identity {
        &self.identity
    }

    pub fn server_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn allows_pairing_protocol(&self) -> bool {
        self.allows_pairing
    }

    fn clients_path(&self) -> Option<PathBuf> {
        self.state_dir
            .as_ref()
            .map(|d| d.join("authorized-clients.json"))
    }

    fn pairing_path(&self) -> Option<PathBuf> {
        self.state_dir
            .as_ref()
            .map(|d| d.join("active-pairing.json"))
    }

    pub fn reload_from_disk(&self) -> Result<()> {
        let Some(clients_path) = self.clients_path() else {
            return Ok(());
        };
        let pairing_path = self.pairing_path().expect("state_dir present");
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let next_clients_stamp = file_stamp(&clients_path);
        if next_clients_stamp != guard.clients_stamp {
            guard.clients = match fs::read(&clients_path) {
                Ok(bytes) => {
                    serde_json::from_slice::<SavedClients>(&bytes)
                        .context("parse authorized-clients.json")?
                        .clients
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error.into()),
            };
            guard.clients_stamp = next_clients_stamp;
        }
        let next_pairing_stamp = file_stamp(&pairing_path);
        if next_pairing_stamp != guard.pairing_stamp {
            guard.active_pairing = match fs::read(&pairing_path) {
                Ok(bytes) => Some(
                    serde_json::from_slice::<ActivePairingRecord>(&bytes)
                        .context("parse active-pairing.json")?,
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            guard.pairing_stamp = next_pairing_stamp;
        }
        Ok(())
    }

    fn persist_clients_locked(&self, guard: &mut TrustState) -> Result<()> {
        if let Some(path) = self.clients_path() {
            write_json_atomic(
                &path,
                &SavedClients {
                    clients: guard.clients.clone(),
                },
            )?;
            guard.clients_stamp = file_stamp(&path);
        }
        Ok(())
    }

    fn persist_pairing_locked(&self, guard: &mut TrustState) -> Result<()> {
        if let Some(path) = self.pairing_path() {
            if let Some(active) = &guard.active_pairing {
                write_json_atomic(&path, active)?;
                guard.pairing_stamp = file_stamp(&path);
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                guard.pairing_stamp = None;
            }
        }
        Ok(())
    }

    pub fn list_clients(&self) -> Result<Vec<AuthorizedClient>> {
        let _ = self.reload_from_disk();
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        Ok(guard.clients.clone())
    }

    pub fn revoke_client(&self, id_or_fingerprint: &str) -> Result<bool> {
        let _ = self.reload_from_disk();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let before = guard.clients.len();
        guard.clients.retain(|c| {
            c.id != id_or_fingerprint && !c.fingerprint.eq_ignore_ascii_case(id_or_fingerprint)
        });
        let removed = guard.clients.len() != before;
        if removed {
            self.persist_clients_locked(&mut guard)?;
        }
        Ok(removed)
    }

    pub fn issue_pairing_code(&self, ttl: Duration) -> Result<IssuedPairingCode> {
        ensure!(self.allows_pairing, "server pairing is not enabled");
        let _ = self.reload_from_disk();
        let (normalized, formatted) = generate_human_code()?;
        let key = derive_pairing_key(&self.fingerprint, &normalized);
        let expires_at_ms = unix_now_ms().saturating_add(
            u64::try_from(ttl.as_millis())
                .unwrap_or(300_000)
                .max(10_000),
        );
        let record = ActivePairingRecord {
            id: random_hex(8)?,
            key_base64: BASE64.encode(key),
            expires_at_ms,
            remaining_attempts: DEFAULT_MAX_ATTEMPTS,
        };
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.active_pairing = Some(record);
        self.persist_pairing_locked(&mut guard)?;
        Ok(IssuedPairingCode {
            code: formatted,
            server_fingerprint: self.fingerprint.clone(),
            expires_at_ms,
        })
    }

    pub fn clear_pairing_code(&self) -> Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.active_pairing = None;
        self.persist_pairing_locked(&mut guard)
    }

    pub fn active_pairing_expiry_ms(&self) -> Option<u64> {
        let _ = self.reload_from_disk();
        let now = unix_now_ms();
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .active_pairing
            .as_ref()
            .filter(|p| p.is_live(now))
            .map(|p| p.expires_at_ms)
    }

    pub fn issue_pairing_bundle(
        &self,
        device_label: &str,
        addresses: Vec<String>,
    ) -> Result<(AuthorizedClient, PairingBundle)> {
        let _ = self.reload_from_disk();
        let client_identity = Identity::generate_client(self.identity.certificate_der().to_vec())?;
        let client_fp = client_identity.fingerprint();
        let clean_label = {
            let clean = sanitize_device_name(device_label);
            if clean.is_empty() {
                "导出配对设备".to_owned()
            } else {
                clean
            }
        };
        let authorized = AuthorizedClient {
            id: random_hex(8)?,
            name: clean_label,
            fingerprint: client_fp,
            certificate_base64: BASE64.encode(client_identity.certificate_der()),
            paired_at_ms: unix_now_ms(),
            last_connected_at_ms: None,
        };
        let server_name = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.clients.push(authorized.clone());
            self.persist_clients_locked(&mut guard)?;
            guard.server_name.clone()
        };
        Ok((
            authorized,
            PairingBundle {
                format: PAIRING_BUNDLE_FORMAT.to_owned(),
                name: server_name,
                addresses,
                identity: client_identity,
            },
        ))
    }

    pub(crate) fn is_certificate_authorized(&self, cert_der: &[u8]) -> bool {
        let _ = self.reload_from_disk();
        let fp = fingerprint(cert_der);
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.clients.iter().any(|c| c.fingerprint == fp)
    }

    pub fn is_fingerprint_authorized(&self, peer_fingerprint: &str) -> bool {
        let _ = self.reload_from_disk();
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .clients
            .iter()
            .any(|c| c.fingerprint.eq_ignore_ascii_case(peer_fingerprint))
    }

    /// Updates the stored display name of an already-authorized client (for
    /// example, replacing the placeholder label of an exported pairing bundle
    /// with the client's reported hostname upon connection). Returns `Ok(true)`
    /// if the persisted entry changed.
    pub fn record_client_name(&self, peer_fingerprint: &str, name: &str) -> Result<bool> {
        let clean_name = sanitize_device_name(name);
        if clean_name.is_empty() {
            return Ok(false);
        }
        let _ = self.reload_from_disk();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard
            .clients
            .iter_mut()
            .find(|c| c.fingerprint.eq_ignore_ascii_case(peer_fingerprint))
        else {
            return Ok(false);
        };
        if entry.name == clean_name {
            return Ok(false);
        }
        entry.name = clean_name;
        self.persist_clients_locked(&mut guard)?;
        Ok(true)
    }

    pub(crate) fn has_active_pairing_window(&self) -> bool {
        if !self.allows_pairing {
            return false;
        }
        let _ = self.reload_from_disk();
        let now = unix_now_ms();
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .active_pairing
            .as_ref()
            .is_some_and(|p| p.is_live(now))
    }

    /// Confirms that a session-ALPN connection is genuinely authorized (never
    /// merely admitted by an open pairing window!) and records `last_connected_at_ms`.
    /// Returns `Ok(true)` if matched in `AuthorizedClients`, `Ok(false)` if
    /// admitted via the legacy CA root.
    pub(crate) fn confirm_session_client(&self, connection: &Connection) -> Result<bool> {
        let cert_der = peer_certificate_der(connection)?;
        let fp = fingerprint(&cert_der);
        let _ = self.reload_from_disk();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.clients.iter_mut().find(|c| c.fingerprint == fp) {
            entry.last_connected_at_ms = Some(unix_now_ms());
            let _ = self.persist_clients_locked(&mut guard);
            return Ok(true);
        }
        drop(guard);
        if self.identity.has_separate_ca() {
            let verifier = quinn::rustls::server::WebPkiClientVerifier::builder(Arc::new(
                self.identity.roots()?,
            ))
            .build()?;
            let cert = quinn::rustls::pki_types::CertificateDer::from(cert_der);
            let now = quinn::rustls::pki_types::UnixTime::now();
            if verifier.verify_client_cert(&cert, &[], now).is_ok() {
                return Ok(false);
            }
        }
        bail!("unauthorized client certificate")
    }

    fn complete_online_pairing(
        &self,
        client_cert_der: &[u8],
        request: &PairRequest,
    ) -> Result<(String, Vec<u8>)> {
        ensure!(self.allows_pairing, "server pairing is not enabled");
        let clean_name = sanitize_device_name(&request.client_name);
        let client_name = if clean_name.is_empty() {
            "AnyRemote 客户端".to_owned()
        } else {
            clean_name
        };
        let client_nonce = BASE64
            .decode(&request.client_nonce_base64)
            .context("invalid client nonce")?;
        ensure!(client_nonce.len() == 32, "invalid client nonce size");
        let client_proof = BASE64
            .decode(&request.client_proof_base64)
            .context("invalid client proof")?;

        let _ = self.reload_from_disk();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = unix_now_ms();
        let Some(active) = guard.active_pairing.as_mut() else {
            bail!("服务器上没有正在生效的配对码");
        };
        if !active.is_live(now) {
            guard.active_pairing = None;
            let _ = self.persist_pairing_locked(&mut guard);
            bail!("配对码已过期，请在被控端重新生成");
        }
        let key = active.key()?;
        let expected_payload = proof_payload(
            b"anyremote-pair-client-v1",
            self.identity.certificate_der(),
            client_cert_der,
            &client_nonce,
            Some(&request.client_name),
        );
        if !verify_hmac(&key, &expected_payload, &client_proof) {
            active.remaining_attempts = active.remaining_attempts.saturating_sub(1);
            if active.remaining_attempts == 0 {
                guard.active_pairing = None;
            }
            let _ = self.persist_pairing_locked(&mut guard);
            bail!("配对码不正确");
        }

        // One-time code succeeded: consume it immediately and register the client.
        guard.active_pairing = None;
        self.persist_pairing_locked(&mut guard)?;

        let client_fp = fingerprint(client_cert_der);
        if let Some(existing) = guard
            .clients
            .iter_mut()
            .find(|c| c.fingerprint == client_fp)
        {
            existing.name = client_name;
            existing.paired_at_ms = now;
        } else {
            guard.clients.push(AuthorizedClient {
                id: random_hex(8)?,
                name: client_name,
                fingerprint: client_fp,
                certificate_base64: BASE64.encode(client_cert_der),
                paired_at_ms: now,
                last_connected_at_ms: Some(now),
            });
        }
        self.persist_clients_locked(&mut guard)?;

        let reply_payload = proof_payload(
            b"anyremote-pair-server-v1",
            self.identity.certificate_der(),
            client_cert_der,
            &client_nonce,
            None,
        );
        let server_proof = compute_hmac(&key, &reply_payload);
        Ok((guard.server_name.clone(), server_proof))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairRequest {
    client_name: String,
    client_nonce_base64: String,
    client_proof_base64: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PairResponse {
    Paired {
        server_name: String,
        server_proof_base64: String,
    },
    Rejected {
        message: String,
    },
}

pub(crate) async fn serve_pairing_connection(connection: Connection, trust: Arc<ServerTrust>) {
    let outcome = tokio::time::timeout(PAIRING_TIMEOUT, async {
        ensure!(
            negotiated_alpn(&connection).as_deref() == Some(PAIRING_ALPN),
            "unexpected ALPN on pairing handler"
        );
        let client_cert = peer_certificate_der(&connection)?;
        let (mut send, mut recv) = connection.accept_bi().await?;
        let request: PairRequest = read_message_with_timeout(&mut recv, PAIRING_TIMEOUT).await?;
        let response = match trust.complete_online_pairing(&client_cert, &request) {
            Ok((server_name, server_proof)) => PairResponse::Paired {
                server_name,
                server_proof_base64: BASE64.encode(server_proof),
            },
            Err(error) => PairResponse::Rejected {
                message: error.to_string(),
            },
        };
        write_message(&mut send, &response).await?;
        send.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
        Ok::<(), anyhow::Error>(())
    })
    .await;
    let _ = outcome;
    connection.close(0u32.into(), b"pairing finished");
}

pub struct PairedRemote {
    pub server_name: String,
    pub server_fingerprint: String,
    pub identity: Identity,
}

/// Complete mutual online pairing with a server using an active one-time pairing
/// code (either from an `anyremote://pair?...` URI or typed manually with `address`).
pub async fn pair_online(
    address: SocketAddr,
    code: &str,
    expected_server_fingerprint: Option<&str>,
    client_device_name: &str,
) -> Result<PairedRemote> {
    let normalized = normalize_pairing_code(code)?;
    let expected_fp = expected_server_fingerprint.map(|s| s.trim().to_ascii_lowercase());
    if let Some(ref fp) = expected_fp {
        ensure!(
            fp.len() == 64 && fp.chars().all(|c| c.is_ascii_hexdigit()),
            "服务器证书指纹格式无效"
        );
    }
    let client_identity = Identity::generate_client(Vec::new())?;
    let bind = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut endpoint = Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(pairing_client_config(&client_identity, expected_fp)?);

    tokio::time::timeout(PAIRING_TIMEOUT, async {
        let connection = endpoint.connect(address, NAME)?.await.map_err(|err| {
            if crate::transport::is_alpn_protocol_mismatch(&err) {
                anyhow::anyhow!(
                    "pairing protocol version mismatch (client protocol v{}): {err}",
                    crate::PROTOCOL_VERSION
                )
            } else {
                anyhow::Error::new(err)
                    .context("无法连接到远端配对端口，请检查地址、防火墙或配对码状态")
            }
        })?;
        let server_cert_der = peer_certificate_der(&connection)?;
        let server_fp = fingerprint(&server_cert_der);
        let key = derive_pairing_key(&server_fp, &normalized);
        let nonce = random_bytes::<32>()?;
        let client_payload = proof_payload(
            b"anyremote-pair-client-v1",
            &server_cert_der,
            client_identity.certificate_der(),
            &nonce,
            Some(client_device_name),
        );
        let client_proof = compute_hmac(&key, &client_payload);
        let (mut send, mut recv) = connection.open_bi().await?;
        write_message(
            &mut send,
            &PairRequest {
                client_name: client_device_name.to_owned(),
                client_nonce_base64: BASE64.encode(nonce),
                client_proof_base64: BASE64.encode(client_proof),
            },
        )
        .await?;
        send.finish()?;
        let reply: PairResponse = read_message_with_timeout(&mut recv, PAIRING_TIMEOUT).await?;
        connection.close(0u32.into(), b"pairing complete");
        match reply {
            PairResponse::Rejected { message } => bail!("{message}"),
            PairResponse::Paired {
                server_name,
                server_proof_base64,
            } => {
                let server_proof = BASE64
                    .decode(&server_proof_base64)
                    .context("invalid server pairing proof")?;
                let expected_server_payload = proof_payload(
                    b"anyremote-pair-server-v1",
                    &server_cert_der,
                    client_identity.certificate_der(),
                    &nonce,
                    None,
                );
                ensure!(
                    verify_hmac(&key, &expected_server_payload, &server_proof),
                    "远端配对证明校验失败"
                );
                Ok(PairedRemote {
                    server_name,
                    server_fingerprint: server_fp,
                    identity: client_identity.with_authority(server_cert_der),
                })
            }
        }
    })
    .await
    .context("在线配对超时")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Server, connect, generate_identity_pair};

    fn temp_dir(tag: &str) -> Result<PathBuf> {
        let path = std::env::temp_dir().join(format!(
            "anyremote-pairing-{tag}-{}-{}",
            std::process::id(),
            random_hex(6)?
        ));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[tokio::test]
    async fn online_code_and_bundle_pair_multiple_clients_and_support_revocation() -> Result<()> {
        let dir = temp_dir("multi")?;
        let server_identity = Identity::generate_server()?;
        let trust = ServerTrust::open_directory(server_identity, "办公室主机", dir.clone())?;
        let server = Arc::new(Server::bind_with_trust(
            "127.0.0.1:0".parse()?,
            trust.clone(),
        )?);
        let addr = server.local_addr()?;
        let server_close_handle = server.clone();

        let accept_loop = tokio::spawn(async move {
            let mut accepted = Vec::new();
            loop {
                match server.accept().await {
                    Ok(link) => {
                        accepted.push((link.peer_id.clone(), link.paired_client));
                        link.connection.close(0u32.into(), b"test ok");
                    }
                    Err(error) => {
                        if format!("{error:#}").contains("server endpoint closed") {
                            break;
                        }
                    }
                }
            }
            accepted
        });

        // 1. An unpaired client cannot open a normal session even while a pairing code is active.
        let issued = trust.issue_pairing_code(Duration::from_secs(120))?;
        let rogue = Identity::generate_client(trust.server_identity().certificate_der().to_vec())?;
        if let Ok(mut rogue_link) = connect(addr, &rogue).await {
            assert!(
                crate::read_message::<_, crate::ServerEvent>(&mut rogue_link.control.recv)
                    .await
                    .is_err()
            );
        }

        // 2. Wrong pairing code fails without consuming all attempts; right code succeeds once.
        assert!(
            pair_online(addr, "WWWW-XXXX-YYYY", None, "笔记本 A")
                .await
                .is_err()
        );
        let uri = format_pairing_uri(
            &addr.to_string(),
            &issued.server_fingerprint,
            &issued.code,
            "办公室主机",
        );
        let parsed = parse_pairing_uri(&uri)?;
        assert_eq!(parsed.address, addr);
        assert_eq!(parsed.name.as_deref(), Some("办公室主机"));

        let paired_a = pair_online(
            parsed.address,
            &parsed.code,
            parsed.server_fingerprint.as_deref(),
            "笔记本 A",
        )
        .await?;
        assert_eq!(paired_a.server_name, "办公室主机");

        // Reusing the one-time code fails immediately.
        assert!(
            pair_online(addr, &parsed.code, None, "另一台电脑")
                .await
                .is_err()
        );

        // 3. Export an offline single-file pairing bundle for Client B.
        let (client_b_record, bundle_b) =
            trust.issue_pairing_bundle("授权控制端", vec![addr.to_string()])?;
        let bundle_path = dir.join("office.anyremote.json");
        bundle_b.save_atomic(&bundle_path)?;
        let ImportedCredential::Bundle(loaded_b) = ImportedCredential::load(&bundle_path)? else {
            panic!("expected bundle");
        };
        assert_eq!(loaded_b.name, "办公室主机");

        // Updating Client B's stored name when it reports its hostname persists across reloads.
        assert!(trust.record_client_name(&client_b_record.fingerprint, "  WSH-SURFACE\n ")?);
        assert!(!trust.record_client_name(&client_b_record.fingerprint, "WSH-SURFACE")?);
        assert!(!trust.record_client_name(&client_b_record.fingerprint, "   \r\n")?);
        assert!(!trust.record_client_name("0".repeat(64).as_str(), "Ghost")?);
        let reloaded = ServerTrust::open_directory(
            trust.server_identity().clone(),
            "办公室主机",
            dir.clone(),
        )?;
        assert_eq!(
            reloaded
                .list_clients()?
                .iter()
                .find(|c| c.fingerprint == client_b_record.fingerprint)
                .map(|c| c.name.as_str()),
            Some("WSH-SURFACE")
        );

        // Both Client A and Client B can establish authenticated session channels.
        let link_a = connect(addr, &paired_a.identity).await?;
        assert_eq!(link_a.peer_id, paired_a.server_fingerprint);
        let link_b = connect(addr, &loaded_b.identity).await?;
        assert_eq!(link_b.peer_id, trust.server_fingerprint());

        // 4. Revoke Client A -> Client A is immediately rejected, Client B continues to work.
        assert_eq!(trust.list_clients()?.len(), 2);
        assert!(trust.revoke_client(&paired_a.identity.fingerprint())?);
        assert_eq!(trust.list_clients()?.len(), 1);
        if let Ok(mut revoked_link) = connect(addr, &paired_a.identity).await {
            assert!(
                crate::read_message::<_, crate::ServerEvent>(&mut revoked_link.control.recv)
                    .await
                    .is_err()
            );
        }
        let link_b2 = connect(addr, &loaded_b.identity).await?;
        assert_eq!(link_b2.peer_id, trust.server_fingerprint());
        // Wait for the server accept loop to record link_b2 before closing the endpoint.
        let _ = tokio::time::timeout(Duration::from_millis(200), link_b2.connection.closed()).await;

        server_close_handle.close();
        let accepted = accept_loop.await?;
        assert_eq!(
            accepted,
            vec![
                (paired_a.identity.fingerprint(), true),
                (client_b_record.fingerprint.clone(), true),
                (client_b_record.fingerprint, true),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_ca_identity_continues_to_work_with_server_trust() -> Result<()> {
        let dir = temp_dir("legacy")?;
        let id_dir = dir.join("ids");
        generate_identity_pair(&id_dir)?;
        let server_id = Identity::load(&id_dir.join("server.json"))?;
        let legacy_client = Identity::load(&id_dir.join("client.json"))?;
        let trust = ServerTrust::open_directory(server_id, "旧身份兼容主机", dir.join("state"))?;
        let server = Server::bind_with_trust("127.0.0.1:0".parse()?, trust.clone())?;
        let addr = server.local_addr()?;

        let host = tokio::spawn(async move { server.accept().await });
        let client = connect(addr, &legacy_client).await?;
        let accepted = host.await??;
        assert!(!accepted.paired_client);
        assert_eq!(accepted.peer_id, legacy_client.fingerprint());
        drop(client);
        drop(accepted);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
