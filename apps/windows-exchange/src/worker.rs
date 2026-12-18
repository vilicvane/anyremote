//! Medium-integrity same-executable clipboard helper for UIAccess hosts.
//!
//! When `anyremote-windows-host` runs at UIAccess mandatory integrity (`0x3010`,
//! `S-1-16-12304`, `TokenUIAccess = 1`) so User32 UIPI permits window placement
//! and input across split-token elevated windows, `win32kfull.sys` blocks direct
//! `GetClipboardData` reads of custom registered clipboard formats (`>= 0xC000`,
//! such as `"PNG"`) placed on the clipboard by ordinary medium-integrity (`0x2000`)
//! user applications. Spawning the same executable via `CreateProcessW` strips
//! `TokenUIAccess` and resets mandatory integrity to `0x2000`, restoring full
//! native clipboard parity while parsing untrusted clipboard payloads outside the
//! UIAccess process.

use crate::{
    Scope,
    clipboard::{self, Content, PublishPayload, Received},
    image_codec::{self, ClipboardImage},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::exchange::{MAX_FILES, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_TEXT};
use std::{
    ffi::OsString,
    io::{Read, Write},
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
    Security::{GetTokenInformation, TOKEN_QUERY, TokenUIAccess},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject},
    },
};

const WORKER_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ERROR_BYTES: usize = 4096;
const MAX_WIDE_PATH_UNITS: usize = 32767;

const OP_READ: u8 = 1;
const OP_PUBLISH: u8 = 2;

const KIND_TEXT: u8 = 1;
const KIND_IMAGE: u8 = 2;
const KIND_FILES: u8 = 3;

const STATUS_OK: u8 = 0;
const STATUS_ERR: u8 = 1;

pub(crate) fn current_process_has_ui_access() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: opens the calling process primary token for read-only query.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened.is_err() {
        return false;
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            // SAFETY: closes the owned token handle opened above.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let token = TokenGuard(token);

    let mut ui_access = 0u32;
    let mut returned = 0u32;
    // SAFETY: reads a 4-byte `TokenUIAccess` flag from the live process token.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUIAccess,
            Some((&raw mut ui_access).cast()),
            size_of::<u32>() as u32,
            &mut returned,
        )
    };
    ok.is_ok() && ui_access != 0
}

struct ChildOwner {
    child: Child,
    _job: OwnedHandle,
}

impl ChildOwner {
    fn spawn(flag: &str) -> Result<Self> {
        let executable = std::env::current_exe().context("locate clipboard worker executable")?;
        // SAFETY: creates an unnamed private job owned exclusively by `_job`.
        let raw_job = unsafe { CreateJobObjectW(None, None) }?;
        // SAFETY: transfers ownership of the newly created job handle once.
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job.0) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `limits` matches `JobObjectExtendedLimitInformation` for the owned job.
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
        }

        let mut command = Command::new(executable);
        command
            .arg(flag)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0);
        for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "LOCALAPPDATA"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let child = command.spawn().context("spawn medium clipboard worker")?;
        let mut owned = Self { child, _job: job };
        // SAFETY: assigns this newly spawned child process to its dedicated kill-on-close job.
        if let Err(error) = unsafe {
            AssignProcessToJobObject(
                HANDLE(owned._job.as_raw_handle()),
                HANDLE(owned.child.as_raw_handle()),
            )
        } {
            let _ = owned.stop();
            return Err(error.into());
        }
        Ok(owned)
    }

    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill().context("terminate clipboard worker")?;
        }
        // SAFETY: `self.child` retains the process handle across this bounded wait.
        let waited = unsafe {
            WaitForSingleObject(
                HANDLE(self.child.as_raw_handle()),
                EXIT_TIMEOUT.as_millis() as u32,
            )
        };
        ensure!(
            waited == WAIT_OBJECT_0,
            "clipboard worker termination unconfirmed: {waited:?}"
        );
        let _ = self.child.wait()?;
        Ok(())
    }
}

impl Drop for ChildOwner {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.stop();
        }
    }
}

pub(crate) fn read(flag: &str, scope: &Scope) -> Result<Content> {
    scope.check()?;
    let request = vec![OP_READ];
    let response = execute_child(flag, request, Some(scope))?;
    scope.check()?;
    decode_read_reply(&mut response.as_slice())
}

pub(crate) fn publish(flag: &str, content: &Received, scope: &Scope) -> Result<()> {
    let mut request = Vec::new();
    encode_publish_request(&mut request, content)?;
    // Match `clipboard::publish_payload`: commit the single cancellation boundary
    // immediately before the medium-integrity worker mutates the station clipboard.
    scope.begin_publication()?;
    let response = execute_child(flag, request, None)?;
    decode_publish_reply(&mut response.as_slice())
}

fn execute_child(flag: &str, request: Vec<u8>, cancel_scope: Option<&Scope>) -> Result<Vec<u8>> {
    let mut owned = ChildOwner::spawn(flag)?;
    let mut stdin = owned
        .child
        .stdin
        .take()
        .context("clipboard worker missing stdin")?;
    let mut stdout = owned
        .child
        .stdout
        .take()
        .context("clipboard worker missing stdout")?;

    let reply_slot: Arc<Mutex<Option<Result<Vec<u8>>>>> = Arc::new(Mutex::new(None));
    let writer_slot = Arc::clone(&reply_slot);
    let io_thread = thread::Builder::new()
        .name("clipboard-worker-io".into())
        .spawn(move || {
            let max_reply = (MAX_IMAGE_BYTES as usize).saturating_add(256 * 1024);
            let outcome = (|| -> Result<Vec<u8>> {
                stdin.write_all(&request)?;
                stdin.flush()?;
                drop(stdin);
                let mut buf = Vec::new();
                let mut limited = (&mut stdout).take((max_reply + 1) as u64);
                limited.read_to_end(&mut buf)?;
                ensure!(
                    buf.len() <= max_reply,
                    "clipboard worker reply exceeds bound"
                );
                Ok(buf)
            })();
            *writer_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        })
        .context("start clipboard worker I/O thread")?;

    let deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        if let Some(scope) = cancel_scope
            && scope.check().is_err()
        {
            let _ = owned.stop();
            bail!("exchange permission expired");
        }
        if let Some(status) = owned.child.try_wait()? {
            let _ = io_thread.join();
            ensure!(
                status.success(),
                "clipboard worker exited abnormally: {status}"
            );
            return reply_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .context("clipboard worker reply missing")?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = owned.stop();
            bail!("clipboard worker timed out");
        }
        let step = remaining.min(Duration::from_millis(25));
        // SAFETY: waits on the live child handle for at most 25ms per iteration.
        unsafe {
            let _ = WaitForSingleObject(
                HANDLE(owned.child.as_raw_handle()),
                step.as_millis().max(1) as u32,
            );
        }
    }
}

/// Entrypoint for `--clipboard-worker`. Runs at medium integrity (`TokenUIAccess == 0`)
/// and performs a single bounded clipboard read or publish over stdin/stdout.
pub fn run_clipboard_worker() -> Result<()> {
    ensure!(
        !current_process_has_ui_access(),
        "clipboard worker must run without TokenUIAccess"
    );
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let outcome = handle_worker_io(&mut stdin);
    match outcome {
        Ok(reply) => {
            stdout.write_all(&reply)?;
            stdout.flush()?;
        }
        Err(error) => {
            let msg = format!("{error:#}");
            let truncated: String = msg.chars().take(1024).collect();
            let bytes = truncated.as_bytes();
            let len = bytes.len().min(MAX_ERROR_BYTES);
            write_u8(&mut stdout, STATUS_ERR)?;
            write_u32(&mut stdout, len as u32)?;
            stdout.write_all(&bytes[..len])?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn handle_worker_io(reader: &mut impl Read) -> Result<Vec<u8>> {
    let op = read_u8(reader)?;
    let mut out = Vec::new();
    match op {
        OP_READ => {
            ensure_eof(reader)?;
            let content = clipboard::read(&Scope::default())?;
            encode_read_ok(&mut out, &content)?;
        }
        OP_PUBLISH => {
            let scope = Scope::default();
            let kind = read_u8(reader)?;
            match kind {
                KIND_TEXT => {
                    let bytes = read_vec(reader, MAX_TEXT as usize)?;
                    ensure_eof(reader)?;
                    let text = String::from_utf8(bytes).context("invalid UTF-8 clipboard text")?;
                    clipboard::publish_payload(PublishPayload::Text(&text), &scope)?;
                }
                KIND_IMAGE => {
                    let png = read_vec(reader, MAX_IMAGE_BYTES as usize)?;
                    ensure_eof(reader)?;
                    let image = image_codec::decode_png(&png)?;
                    clipboard::publish_payload(PublishPayload::Image(&image), &scope)?;
                }
                KIND_FILES => {
                    let paths = read_paths(reader)?;
                    ensure_eof(reader)?;
                    clipboard::publish_payload(PublishPayload::Files(&paths), &scope)?;
                }
                other => bail!("unknown clipboard publish payload kind: {other}"),
            }
            write_u8(&mut out, STATUS_OK)?;
        }
        other => bail!("unknown clipboard worker operation: {other}"),
    }
    Ok(out)
}

fn encode_read_ok(writer: &mut impl Write, content: &Content) -> Result<()> {
    write_u8(writer, STATUS_OK)?;
    match content {
        Content::Text(text) => {
            ensure!(
                text.len() as u64 <= MAX_TEXT,
                "clipboard text exceeds limit"
            );
            write_u8(writer, KIND_TEXT)?;
            write_bytes(writer, text.as_bytes())?;
        }
        Content::Image(image) => {
            ensure!(
                (1..=MAX_IMAGE_BYTES).contains(&(image.png.len() as u64)),
                "clipboard PNG exceeds limit"
            );
            write_u8(writer, KIND_IMAGE)?;
            write_u32(writer, image.width)?;
            write_u32(writer, image.height)?;
            write_bytes(writer, &image.png)?;
        }
        Content::Files(paths) => {
            write_u8(writer, KIND_FILES)?;
            write_paths(writer, paths)?;
        }
    }
    Ok(())
}

fn decode_read_reply(reader: &mut impl Read) -> Result<Content> {
    match read_u8(reader)? {
        STATUS_OK => {
            let kind = read_u8(reader)?;
            let content = match kind {
                KIND_TEXT => {
                    let bytes = read_vec(reader, MAX_TEXT as usize)?;
                    let text = String::from_utf8(bytes)?;
                    ensure!(!text.contains('\0'), "invalid NUL in clipboard text");
                    Content::Text(text)
                }
                KIND_IMAGE => {
                    let width = read_u32(reader)?;
                    let height = read_u32(reader)?;
                    ensure!(
                        (1..=MAX_IMAGE_DIMENSION).contains(&width)
                            && (1..=MAX_IMAGE_DIMENSION).contains(&height),
                        "clipboard image dimensions out of range"
                    );
                    let png = read_vec(reader, MAX_IMAGE_BYTES as usize)?;
                    ensure!(!png.is_empty(), "empty clipboard PNG");
                    Content::Image(ClipboardImage {
                        width,
                        height,
                        png,
                        rgba: Vec::new(),
                    })
                }
                KIND_FILES => Content::Files(read_paths(reader)?),
                other => bail!("unknown clipboard worker content kind: {other}"),
            };
            ensure_eof(reader)?;
            Ok(content)
        }
        STATUS_ERR => {
            let bytes = read_vec(reader, MAX_ERROR_BYTES)?;
            ensure_eof(reader)?;
            bail!("{}", String::from_utf8_lossy(&bytes))
        }
        other => bail!("invalid clipboard worker status: {other}"),
    }
}

fn encode_publish_request(writer: &mut impl Write, content: &Received) -> Result<()> {
    write_u8(writer, OP_PUBLISH)?;
    match content {
        Received::Text(text) => {
            ensure!(
                text.len() as u64 <= MAX_TEXT && !text.contains('\0'),
                "invalid clipboard text"
            );
            write_u8(writer, KIND_TEXT)?;
            write_bytes(writer, text.as_bytes())?;
        }
        Received::Image(image) => {
            ensure!(
                (1..=MAX_IMAGE_BYTES).contains(&(image.png.len() as u64)),
                "clipboard PNG exceeds limit"
            );
            write_u8(writer, KIND_IMAGE)?;
            write_bytes(writer, &image.png)?;
        }
        Received::Files(batch) => {
            write_u8(writer, KIND_FILES)?;
            write_paths(writer, &batch.paths)?;
        }
    }
    Ok(())
}

fn decode_publish_reply(reader: &mut impl Read) -> Result<()> {
    match read_u8(reader)? {
        STATUS_OK => {
            ensure_eof(reader)?;
            Ok(())
        }
        STATUS_ERR => {
            let bytes = read_vec(reader, MAX_ERROR_BYTES)?;
            ensure_eof(reader)?;
            bail!("{}", String::from_utf8_lossy(&bytes))
        }
        other => bail!("invalid clipboard worker status: {other}"),
    }
}

fn write_paths(writer: &mut impl Write, paths: &[PathBuf]) -> Result<()> {
    ensure!(
        (1..=MAX_FILES).contains(&paths.len()),
        "clipboard file count out of range"
    );
    write_u32(writer, paths.len() as u32)?;
    for path in paths {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        ensure!(
            (1..=MAX_WIDE_PATH_UNITS).contains(&wide.len()) && !wide.contains(&0),
            "invalid clipboard file path"
        );
        write_u32(writer, wide.len() as u32)?;
        for unit in wide {
            writer.write_all(&unit.to_le_bytes())?;
        }
    }
    Ok(())
}

fn read_paths(reader: &mut impl Read) -> Result<Vec<PathBuf>> {
    let count = read_u32(reader)? as usize;
    ensure!(
        (1..=MAX_FILES).contains(&count),
        "clipboard file count out of range"
    );
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        let units_len = read_u32(reader)? as usize;
        ensure!(
            (1..=MAX_WIDE_PATH_UNITS).contains(&units_len),
            "clipboard path length out of range"
        );
        let raw = read_exact_vec(reader, units_len * 2)?;
        let mut units = Vec::with_capacity(units_len);
        for pair in raw.as_chunks::<2>().0 {
            let unit = u16::from_le_bytes(*pair);
            ensure!(unit != 0, "embedded NUL in clipboard path");
            units.push(unit);
        }
        paths.push(PathBuf::from(OsString::from_wide(&units)));
    }
    Ok(paths)
}

fn write_u8(writer: &mut impl Write, v: u8) -> Result<()> {
    writer.write_all(&[v])?;
    Ok(())
}

fn read_u8(reader: &mut impl Read) -> Result<u8> {
    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn write_u32(writer: &mut impl Write, v: u32) -> Result<()> {
    writer.write_all(&v.to_le_bytes())?;
    Ok(())
}

fn read_u32(reader: &mut impl Read) -> Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn write_bytes(writer: &mut impl Write, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len()).context("clipboard payload exceeds u32")?;
    write_u32(writer, len)?;
    writer.write_all(bytes)?;
    Ok(())
}

fn read_vec(reader: &mut impl Read, max_len: usize) -> Result<Vec<u8>> {
    let len = read_u32(reader)? as usize;
    ensure!(
        len <= max_len,
        "clipboard worker field exceeds maximum length"
    );
    read_exact_vec(reader, len)
}

fn read_exact_vec(reader: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

fn ensure_eof(reader: &mut impl Read) -> Result<()> {
    let mut extra = [0u8; 1];
    ensure!(
        reader.read(&mut extra)? == 0,
        "trailing bytes in clipboard worker frame"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_read_reply_round_trips_text_image_files_and_errors() {
        let mut buf = Vec::new();
        encode_read_ok(&mut buf, &Content::Text("你好 AnyRemote".into())).unwrap();
        match decode_read_reply(&mut buf.as_slice()).unwrap() {
            Content::Text(s) => assert_eq!(s, "你好 AnyRemote"),
            _ => panic!("expected text"),
        }

        buf.clear();
        let img = image_codec::encode_png(2, 1, vec![10, 20, 30, 128, 40, 50, 60, 255]).unwrap();
        encode_read_ok(&mut buf, &Content::Image(img.clone())).unwrap();
        match decode_read_reply(&mut buf.as_slice()).unwrap() {
            Content::Image(decoded) => {
                assert_eq!((decoded.width, decoded.height), (2, 1));
                assert_eq!(decoded.png, img.png);
            }
            _ => panic!("expected image"),
        }

        buf.clear();
        let paths = vec![
            PathBuf::from(r"C:\Users\Public\alpha.txt"),
            PathBuf::from(r"C:\Users\Public\子目录\beta.png"),
        ];
        encode_read_ok(&mut buf, &Content::Files(paths.clone())).unwrap();
        match decode_read_reply(&mut buf.as_slice()).unwrap() {
            Content::Files(decoded) => assert_eq!(decoded, paths),
            _ => panic!("expected files"),
        }

        buf.clear();
        write_u8(&mut buf, STATUS_ERR).unwrap();
        write_bytes(&mut buf, b"clipboard empty").unwrap();
        let err = decode_read_reply(&mut buf.as_slice()).err().unwrap();
        assert!(err.to_string().contains("clipboard empty"));
    }
}
