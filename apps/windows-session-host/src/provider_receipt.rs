//! Private durable proof shared by the coordinator and provider. Only the actual
//! native Close callback may write this record; absence never proves no connection.
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

pub const FILE_NAME: &str = "provider-close.json";
pub const MAX_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub run_id: String,
    pub generation: u64,
    pub target_session_id: u32,
    pub target_logon_time_100ns: i64,
    pub target_authentication_id: u64,
    pub user_sid: String,
    pub controller_pid: u32,
    pub controller_created_100ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closed {
    pub binding: Binding,
    pub provider_pid: u32,
    pub provider_created_100ns: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl Closed {
    fn encode(&self) -> io::Result<Vec<u8>> {
        if self.provider_pid == 0 || self.provider_created_100ns == 0 {
            return Err(invalid("invalid provider process identity"));
        }
        let bytes = serde_json::to_vec(self).map_err(|e| invalid(e.to_string()))?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("provider close receipt exceeds its bound"));
        }
        Ok(bytes)
    }
}

/// Empty means unproven. A partial, foreign or malformed receipt is an error,
/// never an inferred successful close. Callers must verify its protected ACL.
pub fn decode(bytes: &[u8], expected: &Binding) -> io::Result<Option<Closed>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > MAX_BYTES {
        return Err(invalid("provider close receipt exceeds its bound"));
    }
    let receipt: Closed = serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))?;
    if &receipt.binding != expected {
        return Err(invalid(
            "provider close receipt belongs to another authorization",
        ));
    }
    receipt.encode()?;
    Ok(Some(receipt))
}

/// Read a bounded complete record. Reads during a failed/incomplete write remain
/// unproven; the actual Close writer flushes before it signals the notification.
pub fn read(path: &Path, expected: &Binding) -> io::Result<Option<Closed>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err(invalid("invalid provider close receipt file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    decode(&bytes, expected)
}

#[cfg(windows)]
pub struct Writer {
    state: std::sync::Mutex<(std::fs::File, bool)>,
    bytes: Vec<u8>,
}

#[cfg(windows)]
impl Writer {
    /// Open the coordinator's pre-created, protected empty file before entering
    /// impersonating callbacks. Sharing permits readers but excludes other writers
    /// and deletion while this exact provider lifetime retains its handle.
    pub fn open(path: &Path, binding: Binding) -> io::Result<Self> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes},
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1) // FILE_SHARE_READ; never open a replacement writer.
            .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT.
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != 0 || metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid(
                "provider close receipt must be an empty regular file",
            ));
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: The current pseudo handle is borrowed and all output buffers are valid.
        let pid = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
            .map_err(|error| io::Error::other(error.to_string()))?;
            GetCurrentProcessId()
        };
        let bytes = Closed {
            binding,
            provider_pid: pid,
            provider_created_100ns: (u64::from(created.dwHighDateTime) << 32)
                | u64::from(created.dwLowDateTime),
        }
        .encode()?;
        Ok(Self {
            state: std::sync::Mutex::new((file, false)),
            bytes,
        })
    }

    /// Call exclusively from actual native Close. The retained handle avoids
    /// reopening under RPC impersonation; the fixed record can be retried after
    /// a write failure, and duplicates are idempotent after successful flush.
    pub fn closed(&self) -> io::Result<()> {
        use std::io::{Seek, Write};
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("receipt writer poisoned"))?;
        if state.1 {
            return Ok(());
        }
        state.0.rewind()?;
        state.0.write_all(&self.bytes)?;
        state.0.set_len(self.bytes.len() as u64)?;
        state.0.sync_all()?;
        state.1 = true;
        Ok(())
    }
}

#[cfg(test)]
#[path = "provider_receipt_tests.rs"]
mod tests;
