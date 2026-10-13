use anyhow::{Context, Result, bail, ensure};
use anyremote_mac_link::{
    client::Client,
    framing::Frame,
    identity::{self, Identity},
};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::mpsc,
    time::Instant,
};

#[derive(Parser)]
#[command(about = "Independent macOS video/QUIC interaction experiment")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct Remote {
    #[arg(long)]
    connect: SocketAddr,
    #[arg(long)]
    identity: PathBuf,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new private mTLS identity pair; never overwrites an existing directory.
    #[command(alias = "config")]
    Init {
        #[arg(long)]
        directory: PathBuf,
    },
    /// Connect one paired native Unix-socket session to one authenticated QUIC client.
    Host {
        #[arg(long, default_value = "127.0.0.1:59443")]
        listen: SocketAddr,
        #[arg(long)]
        identity: PathBuf,
        #[arg(long)]
        native_base: PathBuf,
        /// Optional mode-0600 InputMethodKit agent socket for composition research.
        #[arg(long)]
        ime_socket: Option<PathBuf>,
        /// Optional whole-host experiment deadline; zero keeps it running until Ctrl+C.
        #[arg(long, default_value_t = 0)]
        duration: u64,
    },
    /// Windows GUI. Remains open until the user closes it.
    Gui {
        #[command(flatten)]
        remote: Remote,
    },
    /// Separate Windows H.264/D3D11 viewer. Attach only; F6 claims input, F8 activates.
    Video {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        pid: i64,
        #[arg(long)]
        window_id: u64,
        #[arg(long)]
        output_dir: PathBuf,
        /// Zero keeps the interactive window open until the user closes it.
        #[arg(long, default_value_t = 0)]
        duration: u64,
    },
    /// Decode a native synthetic H.264 manifest on Windows without opening a window.
    DecodeCheck {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        output_dir: PathBuf,
    },
    /// Attach without claiming input; measure capture/encode/transport, without display.
    Measure {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        pid: i64,
        #[arg(long)]
        window_id: u64,
        #[arg(long)]
        output_dir: PathBuf,
        #[arg(long, default_value_t = 30)]
        duration: u64,
    },
    /// One short connection. Its end releases native input; use scenario for a sequence.
    Request {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        json: String,
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
    /// Keep one session for JSONL commands from a file or stdin; EOF closes it.
    Scenario {
        #[command(flatten)]
        remote: Remote,
        #[arg(long)]
        script: Option<PathBuf>,
        #[arg(long, default_value_t = 15)]
        timeout_seconds: u64,
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let arguments = Arguments::parse();
    match arguments.command {
        Command::Init { directory } => {
            identity::generate(&directory)?;
            println!(
                "{}",
                json!({"event":"identities_created","directory":directory,"authentication":"mutual_tls"})
            );
            Ok(())
        }
        Command::Gui { remote } => {
            #[cfg(windows)]
            {
                anyremote_mac_link::gui::run(remote.connect, remote.identity)
            }
            #[cfg(not(windows))]
            {
                let _ = remote;
                bail!("the experiment GUI currently requires Windows")
            }
        }
        Command::Video {
            remote,
            pid,
            window_id,
            output_dir,
            duration,
        } => {
            #[cfg(windows)]
            {
                anyremote_mac_link::video_viewer::run(
                    remote.connect,
                    remote.identity,
                    pid,
                    window_id,
                    output_dir,
                    duration,
                )
            }
            #[cfg(not(windows))]
            {
                let _ = (remote, pid, window_id, output_dir, duration);
                bail!("video viewer requires Windows")
            }
        }
        Command::DecodeCheck {
            manifest,
            output_dir,
        } => {
            #[cfg(windows)]
            {
                anyremote_mac_link::video_viewer::decode_check(manifest, output_dir)
            }
            #[cfg(not(windows))]
            {
                let _ = (manifest, output_dir);
                bail!("decode-check requires Windows")
            }
        }
        command => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(async move {
                match command {
                    Command::Measure {
                        remote,
                        pid,
                        window_id,
                        output_dir,
                        duration,
                    } => {
                        anyremote_mac_link::metrics::measure(
                            remote.connect,
                            remote.identity,
                            pid,
                            window_id,
                            output_dir,
                            duration,
                        )
                        .await
                    }
                    Command::Host {
                        listen,
                        identity,
                        native_base,
                        ime_socket,
                        duration,
                    } => {
                        #[cfg(unix)]
                        {
                            anyremote_mac_link::host::run(
                                listen,
                                Identity::load(&identity)?,
                                native_base,
                                ime_socket,
                                duration,
                            )
                            .await
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = (listen, identity, native_base, ime_socket, duration);
                            bail!("host requires macOS/Unix native sockets")
                        }
                    }
                    Command::Request {
                        remote,
                        json,
                        timeout_seconds,
                        output_dir,
                    } => {
                        let mut session =
                            Scenario::connect(remote, output_dir, timeout_seconds).await?;
                        let result = session.command(serde_json::from_str(&json)?).await;
                        session.close().await;
                        result
                    }
                    Command::Scenario {
                        remote,
                        script,
                        timeout_seconds,
                        output_dir,
                    } => {
                        let mut session =
                            Scenario::connect(remote, output_dir, timeout_seconds).await?;
                        let result = session.script(script).await;
                        session.close().await;
                        result
                    }
                    _ => unreachable!(),
                }
            });
            // Tokio stdin uses an uncancellable blocking OS read. A cancelled stdin
            // scenario must not keep the process alive waiting for another key.
            runtime.shutdown_timeout(Duration::from_secs(1));
            result
        }
    }
}

struct Reporter {
    file: Option<File>,
    output: Option<PathBuf>,
    saved: bool,
    observed: u64,
}
impl Reporter {
    fn new(output: Option<PathBuf>) -> Result<Self> {
        let file = if let Some(path) = &output {
            fs::create_dir_all(path)?;
            Some(
                File::options()
                    .write(true)
                    .create_new(true)
                    .open(path.join("client-events.jsonl"))?,
            )
        } else {
            None
        };
        Ok(Self {
            file,
            output,
            saved: false,
            observed: 0,
        })
    }
    fn event(&mut self, value: &Value) -> Result<()> {
        let line = serde_json::to_string(value)?;
        println!("{line}");
        if let Some(file) = &mut self.file {
            writeln!(file, "{line}")?;
            file.flush()?;
        }
        Ok(())
    }
    fn frame(&mut self, frame: &Frame) -> Result<()> {
        self.observed += 1;
        self.event(
            &json!({"event":"frame","meta":frame.meta,"payload_bytes":frame.payload.len()}),
        )?;
        if !self.saved
            && let Some(output) = &self.output
        {
            File::options()
                .write(true)
                .create_new(true)
                .open(output.join(format!(
                    "first-frame.{}",
                    if frame.codec() == "h264" {
                        "h264"
                    } else {
                        "jpg"
                    }
                )))?
                .write_all(&frame.payload)?;
            self.saved = true;
        }
        Ok(())
    }
    fn snapshot(&mut self, frame: &Frame, name: &str) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "snapshot name must be 1..64 ASCII letters/digits/dash/underscore"
        );
        let output = self
            .output
            .as_ref()
            .context("snapshot needs --output-dir")?;
        let path = output.join(format!(
            "{name}.{}",
            if frame.codec() == "h264" {
                "h264"
            } else {
                "jpg"
            }
        ));
        File::options()
            .write(true)
            .create_new(true)
            .open(&path)?
            .write_all(&frame.payload)?;
        self.event(&json!({"event":"snapshot_saved","path":path,"meta":frame.meta}))
    }
}

struct Scenario {
    client: Client,
    reporter: Reporter,
    next_id: u64,
    epoch: Option<u64>,
    control_generation: Option<u64>,
    ime_context_generation: Option<u64>,
    frame: Option<Arc<Frame>>,
    timeout: Duration,
}

impl Scenario {
    async fn connect(remote: Remote, output: Option<PathBuf>, timeout: u64) -> Result<Self> {
        ensure!(
            (1..=120).contains(&timeout),
            "timeout must be 1..=120 seconds"
        );
        let identity = Identity::load(&remote.identity)?;
        let client = Client::connect(remote.connect, &identity, Arc::new(|| {})).await?;
        Ok(Self {
            client,
            reporter: Reporter::new(output)?,
            next_id: 1,
            epoch: None,
            control_generation: None,
            ime_context_generation: None,
            frame: None,
            timeout: Duration::from_secs(timeout),
        })
    }

    /// Reply and frame channels are read concurrently; media never gates a control ACK.
    async fn pump(
        &mut self,
        deadline: Instant,
        reply: Option<u64>,
        after_seq: Option<u64>,
    ) -> Result<Option<Value>> {
        if after_seq.is_some_and(|seq| {
            self.frame
                .as_ref()
                .is_some_and(|f| f.meta["seq"].as_u64().is_some_and(|n| n > seq))
        }) {
            return Ok(None);
        }
        loop {
            tokio::select! {
                value = self.client.events.recv() => {
                    let value = value.context("QUIC event channel closed")?;
                    self.reporter.event(&value)?;
                    self.observe(&value);
                    ensure!(value["event"] != "link_closed", "QUIC closed: {value}");
                    if reply.is_some() && value["id"].as_u64() == reply { return Ok(Some(value)); }
                }
                changed = self.client.frames.changed() => {
                    changed.context("media channel closed")?;
                    let frame = self.client.frames.borrow_and_update().clone();
                    if let Some(frame) = frame {
                        self.reporter.frame(&frame)?;
                        self.frame = Some(frame);
                        if after_seq.is_some_and(|seq| self.frame.as_ref().unwrap().meta["seq"].as_u64().is_some_and(|n| n > seq)) { return Ok(None); }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    ensure!(reply.is_none() && after_seq.is_none(), "request/frame deadline expired");
                    return Ok(None);
                }
                _ = tokio::signal::ctrl_c() => bail!("scenario interrupted"),
            }
        }
    }

    fn observe(&mut self, event: &Value) {
        if let Some(generation) = event["context_generation"]
            .as_u64()
            .or_else(|| event["result"]["context_generation"].as_u64())
        {
            self.ime_context_generation = Some(generation);
        }
        if let Some(generation) = event["control_generation"]
            .as_u64()
            .or_else(|| event["result"]["control_generation"].as_u64())
        {
            if self.control_generation.is_some_and(|old| old != generation) {
                self.epoch = None;
            }
            self.control_generation = Some(generation);
        }
        if event["event"] == "control_invalidated" || event["owned"] == false {
            self.epoch = None;
        }
    }

    fn resolve(&self, value: &mut Value) -> Result<()> {
        match value {
            Value::String(token) if token.starts_with("${") && token.ends_with('}') => {
                let key = &token[2..token.len() - 1];
                *value = if key == "epoch" {
                    json!(self.epoch.context("claim before using ${epoch}")?)
                } else if key == "ime_context_generation" {
                    json!(
                        self.ime_context_generation
                            .context("ime_status before using ${ime_context_generation}")?
                    )
                } else if key == "control_generation" {
                    json!(
                        self.control_generation
                            .context("status before using ${control_generation}")?
                    )
                } else {
                    self.frame
                        .as_ref()
                        .and_then(|f| f.meta.get(key))
                        .cloned()
                        .with_context(|| format!("no frame field for {token}"))?
                };
            }
            Value::Array(values) => {
                for value in values {
                    self.resolve(value)?;
                }
            }
            Value::Object(values) => {
                for value in values.values_mut() {
                    self.resolve(value)?;
                }
            }
            _ => (),
        }
        Ok(())
    }

    async fn command(&mut self, mut request: Value) -> Result<()> {
        self.resolve(&mut request)?;
        if let Some(local) = request["local"].as_str() {
            match local {
                "wait" => {
                    let ms = request["ms"].as_u64().context("wait needs ms")?;
                    ensure!(ms <= 120_000, "wait exceeds 120 seconds");
                    self.pump(Instant::now() + Duration::from_millis(ms), None, None)
                        .await?;
                }
                "wait_frame" => {
                    self.pump(
                        Instant::now() + self.timeout,
                        None,
                        Some(request["after_seq"].as_u64().unwrap_or(0)),
                    )
                    .await?;
                }
                "snapshot" => {
                    self.reporter.snapshot(
                        self.frame.as_ref().context("wait_frame before snapshot")?,
                        request["name"].as_str().context("snapshot needs name")?,
                    )?;
                }
                "stats" => self.stats()?,
                _ => bail!("unknown local scenario operation"),
            }
            return Ok(());
        }
        if request.get("id").is_none() {
            request["id"] = json!(self.next_id);
        }
        let id = request["id"].as_u64().context("invalid request id")?;
        ensure!(
            id >= self.next_id && id != u64::MAX,
            "request IDs must strictly increase"
        );
        self.next_id = id + 1;
        let operation = request["op"]
            .as_str()
            .context("request needs op")?
            .to_owned();
        self.client.send(request)?;
        let response = self
            .pump(Instant::now() + self.timeout, Some(id), None)
            .await?
            .context("missing reply")?;
        ensure!(
            response["ok"] == true,
            "native operation rejected: {response}"
        );
        match operation.as_str() {
            "claim" => {
                self.epoch = Some(
                    response["result"]["epoch"]
                        .as_u64()
                        .context("claim reply needs epoch")?,
                )
            }
            "release" | "detach" | "switch_out" => self.epoch = None,
            "attach" => {
                self.epoch = None;
                self.frame = None;
            }
            _ => (),
        }
        Ok(())
    }

    async fn script(&mut self, path: Option<PathBuf>) -> Result<()> {
        let (sender, mut receiver) = mpsc::channel::<Result<Value>>(4);
        let reader = tokio::spawn(async move {
            let input: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if let Some(path) = path {
                Box::new(tokio::fs::File::open(path).await?)
            } else {
                Box::new(tokio::io::stdin())
            };
            let mut input = BufReader::new(input);
            while let Some(line) = read_script_line(&mut input).await? {
                if line.trim().is_empty() {
                    continue;
                }
                if sender
                    .send(serde_json::from_str(&line).map_err(Into::into))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        let result = async {
            loop {
                tokio::select! {
                    request = receiver.recv() => {
                        let Some(request) = request else { return Ok(()); };
                        self.command(request?).await?;
                    }
                    value = self.client.events.recv() => {
                        let value = value.context("connection ended")?;
                        self.reporter.event(&value)?;
                        self.observe(&value);
                        ensure!(value["event"] != "link_closed", "QUIC closed: {value}");
                    }
                    changed = self.client.frames.changed() => {
                        changed?;
                        let frame = self.client.frames.borrow_and_update().clone();
                        if let Some(frame) = frame { self.reporter.frame(&frame)?; self.frame = Some(frame); }
                    }
                    _ = tokio::signal::ctrl_c() => bail!("scenario interrupted"),
                }
            }
        }.await;
        if result.is_err() {
            reader.abort();
        }
        let input_result = reader.await;
        result?;
        input_result??;
        Ok(())
    }

    async fn close(&mut self) {
        if self.epoch.is_some() && !self.client.is_closed() {
            let id = self.next_id;
            if self.client.send(json!({"id":id,"op":"release"})).is_ok() {
                let _ = self
                    .pump(Instant::now() + Duration::from_secs(2), Some(id), None)
                    .await;
            }
        }
        self.client.close();
        if let Some(frame) = &self.frame
            && self.reporter.output.is_some()
        {
            let _ = self.reporter.snapshot(frame, "last-frame");
        }
        let _ = self.stats();
    }
    fn stats(&mut self) -> Result<()> {
        self.reporter.event(&json!({"event":"client_stats","received_frames":self.client.received_frame_count(),"observed_frames":self.reporter.observed,"last_meta":self.frame.as_ref().map(|f| &f.meta),"meaning":"received counts complete transport frames; observed counts latest-slot samples, not render/latency FPS"}))
    }
}

/// Bound local script/stdin allocation before accepting the next chunk.
async fn read_script_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            ensure!(
                line.len() <= anyremote_mac_link::framing::MAX_JSON,
                "scenario line exceeds 64 KiB"
            );
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(String::from_utf8(line)?))
            };
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        ensure!(
            line.len() + take <= anyremote_mac_link::framing::MAX_JSON + 1,
            "scenario line exceeds 64 KiB"
        );
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(Some(String::from_utf8(line)?));
        }
    }
}
