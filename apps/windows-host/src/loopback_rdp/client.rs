//! Event-driven Windows Session 0 headless loopback RDP session runner.

use crate::loopback_rdp::{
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
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        Networking::WinSock::{
            FD_CLOSE, FD_READ, SOCKET, WSACloseEvent, WSACreateEvent, WSAEVENT,
            WSAEnumNetworkEvents, WSAEventSelect, WSANETWORKEVENTS,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, ReadFile, WriteFile,
        },
        System::{
            Pipes::{PIPE_READMODE_MESSAGE, SetNamedPipeHandleState},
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
const MAX_WEBAUTHN_MESSAGE_BYTES: usize = 256 * 1024;
/// Steady-state `[MS-RDPEGFX]` ACK cadence (~30 fps cap during active motion,
/// 0 fps when idle) so `rdpcorets`/`RDPUDD`/`dwm.exe` never hit their unacked
/// frame stall threshold while keeping loopback RDP overhead minimal.
const GFX_PACED_ACK_DELAY: Duration = Duration::from_millis(33);
/// Immediate (0 ms) `[MS-RDPEGFX]` ACK window following connect,
/// `MS-RDPEDISP` layout changes, and `RDPGFX_RESET_GRAPHICS_PDU`.
const GFX_IMMEDIATE_WINDOW: Duration = Duration::from_secs(2);
const MAX_PENDING_GFX_ACKS: usize = 64;

/// Configuration for a loopback RDP connection from Session 0 to `127.0.0.1`.
pub(crate) struct LoopbackRdpConfig {
    pub(crate) port: u16,
    pub(crate) domain: String,
    pub(crate) user: String,
    pub(crate) password: ZeroizingSecret,
    pub(crate) initial_width: u16,
    pub(crate) initial_height: u16,
    pub(crate) initial_scale_percent: u32,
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

struct WebAuthnRelay {
    pipe: Arc<OwnedFileHandle>,
    pending_buf: Vec<u8>,
    expected_len: Option<usize>,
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
    match run_rdp_inner(cfg, &shared) {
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
    let info_pdu = protocol::build_client_info_pdu();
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
    let mut pending_gfx_acks: VecDeque<(u32, Instant)> = VecDeque::new();
    let mut total_gfx_frames_decoded: u32 = 0;
    let mut gfx_immediate_until = Instant::now() + GFX_IMMEDIATE_WINDOW;
    let mut audio_dvc_id: Option<u32> = None;
    let mut rdpsnd_dvc_sink = protocol::RdpSndSink::default();
    let mut pending_monitors: Option<Vec<DisplayMonitorSpec>> = None;
    let mut applied_monitors: Option<Vec<DisplayMonitorSpec>> = None;
    let mut webauthn_pipe_path: Option<String> = None;
    let mut webauthn_relays: HashMap<u32, WebAuthnRelay> = HashMap::new();
    let mut last_error_info: Option<u32> = None;
    let mut ready_signaled = false;
    let mut fontmap_at: Option<Instant> = None;
    let mut rdpsnd_sink = protocol::RdpSndSink::default();

    let flush_gfx_acks = |stream: &mut CredSspStream,
                          drdynvc_chan: Option<u16>,
                          gfx_dvc_id: Option<u32>,
                          pending: &mut VecDeque<(u32, Instant)>,
                          total_decoded: &mut u32,
                          force_all: bool,
                          now: Instant|
     -> Result<()> {
        let (Some(drdynvc), Some(gid)) = (drdynvc_chan, gfx_dvc_id) else {
            pending.clear();
            return Ok(());
        };
        while let Some(&(frame_id, due)) = pending.front() {
            if !force_all && now < due {
                break;
            }
            pending.pop_front();
            *total_decoded = total_decoded.wrapping_add(1);
            let ack = rdpgfx::build_rdpgfx_frame_ack(gid, frame_id, *total_decoded, 0);
            stream.write_all_encrypted(&protocol::encode_mcs_send_data(user_id, drdynvc, &ack))?;
        }
        Ok(())
    };

    loop {
        if is_event_set(shared.stop_event.0) {
            let _ = flush_gfx_acks(
                &mut stream,
                drdynvc_chan,
                gfx_dvc_id,
                &mut pending_gfx_acks,
                &mut total_gfx_frames_decoded,
                true,
                Instant::now(),
            );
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
                    let now = Instant::now();
                    gfx_immediate_until = now + GFX_IMMEDIATE_WINDOW;
                    flush_gfx_acks(
                        &mut stream,
                        drdynvc_chan,
                        gfx_dvc_id,
                        &mut pending_gfx_acks,
                        &mut total_gfx_frames_decoded,
                        true,
                        now,
                    )?;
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
                    if webauthn_relays.contains_key(&channel_id)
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
                        let mut accept = is_disp || is_gfx || is_audio_dvc;

                        if is_audio_dvc {
                            audio_dvc_id = Some(ch_id);
                            rdpsnd_dvc_sink = protocol::RdpSndSink::default();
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
                            pending_gfx_acks.clear();
                            total_gfx_frames_decoded = 0;
                            gfx_immediate_until = Instant::now() + GFX_IMMEDIATE_WINDOW;
                            // Advertise RDPGFX capabilities and keep the pipeline
                            // healthy via paced RDPGFX_FRAME_ACKNOWLEDGE_PDU replies.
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
                            let now = Instant::now();
                            if batch.reset_graphics {
                                gfx_immediate_until = now + GFX_IMMEDIATE_WINDOW;
                            }
                            let immediate = now <= gfx_immediate_until;
                            for frame_id in batch.end_frame_ids {
                                if pending_gfx_acks.len() >= MAX_PENDING_GFX_ACKS {
                                    pending_gfx_acks.pop_front();
                                }
                                let due = if immediate {
                                    now
                                } else {
                                    now + GFX_PACED_ACK_DELAY
                                };
                                pending_gfx_acks.push_back((frame_id, due));
                            }
                            flush_gfx_acks(
                                &mut stream,
                                drdynvc_chan,
                                gfx_dvc_id,
                                &mut pending_gfx_acks,
                                &mut total_gfx_frames_decoded,
                                immediate,
                                now,
                            )?;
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
                        } else if let Some(relay) = webauthn_relays.get_mut(&ch_id) {
                            if cmd == 0x02 {
                                relay.pending_buf.clear();
                                relay.expected_len = first_total_len;
                                relay.pending_buf.extend_from_slice(data);
                            } else if relay.expected_len.is_some() {
                                relay.pending_buf.extend_from_slice(data);
                            } else {
                                let _ = write_wts_fragments(&relay.pipe, data);
                                continue;
                            }

                            if let Some(expected) = relay.expected_len {
                                if expected > MAX_WEBAUTHN_MESSAGE_BYTES
                                    || relay.pending_buf.len() > MAX_WEBAUTHN_MESSAGE_BYTES
                                {
                                    webauthn_relays.remove(&ch_id);
                                } else if relay.pending_buf.len() >= expected {
                                    let msg = std::mem::take(&mut relay.pending_buf);
                                    relay.expected_len = None;
                                    let _ = write_wts_fragments(&relay.pipe, &msg[..expected]);
                                }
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
                                pending_gfx_acks.clear();
                            }
                            if audio_dvc_id == Some(ch_id) {
                                audio_dvc_id = None;
                                rdpsnd_dvc_sink = protocol::RdpSndSink::default();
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
            }
        }

        if !alive || (net_events.lNetworkEvents & (FD_CLOSE as i32)) != 0 {
            return Ok(classify_disconnect(last_error_info));
        }

        let now = Instant::now();
        flush_gfx_acks(
            &mut stream,
            drdynvc_chan,
            gfx_dvc_id,
            &mut pending_gfx_acks,
            &mut total_gfx_frames_decoded,
            now <= gfx_immediate_until,
            now,
        )?;

        let wait_ms = pending_gfx_acks.front().map_or(INFINITE, |&(_, due)| {
            due.saturating_duration_since(now)
                .as_millis()
                .clamp(1, u32::MAX as u128) as u32
        });

        // Pure event-driven wait (INFINITE when idle) until stop, command, socket, or paced ACK.
        let handles = [
            shared.stop_event.0,
            shared.cmd_event.0,
            sock_event.as_handle(),
        ];
        // SAFETY: waits on three owned valid event handles.
        let _ = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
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
    // SAFETY: opens run-scoped host passkey named pipe created by passkey_bridge.rs.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            Default::default(),
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .context("open WebAuthN passkey pipe")?;
    ensure!(
        handle != INVALID_HANDLE_VALUE,
        "invalid WebAuthN pipe handle"
    );

    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: sets message read mode on owned client pipe handle.
    unsafe { SetNamedPipeHandleState(handle, Some(&mode), None, None) }
        .context("set WebAuthN pipe message mode")?;

    let pipe = Arc::new(OwnedFileHandle(handle));
    let reader_pipe = Arc::clone(&pipe);
    thread::Builder::new()
        .name(format!("anyremote-rdp-webauthn-{channel_id}"))
        .spawn(move || pump_webauthn_pipe_to_dvc(reader_pipe, channel_id, shared))
        .context("spawn WebAuthN pipe reader thread")?;

    Ok(WebAuthnRelay {
        pipe,
        pending_buf: Vec::new(),
        expected_len: None,
    })
}

fn write_wts_fragments(pipe: &OwnedFileHandle, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_WEBAUTHN_MESSAGE_BYTES {
        return Err(io::Error::other("invalid WebAuthN payload size"));
    }
    let total_len = (bytes.len() as u32).to_le_bytes();
    let count = bytes.len().div_ceil(WTS_FRAGMENT_BYTES);
    for (idx, chunk) in bytes.chunks(WTS_FRAGMENT_BYTES).enumerate() {
        let mut flags = 0u32;
        if idx == 0 {
            flags |= CHANNEL_FLAG_FIRST;
        }
        if idx + 1 == count {
            flags |= CHANNEL_FLAG_LAST;
        }
        let mut pdu = Vec::with_capacity(8 + chunk.len());
        pdu.extend_from_slice(&total_len);
        pdu.extend_from_slice(&flags.to_le_bytes());
        pdu.extend_from_slice(chunk);

        let mut written = 0u32;
        // SAFETY: writes one complete message-mode fragment to owned pipe handle.
        unsafe { WriteFile(pipe.0, Some(&pdu), Some(&mut written), None) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    Ok(())
}

fn pump_webauthn_pipe_to_dvc(
    pipe: Arc<OwnedFileHandle>,
    channel_id: u32,
    shared: Arc<SharedState>,
) {
    let mut assembled = Vec::new();
    let mut expected_total: Option<usize> = None;
    let mut buf = vec![0u8; WTS_FRAGMENT_BYTES + 64];

    loop {
        let mut read = 0u32;
        // SAFETY: reads one message-mode WTS fragment from owned pipe handle.
        let ok = unsafe { ReadFile(pipe.0, Some(&mut buf), Some(&mut read), None) }.is_ok();
        if !ok || (read as usize) < 8 {
            break;
        }
        let pkt = &buf[..read as usize];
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
