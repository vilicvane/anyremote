//! Real placement writes/readback on two self-owned visible roots on a private
//! non-input desktop. No input controller, display scaling, capture, desktop
//! switch or user's window is involved. Only same-epoch cleanup permission is
//! supplied explicitly; every target identity and placement operation is native.
use super::*;
use crate::runtime::cleanup::tests::{broker_runtime, native_test_desktop};
use std::{sync::mpsc as channel, thread};
use windows::{
    Win32::{
        Foundation::HWND,
        System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
    },
    core::w,
};

const BUDGET: Duration = Duration::from_secs(5);

fn isolated(name: &str) -> bool {
    native_test_desktop::isolated(&format!("runtime::viewport::parked::tests::{name}"))
}

struct Permission;
impl Permission {
    fn new(allowed: bool) -> Self {
        assert_eq!(TEST_PLACEMENT_PERMISSION.replace(Some(allowed)), None);
        Self
    }
}
impl Drop for Permission {
    fn drop(&mut self) {
        TEST_PLACEMENT_PERMISSION.set(None);
    }
}

enum UiCommand {
    Resize(usize, TrackedWindow, [u32; 2], channel::SyncSender<()>),
    Move(usize, [i32; 2], channel::SyncSender<()>),
    Pump(channel::SyncSender<()>),
    Close(usize, channel::SyncSender<()>),
    Mode(usize, SHOW_WINDOW_CMD, channel::SyncSender<()>),
}

struct Ui {
    windows: [HWND; 2],
    commands: Option<channel::Sender<UiCommand>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Ui {
    fn new() -> Self {
        // SAFETY: the enclosing fixture retains this private desktop until the
        // UI thread has joined. Only that new thread changes its own desktop.
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
        let (commands, received) = channel::channel();
        let (created, ready) = channel::sync_channel(1);
        let thread = thread::spawn(move || {
            // SAFETY: fresh thread, no UI yet; handle is retained by TestDesktop.
            unsafe { SetThreadDesktop(HDESK(desktop as *mut _)).unwrap() };
            let _pixels = native::PhysicalPixels::new().unwrap();
            let mut windows = [(380, 260), (530, 350)].map(|(width, height)| {
                // SAFETY: self-owned roots are visible only on the private,
                // non-input desktop, with explicit no-activation extended style.
                unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                        w!("STATIC"),
                        w!("AnyRemote private parked placement fixture"),
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        50,
                        70,
                        width,
                        height,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap()
                }
            });
            created
                .send(windows.map(|window| window.0 as usize))
                .unwrap();
            // This is deliberately a controlled UI queue. A posted asynchronous
            // restoration cannot execute until the test explicitly pumps it.
            while let Ok(command) = received.recv() {
                match command {
                    UiCommand::Move(index, [x, y], done) => {
                        // SAFETY: only this thread's own private fixture is moved.
                        unsafe {
                            SetWindowPos(
                                windows[index],
                                None,
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                            )
                            .unwrap();
                        }
                        done.send(()).unwrap();
                    }
                    UiCommand::Resize(index, target, size, done) => {
                        assert_eq!(target.hwnd(), windows[index]);
                        native::set_client_extent(&target, size).unwrap();
                        done.send(()).unwrap();
                    }
                    UiCommand::Pump(done) => {
                        pump();
                        done.send(()).unwrap();
                    }
                    UiCommand::Close(index, done) => {
                        // SAFETY: exact owned HWND, destroyed on its UI thread.
                        unsafe { DestroyWindow(windows[index]).unwrap() };
                        windows[index] = HWND::default();
                        done.send(()).unwrap();
                    }
                    UiCommand::Mode(index, mode, done) => {
                        // SAFETY: only this fixture's exact window on its own
                        // private, never-input desktop. No user's HWND is used.
                        let _ = unsafe { ShowWindow(windows[index], mode) };
                        done.send(()).unwrap();
                    }
                }
            }
            for window in windows {
                if !window.0.is_null() {
                    // SAFETY: remaining self-owned window, same creating thread.
                    unsafe { DestroyWindow(window).unwrap() };
                }
            }
        });
        let windows = ready
            .recv_timeout(BUDGET)
            .unwrap()
            .map(|value| HWND(value as *mut _));
        Self {
            windows,
            commands: Some(commands),
            thread: Some(thread),
        }
    }

    fn command(&self, make: impl FnOnce(channel::SyncSender<()>) -> UiCommand) {
        let (done, finished) = channel::sync_channel(1);
        self.commands.as_ref().unwrap().send(make(done)).unwrap();
        finished.recv_timeout(BUDGET).unwrap();
    }

    fn resize(&self, index: usize, target: &TrackedWindow, size: [u32; 2]) {
        self.command(|done| UiCommand::Resize(index, target.clone(), size, done));
    }
    fn pump(&self) {
        self.command(UiCommand::Pump);
    }
    fn close(&self, index: usize) {
        self.command(|done| UiCommand::Close(index, done));
    }
    fn mode(&self, index: usize, mode: SHOW_WINDOW_CMD) {
        self.command(|done| UiCommand::Mode(index, mode, done));
    }
}
impl Drop for Ui {
    fn drop(&mut self) {
        self.commands.take();
        self.thread.take().unwrap().join().unwrap();
    }
}

fn pump() {
    // SAFETY: dispatch only this fixture thread's own queue, bounded per call.
    unsafe {
        let mut message = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
}

fn observe<T>(mut read: impl FnMut() -> Result<T>) -> T {
    let deadline = Instant::now() + BUDGET;
    loop {
        pump();
        match read() {
            Ok(value) => return value,
            Err(error) if transient_observation(&error) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("private placement observation: {error:#}"),
        }
    }
}

fn snapshot(target: &TrackedWindow) -> WindowSnapshot {
    observe(|| Ok(target.snapshot()?))
}

fn source(target: &TrackedWindow) -> Source {
    observe(|| Source::capture(target, 0, false))
}

fn identity(id: u64, target: &TrackedWindow) -> anyremote_session::Attachment {
    anyremote_session::Attachment {
        id,
        connection_id: 1,
        target: ViewTarget::Window {
            app_id: 1,
            window_id: target.id().value(),
        },
    }
}

fn resized(source: &mut Source, ui: &Ui, index: usize, size: [u32; 2]) {
    observe(|| source.placement.prepare_resize(size));
    ui.resize(index, &source.target, size);
    let measured = snapshot(&source.target);
    assert_eq!([measured.client.width(), measured.client.height()], size);
    source
        .placement
        .resize_completed(Some(viewport_placement::PlacementGeometry {
            window: measured.window,
            client: measured.client,
            dpi: measured.dpi,
        }));
    observe(|| source.record_viewport_applied());
}

#[path = "mode_tests.rs"]
mod mode_tests;
#[path = "unwritten_tests.rs"]
mod unwritten_tests;
#[path = "work_area_tests.rs"]
mod work_area_tests;

fn runtime() -> Runtime {
    let (mut runtime, peer, _events, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    runtime.state = SessionState::new(1).unwrap();
    runtime.clients.clear();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    runtime
}

#[test]
fn two_root_placements_keep_exact_identity_across_park_and_select() {
    if isolated("two_root_placements_keep_exact_identity_across_park_and_select") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let ui = Ui::new();
    let tracker = WindowTracker::new().unwrap();
    let first = tracker.track(ui.windows[0]).unwrap();
    let second = tracker.track(ui.windows[1]).unwrap();
    assert_ne!(
        snapshot(&first).window.width(),
        snapshot(&second).window.width()
    );
    let mut viewport = Viewports {
        source: Some(source(&first)),
        ..Default::default()
    };
    assert!(viewport.park_placement(&identity(12, &second)).is_err());
    assert_eq!(viewport.source.as_ref().unwrap().target.id(), first.id());
    viewport.source.as_mut().unwrap().retiring = true;
    assert!(viewport.park_placement(&identity(11, &first)).is_err());
    assert!(viewport.parked.sources.is_empty());
    viewport.source.as_mut().unwrap().retiring = false;
    viewport.park_placement(&identity(11, &first)).unwrap();
    viewport.source = Some(source(&second));
    viewport.park_placement(&identity(12, &second)).unwrap();
    assert_eq!(viewport.parked.sources.len(), 2);
    // A failed native rebind can leave no selected source. Both strongly
    // retained placement owners remain available for later retirement.
    assert!(viewport.source.is_none());
    viewport.select_placement(11);
    assert_eq!(viewport.source.as_ref().unwrap().target.id(), first.id());
    assert_eq!(viewport.parked.sources[&12].target.id(), second.id());
    viewport.park_placement(&identity(11, &first)).unwrap();
    viewport.select_placement(12);
    assert_eq!(viewport.source.as_ref().unwrap().target.id(), second.id());
    assert_eq!(viewport.parked.sources[&11].target.id(), first.id());
}

#[test]
fn closing_parked_root_retires_only_its_placement() {
    if isolated("closing_parked_root_retires_only_its_placement") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let mut runtime = runtime();
    let first = runtime.tracker.track(ui.windows[0]).unwrap();
    let second = runtime.tracker.track(ui.windows[1]).unwrap();
    runtime.viewport.source = Some(source(&first));
    runtime
        .viewport
        .park_placement(&identity(11, &first))
        .unwrap();
    runtime.viewport.source = Some(source(&second));
    let selected_before = snapshot(&second);
    ui.close(0);
    assert!(first.validate().is_err());
    assert_eq!(runtime.retire_parked_placement(11), CleanupResult::Complete);
    assert!(!runtime.viewport.parked_cleanup_pending());
    assert!(!runtime.viewport.parked.sources.contains_key(&11));
    assert_eq!(
        runtime.viewport.source.as_ref().unwrap().target.id(),
        second.id()
    );
    assert_eq!(snapshot(&second).window, selected_before.window);
    assert_eq!(snapshot(&second).client, selected_before.client);
}

#[test]
fn posted_restore_keeps_owner_past_deadline_and_terminal_cleanup_until_native_readback() {
    if isolated(
        "posted_restore_keeps_owner_past_deadline_and_terminal_cleanup_until_native_readback",
    ) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let mut runtime = runtime();
    let first = runtime.tracker.track(ui.windows[0]).unwrap();
    let second = runtime.tracker.track(ui.windows[1]).unwrap();
    let original = snapshot(&first);
    let mut parked = source(&first);
    resized(&mut parked, &ui, 0, [640, 420]);
    runtime.viewport.source = Some(parked);
    runtime
        .viewport
        .park_placement(&identity(11, &first))
        .unwrap();
    let mut selected = source(&second);
    resized(&mut selected, &ui, 1, [710, 450]);
    runtime.viewport.source = Some(selected);
    let selected_before = snapshot(&second);
    assert!(matches!(
        runtime.retire_parked_placement(11),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(
        snapshot(&first).client.width(),
        640,
        "posting is not native completion"
    );
    assert!(runtime.viewport.parked_cleanup_pending());
    runtime.viewport.parked.recovery = Some(ObservationRecovery::new(
        Instant::now() - Duration::from_secs(2),
    ));
    assert!(matches!(
        runtime.advance_parked_placements(true),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(runtime.viewport.parked.deadline(), None);
    assert!(runtime.viewport.parked.sources.contains_key(&11));
    assert!(matches!(
        runtime.poll_terminal_cleanup(false),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(snapshot(&second).window, selected_before.window);
    assert_eq!(snapshot(&second).client, selected_before.client);

    ui.pump();
    let restored = snapshot(&first);
    assert_eq!(restored.window, original.window);
    assert_eq!(restored.client, original.client);
    assert_eq!(
        runtime.advance_parked_placements(false),
        CleanupResult::Complete
    );
    assert!(!runtime.viewport.parked.sources.contains_key(&11));
    assert!(!runtime.viewport.parked_cleanup_pending());
    assert_eq!(
        runtime.viewport.source.as_ref().unwrap().target.id(),
        second.id()
    );
    assert_eq!(snapshot(&second).window, selected_before.window);
    assert_eq!(snapshot(&second).client, selected_before.client);
    assert_eq!(
        runtime.poll_terminal_cleanup(false),
        CleanupResult::Complete
    );
}

#[test]
fn unknown_cleanup_epoch_retains_owner_but_confirmed_loss_relinquishes_without_writing() {
    if isolated(
        "unknown_cleanup_epoch_retains_owner_but_confirmed_loss_relinquishes_without_writing",
    ) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let ui = Ui::new();
    let mut runtime = runtime();
    let first = runtime.tracker.track(ui.windows[0]).unwrap();
    let second = runtime.tracker.track(ui.windows[1]).unwrap();
    let mut parked = source(&first);
    resized(&mut parked, &ui, 0, [640, 420]);
    runtime.viewport.source = Some(parked);
    runtime
        .viewport
        .park_placement(&identity(11, &first))
        .unwrap();
    runtime.viewport.source = Some(source(&second));
    let before = [snapshot(&first), snapshot(&second)];
    // The inert Authority deliberately has no placement grant. Unknown cannot
    // authorize a native write or be mistaken for a confirmed ended epoch.
    assert_eq!(TEST_PLACEMENT_PERMISSION.get(), None);
    assert!(matches!(
        runtime.retire_parked_placement(11),
        CleanupResult::Pending { .. }
    ));
    assert!(runtime.viewport.parked.sources.contains_key(&11));
    ui.pump();
    assert_eq!(snapshot(&first).window, before[0].window);
    assert_eq!(snapshot(&second).window, before[1].window);
    let _permission = Permission::new(false);
    assert_eq!(
        runtime.advance_parked_placements(true),
        CleanupResult::Complete
    );
    assert!(!runtime.viewport.parked.sources.contains_key(&11));
    assert_eq!(
        runtime.viewport.source.as_ref().unwrap().target.id(),
        second.id()
    );
    ui.pump();
    assert_eq!(snapshot(&first).window, before[0].window);
    assert_eq!(snapshot(&second).window, before[1].window);
}

#[test]
fn relocation_worker_moves_and_restores_only_its_original_observed_window() {
    if isolated("relocation_worker_moves_and_restores_only_its_original_observed_window") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let ui = Ui::new();
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(ui.windows[0]).unwrap();
    let sibling = tracker.track(ui.windows[1]).unwrap();
    let untouched = snapshot(&sibling);
    let before = snapshot(&target);
    let mut worker = viewport_resize::Worker::new(0);
    let mut destination = before.window;
    let mut displays = anyremote_windows_control::DisplayTracker::new().unwrap();
    let screens = displays.refresh().unwrap();
    // SAFETY: read only the current monitor of this private fixture's root.
    let original_monitor = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromWindow(
            target.hwnd(),
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
        )
    };
    let other = screens
        .iter()
        .map(|s| s.snapshot().unwrap())
        .find(|s| s.monitor != original_monitor);
    let (dx, dy) = other.as_ref().map_or((90, 0), |screen| {
        (
            screen.bounds.left + 48 - before.window.left,
            screen.bounds.top + 64 - before.window.top,
        )
    });
    destination.left += dx;
    destination.right += dx;
    destination.top += dy;
    destination.bottom += dy;

    let mut place = |from: &WindowSnapshot, to| {
        worker.place(&target, from, to, None).unwrap();
        let deadline = Instant::now() + BUDGET;
        loop {
            ui.pump();
            pump();
            if let Some(result) = worker.try_complete() {
                return result;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
    };
    assert!(matches!(
        place(&before, destination),
        viewport_resize::Completion::Finished(Ok(_))
    ));
    let moved = snapshot(&target);
    assert_eq!(moved.window, destination);
    if let Some(other) = other {
        // SAFETY: same owned fixture, no enumeration of application windows.
        let observed = unsafe {
            windows::Win32::Graphics::Gdi::MonitorFromWindow(
                target.hwnd(),
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
            )
        };
        assert_eq!(observed, other.monitor);
        assert_eq!(moved.dpi, other.dpi[0]);
        eprintln!(
            "private root crossed two monitors at {} and {} DPI",
            before.dpi, moved.dpi
        );
    }
    // The original geometry cannot authorize a fresh move after an intervening placement.
    let stale = place(&before, before.window);
    assert!(
        matches!(stale, viewport_resize::Completion::Finished(Err(error)) if transient_observation(&error))
    );
    assert_eq!(snapshot(&target).window, destination);
    assert!(matches!(
        place(&moved, before.window),
        viewport_resize::Completion::Finished(Ok(_))
    ));
    let after = snapshot(&target);
    assert_eq!(
        (after.window, after.client, after.dpi),
        (before.window, before.client, before.dpi)
    );
    assert_eq!(snapshot(&sibling).window, untouched.window);
}
