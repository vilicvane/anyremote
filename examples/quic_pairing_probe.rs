//! Regression: every optional device may fail immediately after pairing without
//! discarding its hello or preventing the main APP from delivering a frame.
#[path = "../src/remote_wire.rs"]
mod remote_wire;
use anyhow::{Result, ensure};
use anyremote_probe::{quic_transport, video_wire};
use clap::Parser;
use std::{fs, io::Read, net::SocketAddr, path::PathBuf, time::Duration};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    connect: SocketAddr,
    #[arg(long)]
    server_cert: PathBuf,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    out: PathBuf,
}
fn main() -> Result<()> {
    let args = Args::parse();
    let token = fs::read_to_string(args.token_file)?;
    let client =
        quic_transport::Client::connect(args.connect, &args.server_cert, Duration::from_secs(5))?;
    let nonce = format!(
        "{:032x}",
        unsafe { windows::Win32::System::Com::CoCreateGuid()? }.to_u128()
    );
    let mut main = client.open(true, 0)?;
    remote_wire::write_capabilities_hello(
        &mut main,
        token.trim(),
        Some(nonce.clone()),
        video_wire::Config {
            max_fps: 60,
            ..Default::default()
        },
        true,
        true,
        true,
    )?;
    for kind in *b"AMPX" {
        let mut invitation = [0];
        main.read_exact(&mut invitation)?;
        ensure!(invitation == [kind], "Wrong auxiliary invitation");
        let mut aux = client.open(false, 10)?;
        remote_wire::write_capabilities_hello(
            &mut aux,
            token.trim(),
            Some(nonce.clone()),
            Default::default(),
            kind == b'M',
            kind == b'P',
            kind == b'X',
        )?;
        remote_wire::read_pairing_ready(&mut aux)?;
        aux.shutdown()?;
    }
    let mut reader = video_wire::Reader::default();
    let frame = loop {
        let (frame, pixels, _) = remote_wire::read_video_response(&mut reader, &mut main)?;
        if frame.surface.is_none() && !pixels.is_empty() {
            break frame;
        }
    };
    remote_wire::write_frame_ack(&mut main, frame.frame_id, 0)?;
    main.shutdown()?;
    let result = serde_json::json!({"passed":true,"reset_after_authenticated_pairing":"audio,microphone,passkey,exchange","main_frame_received":true,"width":frame.width,"height":frame.height});
    fs::write(args.out, serde_json::to_vec_pretty(&result)?)?;
    println!("{result}");
    Ok(())
}
