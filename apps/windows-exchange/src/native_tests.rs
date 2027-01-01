use super::*;
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    Identity, Server,
    exchange::{Direction, FileItem, Manifest, Request, Status, Stream},
    read_message, write_message,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::{AtomicIsize, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::System::StationsAndDesktops::*,
    core::{PCWSTR, w},
};

static DESKTOP: AtomicIsize = AtomicIsize::new(0);
const CASE: &str =
    "native_tests::separate_window_stations_exchange_and_recover_on_one_quic_connection";
const ROLE: &str = "ANYREMOTE_PRIVATE_EXCHANGE_TEST_ROLE";
const FIXTURES: &str = "ANYREMOTE_PRIVATE_EXCHANGE_TEST_FIXTURES";
const TEXT: &str = "AnyRemote 复制 🧪\r\n第二行";
const FILE: &str = "样本 🎶.bin";

pub(super) fn require_private_desktop() -> Result<()> {
    let desktop = DESKTOP.load(Ordering::Acquire);
    ensure!(
        desktop != 0,
        "native clipboard tests require a private window station"
    );
    // SAFETY: only a dedicated child process sets this handle; its private
    // window station and desktop stay assigned for the entire child lifetime.
    unsafe {
        SetThreadDesktop(HDESK(desktop as *mut _))?;
    }
    Ok(())
}
fn isolate() -> Result<()> {
    let name: Vec<_> = format!("AnyRemoteExchange-{}\0", std::process::id())
        .encode_utf16()
        .collect();
    // SAFETY: exclusively in a single-purpose child, before it creates any
    // HWND or runtime thread. Never use the interactive clipboard as fallback.
    unsafe {
        let station = CreateWindowStationW(PCWSTR(name.as_ptr()), 1, 0x37f, None)?;
        SetProcessWindowStation(station)?;
        let desktop = CreateDesktopW(
            w!("Exchange"),
            None,
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x1ff,
            None,
        )?;
        DESKTOP.store(desktop.0 as isize, Ordering::Release);
        require_private_desktop()?;
    }
    Ok(())
}

fn text(value: &str) -> Result<()> {
    clipboard::publish(
        &clipboard::Received::Text(value.to_owned()),
        &Scope::default(),
    )
}
fn check_text(value: &str) -> Result<()> {
    ensure!(
        matches!(clipboard::read(&Scope::default())?,clipboard::Content::Text(t) if t==value),
        "private clipboard text mismatch"
    );
    Ok(())
}
fn bytes() -> Vec<u8> {
    (0..2 * 1024 * 1024 + 53).map(|i| (i % 251) as u8).collect()
}
fn check_files() -> Result<()> {
    let clipboard::Content::Files(paths) = clipboard::read(&Scope::default())? else {
        anyhow::bail!("missing native file drop");
    };
    ensure!(
        paths.len() == 1 && paths[0].file_name().and_then(|n| n.to_str()) == Some(FILE),
        "native file list mismatch"
    );
    ensure!(fs::read(&paths[0])? == bytes(), "published file differs");
    Ok(())
}
async fn server_side(dir: &Path) -> Result<()> {
    let endpoint = Server::bind(
        "127.0.0.1:0".parse()?,
        &Identity::load(&dir.join("server.json"))?,
    )?;
    text(TEXT)?;
    fs::write(dir.join("ready.tmp"), endpoint.local_addr()?.to_string())?;
    fs::rename(dir.join("ready.tmp"), dir.join("ready"))?;
    let mut link = endpoint.accept().await?;
    let exchange = Exchange::default();
    for id in 1..=8 {
        let mut stream = Stream::accept(&link.connection).await?;
        let request = stream.request().await?;
        ensure!(
            request.operation == id && request.attachment == 7,
            "unexpected operation"
        );
        let result = server(
            stream,
            request.direction,
            exchange.clone(),
            Scope::default(),
            async || {
                ensure!(id != 7, "grant retired before commit");
                Ok(())
            },
        )
        .await;
        if matches!(id, 5..=7) {
            ensure!(result.is_err(), "invalid or cancelled transfer committed");
            check_text("客户端文本")?;
        } else {
            result?;
        }
        if id == 2 {
            check_files()?;
        }
        if id == 4 {
            check_text("客户端文本")?;
        }
    }
    write_message(&mut link.control.send, &true).await?;
    // Keep the endpoint alive until the parent has observed all of the
    // independent receiver's assertions. QUIC shutdown need not deliver a
    // final CONNECTION_CLOSE datagram when the child process exits.
    tokio::task::spawn_blocking(|| std::io::Read::read_exact(&mut std::io::stdin(), &mut [0u8]))
        .await??;
    Ok(())
}
async fn malformed(connection: &anyremote_session::exchange::Connection, id: u64) -> Result<()> {
    let mut stream = Stream::open(
        connection,
        Request {
            attachment: 7,
            operation: id,
            direction: Direction::Push,
            drop_client_point: None,
        },
    )
    .await?;
    ensure!(
        read_message::<_, Status>(&mut stream.recv).await? == Status::Ready,
        "missing permission"
    );
    let files = vec![FileItem {
        name: "partial.bin".into(),
        size: 65537,
    }];
    write_message(
        &mut stream.send,
        &Manifest::Files {
            directories: Vec::new(),
            files,
        },
    )
    .await?;
    stream.send.write_all(&vec![0x71; 65536]).await?;
    if id == 5 {
        stream.send.write_all(&[0; 33]).await?; // last body byte and intentionally incorrect digest
        stream.send.finish()?;
        ensure!(
            read_message::<_, Status>(&mut stream.recv).await.is_err(),
            "bad digest acknowledged"
        );
    }
    // id 6 drops a live stream in the middle of a file.
    Ok(())
}
async fn client_side(dir: &Path) -> Result<()> {
    let mut link = anyremote_session::connect(
        fs::read_to_string(dir.join("ready"))?.parse()?,
        &Identity::load(&dir.join("client.json"))?,
    )
    .await?;
    let exchange = Exchange::default();
    let run = |id, action| {
        client(
            link.connection.clone(),
            exchange.clone(),
            Scope::default(),
            7,
            id,
            action,
        )
    };
    text("initial client value")?;
    run(1, Action::PullClipboard).await?;
    check_text(TEXT)?;
    let source = dir.join(FILE);
    fs::write(&source, bytes())?;
    run(2, Action::SendFiles(vec![source])).await?;
    run(3, Action::PullClipboard).await?;
    check_files()?;
    text("客户端文本")?;
    run(4, Action::PushClipboard).await?;
    malformed(&link.connection, 5).await?;
    malformed(&link.connection, 6).await?;
    text("must not publish")?;
    ensure!(
        run(7, Action::PushClipboard).await.is_err(),
        "revoked grant accepted"
    );
    run(8, Action::PullClipboard).await?;
    check_text("客户端文本")?;
    ensure!(
        read_message::<_, bool>(&mut link.control.recv).await?,
        "missing terminal exchange confirmation"
    );
    link.connection.close(0u32.into(), b"test complete");
    Ok(())
}

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn worker(role: &str, dir: &Path) -> Result<Worker> {
    let temp = dir.join(role);
    fs::create_dir(&temp)?;
    Ok(Worker(
        Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .stdin(std::process::Stdio::piped())
            .env(ROLE, role)
            .env(FIXTURES, dir)
            .env("TEMP", &temp)
            .env("TMP", temp)
            .spawn()?,
    ))
}

#[test]
#[ignore = "requires an administrator token to create two isolated, noninteractive window stations"]
fn separate_window_stations_exchange_and_recover_on_one_quic_connection() -> Result<()> {
    if let Ok(role) = std::env::var(ROLE) {
        isolate().context("creating isolated clipboard station")?;
        let dir =
            PathBuf::from(std::env::var_os(FIXTURES).context("missing exchange test fixture")?);
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(30), async {
                    if role == "server" {
                        server_side(&dir).await
                    } else {
                        client_side(&dir).await
                    }
                })
                .await?
            });
    }
    let fixtures = tempfile::tempdir()?;
    anyremote_session::generate_identity_pair(fixtures.path())?;
    let mut host = worker("server", fixtures.path())?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !fixtures.path().join("ready").exists() {
        ensure!(
            host.0.try_wait()?.is_none() && Instant::now() < deadline,
            "isolated test host did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut viewer = worker("client", fixtures.path())?;
    ensure!(viewer.0.wait()?.success(), "private client fixture failed");
    std::io::Write::write_all(
        host.0
            .stdin
            .as_mut()
            .context("missing test completion pipe")?,
        b"1",
    )?;
    ensure!(host.0.wait()?.success(), "private host fixture failed");
    for side in ["client", "server"] {
        ensure!(
            fs::read_dir(fixtures.path().join(side))?.next().is_none(),
            "clipboard staging directory leaked"
        );
    }
    Ok(())
}

#[test]
fn files_stay_on_local_drives_and_never_follow_a_junction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let safe = dir.path().join("safe");
    fs::create_dir(&safe)?;
    fs::create_dir(safe.join("empty_sub"))?;
    fs::create_dir(safe.join("nested"))?;
    fs::write(safe.join("file"), b"selected")?;
    fs::write(safe.join("nested").join("child.txt"), b"nested-body")?;

    let dir_batch = files::sources(vec![safe.clone()])?;
    ensure!(
        dir_batch.directories == vec!["safe/empty_sub".to_string()]
            && dir_batch.files.len() == 2
            && dir_batch.files[0].item.name == "safe/file"
            && dir_batch.files[1].item.name == "safe/nested/child.txt",
        "ordinary recursive directory structure mismatch"
    );
    ensure!(
        files::sources(vec![safe.join("file")])?.files.len() == 1,
        "ordinary file rejected"
    );
    for path in [
        r"\\server\share\file",
        r"\\.\PhysicalDrive0",
        r"\\?\C:\Windows\file",
        r"C:\a\..\Windows\file",
        r"C:\temp\file:stream",
    ] {
        ensure!(
            files::sources(vec![path.into()]).is_err(),
            "invalid path accepted"
        );
    }
    let joined = Command::new("cmd.exe")
        .current_dir(dir.path())
        .args(["/d", "/c", "mklink", "/J", "linked", "safe"])
        .output()?;
    ensure!(
        joined.status.success(),
        "cannot create isolated test junction"
    );
    let ancestor_err = files::sources(vec![dir.path().join("linked").join("file")])
        .err()
        .context("followed a junction ancestor")?;
    ensure!(
        format!("{ancestor_err:#}").contains("not an allowed cloud file path"),
        "expected cloud-reparse tag rejection for junction ancestor, got: {ancestor_err:#}"
    );
    let direct_err = files::sources(vec![dir.path().join("linked")])
        .err()
        .context("accepted a junction directory directly")?;
    ensure!(
        format!("{direct_err:#}").contains("not an allowed cloud file path"),
        "expected cloud-reparse tag rejection for junction directory, got: {direct_err:#}"
    );
    let inner_junction = Command::new("cmd.exe")
        .current_dir(&safe)
        .args(["/d", "/c", "mklink", "/J", "inner_link", "nested"])
        .output()?;
    ensure!(
        inner_junction.status.success(),
        "cannot create nested test junction"
    );
    ensure!(
        files::sources(vec![safe.clone()]).is_err(),
        "followed a junction inside a selected directory"
    );
    fs::remove_dir(safe.join("inner_link"))?;
    fs::remove_dir(dir.path().join("linked"))?;
    Ok(())
}

#[test]
fn cloud_reparse_tag_filter_permits_only_microsoft_cloud_tags_and_rejects_surrogates() {
    // OneDrive / Windows Cloud Files tags (`IO_REPARSE_TAG_CLOUD`..`CLOUD_F`):
    for tag in [
        0x9000_001A,
        0x9000_601A,
        0x9000_701A,
        0x9000_E01A,
        0x9000_F01A,
    ] {
        assert!(
            files::is_allowed_cloud_reparse_tag(tag),
            "expected cloud tag 0x{tag:08X} to be allowed"
        );
    }
    // Symlinks, junctions/mount points, AppExecLink, WSL/non-cloud tags MUST be rejected:
    for forbidden in [
        0xA000_000C, // IO_REPARSE_TAG_SYMLINK
        0xA000_0003, // IO_REPARSE_TAG_MOUNT_POINT (junction)
        0x8000_001B, // IO_REPARSE_TAG_APPEXECLINK
        0x8000_0023, // IO_REPARSE_TAG_AF_UNIX
        0xB000_001A, // name-surrogate bit set on cloud base
        0x0000_001A, // non-Microsoft tag
    ] {
        assert!(
            !files::is_allowed_cloud_reparse_tag(forbidden),
            "expected non-cloud/surrogate tag 0x{forbidden:08X} to be rejected"
        );
    }
}

#[test]
#[ignore = "requires an administrator token to create an isolated, noninteractive window station"]
fn virtual_file_remote_offer_yields_to_external_local_copy_and_never_clobbers_it() -> Result<()> {
    use crate::{
        sync_native::{LocalClipboardEvent, NativeClipboardSync},
        virtual_files::{RemoteByteStream, RemoteFetcher},
    };
    use anyremote_session::clipboard_sync::{ClipboardFormat, ClipboardOffer, VirtualFileEntry};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct UnusedFetcher;
    impl RemoteFetcher for UnusedFetcher {
        fn fetch_format(&self, _generation: u64, _format: ClipboardFormat) -> Result<Vec<u8>> {
            anyhow::bail!("unused")
        }

        fn open_file_stream(
            &self,
            _generation: u64,
            _index: u32,
            _offset: u64,
        ) -> Result<Box<dyn RemoteByteStream>> {
            anyhow::bail!("unused")
        }
    }

    isolate().context("creating isolated clipboard station")?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (ev_tx, mut ev_rx) = mpsc::channel::<LocalClipboardEvent>(8);
    let sync = NativeClipboardSync::start(Arc::new(UnusedFetcher), ev_tx)?;

    // 1. Apply a remote virtual-file offer (uses OleSetClipboard + current_ole).
    sync.apply_remote_offer(ClipboardOffer {
        generation: 18,
        formats: Vec::new(),
        files: vec![VirtualFileEntry {
            rel_path: "installer.msi".into(),
            is_dir: false,
            size: 4096,
            modified_filetime: 0,
            attributes: 0,
        }],
    });
    std::thread::sleep(Duration::from_millis(100));
    ensure!(
        ev_rx.try_recv().is_err(),
        "applying our own virtual-file offer must not echo as a local offer"
    );

    // 2. External local app copies text onto the private clipboard.
    text("local copy after remote virtual file")?;
    let event = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await })
        .context("timed out waiting for local offer after virtual-file offer")?
        .context("clipboard event channel closed")?;
    match event {
        LocalClipboardEvent::Offer { offer, .. } => {
            ensure!(
                offer.formats.contains(&ClipboardFormat::Text),
                "expected Text format in local offer, got {:?}",
                offer.formats
            );
        }
        other => anyhow::bail!("expected LocalClipboardEvent::Offer, got {other:?}"),
    }

    // 3. Clearing remote state after external overwrite must NOT wipe local text.
    sync.clear_remote();
    std::thread::sleep(Duration::from_millis(100));
    check_text("local copy after remote virtual file")?;
    sync.shutdown();
    Ok(())
}
