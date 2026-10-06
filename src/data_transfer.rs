//! Explicit clipboard/file exchange. No peer-supplied directory paths, polling,
//! or unbounded buffering. A chunk acknowledgement is also the cancellation
//! boundary; cancelled offers leave the stream aligned for the next operation.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub const MAX_TEXT: usize = 1024 * 1024;
pub const MAX_FILES: usize = 16;
pub const MAX_TOTAL: u64 = 256 * 1024 * 1024;
pub const CHUNK: usize = 1024 * 1024;
const MAX_HEADER: usize = 2 * MAX_TEXT;

#[derive(Debug)]
pub enum Bundle {
    Text(String),
    Files(Vec<PathBuf>),
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    size: u64,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Offer {
    Text { text: String },
    Files { files: Vec<Entry> },
    Error { message: String },
    Cancelled,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    Push,
    Pull,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub ok: bool,
    pub cancelled: bool,
    pub detail: String,
}
pub fn write_json(w: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_HEADER,
        "Exchange header exceeds limit"
    );
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}
pub fn read_json<T: DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(
        (1..=MAX_HEADER).contains(&size),
        "Exchange header exceeds limit"
    );
    let mut bytes = vec![0; size];
    r.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
fn valid_text(text: &str) -> Result<()> {
    ensure!(
        text.len() <= MAX_TEXT && !text.contains('\0'),
        "Text exceeds limit or contains NUL"
    );
    Ok(())
}
pub fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.encode_utf16().count() <= 200
            && !name.ends_with(['.', ' '])
            && !name
                .chars()
                .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)),
        "Invalid file name"
    );
    let stem = name.split('.').next().unwrap().trim_end().to_uppercase();
    ensure!(
        !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
            && !["COM", "LPT"]
                .iter()
                .any(
                    |prefix| stem.strip_prefix(prefix).is_some_and(|suffix| matches!(
                        suffix,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    ))
                ),
        "Reserved Windows file name"
    );
    Ok(())
}
fn manifest(bundle: &Bundle) -> Result<Offer> {
    match bundle {
        Bundle::Text(text) => {
            valid_text(text)?;
            Ok(Offer::Text { text: text.clone() })
        }
        Bundle::Files(paths) => {
            ensure!(
                (1..=MAX_FILES).contains(&paths.len()),
                "File count exceeds limit"
            );
            let mut files = vec![];
            for path in paths {
                ensure!(
                    fs::symlink_metadata(path)?.is_file(),
                    "Only regular files can be transferred"
                );
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("Invalid Unicode file name")?
                    .to_owned();
                files.push(Entry {
                    name,
                    size: fs::metadata(path)?.len(),
                });
            }
            validate_files(&files)?;
            Ok(Offer::Files { files })
        }
    }
}
pub fn validate_bundle(bundle: &Bundle) -> Result<()> {
    manifest(bundle).map(|_| ())
}
fn validate_files(files: &[Entry]) -> Result<()> {
    ensure!(
        (1..=MAX_FILES).contains(&files.len()),
        "File count exceeds limit"
    );
    let mut names = std::collections::HashSet::new();
    let mut total = 0u64;
    for file in files {
        valid_name(&file.name)?;
        ensure!(
            names.insert(file.name.to_lowercase()),
            "Duplicate file name"
        );
        total = total
            .checked_add(file.size)
            .context("File sizes overflow")?;
        ensure!(total <= MAX_TOTAL, "File transfer exceeds 256 MiB");
    }
    Ok(())
}
fn ack(io: &mut impl Write, accept: bool) -> Result<()> {
    io.write_all(&[u8::from(accept)])?;
    io.flush()?;
    Ok(())
}
fn accepted(io: &mut impl Read) -> Result<bool> {
    let mut b = [0];
    io.read_exact(&mut b)?;
    ensure!(b[0] <= 1, "Invalid exchange acknowledgement");
    Ok(b[0] == 1)
}
fn abort(io: &mut impl Write) -> Result<bool> {
    io.write_all(&u32::MAX.to_le_bytes())?;
    write_json(io, &"Transfer cancelled")?;
    Ok(false)
}

/// False is an explicit cancellation/rejection at an acknowledged boundary.
/// The caller then reads the receiver's final Reply; protocol/IO errors close it.
pub fn send(
    io: &mut (impl Read + Write),
    bundle: &Bundle,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64),
) -> Result<bool> {
    let offer = manifest(bundle)?;
    if cancel.load(Ordering::Acquire) {
        write_json(io, &Offer::Cancelled)?;
        ensure!(!accepted(io)?, "Peer accepted a cancelled offer");
        return Ok(false);
    }
    write_json(io, &offer)?;
    if !accepted(io)? {
        return Ok(false);
    }
    let (Bundle::Files(paths), Offer::Files { files }) = (bundle, offer) else {
        return Ok(true);
    };
    let mut buffer = vec![0u8; CHUNK];
    let mut transferred = 0;
    for (path, entry) in paths.iter().zip(files) {
        let complete = (|| -> Result<bool> {
            if cancel.load(Ordering::Acquire) {
                return abort(io);
            }
            let mut file = File::open(path)?;
            ensure!(
                file.metadata()?.len() == entry.size,
                "Source file changed before transfer"
            );
            let mut remaining = entry.size;
            let mut hash = Sha256::new();
            while remaining > 0 {
                if cancel.load(Ordering::Acquire) {
                    return abort(io);
                }
                let count = remaining.min(CHUNK as u64) as usize;
                file.read_exact(&mut buffer[..count])?;
                hash.update(&buffer[..count]);
                io.write_all(&(count as u32).to_le_bytes())?;
                io.write_all(&buffer[..count])?;
                io.flush()?;
                remaining -= count as u64;
                transferred += count as u64;
                progress(transferred);
                if !accepted(io)? {
                    return Ok(false);
                }
            }
            let mut extra = [0];
            ensure!(
                file.read(&mut extra)? == 0,
                "Source file grew during transfer"
            );
            if cancel.load(Ordering::Acquire) {
                return abort(io);
            }
            io.write_all(&0u32.to_le_bytes())?;
            io.write_all(&hash.finalize())?;
            io.flush()?;
            accepted(io)
        })()?;
        if !complete {
            return Ok(false);
        }
    }
    Ok(true)
}

struct Staging {
    path: PathBuf,
    committed: bool,
}
impl Drop for Staging {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
pub fn send_error(io: &mut impl Write, message: String) -> Result<()> {
    write_json(io, &Offer::Error { message })
}

/// Files become visible only after every declared size/hash validates. The
/// receiver owns a fresh directory and never overwrites an existing destination.
pub fn receive(
    io: &mut (impl Read + Write),
    parent: &Path,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64),
) -> Result<Option<Bundle>> {
    let offer: Offer = read_json(io)?;
    if matches!(offer, Offer::Cancelled) {
        ack(io, false)?;
        return Ok(None);
    }
    if let Offer::Error { message } = &offer {
        bail!("Peer could not export clipboard: {message}");
    }
    let valid = match &offer {
        Offer::Text { text } => valid_text(text),
        Offer::Files { files } => validate_files(files),
        Offer::Error { .. } | Offer::Cancelled => unreachable!(),
    };
    if valid.is_err() || cancel.load(Ordering::Acquire) {
        ack(io, false)?;
        valid?;
        return Ok(None);
    }
    match offer {
        Offer::Text { text } => {
            ack(io, true)?;
            Ok(Some(Bundle::Text(text)))
        }
        Offer::Files { files } => {
            fs::create_dir_all(parent)?;
            ensure!(
                !fs::symlink_metadata(parent)?.file_type().is_symlink(),
                "Transfer directory must not be a symlink"
            );
            let id = unsafe { windows::Win32::System::Com::CoCreateGuid()? }.to_u128();
            let final_path = parent.join(format!("transfer-{id:032x}"));
            let mut staging = Staging {
                path: parent.join(format!(".partial-{id:032x}")),
                committed: false,
            };
            fs::create_dir(&staging.path)?;
            ack(io, true)?;
            let mut buffer = vec![0; CHUNK];
            let mut transferred = 0;
            for entry in &files {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(staging.path.join(&entry.name))?;
                let mut remaining = entry.size;
                let mut hash = Sha256::new();
                loop {
                    let mut count = [0; 4];
                    io.read_exact(&mut count)?;
                    let count = u32::from_le_bytes(count);
                    if count == u32::MAX {
                        let _: String = read_json(io)?;
                        return Ok(None);
                    }
                    if count == 0 {
                        let mut digest = [0; 32];
                        io.read_exact(&mut digest)?;
                        let complete = remaining == 0 && hash.finalize().as_slice() == digest;
                        if !complete || cancel.load(Ordering::Acquire) {
                            ack(io, false)?;
                            ensure!(complete, "File hash or size mismatch");
                            return Ok(None);
                        }
                        file.sync_all()?;
                        ack(io, true)?;
                        break;
                    }
                    ensure!(
                        count as usize <= CHUNK && count as u64 <= remaining,
                        "File chunk exceeds declared size"
                    );
                    io.read_exact(&mut buffer[..count as usize])?;
                    remaining -= count as u64;
                    if cancel.load(Ordering::Acquire) {
                        ack(io, false)?;
                        return Ok(None);
                    }
                    file.write_all(&buffer[..count as usize])?;
                    hash.update(&buffer[..count as usize]);
                    transferred += count as u64;
                    progress(transferred);
                    if cancel.load(Ordering::Acquire) {
                        ack(io, false)?;
                        return Ok(None);
                    }
                    ack(io, true)?;
                }
            }
            fs::rename(&staging.path, &final_path)?;
            staging.committed = true;
            Ok(Some(Bundle::Files(
                files.into_iter().map(|e| final_path.join(e.name)).collect(),
            )))
        }
        Offer::Error { .. } | Offer::Cancelled => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_windows_paths_devices_and_ambiguous_names() {
        for name in [
            "",
            ".",
            "..",
            "../file",
            "a\\b",
            "C:file",
            "file:stream",
            "CON.txt",
            "lpt9",
            "COM¹",
            "a.",
            "a ",
            "a\0b",
        ] {
            assert!(valid_name(name).is_err(), "{name:?}");
        }
        for name in ["文档.txt", "report 01.pdf", "a.b", "compare.rs"] {
            valid_name(name).unwrap();
        }
        assert!(
            validate_files(&[
                Entry {
                    name: "a.txt".into(),
                    size: 0
                },
                Entry {
                    name: "A.TXT".into(),
                    size: 0
                }
            ])
            .is_err()
        );
        assert!(
            validate_files(&[Entry {
                name: "a.txt".into(),
                size: MAX_TOTAL + 1
            }])
            .is_err()
        );
    }
    #[test]
    fn rejects_header_size_before_allocation() {
        for count in [0u32, u32::MAX, (MAX_HEADER + 1) as u32] {
            assert!(read_json::<Offer>(&mut &count.to_le_bytes()[..]).is_err());
        }
    }
    fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let b = l.accept().unwrap().0;
        for s in [&a, &b] {
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            s.set_write_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            s.set_nodelay(true).unwrap();
        }
        (a, b)
    }
    struct TestDirectory(PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let id = unsafe { windows::Win32::System::Com::CoCreateGuid().unwrap() }.to_u128();
            let p = std::env::temp_dir().join(format!("anyremote-exchange-test-{id:x}"));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn files_cancel_at_chunk_boundary_then_reuse_stream_without_partial_files() {
        let dir = TestDirectory::new();
        let source = dir.0.join("source.bin");
        let bytes = vec![79; CHUNK * 2 + 53];
        fs::write(&source, &bytes).unwrap();
        let dest = dir.0.join("destination");
        let (mut a, mut b) = pair();
        std::thread::scope(|scope| {
            let recv = scope.spawn(|| {
                let cancel = AtomicBool::new(false);
                assert!(
                    receive(&mut b, &dest, &cancel, &mut |_| {
                        cancel.store(true, Ordering::Release)
                    })
                    .unwrap()
                    .is_none()
                );
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
                cancel.store(false, Ordering::Release);
                let Some(Bundle::Files(paths)) =
                    receive(&mut b, &dest, &cancel, &mut |_| {}).unwrap()
                else {
                    panic!("Expected files")
                };
                assert_eq!(fs::read(&paths[0]).unwrap(), bytes);
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
                let Some(Bundle::Text(t)) = receive(&mut b, &dest, &cancel, &mut |_| {}).unwrap()
                else {
                    panic!("Expected text")
                };
                assert_eq!(t, "中文 🧪\r\nroundtrip");
            });
            let cancel = AtomicBool::new(false);
            let files = Bundle::Files(vec![source]);
            assert!(!send(&mut a, &files, &cancel, &mut |_| {}).unwrap());
            assert!(send(&mut a, &files, &cancel, &mut |_| {}).unwrap());
            assert!(
                send(
                    &mut a,
                    &Bundle::Text("中文 🧪\r\nroundtrip".into()),
                    &cancel,
                    &mut |_| {}
                )
                .unwrap()
            );
            recv.join().unwrap();
        });
    }
    #[test]
    fn sender_cancellation_and_disconnect_remove_staging() {
        let dir = TestDirectory::new();
        let source = dir.0.join("source.bin");
        fs::write(&source, vec![31; CHUNK * 2]).unwrap();
        let dest = dir.0.join("received");
        let (mut a, mut b) = pair();
        std::thread::scope(|scope| {
            let recv = scope.spawn(|| {
                assert!(
                    receive(&mut b, &dest, &AtomicBool::new(false), &mut |_| {})
                        .unwrap()
                        .is_none()
                );
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
                assert!(receive(&mut b, &dest, &AtomicBool::new(false), &mut |_| {}).is_err());
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
            });
            let cancel = AtomicBool::new(false);
            assert!(
                !send(&mut a, &Bundle::Files(vec![source]), &cancel, &mut |_| {
                    cancel.store(true, Ordering::Release)
                })
                .unwrap()
            );
            write_json(
                &mut a,
                &Offer::Files {
                    files: vec![Entry {
                        name: "broken.bin".into(),
                        size: 100,
                    }],
                },
            )
            .unwrap();
            assert!(accepted(&mut a).unwrap());
            a.write_all(&100u32.to_le_bytes()).unwrap();
            a.write_all(&[1; 12]).unwrap();
            drop(a);
            recv.join().unwrap();
        });
    }
    #[test]
    fn corrupt_hash_is_rejected_and_never_published() {
        let dir = TestDirectory::new();
        let (mut a, mut b) = pair();
        std::thread::scope(|scope| {
            let recv = scope.spawn(|| {
                assert!(
                    receive(&mut b, &dir.0, &AtomicBool::new(false), &mut |_| {})
                        .unwrap_err()
                        .to_string()
                        .contains("hash")
                );
                assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
            });
            write_json(
                &mut a,
                &Offer::Files {
                    files: vec![Entry {
                        name: "corrupt.bin".into(),
                        size: 1,
                    }],
                },
            )
            .unwrap();
            assert!(accepted(&mut a).unwrap());
            a.write_all(&1u32.to_le_bytes()).unwrap();
            a.write_all(&[9]).unwrap();
            assert!(accepted(&mut a).unwrap());
            a.write_all(&0u32.to_le_bytes()).unwrap();
            a.write_all(&[0; 32]).unwrap();
            assert!(!accepted(&mut a).unwrap());
            recv.join().unwrap();
        });
    }
}
