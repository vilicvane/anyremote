//! Device-independent network diagnostic. Never opens a local microphone or
//! speaker. Its explicit microphone exercise sends a synthetic tone to the
//! server-configured virtual recording endpoint.
#[path = "../src/audio_codec.rs"]
mod audio_codec;
#[path = "../src/audio_wire.rs"]
mod audio_wire;
#[path = "../src/remote_wire.rs"]
mod remote_wire;
use anyhow::{Context, Result, ensure};
use anyremote_probe::{quic_transport, video_wire};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::SocketAddr,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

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
    #[arg(long)]
    source_pid: u32,
    #[arg(long)]
    source_hwnd: u64,
    #[arg(long)]
    exercise_microphone: bool,
}
fn mic_status(stream: &mut quic_transport::Stream) -> Result<Value> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    ensure!(
        (1..=4096).contains(&length),
        "Invalid microphone status length"
    );
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
fn mic_reset(stream: &mut quic_transport::Stream, epoch: u64, enabled: bool) -> Result<Value> {
    let bytes = serde_json::to_vec(&json!({"epoch":epoch,"generation":epoch,"enabled":enabled}))?;
    stream.write_all(&[1])?;
    stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&bytes)?;
    let status = mic_status(stream)?;
    ensure!(
        status["epoch"] == epoch && status["enabled"] == enabled,
        "Microphone reset acknowledgement differs"
    );
    Ok(status)
}
fn run(args: &Args) -> Result<Value> {
    let token = fs::read_to_string(&args.token_file)?;
    let client =
        quic_transport::Client::connect(args.connect, &args.server_cert, Duration::from_secs(5))?;
    let nonce = format!(
        "{:032x}",
        unsafe { windows::Win32::System::Com::CoCreateGuid()? }.to_u128()
    );
    let mut main = client.open(true, 0)?;
    let video = video_wire::Config {
        max_fps: 1,
        max_in_flight: 1,
        ..Default::default()
    };
    remote_wire::write_channels_hello(
        &mut main,
        token.trim(),
        Some(nonce.clone()),
        video,
        args.exercise_microphone,
        false,
    )?;
    let mut ack = [0];
    main.read_exact(&mut ack)?;
    ensure!(ack == *b"A", "Audio pairing failed");
    let mut audio = client.open(false, 10)?;
    remote_wire::write_session_hello(&mut audio, token.trim(), Some(nonce.clone()))?;
    remote_wire::read_pairing_ready(&mut audio)?;
    let mut microphone = if args.exercise_microphone {
        main.read_exact(&mut ack)?;
        ensure!(ack == *b"M", "Microphone pairing failed");
        let mut mic = client.open(false, 10)?;
        remote_wire::write_channels_hello(
            &mut mic,
            token.trim(),
            Some(nonce),
            Default::default(),
            true,
            false,
        )?;
        remote_wire::read_pairing_ready(&mut mic)?;
        let status = mic_status(&mut mic)?;
        ensure!(
            status["available"] == true && status["enabled"] == false,
            "Virtual microphone is unavailable or already enabled"
        );
        Some(mic)
    } else {
        None
    };
    let stop = main.control_handle();
    let reader = thread::spawn(move || -> Result<()> {
        let mut decoder = video_wire::Reader::default();
        loop {
            let (frame, _, _) = remote_wire::read_video_response(&mut decoder, &mut main)?;
            if frame.width > 0 && frame.height > 0 {
                remote_wire::write_frame_ack(&mut main, frame.frame_id, 0)?;
            }
        }
    });
    let result = (|| -> Result<Value> {
        let mic_result = if let Some(mic) = microphone.as_mut() {
            mic_reset(mic, 1, true)?;
            let mut encoder = audio_codec::Encoder::new(audio_wire::Profile::Opus5)?;
            // A finite burst exercises framing/decoding and the bounded ingress
            // queue. It is deliberately not a paced microphone capture test.
            for index in 0..200 {
                let first = index * 240;
                let pcm = (first..first + 240)
                    .flat_map(|n| {
                        let sample = ((n as f64 * 440.0 * std::f64::consts::TAU / 48000.0).sin()
                            * 1000.0) as i16;
                        [sample, sample].into_iter().flat_map(i16::to_le_bytes)
                    })
                    .collect();
                for encoded in encoder.push(
                    audio_wire::Packet {
                        first_frame: first,
                        qpc_100ns: 0,
                        flags: 0,
                        pcm,
                    },
                    1,
                )? {
                    mic.write_all(&[2])?;
                    audio_wire::write(mic, &audio_wire::Message::Data(encoded))?;
                }
            }
            let received = mic_status(mic)?;
            ensure!(
                received["received_frames"] == 48000
                    && received["peak"].as_u64().unwrap_or(0) > 100,
                "Microphone signal did not reach the remote decoder"
            );
            let disabled = mic_reset(mic, 2, false)?;
            json!({"received":received,"disabled":disabled,"source":"synthetic 440 Hz burst; no local capture"})
        } else {
            Value::Null
        };
        fs::write(
            args.out.join("ready.json"),
            serde_json::to_vec(&json!({"ready":true}))?,
        )?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut decoder = None;
        let mut generation = 0;
        let mut frames = 0;
        let mut peak = 0u32;
        let mut source = Value::Null;
        while frames < 9600 || peak < 100 {
            ensure!(
                Instant::now() < deadline,
                "No remote audio signal before deadline"
            );
            match audio_wire::read(&mut audio)? {
                audio_wire::Message::Ready(ready) => {
                    ensure!(
                        ready.pid == args.source_pid && ready.hwnd == args.source_hwnd,
                        "Audio source identity differs"
                    );
                    generation = ready.generation;
                    decoder = Some(audio_codec::Decoder::new(ready.config.profile)?);
                    source = serde_json::to_value(ready)?;
                }
                audio_wire::Message::Data(encoded) => {
                    ensure!(encoded.generation == generation, "Audio generation differs");
                    let pcm = decoder
                        .as_mut()
                        .context("Audio arrived before configuration")?
                        .decode(encoded)?;
                    frames += pcm.frames();
                    peak = peak.max(
                        pcm.pcm
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|v| u32::from(i16::from_le_bytes(*v).unsigned_abs()))
                            .max()
                            .unwrap_or(0),
                    );
                }
                audio_wire::Message::End(reason) => anyhow::bail!("Remote audio ended: {reason}"),
                _ => anyhow::bail!("Unexpected server audio command"),
            }
        }
        Ok(
            json!({"passed":true,"transport":audio.stats(),"audio":{"source":source,"decoded_frames":frames,"peak_i16":peak,"local_playback_tested":false},"microphone":mic_result}),
        )
    })();
    let _ = stop.shutdown();
    let _ = reader.join();
    result
}
fn main() -> Result<()> {
    let args = Args::parse();
    fs::create_dir(&args.out).context("Fresh output directory required")?;
    match run(&args) {
        Ok(report) => {
            fs::write(
                args.out.join("result.json"),
                serde_json::to_vec_pretty(&report)?,
            )?;
            println!("{report}");
            Ok(())
        }
        Err(error) => {
            fs::write(
                args.out.join("error.json"),
                serde_json::to_vec(&json!({"error":format!("{error:#}")}))?,
            )?;
            Err(error)
        }
    }
}
