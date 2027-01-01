//! Bidirectional lazy clipboard synchronization over QUIC (`ARC1`).
//!
//! Clipboard copy announcements carry only lightweight metadata (available
//! format kinds or relative virtual-file descriptors). Actual format bytes and
//! virtual file streams are fetched on demand over disposable bidirectional
//! QUIC streams only when the remote peer pastes.

use crate::exchange::valid_relative_path;
use anyhow::{Context, Result, bail, ensure};
use quinn::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};

pub const MAGIC: &[u8; 4] = b"ARC1";
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_RICH_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = crate::exchange::MAX_IMAGE_BYTES;
pub const MAX_VIRTUAL_FILES: usize = 1024;
pub const MAX_VIRTUAL_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;

const MAGIC_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);

/// Non-file clipboard format kinds synchronized via Win32 Delayed Rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardFormat {
    Text,
    Image,
    Html,
    Rtf,
}

impl ClipboardFormat {
    pub fn max_bytes(self) -> u64 {
        match self {
            Self::Text => MAX_TEXT_BYTES,
            Self::Image => MAX_IMAGE_BYTES,
            Self::Html | Self::Rtf => MAX_RICH_BYTES,
        }
    }
}

/// Metadata descriptor for one virtual file or directory offered on the
/// clipboard without transferring file bytes until paste time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualFileEntry {
    /// Forward-slash relative path validated by [`valid_relative_path`].
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Windows `FILETIME` (100-ns intervals since 1601-01-01 UTC), `0` if unknown.
    #[serde(default)]
    pub modified_filetime: u64,
    /// Filtered Win32 file attributes (directory / readonly / hidden / archive).
    #[serde(default)]
    pub attributes: u32,
}

/// Lightweight announcement emitted whenever a peer's local clipboard changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardOffer {
    /// Monotonic nonzero generation assigned by the offering peer.
    pub generation: u64,
    /// Offered non-file formats for delayed rendering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<ClipboardFormat>,
    /// Offered virtual files/directories for OLE `CFSTR_FILEDESCRIPTORW` +
    /// on-demand `CFSTR_FILECONTENTS` streaming.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<VirtualFileEntry>,
}

fn ancestor_prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(idx, _)| &path[..idx])
}

impl ClipboardOffer {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.generation != 0,
            "clipboard offer generation must be nonzero"
        );
        ensure!(
            !self.formats.is_empty() || !self.files.is_empty(),
            "clipboard offer must advertise at least one format or file"
        );
        ensure!(self.formats.len() <= 8, "too many clipboard formats");

        let mut seen_formats = HashSet::new();
        for format in &self.formats {
            ensure!(
                seen_formats.insert(*format),
                "duplicate clipboard format in offer"
            );
        }

        ensure!(
            self.files.len() <= MAX_VIRTUAL_FILES,
            "clipboard virtual file count exceeds limit"
        );
        if !self.files.is_empty() {
            ensure!(
                self.formats.is_empty(),
                "file clipboard offer cannot mix delayed-render formats"
            );
            let mut explicit_dirs = HashSet::new();
            let mut known_dirs = HashSet::new();
            let mut file_paths = HashSet::new();
            for entry in &self.files {
                ensure!(
                    valid_relative_path(&entry.rel_path),
                    "invalid virtual file relative path"
                );
                // Windows `FILEDESCRIPTORW.cFileName` holds 260 UTF-16 code units
                // including the terminating NUL.
                ensure!(
                    entry.rel_path.encode_utf16().count() < 260,
                    "virtual file relative path exceeds Win32 descriptor limit"
                );
                let folded = entry.rel_path.to_uppercase();
                if entry.is_dir {
                    ensure!(
                        entry.size == 0,
                        "directory virtual entry must have zero size"
                    );
                    ensure!(
                        !file_paths.contains(&folded) && explicit_dirs.insert(folded.clone()),
                        "duplicate or colliding virtual directory path"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        ensure!(
                            !file_paths.contains(prefix),
                            "virtual directory collides with file prefix"
                        );
                        known_dirs.insert(prefix.to_owned());
                    }
                    known_dirs.insert(folded);
                } else {
                    ensure!(
                        entry.size <= MAX_VIRTUAL_FILE_BYTES,
                        "virtual file size exceeds limit"
                    );
                    ensure!(
                        !known_dirs.contains(&folded) && file_paths.insert(folded.clone()),
                        "duplicate or colliding virtual file path"
                    );
                    for prefix in ancestor_prefixes(&folded) {
                        ensure!(
                            !file_paths.contains(prefix),
                            "virtual file collides with directory prefix"
                        );
                        known_dirs.insert(prefix.to_owned());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Messages carried in both directions over the persistent `Offers` stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfferMessage {
    Offer(ClipboardOffer),
    Clear,
}

impl OfferMessage {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Offer(offer) => offer.validate(),
            Self::Clear => Ok(()),
        }
    }
}

/// First message on every `ARC1` bidirectional QUIC stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamOpen {
    /// Persistent bidirectional offer-announcement channel (opened by client).
    Offers,
    /// On-demand format fetch for a specific offered `generation`.
    FetchFormat {
        generation: u64,
        format: ClipboardFormat,
        /// Requests per-64 KiB chunk raw-deflate framing (`chunk_compress`).
        /// Omitted/false for older peers or already-compressed formats (`Image`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deflate: bool,
    },
    /// On-demand virtual file byte stream for `generation` entry `index` from `offset`.
    FetchFile {
        generation: u64,
        index: u32,
        offset: u64,
        /// Requests per-64 KiB chunk raw-deflate framing (`chunk_compress`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deflate: bool,
    },
}

impl StreamOpen {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Offers => Ok(()),
            Self::FetchFormat { generation, .. } => {
                ensure!(*generation != 0, "fetch generation must be nonzero");
                Ok(())
            }
            Self::FetchFile {
                generation,
                index,
                offset,
                ..
            } => {
                ensure!(*generation != 0, "fetch generation must be nonzero");
                ensure!(
                    (*index as usize) < MAX_VIRTUAL_FILES,
                    "fetch file index exceeds limit"
                );
                ensure!(
                    *offset <= MAX_VIRTUAL_FILE_BYTES,
                    "fetch file offset exceeds limit"
                );
                Ok(())
            }
        }
    }
}

/// Response header written on `FetchFormat` and `FetchFile` streams before payload bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchReply {
    /// Exact remaining uncompressed byte length follows (raw or per-chunk deflate), then FIN.
    Ok {
        size: u64,
        /// True when the following stream uses `chunk_compress` 64 KiB frames.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deflate: bool,
    },
    /// Requested generation, format, or file is stale, unavailable, or denied.
    Unavailable,
}

/// One `ARC1` bidirectional QUIC stream. Incomplete streams reset on drop so
/// cancelled file pastes abort peer disk I/O immediately.
pub struct Stream {
    send: Option<SendStream>,
    recv: Option<RecvStream>,
    complete: bool,
}

const CLIPBOARD_METADATA_PRIORITY: i32 = -8;

pub(crate) fn priority_for_open(open: &StreamOpen) -> i32 {
    match open {
        StreamOpen::FetchFile { .. } => crate::transport::BULK_TRANSFER_PRIORITY,
        StreamOpen::FetchFormat {
            format: ClipboardFormat::Image,
            ..
        } => crate::transport::CLIPBOARD_IMAGE_PRIORITY,
        StreamOpen::Offers | StreamOpen::FetchFormat { .. } => CLIPBOARD_METADATA_PRIORITY,
    }
}

impl Stream {
    pub async fn open(connection: &Connection, open: &StreamOpen) -> Result<Self> {
        open.validate()?;
        let (mut send, recv) = connection.open_bi().await?;
        send.set_priority(priority_for_open(open))?;
        send.write_all(MAGIC).await?;
        crate::write_message(&mut send, open).await?;
        Ok(Self {
            send: Some(send),
            recv: Some(recv),
            complete: false,
        })
    }

    pub(crate) fn from_accepted(send: SendStream, recv: RecvStream) -> Result<Self> {
        send.set_priority(CLIPBOARD_METADATA_PRIORITY)?;
        Ok(Self {
            send: Some(send),
            recv: Some(recv),
            complete: false,
        })
    }

    pub fn send_mut(&mut self) -> &mut SendStream {
        self.send
            .as_mut()
            .expect("clipboard sync send stream moved")
    }

    pub fn recv_mut(&mut self) -> &mut RecvStream {
        self.recv
            .as_mut()
            .expect("clipboard sync recv stream moved")
    }

    pub async fn read_open(&mut self) -> Result<StreamOpen> {
        let open: StreamOpen =
            tokio::time::timeout(HEADER_TIMEOUT, crate::read_message(self.recv_mut()))
                .await
                .context("clipboard sync stream open deadline expired")??;
        open.validate()?;
        // Downgrade bulk payload responders before the first reply byte enters
        // Quinn's pending queue so bulk file/image transfers never preempt video.
        self.send_mut().set_priority(priority_for_open(&open))?;
        Ok(open)
    }

    pub fn complete(&mut self) {
        self.complete = true;
    }

    pub fn into_parts(mut self) -> (SendStream, RecvStream) {
        self.complete = true;
        (
            self.send.take().expect("clipboard sync send stream moved"),
            self.recv.take().expect("clipboard sync recv stream moved"),
        )
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.complete {
            if let Some(send) = &mut self.send {
                let _ = send.reset(1u32.into());
            }
            if let Some(recv) = &mut self.recv {
                let _ = recv.stop(1u32.into());
            }
        }
    }
}

/// Demultiplexed client-initiated bidirectional QUIC stream accepted by the host.
pub enum ClientStream {
    Exchange(crate::exchange::Stream),
    ClipboardSync(Stream),
}

impl ClientStream {
    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, mut recv) = connection.accept_bi().await?;
        let mut magic = [0u8; 4];
        tokio::time::timeout(MAGIC_TIMEOUT, recv.read_exact(&mut magic))
            .await
            .context("client stream magic deadline expired")??;
        match &magic {
            crate::exchange::MAGIC => Ok(Self::Exchange(
                crate::exchange::Stream::from_accepted_after_magic_with_compression(
                    send, recv, false,
                )?,
            )),
            crate::exchange::MAGIC_V2 => Ok(Self::Exchange(
                crate::exchange::Stream::from_accepted_after_magic_with_compression(
                    send, recv, true,
                )?,
            )),
            MAGIC => Ok(Self::ClipboardSync(Stream::from_accepted(send, recv)?)),
            _ => bail!("unrecognized client stream magic"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_clipboard_streams_stay_strictly_below_active_video_priorities() {
        assert_eq!(
            priority_for_open(&StreamOpen::FetchFile {
                generation: 1,
                index: 0,
                offset: 0,
                deflate: true,
            }),
            crate::transport::BULK_TRANSFER_PRIORITY
        );
        assert_eq!(
            priority_for_open(&StreamOpen::FetchFormat {
                generation: 1,
                format: ClipboardFormat::Image,
                deflate: false,
            }),
            crate::transport::CLIPBOARD_IMAGE_PRIORITY
        );
        const {
            assert!(crate::transport::BULK_TRANSFER_PRIORITY < i32::MIN + 1);
            assert!(crate::transport::CLIPBOARD_IMAGE_PRIORITY < -1_000_000_000);
            assert!(crate::transport::CLIPBOARD_IMAGE_PRIORITY > -1_000_000_010);
            assert!(
                crate::transport::BULK_TRANSFER_PRIORITY
                    < crate::transport::CLIPBOARD_IMAGE_PRIORITY
            );
        };
        assert_eq!(priority_for_open(&StreamOpen::Offers), -8);
        assert_eq!(
            priority_for_open(&StreamOpen::FetchFormat {
                generation: 1,
                format: ClipboardFormat::Text,
                deflate: true,
            }),
            -8
        );
    }

    #[test]
    fn clipboard_offer_validates_formats_and_virtual_files() {
        let text_offer = ClipboardOffer {
            generation: 1,
            formats: vec![ClipboardFormat::Text, ClipboardFormat::Html],
            files: vec![],
        };
        text_offer.validate().unwrap();

        let empty = ClipboardOffer {
            generation: 1,
            formats: vec![],
            files: vec![],
        };
        assert!(empty.validate().is_err());

        let zero_gen = ClipboardOffer {
            generation: 0,
            formats: vec![ClipboardFormat::Text],
            files: vec![],
        };
        assert!(zero_gen.validate().is_err());

        let dup_format = ClipboardOffer {
            generation: 2,
            formats: vec![ClipboardFormat::Image, ClipboardFormat::Image],
            files: vec![],
        };
        assert!(dup_format.validate().is_err());

        let files_offer = ClipboardOffer {
            generation: 3,
            formats: vec![],
            files: vec![
                VirtualFileEntry {
                    rel_path: "项目".into(),
                    is_dir: true,
                    size: 0,
                    modified_filetime: 0,
                    attributes: 0x10,
                },
                VirtualFileEntry {
                    rel_path: "项目/报告.pdf".into(),
                    is_dir: false,
                    size: 12_345,
                    modified_filetime: 133_500_000_000_000_000,
                    attributes: 0x20,
                },
            ],
        };
        files_offer.validate().unwrap();

        let mixed = ClipboardOffer {
            generation: 4,
            formats: vec![ClipboardFormat::Text],
            files: files_offer.files.clone(),
        };
        assert!(mixed.validate().is_err());

        let bad_traversal = ClipboardOffer {
            generation: 5,
            formats: vec![],
            files: vec![VirtualFileEntry {
                rel_path: "../secret.txt".into(),
                is_dir: false,
                size: 10,
                modified_filetime: 0,
                attributes: 0,
            }],
        };
        assert!(bad_traversal.validate().is_err());

        let dup_case = ClipboardOffer {
            generation: 6,
            formats: vec![],
            files: vec![
                VirtualFileEntry {
                    rel_path: "Readme.md".into(),
                    is_dir: false,
                    size: 1,
                    modified_filetime: 0,
                    attributes: 0,
                },
                VirtualFileEntry {
                    rel_path: "README.MD".into(),
                    is_dir: false,
                    size: 2,
                    modified_filetime: 0,
                    attributes: 0,
                },
            ],
        };
        assert!(dup_case.validate().is_err());
    }

    #[test]
    fn stream_open_enforces_nonzero_generation_and_bounds() {
        StreamOpen::Offers.validate().unwrap();
        StreamOpen::FetchFormat {
            generation: 1,
            format: ClipboardFormat::Image,
            deflate: false,
        }
        .validate()
        .unwrap();
        assert!(
            StreamOpen::FetchFormat {
                generation: 0,
                format: ClipboardFormat::Text,
                deflate: true,
            }
            .validate()
            .is_err()
        );
        assert!(
            StreamOpen::FetchFile {
                generation: 1,
                index: MAX_VIRTUAL_FILES as u32,
                offset: 0,
                deflate: true,
            }
            .validate()
            .is_err()
        );
        StreamOpen::FetchFile {
            generation: 9,
            index: 0,
            offset: 4096,
            deflate: true,
        }
        .validate()
        .unwrap();

        // Rolling-upgrade serde compatibility: old peers omit `deflate` and ignore unknown fields.
        let legacy_open: StreamOpen =
            serde_json::from_str(r#"{"FetchFile":{"generation":3,"index":1,"offset":128}}"#)
                .unwrap();
        assert_eq!(
            legacy_open,
            StreamOpen::FetchFile {
                generation: 3,
                index: 1,
                offset: 128,
                deflate: false,
            }
        );
        let legacy_reply: FetchReply = serde_json::from_str(r#"{"Ok":{"size":512}}"#).unwrap();
        assert_eq!(
            legacy_reply,
            FetchReply::Ok {
                size: 512,
                deflate: false,
            }
        );
        let raw_reply_json = serde_json::to_string(&FetchReply::Ok {
            size: 512,
            deflate: false,
        })
        .unwrap();
        assert!(!raw_reply_json.contains("deflate"));
        let deflated_reply_json = serde_json::to_string(&FetchReply::Ok {
            size: 512,
            deflate: true,
        })
        .unwrap();
        assert!(deflated_reply_json.contains("\"deflate\":true"));
    }
}
