//! Framing for one attachment-scoped exchange on a disposable QUIC stream.
//! Request metadata contains no filesystem paths. Bodies follow in manifest
//! order with a SHA-256 digest after each body, then a required stream FIN.
use anyhow::{Result, ensure};
pub use quinn::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAGIC: &[u8; 4] = b"ARX1";
pub const MAX_TEXT: u64 = 1024 * 1024;
pub const MAX_FILES: usize = 16;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Push,
    Pull,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub attachment: u64,
    pub operation: u64,
    pub direction: Direction,
}

/// Incomplete exchange streams are stopped in both directions. Control,
/// input and media on the authenticated connection keep their own lifetimes.
pub struct Stream {
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
    complete: bool,
}
impl Stream {
    pub async fn open(connection: &Connection, request: Request) -> Result<Self> {
        let (send, recv) = connection.open_bi().await?;
        let mut stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-10)?;
        stream.send.write_all(MAGIC).await?;
        crate::write_message(&mut stream.send, &request).await?;
        Ok(stream)
    }
    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, recv) = connection.accept_bi().await?;
        let stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-10)?;
        Ok(stream)
    }
    pub async fn request(&mut self) -> Result<Request> {
        let mut magic = [0; 4];
        self.recv.read_exact(&mut magic).await?;
        ensure!(&magic == MAGIC, "unrecognized exchange stream");
        let request: Request = crate::read_message(&mut self.recv).await?;
        ensure!(
            request.attachment != 0 && request.operation != 0,
            "invalid exchange identity"
        );
        Ok(request)
    }
    pub async fn end(&mut self) -> Result<()> {
        ensure!(
            self.recv.read(&mut [0]).await?.is_none(),
            "trailing exchange bytes"
        );
        Ok(())
    }
    pub fn complete(&mut self) {
        self.complete = true;
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(1u32.into());
            let _ = self.recv.stop(1u32.into());
        }
    }
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Ready,
    Done,
    Refused,
    Failed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileItem {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Manifest {
    Text { size: u64 },
    Files { files: Vec<FileItem> },
}

pub fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.encode_utf16().count() > 255
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return false;
    }
    // DOS device names also resolve through a filename extension and accept
    // superscript digits. Reject these before reaching a platform file API.
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    !matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        base.strip_prefix(prefix).is_some_and(|n| {
            n.len() == 1 && n.as_bytes()[0].is_ascii_digit() || matches!(n, "¹" | "²" | "³")
        })
    })
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Text { size } => ensure!(*size <= MAX_TEXT, "clipboard text exceeds limit"),
            Self::Files { files } => {
                ensure!((1..=MAX_FILES).contains(&files.len()), "invalid file count");
                let mut names = HashSet::new();
                let mut total = 0;
                for item in files {
                    ensure!(
                        valid_name(&item.name) && names.insert(item.name.to_uppercase()),
                        "invalid or duplicate file name"
                    );
                    ensure!(item.size <= MAX_BYTES - total, "file byte limit exceeded");
                    total += item.size;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exchange_accepts_only_bounded_unique_ordinary_file_names() {
        for name in [
            "",
            ".",
            "..",
            "name.",
            "bad ",
            "../other",
            r"a\b",
            "C:thing",
            "a:b",
            "bad?",
            "nUL.txt",
            "CON .log",
            "LPT¹.csv",
            "com9",
            "conout$",
        ] {
            assert!(!valid_name(name), "{name}");
        }
        assert!(valid_name("文档 🎶.txt"));
        let item = |name: &str, size| FileItem {
            name: name.into(),
            size,
        };
        assert!(Manifest::Text { size: MAX_TEXT + 1 }.validate().is_err());
        for files in [
            vec![],
            vec![item("a", MAX_BYTES), item("b", 1)],
            vec![item("FILE", 1), item("file", 0)],
            vec![item("a", 1); MAX_FILES + 1],
        ] {
            assert!(Manifest::Files { files }.validate().is_err());
        }
        assert!(
            Manifest::Files {
                files: vec![item("empty.txt", 0), item("测试.bin", MAX_BYTES)]
            }
            .validate()
            .is_ok()
        );
    }
}
