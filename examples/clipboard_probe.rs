//! Native clipboard round trip on a new, noninteractive window station. Never
//! opens or changes the user's WinSta0 clipboard.
use anyhow::{Context, Result, ensure};
use anyremote_probe::{
    clipboard_exchange::Clipboard,
    data_transfer::Bundle,
    demo_transport::Stream,
    exchange_stream::{self, Command, Controller},
    quic_transport,
};
use clap::Parser;
use std::{
    io::Read,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[path = "../src/remote_wire.rs"]
mod remote_wire;
#[derive(Parser)]
struct Args {
    #[arg(long)]
    connect: Option<std::net::SocketAddr>,
    #[arg(long)]
    certificate: Option<PathBuf>,
    #[arg(long)]
    token: Option<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
}
use windows::{Win32::System::StationsAndDesktops::*, core::PCWSTR};
fn main() -> Result<()> {
    let args = Args::parse();
    unsafe {
        // Run this probe through the dedicated VM administrator channel. Named
        // window stations require administrator rights; no host clipboard fallback.
        let name: Vec<u16> = format!("AnyRemoteClipboardTest-{}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let station = CreateWindowStationW(PCWSTR(name.as_ptr()), 1, 0x37f, None)
            .context("Create isolated window station")?;
        SetProcessWindowStation(station).context("Assign isolated window station")?;
        let desktop = CreateDesktopW(
            windows::core::w!("Probe"),
            None,
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x1ff,
            None,
        )
        .context("Create isolated desktop")?;
        SetThreadDesktop(desktop).context("Assign isolated desktop")?;
        let clipboard = Clipboard::new().context("Create clipboard owner")?;
        let expected = "Clipboard 中文 🧪\r\nSecond line";
        clipboard
            .write(&Bundle::Text(expected.into()))
            .context("Publish isolated Unicode clipboard")?;
        let Bundle::Text(text) = clipboard.read()? else {
            anyhow::bail!("Expected Unicode text")
        };
        ensure!(text == expected, "Text changed");
        let path = std::env::temp_dir().join("AnyRemote clipboard 🧪.txt");
        clipboard.write(&Bundle::Files(vec![path.clone()]))?;
        let Bundle::Files(paths) = clipboard.read()? else {
            anyhow::bail!("Expected native CF_HDROP")
        };
        ensure!(paths == [path], "Paths changed");
        println!("{{\"isolated_native_clipboard\":true,\"unicode\":true,\"file_list\":true}}");
        if let Some(address) = args.connect {
            network(&args, address, &clipboard)?;
        }
        drop(clipboard);
        // Process exit owns these handles; closing the assigned desktop/station is
        // disallowed by Win32. No process/thread ever switches to the user's station.
        let _ = (station, desktop);
    }
    Ok(())
}
fn network(args: &Args, address: std::net::SocketAddr, clipboard: &Clipboard) -> Result<()> {
    let out = args.out.as_ref().context("--out required")?;
    ensure!(!out.exists(), "Fresh output required");
    std::fs::create_dir_all(out)?;
    let network = quic_transport::Client::connect_with_congestion(
        address,
        args.certificate
            .as_deref()
            .context("--certificate required")?,
        Duration::from_secs(5),
        quic_transport::Congestion::Bbr,
    )?;
    let token = std::fs::read_to_string(args.token.as_ref().context("--token required")?)?;
    let nonce = format!(
        "{:032x}",
        unsafe { windows::Win32::System::Com::CoCreateGuid()? }.to_u128()
    );
    let mut visual = network.open(true, 0)?;
    remote_wire::write_capabilities_hello(
        &mut visual,
        token.trim(),
        Some(nonce.clone()),
        Default::default(),
        false,
        false,
        true,
    )?;
    let mut ack = [0];
    visual.read_exact(&mut ack)?;
    ensure!(ack == *b"A", "Audio pairing");
    let mut audio = network.open(false, 10)?;
    remote_wire::write_channels_hello(
        &mut audio,
        token.trim(),
        Some(nonce.clone()),
        Default::default(),
        false,
        false,
    )?;
    visual.read_exact(&mut ack)?;
    ensure!(ack == *b"X", "Exchange pairing");
    remote_wire::read_pairing_ready(&mut audio)?;
    let mut exchange = network.open(false, -10)?;
    remote_wire::write_capabilities_hello(
        &mut exchange,
        token.trim(),
        Some(nonce),
        Default::default(),
        false,
        false,
        true,
    )?;
    remote_wire::read_pairing_ready(&mut exchange)?;
    let c = Arc::new(Controller::default());
    let notify = Arc::new((Mutex::new(0u64), Condvar::new()));
    let cancel_at = Arc::new(AtomicU64::new(u64::MAX));
    let signal = notify.clone();
    let weak = Arc::downgrade(&c);
    let threshold = cancel_at.clone();
    let session = exchange_stream::client(
        Stream::Quic(exchange),
        c.clone(),
        Arc::new(move || {
            if let Some(c) = weak.upgrade()
                && c.status().bytes >= threshold.load(Ordering::Acquire)
            {
                c.cancel();
            }
            let mut n = signal.0.lock().unwrap();
            *n += 1;
            signal.1.notify_all();
        }),
    )?;
    let wait = || -> Result<exchange_stream::Status> {
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut n = notify.0.lock().unwrap();
        loop {
            let s = c.status();
            if !s.busy {
                ensure!(!s.closed, "{}", s.detail);
                return Ok(s);
            }
            let left = deadline
                .checked_duration_since(Instant::now())
                .context("Transfer completion deadline")?;
            n = notify.1.wait_timeout(n, left).unwrap().0;
        }
    };
    let text = "Network clipboard 中文 🧪\r\nsecond line";
    clipboard.write(&Bundle::Text(text.into()))?;
    ensure!(c.submit(Command::SendClipboard), "Send text");
    let sent = wait()?;
    ensure!(sent.detail.contains("received"), "{}", sent.detail);
    clipboard.write(&Bundle::Text("local-only replacement".into()))?;
    ensure!(c.submit(Command::GetClipboard), "Pull text");
    wait()?;
    let Bundle::Text(received) = clipboard.read()? else {
        anyhow::bail!("Expected remote Unicode clipboard")
    };
    ensure!(received == text, "Roundtrip text mismatch");
    let file = out.join("文档 🧪.bin");
    let bytes = vec![0x53; 2 * 1024 * 1024 + 53];
    std::fs::write(&file, &bytes)?;
    ensure!(c.submit(Command::Files(vec![file.clone()])), "Send files");
    let sent = wait()?;
    ensure!(sent.detail.contains("files received"), "{}", sent.detail);
    clipboard.write(&Bundle::Text("local-only replacement".into()))?;
    ensure!(c.submit(Command::GetClipboard), "Pull files");
    wait()?;
    let Bundle::Files(paths) = clipboard.read()? else {
        anyhow::bail!("Expected remote CF_HDROP")
    };
    ensure!(
        std::fs::read(&paths[0])? == bytes,
        "File roundtrip mismatch"
    );
    let large = out.join("cancel.bin");
    std::fs::write(&large, vec![97; 17 * 1024 * 1024])?;
    cancel_at.store(1024 * 1024, Ordering::Release);
    ensure!(
        c.submit(Command::Files(vec![large])),
        "Start cancelled transfer"
    );
    let cancelled = wait()?;
    ensure!(
        cancelled.detail.contains("cancelled"),
        "{}",
        cancelled.detail
    );
    cancel_at.store(u64::MAX, Ordering::Release);
    ensure!(c.submit(Command::GetClipboard), "Reuse after cancel");
    wait()?;
    let Bundle::Files(paths) = clipboard.read()? else {
        anyhow::bail!("Cancellation changed remote clipboard")
    };
    ensure!(
        std::fs::read(&paths[0])? == bytes,
        "Remote clipboard changed after cancellation"
    );
    drop(session);
    visual.shutdown()?;
    audio.shutdown()?;
    let result = serde_json::json!({"quic":true,"unicode_roundtrip":true,"file_roundtrip_bytes":bytes.len(),"cancelled_after_bytes":cancelled.bytes,"reuse_after_cancel":true,"host_clipboard_accessed":false});
    std::fs::write(out.join("result.json"), serde_json::to_vec_pretty(&result)?)?;
    println!("{result}");
    Ok(())
}
