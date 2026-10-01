//! Read-only APP protocol probe. Samples metadata without sending input.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_core::GUID;

#[path = "../src/hyperv_socket.rs"]
mod hyperv_socket;
#[path = "../src/remote_wire.rs"]
mod remote_wire;

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    vm: String,
    #[arg(long)]
    service: String,
    #[arg(long)]
    token_file: PathBuf,
    /// New output directory. The report is text-style-probe.json inside it.
    #[arg(long)]
    out: PathBuf,
}

fn run(args: Arguments) -> Result<()> {
    fs::create_dir_all(&args.out).context("create probe output directory")?;
    let output = args.out.join("text-style-probe.json");
    ensure!(
        !output.exists(),
        "probe report already exists; choose a fresh output directory"
    );
    let mut report = json!({
        "schema_version":2,"kind":"read_only_text_style_probe","protocol_implementation":"shared remote_wire.rs",
        "started_unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        "input_events_sent":0,"requests_sent":0,"samples":[],"success":false,"known_style":false
    });
    let result = (|| -> Result<()> {
        let vm = GUID::try_from(args.vm.as_str()).context("parse VM GUID")?;
        let service = GUID::try_from(args.service.as_str()).context("parse service GUID")?;
        let token =
            fs::read_to_string(&args.token_file).context("read local session token file")?;
        let mut stream = hyperv_socket::HyperVStream::connect(vm, service, Duration::from_secs(5))
            .context("connect to VM APP host")?;
        stream.set_timeouts(Duration::from_secs(3))?;
        remote_wire::write_hello(&mut stream, token.trim())?;
        let mut source = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        // v7 pushes initial pixels and asynchronous UIA completion without any
        // request. ACKs carry no style and cannot stand in for these Updates.
        for _ in 0..10 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                report["observation_ended"] = json!("metadata deadline reached");
                break;
            };
            stream.set_read_timeout(Some(remaining))?;
            let (response, pixels) = match remote_wire::read_response(&mut stream) {
                Ok(value) => value,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    report["observation_ended"] =
                        json!("metadata deadline reached; no further Update arrived");
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            ensure!(
                response.kind == remote_wire::ResponseKind::Update,
                "read-only passive probe received an unsolicited ACK"
            );
            ensure!(
                response.input_results.is_empty(),
                "Update unexpectedly included input results"
            );
            let identity = (response.source_pid, response.source_hwnd);
            ensure!(
                identity.0 != 0 && identity.1 != 0,
                "invalid remote target identity"
            );
            ensure!(
                source.is_none_or(|previous| previous == identity),
                "remote target identity changed during probe"
            );
            source = Some(identity);
            let known = response.text_style.is_some();
            report["samples"].as_array_mut().unwrap().push(json!({
                "received_unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                "pixel_bytes":pixels.len(),"response":response
            }));
            if known {
                report["known_style"] = json!(true);
                report["observation_ended"] = json!("known style arrived in pushed metadata");
                break;
            }
        }
        ensure!(
            source.is_some(),
            "no Update was received during the observation interval"
        );
        report["success"] = json!(true);
        Ok(())
    })();
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)?;
    serde_json::to_writer_pretty(&mut file, &report)?;
    println!(
        "{}",
        json!({"report":output,"success":report["success"],"known_style":report["known_style"],"samples":report["samples"].as_array().map_or(0,Vec::len)})
    );
    result
}

fn main() -> Result<()> {
    run(Arguments::parse())
}
