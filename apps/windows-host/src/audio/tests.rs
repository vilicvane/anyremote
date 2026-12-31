use super::*;
use anyremote_session::audio::{MAX_FRAMES, PcmFrame, PcmHeader};
use anyremote_windows_audio::Packet;
use anyremote_windows_control::WindowTracker;
use std::sync::mpsc;
use windows::{
    Win32::{
        Foundation::{HWND, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

fn scope() -> Scope {
    Scope {
        connection: 4,
        attachment: 8,
        generation: 9,
        profile: AudioProfile::Pcm,
    }
}

fn frame(sequence: u64) -> PcmFrame {
    PcmFrame {
        header: PcmHeader {
            attachment: 8,
            generation: 9,
            sequence,
            frames: 1,
            device_position: sequence,
            qpc_100ns: 1,
            timestamp_valid: true,
            discontinuity: false,
            silent: true,
        },
        pcm: vec![0; 4],
    }
}

/// Controlled PCM source for actor tests. Uses the real slot/mailbox/grant and
/// retained worker handle, but never activates WASAPI or captures any process.
pub(crate) struct TestCapture {
    pub(crate) scope: Scope,
    pub(crate) request: RequestId,
    pub(crate) target: TrackedWindow,
    mailbox: Arc<Mutex<Mailbox>>,
    cancelled: Arc<AtomicBool>,
    wake: Arc<OwnedHandle>,
    release: mpsc::SyncSender<()>,
    thread: HANDLE,
}
impl TestCapture {
    pub(crate) fn ready(&self) {
        self.mailbox.lock().unwrap().started = true;
        wake(&self.wake);
    }

    pub(crate) fn publish(&self, sequence: u64) {
        let mut packet = frame(sequence);
        packet.header.attachment = self.scope.attachment;
        packet.header.generation = self.scope.generation;
        let mut mailbox = self.mailbox.lock().unwrap();
        if !self.cancelled.load(Ordering::Acquire) {
            mailbox.push(AudioPacket::Pcm(packet), Instant::now());
        }
    }
    pub(crate) fn finish(&self) {
        self.release.send(()).unwrap();
        // SAFETY: the actor retains this exact test worker in its live Audio slot
        // until the next drain, which the caller performs only after this wait.
        let waited = unsafe { WaitForSingleObject(self.thread, 1000) };
        assert_eq!(waited, WAIT_OBJECT_0);
    }
}
impl Drop for TestCapture {
    fn drop(&mut self) {
        // A failed assertion still releases this test's own bounded worker.
        let _ = self.release.try_send(());
    }
}
impl Audio {
    /// Replace only the native capture worker. `Audio::start` still performs
    /// admission, allocates generation/grant, and installs its ordinary slot.
    pub(crate) fn test_starts(&mut self) -> mpsc::Receiver<TestCapture> {
        assert!(self.slots.is_empty() && self.test_starts.is_none());
        let (sender, receiver) = mpsc::sync_channel(MAX_CAPTURES);
        self.test_starts = Some(sender);
        receiver
    }

    pub(crate) fn test_capture(
        &mut self,
        connection: u64,
        attachment: u64,
        target: TrackedWindow,
    ) -> TestCapture {
        target.validate().unwrap();
        let generation = self.next;
        self.next += 1;
        let scope = Scope {
            profile: AudioProfile::Pcm,
            connection,
            attachment,
            generation,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Cancellation::new().unwrap();
        let mailbox = Arc::new(Mutex::new(Mailbox {
            started: true,
            ..Default::default()
        }));
        let (grant, _) = tokio::sync::watch::channel(true);
        let worker_grant = grant.clone();
        let (release, waiting) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let result = waiting.recv_timeout(Duration::from_secs(10));
            worker_grant.send_replace(false);
            result.context("test capture release")
        });
        let native_thread = HANDLE(thread.as_raw_handle());
        self.slots.insert(
            generation,
            Slot {
                scope,
                target: AudioTarget::Window(target.clone()),
                start_request: RequestId::new(71),
                stop_request: None,
                admitted: Arc::new(AtomicBool::new(false)),
                direct_sender: None,
                cancelled: cancelled.clone(),
                cancellation,
                grant,
                mailbox: mailbox.clone(),
                thread,
            },
        );
        TestCapture {
            scope,
            request: RequestId::new(71).unwrap(),
            target,
            mailbox,
            cancelled,
            wake: self.wake.clone(),
            release,
            thread: native_thread,
        }
    }
}

pub(super) struct Spawn {
    pub(super) scope: Scope,
    pub(super) request: RequestId,
    pub(super) target: TrackedWindow,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) mailbox: Arc<Mutex<Mailbox>>,
    pub(super) grant: tokio::sync::watch::Sender<bool>,
    pub(super) wake: Arc<OwnedHandle>,
}

impl Spawn {
    pub(super) fn start(
        self,
        starts: &mpsc::SyncSender<TestCapture>,
    ) -> Result<JoinHandle<Result<()>>> {
        let (release, waiting) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let result = waiting.recv_timeout(Duration::from_secs(10));
            self.grant.send_replace(false);
            result.context("test capture release")
        });
        let capture = TestCapture {
            scope: self.scope,
            request: self.request,
            target: self.target,
            mailbox: self.mailbox,
            cancelled: self.cancelled,
            wake: self.wake,
            release,
            thread: HANDLE(thread.as_raw_handle()),
        };
        // Never block the input actor even in this test substitute. A failed
        // send drops the capture control and releases only its bounded worker.
        starts
            .try_send(capture)
            .map_err(|_| anyhow::anyhow!("test capture receiver unavailable"))?;
        Ok(thread)
    }
}

#[test]
fn slicing_preserves_source_samples_and_uses_absolute_source_clock_offsets() {
    let pcm: Vec<_> = (0..(MAX_FRAMES * 2 + 1) as usize * 4)
        .map(|n| (n % 251) as u8)
        .collect();
    let mut sequence = 7;
    let result = anyremote_windows_audio_render::split_capture(
        scope().attachment,
        scope().generation,
        &mut sequence,
        &Packet {
            pcm: pcm.clone(),
            frames: MAX_FRAMES * 2 + 1,
            device_position: 130,
            qpc_100ns: 300,
            timestamp_valid: true,
            discontinuity: true,
            silent: false,
        },
    )
    .unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(
        result
            .iter()
            .flat_map(|f| f.pcm.clone())
            .collect::<Vec<_>>(),
        pcm
    );
    assert_eq!(
        result.iter().map(|f| f.header.frames).collect::<Vec<_>>(),
        [960, 960, 1]
    );
    assert_eq!(
        result
            .iter()
            .map(|f| f.header.qpc_100ns)
            .collect::<Vec<_>>(),
        [300, 200_300, 400_300]
    );
    assert_eq!(
        result
            .iter()
            .map(|f| f.header.device_position)
            .collect::<Vec<_>>(),
        [130, 1090, 2050]
    );
    assert_eq!(
        result
            .iter()
            .map(|f| f.header.discontinuity)
            .collect::<Vec<_>>(),
        [true, false, false]
    );
    assert_eq!(sequence, 10);
}

#[test]
fn invalid_source_time_stays_invalid_and_bad_packet_never_becomes_pcm() {
    let mut sequence = 1;
    let packet = Packet {
        pcm: vec![0; 3844],
        frames: 961,
        device_position: 0,
        qpc_100ns: u64::MAX,
        timestamp_valid: false,
        discontinuity: false,
        silent: true,
    };
    let result = anyremote_windows_audio_render::split_capture(
        scope().attachment,
        scope().generation,
        &mut sequence,
        &packet,
    )
    .unwrap();
    assert!(
        result
            .iter()
            .all(|f| !f.header.timestamp_valid && f.header.qpc_100ns == u64::MAX)
    );
    let bad = Packet {
        pcm: vec![0; 3],
        frames: 1,
        device_position: 0,
        qpc_100ns: 0,
        timestamp_valid: false,
        discontinuity: false,
        silent: false,
    };
    assert!(
        anyremote_windows_audio_render::split_capture(
            scope().attachment,
            scope().generation,
            &mut sequence,
            &bad
        )
        .is_err()
    );
}

#[test]
fn silence_gate_suppresses_idle_audio_keeps_hangover_tail_and_marks_resume_discontinuity() {
    let silent_packet = |flag: bool| Packet {
        pcm: vec![0; 480 * 4],
        frames: 480,
        device_position: 0,
        qpc_100ns: 1,
        timestamp_valid: true,
        discontinuity: false,
        silent: flag,
    };
    let active_packet = || Packet {
        pcm: vec![0x12; 480 * 4],
        frames: 480,
        device_position: 0,
        qpc_100ns: 1,
        timestamp_valid: true,
        discontinuity: false,
        silent: false,
    };

    let mut gate = SilenceGate::default();
    // Initial app silence (whether WASAPI sets AUDCLNT_BUFFERFLAGS_SILENT or all-zero PCM)
    // is suppressed immediately without opening any QUIC streams.
    assert_eq!(gate.admit(&silent_packet(true)), None);
    assert_eq!(gate.admit(&silent_packet(false)), None);

    // First non-silent packet resumes transmission and flags discontinuity.
    assert_eq!(
        gate.admit(&active_packet()),
        Some(GateDecision {
            resumed: true,
            force_silent: false,
        })
    );
    // Continuous sound stays seamless with discontinuity=false.
    assert_eq!(
        gate.admit(&active_packet()),
        Some(GateDecision {
            resumed: false,
            force_silent: false,
        })
    );

    // After sound stops, 200 ms (9600 frames = 20 x 480-frame packets) of
    // trailing silence pass through cleanly with `force_silent = true` so the
    // speaker buffer drains deterministically to zero.
    for _ in 0..20 {
        assert_eq!(
            gate.admit(&silent_packet(true)),
            Some(GateDecision {
                resumed: false,
                force_silent: true,
            })
        );
    }
    // Subsequent silence is suppressed again.
    assert_eq!(gate.admit(&silent_packet(true)), None);
    assert_eq!(gate.admit(&silent_packet(false)), None);

    // Sound starting again flags discontinuity for clean codec/playback resume.
    assert_eq!(
        gate.admit(&active_packet()),
        Some(GateDecision {
            resumed: true,
            force_silent: false,
        })
    );
    assert_eq!(
        gate.admit(&active_packet()),
        Some(GateDecision {
            resumed: false,
            force_silent: false,
        })
    );
}

#[test]
fn silence_gate_suppresses_wasapi_dither_noise_floor_and_admits_quiet_signal() {
    let packet_with_sample = |sample: i16| {
        let bytes = sample.to_le_bytes();
        let mut pcm = Vec::with_capacity(480 * 4);
        for i in 0..(480 * 2) {
            let s = if i % 4 == 0 {
                bytes
            } else if i % 4 == 1 {
                sample.saturating_neg().to_le_bytes()
            } else {
                [0, 0]
            };
            pcm.extend_from_slice(&s);
        }
        Packet {
            pcm,
            frames: 480,
            device_position: 0,
            qpc_100ns: 1,
            timestamp_valid: true,
            discontinuity: false,
            silent: false,
        }
    };

    let mut gate = SilenceGate::default();
    // ±1..±4 LSB TPDF dither from WASAPI AUTOCONVERTPCM stays suppressed.
    for dither in [0i16, 1, -1, 2, -2, 4, -4] {
        assert_eq!(gate.admit(&packet_with_sample(dither)), None);
    }

    // Real audio above the noise floor immediately opens the gate with discontinuity.
    assert_eq!(
        gate.admit(&packet_with_sample(5)),
        Some(GateDecision {
            resumed: true,
            force_silent: false,
        })
    );
    assert_eq!(
        gate.admit(&packet_with_sample(i16::MIN)),
        Some(GateDecision {
            resumed: false,
            force_silent: false,
        })
    );

    // After returning to ±1 LSB dither, drain the 200 ms hangover tail (forcing
    // deterministic silent zeros) then suppress.
    for _ in 0..20 {
        assert_eq!(
            gate.admit(&packet_with_sample(1)),
            Some(GateDecision {
                resumed: false,
                force_silent: true,
            })
        );
    }
    assert_eq!(gate.admit(&packet_with_sample(-1)), None);
}

#[test]
fn backlog_drops_oldest_and_marks_first_surviving_packet_not_an_unrelated_later_one() {
    let mut mailbox = Mailbox::default();
    let now = Instant::now();
    for seq in 1..=(QUEUED_PACKETS as u64 + 1) {
        mailbox.push(AudioPacket::Pcm(frame(seq)), now);
    }
    assert_eq!(mailbox.frames.len(), QUEUED_PACKETS);
    assert_eq!(mailbox.frames[0].frame.header().sequence, 2);
    assert!(mailbox.frames[0].frame.header().discontinuity);
    let expired_seq = QUEUED_PACKETS as u64 + 2;
    mailbox.push(AudioPacket::Pcm(frame(expired_seq)), now + PACKET_AGE);
    assert_eq!(mailbox.frames.len(), 1);
    assert_eq!(mailbox.frames[0].frame.header().sequence, expired_seq);
    assert!(mailbox.frames[0].frame.header().discontinuity);
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: own hidden fixture destroyed on its creating test thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

#[test]
fn stop_revokes_queued_delivery_immediately_but_waits_for_original_thread_exit() {
    // SAFETY: own hidden STATIC window, never shown, focused or sent input.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Audio lifetime fixture"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let mut audio = Audio::new().unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancellation = Cancellation::new().unwrap();
    let (grant, _) = tokio::sync::watch::channel(true);
    let worker_grant = grant.clone();
    let mut mailbox = Mailbox {
        started: true,
        ..Default::default()
    };
    mailbox.push(AudioPacket::Pcm(frame(1)), Instant::now());
    let (release, waiting) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        waiting.recv().unwrap();
        worker_grant.send_replace(false);
        Ok(())
    });
    audio.slots.insert(
        9,
        Slot {
            scope: scope(),
            target: AudioTarget::Window(target),
            start_request: RequestId::new(3),
            stop_request: None,
            admitted: Arc::new(AtomicBool::new(false)),
            direct_sender: None,
            cancelled,
            cancellation,
            grant,
            mailbox: Arc::new(Mutex::new(mailbox)),
            thread,
        },
    );
    let notices = audio.drain();
    assert!(matches!(notices[0], Notice::Started { request, .. } if request.get() == 3));
    let delivery = notices
        .into_iter()
        .find_map(|n| match n {
            Notice::Frame { delivery, .. } => Some(delivery),
            _ => None,
        })
        .unwrap();
    assert!(*delivery.allowed.borrow());
    assert!(
        audio.stop(5, RequestId::new(4).unwrap(), 8, 9).is_err(),
        "other connection cannot revoke this stream"
    );
    audio.stop(4, RequestId::new(4).unwrap(), 8, 9).unwrap();
    assert!(!*delivery.allowed.borrow());
    assert!(audio.drain().is_empty());
    assert!(!audio.is_empty(), "cancel is not native exit");
    let handle = HANDLE(audio.slots[&9].thread.as_raw_handle());
    release.send(()).unwrap();
    // SAFETY: the manager retains this exact fixture worker thread handle.
    assert_eq!(unsafe { WaitForSingleObject(handle, 1000) }, WAIT_OBJECT_0);
    let notices = audio.drain();
    assert!(matches!(
        &notices[..],
        [Notice::Stopped {
            start_request: None,
            stop_request: Some(request),
            result: Ok(()),
            ..
        }] if request.get() == 4
    ));
    assert!(audio.is_empty());
}

#[test]
fn admit_direct_flushes_pre_admission_frames_in_fifo_order_and_marks_expiry_gap() {
    // SAFETY: own hidden STATIC window, never shown or activated.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Direct audio handoff test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let mut audio = Audio::new().unwrap();
    let capture = audio.test_capture(4, 8, target);
    let generation = capture.scope.generation;
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let slot = audio.slots.get_mut(&generation).unwrap();
    slot.direct_sender = Some(DirectAudioTx::from_channel(tx));

    // Queue an expired packet followed by two fresh packets before admission.
    let now = Instant::now();
    {
        let mut mb = capture.mailbox.lock().unwrap();
        let mut p1 = frame(1);
        p1.header.generation = generation;
        mb.push(
            AudioPacket::Pcm(p1),
            now.checked_sub(PACKET_AGE + Duration::from_millis(50))
                .unwrap_or(now),
        );
        let mut p2 = frame(2);
        p2.header.generation = generation;
        mb.push(AudioPacket::Pcm(p2), now);
        let mut p3 = frame(3);
        p3.header.generation = generation;
        mb.push(AudioPacket::Pcm(p3), now);
    }

    // drain() must announce Started BEFORE flushing frames to direct_sender.
    let notices = audio.drain();
    assert!(matches!(&notices[..], [Notice::Started { .. }]));
    assert!(rx.try_recv().is_err());
    assert!(!audio.slots[&generation].admitted.load(Ordering::Acquire));

    // admit_direct() flushes surviving frames in FIFO order, marks the expiry
    // gap on the first surviving packet, and enables lock-free direct sends.
    audio.admit_direct(generation);
    assert!(audio.slots[&generation].admitted.load(Ordering::Acquire));
    let first = rx.try_recv().expect("first surviving packet");
    let second = rx.try_recv().expect("second surviving packet");
    assert!(rx.try_recv().is_err());
    match first.frame {
        AudioPacket::Pcm(pcm) => {
            assert_eq!(pcm.header.sequence, 2);
            assert!(pcm.header.discontinuity);
        }
        other => panic!("unexpected packet: {other:?}"),
    }
    match second.frame {
        AudioPacket::Pcm(pcm) => {
            assert_eq!(pcm.header.sequence, 3);
            assert!(!pcm.header.discontinuity);
        }
        other => panic!("unexpected packet: {other:?}"),
    }

    audio.cancel_matching(Some(4), Some(8));
    capture.finish();
    let _ = audio.drain();
    assert!(audio.is_empty());
}

#[test]
#[ignore = "real WASAPI activation of this test process only; no playback, microphone, user APP or visible window"]
fn own_process_loopback_stops_only_after_native_capture_and_original_thread_exit() {
    // SAFETY: own hidden STATIC window, never shown or activated.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Own-process loopback test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    assert_eq!(target.snapshot().unwrap().pid, std::process::id());
    let mut audio = Audio::new().unwrap();
    let generation = audio
        .start(
            4,
            RequestId::new(3).unwrap(),
            8,
            target,
            AudioProfile::Pcm,
            None,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut started = false;
    while !started {
        for notice in audio.drain() {
            match notice {
                Notice::Started { scope, request } => {
                    assert_eq!(scope.generation, generation);
                    assert_eq!(request.get(), 3);
                    started = true;
                }
                Notice::Stopped { result, .. } => {
                    panic!("real loopback ended before admission: {result:?}")
                }
                Notice::Frame { .. } => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "real WASAPI activation did not finish"
        );
        if !started {
            wait_owned_audio(&audio, deadline);
        }
    }
    audio
        .stop(4, RequestId::new(5).unwrap(), 8, generation)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut stopped = false;
    while !audio.is_empty() {
        for notice in audio.drain() {
            match notice {
                Notice::Stopped {
                    scope,
                    stop_request,
                    result,
                    ..
                } => {
                    assert_eq!(scope.generation, generation);
                    assert_eq!(stop_request.unwrap().get(), 5);
                    result.unwrap();
                    stopped = true;
                }
                _ => panic!("retired audio published a nonterminal notice"),
            }
        }
        assert!(
            Instant::now() < deadline,
            "real WASAPI cancellation did not release capture"
        );
        if !audio.is_empty() {
            wait_owned_audio(&audio, deadline);
        }
    }
    assert!(stopped);
}

#[test]
fn silence_gate_zeros_autoconvert_dither_hangover_packets_for_deterministic_silent_tail() {
    use anyremote_session::audio::OPUS_FRAMES;
    use anyremote_windows_audio_render::{AppDecoder, AppEncoder};

    let mut gate = SilenceGate::default();
    let mut enc = AppEncoder::new(1, 1, AudioProfile::Opus10).unwrap();
    let mut dec = AppDecoder::new(1, 1, AudioProfile::Opus10).unwrap();
    let now = Instant::now();

    // 1. Active loud packet opens the gate with `resumed = true, force_silent = false`.
    let loud_pcm: Vec<u8> = (0..OPUS_FRAMES as usize)
        .flat_map(|i| {
            let s = ((i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 12_000.0) as i16;
            [s, s].into_iter().flat_map(i16::to_le_bytes)
        })
        .collect();
    let loud = anyremote_windows_audio::Packet {
        pcm: loud_pcm,
        frames: OPUS_FRAMES,
        device_position: 0,
        qpc_100ns: 0,
        timestamp_valid: true,
        discontinuity: false,
        silent: false,
    };
    let d0 = gate.admit(&loud).expect("loud packet admitted");
    assert!(d0.resumed);
    assert!(!d0.force_silent);
    for (_, pkt) in enc.encode(&loud, now).unwrap() {
        let _ = dec.decode(pkt).unwrap();
    }

    // 2. WASAPI AUTOCONVERTPCM ±2 LSB dither (`silent = false`) during hangover
    //    must set `force_silent = true`, producing `header.silent = true` and exact 0s.
    let dither_pcm: Vec<u8> = (0..OPUS_FRAMES as usize)
        .flat_map(|i| {
            let s: i16 = if i % 2 == 0 { 2 } else { -2 };
            [s, -s].into_iter().flat_map(i16::to_le_bytes)
        })
        .collect();
    let mut hangover_count = 0usize;
    loop {
        let dither = anyremote_windows_audio::Packet {
            pcm: dither_pcm.clone(),
            frames: OPUS_FRAMES,
            device_position: 0,
            qpc_100ns: 0,
            timestamp_valid: true,
            discontinuity: false,
            silent: false,
        };
        let Some(dec_gate) = gate.admit(&dither) else {
            break;
        };
        assert!(!dec_gate.resumed);
        assert!(dec_gate.force_silent);
        let zeroed = anyremote_windows_audio::Packet {
            pcm: vec![0u8; dither.pcm.len()],
            silent: true,
            ..dither
        };
        for (_, pkt) in enc.encode(&zeroed, now).unwrap() {
            assert!(pkt.header().silent);
            let decoded = dec.decode(pkt).unwrap().unwrap();
            assert!(decoded.iter().all(|&b| b == 0));
        }
        hangover_count += 1;
    }
    assert_eq!(
        hangover_count,
        (SILENCE_HANGOVER_FRAMES / OPUS_FRAMES) as usize
    );
}

fn wait_owned_audio(audio: &Audio, deadline: Instant) {
    let handles = audio.wait_handles();
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(100) as u32;
    // SAFETY: only own capture worker/event handles and this test thread's queue.
    // No input is synthesized and no other thread's messages are dispatched.
    unsafe {
        MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut message = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
}
