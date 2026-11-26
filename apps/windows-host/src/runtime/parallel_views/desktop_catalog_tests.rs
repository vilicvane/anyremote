//! Catalog reconciliation with two real parked WindowStreams and native root
//! lifetimes. Media IPC is inert; no input controller, WGC or user desktop is used.
use super::*;
use crate::runtime::{cleanup::tests::broker_runtime, native_test_desktop};
use anyremote_windows_control::{DesktopSnapshot, Error, UnavailableWindow};
use windows::core::{BOOL, w};

#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmDisableIME(thread: u32) -> BOOL;
}

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: this is an ordinary root on this test's private non-input
        // desktop. No desktop switch, activation request or user HWND is used.
        Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("private catalog root"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                30,
                30,
                240,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: destroy only the fixture created on this exact UI thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn run(name: &str, body: impl FnOnce() + Send + 'static) {
    if native_test_desktop::isolated(&format!(
        "{}::{name}",
        module_path!().split_once("::").unwrap().1
    )) {
        return;
    }
    native_test_desktop::run(move || {
        // SAFETY: opt only this fresh UI thread out of IME before any WM_CREATE;
        // these fixtures have no text/input and must not leave IME helper HWNDs.
        assert!(unsafe { ImmDisableIME(0) }.as_bool());
        body();
    });
}

fn drain(events: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| match event {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}

fn settle(runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        // SAFETY: bounded dispatch on only this private fixture UI thread.
        unsafe {
            let mut message = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                DispatchMessageW(&message);
            }
        }
        runtime.observe();
        assert!(
            runtime.catalog_fault.is_none(),
            "{:?}",
            runtime.catalog_fault
        );
        let revision = runtime.tracker.revision();
        if runtime.observation_recovery.is_none()
            && runtime.observed == revision
            && runtime.observed_desktop_revision == runtime.desktop_catalog_revision()
        {
            return;
        }
        assert!(Instant::now() < deadline, "private catalog did not seal");
        runtime
            .tracker
            .wait_for_change(revision, Some(Duration::from_millis(10)))
            .unwrap();
    }
}

struct Fixture {
    runtime: Runtime,
    events: mpsc::Receiver<Outbound>,
    targets: [TrackedWindow; 2],
    identities: [anyremote_session::Attachment; 2],
}
impl Fixture {
    fn new(windows: [&Window; 2]) -> Self {
        let (mut runtime, peer, _, _) = broker_runtime(false, false);
        runtime.input_broker.take();
        drop(peer);
        runtime.state = SessionState::new(1).unwrap();
        let connection = runtime
            .state
            .connect("two parked catalog views".into())
            .unwrap();
        let (sender, events) = mpsc::channel(128);
        runtime.clients.get_mut(&connection).unwrap().events = sender.into();
        runtime.desktop_authorized = true;
        let targets = windows.map(|window| runtime.tracker.track(window.0).unwrap());
        settle(&mut runtime);
        let identities = std::array::from_fn(|index| {
            let target = &targets[index];
            let member = &runtime.catalog.members[&target.id().value()];
            assert_eq!(member.role, anyremote_session::WindowRole::Independent);
            assert_eq!(member.target.id(), target.id());
            let identity = runtime
                .state
                .attach(
                    connection,
                    ViewTarget::Window {
                        app_id: member.app_id,
                        window_id: target.id().value(),
                    },
                )
                .unwrap();
            let worker = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
            runtime.media_routes.add_test_worker(worker.clone());
            let members = runtime.catalog.family(target.id().value()).unwrap();
            let stream =
                WindowStream::new(identity.clone(), target, &members, worker.clone(), false)
                    .unwrap();
            runtime.media_routes.bind(identity.id, &worker).unwrap();
            runtime.parallel.parked.insert(
                identity.id,
                Passive {
                    identity: identity.clone(),
                    target: target.clone(),
                    previous: target.snapshot().unwrap(),
                    family_foreground: false,
                    stream,
                    epoch_floor: 0,
                },
            );
            identity
        });
        // A reachable state after the selected view has retired: these two
        // passive streams retain identities but have no native input owner.
        runtime.state.clear_selection(connection).unwrap();
        let mut fixture = Self {
            runtime,
            events,
            targets,
            identities,
        };
        drain(&mut fixture.events);
        fixture.assert_both_retained();
        fixture
    }

    fn assert_both_retained(&mut self) {
        assert!(self.runtime.catalog_fault.is_none());
        assert_eq!(self.runtime.view_count(), 2);
        assert_eq!(self.runtime.state.snapshot().attachments.len(), 2);
        for (target, identity) in self.targets.iter().zip(&self.identities) {
            target.validate().unwrap();
            assert!(self.runtime.catalog.is_desktop_member(target.id().value()));
            let member = &self.runtime.catalog.members[&target.id().value()];
            assert_eq!(member.target.id(), target.id());
            assert_eq!(member.target.hwnd(), target.hwnd());
            assert_eq!(member.app_id, identity.target.app_id().unwrap());
            assert_eq!(self.runtime.view(identity.id), Some(identity));
            assert_eq!(
                self.runtime.parallel.parked[&identity.id].target.id(),
                target.id()
            );
        }
        let events = drain(&mut self.events);
        assert!(
            !events.iter().any(|event| matches!(
                event,
                ServerEvent::AttachmentRetired { .. }
                    | ServerEvent::WindowClosed { .. }
                    | ServerEvent::AppClosed { .. }
                    | ServerEvent::Fault { .. }
            )),
            "a partial observation retired a real view: {events:?}"
        );
    }
}

#[test]
fn newer_native_notifications_preserve_both_root_identities_and_live_views() {
    run(
        "newer_native_notifications_preserve_both_root_identities_and_live_views",
        || {
            let windows = [Window::new(), Window::new()];
            let mut fixture = Fixture::new([&windows[0], &windows[1]]);
            fixture.runtime.observed = 0;
            fixture.runtime.observe_with(|tracker| {
                let snapshot = tracker.discover()?;
                for window in &snapshot.windows {
                    if fixture
                        .targets
                        .iter()
                        .any(|target| target.id() == window.target.id())
                    {
                        native_test_desktop::state_change_marker(tracker, &window.target);
                        let actual = window.target.snapshot()?;
                        assert!(actual.input_revision > window.snapshot.input_revision);
                        assert_eq!(actual.id, window.snapshot.id);
                        assert_eq!(actual.owner, window.snapshot.owner);
                        assert_eq!(actual.visible, window.snapshot.visible);
                        assert_eq!(actual.window, window.snapshot.window);
                    }
                }
                Ok(snapshot)
            });
            fixture.assert_both_retained();
            settle(&mut fixture.runtime);
            fixture.assert_both_retained();
        },
    );
}

#[test]
fn transient_missing_root_keeps_views_but_real_close_and_revocation_retire_them() {
    run(
        "transient_missing_root_keeps_views_but_real_close_and_revocation_retire_them",
        || {
            let first = Window::new();
            let second = Window::new();
            let mut fixture = Fixture::new([&first, &second]);
            fixture.runtime.observed = 0;
            fixture.runtime.observe_with(|tracker| {
                let mut snapshot: DesktopSnapshot = tracker.discover()?;
                let index = snapshot
                    .windows
                    .iter()
                    .position(|window| window.target.id() == fixture.targets[0].id())
                    .unwrap();
                let unavailable = snapshot.windows.remove(index);
                unavailable.target.validate()?;
                snapshot.unavailable.push(UnavailableWindow {
                    hwnd: unavailable.target.hwnd(),
                    z_order: unavailable.z_order,
                    error: Error::StateChanged,
                });
                Ok(snapshot)
            });
            assert!(fixture.runtime.observation_recovery.is_some());
            fixture.assert_both_retained();
            settle(&mut fixture.runtime);
            fixture.assert_both_retained();

            drop(first);
            assert!(fixture.targets[0].validate().is_err());
            settle(&mut fixture.runtime);
            assert_eq!(fixture.runtime.view_count(), 1);
            assert!(fixture.runtime.view(fixture.identities[0].id).is_none());
            assert_eq!(
                fixture.runtime.view(fixture.identities[1].id),
                Some(&fixture.identities[1])
            );
            let closed = drain(&mut fixture.events);
            assert_eq!(closed.iter().filter(|event| matches!(event, ServerEvent::AttachmentRetired { attachment, .. } if *attachment == fixture.identities[0].id)).count(), 1);
            assert!(!closed.iter().any(|event| matches!(event, ServerEvent::AttachmentRetired { attachment, .. } if *attachment == fixture.identities[1].id)));

            fixture.targets[1].validate().unwrap();
            fixture.runtime.desktop_authorized = false;
            settle(&mut fixture.runtime);
            fixture.targets[1].validate().unwrap();
            assert_eq!(fixture.runtime.view_count(), 0);
            assert!(fixture.runtime.state.snapshot().attachments.is_empty());
            let revoked = drain(&mut fixture.events);
            assert_eq!(revoked.iter().filter(|event| matches!(event, ServerEvent::AttachmentRetired { attachment, .. } if *attachment == fixture.identities[1].id)).count(), 1);
            assert!(
                !fixture
                    .runtime
                    .catalog
                    .members
                    .contains_key(&fixture.targets[1].id().value())
            );
        },
    );
}
