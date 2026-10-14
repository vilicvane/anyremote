use crate::{
    framing,
    identity::Identity,
    transport::{self, CloseOnDrop},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    net::UnixStream,
    sync::{Notify, Semaphore, mpsc, oneshot},
    task::JoinSet,
    time::Instant,
};

// Match the formal Windows sender: one encoded H264 AU may remain outstanding
// until transport receipt, with a two-second deadline including stream credit.
const H264_SEND_DEADLINE: Duration = Duration::from_secs(2);

fn log_media(event: &str, frame: &framing::Frame, host_ns: u64, reason: Option<&str>) {
    println!(
        "{}",
        json!({
            "event":event, "seq":frame.meta["seq"], "codec":frame.codec(),
            "generation":frame.meta["generation"], "codec_generation":frame.meta["codec_generation"],
            "codec_sequence":frame.meta["codec_sequence"], "is_keyframe":frame.meta["is_keyframe"],
            "bytes":frame.payload.len(), "host_ns":host_ns, "clock_domain":transport::clock_domain(),
            "reason":reason, "ack_meaning":"transport receipt, not decode or presentation",
        })
    );
}

fn socket(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

pub async fn run(
    address: SocketAddr,
    identity: Identity,
    base: PathBuf,
    ime_socket: Option<PathBuf>,
    duration: u64,
) -> Result<()> {
    ensure!(
        !address.ip().is_unspecified(),
        "bind an explicit loopback or Tailnet IP, not a wildcard"
    );
    let endpoint = quinn::Endpoint::server(identity.server_config()?, address)?;
    println!(
        "{}",
        json!({"event":"host_ready","listen":endpoint.local_addr()?.to_string(),"pid":std::process::id(),"native_base":base,"ime_socket":ime_socket,"codecs":["jpeg","h264"],"clock_domain":transport::clock_domain(),"experimental":true})
    );
    let exclusive = Arc::new(Semaphore::new(1));
    let mut sessions = JoinSet::new();
    let deadline = async {
        if duration == 0 {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_secs(duration)).await;
    };
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = &mut deadline => break,
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if sessions.len() >= 8 { incoming.refuse(); continue; }
                let exclusive = exclusive.clone();
                let base = base.clone();
                let ime_socket = ime_socket.clone();
                sessions.spawn(async move {
                    let connection = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                    let _guard = CloseOnDrop(connection.clone());
                    let permit = exclusive.try_acquire_owned();
                    let (mut send, recv) = tokio::time::timeout(Duration::from_secs(10), connection.accept_bi()).await??;
                    let mut recv = BufReader::new(recv);
                    let hello = tokio::time::timeout(Duration::from_secs(10), framing::read_json(&mut recv)).await??;
                    ensure!(hello["type"] == "hello" && hello["protocol"] == "anyremote-mac-lab" && hello["version"] == 1, "wrong experiment handshake");
                    let Ok(_permit) = permit else {
                        framing::write_json(&mut send, &json!({"event":"link_rejected","error":"one native session is already connected"})).await?;
                        send.finish()?;
                        let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
                        return Ok::<_, anyhow::Error>(());
                    };
                    let pair = tokio::time::timeout(Duration::from_secs(5), async {
                        let control = UnixStream::connect(socket(&base, ".control.sock")).await?;
                        let frames = UnixStream::connect(socket(&base, ".frames.sock")).await?;
                        let ime = if let Some(path) = ime_socket {
                            let metadata = tokio::fs::symlink_metadata(&path).await?;
                            ensure!(metadata.file_type().is_socket() && metadata.permissions().mode() & 0o777 == 0o600,
                                "IME endpoint must be a mode-0600 Unix socket");
                            Some(UnixStream::connect(path).await?)
                        } else { None };
                        Ok::<_, anyhow::Error>((control, frames, ime))
                    }).await.context("native socket pair deadline")??;
                    send.set_priority(transport::CONTROL_PRIORITY)?;
                    framing::write_json(&mut send, &json!({"event":"link_ready","protocol":"anyremote-mac-lab","version":1,"codecs":["jpeg","h264"],"native_paired":true,"ime_paired":pair.2.is_some(),"clock_domain":transport::clock_domain()})).await?;
                    println!("{}", json!({"event":"native_session_connected"}));
                    let result = forward(connection, recv, send, pair.0, pair.1, pair.2).await;
                    println!("{}", json!({"event":"native_session_disconnected","reason":result.as_ref().err().map(|e|format!("{e:#}")),"cleanup":"native and IME socket EOF; inspect release receipts"}));
                    result
                });
            }
            result = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(result) = result {
                    match result { Ok(Ok(())) => (), Ok(Err(e)) => eprintln!("session: {e:#}"), Err(e) => eprintln!("session task: {e}") }
                }
            }
        }
    }
    endpoint.close(0u32.into(), b"host shutdown");
    sessions.abort_all();
    while sessions.join_next().await.is_some() {}
    endpoint.wait_idle().await;
    Ok(())
}

/// Every lane belongs to this session. Any EOF, queue overflow, or failed
/// cancellation barrier drops all three sockets, including partial handshakes.
async fn forward(
    connection: quinn::Connection,
    remote: BufReader<quinn::RecvStream>,
    mut send: quinn::SendStream,
    control: UnixStream,
    frames: UnixStream,
    ime: Option<UnixStream>,
) -> Result<()> {
    let (native_read, native_write) = control.into_split();
    let frames = BufReader::new(frames);
    let latest = Arc::new(MediaLatest::default());
    let media_losses = transport::MediaLosses::default();
    let (incoming, inbox) = mpsc::channel(32);
    let (outgoing, mut outbox) = mpsc::channel(128);
    let mut tasks = JoinSet::<Result<()>>::new();
    tasks.spawn(read_lane(remote, incoming.clone(), Lane::Remote));
    tasks.spawn(read_lane(
        BufReader::new(native_read),
        incoming.clone(),
        Lane::Native,
    ));
    let ime_write = if let Some(ime) = ime {
        let (read, write) = ime.into_split();
        tasks.spawn(read_lane(BufReader::new(read), incoming.clone(), Lane::Ime));
        Some(write)
    } else {
        None
    };
    let loss_reports = media_losses.clone();
    let loss_outbox = outgoing.clone();
    tasks.spawn(async move { loss_reports.forward(loss_outbox, None).await });
    tasks.spawn(control_loop(inbox, outgoing, native_write, ime_write));
    tasks.spawn(async move {
        send.set_priority(transport::CONTROL_PRIORITY)?;
        while let Some(mut response) = outbox.recv().await {
            if response["result"]["type"] == "pong" {
                response["result"]["server_send_ns"] = json!(transport::monotonic_ns());
            }
            write_record(&mut send, &response).await?;
        }
        anyhow::bail!("control coordinator ended")
    });
    tasks.spawn(read_native_media(
        frames,
        connection.clone(),
        latest.clone(),
        media_losses.clone(),
        incoming,
    ));
    tasks.spawn(send_media(connection.clone(), latest, media_losses));
    let result = tokio::select! {
        ended = tasks.join_next() => match ended {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(error.into()),
            None => Ok(()),
        },
        error = connection.closed() => Err(error.into()),
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

/// H264 never enters a latest slot: retain one complete AU until send + ACK,
/// then report its exact identity to this native control pair. The native
/// encoder owns the preceding raw-image latest slot and waits for this credit.
/// JPEG remains independently decodable and uses the existing latest path.
async fn read_native_media<R: AsyncRead + Unpin>(
    mut frames: R,
    connection: quinn::Connection,
    jpeg_latest: Arc<MediaLatest>,
    losses: transport::MediaLosses,
    control: mpsc::Sender<(Lane, Value)>,
) -> Result<()> {
    loop {
        // Idle is unbounded; framing bounds a started record to 16 MiB / 10 s.
        // The owning forward task cancels this read when any paired lane ends.
        let (mut frame, timing) = framing::read_frame_timed(&mut frames).await?;
        frame.meta["transport"] = json!({"host_first_byte_ns":timing.first_byte_ns,"host_receive_ns":timing.complete_ns,"host_clock_domain":transport::clock_domain()});
        log_media("host_media_received", &frame, timing.complete_ns, None);
        if frame.codec() == "h264" {
            let receipt = send_h264(&connection, &frame, &losses).await;
            control.send((Lane::Delivery, receipt)).await?;
        } else if let Some(replaced) = jpeg_latest.replace(Arc::new(frame)) {
            losses.report(
                "host_latest",
                "superseded before media sender",
                Some(&replaced.meta),
            );
        }
    }
}

async fn send_h264(
    connection: &quinn::Connection,
    frame: &framing::Frame,
    losses: &transport::MediaLosses,
) -> Value {
    let mut stream = None;
    let result = tokio::time::timeout(H264_SEND_DEADLINE, async {
        stream = Some(connection.open_uni().await?);
        let output = stream.as_mut().unwrap();
        output.set_priority(transport::MEDIA_PRIORITY)?;
        let sent = transport::monotonic_ns();
        let mut metadata = frame.meta.clone();
        metadata["transport"]["host_send_ns"] = json!(sent);
        log_media("host_media_send", frame, sent, None);
        framing::write_frame_with_metadata(output, frame, &metadata).await?;
        output.finish()?;
        ensure!(
            output.stopped().await?.is_none(),
            "media stream rejected by receiver"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("H264 transport delivery deadline")
    .and_then(|result| result);
    if let Err(error) = &result {
        if let Some(stream) = &mut stream {
            let _ = stream.reset(1u32.into());
        }
        losses.report("host_send", &error.to_string(), Some(&frame.meta));
    }
    let reason = result.as_ref().err().map(|error| error.to_string());
    log_media(
        if result.is_ok() {
            "host_media_ack"
        } else {
            "host_media_reset"
        },
        frame,
        transport::monotonic_ns(),
        reason.as_deref(),
    );
    json!({
        "type":"video_delivery", "seq":frame.meta["seq"],
        "codec_generation":frame.meta["codec_generation"],
        "codec_sequence":frame.meta["codec_sequence"],
        "delivered":result.is_ok(),
        "reason":reason.unwrap_or_else(|| "transport receipt; not decode or presentation".into()),
    })
}

/// A producer/consumer handoff with exactly one pending frame. Taking the slot
/// atomically distinguishes unsent replacements from frames already in flight.
#[derive(Default)]
struct MediaLatest {
    pending: Mutex<Option<Arc<framing::Frame>>>,
    changed: Notify,
}

impl MediaLatest {
    fn replace(&self, frame: Arc<framing::Frame>) -> Option<Arc<framing::Frame>> {
        let previous = self.pending.lock().unwrap().replace(frame);
        self.changed.notify_one();
        previous
    }

    async fn take(&self) -> Arc<framing::Frame> {
        loop {
            if let Some(frame) = self.pending.lock().unwrap().take() {
                return frame;
            }
            self.changed.notified().await;
        }
    }
}

struct MediaReservation {
    id: u64,
    bytes: usize,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct MediaBudget {
    reservations: VecDeque<MediaReservation>,
    bytes: usize,
}

impl MediaBudget {
    fn accepts(&self, bytes: usize) -> bool {
        self.reservations.len() < transport::MEDIA_IN_FLIGHT
            && bytes <= transport::MEDIA_IN_FLIGHT_BYTES.saturating_sub(self.bytes)
    }
    fn reserve(&mut self, id: u64, bytes: usize, cancel: oneshot::Sender<()>) -> Result<()> {
        ensure!(
            self.accepts(bytes),
            "media reservation exceeds bounded budget"
        );
        self.bytes += bytes;
        self.reservations.push_back(MediaReservation {
            id,
            bytes,
            cancel: Some(cancel),
        });
        Ok(())
    }
    fn cancel_oldest(&mut self) {
        if let Some(reservation) = self
            .reservations
            .iter_mut()
            .find(|item| item.cancel.is_some())
        {
            let _ = reservation.cancel.take().unwrap().send(());
        }
    }
    fn release(&mut self, id: u64) -> Result<()> {
        let index = self
            .reservations
            .iter()
            .position(|item| item.id == id)
            .context("unknown media completion")?;
        self.bytes -= self.reservations.remove(index).unwrap().bytes;
        Ok(())
    }
}

async fn send_media(
    connection: quinn::Connection,
    latest: Arc<MediaLatest>,
    losses: transport::MediaLosses,
) -> Result<()> {
    let mut flights = JoinSet::new();
    let mut budget = MediaBudget::default();
    let mut pending: Option<Arc<framing::Frame>> = None;
    let mut next_id = 1u64;
    loop {
        if let Some(frame) = &pending {
            // Reserve the maximum header size, including timing fields. The
            // payload is shared by Arc, never copied for a send timestamp.
            let bytes = frame.payload.len() + framing::MAX_JSON + 8;
            ensure!(
                bytes <= transport::MEDIA_IN_FLIGHT_BYTES,
                "single media frame exceeds transport budget"
            );
            if budget.accepts(bytes) {
                let frame = pending.take().unwrap();
                let id = next_id;
                next_id = next_id
                    .checked_add(1)
                    .context("media flight ID exhausted")?;
                let (cancel, cancelled) = oneshot::channel();
                budget.reserve(id, bytes, cancel)?;
                flights.spawn(send_one_media(
                    id,
                    connection.clone(),
                    frame,
                    cancelled,
                    losses.clone(),
                ));
            } else {
                // A cancellation does not return memory/stream credit. Only
                // the task's completion can release this reservation.
                budget.cancel_oldest();
            }
        }
        tokio::select! {
            frame = latest.take() => {
                if let Some(replaced) = pending.replace(frame) {
                    losses.report("host_latest", "superseded while awaiting media budget", Some(&replaced.meta));
                }
            }
            completed = flights.join_next(), if !flights.is_empty() => {
                budget.release(completed.context("media flight task set ended")??)?;
            }
            error = connection.closed() => return Err(error.into()),
        }
    }
}

async fn send_one_media(
    id: u64,
    connection: quinn::Connection,
    frame: Arc<framing::Frame>,
    mut cancelled: oneshot::Receiver<()>,
    losses: transport::MediaLosses,
) -> u64 {
    let received = frame.meta["transport"]["host_receive_ns"].as_u64().unwrap();
    let age = Duration::from_nanos(transport::monotonic_ns().saturating_sub(received));
    let remaining = transport::MEDIA_DEADLINE.saturating_sub(age);
    let mut stream = None;
    let result = tokio::select! {
        result = async {
            stream = Some(connection.open_uni().await?);
            let output = stream.as_mut().unwrap();
            output.set_priority(transport::MEDIA_PRIORITY)?;
            let sent = transport::monotonic_ns();
            let mut metadata = frame.meta.clone();
            metadata["transport"]["host_send_ns"] = json!(sent);
            log_media("host_media_send", &frame, sent, None);
            framing::write_frame_with_metadata(output, &frame, &metadata).await?;
            output.finish()?;
            ensure!(output.stopped().await?.is_none(), "media stream rejected by receiver");
            Ok::<_, anyhow::Error>(())
        } => result,
        _ = &mut cancelled => Err(anyhow::anyhow!("superseded within bounded media budget")),
        _ = tokio::time::sleep(remaining) => Err(anyhow::anyhow!("interactive media deadline")),
    };
    if let Err(error) = &result {
        if let Some(stream) = &mut stream {
            let _ = stream.reset(1u32.into());
        }
        losses.report("host_send", &error.to_string(), Some(&frame.meta));
    }
    log_media(
        if result.is_ok() {
            "host_media_ack"
        } else {
            "host_media_reset"
        },
        &frame,
        transport::monotonic_ns(),
        result.err().map(|error| error.to_string()).as_deref(),
    );
    id
}

#[derive(Clone, Copy)]
enum Lane {
    Remote,
    Native,
    Ime,
    /// Locally constructed receipts, never selected by a remote JSON field.
    Delivery,
}

async fn read_lane<R: AsyncRead + Unpin>(
    mut reader: BufReader<R>,
    incoming: mpsc::Sender<(Lane, Value)>,
    lane: Lane,
) -> Result<()> {
    loop {
        let mut value = framing::read_json(&mut reader).await?;
        if matches!(lane, Lane::Remote) && value["op"] == "ping" {
            value["_host_receive_ns"] = json!(transport::monotonic_ns());
        }
        incoming.send((lane, value)).await?;
    }
}

async fn write_record<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), framing::write_json(writer, value))
        .await
        .context("control write deadline")?
}

#[derive(Default)]
struct ImeLease {
    // Only a matching successful claim reply can promote the input_claimed event.
    // Late replies after client release or native invalidation cannot re-own IME.
    pending: Option<(u64, u64)>,
    candidate: Option<(u64, u64, u64)>,
    owned: Option<(u64, u64)>,
}

impl ImeLease {
    fn revoke(&mut self) {
        self.pending = None;
        self.candidate = None;
        self.owned = None;
    }

    fn request(&mut self, request: &Value) {
        match request["op"].as_str() {
            Some("attach" | "detach" | "release" | "switch_out" | "claim") => self.revoke(),
            _ => (),
        }
        if request["op"] == "claim" {
            self.pending = request["id"]
                .as_u64()
                .zip(request["control_generation"].as_u64());
        }
    }

    /// Returns true when the IMK agent must cancel its composition.
    fn observe(&mut self, event: &Value) -> bool {
        match event["event"].as_str() {
            Some("control_invalidated" | "input_session_resigned") => {
                self.revoke();
                return true;
            }
            Some("input_released") => {
                self.owned = None;
                self.candidate = None;
                // claim() first releases its predecessor, then emits input_claimed.
                if event["reason"] != "claim_replaced" {
                    self.pending = None;
                }
                return true;
            }
            Some("input_claimed") => {
                if let (Some(epoch), Some(pid), Some(generation)) = (
                    event["epoch"].as_u64(),
                    event["target_pid"].as_u64().filter(|pid| *pid > 0),
                    event["control_generation"].as_u64(),
                ) {
                    self.candidate = Some((epoch, pid, generation));
                }
            }
            _ => (),
        }
        if let Some((id, generation)) = self.pending
            && event["id"].as_u64() == Some(id)
        {
            self.pending = None;
            if event["ok"] == true
                && let Some((epoch, pid, observed)) = self.candidate.take()
                && generation == observed
                && event["result"]["epoch"].as_u64() == Some(epoch)
                && event["result"]["control_generation"].as_u64() == Some(generation)
            {
                self.owned = Some((epoch, pid));
            }
        }
        false
    }

    fn authorize(&self, request: &mut Value) -> Result<()> {
        let (epoch, pid) = self
            .owned
            .context("IME requires a successful current native claim")?;
        ensure!(
            request["epoch"].as_u64() == Some(epoch),
            "IME requires the current native control epoch"
        );
        if let Some(target) = request.get("target_pid") {
            ensure!(
                target.as_u64() == Some(pid),
                "IME target_pid does not match the native claim"
            );
        }
        request["target_pid"] = json!(pid);
        Ok(())
    }
}

struct Cancellation {
    token: u64,
    deadline: Instant,
}

async fn cancel_ime(
    ime: &mut Option<tokio::net::unix::OwnedWriteHalf>,
    pending: &mut Option<Cancellation>,
    next_token: &mut u64,
    reason: &str,
) -> Result<()> {
    if pending.is_none()
        && let Some(ime) = ime
    {
        let token = *next_token;
        *next_token = token
            .checked_add(1)
            .context("IME cancellation token exhausted")?;
        write_record(
            ime,
            &json!({"op":"ime_cancel_all","reason":reason,"cancel_token":token}),
        )
        .await?;
        *pending = Some(Cancellation {
            token,
            deadline: Instant::now() + Duration::from_secs(5),
        });
    }
    Ok(())
}

fn cancels_composition(request: &Value) -> bool {
    matches!(
        request["op"].as_str(),
        Some("attach" | "detach" | "release" | "switch_out" | "claim")
    ) || request["op"] == "pointer" && request["action"] == "down"
}

/// Process ownership transitions before enqueueing their downstream notification.
/// A slow viewer can hold at most 128 replies; overflow ends the session rather
/// than hiding cancellation behind an unbounded queue. Cancellation ACK is an
/// execution barrier across the two independent native sockets.
async fn control_loop(
    mut inbox: mpsc::Receiver<(Lane, Value)>,
    outgoing: mpsc::Sender<Value>,
    mut native: tokio::net::unix::OwnedWriteHalf,
    mut ime: Option<tokio::net::unix::OwnedWriteHalf>,
) -> Result<()> {
    let mut lease = ImeLease::default();
    let mut cancellation: Option<Cancellation> = None;
    let mut next_token = 1;
    let mut native_pending = VecDeque::new();
    loop {
        let deadline = cancellation.as_ref().map(|pending| pending.deadline);
        let (lane, mut value) = tokio::select! {
            message = inbox.recv() => message.context("all control readers ended")?,
            _ = async {
                if let Some(deadline) = deadline { tokio::time::sleep_until(deadline).await; }
                else { std::future::pending::<()>().await; }
            } => anyhow::bail!("IME cancellation acknowledgement deadline"),
        };
        match lane {
            Lane::Remote => {
                framing::validate_request(&value)?;
                let operation = value["op"].as_str().unwrap().to_owned();
                if operation == "video_delivery" || value["type"] == "video_delivery" {
                    outgoing.try_send(json!({"id":value["id"],"ok":false,"error":"video_delivery is reserved for host transport receipts"}))?;
                } else if operation == "ping" {
                    let received = value["_host_receive_ns"]
                        .as_u64()
                        .context("ping has no host receive measurement")?;
                    let client_send = value["client_send_ns"]
                        .as_u64()
                        .context("ping missing client send time")?;
                    outgoing.try_send(json!({"id":value["id"],"ok":true,"result":{"type":"pong","client_send_ns":client_send,"server_receive_ns":received,"server_clock_domain":transport::clock_domain()}}))?;
                } else if operation.starts_with("ime_") {
                    let result = if ime.is_none() {
                        Err(anyhow::anyhow!("host has no configured IME socket"))
                    } else if operation == "ime_cancel_all" {
                        Err(anyhow::anyhow!(
                            "ime_cancel_all is reserved for host lifecycle cleanup"
                        ))
                    } else if operation == "ime_status" {
                        Ok(())
                    } else if cancellation.is_some() {
                        Err(anyhow::anyhow!(
                            "IME cancellation barrier is pending; refresh ime_status before retrying"
                        ))
                    } else {
                        lease.authorize(&mut value)
                    };
                    if let Err(error) = result {
                        outgoing.try_send(
                            json!({"id":value["id"],"ok":false,"error":error.to_string()}),
                        )?;
                    } else {
                        write_record(ime.as_mut().unwrap(), &value).await?;
                    }
                } else {
                    if cancels_composition(&value) {
                        cancel_ime(&mut ime, &mut cancellation, &mut next_token, &operation)
                            .await?;
                    }
                    // Revoke immediately, even while the native request is held by
                    // a barrier. A late claim reply must not revive this lease.
                    lease.request(&value);
                    if cancellation.is_some() {
                        ensure!(
                            native_pending.len() < 64,
                            "native cancellation wait queue overflow"
                        );
                        native_pending.push_back(value);
                    } else {
                        write_record(&mut native, &value).await?;
                    }
                }
            }
            Lane::Native => {
                if lease.observe(&value) {
                    let reason = value["event"].as_str().unwrap_or("native_release");
                    cancel_ime(&mut ime, &mut cancellation, &mut next_token, reason).await?;
                }
                outgoing.try_send(value)?;
            }
            Lane::Delivery => {
                // Bookkeeping for this socket pair does not wait on IME input
                // cancellation and cannot authorize input or change ownership.
                write_record(&mut native, &value).await?;
            }
            Lane::Ime => {
                if value["event"] == "ime_cancelled_all"
                    && cancellation.as_ref().is_some_and(|pending| {
                        value["cancel_token"].as_u64() == Some(pending.token)
                    })
                {
                    ensure!(
                        value["cleanup_ok"] == true,
                        "IME agent could not cancel composition"
                    );
                    cancellation = None;
                    while let Some(request) = native_pending.pop_front() {
                        write_record(&mut native, &request).await?;
                    }
                }
                outgoing.try_send(value)?;
            }
        }
    }
}

#[cfg(test)]
#[path = "host/h264_tests.rs"]
mod h264_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::Client, identity};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn quic_close_drops_both_native_sockets() {
        socket_cleanup(false, false).await;
    }

    #[tokio::test]
    async fn quic_close_drops_ime_and_native_sockets() {
        socket_cleanup(true, false).await;
    }

    #[tokio::test]
    async fn ime_eof_drops_native_sockets_and_quic_session() {
        socket_cleanup(true, true).await;
    }

    async fn socket_cleanup(with_ime: bool, ime_eof: bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            let temporary = tempfile::tempdir().unwrap();
            let directory = temporary.path().join("pair");
            identity::generate(&directory).unwrap();
            let server = Identity::load(&directory.join("server.json")).unwrap();
            let client_identity = Identity::load(&directory.join("client.json")).unwrap();
            let endpoint = quinn::Endpoint::server(
                server.server_config().unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let address = endpoint.local_addr().unwrap();
            let (host_control, mut native_control) = UnixStream::pair().unwrap();
            let (host_frames, mut native_frames) = UnixStream::pair().unwrap();
            let (host_ime, mut native_ime) = UnixStream::pair().unwrap();
            let session = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, recv) = connection.accept_bi().await.unwrap();
                let mut recv = BufReader::new(recv);
                framing::read_json(&mut recv).await.unwrap();
                framing::write_json(&mut send, &json!({"event":"link_ready"}))
                    .await
                    .unwrap();
                let _ = forward(
                    connection,
                    recv,
                    send,
                    host_control,
                    host_frames,
                    with_ime.then_some(host_ime),
                )
                .await;
            });
            let mut client = Client::connect(address, &client_identity, Arc::new(|| {}))
                .await
                .unwrap();
            client.ping(99).unwrap();
            let pong = next_reply(&mut client.events, 99).await;
            assert!(pong["result"]["clock_sample"]["rtt_ns"].as_u64().is_some());
            assert_eq!(
                pong["result"]["server_clock_domain"],
                transport::clock_domain()
            );
            // ping is answered by the Rust host, without native/IMK work.
            let mut no_native_ping = [0];
            assert_eq!(
                native_control
                    .try_read(&mut no_native_ping)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::WouldBlock
            );
            client.send(json!({"id":1,"op":"status"})).unwrap();
            assert_eq!(
                framing::read_json(&mut native_control).await.unwrap()["op"],
                "status"
            );
            if ime_eof {
                native_ime.shutdown().await.unwrap();
            } else {
                client.close();
            }
            let mut byte = [0];
            assert_eq!(native_control.read(&mut byte).await.unwrap(), 0);
            assert_eq!(native_frames.read(&mut byte).await.unwrap(), 0);
            assert_eq!(native_ime.read(&mut byte).await.unwrap(), 0);
            session.await.unwrap();
            while !client.is_closed() {
                client.events.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn ime_without_configuration_returns_request_error() {
        let (host_native, _native) = UnixStream::pair().unwrap();
        let (_read, write) = host_native.into_split();
        let (incoming, inbox) = mpsc::channel(4);
        let (outgoing, mut replies) = mpsc::channel(4);
        let coordinator = tokio::spawn(control_loop(inbox, outgoing, write, None));
        incoming
            .send((Lane::Remote, json!({"id":1,"op":"ime_status"})))
            .await
            .unwrap();
        let reply = replies.recv().await.unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["ok"], false);
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .contains("no configured IME socket")
        );
        coordinator.abort();
    }

    async fn next_reply(replies: &mut mpsc::Receiver<Value>, id: u64) -> Value {
        loop {
            let value = replies.recv().await.unwrap();
            if value["id"].as_u64() == Some(id) {
                return value;
            }
        }
    }

    #[tokio::test]
    async fn ime_epoch_guard_and_ack_barrier_prevent_cross_target_composition() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (host_native, mut native) = UnixStream::pair().unwrap();
            let (_read, write) = host_native.into_split();
            let (host_ime, mut ime) = UnixStream::pair().unwrap();
            let (_read, ime_write) = host_ime.into_split();
            let (incoming, inbox) = mpsc::channel(32);
            let (outgoing, mut replies) = mpsc::channel(32);
            let coordinator = tokio::spawn(control_loop(inbox, outgoing, write, Some(ime_write)));

            incoming.send((Lane::Remote, json!({"id":1,"op":"claim","control_generation":4}))).await.unwrap();
            let cancel = framing::read_json(&mut ime).await.unwrap();
            assert_eq!(cancel["op"], "ime_cancel_all");
            let mut byte = [0];
            assert_eq!(native.try_read(&mut byte).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            incoming.send((Lane::Ime, json!({"event":"ime_cancelled_all","cancel_token":cancel["cancel_token"],"cleanup_ok":true}))).await.unwrap();
            assert_eq!(framing::read_json(&mut native).await.unwrap()["op"], "claim");
            incoming.send((Lane::Native, json!({"event":"input_claimed","epoch":7,"target_pid":42,"control_generation":4}))).await.unwrap();
            incoming.send((Lane::Native, json!({"id":1,"ok":true,"result":{"epoch":7,"control_generation":4}}))).await.unwrap();
            assert_eq!(next_reply(&mut replies, 1).await["ok"], true);

            incoming.send((Lane::Remote, json!({"id":2,"op":"ime_begin","epoch":7,"context_generation":10}))).await.unwrap();
            let begin = framing::read_json(&mut ime).await.unwrap();
            assert_eq!(begin["op"], "ime_begin");
            assert_eq!(begin["target_pid"], 42);
            incoming.send((Lane::Remote, json!({"id":3,"op":"ime_update","epoch":7,"target_pid":43}))).await.unwrap();
            assert_eq!(next_reply(&mut replies, 3).await["ok"], false);

            incoming.send((Lane::Remote, json!({"id":4,"op":"pointer","action":"down","epoch":7}))).await.unwrap();
            let cancel = framing::read_json(&mut ime).await.unwrap();
            assert_eq!(native.try_read(&mut byte).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            incoming.send((Lane::Remote, json!({"id":5,"op":"ime_update","epoch":7}))).await.unwrap();
            assert!(next_reply(&mut replies, 5).await["error"].as_str().unwrap().contains("barrier"));
            incoming.send((Lane::Ime, json!({"event":"ime_cancelled_all","cancel_token":cancel["cancel_token"],"cleanup_ok":true}))).await.unwrap();
            assert_eq!(framing::read_json(&mut native).await.unwrap()["op"], "pointer");

            incoming.send((Lane::Native, json!({"event":"control_invalidated","control_generation":5}))).await.unwrap();
            let cancel = framing::read_json(&mut ime).await.unwrap();
            incoming.send((Lane::Ime, json!({"event":"ime_cancelled_all","cancel_token":cancel["cancel_token"],"cleanup_ok":true}))).await.unwrap();
            incoming.send((Lane::Remote, json!({"id":6,"op":"ime_begin","epoch":7}))).await.unwrap();
            assert!(next_reply(&mut replies, 6).await["error"].as_str().unwrap().contains("current native claim"));
            coordinator.abort();
        }).await.unwrap();
    }

    #[test]
    fn late_claim_reply_after_release_cannot_restore_ime_ownership() {
        let mut lease = ImeLease::default();
        lease.request(&json!({"id":1,"op":"claim","control_generation":4}));
        lease.observe(
            &json!({"event":"input_claimed","epoch":7,"target_pid":42,"control_generation":4}),
        );
        lease.request(&json!({"id":2,"op":"release"}));
        lease.observe(&json!({"id":1,"ok":true,"result":{"epoch":7,"control_generation":4}}));
        assert!(lease.authorize(&mut json!({"epoch":7})).is_err());
    }

    #[tokio::test]
    async fn media_cancellation_does_not_return_budget_before_task_exit() {
        let mut budget = MediaBudget::default();
        let (cancel, mut receiver) = oneshot::channel();
        budget
            .reserve(1, transport::MEDIA_IN_FLIGHT_BYTES, cancel)
            .unwrap();
        assert!(!budget.accepts(1));
        budget.cancel_oldest();
        assert!(receiver.try_recv().is_ok());
        assert!(!budget.accepts(1)); // Cancel has not yet released memory/stream.
        budget.release(1).unwrap();
        assert_eq!(budget.bytes, 0);
        let mut receivers = Vec::new();
        for id in 2..2 + transport::MEDIA_IN_FLIGHT as u64 {
            let (cancel, receiver) = oneshot::channel();
            receivers.push(receiver);
            budget.reserve(id, 1, cancel).unwrap();
        }
        assert!(!budget.accepts(1)); // Count bound applies even to tiny frames.
        budget.cancel_oldest();
        assert!(receivers[0].try_recv().is_ok());
        assert!(receivers[1].try_recv().is_err());
        assert!(budget.release(99).is_err());
    }

    #[tokio::test]
    async fn latest_media_reports_only_unclaimed_replacements() {
        let latest = MediaLatest::default();
        let frame = |seq| {
            Arc::new(framing::Frame {
                meta: json!({"seq":seq}),
                payload: Vec::new(),
            })
        };
        assert!(latest.replace(frame(1)).is_none());
        assert_eq!(latest.replace(frame(2)).unwrap().meta["seq"], 1);
        assert_eq!(latest.take().await.meta["seq"], 2);
        // The sender owns frame 2 now. A new publication cannot report it lost.
        assert!(latest.replace(frame(3)).is_none());
        assert_eq!(latest.take().await.meta["seq"], 3);
    }

    #[tokio::test]
    async fn last_static_frame_deadline_is_reported_on_reliable_control() {
        use crate::identity;
        tokio::time::timeout(Duration::from_secs(10), async {
            let temporary = tempfile::tempdir().unwrap();
            let directory = temporary.path().join("pair");
            identity::generate(&directory).unwrap();
            let server = Identity::load(&directory.join("server.json")).unwrap();
            let client_identity = Identity::load(&directory.join("client.json")).unwrap();
            let endpoint = quinn::Endpoint::server(
                server.server_config().unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let address = endpoint.local_addr().unwrap();
            let (host_control, mut native_control) = UnixStream::pair().unwrap();
            let (host_frames, mut native_frames) = UnixStream::pair().unwrap();
            let session = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, recv) = connection.accept_bi().await.unwrap();
                let mut recv = BufReader::new(recv);
                framing::read_json(&mut recv).await.unwrap();
                framing::write_json(&mut send, &json!({"event":"link_ready"}))
                    .await
                    .unwrap();
                let _ = forward(connection, recv, send, host_control, host_frames, None).await;
            });
            let (_client_endpoint, connection) =
                transport::connect(address, &client_identity).await.unwrap();
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            framing::write_json(&mut send, &json!({"type":"hello"}))
                .await
                .unwrap();
            assert_eq!(
                framing::read_json(&mut recv).await.unwrap()["event"],
                "link_ready"
            );
            // Never read the media stream: this payload exceeds its receive
            // window. Only the final static AU is submitted; no next capture
            // exists to reveal a codec-sequence gap to the viewer.
            let mut payload = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65];
            payload.resize(5 * 1024 * 1024, 0x55);
            let frame = framing::Frame {
                meta: json!({"type":"frame","codec":"h264","seq":1,"generation":7,"mapping_id":1,
                    "width":48,"height":48,"coded_width":48,"coded_height":48,
                    "codec_generation":3,"codec_sequence":1,"is_keyframe":true,"frame_rate":[30,1],
                    "pts_100ns":0,"duration_100ns":333333}),
                payload,
            };
            framing::write_frame(&mut native_frames, &frame)
                .await
                .unwrap();
            let loss = framing::read_json(&mut recv).await.unwrap();
            assert_eq!(loss["event"], "media_loss");
            assert_eq!(loss["source"], "host_send");
            assert_eq!(loss["seq"], 1);
            assert_eq!(loss["codec"], "h264");
            assert_eq!(loss["generation"], 7);
            assert!(loss["reason"].as_str().unwrap().contains("deadline"));
            let receipt = framing::read_json(&mut native_control).await.unwrap();
            assert_eq!(receipt["type"], "video_delivery");
            assert_eq!(receipt["seq"], 1);
            assert_eq!(receipt["codec_generation"], 3);
            assert_eq!(receipt["codec_sequence"], 1);
            assert_eq!(receipt["delivered"], false);
            assert!(receipt["reason"].as_str().unwrap().contains("deadline"));
            connection.close(0u32.into(), b"test complete");
            session.await.unwrap();
        })
        .await
        .unwrap();
    }
}
