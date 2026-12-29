//! Automated realistic-network end-to-end video & audio quality benchmark.
//!
//! Runs REAL production components over a deterministic `UdpNetEm` proxy:
//! - Hardware RTX NVENC (`anyremote-windows-video::Encoder`) H.264 & HEVC
//! - Host `AdaptiveRateController`, bitrate tables, and in-flight pipelining
//! - Real `anyremote-session` QUIC (`ARV2` persistent bidi stream or `ARV1` uni streams)
//! - Real D3D11/DXVA decoder (`anyremote-windows-video::Decoder`) + BT.709 `ColorConverter`
//! - Concurrent 100 Hz Opus audio (`AppEncoder` -> `AudioSender` -> `MediaReceiver` ->
//!   `AudioReorder` -> `AppDecoder` -> `SoftwareSink` headless WASAPI pacer)

#[cfg(not(windows))]
fn main() {
    eprintln!("anyremote-media-bench requires Windows D3D11/MF/WASAPI crates");
}

#[cfg(windows)]
mod metrics;
#[cfg(windows)]
mod netem;
#[cfg(windows)]
mod workload;

#[cfg(windows)]
use anyhow::{Context, Result};
#[cfg(windows)]
use anyremote_session::{
    Identity, Server,
    audio::AudioProfile,
    media::{VideoCodec as WireCodec, VideoFrame, VideoHeader, ViewMapping},
};
#[cfg(windows)]
use anyremote_windows_audio_render::{AppDecoder, AppEncoder, AudioReorder, SoftwareSink};
#[cfg(windows)]
use anyremote_windows_graphics::{ColorConverter, Device, DevicePolicy, Image, PixelFormat};
#[cfg(windows)]
use anyremote_windows_host::media_policy::{
    AckMatch, AdaptiveRateController, FRAME_DURATION_100NS, FRAME_RATE, GOP_FRAMES,
    PendingVideoQueue, VideoTier, bitrate_for_size_codec_scaled, in_flight_limit,
    video_frame_timeout,
};
#[cfg(windows)]
use anyremote_windows_video::{
    AlphaMode, Cancellation, Decoder, DecoderBackend, DecoderOptions, EncodedFrame, Encoder,
    EncoderBackend, EncoderOptions, FrameTiming, StreamDescription, VideoCodec, Wait,
    probe_d3d11_decoder, probe_hardware_encoder,
};
#[cfg(windows)]
use metrics::{
    AudioRunReport, TerminalQualityReport, VideoRunReport, analyze_rendered_audio, percentile_f64,
    psnr_bgra,
};
#[cfg(windows)]
use netem::{NetEmSnapshot, NetworkProfile, UdpNetEm};
#[cfg(windows)]
use serde::Serialize;
#[cfg(windows)]
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(windows)]
use tokio::{sync::mpsc, task::JoinSet};
#[cfg(windows)]
use workload::{
    MotionVideoGenerator, PhotoMasonryScrollGenerator, TerminalScene, audio_tone_packet,
};

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransportMode {
    Arv2,
    Arv1,
}

#[cfg(windows)]
impl TransportMode {
    fn label(self) -> &'static str {
        match self {
            Self::Arv2 => "ARV2",
            Self::Arv1 => "ARV1",
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioTransport {
    Datagram,
    ReliableStream,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkloadKind {
    Motion,
    PhotoScroll,
    IdleScrollBurst,
}

#[cfg(windows)]
impl WorkloadKind {
    fn label(self) -> &'static str {
        match self {
            Self::Motion => "motion",
            Self::PhotoScroll => "photo-scroll",
            Self::IdleScrollBurst => "idle-scroll-burst",
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Serialize)]
struct FullSuiteReport {
    terminal: Vec<TerminalQualityReport>,
    av_runs: Vec<AvProfileResult>,
}

#[cfg(windows)]
#[derive(Clone, Serialize)]
struct AvProfileResult {
    workload: String,
    profile: String,
    video: VideoRunReport,
    audio: AudioRunReport,
    netem: NetEmSnapshot,
}

#[cfg(windows)]
struct Cli {
    profiles: Vec<NetworkProfile>,
    codecs: Vec<VideoCodec>,
    workloads: Vec<WorkloadKind>,
    transport: TransportMode,
    audio_transport: AudioTransport,
    size: [u32; 2],
    seconds: u64,
    skip_terminal: bool,
    json_out: Option<PathBuf>,
    check_gates: bool,
}

#[cfg(windows)]
fn parse_cli() -> Result<Cli> {
    let mut args = std::env::args().skip(1);
    let mut profile_arg = "all".to_owned();
    let mut codec_arg = "both".to_owned();
    let mut workload_arg = "all".to_owned();
    let mut transport = TransportMode::Arv2;
    let mut audio_transport = AudioTransport::Datagram;
    let mut size = [2880u32, 1824u32];
    let mut seconds = 6u64;
    let mut skip_terminal = false;
    let mut json_out = None;
    let mut check_gates = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--profile" => profile_arg = args.next().context("--profile requires a value")?,
            "--codec" => codec_arg = args.next().context("--codec requires a value")?,
            "--workload" => workload_arg = args.next().context("--workload requires a value")?,
            "--transport" => {
                let v = args.next().context("--transport requires a value")?;
                transport = match v.to_ascii_lowercase().as_str() {
                    "arv2" => TransportMode::Arv2,
                    "arv1" => TransportMode::Arv1,
                    _ => anyhow::bail!("unknown --transport {v} (expected arv2|arv1)"),
                };
            }
            "--audio-mode" => {
                let v = args.next().context("--audio-mode requires a value")?;
                audio_transport = match v.to_ascii_lowercase().as_str() {
                    "datagram" => AudioTransport::Datagram,
                    "reliable" => AudioTransport::ReliableStream,
                    _ => anyhow::bail!("unknown --audio-mode {v} (expected datagram|reliable)"),
                };
            }
            "--size" => {
                let v = args.next().context("--size requires WxH")?;
                let (w, h) = v
                    .split_once('x')
                    .context("--size must be formatted like 2880x1824")?;
                size = [w.parse()?, h.parse()?];
            }
            "--seconds" => {
                seconds = args.next().context("--seconds requires integer")?.parse()?;
            }
            "--skip-terminal" => skip_terminal = true,
            "--json" => {
                json_out = Some(PathBuf::from(args.next().context("--json requires path")?))
            }
            "--check-gates" => check_gates = true,
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }

    let profiles = if profile_arg == "all" {
        NetworkProfile::all()
    } else {
        profile_arg
            .split(',')
            .map(|name| {
                NetworkProfile::by_name(name.trim())
                    .with_context(|| format!("unknown profile: {name}"))
            })
            .collect::<Result<Vec<_>>>()?
    };

    let codecs = match codec_arg.to_ascii_lowercase().as_str() {
        "hevc" => vec![VideoCodec::Hevc],
        "h264" => vec![VideoCodec::H264],
        "both" => vec![VideoCodec::Hevc, VideoCodec::H264],
        other => anyhow::bail!("unknown --codec {other} (expected hevc|h264|both)"),
    };

    let workloads = if workload_arg.eq_ignore_ascii_case("all") {
        vec![
            WorkloadKind::Motion,
            WorkloadKind::PhotoScroll,
            WorkloadKind::IdleScrollBurst,
        ]
    } else {
        workload_arg
            .split(',')
            .map(|name| match name.trim().to_ascii_lowercase().as_str() {
                "motion" => Ok(WorkloadKind::Motion),
                "photo-scroll" | "photo" => Ok(WorkloadKind::PhotoScroll),
                "idle-scroll-burst" | "idle-burst" => Ok(WorkloadKind::IdleScrollBurst),
                other => anyhow::bail!(
                    "unknown --workload {other} (expected motion|photo-scroll|idle-scroll-burst|all)"
                ),
            })
            .collect::<Result<Vec<_>>>()?
    };

    Ok(Cli {
        profiles,
        codecs,
        workloads,
        transport,
        audio_transport,
        size,
        seconds: seconds.max(2),
        skip_terminal,
        json_out,
        check_gates,
    })
}

#[cfg(windows)]
fn to_wire_codec(codec: VideoCodec) -> WireCodec {
    match codec {
        VideoCodec::H264 => WireCodec::H264,
        VideoCodec::Hevc => WireCodec::Hevc,
    }
}

#[cfg(windows)]
fn from_wire_codec(codec: WireCodec) -> VideoCodec {
    match codec {
        WireCodec::H264 => VideoCodec::H264,
        WireCodec::Hevc => VideoCodec::Hevc,
    }
}

#[cfg(windows)]
fn make_mapping(size: [u32; 2]) -> ViewMapping {
    ViewMapping::Desktop {
        display_id: 1,
        revision: 1,
        bounds: [0, 0, size[0] as i32, size[1] as i32],
        dpi: 192,
    }
}

#[cfg(windows)]
fn make_identities() -> Result<(Identity, Identity)> {
    let dir = std::env::temp_dir().join(format!("anyremote-media-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    anyremote_session::generate_identity_pair(&dir)?;
    let server = Identity::load(&dir.join("server.json"))?;
    let client = Identity::load(&dir.join("client.json"))?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok((server, client))
}

#[cfg(windows)]
fn build_encoder(
    device: &Arc<Device>,
    codec: VideoCodec,
    size: [u32; 2],
    tier: VideoTier,
    scale_pct: u8,
    generation: u64,
) -> Result<Encoder> {
    let (bitrate, peak) = bitrate_for_size_codec_scaled(size, tier, codec, scale_pct);
    Ok(Encoder::new(
        device.clone(),
        StreamDescription {
            stream_id: 1,
            generation,
            size,
        },
        EncoderOptions {
            backend: EncoderBackend::Hardware,
            codec,
            bitrate,
            peak_bitrate: Some(peak),
            frame_rate: FRAME_RATE,
            gop_frames: GOP_FRAMES,
            alpha: AlphaMode::Opaque,
            ..Default::default()
        },
    )?)
}

/// Phase 1: High-DPI Terminal Sharpness, Background->Active IDR Promotion,
/// Non-32-aligned Popup Resize (`2890x1830`), and 60 FPS Scroll Visual Fidelity.
#[cfg(windows)]
fn run_terminal_quality_test(
    device: &Arc<Device>,
    codec: VideoCodec,
    size: [u32; 2],
) -> Result<TerminalQualityReport> {
    let scene = TerminalScene::new(size);
    let converter = ColorConverter::new(device.clone())?;
    let cancel = Cancellation::new()?;
    let wait = || Wait {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: &cancel,
    };

    // Start in Background tier (matching real newly-attached Terminal window!).
    let mut enc = build_encoder(device, codec, size, VideoTier::Background, 100, 1)?;
    let mut dec = Decoder::new(
        device.clone(),
        DecoderOptions {
            backend: DecoderBackend::D3d11,
            codec,
            ..Default::default()
        },
    )?;

    let mut ts = 0i64;
    let take_ts = |ts: &mut i64| {
        let cur = *ts;
        *ts += FRAME_DURATION_100NS;
        FrameTiming {
            timestamp_100ns: cur,
            duration_100ns: FRAME_DURATION_100NS,
        }
    };

    // 0. Measure uncompressed NV12 4:2:0 roundtrip ceiling PSNR on the exact ROIs.
    let bg_ref = scene.render(0, 0);
    let bg_img = device.upload(PixelFormat::Bgra8, size, &bg_ref, size[0] * 4)?;
    let coded = StreamDescription {
        stream_id: 1,
        generation: 1,
        size,
    }
    .coded_size()?;
    let nv12_ceil_img = converter.to_nv12(&bg_img, coded)?;
    let nv12_ceil_bgra = converter
        .to_bgra(&nv12_ceil_img)?
        .crop([0, 0], size)?
        .readback()?;
    let ceil_static = psnr_bgra(&bg_ref, &nv12_ceil_bgra, size, Some(scene.upper_static_roi));
    let ceil_blue = psnr_bgra(&bg_ref, &nv12_ceil_bgra, size, Some(scene.blue_link_roi));
    println!(
        "  [NV12 4:2:0 uncompressed ceiling for {codec:?}] static={ceil_static:.1}dB blue_link={ceil_blue:.1}dB"
    );

    // 1. Initial Background IDR + 5 background animation frames.
    let pkt = enc.encode(&bg_img, take_ts(&mut ts), wait())?;
    let dec_nv12 = dec.decode_native(&pkt, wait())?;
    let bg_decoded = converter
        .to_bgra(dec_nv12.image())?
        .crop([0, 0], size)?
        .readback()?;
    let background_static_psnr_db =
        psnr_bgra(&bg_ref, &bg_decoded, size, Some(scene.upper_static_roi));

    // 2. Promote Background -> Active: mirror `MediaStream::set_video_tier(Active)` +
    //    `encoder_worker`'s `major_idr_upgrade` clean reconfigure + 120 ms idle settle
    //    (`set_max_qp(Some(20))`) so static high-DPI text snaps near the NV12 ceiling.
    let (active_mean, active_peak) =
        bitrate_for_size_codec_scaled(size, VideoTier::Active, codec, 100);
    enc.reconfigure(
        StreamDescription {
            stream_id: 1,
            generation: 2,
            size,
        },
        EncoderOptions {
            backend: EncoderBackend::Hardware,
            codec,
            bitrate: active_mean,
            peak_bitrate: Some(active_peak),
            frame_rate: FRAME_RATE,
            gop_frames: GOP_FRAMES,
            alpha: AlphaMode::Opaque,
            ..Default::default()
        },
    )?;
    ts = 0;

    let promoted_ref = scene.render(6, 0);
    let promoted_img = device.upload(PixelFormat::Bgra8, size, &promoted_ref, size[0] * 4)?;
    let pkt = enc.encode(&promoted_img, take_ts(&mut ts), wait())?;
    let active_idr_bytes = pkt.data().len();
    let _ = dec.decode_native(&pkt, wait())?;
    // Simulate the real 120 ms idle pause VBV drain + static settle pass (`MaxQP = 20`).
    ts += 1_200_000;
    let _ = enc.set_max_qp(Some(20));
    let settle_pkt = enc.encode(&promoted_img, take_ts(&mut ts), wait())?;
    let _ = enc.set_max_qp(None);
    let dec_nv12 = dec.decode_native(&settle_pkt, wait())?;
    let promoted_decoded = converter
        .to_bgra(dec_nv12.image())?
        .crop([0, 0], size)?
        .readback()?;
    let promoted_static_psnr_db = psnr_bgra(
        &promoted_ref,
        &promoted_decoded,
        size,
        Some(scene.upper_static_roi),
    );
    let promoted_blue_link_psnr_db = psnr_bgra(
        &promoted_ref,
        &promoted_decoded,
        size,
        Some(scene.blue_link_roi),
    );

    // 3. Popup resize to non-32-aligned dimensions (exact trigger of the old HEVC crash!).
    let popup_size = [size[0] + 10, size[1] + 6];
    let popup_scene = TerminalScene::new(popup_size);
    let popup_ref = popup_scene.render(10, 0);
    let popup_img = device.upload(
        PixelFormat::Bgra8,
        popup_size,
        &popup_ref,
        popup_size[0] * 4,
    )?;
    let (p_mean, p_peak) = bitrate_for_size_codec_scaled(popup_size, VideoTier::Active, codec, 100);
    enc.reconfigure(
        StreamDescription {
            stream_id: 1,
            generation: 11,
            size: popup_size,
        },
        EncoderOptions {
            backend: EncoderBackend::Hardware,
            codec,
            bitrate: p_mean,
            peak_bitrate: Some(p_peak),
            frame_rate: FRAME_RATE,
            gop_frames: GOP_FRAMES,
            alpha: AlphaMode::Opaque,
            ..Default::default()
        },
    )?;
    ts = 0;
    let mut codec_fallbacks = 0u64;
    let resize_popup_succeeded = match enc
        .encode(&popup_img, take_ts(&mut ts), wait())
        .and_then(|p| dec.decode_native(&p, wait()))
    {
        Ok(d) => d.description().size == popup_size,
        Err(_) => {
            codec_fallbacks += 1;
            false
        }
    };

    // 4. Return to base size and scroll 30 frames of crisp terminal text at Active bitrate.
    enc.reconfigure(
        StreamDescription {
            stream_id: 1,
            generation: 12,
            size,
        },
        EncoderOptions {
            backend: EncoderBackend::Hardware,
            codec,
            bitrate: active_mean,
            peak_bitrate: Some(active_peak),
            frame_rate: FRAME_RATE,
            gop_frames: GOP_FRAMES,
            alpha: AlphaMode::Opaque,
            ..Default::default()
        },
    )?;
    ts = 0;
    let mut scroll_psnrs = Vec::new();
    for i in 0..30u32 {
        let scroll_ref = scene.render(20 + i, i * 12);
        let scroll_img = device.upload(PixelFormat::Bgra8, size, &scroll_ref, size[0] * 4)?;
        let pkt = enc.encode(&scroll_img, take_ts(&mut ts), wait())?;
        let d = dec.decode_native(&pkt, wait())?;
        if i == 0 || i % 5 == 4 {
            let dec_bgra = converter
                .to_bgra(d.image())?
                .crop([0, 0], size)?
                .readback()?;
            scroll_psnrs.push(psnr_bgra(&scroll_ref, &dec_bgra, size, None));
        }
    }
    let scroll_min_psnr_db = scroll_psnrs.iter().copied().fold(f64::INFINITY, f64::min);
    let scroll_mean_psnr_db = scroll_psnrs.iter().sum::<f64>() / scroll_psnrs.len().max(1) as f64;

    Ok(TerminalQualityReport {
        profile: "local-gpu".to_owned(),
        codec: format!("{codec:?}"),
        background_static_psnr_db,
        promoted_static_psnr_db,
        promoted_blue_link_psnr_db,
        resize_popup_succeeded,
        scroll_min_psnr_db,
        scroll_mean_psnr_db,
        active_idr_bytes,
        codec_fallbacks,
    })
}

/// Pre-uploaded VRAM frame ring for exact 60.0 FPS zero-CPU-jitter video generation.
#[cfg(windows)]
struct PrebakedVideo {
    kind: WorkloadKind,
    size: [u32; 2],
    /// Distinct pre-rendered GPU textures cycled smoothly at 60 FPS.
    gpu_frames: Vec<Image>,
    /// Keep CPU reference copies for a deterministic subset of frames to compute exact PSNR.
    cpu_refs: HashMap<usize, Vec<u8>>,
}

#[cfg(windows)]
impl PrebakedVideo {
    fn build(device: &Arc<Device>, size: [u32; 2], kind: WorkloadKind) -> Result<Self> {
        let mut gpu_frames = Vec::with_capacity(64);
        let mut cpu_refs = HashMap::new();
        match kind {
            WorkloadKind::Motion => {
                let generator = MotionVideoGenerator::new(size);
                // 4 visual scenes (15 motion frames each) -> scene cuts every 120 real frames (2 s)
                // while every single 60 fps frame moves continuously without repeating adjacent frames.
                for scene in 0..4u32 {
                    for step in 0..15u32 {
                        let frame_idx = scene * 120 + step * 4;
                        let bgra = generator.render(frame_idx);
                        let img = device.upload(PixelFormat::Bgra8, size, &bgra, size[0] * 4)?;
                        let slot = gpu_frames.len();
                        if step == 0 || step == 7 {
                            cpu_refs.insert(slot, bgra);
                        }
                        gpu_frames.push(img);
                    }
                }
            }
            WorkloadKind::PhotoScroll => {
                let generator = PhotoMasonryScrollGenerator::new(size);
                // 64 sequential scroll positions (64 px/frame = 3840 px/s continuous touchpad flick
                // over a 4096 px tall 5-column photographic masonry feed).
                for step in 0..64u32 {
                    let bgra = generator.render(step * 64);
                    let img = device.upload(PixelFormat::Bgra8, size, &bgra, size[0] * 4)?;
                    let slot = gpu_frames.len();
                    if step % 16 == 0 {
                        cpu_refs.insert(slot, bgra);
                    }
                    gpu_frames.push(img);
                }
            }
            WorkloadKind::IdleScrollBurst => {
                let generator = PhotoMasonryScrollGenerator::new(size);
                // Slots 0..2: static photo feed with blinking search caret (10 FPS idle).
                for blink_on in [false, true] {
                    let bgra = generator.render_idle_cursor(0, blink_on);
                    let img = device.upload(PixelFormat::Bgra8, size, &bgra, size[0] * 4)?;
                    let slot = gpu_frames.len();
                    if !blink_on {
                        cpu_refs.insert(slot, bgra);
                    }
                    gpu_frames.push(img);
                }
                // Slots 2..66: 64 sequential high-detail 60 FPS photo scroll frames.
                for step in 0..64u32 {
                    let bgra = generator.render(step * 64);
                    let img = device.upload(PixelFormat::Bgra8, size, &bgra, size[0] * 4)?;
                    let slot = gpu_frames.len();
                    if step % 16 == 0 {
                        cpu_refs.insert(slot, bgra);
                    }
                    gpu_frames.push(img);
                }
            }
        }
        Ok(Self {
            kind,
            size,
            gpu_frames,
            cpu_refs,
        })
    }

    fn slot_for_frame(&self, frame_idx: u64, idle_ticks: u64) -> usize {
        match self.kind {
            WorkloadKind::Motion => {
                let scene = ((frame_idx / 120) % 4) as usize;
                let step = (frame_idx % 15) as usize;
                scene * 15 + step
            }
            WorkloadKind::PhotoScroll => (frame_idx as usize) % self.gpu_frames.len(),
            WorkloadKind::IdleScrollBurst => {
                if frame_idx < idle_ticks {
                    ((frame_idx / 6) % 2) as usize
                } else {
                    2 + ((frame_idx - idle_ticks) as usize % 64)
                }
            }
        }
    }
}

/// Compute production host ARV2 per-frame deadline using the shared
/// `anyremote_windows_host::media_policy::video_frame_timeout` helper.
#[cfg(windows)]
fn arv2_frame_deadline(rtt_ms: u64, is_keyframe: bool, now: Instant) -> Instant {
    now + video_frame_timeout(rtt_ms, is_keyframe)
}

/// Phase 2: Full Concurrent 60 FPS Video + 100 Hz Opus Audio over REAL QUIC + UdpNetEm.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
async fn run_concurrent_av(
    device: &Arc<Device>,
    video_pool: &Arc<PrebakedVideo>,
    server_id: &Identity,
    client_id: &Identity,
    profile: NetworkProfile,
    codec: VideoCodec,
    transport: TransportMode,
    audio_transport: AudioTransport,
    seconds: u64,
) -> Result<AvProfileResult> {
    let bind_addr: SocketAddr = "127.0.0.1:0".parse()?;
    let server = Server::bind(bind_addr, server_id)?;
    let server_addr = server.local_addr()?;
    let netem = UdpNetEm::start(server_addr, profile, 0x2026_1226).await?;
    let proxy_addr = netem.client_addr();

    let (server_link, client_link) = tokio::try_join!(
        server.accept(),
        anyremote_session::connect(proxy_addr, client_id)
    )?;

    let total_video_frames = seconds * 60;
    let idle_ticks = if video_pool.kind == WorkloadKind::IdleScrollBurst {
        (total_video_frames * 2 / 5)
            .max(120)
            .min(total_video_frames.saturating_sub(60))
    } else {
        0
    };
    let stop_flag = Arc::new(AtomicBool::new(false));
    let audio_tx_stop = Arc::new(AtomicBool::new(false));
    // During `idle-scroll-burst`'s idle phase, keep audio quiet (matching real
    // idle browsing in `run-1798316478412` where `a_tx` is constant) so 802.11
    // power-save can engage; start concurrent 100 Hz audio once scrolling begins.
    let audio_active = Arc::new(AtomicBool::new(idle_ticks == 0));
    #[derive(Clone, Copy)]
    struct CaptureInfo {
        captured_at: Instant,
        slot: usize,
        is_active: bool,
    }
    let capture_times: Arc<Mutex<HashMap<u64, CaptureInfo>>> = Arc::new(Mutex::new(HashMap::new()));

    // ---- Client-side Audio Receiver + Production AudioReorder + AppDecoder + SoftwareSink ----
    let audio_rx_seqs = Arc::new(Mutex::new(std::collections::HashSet::<u64>::new()));
    let audio_decoder_state = Arc::new(Mutex::new((
        AudioReorder::for_profile(AudioProfile::Opus10),
        AppDecoder::new(1, 1, AudioProfile::Opus10)?,
        SoftwareSink::new(),
    )));

    // Spawn 10 ms exact-clock headless WASAPI render loop.
    let render_state = Arc::clone(&audio_decoder_state);
    let render_stop = Arc::clone(&stop_flag);
    let render_audio_active = Arc::clone(&audio_active);
    let audio_render_task = tokio::spawn(async move {
        let mut speaker_pcm: Vec<i16> = Vec::with_capacity(seconds as usize * 48_000 * 2);
        let mut buf_samples: Vec<u32> = Vec::with_capacity(seconds as usize * 100 + 64);
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        while !render_stop.load(Ordering::Acquire) {
            ticker.tick().await;
            if !render_audio_active.load(Ordering::Acquire) {
                continue;
            }
            let now = Instant::now();
            let mut guard = render_state.lock().unwrap();
            let tick = guard.2.render_tick(now, 480, &mut speaker_pcm);
            if guard.2.rendered_frames() > 0 {
                buf_samples.push(tick.buffered_ms);
            }
        }
        (speaker_pcm, buf_samples)
    });

    // ---- Client-side Video Decoder MTA Worker (REAL D3D11/DXVA + BT.709 ColorConverter) ----
    let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<(VideoFrame, Instant)>(16);
    let dec_device = device.clone();
    let dec_pool = Arc::clone(video_pool);
    let dec_capture_times = Arc::clone(&capture_times);
    let dec_handle = std::thread::Builder::new()
        .name("bench-video-decoder".into())
        .spawn(move || -> Result<ClientVideoMetrics> {
            let mut decoder = Decoder::new(
                dec_device.clone(),
                DecoderOptions {
                    backend: DecoderBackend::D3d11,
                    codec,
                    ..Default::default()
                },
            )?;
            let converter = ColorConverter::new(dec_device.clone())?;
            let cancel = Cancellation::new()?;
            let mut e2e_ms = Vec::new();
            let mut dec_ms = Vec::new();
            let mut gap_ms = Vec::new();
            let mut psnrs = Vec::new();
            let mut last_present: Option<Instant> = None;
            let mut delivered = 0u64;
            let mut codec_fallbacks = 0u64;

            while let Ok((frame, _arrived)) = dec_rx.recv() {
                let header = frame.header;
                let packet = EncodedFrame::from_parts_with_codec(
                    StreamDescription {
                        stream_id: header.stream_id,
                        generation: header.generation,
                        size: header.size,
                    },
                    from_wire_codec(header.codec),
                    header.sequence,
                    FrameTiming {
                        timestamp_100ns: header.timestamp_100ns,
                        duration_100ns: header.duration_100ns,
                    },
                    header.frame_rate,
                    frame.h264,
                    anyremote_windows_video::AlphaPlane::Opaque,
                )?;
                let wait = Wait {
                    deadline: Instant::now() + Duration::from_secs(2),
                    cancellation: &cancel,
                };
                let dec_start = Instant::now();
                match decoder.decode_native(&packet, wait) {
                    Ok(decoded) => {
                        let presented_at = Instant::now();
                        let this_dec_ms = presented_at
                            .saturating_duration_since(dec_start)
                            .as_secs_f64()
                            * 1000.0;
                        let cap_info = dec_capture_times.lock().unwrap().remove(&header.mapping_id);
                        if let Some(info) = cap_info
                            && info.is_active
                        {
                            delivered += 1;
                            dec_ms.push(this_dec_ms);
                            if let Some(prev) = last_present {
                                gap_ms
                                    .push(presented_at.duration_since(prev).as_secs_f64() * 1000.0);
                            }
                            last_present = Some(presented_at);
                            e2e_ms.push(
                                presented_at
                                    .saturating_duration_since(info.captured_at)
                                    .as_secs_f64()
                                    * 1000.0,
                            );
                            if (delivered == 1 || delivered.is_multiple_of(20) || header.keyframe)
                                && let Some(ref_bgra) = dec_pool.cpu_refs.get(&info.slot)
                            {
                                let bgra = converter
                                    .to_bgra(decoded.image())?
                                    .crop([0, 0], dec_pool.size)?
                                    .readback()?;
                                psnrs.push(psnr_bgra(ref_bgra, &bgra, dec_pool.size, None));
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("  [bench decode err att=1 seq={}] {err:#}", header.sequence);
                        decoder.reset();
                        codec_fallbacks += 1;
                    }
                }
            }
            Ok(ClientVideoMetrics {
                delivered,
                codec_fallbacks,
                e2e_ms,
                dec_ms,
                gap_ms,
                psnrs,
            })
        })?;

    // ---- Client-side Network Receivers (ARV2 bidi video + ARV1 uni video + Audio datagrams/streams) ----
    let client_conn = client_link.connection.clone();
    let mut media_rx = client_link.media_receiver();
    let media_dec_tx = dec_tx.clone();
    let media_audio_state = Arc::clone(&audio_decoder_state);
    let media_audio_rx_seqs = Arc::clone(&audio_rx_seqs);
    let client_media_task = tokio::spawn(async move {
        loop {
            match media_rx.recv_packet().await {
                Ok(anyremote_session::MediaPacket::Audio(pkt)) => {
                    media_audio_rx_seqs
                        .lock()
                        .unwrap()
                        .insert(pkt.header().sequence);
                    let mut guard = media_audio_state.lock().unwrap();
                    let (reorder, decoder, sink) = &mut *guard;
                    for ordered in reorder.push(pkt) {
                        if let Ok(Some(pcm)) = decoder.decode(ordered) {
                            let _ = sink.push(&pcm);
                        }
                    }
                }
                Ok(anyremote_session::MediaPacket::Video(frame)) => {
                    let _ = media_dec_tx.send((frame, Instant::now()));
                }
                Ok(anyremote_session::MediaPacket::DragFeedback(_)) => {}
                Err(_) => break,
            }
        }
    });

    let bidi_dec_tx = dec_tx.clone();
    let client_bidi_task = tokio::spawn(async move {
        let mut streams = JoinSet::new();
        loop {
            match anyremote_session::uac::ServerStream::accept(&client_conn).await {
                Ok(anyremote_session::uac::ServerStream::Video(mut rx)) => {
                    let tx = bidi_dec_tx.clone();
                    streams.spawn(async move {
                        while let Ok(Some(frame)) = rx.recv_frame(Duration::from_secs(10)).await {
                            let mapping_id = frame.header.mapping_id;
                            let _ = tx.send((frame, Instant::now()));
                            if rx.ack_frame(mapping_id).await.is_err() {
                                break;
                            }
                        }
                    });
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        while streams.join_next().await.is_some() {}
    });

    // ---- Server-side Audio Sender (100 Hz Opus 10 ms packets concurrent with video) ----
    let mut audio_sender = server_link.audio_sender();
    let audio_tx_packets = Arc::new(AtomicU64::new(0));
    let audio_tx_counter = Arc::clone(&audio_tx_packets);
    let audio_tx_stop_worker = Arc::clone(&audio_tx_stop);
    let audio_tx_active = Arc::clone(&audio_active);
    let server_audio_task = tokio::spawn(async move {
        let mut encoder = AppEncoder::new(1, 1, AudioProfile::Opus10)?;
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        let mut sample_pos = 0u64;
        let mut reliable_in_flight = JoinSet::new();

        while !audio_tx_stop_worker.load(Ordering::Relaxed) {
            ticker.tick().await;
            if audio_tx_stop_worker.load(Ordering::Relaxed) {
                break;
            }
            if !audio_tx_active.load(Ordering::Acquire) {
                continue;
            }
            while reliable_in_flight.try_join_next().is_some() {}
            let raw = audio_tone_packet(sample_pos, 480);
            sample_pos += 480;
            let encoded = encoder.encode(&raw, Instant::now())?;
            for (captured_at, packet) in encoded {
                audio_tx_counter.fetch_add(1, Ordering::Relaxed);
                let expires = captured_at + Duration::from_millis(300);
                match audio_transport {
                    AudioTransport::Datagram => {
                        if let Ok(false) = audio_sender.try_send_datagram(&packet)
                            && let Ok(ack) = audio_sender.start_app(&packet, expires).await
                        {
                            reliable_in_flight.spawn(async move {
                                let _ = ack.await;
                            });
                        }
                    }
                    AudioTransport::ReliableStream => {
                        if let Ok(ack) = audio_sender.start_app(&packet, expires).await {
                            reliable_in_flight.spawn(async move {
                                let _ = ack.await;
                            });
                        }
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    // ---- Server-side Video Producer + AdaptiveRateController + Real NVENC + ARV2/ARV1 ----
    let server_conn = server_link.connection.clone();
    let mut media_sender = server_link.media_sender();
    let enc_device = device.clone();
    let enc_pool = Arc::clone(video_pool);
    let enc_capture_times = Arc::clone(&capture_times);

    // Channel between real 60 FPS encoder worker thread and async QUIC sender.
    let (enc_cmd_tx, enc_cmd_rx) = std::sync::mpsc::sync_channel::<EncodeReq>(2);
    let (enc_out_tx, mut enc_out_rx) = mpsc::channel::<(VideoFrame, bool)>(8);
    let enc_durations_ms: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let enc_durations_worker = Arc::clone(&enc_durations_ms);
    let enc_thread = std::thread::Builder::new()
        .name("bench-video-encoder".into())
        .spawn(move || -> Result<()> {
            let mut encoder =
                build_encoder(&enc_device, codec, enc_pool.size, VideoTier::Active, 100, 1)?;
            let mut cur_bitrate =
                bitrate_for_size_codec_scaled(enc_pool.size, VideoTier::Active, codec, 100);
            let cancel = Cancellation::new()?;
            let mut ts = 0i64;
            let mut mapping_id = 0u64;

            while let Ok(req) = enc_cmd_rx.recv() {
                let target_br = bitrate_for_size_codec_scaled(
                    enc_pool.size,
                    VideoTier::Active,
                    codec,
                    req.scale_pct,
                );
                if target_br != cur_bitrate {
                    let _ = encoder.set_bitrate(target_br.0, Some(target_br.1));
                    cur_bitrate = target_br;
                }
                if req.force_idr {
                    encoder.request_keyframe();
                }
                let wait = Wait {
                    deadline: Instant::now() + Duration::from_secs(2),
                    cancellation: &cancel,
                };
                let image = &enc_pool.gpu_frames[req.slot];
                let enc_start = Instant::now();
                let pkt = encoder.encode(
                    image,
                    FrameTiming {
                        timestamp_100ns: ts,
                        duration_100ns: FRAME_DURATION_100NS,
                    },
                    wait,
                )?;
                if req.is_active {
                    enc_durations_worker
                        .lock()
                        .unwrap()
                        .push(enc_start.elapsed().as_secs_f64() * 1000.0);
                }
                ts += FRAME_DURATION_100NS;
                mapping_id += 1;
                enc_capture_times.lock().unwrap().insert(
                    mapping_id,
                    CaptureInfo {
                        captured_at: req.captured_at,
                        slot: req.slot,
                        is_active: req.is_active,
                    },
                );
                let desc = pkt.description();
                let seq = pkt.sequence();
                let key = pkt.is_keyframe();
                let rate = pkt.frame_rate();
                let timing = pkt.timing();
                let (h264, _) = pkt.into_parts();
                let vf = VideoFrame {
                    header: VideoHeader {
                        attachment: 1,
                        mapping_id,
                        mapping: make_mapping(enc_pool.size),
                        stream_id: desc.stream_id,
                        generation: desc.generation,
                        sequence: seq,
                        size: desc.size,
                        frame_rate: rate,
                        timestamp_100ns: timing.timestamp_100ns,
                        capture_timestamp_100ns: timing.timestamp_100ns,
                        duration_100ns: timing.duration_100ns,
                        keyframe: key,
                        codec: to_wire_codec(codec),
                    },
                    h264,
                    alpha: None,
                };
                if enc_out_tx.blocking_send((vf, key)).is_err() {
                    break;
                }
            }
            Ok(())
        })?;

    let run_start = Instant::now();
    let run_end = run_start + Duration::from_secs(seconds);
    let mut active_start = if idle_ticks == 0 {
        Some(run_start)
    } else {
        None
    };
    let mut rate = AdaptiveRateController::new(run_start);
    rate.seed_min_rtt(server_conn.stats().path.rtt.as_millis() as u64, run_start);
    let mut ticks_emitted = 0u64;
    let mut frames_generated = 0u64;
    let mut dropped_frames = 0u64;
    let mut video_failures = 0u64;
    let mut idr_count = 0u64;
    let mut wire_bytes = 0u64;

    let mut frame_ticker = tokio::time::interval(Duration::from_micros(16_667));
    frame_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Persistent ARV2 stream state (mirrors `run_persistent_video_stream` in
    // `apps/windows-host/src/network.rs`: async writer task + concurrent ACK reader).
    let mut arv2_writer: Option<anyremote_session::VideoStreamWriter> = None;
    let mut arv2_acks: Option<anyremote_session::VideoStreamAckReader> = None;
    let mut arv2_write_task: Option<
        tokio::task::JoinHandle<Result<anyremote_session::VideoStreamWriter>>,
    > = None;
    let mut arv2_pending = PendingVideoQueue::default();
    let mut arv1_in_flight: JoinSet<Result<()>> = JoinSet::new();
    let mut in_flight_count: usize = 0;
    let mut encoder_busy = false;
    let mut force_idr = true;
    let mut keyframe_in_flight = false;

    struct RateTracker {
        scale_min: u8,
        scale_sum: u64,
        scale_samples: u64,
        rate_backoffs: u64,
        idle_scale_min: u8,
        idle_rate_backoffs: u64,
        cwnd_min_kb: u64,
        cwnd_max_kb: u64,
    }
    let init_cwnd_kb = server_conn.stats().path.cwnd / 1024;
    let mut tracker = RateTracker {
        scale_min: 100,
        scale_sum: 0,
        scale_samples: 0,
        rate_backoffs: 0,
        idle_scale_min: 100,
        idle_rate_backoffs: 0,
        cwnd_min_kb: init_cwnd_kb,
        cwnd_max_kb: init_cwnd_kb,
    };
    let sample_rate_fn = |rate: &mut AdaptiveRateController,
                          tracker: &mut RateTracker,
                          conn: &anyremote_session::passkey::Connection,
                          in_idle: bool| {
        let now = Instant::now();
        if !rate.is_sample_due(now) {
            return;
        }
        let s = conn.stats();
        let cwnd_kb = s.path.cwnd / 1024;
        tracker.cwnd_min_kb = tracker.cwnd_min_kb.min(cwnd_kb);
        tracker.cwnd_max_kb = tracker.cwnd_max_kb.max(cwnd_kb);
        let prev = rate.scale_pct;
        let changed = rate.sample(
            now,
            s.path.rtt.as_millis() as u64,
            s.path.cwnd,
            s.path.sent_packets,
            s.path.lost_packets,
            s.path.congestion_events,
        );
        let backed_off = changed.is_some_and(|next| next < prev);
        if backed_off {
            tracker.rate_backoffs += 1;
            if in_idle {
                tracker.idle_rate_backoffs += 1;
            }
        }
        if in_idle {
            tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
        }
        tracker.scale_min = tracker.scale_min.min(rate.scale_pct);
        tracker.scale_sum += u64::from(rate.scale_pct);
        tracker.scale_samples += 1;
    };

    let mut generated_done = false;
    let mut drain_deadline: Option<Instant> = None;
    while !generated_done || encoder_busy || in_flight_count > 0 {
        if generated_done && drain_deadline.is_some_and(|dl| Instant::now() >= dl) {
            break;
        }
        let in_idle = ticks_emitted < idle_ticks;
        let max_in_flight = if keyframe_in_flight {
            0
        } else {
            in_flight_limit(VideoTier::Active, rate.scale_pct) as usize
        };
        let next_deadline = match (arv2_pending.next_deadline(), drain_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let has_arv2_write = arv2_write_task.is_some();

        tokio::select! {
            biased;
            ack_res = async {
                match arv2_acks.as_mut() {
                    Some(acks) => acks.recv_ack().await,
                    None => std::future::pending().await,
                }
            }, if transport == TransportMode::Arv2 => {
                match ack_res {
                    Ok(Some(mid)) => {
                        match arv2_pending.on_ack(mid, Instant::now()) {
                            AckMatch::Delivered => {
                                in_flight_count = in_flight_count.saturating_sub(1);
                                if in_flight_count == 0 {
                                    keyframe_in_flight = false;
                                }
                                sample_rate_fn(&mut rate, &mut tracker, &server_conn, in_idle);
                            }
                            AckMatch::Mismatch { .. } => {
                                if let Some(task) = arv2_write_task.take() {
                                    task.abort();
                                }
                                arv2_writer.take();
                                arv2_acks.take();
                                let failed = arv2_pending.drain_count();
                                video_failures += failed as u64;
                                in_flight_count = in_flight_count.saturating_sub(failed);
                                keyframe_in_flight = false;
                                force_idr = true;
                                if rate.on_delivery_failure(Instant::now()).is_some() {
                                    tracker.rate_backoffs += 1;
                                    if in_idle {
                                        tracker.idle_rate_backoffs += 1;
                                        tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
                                    }
                                }
                            }
                            AckMatch::Empty => {
                                if let Some(task) = arv2_write_task.take() {
                                    task.abort();
                                }
                                arv2_writer.take();
                                arv2_acks.take();
                            }
                        }
                    }
                    _ => {
                        if let Some(task) = arv2_write_task.take() {
                            task.abort();
                        }
                        arv2_writer.take();
                        arv2_acks.take();
                        let failed = arv2_pending.drain_count();
                        video_failures += failed as u64;
                        in_flight_count = in_flight_count.saturating_sub(failed);
                        keyframe_in_flight = false;
                        force_idr = true;
                        if failed > 0 && rate.on_delivery_failure(Instant::now()).is_some() {
                            tracker.rate_backoffs += 1;
                            if in_idle {
                                tracker.idle_rate_backoffs += 1;
                                tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
                            }
                        }
                    }
                }
            }
            write_done = async {
                match arv2_write_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            }, if transport == TransportMode::Arv2 && has_arv2_write => {
                arv2_write_task = None;
                match write_done {
                    Ok(Ok(writer)) => {
                        if arv2_acks.is_some() {
                            arv2_writer = Some(writer);
                        }
                    }
                    _ => {
                        arv2_writer.take();
                        arv2_acks.take();
                        let failed = arv2_pending.drain_count();
                        video_failures += failed as u64;
                        in_flight_count = in_flight_count.saturating_sub(failed);
                        keyframe_in_flight = false;
                        force_idr = true;
                        if rate.on_delivery_failure(Instant::now()).is_some() {
                            tracker.rate_backoffs += 1;
                            if in_idle {
                                tracker.idle_rate_backoffs += 1;
                                tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
                            }
                        }
                    }
                }
            }
            Some(done) = arv1_in_flight.join_next(), if transport == TransportMode::Arv1 && !arv1_in_flight.is_empty() => {
                in_flight_count = in_flight_count.saturating_sub(1);
                if in_flight_count == 0 {
                    keyframe_in_flight = false;
                }
                if done.ok().and_then(Result::ok).is_none() {
                    video_failures += 1;
                    force_idr = true;
                    if rate.on_delivery_failure(Instant::now()).is_some() {
                        tracker.rate_backoffs += 1;
                        if in_idle {
                            tracker.idle_rate_backoffs += 1;
                            tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
                        }
                    }
                } else {
                    sample_rate_fn(&mut rate, &mut tracker, &server_conn, in_idle);
                }
            }
            _ = async {
                match next_deadline {
                    Some(dl) => tokio::time::sleep_until(dl.into()).await,
                    None => std::future::pending().await,
                }
            }, if next_deadline.is_some() => {
                if generated_done && drain_deadline.is_some_and(|dl| Instant::now() >= dl) {
                    break;
                }
                if transport == TransportMode::Arv2
                    && arv2_pending.next_deadline().is_some_and(|dl| Instant::now() >= dl)
                {
                    if let Some(task) = arv2_write_task.take() {
                        task.abort();
                    }
                    arv2_writer.take();
                    arv2_acks.take();
                    let failed = arv2_pending.drain_count();
                    video_failures += failed as u64;
                    in_flight_count = in_flight_count.saturating_sub(failed);
                    keyframe_in_flight = false;
                    force_idr = true;
                    if rate.on_delivery_failure(Instant::now()).is_some() {
                        tracker.rate_backoffs += 1;
                        if in_idle {
                            tracker.idle_rate_backoffs += 1;
                            tracker.idle_scale_min = tracker.idle_scale_min.min(rate.scale_pct);
                        }
                    }
                }
            }
            Some((vf, is_key)) = enc_out_rx.recv(), if transport != TransportMode::Arv2 || !has_arv2_write => {
                encoder_busy = false;
                wire_bytes += vf.h264.len() as u64;
                if is_key {
                    idr_count += 1;
                    keyframe_in_flight = true;
                }
                let now = Instant::now();
                let rtt_ms = server_conn.stats().path.rtt.as_millis() as u64;
                let deadline = arv2_frame_deadline(rtt_ms, is_key, now);
                match transport {
                    TransportMode::Arv2 => {
                        if is_key && arv2_pending.should_supersede_for_keyframe(now) {
                            if let Some(task) = arv2_write_task.take() {
                                task.abort();
                            }
                            arv2_writer.take();
                            arv2_acks.take();
                            let superseded = arv2_pending.drain_count();
                            video_failures += superseded as u64;
                            in_flight_count = in_flight_count.saturating_sub(superseded);
                        }
                        if arv2_acks.is_none() {
                            if let Ok(opened) = anyremote_session::VideoStreamSender::open(
                                &server_conn,
                                true,
                                deadline,
                            ).await {
                                let (w, a) = opened.split();
                                arv2_writer = Some(w);
                                arv2_acks = Some(a);
                            } else {
                                video_failures += 1;
                                force_idr = true;
                                keyframe_in_flight = false;
                                continue;
                            }
                        }
                        let mapping_id = vf.header.mapping_id;
                        arv2_pending.push(mapping_id, now, deadline);
                        in_flight_count += 1;
                        let mut writer = arv2_writer.take().expect("writer idle");
                        arv2_write_task = Some(tokio::spawn(async move {
                            writer.write_frame(vf, deadline).await?;
                            Ok(writer)
                        }));
                    }
                    TransportMode::Arv1 => {
                        match media_sender.start_video_owned(vf, true, deadline).await {
                            Ok(transfer) => {
                                in_flight_count += 1;
                                arv1_in_flight.spawn(transfer);
                            }
                            Err(_) => {
                                video_failures += 1;
                                keyframe_in_flight = false;
                                force_idr = true;
                                if rate.on_delivery_failure(Instant::now()).is_some() {
                                    tracker.rate_backoffs += 1;
                                    if in_idle {
                                        tracker.idle_rate_backoffs += 1;
                                        tracker.idle_scale_min =
                                            tracker.idle_scale_min.min(rate.scale_pct);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ = frame_ticker.tick(), if !generated_done => {
                sample_rate_fn(&mut rate, &mut tracker, &server_conn, in_idle);
                let tick_idx = ticks_emitted;
                ticks_emitted += 1;
                if ticks_emitted >= total_video_frames || Instant::now() >= run_end {
                    generated_done = true;
                    drain_deadline = Some(Instant::now() + Duration::from_millis(800));
                }
                let tick_is_idle = tick_idx < idle_ticks;
                // During idle phase, emit at 10 FPS (every 6th 60 Hz tick), matching
                // real idle Chrome/Terminal telemetry in `run-1798316478412`.
                if tick_is_idle && !tick_idx.is_multiple_of(6) {
                    continue;
                }
                let is_active = !tick_is_idle;
                if is_active {
                    if active_start.is_none() {
                        active_start = Some(Instant::now());
                        audio_active.store(true, Ordering::Release);
                    }
                    frames_generated += 1;
                }
                if !encoder_busy && in_flight_count < max_in_flight {
                    let slot = video_pool.slot_for_frame(tick_idx, idle_ticks);
                    if enc_cmd_tx.try_send(EncodeReq {
                        slot,
                        scale_pct: rate.scale_pct,
                        force_idr,
                        captured_at: Instant::now(),
                        is_active,
                    }).is_ok() {
                        encoder_busy = true;
                        force_idr = false;
                    } else if is_active {
                        dropped_frames += 1;
                    }
                } else if is_active {
                    // Mirrors production WGC frame skip when encoder/wire is busy.
                    dropped_frames += 1;
                }
            }
        }
    }

    let finish_now = Instant::now();
    let elapsed = run_start.elapsed().as_secs_f64().max(0.001);
    let active_elapsed = active_start
        .map_or(elapsed, |start| {
            finish_now.saturating_duration_since(start).as_secs_f64()
        })
        .max(0.001);
    drop(enc_cmd_tx);
    drop(enc_out_rx);
    let _ = enc_thread.join();
    if let Some(task) = arv2_write_task.take() {
        task.abort();
    }
    if let Some(w) = arv2_writer.take() {
        w.finish();
    }
    if let Some(a) = arv2_acks.take() {
        a.finish();
    }
    // Stop the audio sender first, allow the last in-flight datagram to cross
    // netem while the receiver still has ~90+ ms buffered, then stop the sink.
    audio_tx_stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_audio_task).await;
    let drain_ms = (profile.base_one_way_ms + profile.jitter_ms + 25).min(60);
    tokio::time::sleep(Duration::from_millis(drain_ms)).await;
    stop_flag.store(true, Ordering::Release);

    let quic_stats = server_conn.stats();
    server_conn.close(0u32.into(), b"bench done");
    client_link.connection.close(0u32.into(), b"bench done");
    server.close();
    let netem_snap = netem.stop().await;

    let mut client_media_task = client_media_task;
    if tokio::time::timeout(Duration::from_secs(2), &mut client_media_task)
        .await
        .is_err()
    {
        client_media_task.abort();
        let _ = client_media_task.await;
    }
    let mut client_bidi_task = client_bidi_task;
    if tokio::time::timeout(Duration::from_secs(2), &mut client_bidi_task)
        .await
        .is_err()
    {
        client_bidi_task.abort();
        let _ = client_bidi_task.await;
    }
    drop(dec_tx);
    let client_video = dec_handle.join().expect("decoder thread panicked")?;
    let (speaker_pcm, mut buf_samples) = audio_render_task.await?;

    // Compute video statistics.
    let mut e2e_sorted = client_video.e2e_ms;
    e2e_sorted.sort_by(|a, b| a.total_cmp(b));
    let mut dec_sorted = client_video.dec_ms;
    dec_sorted.sort_by(|a, b| a.total_cmp(b));
    let mut enc_sorted = std::mem::take(&mut *enc_durations_ms.lock().unwrap());
    enc_sorted.sort_by(|a, b| a.total_cmp(b));
    let mut gap_sorted = client_video.gap_ms;
    gap_sorted.sort_by(|a, b| a.total_cmp(b));
    let avg_frame_kb = if client_video.delivered > 0 {
        (wire_bytes as f64 / client_video.delivered as f64) / 1024.0
    } else {
        0.0
    };
    let hitches_gt_33ms = gap_sorted.iter().filter(|&&g| g > 33.5).count() as u64;
    let hitches_gt_50ms = gap_sorted.iter().filter(|&&g| g > 50.0).count() as u64;
    let stalls_gt_100ms = gap_sorted.iter().filter(|&&g| g > 100.0).count() as u64;
    let psnr_min_db = client_video
        .psnrs
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let psnr_mean_db = if client_video.psnrs.is_empty() {
        0.0
    } else {
        client_video.psnrs.iter().sum::<f64>() / client_video.psnrs.len() as f64
    };
    let quic_lost_pct = if quic_stats.path.sent_packets > 0 {
        quic_stats.path.lost_packets as f64 * 100.0 / quic_stats.path.sent_packets as f64
    } else {
        0.0
    };

    let video_report = VideoRunReport {
        codec: format!("{codec:?}"),
        transport: transport.label().to_owned(),
        frames_generated,
        frames_delivered: client_video.delivered,
        delivered_fps: client_video.delivered as f64 / active_elapsed,
        dropped_frames,
        video_failures,
        idr_count,
        codec_fallbacks: client_video.codec_fallbacks,
        e2e_p50_ms: percentile_f64(&e2e_sorted, 0.50),
        e2e_p95_ms: percentile_f64(&e2e_sorted, 0.95),
        e2e_p99_ms: percentile_f64(&e2e_sorted, 0.99),
        e2e_max_ms: e2e_sorted.last().copied().unwrap_or(0.0),
        enc_p50_ms: percentile_f64(&enc_sorted, 0.50),
        enc_p95_ms: percentile_f64(&enc_sorted, 0.95),
        dec_p50_ms: percentile_f64(&dec_sorted, 0.50),
        dec_p95_ms: percentile_f64(&dec_sorted, 0.95),
        avg_frame_kb,
        gap_p50_ms: percentile_f64(&gap_sorted, 0.50),
        gap_p95_ms: percentile_f64(&gap_sorted, 0.95),
        gap_p99_ms: percentile_f64(&gap_sorted, 0.99),
        gap_max_ms: gap_sorted.last().copied().unwrap_or(0.0),
        hitches_gt_33ms,
        hitches_gt_50ms,
        stalls_gt_100ms,
        psnr_min_db: if psnr_min_db.is_finite() {
            psnr_min_db
        } else {
            0.0
        },
        psnr_mean_db,
        wire_mbps: (wire_bytes as f64 * 8.0) / (elapsed * 1_000_000.0),
        rate_scale_min_pct: tracker.scale_min,
        rate_scale_avg_pct: if tracker.scale_samples > 0 {
            tracker.scale_sum as f64 / tracker.scale_samples as f64
        } else {
            100.0
        },
        rate_backoffs: tracker.rate_backoffs,
        idle_rate_scale_min_pct: tracker.idle_scale_min,
        idle_rate_backoffs: tracker.idle_rate_backoffs,
        quic_rtt_ms: quic_stats.path.rtt.as_millis() as u64,
        quic_cwnd_kb: quic_stats.path.cwnd / 1024,
        quic_cwnd_min_kb: tracker.cwnd_min_kb,
        quic_cwnd_max_kb: tracker.cwnd_max_kb,
        quic_lost_pct,
        quic_stream_data_blocked: quic_stats.frame_tx.stream_data_blocked,
        quic_reset_streams: quic_stats.frame_tx.reset_stream,
    };

    // Compute audio statistics.
    let tx_pkts = audio_tx_packets.load(Ordering::Relaxed);
    let rx_pkts = audio_rx_seqs.lock().unwrap().len() as u64;
    let lost_pkts = tx_pkts.saturating_sub(rx_pkts);
    let (waveform_glitches, max_silence_gap_ms, max_pitch_error_cents) =
        analyze_rendered_audio(&speaker_pcm);
    buf_samples.sort_unstable();
    let buf_pct = |p: f64| -> u32 {
        if buf_samples.is_empty() {
            0
        } else {
            let idx = ((buf_samples.len() - 1) as f64 * p).round() as usize;
            buf_samples[idx.min(buf_samples.len() - 1)]
        }
    };
    let (
        skipped_reorder,
        plc_frames,
        gap_resets,
        underruns,
        silence_fill_ms,
        overrun_ms,
        final_target_ms,
    ) = {
        let guard = audio_decoder_state.lock().unwrap();
        (
            guard.0.skipped_packets(),
            guard.1.plc_frames(),
            guard.1.gap_resets(),
            guard.2.underruns(),
            guard.2.silence_fill_frames() as f64 / 48.0,
            guard.2.overrun_dropped_frames() as f64 / 48.0,
            guard.2.target_ms(),
        )
    };
    let audio_report = AudioRunReport {
        tx_packets: tx_pkts,
        rx_packets: rx_pkts,
        lost_packets: lost_pkts,
        lost_pct: if tx_pkts > 0 {
            lost_pkts as f64 * 100.0 / tx_pkts as f64
        } else {
            0.0
        },
        skipped_reorder,
        plc_frames,
        gap_resets,
        underruns,
        silence_fill_ms,
        max_silence_gap_ms,
        overrun_dropped_ms: overrun_ms,
        waveform_glitches,
        max_pitch_error_cents,
        buf_min_ms: buf_samples.first().copied().unwrap_or(0),
        buf_p50_ms: buf_pct(0.50),
        buf_p95_ms: buf_pct(0.95),
        buf_max_ms: buf_samples.last().copied().unwrap_or(0),
        final_target_ms,
    };

    Ok(AvProfileResult {
        workload: video_pool.kind.label().to_owned(),
        profile: profile.name.to_owned(),
        video: video_report,
        audio: audio_report,
        netem: netem_snap,
    })
}

#[cfg(windows)]
struct EncodeReq {
    slot: usize,
    scale_pct: u8,
    force_idr: bool,
    captured_at: Instant,
    is_active: bool,
}

#[cfg(windows)]
struct ClientVideoMetrics {
    delivered: u64,
    codec_fallbacks: u64,
    e2e_ms: Vec<f64>,
    dec_ms: Vec<f64>,
    gap_ms: Vec<f64>,
    psnrs: Vec<f64>,
}

#[cfg(windows)]
fn check_acceptance_gates(suite: &FullSuiteReport) -> Vec<String> {
    let mut failures = Vec::new();
    for t in &suite.terminal {
        if !t.resize_popup_succeeded {
            failures.push(format!(
                "[terminal/{}] popup non-32-aligned resize failed",
                t.codec
            ));
        }
        // Uncompressed NV12 4:2:0 ceiling on this 2px glyph scene is 35.3 dB
        // (28.6 dB on thin blue links). H.264 High Profile must stay close to
        // that physical ceiling; HEVC MFT has a known lower intra-text floor.
        let (min_static, min_blue) = if t.codec == "H264" {
            (31.0, 25.5)
        } else {
            (27.5, 23.0)
        };
        if t.promoted_static_psnr_db < min_static {
            failures.push(format!(
                "[terminal/{}] promoted static text PSNR {:.1} dB < {min_static:.1} dB",
                t.codec, t.promoted_static_psnr_db
            ));
        }
        if t.promoted_blue_link_psnr_db < min_blue {
            failures.push(format!(
                "[terminal/{}] promoted blue link PSNR {:.1} dB < {min_blue:.1} dB",
                t.codec, t.promoted_blue_link_psnr_db
            ));
        }
        if t.scroll_min_psnr_db < 30.0 {
            failures.push(format!(
                "[terminal/{}] scroll min PSNR {:.1} dB < 30.0 dB",
                t.codec, t.scroll_min_psnr_db
            ));
        }
    }
    for run in &suite.av_runs {
        let tag = format!(
            "{}/{}/{}/{}",
            run.workload, run.profile, run.video.codec, run.video.transport
        );
        if run.video.codec_fallbacks > 0 {
            failures.push(format!(
                "[{tag}] codec decode fallbacks = {}",
                run.video.codec_fallbacks
            ));
        }
        if run.video.quic_stream_data_blocked > 0 {
            failures.push(format!(
                "[{tag}] QUIC STREAM_DATA_BLOCKED = {} > 0",
                run.video.quic_stream_data_blocked
            ));
        }
        let is_photo = run.workload == "photo-scroll" || run.workload == "idle-scroll-burst";
        let is_idle_burst = run.workload == "idle-scroll-burst";
        match run.profile.as_str() {
            "lan-clean" => {
                if run.video.delivered_fps < 55.0 {
                    failures.push(format!(
                        "[{tag}] LAN FPS {:.1} < 55.0",
                        run.video.delivered_fps
                    ));
                }
                if run.video.e2e_p95_ms > 25.0 {
                    failures.push(format!(
                        "[{tag}] LAN E2E p95 {:.1}ms > 25ms",
                        run.video.e2e_p95_ms
                    ));
                }
                if run.audio.underruns > 0 || run.audio.waveform_glitches > 0 {
                    failures.push(format!(
                        "[{tag}] LAN audio glitches={} underruns={}",
                        run.audio.waveform_glitches, run.audio.underruns
                    ));
                }
                if run.video.quic_cwnd_kb > 512 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi cwnd runaway {} KiB > 512 KiB",
                        run.video.quic_cwnd_kb
                    ));
                }
                if run.audio.max_pitch_error_cents > 4.0 {
                    failures.push(format!(
                        "[{tag}] LAN audio pitch error {:.2} cents > 4.0 cents",
                        run.audio.max_pitch_error_cents
                    ));
                }
            }
            "tailscale-wifi" => {
                let min_fps = if is_photo { 52.0 } else { 54.0 };
                let max_e2e_p95 = if is_photo { 65.0 } else { 55.0 };
                let min_psnr = if is_photo { 32.0 } else { 40.0 };
                if run.video.delivered_fps < min_fps {
                    failures.push(format!(
                        "[{tag}] Wi-Fi FPS {:.1} < {min_fps:.1}",
                        run.video.delivered_fps
                    ));
                }
                if run.video.e2e_p95_ms > max_e2e_p95 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi E2E p95 {:.1}ms > {max_e2e_p95:.1}ms",
                        run.video.e2e_p95_ms
                    ));
                }
                if !is_photo && run.video.rate_scale_min_pct < 85 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi rate_scale_min {}% < 85% (backoffs={})",
                        run.video.rate_scale_min_pct, run.video.rate_backoffs
                    ));
                }
                if run.video.psnr_mean_db < min_psnr {
                    failures.push(format!(
                        "[{tag}] Wi-Fi mean PSNR {:.1} dB < {min_psnr:.1} dB",
                        run.video.psnr_mean_db
                    ));
                }
                if run.audio.lost_packets > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi audio lost_packets={} > 0",
                        run.audio.lost_packets
                    ));
                }
                if run.audio.underruns > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi audio underruns={} silence_fill={:.1}ms",
                        run.audio.underruns, run.audio.silence_fill_ms
                    ));
                }
                if run.audio.max_silence_gap_ms > 5.0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi audio max silence gap {:.1}ms > 5ms",
                        run.audio.max_silence_gap_ms
                    ));
                }
                if run.audio.waveform_glitches > 1 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi audio waveform glitches={} > 1",
                        run.audio.waveform_glitches
                    ));
                }
                if run.video.quic_cwnd_kb > 512 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi cwnd runaway {} KiB > 512 KiB",
                        run.video.quic_cwnd_kb
                    ));
                }
                if run.audio.max_pitch_error_cents > 4.0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi audio pitch error {:.2} cents > 4.0 cents",
                        run.audio.max_pitch_error_cents
                    ));
                }
            }
            "tailscale-wifi-jitter" => {
                let min_fps = if is_photo { 52.0 } else { 55.0 };
                let max_e2e_p95 = if is_photo { 85.0 } else { 70.0 };
                let min_psnr = if is_photo { 32.0 } else { 40.0 };
                if run.video.delivered_fps < min_fps {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter FPS {:.1} < {min_fps:.1}",
                        run.video.delivered_fps
                    ));
                }
                if run.video.video_failures > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter video_failures={} > 0",
                        run.video.video_failures
                    ));
                }
                if run.video.quic_reset_streams > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter QUIC reset_streams={} > 0",
                        run.video.quic_reset_streams
                    ));
                }
                if is_idle_burst && run.video.idle_rate_backoffs > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter idle power-save triggered spurious backoffs={} (idle_scale_min={}%)",
                        run.video.idle_rate_backoffs, run.video.idle_rate_scale_min_pct
                    ));
                }
                if is_idle_burst && run.video.idle_rate_scale_min_pct < 90 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter idle scale collapsed to {}% < 90%",
                        run.video.idle_rate_scale_min_pct
                    ));
                }
                if run.video.rate_backoffs > 2 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter spurious rate_backoffs={} > 2 (scale_min={}%)",
                        run.video.rate_backoffs, run.video.rate_scale_min_pct
                    ));
                }
                if run.video.e2e_p95_ms > max_e2e_p95 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter E2E p95 {:.1}ms > {max_e2e_p95:.1}ms",
                        run.video.e2e_p95_ms
                    ));
                }
                if run.video.gap_p99_ms > 75.0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter gap p99 {:.1}ms > 75.0ms",
                        run.video.gap_p99_ms
                    ));
                }
                if run.video.psnr_mean_db < min_psnr {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter mean PSNR {:.1} dB < {min_psnr:.1} dB",
                        run.video.psnr_mean_db
                    ));
                }
                if run.audio.underruns > 0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter audio underruns={} silence_fill={:.1}ms",
                        run.audio.underruns, run.audio.silence_fill_ms
                    ));
                }
                if run.audio.waveform_glitches > 1 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter audio waveform glitches={} > 1",
                        run.audio.waveform_glitches
                    ));
                }
                if run.audio.max_pitch_error_cents > 4.0 {
                    failures.push(format!(
                        "[{tag}] Wi-Fi-jitter audio pitch error {:.2} cents > 4.0 cents",
                        run.audio.max_pitch_error_cents
                    ));
                }
            }
            "tailscale-wifi-airtime-cap" => {
                let min_fps = if is_photo { 26.0 } else { 42.0 };
                if run.video.delivered_fps < min_fps {
                    failures.push(format!(
                        "[{tag}] Airtime-cap FPS {:.1} < {min_fps:.1}",
                        run.video.delivered_fps
                    ));
                }
                if run.netem.downlink_dropped_queue > 0 {
                    failures.push(format!(
                        "[{tag}] Airtime-cap router queue drops = {} > 0",
                        run.netem.downlink_dropped_queue
                    ));
                }
                if run.video.quic_rtt_ms > 55 {
                    failures.push(format!(
                        "[{tag}] Airtime-cap standing-queue RTT {}ms > 55ms (cwnd={} KiB)",
                        run.video.quic_rtt_ms, run.video.quic_cwnd_kb
                    ));
                }
                if run.audio.underruns > 1 {
                    failures.push(format!(
                        "[{tag}] Airtime-cap audio underruns={} > 1",
                        run.audio.underruns
                    ));
                }
                if run.audio.max_pitch_error_cents > 4.5 {
                    failures.push(format!(
                        "[{tag}] Airtime-cap audio pitch error {:.2} cents > 4.5 cents",
                        run.audio.max_pitch_error_cents
                    ));
                }
            }
            "tailscale-congested" => {
                let min_fps = if is_photo { 32.0 } else { 40.0 };
                if run.video.delivered_fps < min_fps {
                    failures.push(format!(
                        "[{tag}] Congested FPS {:.1} < {min_fps:.1}",
                        run.video.delivered_fps
                    ));
                }
                if run.audio.lost_pct > 0.5 {
                    failures.push(format!(
                        "[{tag}] Congested audio lost_pct={:.2}% > 0.5%",
                        run.audio.lost_pct
                    ));
                }
                if run.audio.underruns > 1 {
                    failures.push(format!(
                        "[{tag}] Congested audio underruns={} > 1 (silence={:.1}ms)",
                        run.audio.underruns, run.audio.silence_fill_ms
                    ));
                }
                if run.audio.max_pitch_error_cents > 5.0 {
                    failures.push(format!(
                        "[{tag}] Congested audio pitch error {:.2} cents > 5.0 cents",
                        run.audio.max_pitch_error_cents
                    ));
                }
            }
            _ => {}
        }
    }
    failures
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<()> {
    let cli = parse_cli()?;
    let device = Device::new(DevicePolicy::Hardware).context("initialize hardware D3D11 GPU")?;
    let hevc_enc = probe_hardware_encoder(device.clone(), VideoCodec::Hevc);
    let hevc_dec = probe_d3d11_decoder(device.clone(), VideoCodec::Hevc);
    println!(
        "=== AnyRemote Automated Realistic-Network Media Benchmark ===\n\
         GPU HEVC probe: hw_encoder={hevc_enc} d3d11_decoder={hevc_dec} | size={}x{} | duration={}s | transport={} | audio={:?}",
        cli.size[0],
        cli.size[1],
        cli.seconds,
        cli.transport.label(),
        cli.audio_transport
    );

    let mut suite = FullSuiteReport {
        terminal: Vec::new(),
        av_runs: Vec::new(),
    };

    if !cli.skip_terminal {
        println!(
            "\n--- [1] High-DPI Terminal Sharpness, Background->Active Promotion & Popup Resize ---"
        );
        println!(
            "{:<6} | {:>9} | {:>10} | {:>10} | {:>7} | {:>9} | {:>10} | {:>9}",
            "Codec", "BgPSNR", "ActPSNR", "BluePSNR", "Popup", "ScrMin", "ScrMean", "IDR_KB"
        );
        for &codec in &cli.codecs {
            if codec == VideoCodec::Hevc && (!hevc_enc || !hevc_dec) {
                continue;
            }
            let r = run_terminal_quality_test(&device, codec, cli.size)?;
            println!(
                "{:<6} | {:>7.1}dB | {:>8.1}dB | {:>8.1}dB | {:>7} | {:>7.1}dB | {:>8.1}dB | {:>7.1}KB",
                r.codec,
                r.background_static_psnr_db,
                r.promoted_static_psnr_db,
                r.promoted_blue_link_psnr_db,
                if r.resize_popup_succeeded {
                    "PASS"
                } else {
                    "FAIL"
                },
                r.scroll_min_psnr_db,
                r.scroll_mean_psnr_db,
                r.active_idr_bytes as f64 / 1024.0,
            );
            suite.terminal.push(r);
        }
    }

    let (server_id, client_id) = make_identities()?;

    for &workload_kind in &cli.workloads {
        println!(
            "\nPre-uploading {}x{} 60 FPS [{}] frames to GPU VRAM...",
            cli.size[0],
            cli.size[1],
            workload_kind.label()
        );
        let video_pool = Arc::new(PrebakedVideo::build(&device, cli.size, workload_kind)?);

        println!(
            "\n--- [2: {}] Concurrent 60 FPS Video + 100 Hz Opus Audio over UdpNetEm ---",
            workload_kind.label()
        );
        println!(
            "{:<22} {:<5} {:<4} | {:>5} {:>6} {:>6} {:>6} {:>4}/{:<3} {:>7} {:>6} {:>4}/{:<2} {:>4}/{:<3} {:>7} {:>5} | {:>5} {:>4} {:>5} {:>6} {:>4} {:>6} {:>9}",
            "Profile",
            "Codec",
            "Tr",
            "FPS",
            "E2E50",
            "E2E95",
            "Gap99",
            "H50",
            "S100",
            "PSNR",
            "Mbps",
            "Sc%",
            "BO",
            "VF",
            "Rst",
            "CwndMin",
            "Loss%",
            "ALos%",
            "PLC",
            "Undr",
            "SilMs",
            "Glt",
            "PitchC",
            "Buf50/Tgt"
        );

        for profile in &cli.profiles {
            for &codec in &cli.codecs {
                if codec == VideoCodec::Hevc && (!hevc_enc || !hevc_dec) {
                    continue;
                }
                let res = run_concurrent_av(
                    &device,
                    &video_pool,
                    &server_id,
                    &client_id,
                    *profile,
                    codec,
                    cli.transport,
                    cli.audio_transport,
                    cli.seconds,
                )
                .await?;
                let v = &res.video;
                let a = &res.audio;
                println!(
                    "{:<22} {:<5} {:<4} | {:>5.1} {:>5.1}m {:>5.1}m {:>5.1}m {:>4}/{:<3} {:>5.1}dB {:>5.1}M {:>3}%/{:<2} {:>4}/{:<3} {:>5}K {:>4.2}% (q:{:>3}/l:{:<3}) | {:>4.2}% {:>4} {:>5} {:>5.1}m {:>4} {:>5.2}c {:>3}m/{:<3}m",
                    res.profile,
                    v.codec,
                    v.transport,
                    v.delivered_fps,
                    v.e2e_p50_ms,
                    v.e2e_p95_ms,
                    v.gap_p99_ms,
                    v.hitches_gt_50ms,
                    v.stalls_gt_100ms,
                    v.psnr_mean_db,
                    v.wire_mbps,
                    v.rate_scale_min_pct,
                    v.rate_backoffs,
                    v.video_failures,
                    v.quic_reset_streams,
                    v.quic_cwnd_min_kb,
                    v.quic_lost_pct,
                    res.netem.downlink_dropped_queue,
                    res.netem.downlink_dropped_loss,
                    a.lost_pct,
                    a.plc_frames,
                    a.underruns,
                    a.silence_fill_ms,
                    a.waveform_glitches,
                    a.max_pitch_error_cents,
                    a.buf_p50_ms,
                    a.final_target_ms,
                );
                suite.av_runs.push(res);
            }
        }
    }

    if let Some(path) = &cli.json_out {
        std::fs::write(path, serde_json::to_string_pretty(&suite)?)?;
        println!("\nWrote JSON benchmark report to {}", path.display());
    }

    if cli.check_gates {
        let failures = check_acceptance_gates(&suite);
        if failures.is_empty() {
            println!("\nALL ACCEPTANCE GATES PASSED!");
        } else {
            println!("\nACCEPTANCE GATES FAILED ({}):", failures.len());
            for f in &failures {
                println!("  - {f}");
            }
            std::process::exit(1);
        }
    }
    Ok(())
}
