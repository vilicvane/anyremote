//! Event-driven Windows Session 0 headless loopback RDP session runner.

use crate::loopback_rdp::{
    audin::{AUDIO_INPUT_CHANNEL_NAME, AudinEvent, AudinInjector, AudinProtocol, AudioInputShared},
    local_computer_name,
    protocol::{
        self, AUDIO_PLAYBACK_DVC_CHANNEL_NAME, DISPLAY_CONTROL_CHANNEL_NAME, DisplayMonitorSpec,
        ERRINFO_DISCONNECTED_BY_OTHERCONNECTION, GRAPHICS_CHANNEL_NAME, PROTOCOL_HYBRID,
        ServerFrame, WEBAUTHN_CHANNEL_NAME,
    },
    rdpgfx::{self, RdpGfxSink},
    sspi::{CredSspStream, ZeroizingSecret},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    os::windows::io::AsRawSocket,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, HANDLE,
            INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        Networking::WinSock::{
            FD_CLOSE, FD_READ, SOCKET, WSACloseEvent, WSACreateEvent, WSAEVENT,
            WSAEnumNetworkEvents, WSAEventSelect, WSANETWORKEVENTS,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{PIPE_READMODE_MESSAGE, SetNamedPipeHandleState, WaitNamedPipeW},
            Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects},
        },
    },
    core::PCWSTR,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_UNLOCK_TIMEOUT: Duration = Duration::from_secs(25);
const WTS_FRAGMENT_BYTES: usize = 1600;
const CHANNEL_FLAG_FIRST: u32 = 1;
const CHANNEL_FLAG_LAST: u32 = 2;
const MAX_WEBAUTHN_MESSAGE_BYTES: usize = anyremote_session::passkey::MAX_PACKET_BYTES;

/// Configuration for a loopback RDP connection from Session 0 to `127.0.0.1`.
pub(crate) struct LoopbackRdpConfig {
    pub(crate) port: u16,
    pub(crate) domain: String,
    pub(crate) user: String,
    pub(crate) password: ZeroizingSecret,
    pub(crate) initial_width: u16,
    pub(crate) initial_height: u16,
    pub(crate) initial_scale_percent: u32,
    pub(crate) allow_audio_capture: bool,
}

/// Terminal reason a [`LoopbackRdpSession`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DisconnectReason {
    /// Another connection (typically physical console unlock / `tscon`) reclaimed the session.
    LocalTakeover,
    /// Explicitly stopped by [`LoopbackRdpSession::disconnect`] or drop.
    Stopped,
    /// Server closed the RDP connection cleanly without an explicit takeover error code.
    ServerClosed,
    /// Handshake or transport failure.
    Error(String),
}

struct OwnedEvent(HANDLE);
// SAFETY: Win32 event handles are kernel objects synchronized across threads.
unsafe impl Send for OwnedEvent {}
// SAFETY: Win32 event handles have no thread affinity.
unsafe impl Sync for OwnedEvent {}
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: closes owned Win32 event handle once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedFileHandle(HANDLE);
// SAFETY: Win32 file/pipe handles are kernel objects synchronized by the OS.
unsafe impl Send for OwnedFileHandle {}
// SAFETY: Win32 file/pipe handles have no thread affinity.
unsafe impl Sync for OwnedFileHandle {}
impl Drop for OwnedFileHandle {
    fn drop(&mut self) {
        // SAFETY: closes owned Win32 pipe handle once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedWsaEvent(WSAEVENT);
impl OwnedWsaEvent {
    fn as_handle(&self) -> HANDLE {
        HANDLE(self.0.0 as *mut core::ffi::c_void)
    }
}
impl Drop for OwnedWsaEvent {
    fn drop(&mut self) {
        // SAFETY: closes owned WSAEVENT handle created by WSACreateEvent.
        unsafe {
            let _ = WSACloseEvent(self.0);
        }
    }
}

enum Command {
    ApplyMonitors(Vec<DisplayMonitorSpec>),
    SetWebAuthnPipe(Option<String>),
    SendDvcData { channel_id: u32, payload: Vec<u8> },
    CloseDvcChannel { channel_id: u32 },
}

struct SharedState {
    cmd_event: OwnedEvent,
    stop_event: OwnedEvent,
    ready_event: OwnedEvent,
    disconnected_event: OwnedEvent,
    queue: Mutex<VecDeque<Command>>,
    reason: Mutex<Option<DisconnectReason>>,
    audio_input: Arc<AudioInputShared>,
}

impl SharedState {
    fn new() -> Result<Arc<Self>> {
        // SAFETY: creates four private manual-reset Win32 events.
        let (cmd, stop, ready, disconnected) = unsafe {
            (
                CreateEventW(None, true, false, None)?,
                CreateEventW(None, true, false, None)?,
                CreateEventW(None, true, false, None)?,
                CreateEventW(None, true, false, None)?,
            )
        };
        Ok(Arc::new(Self {
            cmd_event: OwnedEvent(cmd),
            stop_event: OwnedEvent(stop),
            ready_event: OwnedEvent(ready),
            disconnected_event: OwnedEvent(disconnected),
            queue: Mutex::new(VecDeque::new()),
            reason: Mutex::new(None),
            audio_input: AudioInputShared::new()?,
        }))
    }

    fn push_command(&self, cmd: Command) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(cmd);
        // SAFETY: signals owned manual-reset command wakeup event.
        let _ = unsafe { SetEvent(self.cmd_event.0) };
    }

    fn mark_ready(&self) {
        // SAFETY: signals owned manual-reset session ready event.
        let _ = unsafe { SetEvent(self.ready_event.0) };
    }

    fn finish(&self, reason: DisconnectReason) {
        let mut slot = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
        drop(slot);
        // SAFETY: signals owned manual-reset disconnected event.
        let _ = unsafe { SetEvent(self.disconnected_event.0) };
    }

    fn disconnect_reason(&self) -> Option<DisconnectReason> {
        self.reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Cloneable thread-safe handle to issue live `MS-RDPEDISP` layout updates and
/// register the session's `WebAuthN_Channel` named pipe on a running session.
#[derive(Clone)]
pub(crate) struct LoopbackRdpHandle {
    shared: Arc<SharedState>,
}

impl LoopbackRdpHandle {
    /// Submit a live `MS-RDPEDISP` multi-monitor mixed-DPI layout update.
    pub(crate) fn apply_monitors(&self, monitors: &[DisplayMonitorSpec]) -> Result<()> {
        ensure!(
            self.shared.disconnect_reason().is_none(),
            "loopback RDP session is already disconnected"
        );
        let normalized = DisplayMonitorSpec::normalize_layout(monitors)?;
        self.shared.push_command(Command::ApplyMonitors(normalized));
        Ok(())
    }

    /// Configure the run-scoped `WebAuthN_Channel` named pipe opened by `anyremote-windows-host`.
    pub(crate) fn set_webauthn_pipe(&self, pipe_path: Option<String>) {
        self.shared
            .push_command(Command::SetWebAuthnPipe(pipe_path));
    }

    /// Returns the shared `[MS-RDPEAI]` audio-input buffer and demand notifier
    /// bridged to the user-session host via `AudioInputPipeServer`.
    pub(crate) fn audio_input_shared(&self) -> Arc<AudioInputShared> {
        Arc::clone(&self.shared.audio_input)
    }

    /// Returns true once the loopback RDP connection has disconnected.
    pub(crate) fn is_disconnected(&self) -> bool {
        self.shared.disconnect_reason().is_some()
    }
}

/// Owns a live headless loopback RDP connection thread.
pub(crate) struct LoopbackRdpSession {
    shared: Arc<SharedState>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackRdpSession {
    /// Connect to `127.0.0.1:<port>` with native Windows `CREDSSP` and block
    /// until the server reports `SaveSessionInfo` (session unlocked & active),
    /// the connection fails, or `external_stop` is signaled.
    pub(crate) fn connect(cfg: LoopbackRdpConfig, external_stop: Option<HANDLE>) -> Result<Self> {
        let shared = SharedState::new().context("create loopback RDP sync events")?;
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("anyremote-loopback-rdp".into())
            .spawn(move || run_rdp_thread(cfg, worker_shared))
            .context("spawn loopback RDP thread")?;

        let mut handles = vec![shared.ready_event.0, shared.disconnected_event.0];
        if let Some(ext) = external_stop {
            handles.push(ext);
        }

        // SAFETY: waits on owned ready/disconnected handles and optional borrowed service stop handle.
        let wait = unsafe {
            WaitForMultipleObjects(&handles, false, SESSION_UNLOCK_TIMEOUT.as_millis() as u32)
        };

        let mut session = Self {
            shared: Arc::clone(&shared),
            worker: Some(worker),
        };

        if wait == WAIT_OBJECT_0 {
            return Ok(session);
        }

        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            let reason = session.disconnect_reason();
            session.disconnect();
            match reason {
                Some(DisconnectReason::Error(msg)) => bail!("{msg}"),
                Some(DisconnectReason::LocalTakeover) => {
                    bail!("启动期间本机控制台已重新接管会话。")
                }
                _ => bail!("本地回环 RDP 会话在解锁就绪前已关闭。"),
            }
        }

        session.disconnect();
        if external_stop.is_some() && wait.0 == WAIT_OBJECT_0.0 + 2 {
            bail!("服务正在停止，已取消虚拟屏独占会话启动。");
        }
        bail!("等待本地回环 RDP 会话解锁就绪超时（25 秒）。")
    }

    pub(crate) fn handle(&self) -> LoopbackRdpHandle {
        LoopbackRdpHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Borrowed manual-reset Win32 event signaled immediately when RDP disconnects.
    pub(crate) fn disconnected_event(&self) -> HANDLE {
        self.shared.disconnected_event.0
    }

    pub(crate) fn disconnect_reason(&self) -> Option<DisconnectReason> {
        self.shared.disconnect_reason()
    }

    /// Disconnect cleanly and join the background RDP thread.
    pub(crate) fn disconnect(&mut self) {
        // SAFETY: signals owned manual-reset stop event.
        let _ = unsafe { SetEvent(self.shared.stop_event.0) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for LoopbackRdpSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

const WEBAUTHN_TX_QUEUE_CAPACITY: usize = 16;

struct WebAuthnRelay {
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    close_event: Arc<OwnedEvent>,
    pending_buf: Vec<u8>,
    expected_len: Option<usize>,
}

impl WebAuthnRelay {
    fn enqueue_request(&self, msg: Vec<u8>) -> bool {
        if msg.is_empty() || msg.len() > MAX_WEBAUTHN_MESSAGE_BYTES {
            return false;
        }
        self.tx.as_ref().is_some_and(|tx| tx.try_send(msg).is_ok())
    }
}

impl Drop for WebAuthnRelay {
    fn drop(&mut self) {
        self.tx = None;
        // SAFETY: signals owned manual-reset relay close event so both overlapped
        // pipe worker threads cancel pending I/O and exit promptly.
        let _ = unsafe { SetEvent(self.close_event.0) };
    }
}

fn read_tpkt_plain(tcp: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut hdr = [0u8; 4];
    tcp.read_exact(&mut hdr)?;
    if hdr[0] != 0x03 {
        return Err(io::Error::other(format!(
            "unexpected TPKT version 0x{:02X}",
            hdr[0]
        )));
    }
    let total = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    if total < 4 {
        return Err(io::Error::other(format!("invalid TPKT length {total}")));
    }
    let mut body = vec![0u8; total - 4];
    tcp.read_exact(&mut body)?;
    Ok(body)
}

fn read_tpkt_encrypted_blocking(stream: &mut CredSspStream) -> io::Result<Vec<u8>> {
    loop {
        if let Some((frame, consumed)) =
            protocol::try_parse_server_frame(stream.buffered_plaintext())?
        {
            stream.consume_plaintext(consumed);
            match frame {
                ServerFrame::Tpkt(body) => return Ok(body),
                ServerFrame::FastPath(_) => continue,
            }
        }
        if !stream.pump_read_blocking()? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF waiting for RDP handshake PDU",
            ));
        }
    }
}

fn run_rdp_thread(cfg: LoopbackRdpConfig, shared: Arc<SharedState>) {
    let outcome = run_rdp_inner(cfg, &shared);
    shared.audio_input.set_demand(None);
    match outcome {
        Ok(reason) => shared.finish(reason),
        Err(err) => {
            if is_event_set(shared.stop_event.0) {
                shared.finish(DisconnectReason::Stopped);
            } else {
                shared.finish(DisconnectReason::Error(err.to_string()));
            }
        }
    }
}

fn is_event_set(event: HANDLE) -> bool {
    // SAFETY: non-blocking query on owned Win32 event handle.
    unsafe { WaitForMultipleObjects(&[event], false, 0) == WAIT_OBJECT_0 }
}

fn run_rdp_inner(cfg: LoopbackRdpConfig, shared: &Arc<SharedState>) -> Result<DisconnectReason> {
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let mut tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| {
        if e.kind() == io::ErrorKind::ConnectionRefused {
            anyhow::anyhow!(
                "本机远程桌面服务（127.0.0.1:{}）未监听，虚拟屏独占模式需要 Windows 专业版/企业版并启用远程桌面服务。",
                cfg.port
            )
        } else {
            anyhow::anyhow!("连接本机远程桌面回环端口（127.0.0.1:{}）失败：{e}", cfg.port)
        }
    })?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    tcp.set_write_timeout(Some(CONNECT_TIMEOUT))?;

    // 1. X.224 Connection Request (PROTOCOL_HYBRID = CredSSP/NLA)
    let cr = protocol::build_x224_connection_request(PROTOCOL_HYBRID);
    tcp.write_all(&cr)?;
    tcp.flush()?;

    let cc = read_tpkt_plain(&mut tcp).context("read X.224 Connection Confirm")?;
    let selected_protocol = protocol::parse_x224_connection_confirm(&cc)?;
    ensure!(
        selected_protocol == PROTOCOL_HYBRID,
        "本机远程桌面未协商 CredSSP (NLA) 协议（selected=0x{selected_protocol:08X}）"
    );

    // 2. Native Windows SSPI CredSSP (NTLM / Kerberos / Microsoft Account CloudAP)
    let spn = format!("TERMSRV/{}", local_computer_name());
    let mut stream = CredSspStream::connect(tcp, &spn, &cfg.domain, &cfg.user, &cfg.password)?;

    // 3. MCS Connect-Initial / Connect-Response
    let ci = protocol::build_mcs_connect_initial(
        cfg.initial_width,
        cfg.initial_height,
        cfg.initial_scale_percent,
        selected_protocol,
    );
    stream.write_all_encrypted(&ci)?;
    let resp_body = read_tpkt_encrypted_blocking(&mut stream)?;
    let mcs_channels = protocol::parse_sc_net(&resp_body)?;
    let global_chan = mcs_channels.global;
    let drdynvc_chan = mcs_channels.drdynvc;
    let rdpsnd_chan = mcs_channels.rdpsnd;
    let rdpdr_chan = mcs_channels.rdpdr;

    // 4. MCS Erect Domain + Attach User
    stream.write_all_encrypted(&protocol::wrap_x224_data(&[0x04, 0x01, 0x00, 0x01, 0x00]))?;
    stream.write_all_encrypted(&protocol::wrap_x224_data(&[0x28]))?;
    let auc = read_tpkt_encrypted_blocking(&mut stream)?;
    ensure!(
        auc.len() >= 7 && auc[3] == 0x2E && auc[4] == 0,
        "MCS AttachUserConfirm 失败"
    );
    let user_id = 1001 + protocol::read_u16_be(&auc, 5);

    // 5. MCS Channel Join
    let mut channels = vec![user_id, global_chan];
    if let Some(c) = drdynvc_chan {
        channels.push(c);
    }
    if let Some(c) = rdpsnd_chan {
        channels.push(c);
    }
    if let Some(c) = rdpdr_chan {
        channels.push(c);
    }
    for chan in channels {
        let mut req = vec![0x38];
        protocol::push_u16_be(&mut req, user_id - 1001);
        protocol::push_u16_be(&mut req, chan);
        stream.write_all_encrypted(&protocol::wrap_x224_data(&req))?;
        let cjc = read_tpkt_encrypted_blocking(&mut stream)?;
        ensure!(
            cjc.len() >= 5 && cjc[3] == 0x3E && cjc[4] == 0,
            "MCS ChannelJoin({chan}) 失败"
        );
    }

    // 6. Client Info PDU (NLA: INFO_AUTOLOGON with empty credential fields)
    let info_pdu = protocol::build_client_info_pdu(cfg.allow_audio_capture);
    stream.write_all_encrypted(&protocol::encode_mcs_send_data(
        user_id,
        global_chan,
        &info_pdu,
    ))?;

    // 7. Transition to pure event-driven WSAEventSelect loop (zero polling).
    let raw_socket = SOCKET(stream.tcp().as_raw_socket() as usize);
    // SAFETY: creates a private manual-reset Winsock event for FD_READ | FD_CLOSE.
    let sock_event = OwnedWsaEvent(unsafe { WSACreateEvent()? });
    // SAFETY: associates raw_socket with sock_event (automatically sets non-blocking mode).
    let select_rc =
        unsafe { WSAEventSelect(raw_socket, Some(sock_event.0), (FD_READ | FD_CLOSE) as i32) };
    ensure!(select_rc == 0, "WSAEventSelect failed");

    let mut active = false;
    let mut disp_dvc_id: Option<u32> = None;
    let mut disp_caps_ready = false;
    let mut gfx_dvc_id: Option<u32> = None;
    let mut gfx_sink = RdpGfxSink::default();
    let mut total_gfx_frames_decoded: u32 = 0;
    let mut audio_dvc_id: Option<u32> = None;
    let mut rdpsnd_dvc_sink = protocol::RdpSndSink::default();
    let mut audin_dvc_id: Option<u32> = None;
    let mut audin_proto = AudinProtocol::default();
    let mut _audin_injector: Option<AudinInjector> = None;
    let mut pending_monitors: Option<Vec<DisplayMonitorSpec>> = None;
    let mut applied_monitors: Option<Vec<DisplayMonitorSpec>> = None;
    let mut webauthn_pipe_path: Option<String> = None;
    let mut webauthn_relays: HashMap<u32, WebAuthnRelay> = HashMap::new();
    let mut last_error_info: Option<u32> = None;
    let mut ready_signaled = false;
    let mut fontmap_at: Option<Instant> = None;
    let mut rdpsnd_sink = protocol::RdpSndSink::default();
    let mut rdpdr_sink = protocol::RdpDrSink::default();

    loop {
        if is_event_set(shared.stop_event.0) {
            return Ok(DisconnectReason::Stopped);
        }

        // Drain queued commands before checking socket events.
        // SAFETY: reset cmd_event BEFORE draining queue so concurrent pushes re-signal it.
        let _ = unsafe { ResetEvent(shared.cmd_event.0) };
        loop {
            let cmd = shared
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some(cmd) = cmd else {
                break;
            };
            match cmd {
                Command::ApplyMonitors(monitors) => {
                    applied_monitors = Some(monitors.clone());
                    if disp_caps_ready
                        && let (Some(drdynvc), Some(did)) = (drdynvc_chan, disp_dvc_id)
                    {
                        for pkt in protocol::build_display_layout_dvc(did, &monitors)? {
                            stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                user_id, drdynvc, &pkt,
                            ))?;
                        }
                    } else {
                        pending_monitors = Some(monitors);
                    }
                }
                Command::SetWebAuthnPipe(path) => {
                    webauthn_pipe_path = path;
                }
                Command::SendDvcData {
                    channel_id,
                    payload,
                } => {
                    if (webauthn_relays.contains_key(&channel_id)
                        || audin_dvc_id == Some(channel_id))
                        && let Some(drdynvc) = drdynvc_chan
                    {
                        for pkt in protocol::build_dvc_data_packets(channel_id, &payload) {
                            stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                user_id, drdynvc, &pkt,
                            ))?;
                        }
                    }
                }
                Command::CloseDvcChannel { channel_id } => {
                    if webauthn_relays.remove(&channel_id).is_some()
                        && let Some(drdynvc) = drdynvc_chan
                    {
                        let pkt = protocol::build_dvc_close(channel_id);
                        let _ = stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id, drdynvc, &pkt,
                        ));
                    }
                }
            }
        }

        // Clear/inspect Winsock event BEFORE draining socket to prevent missed wakeups.
        let mut net_events = WSANETWORKEVENTS::default();
        // SAFETY: queries and atomically resets sock_event for raw_socket.
        let _ = unsafe { WSAEnumNetworkEvents(raw_socket, sock_event.0, &mut net_events) };

        let alive = stream.pump_read_nonblocking()?;

        while let Some((frame, consumed)) =
            protocol::try_parse_server_frame(stream.buffered_plaintext())?
        {
            stream.consume_plaintext(consumed);
            let ServerFrame::Tpkt(body) = frame else {
                // FastPath graphics updates are discarded (MS-RDPEGFX Stall keeps them at 0 B/s).
                continue;
            };

            if body.len() >= 4 && body[3] == 0x20 {
                // MCS DisconnectProviderUltimatum
                return Ok(classify_disconnect(last_error_info));
            }
            let Some((chan, payload)) = protocol::parse_mcs_indication(&body) else {
                continue;
            };

            if chan == global_chan {
                if !active && payload.len() >= 8 {
                    let w0 = protocol::read_u16_le(payload, 0);
                    let w1 = protocol::read_u16_le(payload, 2);
                    if (w0 & 0x0080) != 0 && w1 == 0x0000 {
                        // Server License PDU
                        continue;
                    }
                }
                if payload.len() < 6 {
                    continue;
                }
                let pdu_type = protocol::read_u16_le(payload, 2) & 0x000F;
                match pdu_type {
                    1 => {
                        // PDUTYPE_DEMANDACTIVEPDU (initial or reactivation)
                        if payload.len() < 10 {
                            continue;
                        }
                        let share_id = protocol::read_u32_le(payload, 6);
                        let ca = protocol::build_confirm_active_pdu(
                            user_id,
                            share_id,
                            cfg.initial_width,
                            cfg.initial_height,
                        );
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id,
                            global_chan,
                            &ca,
                        ))?;
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id,
                            global_chan,
                            &protocol::build_sync_pdu(user_id, share_id),
                        ))?;
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id,
                            global_chan,
                            &protocol::build_control_pdu(user_id, share_id, 4), // COOPERATE
                        ))?;
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id,
                            global_chan,
                            &protocol::build_control_pdu(user_id, share_id, 1), // REQUEST_CONTROL
                        ))?;
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id,
                            global_chan,
                            &protocol::build_font_list_pdu(user_id, share_id),
                        ))?;
                    }
                    7 => {
                        // PDUTYPE_DATAPDU
                        if payload.len() < 18 {
                            continue;
                        }
                        let pdu_type2 = payload[14];
                        match pdu_type2 {
                            40 => {
                                // PDUTYPE2_FONTMAP
                                active = true;
                                fontmap_at.get_or_insert_with(Instant::now);
                            }
                            38 => {
                                // PDUTYPE2_SAVE_SESSION_INFO: logon/unlock confirmed!
                                if !ready_signaled {
                                    ready_signaled = true;
                                    shared.mark_ready();
                                }
                            }
                            47 if payload.len() >= 22 => {
                                // PDUTYPE2_SET_ERROR_INFO_PDU
                                last_error_info = Some(protocol::read_u32_le(payload, 18));
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            } else if Some(chan) == drdynvc_chan && payload.len() >= 9 {
                let dvc = &payload[8..];
                let hdr = dvc[0];
                let cmd = hdr >> 4;
                let cb_id = hdr & 0x03;
                match cmd {
                    0x05 => {
                        // DYNVC_CAPS_VERSION -> reply v2
                        let reply = protocol::wrap_static_vc(&[0x50, 0x00, 0x02, 0x00]);
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id, chan, &reply,
                        ))?;
                    }
                    0x01 => {
                        // DYNVC_CREATE_REQ
                        let Some((id_len, ch_id)) = protocol::parse_dvc_id(dvc) else {
                            continue;
                        };
                        let name_bytes = &dvc[1 + id_len..];
                        let nul = name_bytes
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(name_bytes.len());
                        let name = String::from_utf8_lossy(&name_bytes[..nul]);

                        let is_disp = name == DISPLAY_CONTROL_CHANNEL_NAME;
                        let is_gfx = name == GRAPHICS_CHANNEL_NAME;
                        let is_audio_dvc = name == AUDIO_PLAYBACK_DVC_CHANNEL_NAME;
                        let is_audin = cfg.allow_audio_capture && name == AUDIO_INPUT_CHANNEL_NAME;
                        let mut accept = is_disp || is_gfx || is_audio_dvc || is_audin;

                        if is_audio_dvc {
                            audio_dvc_id = Some(ch_id);
                            rdpsnd_dvc_sink = protocol::RdpSndSink::default();
                        }
                        if is_audin {
                            _audin_injector = None;
                            shared.audio_input.set_demand(None);
                            audin_dvc_id = Some(ch_id);
                            audin_proto = AudinProtocol::default();
                        }

                        if name == WEBAUTHN_CHANNEL_NAME
                            && let Some(pipe_path) = webauthn_pipe_path.as_deref()
                            && let Ok(relay) =
                                open_webauthn_relay(pipe_path, ch_id, Arc::clone(shared))
                        {
                            webauthn_relays.insert(ch_id, relay);
                            accept = true;
                        }

                        if is_disp {
                            disp_dvc_id = Some(ch_id);
                            disp_caps_ready = false;
                            if pending_monitors.is_none()
                                && let Some(last) = &applied_monitors
                            {
                                pending_monitors = Some(last.clone());
                            }
                        }

                        let status: u32 = if accept { 0 } else { 0xC000_0001 };
                        let mut rsp = Vec::with_capacity(5 + id_len);
                        rsp.push((0x01 << 4) | cb_id);
                        rsp.extend_from_slice(&dvc[1..1 + id_len]);
                        protocol::push_u32_le(&mut rsp, status);
                        let pkt = protocol::wrap_static_vc(&rsp);
                        stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                            user_id, chan, &pkt,
                        ))?;

                        if is_gfx {
                            gfx_dvc_id = Some(ch_id);
                            gfx_sink = RdpGfxSink::default();
                            total_gfx_frames_decoded = 0;
                            // Advertise RDPGFX capabilities; every received END_FRAME
                            // is acknowledged immediately (0 ms) so rdpcorets/RDPUDD/dwm
                            // never throttle session composition or WGC below 60 FPS.
                            let caps_pkt = protocol::build_rdpgfx_caps_advertise(ch_id);
                            stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                user_id, chan, &caps_pkt,
                            ))?;
                        }
                    }
                    0x02 | 0x03 => {
                        // DYNVC_DATA_FIRST / DYNVC_DATA
                        let Some((id_len, ch_id)) = protocol::parse_dvc_id(dvc) else {
                            continue;
                        };
                        let mut off = 1 + id_len;
                        let mut first_total_len: Option<usize> = None;
                        if cmd == 0x02 {
                            let Some((len_bytes, total)) =
                                protocol::parse_dvc_first_len(hdr, &dvc[off..])
                            else {
                                continue;
                            };
                            off += len_bytes;
                            first_total_len = Some(total);
                        }
                        if off > dvc.len() {
                            continue;
                        }
                        let data = &dvc[off..];

                        if Some(ch_id) == disp_dvc_id {
                            if data.len() >= 8 && protocol::read_u32_le(data, 0) == 5 {
                                disp_caps_ready = true;
                                if let Some(monitors) = pending_monitors.take() {
                                    for pkt in protocol::build_display_layout_dvc(ch_id, &monitors)?
                                    {
                                        stream.write_all_encrypted(
                                            &protocol::encode_mcs_send_data(user_id, chan, &pkt),
                                        )?;
                                    }
                                }
                            }
                        } else if Some(ch_id) == gfx_dvc_id {
                            let batch =
                                gfx_sink.handle_dvc_chunk(cmd == 0x02, first_total_len, data);
                            // Acknowledge every completed `[MS-RDPEGFX]` frame immediately
                            // (0 ms, queueDepth = 0) just like native `mstsc.exe`. Holding
                            // ACKs (even by 33 ms) causes Windows `rdpcorets`/`RDPUDD` to
                            // backpressure `dwm.exe` and cap live WGC capture at ~32-37 FPS.
                            for frame_id in batch.end_frame_ids {
                                total_gfx_frames_decoded = total_gfx_frames_decoded.wrapping_add(1);
                                let ack = rdpgfx::build_rdpgfx_frame_ack(
                                    ch_id,
                                    frame_id,
                                    total_gfx_frames_decoded,
                                    0,
                                );
                                stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                    user_id, chan, &ack,
                                ))?;
                            }
                        } else if Some(ch_id) == audio_dvc_id {
                            for raw in
                                rdpsnd_dvc_sink.handle_dvc_chunk(cmd == 0x02, first_total_len, data)
                            {
                                for pkt in protocol::build_dvc_data_packets(ch_id, &raw) {
                                    stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                        user_id, chan, &pkt,
                                    ))?;
                                }
                            }
                        } else if Some(ch_id) == audin_dvc_id {
                            let (replies, events) =
                                audin_proto.handle_dvc_chunk(cmd == 0x02, first_total_len, data);
                            for raw in replies {
                                for pkt in protocol::build_dvc_data_packets(ch_id, &raw) {
                                    stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                                        user_id, chan, &pkt,
                                    ))?;
                                }
                            }
                            for ev in events {
                                match ev {
                                    AudinEvent::Opened(fmt) => {
                                        _audin_injector = None;
                                        shared.audio_input.set_demand(Some(fmt));
                                        let tx_shared = Arc::clone(shared);
                                        let send_dvc =
                                            Arc::new(move |channel_id: u32, payload: Vec<u8>| {
                                                tx_shared.push_command(Command::SendDvcData {
                                                    channel_id,
                                                    payload,
                                                });
                                            });
                                        if let Ok(inj) = AudinInjector::start(
                                            ch_id,
                                            fmt,
                                            Arc::clone(&shared.audio_input),
                                            send_dvc,
                                        ) {
                                            _audin_injector = Some(inj);
                                        }
                                    }
                                    AudinEvent::Closed => {
                                        _audin_injector = None;
                                        shared.audio_input.set_demand(None);
                                    }
                                }
                            }
                        } else if let Some(relay) = webauthn_relays.get_mut(&ch_id) {
                            let mut failed = false;
                            if cmd == 0x02 {
                                relay.pending_buf.clear();
                                relay.expected_len = first_total_len;
                                relay.pending_buf.extend_from_slice(data);
                            } else if relay.expected_len.is_some() {
                                relay.pending_buf.extend_from_slice(data);
                            } else {
                                if !relay.enqueue_request(data.to_vec()) {
                                    failed = true;
                                }
                                if failed {
                                    webauthn_relays.remove(&ch_id);
                                    let close_pkt = protocol::build_dvc_close(ch_id);
                                    let _ = stream.write_all_encrypted(
                                        &protocol::encode_mcs_send_data(user_id, chan, &close_pkt),
                                    );
                                }
                                continue;
                            }

                            if let Some(expected) = relay.expected_len {
                                if expected == 0
                                    || expected > MAX_WEBAUTHN_MESSAGE_BYTES
                                    || relay.pending_buf.len() > MAX_WEBAUTHN_MESSAGE_BYTES
                                {
                                    failed = true;
                                } else if relay.pending_buf.len() >= expected {
                                    let mut msg = std::mem::take(&mut relay.pending_buf);
                                    msg.truncate(expected);
                                    relay.expected_len = None;
                                    if !relay.enqueue_request(msg) {
                                        failed = true;
                                    }
                                }
                            }
                            if failed {
                                webauthn_relays.remove(&ch_id);
                                let close_pkt = protocol::build_dvc_close(ch_id);
                                let _ = stream.write_all_encrypted(
                                    &protocol::encode_mcs_send_data(user_id, chan, &close_pkt),
                                );
                            }
                        }
                    }
                    0x04 => {
                        // DYNVC_CLOSE
                        if let Some((_, ch_id)) = protocol::parse_dvc_id(dvc) {
                            if disp_dvc_id == Some(ch_id) {
                                disp_dvc_id = None;
                                disp_caps_ready = false;
                            }
                            if gfx_dvc_id == Some(ch_id) {
                                gfx_dvc_id = None;
                                gfx_sink = RdpGfxSink::default();
                            }
                            if audio_dvc_id == Some(ch_id) {
                                audio_dvc_id = None;
                                rdpsnd_dvc_sink = protocol::RdpSndSink::default();
                            }
                            if audin_dvc_id == Some(ch_id) {
                                audin_dvc_id = None;
                                _audin_injector = None;
                                let _ = audin_proto.close_channel();
                                shared.audio_input.set_demand(None);
                            }
                            webauthn_relays.remove(&ch_id);
                        }
                    }
                    _ => {}
                }
            } else if Some(chan) == rdpsnd_chan {
                for reply in rdpsnd_sink.handle_static_vc(payload) {
                    stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                        user_id, chan, &reply,
                    ))?;
                }
            } else if Some(chan) == rdpdr_chan {
                for reply in rdpdr_sink.handle_static_vc(payload) {
                    stream.write_all_encrypted(&protocol::encode_mcs_send_data(
                        user_id, chan, &reply,
                    ))?;
                }
            }
        }

        if !alive || (net_events.lNetworkEvents & (FD_CLOSE as i32)) != 0 {
            return Ok(classify_disconnect(last_error_info));
        }

        // Pure event-driven wait (INFINITE) until stop, command, or socket activity.
        let handles = [
            shared.stop_event.0,
            shared.cmd_event.0,
            sock_event.as_handle(),
        ];
        // SAFETY: waits on three owned valid event handles.
        let _ = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
    }
}

fn classify_disconnect(error_info: Option<u32>) -> DisconnectReason {
    match error_info {
        Some(ERRINFO_DISCONNECTED_BY_OTHERCONNECTION) => DisconnectReason::LocalTakeover,
        Some(0) | None => DisconnectReason::ServerClosed,
        Some(code) => DisconnectReason::Error(format!(
            "远程桌面连接被服务端终止（SetErrorInfo=0x{code:08X}）"
        )),
    }
}

fn open_webauthn_relay(
    pipe_path: &str,
    channel_id: u32,
    shared: Arc<SharedState>,
) -> Result<WebAuthnRelay> {
    let wide: Vec<u16> = pipe_path.encode_utf16().chain(Some(0)).collect();
    // Open with FILE_FLAG_OVERLAPPED so full-duplex concurrent ReadFile (response
    // pump) and WriteFile (request pump) never serialize on Windows' synchronous
    // FILE_OBJECT lock and deadlock the loopback RDP / MS-RDPEGFX loop.
    let mut handle = INVALID_HANDLE_VALUE;
    for attempt in 0..2 {
        // SAFETY: opens run-scoped host passkey named pipe created by passkey_bridge.rs.
        match unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                Default::default(),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        } {
            Ok(h) => {
                handle = h;
                break;
            }
            Err(err) if attempt == 0 && err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // SAFETY: bounded 200 ms wait for passkey_bridge listener to re-arm.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 200) };
            }
            Err(err) => return Err(err).context("open WebAuthN passkey pipe"),
        }
    }
    ensure!(
        handle != INVALID_HANDLE_VALUE,
        "invalid WebAuthN pipe handle"
    );

    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: sets message read mode on owned client pipe handle.
    if let Err(err) = unsafe { SetNamedPipeHandleState(handle, Some(&mode), None, None) } {
        // SAFETY: close handle on setup failure before transferring ownership.
        let _ = unsafe { CloseHandle(handle) };
        return Err(err).context("set WebAuthN pipe message mode");
    }

    // SAFETY: private manual-reset event closed on WebAuthnRelay drop.
    let close_raw = match unsafe { CreateEventW(None, true, false, None) } {
        Ok(ev) => ev,
        Err(err) => {
            // SAFETY: close handle on setup failure.
            let _ = unsafe { CloseHandle(handle) };
            return Err(err).context("create WebAuthN relay close event");
        }
    };
    let close_event = Arc::new(OwnedEvent(close_raw));
    let pipe = Arc::new(OwnedFileHandle(handle));
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(WEBAUTHN_TX_QUEUE_CAPACITY);

    let reader_pipe = Arc::clone(&pipe);
    let reader_close = Arc::clone(&close_event);
    let reader_shared = Arc::clone(&shared);
    thread::Builder::new()
        .name(format!("anyremote-rdp-webauthn-rx-{channel_id}"))
        .spawn(move || {
            pump_webauthn_pipe_to_dvc(reader_pipe, channel_id, reader_shared, reader_close)
        })
        .context("spawn WebAuthN pipe reader thread")?;

    let writer_pipe = Arc::clone(&pipe);
    let writer_close = Arc::clone(&close_event);
    let writer_shared = Arc::clone(&shared);
    if let Err(err) = thread::Builder::new()
        .name(format!("anyremote-rdp-webauthn-tx-{channel_id}"))
        .spawn(move || {
            pump_webauthn_dvc_to_pipe(writer_pipe, rx, channel_id, writer_shared, writer_close)
        })
    {
        // SAFETY: cancel reader thread immediately on writer spawn failure.
        let _ = unsafe { SetEvent(close_event.0) };
        return Err(err).context("spawn WebAuthN pipe writer thread");
    }

    Ok(WebAuthnRelay {
        tx: Some(tx),
        close_event,
        pending_buf: Vec::new(),
        expected_len: None,
    })
}

fn overlapped_pipe_io(
    pipe: &OwnedFileHandle,
    stop_event: HANDLE,
    close_event: HANDLE,
    call: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> io::Result<usize> {
    if is_event_set(stop_event) || is_event_set(close_event) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "WebAuthN relay stopped",
        ));
    }
    // SAFETY: unnamed manual-reset event scoped strictly to this single I/O call.
    let io_event = OwnedEvent(
        unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| io::Error::other(e.to_string()))?,
    );
    let mut overlapped = OVERLAPPED {
        hEvent: io_event.0,
        ..Default::default()
    };
    // SAFETY: overlapped and caller buffer stay pinned on this stack frame until
    // GetOverlappedResult completes (including after CancelIoEx).
    unsafe {
        match call(&mut overlapped) {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                let wait =
                    WaitForMultipleObjects(&[stop_event, close_event, io_event.0], false, INFINITE);
                if wait.0 != WAIT_OBJECT_0.0 + 2 {
                    let _ = CancelIoEx(pipe.0, Some(&overlapped));
                    let mut drained = 0u32;
                    let _ = GetOverlappedResult(pipe.0, &overlapped, &mut drained, true);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "WebAuthN relay cancelled",
                    ));
                }
            }
            Err(err) => return Err(io::Error::other(err.to_string())),
        }
        let mut transferred = 0u32;
        GetOverlappedResult(pipe.0, &overlapped, &mut transferred, true)
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(transferred as usize)
    }
}

/// Forward raw reassembled `[MS-RDPEWA]` request payloads to `passkey_bridge`
/// as single message-mode writes (no 8-byte WTS header — `passkey_bridge`
/// reads raw CBOR messages and only uses 8-byte WTS framing on replies).
fn pump_webauthn_dvc_to_pipe(
    pipe: Arc<OwnedFileHandle>,
    rx: mpsc::Receiver<Vec<u8>>,
    channel_id: u32,
    shared: Arc<SharedState>,
    close_event: Arc<OwnedEvent>,
) {
    while let Ok(payload) = rx.recv() {
        if payload.is_empty() || payload.len() > MAX_WEBAUTHN_MESSAGE_BYTES {
            break;
        }
        let written = overlapped_pipe_io(&pipe, shared.stop_event.0, close_event.0, |ov| {
            // SAFETY: payload stays alive through overlapped_pipe_io completion.
            unsafe { WriteFile(pipe.0, Some(&payload), None, Some(ov)) }
        });
        match written {
            Ok(n) if n == payload.len() => {}
            _ => {
                shared.push_command(Command::CloseDvcChannel { channel_id });
                break;
            }
        }
    }
}

fn pump_webauthn_pipe_to_dvc(
    pipe: Arc<OwnedFileHandle>,
    channel_id: u32,
    shared: Arc<SharedState>,
    close_event: Arc<OwnedEvent>,
) {
    let mut assembled = Vec::new();
    let mut expected_total: Option<usize> = None;
    let mut buf = vec![0u8; WTS_FRAGMENT_BYTES + 64];

    while let Ok(read) = overlapped_pipe_io(&pipe, shared.stop_event.0, close_event.0, |ov| {
        // SAFETY: buf stays alive through overlapped_pipe_io completion.
        unsafe { ReadFile(pipe.0, Some(&mut buf), None, Some(ov)) }
    }) {
        if read < 8 {
            break;
        }
        let pkt = &buf[..read];
        let total = protocol::read_u32_le(pkt, 0) as usize;
        let flags = protocol::read_u32_le(pkt, 4);
        let chunk = &pkt[8..];

        if (flags & CHANNEL_FLAG_FIRST) != 0 {
            assembled.clear();
            expected_total = Some(total);
        }
        if total > MAX_WEBAUTHN_MESSAGE_BYTES
            || assembled.len() + chunk.len() > MAX_WEBAUTHN_MESSAGE_BYTES
        {
            break;
        }
        assembled.extend_from_slice(chunk);

        if (flags & CHANNEL_FLAG_LAST) != 0 {
            let payload = if let Some(exp) = expected_total.take() {
                let len = exp.min(assembled.len());
                assembled[..len].to_vec()
            } else {
                std::mem::take(&mut assembled)
            };
            assembled.clear();
            shared.push_command(Command::SendDvcData {
                channel_id,
                payload,
            });
        }
    }

    shared.push_command(Command::CloseDvcChannel { channel_id });
}

#[cfg(test)]
mod webauthn_relay_tests {
    use super::*;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
        PIPE_WAIT,
    };

    #[test]
    fn overlapped_webauthn_relay_handles_full_duplex_raw_request_and_fragmented_reply() {
        let pipe_path = format!(
            r"\\.\pipe\AnyRemote.LoopbackRdp.WebAuthnTest.{}",
            std::process::id()
        );
        let wide: Vec<u16> = pipe_path.encode_utf16().chain(Some(0)).collect();
        // SAFETY: local test named pipe server mirroring passkey_bridge.rs.
        let server_raw = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                131_072,
                131_072,
                0,
                None,
            )
        };
        assert_ne!(server_raw, INVALID_HANDLE_VALUE);
        let server_pipe = OwnedFileHandle(server_raw);

        let expected_request = vec![0xA1, 0x67, b'c', b'o', b'm', b'm', b'a', b'n', b'd', 0x08];
        let expected_reply: Vec<u8> = (0..3500usize).map(|i| (i & 0xFF) as u8).collect();
        let req_clone = expected_request.clone();
        let reply_clone = expected_reply.clone();

        let server = thread::spawn(move || {
            let server_pipe = server_pipe;
            // SAFETY: blocking test server accepts one client, verifies raw CBOR
            // request (no 8-byte WTS prefix), then writes multi-fragment WTS reply.
            unsafe {
                let _ = ConnectNamedPipe(server_pipe.0, None);
                let mut buf = vec![0u8; 4096];
                let mut read = 0u32;
                ReadFile(server_pipe.0, Some(&mut buf), Some(&mut read), None).unwrap();
                assert_eq!(&buf[..read as usize], req_clone.as_slice());

                let total = (reply_clone.len() as u32).to_le_bytes();
                let chunks: Vec<&[u8]> = reply_clone.chunks(WTS_FRAGMENT_BYTES).collect();
                for (idx, chunk) in chunks.iter().enumerate() {
                    let mut flags = 0u32;
                    if idx == 0 {
                        flags |= CHANNEL_FLAG_FIRST;
                    }
                    if idx + 1 == chunks.len() {
                        flags |= CHANNEL_FLAG_LAST;
                    }
                    let mut pdu = Vec::with_capacity(8 + chunk.len());
                    pdu.extend_from_slice(&total);
                    pdu.extend_from_slice(&flags.to_le_bytes());
                    pdu.extend_from_slice(chunk);
                    let mut written = 0u32;
                    WriteFile(server_pipe.0, Some(&pdu), Some(&mut written), None).unwrap();
                    assert_eq!(written as usize, pdu.len());
                }
            }
        });

        let shared = SharedState::new().unwrap();
        let relay = open_webauthn_relay(&pipe_path, 7, Arc::clone(&shared)).unwrap();
        // Give the reader thread time to enter ReadFile first — previously this
        // deadlocked synchronous WriteFile forever!
        thread::sleep(Duration::from_millis(30));
        assert!(relay.enqueue_request(expected_request));

        // Wait for SendDvcData command with reassembled reply.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received = None;
        while Instant::now() < deadline {
            // SAFETY: bounded wait on owned manual-reset command event.
            let _ = unsafe { WaitForMultipleObjects(&[shared.cmd_event.0], false, 200) };
            // SAFETY: reset command event before draining queue.
            let _ = unsafe { ResetEvent(shared.cmd_event.0) };
            while let Some(cmd) = shared.queue.lock().unwrap().pop_front() {
                if let Command::SendDvcData {
                    channel_id,
                    payload,
                } = cmd
                {
                    assert_eq!(channel_id, 7);
                    received = Some(payload);
                    break;
                }
            }
            if received.is_some() {
                break;
            }
        }
        assert_eq!(received.as_deref(), Some(expected_reply.as_slice()));
        drop(relay);
        server.join().unwrap();
    }
}
