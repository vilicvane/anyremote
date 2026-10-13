//! Disposable process owning every WGC, compositor and codec resource.
use crate::{
    encoder_worker::EncoderWorker,
    family::Member,
    media_ipc::{self, Command, Event, SceneSpec, SurfaceSpec},
    media_stream::MediaStream,
    native,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{Geometry, WindowRole, media::VideoFrame};
use anyremote_windows_control::{TrackedWindow, WindowTracker};
use anyremote_windows_graphics::{Device, DevicePolicy};
use std::{
    collections::{HashMap, HashSet},
    io::{self, Stdout},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::*,
};

const WAKE: u32 = WM_APP + 42;
const COMMAND_CAPACITY: usize = 16;

#[derive(Clone)]
struct Output(Arc<Mutex<Stdout>>);
impl Output {
    fn event(&self, event: Event) -> Result<()> {
        media_ipc::write_event(&mut *self.0.lock().expect("media output poisoned"), &event)
    }

    /// The parent supervises synchronous WGC/driver calls independently from
    /// the encoder job. An idle capture never starts a supervision deadline.
    fn work<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.event(Event::Busy { active: true })?;
        let result = work();
        self.event(Event::Busy { active: false })?;
        result
    }
}

struct Configured {
    spec: SceneSpec,
    targets: HashMap<u64, TrackedWindow>,
    stream: Option<MediaStream>,
    invalidated: bool,
}
impl Configured {
    fn members(&mut self, tracker: &WindowTracker) -> Result<Vec<Member>> {
        let ids: HashSet<_> = self.spec.surfaces.iter().map(|s| s.window_id).collect();
        ensure!(
            ids.len() == self.spec.surfaces.len()
                && ids.contains(&self.spec.identity.window_id)
                && ids.len() <= 64
                && self
                    .spec
                    .surfaces
                    .iter()
                    .filter(|s| s.visible && !s.minimized)
                    .count()
                    <= crate::family::MAX_SURFACES,
            "invalid authorized capture identities"
        );
        self.targets.retain(|id, _| ids.contains(id));
        self.spec
            .surfaces
            .iter()
            .enumerate()
            .map(|(index, spec)| {
                let target = match self.targets.get(&spec.window_id) {
                    Some(target) => target.clone(),
                    None => {
                        let target = tracker.track(HWND(spec.hwnd as usize as *mut _))?;
                        self.targets.insert(spec.window_id, target.clone());
                        target
                    }
                };
                let snapshot = target.snapshot()?;
                if !spec.matches_native(&snapshot) {
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
                Ok(Member {
                    target,
                    snapshot,
                    app_id: self.spec.identity.app_id,
                    parent: None,
                    role: WindowRole::Independent,
                    z_order: index as u32,
                })
            })
            .collect()
    }

    fn remap(&self, frame: &mut VideoFrame) -> Result<()> {
        let by_child: HashMap<_, _> = self
            .spec
            .surfaces
            .iter()
            .map(|spec| {
                let child = self
                    .targets
                    .get(&spec.window_id)
                    .context("missing capture identity")?;
                Ok((child.id().value(), spec))
            })
            .collect::<Result<_>>()?;
        remap_frame(frame, &by_child)
    }
}

fn remap_frame(frame: &mut VideoFrame, by_child: &HashMap<u64, &SurfaceSpec>) -> Result<()> {
    let root = by_child
        .get(&frame.header.window_id)
        .context("unknown capture root")?;
    frame.header.window_id = root.window_id;
    parent_revisions(&mut frame.header.geometry, root);
    for surface in &mut frame.header.surfaces {
        let spec = by_child
            .get(&surface.window_id)
            .context("unknown capture surface")?;
        surface.window_id = spec.window_id;
        parent_revisions(&mut surface.geometry, spec);
    }
    Ok(())
}

fn parent_revisions(geometry: &mut Geometry, spec: &SurfaceSpec) {
    geometry.position_revision = spec.geometry.position_revision;
    geometry.layout_revision = spec.geometry.layout_revision;
    geometry.input_revision = spec.geometry.input_revision;
}

struct Worker {
    // Explicit shutdown drops captures, joins the encoder, then releases the
    // device while the owning native apartment still exists.
    configured: Option<Configured>,
    encoder: Option<EncoderWorker>,
    device: Option<Arc<Device>>,
    tracker: WindowTracker,
    output: Output,
    software: bool,
    diagnostics: bool,
    thread: u32,
}
impl Worker {
    fn initialize_media(&mut self) -> Result<()> {
        if self.device.is_none() {
            let device = Device::new(if self.software {
                DevicePolicy::Warp
            } else {
                DevicePolicy::Hardware
            })?;
            let output = self.output.clone();
            self.encoder = Some(EncoderWorker::new_supervised(
                device.clone(),
                self.software,
                self.thread,
                WAKE,
                self.diagnostics,
                move |attachment, active| {
                    output.event(if active {
                        Event::Encoding { attachment }
                    } else {
                        Event::Encoded { attachment }
                    })
                },
            )?);
            self.device = Some(device);
        }
        Ok(())
    }

    fn configure(&mut self, scene: Option<SceneSpec>) -> Result<()> {
        let Some(spec) = scene else {
            self.configured.take();
            return Ok(());
        };
        let previous = self.configured.take();
        let mut configured = match previous {
            Some(current) if current.spec.identity == spec.identity => current,
            _ => Configured {
                spec: spec.clone(),
                targets: HashMap::new(),
                stream: None,
                invalidated: false,
            },
        };
        configured.spec = spec;
        configured.invalidated = false;
        self.configured = Some(configured);
        let result = self.apply();
        self.handle_scene_result(result)
    }

    fn apply(&mut self) -> Result<()> {
        let members = self
            .configured
            .as_mut()
            .context("missing scene")?
            .members(&self.tracker)?;
        self.initialize_media()?;
        let configured = self.configured.as_mut().expect("configured above");
        if let Some(stream) = &mut configured.stream {
            stream.observe(configured.spec.revision, &members)?;
        } else {
            let target = configured
                .targets
                .get(&configured.spec.identity.window_id)
                .context("missing root")?;
            let mut identity = configured.spec.identity.clone();
            identity.window_id = target.id().value();
            configured.stream = Some(MediaStream::new(
                identity,
                configured.spec.revision,
                target,
                &members,
                self.device.as_ref().expect("initialized above").clone(),
                (self.thread, WAKE),
                self.diagnostics,
            )?);
        }
        Ok(())
    }

    fn handle_scene_result(&mut self, result: Result<()>) -> Result<()> {
        match result {
            Err(error) if scene_invalidated(&error) => {
                let configured = self
                    .configured
                    .as_mut()
                    .context("invalidation without a scene")?;
                if !configured.invalidated {
                    configured.invalidated = true;
                    self.output.event(Event::Invalidated {
                        attachment: configured.spec.identity.id,
                        revision: configured.spec.revision,
                    })?;
                }
                Ok(())
            }
            result => result,
        }
    }

    fn tick(&mut self) -> Result<()> {
        // Observe tracker failure even while no capture is attached. The auto-
        // reset event and native queue are the only scheduling inputs.
        self.tracker
            .wait_for_change(self.tracker.revision(), Some(Duration::ZERO))?;
        let result = self.capture();
        self.handle_scene_result(result)
    }

    fn capture(&mut self) -> Result<()> {
        let Some(encoder) = &self.encoder else {
            return Ok(());
        };
        let attachment = self.configured.as_ref().map(|scene| scene.spec.identity.id);
        let completion = encoder.take(attachment)?;
        let Some(configured) = &mut self.configured else {
            return Ok(());
        };
        if configured.invalidated {
            if let (Some(stream), Some(completion)) = (&mut configured.stream, completion) {
                stream.discard_completion(completion);
            }
            return Ok(());
        }
        let members = match configured.members(&self.tracker) {
            Ok(members) => members,
            Err(error) => {
                if let (Some(stream), Some(completion)) = (&mut configured.stream, completion) {
                    stream.discard_completion(completion);
                }
                return Err(error);
            }
        };
        let Some(stream) = &mut configured.stream else {
            return Ok(());
        };
        if let Err(error) = stream.observe(configured.spec.revision, &members) {
            if let Some(completion) = completion {
                stream.discard_completion(completion);
            }
            return Err(error);
        }
        if let Some(completion) = completion
            && let Some((revision, mut frame)) = stream.complete(completion)?
        {
            configured.remap(&mut frame)?;
            self.output.event(Event::Frame {
                revision,
                frame: Box::new(frame),
            })?;
        }
        configured
            .stream
            .as_mut()
            .expect("stream above")
            .poll(encoder)
    }

    fn shutdown(&mut self) -> Result<()> {
        self.configured.take();
        if let Some(mut encoder) = self.encoder.take() {
            encoder.shutdown()?;
        }
        self.device.take();
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<bool> {
        match command {
            Command::Configure { operation, scene } => {
                self.configure(scene)?;
                self.output.event(Event::Applied { operation })?;
            }
            Command::Credit {
                attachment,
                delivered,
            } => {
                if let Some(configured) = &mut self.configured
                    && configured.spec.identity.id == attachment
                    && let Some(stream) = &mut configured.stream
                {
                    stream.sent(delivered);
                }
            }
            Command::Keyframe { attachment } => {
                if let Some(configured) = &mut self.configured
                    && configured.spec.identity.id == attachment
                    && let Some(stream) = &mut configured.stream
                {
                    stream.request_keyframe();
                }
            }
            Command::Shutdown { operation } => {
                self.shutdown()?;
                self.output.event(Event::Applied { operation })?;
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn scene_invalidated(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<anyremote_windows_control::Error>(),
        Some(
            anyremote_windows_control::Error::StateChanged
                | anyremote_windows_control::Error::StaleTarget
        )
    ) || error
        .downcast_ref::<anyremote_windows_capture::Error>()
        .is_some_and(|error| error.kind() == anyremote_windows_capture::ErrorKind::SourceClosed)
}

pub(crate) fn run(software: bool, diagnostics: bool) -> Result<()> {
    let output = Output(Arc::new(Mutex::new(io::stdout())));
    // The parent can place this process in its job before authorizing native work.
    output.event(Event::Ready)?;
    let result = run_inner(software, diagnostics, &output);
    if let Err(error) = &result {
        let _ = output.event(Event::Failed {
            message: format!("{error:#}"),
        });
    }
    result
}

fn run_inner(software: bool, diagnostics: bool, output: &Output) -> Result<()> {
    let (_apartment, _pixels, tracker, thread) = output.work(|| {
        let apartment = native::Apartment::new()?;
        let pixels = native::PhysicalPixels::new()?;
        // SAFETY: this is the current native worker thread; creating its queue
        // precedes all cross-thread wake notifications.
        let thread = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        Ok((apartment, pixels, WindowTracker::new()?, thread))
    })?;
    let (sender, commands) = mpsc::sync_channel(COMMAND_CAPACITY);
    std::thread::Builder::new()
        .name("media-command-reader".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            loop {
                let command = media_ipc::read_command(&mut input);
                let failed = command.is_err();
                if sender.send(command).is_err() {
                    break;
                }
                native::wake_thread(thread, WAKE);
                if failed {
                    break;
                }
            }
        })?;
    let mut worker = Worker {
        configured: None,
        encoder: None,
        device: None,
        tracker,
        output: output.clone(),
        software,
        diagnostics,
        thread,
    };
    loop {
        let result = output.work(|| {
            // SAFETY: dispatches this thread's WGC messages only; it owns no input HWND.
            unsafe {
                let mut message = MSG::default();
                for _ in 0..64 {
                    if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    ensure!(message.message != WM_QUIT, "media native loop stopped");
                    DispatchMessageW(&message);
                }
            }
            for _ in 0..COMMAND_CAPACITY {
                match commands.try_recv() {
                    Ok(command) => {
                        if !worker.command(command?)? {
                            return Ok(false);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        anyhow::bail!("media command pipe closed")
                    }
                }
            }
            worker.tick()?;
            Ok(true)
        });
        match result {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => {
                // Report before any fallible native teardown: dropping a closed
                // WGC session itself can hang and is supervised by the parent.
                let _ = output.event(Event::Failed {
                    message: format!("{error:#}"),
                });
                return Err(error);
            }
        }
        // SAFETY: tracker owns this auto-reset handle until after the loop. No
        // timer is needed for static windows; pipes and capture callbacks wake it.
        let waited = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[worker.tracker.change_event()]),
                u32::MAX,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if waited == WAIT_FAILED {
            let error = anyhow::Error::from(windows::core::Error::from_thread());
            let _ = output.event(Event::Failed {
                message: format!("{error:#}"),
            });
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remapping_revisions_preserves_child_measured_physical_geometry() {
        let mut measured = Geometry {
            position_revision: 1,
            layout_revision: 2,
            input_revision: 3,
            window: [-1400, -40, -700, 500],
            client: [-1392, -10, -708, 492],
            capture_origin: [-1520, -80],
        };
        let mut parent_geometry = measured.clone();
        parent_geometry.position_revision = 101;
        parent_geometry.layout_revision = 102;
        parent_geometry.input_revision = 103;
        // Do not replace real child geometry with parent's assumptions. The
        // parent must be able to detect a native movement while IPC was in flight.
        parent_geometry.window[0] = -1390;
        parent_geometry.capture_origin = [0, 0];
        let spec = SurfaceSpec {
            window_id: 5,
            hwnd: 9,
            pid: 7,
            thread_id: 8,
            geometry: parent_geometry,
            dpi: 192,
            visible: true,
            enabled: true,
            minimized: false,
            foreground: true,
        };
        parent_revisions(&mut measured, &spec);
        assert_eq!(
            (
                measured.position_revision,
                measured.layout_revision,
                measured.input_revision
            ),
            (101, 102, 103)
        );
        assert_eq!(measured.window, [-1400, -40, -700, 500]);
        assert_eq!(measured.client, [-1392, -10, -708, 492]);
        assert_eq!(measured.capture_origin, [-1520, -80]);
    }
}
