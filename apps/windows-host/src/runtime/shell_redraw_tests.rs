//! Deferred REDRAW authority and delivery, independent of Explorer publication.
//! Actor cases run only on self-owned private non-input desktops. The single
//! injected StateChanged substitutes one read outcome, never a native identity;
//! subsequent successful publication uses the real retained target snapshot.
use super::*;
use crate::runtime::cleanup::tests::native_test_desktop;

fn recipients(hints: Vec<Hint>) -> Vec<(u64, HintKind)> {
    let mut recipients: Vec<_> = hints.into_iter().map(|h| (h.connection, h.kind)).collect();
    recipients.sort_by_key(|h| h.0);
    recipients
}

#[test]
fn deferred_icon_keeps_original_subscribers_and_is_observation_gated() {
    let mut m = model();
    directory(&mut m, 8, &[1]);
    m.receive(REDRAW, 10);
    m.receive(FLASH, 10);
    let pending = m.pending().remove(0);
    m.defer(&pending);
    directory(&mut m, 9, &[1]);
    for _ in 0..2 {
        assert!(m.pending().is_empty());
    }
    assert_eq!(m.roots.len(), 1);
    assert_eq!(m.roots[&10].redraw, pending.redraw);
    // Neither a same-observation refresh nor input revision alone is a retry.
    m.replace(1, 1, vec![registered(10, 1, 1, 9, 0)]).unwrap();
    assert!(m.pending().is_empty());
    m.replace(1, 2, vec![registered(10, 1, 1, 9, 0)]).unwrap();
    let ready = m.pending().remove(0);
    assert_eq!(ready.redraw, pending.redraw);
    assert_eq!(
        recipients(m.complete(&ready, 9)),
        [(7, HintKind::Icon), (8, HintKind::Icon)]
    );
    assert!(m.pending().is_empty());
    assert!(m.complete(&ready, 9).is_empty());
}

#[test]
fn a_genuine_later_redraw_has_its_own_subscribers_without_erasing_new_work() {
    let mut m = model();
    m.receive(REDRAW, 10);
    let old = m.pending().remove(0);
    m.defer(&old);
    directory(&mut m, 8, &[1]);
    m.receive(REDRAW, 10);
    let new = m.pending().remove(0);
    assert!(new.redraw > old.redraw);
    assert!(m.complete(&old, 1).is_empty());
    m.discard(&old); // a stale terminal callback cannot erase the new sequence
    assert_eq!(m.pending().len(), 1);
    assert_eq!(
        recipients(m.complete(&new, 1)),
        [(7, HintKind::Icon), (8, HintKind::Icon)]
    );
    assert!(m.pending().is_empty());
}

#[test]
fn recovery_never_replays_flash_or_grants_an_old_icon_to_a_new_app() {
    let mut m = model();
    m.receive(REDRAW, 10);
    m.receive(FLASH, 10);
    m.suspend();
    for _ in 0..2 {
        m.receive(FLASH, 10);
        m.suspend();
        assert!(m.pending().is_empty());
    }
    directory(&mut m, 8, &[1]);
    m.replace(1, 2, vec![registered(10, 1, 1, 2, 0)]).unwrap();
    assert_eq!(recipients(complete_pending(&mut m)), [(7, HintKind::Icon)]);

    m.receive(REDRAW, 10);
    let pending = m.pending().remove(0);
    m.defer(&pending);
    let mut replacement = window(1);
    replacement.app_id = 2;
    m.delivered(
        7,
        &ServerEvent::WindowChanged {
            root_translation: None,
            window: replacement,
        },
    );
    m.replace(1, 3, vec![registered(10, 1, 2, 3, 0)]).unwrap();
    assert!(complete_pending(&mut m).is_empty());
    m.receive(REDRAW, 10);
    assert_eq!(recipients(complete_pending(&mut m)), [(7, HintKind::Icon)]);
}

#[test]
fn terminal_failure_of_new_flash_also_retires_the_older_deferred_icon() {
    let mut m = model();
    m.receive(REDRAW, 10);
    let old = m.pending().remove(0);
    m.defer(&old);
    m.receive(FLASH, 10);
    let flash = m.pending().remove(0);
    assert!(flash.redraw.is_none());
    m.discard(&flash);
    m.replace(1, 2, vec![registered(10, 1, 1, 1, 0)]).unwrap();
    assert!(m.pending().is_empty());

    m.receive(REDRAW, 10);
    let old = m.pending().remove(0);
    m.defer(&old);
    m.receive(FLASH, 10);
    let flash = m.pending().remove(0);
    assert_eq!(
        recipients(m.complete(&flash, 1)),
        [(7, HintKind::Attention)]
    );
    m.replace(1, 3, vec![registered(10, 1, 1, 1, 0)]).unwrap();
    assert_eq!(recipients(complete_pending(&mut m)), [(7, HintKind::Icon)]);
}

#[test]
fn deferred_identity_epoch_removal_and_capacity_fences_remain_fail_closed() {
    for (epoch, roots) in [
        (2, vec![registered(10, 1, 1, 1, 0)]),
        (1, vec![registered(10, 2, 1, 1, 0)]),
        (1, vec![registered(10, 1, 2, 1, 0)]),
        (1, vec![registered(10, 1, 1, 1, 20)]),
        (1, vec![]),
    ] {
        let mut m = model();
        m.receive(REDRAW, 10);
        let pending = m.pending().remove(0);
        m.defer(&pending);
        m.replace(epoch, 2, roots).unwrap();
        assert!(m.pending().is_empty());
        assert!(m.complete(&pending, 1).is_empty());
    }
    let mut m = model();
    for _ in 0..2 {
        m.receive(REDRAW, 10);
        m.receive(REDRAW, 99); // unknown handles cannot allocate roots
    }
    assert_eq!(m.roots.len(), 1);
    assert_eq!(m.pending().len(), 1);
    let excessive = (1..=MAX_ROOTS + 1)
        .map(|id| registered(id, id as u64, 1, 1, 0))
        .collect();
    assert!(m.replace(1, 2, excessive).is_err());
    assert!(m.pending().is_empty());
}

#[test]
fn reentrant_flash_is_never_kept_after_an_uncertain_or_terminal_read() {
    for terminal in [false, true] {
        let mut m = model();
        m.receive(REDRAW, 10);
        let pending = m.pending().remove(0);
        m.receive(FLASH, 10); // callback arrives inside the source read
        if terminal {
            m.discard(&pending);
        } else {
            m.defer(&pending);
        }
        m.replace(1, 2, vec![registered(10, 1, 1, 1, 0)]).unwrap();
        let expected = if terminal {
            vec![]
        } else {
            vec![(7, HintKind::Icon)]
        };
        assert_eq!(recipients(complete_pending(&mut m)), expected);
    }
}

struct Fixture {
    runtime: Runtime,
    targets: [TrackedWindow; 2],
    marker: TrackedWindow,
    received: [mpsc::Receiver<Outbound>; 2],
    sources: [actor::Window; 3],
    foreground: HWND,
}
impl Fixture {
    fn new() -> Self {
        let sources = std::array::from_fn(|_| actor::Window::new());
        let (mut runtime, mut first, targets) =
            actor::runtime([sources[0].hwnd(), sources[1].hwnd()]);
        let marker = runtime.tracker.track(sources[2].hwnd()).unwrap();
        let (second_connection, mut second) = actor::connect(&mut runtime);
        actor::list(&mut runtime, 1, &mut first);
        actor::list(&mut runtime, second_connection, &mut second);
        // SAFETY: read-only foreground observation on the private desktop.
        let foreground = unsafe { GetForegroundWindow() };
        Self {
            runtime,
            targets,
            marker,
            received: [first, second],
            sources,
            foreground,
        }
    }
    fn signal(&self, kind: usize) {
        let observer = self.runtime.attention.as_ref().unwrap();
        let message = observer.shared.borrow().message;
        // SAFETY: pointer-free message only to our hidden observer with own source HWND.
        unsafe {
            SendMessageW(
                observer.hwnd,
                message,
                Some(WPARAM(kind)),
                Some(LPARAM(self.sources[0].hwnd().0 as isize)),
            )
        };
    }
    fn defer(&mut self) {
        let expected = self.targets[0].id();
        let mut reads = 0;
        self.runtime.announce_attention_with(|target| {
            assert_eq!(target.id(), expected);
            target.validate().unwrap();
            reads += 1;
            Err(anyremote_windows_control::Error::StateChanged)
        });
        assert_eq!(reads, 1, "one read per root, not per subscriber");
        self.assert_icons([0, 0]);
    }
    fn no_reads(&mut self) {
        self.runtime
            .announce_attention_with(|_| panic!("unchanged observation must not retry"));
    }
    fn state_event(&mut self) {
        // SAFETY: own source state only, no input, activation or placement write.
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                self.sources[0].hwnd(),
                false,
            );
        }
        native_test_desktop::state_change_marker(&self.runtime.tracker, &self.marker);
        settle(&mut self.runtime);
    }
    fn genuine_read(&mut self) -> usize {
        let expected = self.targets[0].id();
        let mut reads = 0;
        self.runtime.announce_attention_with(|target| {
            assert_eq!(target.id(), expected);
            reads += 1;
            target.snapshot()
        });
        reads
    }
    fn take(&mut self, index: usize) -> Vec<ServerEvent> {
        actor::drain(&mut self.received[index])
            .into_iter()
            .filter_map(|event| match event {
                ServerEvent::WindowChanged { window, .. } => {
                    let target = self
                        .targets
                        .iter()
                        .find(|target| target.id().value() == window.window_id)
                        .expect("directory change must belong to an authorized fixture root");
                    target.validate().unwrap();
                    assert_eq!(self.runtime.announced.get(&window.window_id), Some(&window));
                    None
                }
                event => Some(event),
            })
            .collect()
    }
    fn assert_icons(&mut self, counts: [usize; 2]) {
        for (index, count) in counts.into_iter().enumerate() {
            let events = self.take(index);
            assert_eq!(events.len(), count, "subscriber{index}: {events:?}");
            assert!(events.iter().all(|event| matches!(event, ServerEvent::WindowAssetChanged { window_id, kind: anyremote_session::WindowAssetKind::Icon } if *window_id == self.targets[0].id().value())));
        }
    }
    fn assert_input_free(&self) {
        assert_eq!(self.runtime.state.snapshot().lease, LeaseState::Available);
        assert!(self.runtime.state.snapshot().attachments.is_empty());
        assert!(self.runtime.active.is_none() && self.runtime.parallel.parked.is_empty());
        assert!(self.runtime.failed_clients.is_empty());
        // SAFETY: read-only, verifies no activation escaped the own fixture.
        assert_eq!(unsafe { GetForegroundWindow() }, self.foreground);
    }
}

#[test]
fn actor_one_failed_read_recovers_for_original_subscribers_without_shell_replay() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::actor_one_failed_read_recovers_for_original_subscribers_without_shell_replay"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let mut f = Fixture::new();
        f.signal(REDRAW);
        f.signal(FLASH);
        f.defer();
        let (late, mut received) = actor::connect(&mut f.runtime);
        actor::list(&mut f.runtime, late, &mut received);
        for _ in 0..2 {
            f.no_reads();
        }
        f.runtime.observation_recovery = Some(ObservationRecovery::new(Instant::now()));
        f.no_reads();
        f.signal(FLASH); // this later flash is also forbidden during suspension
        f.no_reads();
        f.state_event();
        assert_eq!(f.genuine_read(), 1);
        f.assert_icons([1, 1]);
        let late_events = actor::drain(&mut received);
        assert!(
            !late_events.is_empty(),
            "the real state change must reach the late directory subscriber"
        );
        assert!(late_events.iter().all(|event| matches!(event, ServerEvent::WindowChanged { window, .. } if window.window_id == f.targets[0].id().value() && !window.enabled)));
        f.no_reads();
        f.assert_icons([0, 0]);
        assert!(actor::drain(&mut received).is_empty());
        f.assert_input_free();
    });
}

// Native field polling can advance revisions after the hook marker. Run the
// ordinary observation loop to seal the catalog, without replaying any Shell
// notification or rewriting the actor's observed revision.
fn settle(runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        runtime.observe();
        assert!(runtime.catalog_fault.is_none());
        if runtime.observation_recovery.is_none() && runtime.observed == runtime.tracker.revision()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "catalog observation did not settle"
        );
        std::thread::yield_now();
    }
}

// Native negative cases need an actual stable fact, not a transient rejection
// that could mask the predicate under test. This bounded read-only fixture
// observation does not retry a Shell hint or any native mutation.
fn native_snapshot(target: &TrackedWindow) -> WindowSnapshot {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match target.snapshot() {
            Ok(snapshot) => return snapshot,
            Err(anyremote_windows_control::Error::StateChanged) if Instant::now() < deadline => {
                std::thread::yield_now()
            }
            result => panic!("own source did not become observable: {result:?}"),
        }
    }
}

#[test]
fn actor_ineligible_native_source_retires_deferred_work() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::actor_ineligible_native_source_retires_deferred_work"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        #[derive(Clone, Copy)]
        enum Change {
            Hidden,
            OwnerBeforeRead,
            OwnerReconciled,
            Closed,
        }
        for change in [
            Change::Hidden,
            Change::OwnerBeforeRead,
            Change::OwnerReconciled,
            Change::Closed,
        ] {
            let mut f = Fixture::new();
            f.signal(REDRAW);
            f.defer();
            // A newer Flash can be read while the older icon is gated. A
            // terminal native rejection must retire both, without icon replay.
            if !matches!(change, Change::OwnerReconciled) {
                f.signal(FLASH);
            }
            match change {
                Change::Hidden => {
                    // SAFETY: only our private, non-activating source is shown/hidden.
                    unsafe {
                        let _ = ShowWindow(f.sources[0].hwnd(), SW_SHOWNOACTIVATE);
                        let _ = ShowWindow(f.sources[0].hwnd(), SW_HIDE);
                    }
                }
                Change::OwnerBeforeRead | Change::OwnerReconciled => {
                    // SAFETY: establishes ownership only between our own two HWNDs.
                    unsafe {
                        SetWindowLongPtrW(
                            f.sources[0].hwnd(),
                            GWLP_HWNDPARENT,
                            f.sources[1].hwnd().0 as isize,
                        )
                    };
                }
                Change::Closed => f.sources[0].close(),
            }
            if matches!(change, Change::OwnerReconciled) {
                assert_eq!(
                    native_snapshot(&f.targets[0]).owner,
                    Some(f.sources[1].hwnd())
                );
                f.runtime.observed = 0;
                settle(&mut f.runtime);
                let member = &f.runtime.catalog.members[&f.targets[0].id().value()];
                assert_eq!(
                    member.role,
                    WindowRole::Independent,
                    "explicit root grant is still independent"
                );
                assert_eq!(member.snapshot.owner, Some(f.sources[1].hwnd()));
                f.no_reads(); // scope changed before admission, not a read error
            } else {
                let mut reads = 0;
                f.runtime.announce_attention_with(|target| {
                    reads += 1;
                    if matches!(change, Change::Closed) {
                        assert!(target.validate().is_err());
                        let result = target.snapshot();
                        assert!(matches!(
                            result,
                            Err(anyremote_windows_control::Error::StaleTarget)
                        ));
                        return result;
                    }
                    let current = native_snapshot(target);
                    if matches!(change, Change::Hidden) {
                        assert!(!current.visible && !current.minimized);
                    } else {
                        assert_eq!(current.owner, Some(f.sources[1].hwnd()));
                    }
                    Ok(current)
                });
                assert_eq!(
                    reads, 1,
                    "actual native terminal eligibility must be checked"
                );
            }
            f.assert_icons([0, 0]);
            if !matches!(change, Change::Closed) {
                f.runtime.observed = 0;
                settle(&mut f.runtime);
            }
            if matches!(change, Change::Hidden) {
                f.assert_icons([0, 0]); // Validate the preceding sealed stage before advancing it.
                // A real hook can invalidate the other authorized root even
                // while all of its native fields stay unchanged. Seal that
                // directory observation without another Shell hint or input.
                let sibling = f.targets[1].id().value();
                let mut expected = f.runtime.announced[&sibling].clone();
                let previous = expected.geometry.input_revision;
                native_test_desktop::location_marker(&f.runtime.tracker, &f.targets[1]);
                settle(&mut f.runtime);
                let actual = &f.runtime.announced[&sibling];
                assert!(actual.geometry.input_revision > previous);
                expected.geometry.input_revision = actual.geometry.input_revision;
                assert_eq!(&expected, actual);
            }
            f.no_reads();
            f.assert_icons([0, 0]);
            f.assert_input_free();
        }
    });
}

#[test]
fn actor_revocation_epoch_and_expired_observation_recovery_clear_deferred_work() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::actor_revocation_epoch_and_expired_observation_recovery_clear_deferred_work"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        #[derive(Clone, Copy)]
        enum Fence {
            Authority,
            DesktopEpoch,
            ExpiredRecovery,
        }
        for scenario in [
            Fence::Authority,
            Fence::DesktopEpoch,
            Fence::ExpiredRecovery,
        ] {
            let mut f = Fixture::new();
            f.signal(REDRAW);
            f.defer();
            let mut other_tracker = None;
            match scenario {
                Fence::Authority => {
                    assert!(
                        f.runtime
                            .authority
                            .revoke(anyremote_session::WindowsSessionReason::ExplicitReturn)
                            .unwrap()
                    );
                }
                Fence::DesktopEpoch => {
                    f.runtime
                        .input_desktop
                        .test_set_state(anyremote_session::InputDesktopState::DefaultActive);
                    let changed = f.runtime.input_desktop.recheck(true).unwrap().unwrap();
                    f.runtime.desktop_ready_revision = Some(changed.revision);
                    assert!(f.runtime.ordinary_desktop_ready());
                    f.runtime.refresh_attention();
                }
                Fence::ExpiredRecovery => {
                    // A second tracker's live identity cannot be discovered by
                    // Runtime's tracker. This produces a genuine StateChanged
                    // after the existing recovery budget, without a UI action.
                    let tracker = WindowTracker::new().unwrap();
                    let foreign = tracker.track(f.sources[2].hwnd()).unwrap();
                    f.runtime.catalog.authorize(foreign, false).unwrap();
                    other_tracker = Some(tracker);
                    f.runtime.observation_recovery = Some(ObservationRecovery::new(
                        Instant::now() - Duration::from_secs(2),
                    ));
                    f.runtime.observe();
                    assert!(f.runtime.catalog_fault.is_some());
                }
            }
            f.no_reads();
            let shared = &f.runtime.attention.as_ref().unwrap().shared;
            assert!(shared.borrow_mut().model.pending().is_empty());
            for received in &mut f.received {
                let events = actor::drain(received);
                if matches!(scenario, Fence::ExpiredRecovery) {
                    assert!(matches!(
                        events.as_slice(),
                        [ServerEvent::Fault {
                            attachment: None,
                            ..
                        }]
                    ));
                } else {
                    assert!(
                        events.is_empty(),
                        "unexpected authority side effect: {events:?}"
                    );
                }
            }
            f.assert_input_free();
            drop(other_tracker);
        }
    });
}

#[test]
fn actor_reentrant_redraw_and_coalesced_wake_preserve_only_genuine_new_work() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::actor_reentrant_redraw_and_coalesced_wake_preserve_only_genuine_new_work"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let mut f = Fixture::new();
        let observer = f.runtime.attention.as_ref().unwrap();
        let hwnd = observer.hwnd;
        let message = observer.shared.borrow().message;
        let source = f.sources[0].hwnd();
        for _ in 0..2 {
            f.signal(REDRAW);
        }
        let dispatch_wakes = || {
            let mut count = 0;
            let mut event = MSG::default();
            // SAFETY: consume only our observer's private WAKE, no user input
            // or messages belonging to another HWND/thread are dispatched.
            unsafe {
                while PeekMessageW(&mut event, Some(hwnd), WAKE, WAKE, PM_REMOVE).as_bool() {
                    count += 1;
                    assert!(count <= 1, "burst must coalesce to one queued wake");
                    DispatchMessageW(&event);
                }
            }
            count
        };
        assert_eq!(dispatch_wakes(), 1);
        f.defer();
        assert_eq!(dispatch_wakes(), 0, "defer must not wake itself");
        for _ in 0..2 {
            f.no_reads();
        }
        f.signal(REDRAW);
        assert_eq!(dispatch_wakes(), 1);
        let mut reads = 0;
        f.runtime.announce_attention_with(|target| {
            reads += 1;
            let result = target.snapshot();
            // SAFETY: genuine newer scalar notification to the own observer,
            // reentrant while this earlier source read is being completed.
            unsafe {
                SendMessageW(
                    hwnd,
                    message,
                    Some(WPARAM(REDRAW)),
                    Some(LPARAM(source.0 as isize)),
                )
            };
            result
        });
        assert_eq!(reads, 1);
        f.assert_icons([0, 0]);
        assert_eq!(
            dispatch_wakes(),
            1,
            "later genuine event must schedule its own wake"
        );
        assert_eq!(f.genuine_read(), 1);
        f.assert_icons([1, 1]);
        assert_eq!(dispatch_wakes(), 0);
        f.no_reads();
        f.assert_icons([0, 0]);
        f.assert_input_free();
    });
}
