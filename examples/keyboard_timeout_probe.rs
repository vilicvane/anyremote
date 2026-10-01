//! Hold Ctrl without heartbeat requests and observe the server closing first.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_core::GUID;
#[path = "../src/hyperv_socket.rs"]
mod hyperv_socket;
#[path = "../src/remote_wire.rs"]
mod remote_wire;
use remote_wire::{InputEvent, KeyIdentity, Request, Response, ResponseKind};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    vm: String,
    #[arg(long)]
    service: String,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: u64,
}
fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}
fn validate_source(response: &Response, args: &Args) -> Result<()> {
    ensure!(
        response.source_pid == args.pid && response.source_hwnd == args.hwnd,
        "target changed"
    );
    Ok(())
}
fn read_ack(
    stream: &mut hyperv_socket::HyperVStream,
    args: &Args,
    sequence: u64,
    report: &mut Value,
) -> Result<Response> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("deadline waiting for exact request ACK")?;
        stream.set_read_timeout(Some(remaining))?;
        let (response, pixels) = remote_wire::read_response(stream)?;
        validate_source(&response, args)?;
        match response.kind {
            ResponseKind::Ack => {
                ensure!(
                    response.seq == sequence,
                    "unexpected ACK sequence while awaiting {sequence}"
                );
                ensure!(
                    pixels.is_empty(),
                    "input ACK unexpectedly carried pixel data"
                );
                return Ok(response);
            }
            ResponseKind::Update => {
                let count = report["updates_before_hold"].as_u64().unwrap_or(0);
                report["updates_before_hold"] = json!(count + 1);
            }
        }
    }
}
fn peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}
fn main() -> Result<()> {
    let args = Args::parse();
    let mut output = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&args.out)?;
    let mut report = json!({"kind":"keyboard_idle_timeout_v7","started_unix_ms":now(),"success":false,"requests_after_down":0,"updates_before_hold":0,"updates_during_idle":0});
    let result = (|| -> Result<()> {
        let mut stream = hyperv_socket::HyperVStream::connect(
            GUID::try_from(args.vm.as_str())?,
            GUID::try_from(args.service.as_str())?,
            Duration::from_secs(5),
        )?;
        stream.set_timeouts(Duration::from_secs(5))?;
        let observed = (|| -> Result<()> {
            remote_wire::write_hello(&mut stream, fs::read_to_string(&args.token_file)?.trim())?;
            remote_wire::write_request(
                &mut stream,
                &Request {
                    seq: 1,
                    events: vec![InputEvent::KeyboardReset { epoch: 1 }],
                },
            )?;
            let reset = read_ack(&mut stream, &args, 1, &mut report)?;
            ensure!(
                reset.input_results.len() == 1
                    && reset.input_results[0].accepted
                    && reset.keyboard_state.epoch == 1
                    && reset.keyboard_state.synchronized
                    && reset.keyboard_state.pressed.is_empty(),
                "reset was not authoritatively acknowledged"
            );
            let key = KeyIdentity {
                virtual_key: 0xa2,
                scan_code: 0x1d,
                extended: false,
            };
            let down_sent = Instant::now();
            report["down_sent_unix_ms"] = json!(now());
            remote_wire::write_request(
                &mut stream,
                &Request {
                    seq: 2,
                    events: vec![InputEvent::KeyEvent {
                        epoch: 1,
                        key,
                        down: true,
                        repeat: false,
                        repeat_count: 1,
                        system: false,
                    }],
                },
            )?;
            let held = read_ack(&mut stream, &args, 2, &mut report)?;
            ensure!(
                held.input_results.len() == 1
                    && held.input_results[0].accepted
                    && held.keyboard_state.epoch == 1
                    && held.keyboard_state.synchronized
                    && held.keyboard_state.pressed == vec![key],
                "held Ctrl was not acknowledged"
            );
            report["held_response"] = json!(held);
            report["hold_ack_elapsed_ms"] = json!(down_sent.elapsed().as_secs_f64() * 1000.0);
            report["idle_started_unix_ms"] = json!(now());
            // Reading pushed frames is deliberately not a heartbeat. No further
            // requests are written; the absolute test deadline cannot be extended
            // by a continuously painting APP or a stream of metadata updates.
            let deadline = down_sent + Duration::from_secs(10);
            loop {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .context("server did not close within the no-heartbeat observation deadline")?;
                stream.set_read_timeout(Some(remaining))?;
                match remote_wire::read_response(&mut stream) {
                    Ok((response, pixels)) => {
                        validate_source(&response, &args)?;
                        ensure!(
                            response.kind == ResponseKind::Update,
                            "unexpected ACK without a new request"
                        );
                        report["updates_during_idle"] =
                            json!(report["updates_during_idle"].as_u64().unwrap() + 1);
                        report["last_update"] = json!({"elapsed_ms":down_sent.elapsed().as_secs_f64()*1000.0,"pixel_bytes":pixels.len(),"response":response});
                    }
                    Err(error) => {
                        let elapsed = down_sent.elapsed();
                        report["read_error"] = json!({"kind":format!("{:?}",error.kind()),"message":error.to_string(),"elapsed_ms":elapsed.as_secs_f64()*1000.0});
                        ensure!(
                            peer_closed(&error),
                            "read failed without evidence of peer closure: {error}"
                        );
                        report["socket_closed_unix_ms"] = json!(now());
                        report["socket_closed_elapsed_ms"] = json!(elapsed.as_secs_f64() * 1000.0);
                        report["socket_closed_before_client_drop"] = json!(true);
                        ensure!(
                            (Duration::from_millis(4500)..Duration::from_secs(10))
                                .contains(&elapsed),
                            "peer closure timing is outside expected held-input timeout interval"
                        );
                        break;
                    }
                }
            }
            report["success"] = json!(true);
            Ok(())
        })();
        report["client_socket_drop_started_unix_ms"] = json!(now());
        drop(stream);
        report["client_socket_dropped_unix_ms"] = json!(now());
        observed
    })();
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    serde_json::to_writer_pretty(&mut output, &report)?;
    println!(
        "{}",
        json!({"report":args.out,"success":report["success"],"socket_closed_elapsed_ms":report["socket_closed_elapsed_ms"],"updates_during_idle":report["updates_during_idle"]})
    );
    result
}
