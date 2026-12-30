//! An explicitly configured virtual-microphone ingress. Network data can never
//! choose an endpoint or create a route. Endpoint exit is observed independently
//! of revocation, which immediately rejects further PCM and clears queued data.
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    RequestId,
    audio::{AudioPacket, AudioProfile, PcmFrame, SESSION_MICROPHONE_ATTACHMENT},
};
use anyremote_windows_audio_render::{AppDecoder, AudioReorder, Endpoint, Playback};
use anyremote_windows_control::TrackedWindow;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
    UI::WindowsAndMessaging::{GW_OWNER, GetForegroundWindow, GetWindow},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub connection: u64,
    pub attachment: u64,
    pub generation: u64,
}

#[derive(Default)]
struct Ingress {
    revoked: bool,
    sequence: u64,
}
impl Ingress {
    fn admit(&mut self, scope: Scope, frame: &PcmFrame) -> Result<bool> {
        frame.validate()?;
        ensure!(!self.revoked, "microphone route was revoked");
        ensure!(
            frame.header.attachment == scope.attachment
                && frame.header.generation == scope.generation,
            "microphone packet belongs to another generation"
        );
        if frame.header.sequence <= self.sequence {
            return Ok(false);
        }
        self.sequence = frame.header.sequence;
        Ok(true)
    }
}

struct Shared {
    output: Playback,
    ingress: Mutex<Ingress>,
    target: TrackedWindow,
    family: RwLock<Vec<TrackedWindow>>,
    ready: AtomicBool,
}

struct SessionIngress {
    revoked: bool,
    first_packet_logged: bool,
    first_audible_logged: bool,
    reorder: AudioReorder,
    decoder: AppDecoder,
}

struct SessionShared {
    pipe: Arc<crate::loopback_rdp::AudioInputPipeClient>,
    ingress: Mutex<SessionIngress>,
}

#[derive(Clone)]
enum RouteBackend {
    Legacy(Arc<Shared>),
    Session(Arc<SessionShared>),
}

#[derive(Clone)]
pub(crate) struct Route {
    pub scope: Scope,
    backend: RouteBackend,
}
impl Route {
    /// Push any negotiated microphone packet (`ARA1` PCM or `ARO1`/`ARO2` Opus).
    pub(crate) fn push_packet(&self, packet: AudioPacket) -> Result<bool> {
        match &self.backend {
            RouteBackend::Legacy(_) => match packet {
                AudioPacket::Pcm(frame) => self.push(frame),
                AudioPacket::Opus { .. } => {
                    anyhow::bail!("legacy microphone endpoint requires PCM")
                }
            },
            RouteBackend::Session(shared) => {
                let mut ingress = shared
                    .ingress
                    .lock()
                    .map_err(|_| anyhow::anyhow!("session microphone ingress poisoned"))?;
                ensure!(!ingress.revoked, "session microphone route was revoked");
                let header = packet.header();
                ensure!(
                    header.attachment == self.scope.attachment
                        && header.generation == self.scope.generation,
                    "session microphone packet belongs to another generation"
                );
                let mut pushed_any = false;
                for ordered in ingress.reorder.push(packet) {
                    if let Some(pcm) = ingress.decoder.decode(ordered)? {
                        if !ingress.first_packet_logged || !ingress.first_audible_logged {
                            let peak = pcm
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|b| i16::from_le_bytes(*b).unsigned_abs())
                                .max()
                                .unwrap_or(0);
                            if !ingress.first_packet_logged {
                                ingress.first_packet_logged = true;
                                crate::diagnostic!(
                                    "session microphone first decoded packet: gen={} bytes={} peak={peak}",
                                    self.scope.generation,
                                    pcm.len()
                                );
                            }
                            if peak > 0 && !ingress.first_audible_logged {
                                ingress.first_audible_logged = true;
                                crate::diagnostic!(
                                    "session microphone first audible packet: gen={} peak={peak}",
                                    self.scope.generation
                                );
                            }
                        }
                        shared.pipe.send_pcm_48k_stereo(&pcm);
                        pushed_any = true;
                    }
                }
                Ok(pushed_any)
            }
        }
    }

    /// Invalid, retired or foreign identity never reaches WASAPI. Duplicate and
    /// reordered older packets are discarded without replaying audio.
    pub(crate) fn push(&self, frame: PcmFrame) -> Result<bool> {
        let RouteBackend::Legacy(shared) = &self.backend else {
            return self.push_packet(AudioPacket::Pcm(frame));
        };
        let mut ingress = shared
            .ingress
            .lock()
            .map_err(|_| anyhow::anyhow!("microphone ingress poisoned"))?;
        if !ingress.admit(self.scope, &frame)? {
            return Ok(false);
        }
        if !legacy_native_allowed(shared) {
            ingress.revoked = true;
            let _ = shared.output.stop();
            anyhow::bail!("microphone source lost native focus or lifetime");
        }
        // The same ingress lock serializes push with revoke. Playback::stop also
        // prevents an already cloned Route from queuing after this point.
        shared.output.push(&frame.pcm)?;
        Ok(true)
    }

    fn revoke(&self) {
        match &self.backend {
            RouteBackend::Legacy(shared) => {
                if let Ok(mut ingress) = shared.ingress.lock() {
                    ingress.revoked = true;
                }
                let _ = shared.output.stop();
            }
            RouteBackend::Session(shared) => {
                if let Ok(mut ingress) = shared.ingress.lock() {
                    ingress.revoked = true;
                }
                shared.pipe.reset();
            }
        }
    }

    fn live(&self) -> bool {
        match &self.backend {
            RouteBackend::Legacy(shared) => {
                shared.ingress.lock().is_ok_and(|ingress| !ingress.revoked)
            }
            RouteBackend::Session(shared) => {
                shared.ingress.lock().is_ok_and(|ingress| !ingress.revoked)
            }
        }
    }
}

fn legacy_native_allowed(shared: &Shared) -> bool {
    // Focus on the old Default desktop is insufficient during UAC/lock.
    // Reuse the existing read-only station/input-desktop admission check.
    if crate::broker_peer::ensure_default_desktop().is_err() || shared.target.validate().is_err() {
        return false;
    }
    // SAFETY: read-only query on this host's current input desktop.
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.0.is_null() {
        return false;
    }
    let Ok(family) = shared.family.read() else {
        return false;
    };
    if !family
        .iter()
        .any(|target| target.hwnd() == foreground && target.validate().is_ok())
    {
        return false;
    }
    let root = shared.target.hwnd();
    let mut current = foreground;
    for _ in 0..=16 {
        if current == root {
            return true;
        }
        // SAFETY: current is only read; an owner change cannot grant a window
        // outside the retained root chain merely because its PID matches.
        let Ok(owner) = (unsafe { GetWindow(current, GW_OWNER) }) else {
            return false;
        };
        if owner.0.is_null() || owner == current {
            return false;
        }
        current = owner;
    }
    false
}

/// Session-scoped microphone bridge backed by Session 0's `[MS-RDPEAI]`
/// `AUDIO_INPUT` DVC named pipe. Survives window focus switches and Full Desktop.
pub(crate) struct SessionMicrophone {
    pipe: Arc<crate::loopback_rdp::AudioInputPipeClient>,
    demand: Arc<AtomicBool>,
    last_broadcast_demand: bool,
    demand_event: Arc<OwnedHandle>,
    active: Option<Route>,
    next_generation: u64,
}

impl SessionMicrophone {
    pub(crate) fn connect(pipe_name: &str) -> Result<Self> {
        // SAFETY: creates an unnamed auto-reset event for waking the runtime on demand transitions.
        let raw = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: transfers ownership of the newly created kernel event handle once.
        let demand_event = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.0) });
        let demand = Arc::new(AtomicBool::new(false));
        let cb_demand = Arc::clone(&demand);
        let cb_event = Arc::clone(&demand_event);
        let pipe = Arc::new(crate::loopback_rdp::AudioInputPipeClient::connect(
            pipe_name,
            move |fmt| {
                cb_demand.store(fmt.is_some(), Ordering::Release);
                // SAFETY: cb_event keeps the kernel event handle valid for SetEvent.
                let _ = unsafe { SetEvent(HANDLE(cb_event.as_raw_handle())) };
            },
        )?);
        Ok(Self {
            pipe,
            demand,
            last_broadcast_demand: false,
            demand_event,
            active: None,
            next_generation: 1,
        })
    }

    pub(crate) fn wait_handle(&self) -> HANDLE {
        HANDLE(self.demand_event.as_raw_handle())
    }

    pub(crate) fn is_demanded(&self) -> bool {
        self.demand.load(Ordering::Acquire)
    }

    pub(crate) fn poll_demand_changed(&mut self) -> Option<bool> {
        let current = self.is_demanded();
        if current != self.last_broadcast_demand {
            self.last_broadcast_demand = current;
            Some(current)
        } else {
            None
        }
    }

    pub(crate) fn start(
        &mut self,
        connection: u64,
        profile: AudioProfile,
    ) -> Result<(u64, Route, Option<Scope>)> {
        let displaced = self.active.take().map(|old| {
            old.revoke();
            old.scope
        });
        let generation = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .context("session microphone generation exhausted")?;
        self.pipe.reset();
        let decoder = AppDecoder::new(SESSION_MICROPHONE_ATTACHMENT, generation, profile)?;
        let reorder = AudioReorder::for_profile(profile);
        let route = Route {
            scope: Scope {
                connection,
                attachment: SESSION_MICROPHONE_ATTACHMENT,
                generation,
            },
            backend: RouteBackend::Session(Arc::new(SessionShared {
                pipe: Arc::clone(&self.pipe),
                ingress: Mutex::new(SessionIngress {
                    revoked: false,
                    first_packet_logged: false,
                    first_audible_logged: false,
                    reorder,
                    decoder,
                }),
            })),
        };
        self.active = Some(route.clone());
        Ok((generation, route, displaced))
    }

    pub(crate) fn stop(&mut self, connection: u64, generation: u64) -> Result<()> {
        let active = self
            .active
            .as_ref()
            .context("session microphone is not active")?;
        ensure!(
            active.scope.connection == connection && active.scope.generation == generation,
            "session microphone belongs to another connection or generation"
        );
        if let Some(route) = self.active.take() {
            route.revoke();
        }
        Ok(())
    }

    pub(crate) fn cancel_connection(&mut self, connection: u64) -> Option<Scope> {
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.scope.connection == connection)
            && let Some(route) = self.active.take()
        {
            route.revoke();
            return Some(route.scope);
        }
        None
    }

    pub(crate) fn cancel_all(&mut self) -> Option<Scope> {
        self.active.take().map(|route| {
            route.revoke();
            route.scope
        })
    }
}

struct Slot {
    route: Route,
    shared: Arc<Shared>,
    request: Option<RequestId>,
    stop_request: Option<RequestId>,
    thread: JoinHandle<Result<()>>,
}

pub(crate) enum Notice {
    Started {
        request: RequestId,
        route: Route,
    },
    Stopped {
        scope: Scope,
        start_request: Option<RequestId>,
        stop_request: Option<RequestId>,
        result: Result<()>,
    },
}

pub(crate) struct Microphone {
    slot: Option<Slot>,
    next: u64,
    wake: Arc<OwnedHandle>,
}
impl Microphone {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: new unnamed auto-reset event, retained by manager and worker.
        let raw = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: transfer the newly created owned handle exactly once.
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.0) });
        Ok(Self {
            slot: None,
            next: 1,
            wake,
        })
    }
    pub(crate) fn wait_handles(&self) -> Vec<HANDLE> {
        std::iter::once(HANDLE(self.wake.as_raw_handle()))
            .chain(self.slot.iter().map(|s| HANDLE(s.thread.as_raw_handle())))
            .collect()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.slot.is_none()
    }
    pub(crate) fn scope(&self) -> Option<Scope> {
        self.slot.as_ref().map(|slot| slot.route.scope)
    }

    pub(crate) fn start(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        target: TrackedWindow,
        family: Vec<TrackedWindow>,
        endpoint: String,
    ) -> Result<()> {
        ensure!(
            self.slot.is_none(),
            "previous virtual microphone has not stopped"
        );
        ensure!(
            !endpoint.is_empty() && endpoint.len() <= 2048 && !endpoint.contains('\0'),
            "invalid locally configured virtual endpoint"
        );
        ensure!(
            !family.is_empty()
                && family.len() <= 16
                && family.iter().any(|member| member.id() == target.id()),
            "invalid microphone APP family"
        );
        let generation = self.next;
        self.next = self
            .next
            .checked_add(1)
            .context("microphone generation exhausted")?;
        let shared = Arc::new(Shared {
            output: Playback::new()?,
            ingress: Mutex::new(Ingress::default()),
            target,
            family: RwLock::new(family),
            ready: AtomicBool::new(false),
        });
        let route = Route {
            scope: Scope {
                connection,
                attachment,
                generation,
            },
            backend: RouteBackend::Legacy(Arc::clone(&shared)),
        };
        ensure!(
            legacy_native_allowed(&shared),
            "microphone target is not foreground"
        );
        let worker_route = route.clone();
        let worker_shared = Arc::clone(&shared);
        let wake = self.wake.clone();
        let thread = std::thread::Builder::new()
            .name("virtual-microphone".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        let target = &worker_shared.target;
                        let process = crate::native::ProcessLease::open(target.snapshot()?.pid)?;
                        crate::audio::native::same_logon(process.handle())?;
                        target.validate()?;
                        ensure!(
                            process.alive() && legacy_native_allowed(&worker_shared),
                            "microphone target changed during initialization"
                        );
                        worker_shared.output.run(Endpoint::Explicit(endpoint), || {
                            if worker_route.live() && legacy_native_allowed(&worker_shared) {
                                worker_shared.ready.store(true, Ordering::Release);
                                // SAFETY: the worker retains this event through notification.
                                let _ = unsafe { SetEvent(HANDLE(wake.as_raw_handle())) };
                            } else {
                                worker_route.revoke();
                            }
                        })
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("virtual microphone worker panicked")));
                worker_route.revoke();
                result
            })?;
        self.slot = Some(Slot {
            route,
            shared,
            request: Some(request),
            stop_request: None,
            thread,
        });
        Ok(())
    }

    pub(crate) fn stop(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        generation: u64,
    ) -> Result<()> {
        let slot = self.slot.as_mut().context("microphone route is retired")?;
        ensure!(
            slot.route.scope
                == (Scope {
                    connection,
                    attachment,
                    generation
                }),
            "microphone belongs to another attachment or generation"
        );
        ensure!(
            slot.stop_request.is_none(),
            "microphone stop already pending"
        );
        slot.stop_request = Some(request);
        slot.route.revoke();
        Ok(())
    }
    pub(crate) fn cancel_matching(&self, connection: Option<u64>, attachment: Option<u64>) {
        if let Some(slot) = &self.slot
            && connection.is_none_or(|c| c == slot.route.scope.connection)
            && attachment.is_none_or(|a| a == slot.route.scope.attachment)
        {
            slot.route.revoke();
        }
    }
    pub(crate) fn refresh(&self, family: Vec<TrackedWindow>) {
        if let Some(slot) = &self.slot {
            if let Ok(mut previous) = slot.shared.family.write() {
                *previous = family;
            }
            if !legacy_native_allowed(&slot.shared) {
                slot.route.revoke();
            }
        }
    }
    pub(crate) fn drain(&mut self) -> Vec<Notice> {
        let mut notices = Vec::new();
        if let Some(slot) = &mut self.slot {
            if slot.shared.ready.load(Ordering::Acquire)
                && slot.route.live()
                && let Some(request) = slot.request.take()
            {
                notices.push(Notice::Started {
                    request,
                    route: slot.route.clone(),
                });
            }
            if slot.thread.is_finished() {
                let slot = self.slot.take().expect("finished route retained");
                let result = slot
                    .thread
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("virtual microphone worker panicked")));
                notices.push(Notice::Stopped {
                    scope: slot.route.scope,
                    start_request: slot.request,
                    stop_request: slot.stop_request,
                    result,
                });
            }
        }
        notices
    }
}
impl Drop for Microphone {
    fn drop(&mut self) {
        self.cancel_matching(None, None);
    }
}

#[cfg(test)]
mod tests;
