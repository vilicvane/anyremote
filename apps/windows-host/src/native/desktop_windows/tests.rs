use super::*;
use crate::runtime::native_test_desktop;
use anyremote_windows_control::WindowTracker;
use std::time::{Duration, Instant};
use windows::{
    Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
    core::{BOOL, w},
};

#[path = "tests/revision.rs"]
mod revision;

#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmDisableIME(thread: u32) -> BOOL;
}

fn run(body: impl FnOnce() + Send + 'static) {
    native_test_desktop::run(move || {
        // SAFETY: only this fresh test UI thread, before its first WM_CREATE.
        // These tests do not use text input. Without this documented opt-out,
        // Windows may create a process-lived CicLoaderWndClass on the private
        // desktop; its helper thread prevents the final CloseDesktop.
        // https://learn.microsoft.com/windows/win32/api/imm/nf-imm-immdisableime
        assert!(unsafe { ImmDisableIME(0) }.as_bool());
        body();
    });
}

struct Fixture(HWND);
impl Fixture {
    fn new(style: WINDOW_STYLE, extended: WINDOW_EX_STYLE, owner: Option<HWND>) -> Self {
        // SAFETY: called only inside a fresh private non-input desktop thread;
        // these local STATIC fixtures never appear on or switch the input desktop.
        Self(unsafe {
            CreateWindowExW(
                extended,
                w!("STATIC"),
                w!("AnyRemote ordinary root fixture"),
                style,
                30,
                30,
                260,
                180,
                owner,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: destroy exactly this self-owned fixture on its creating thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn observed(tracker: &WindowTracker) -> (DesktopSnapshot, HashSet<u64>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let revision = tracker.revision();
        let attempt = tracker
            .discover()
            .map_err(anyhow::Error::from)
            .and_then(|snapshot| {
                // Discovery can succeed with an overlapping window read recorded
                // as a gap. These private-desktop fixtures need a complete
                // sample before asserting both eligible and ineligible roots.
                if snapshot
                    .unavailable
                    .iter()
                    .any(|gap| matches!(gap.error, Error::StateChanged))
                {
                    return Err(Error::StateChanged.into());
                }
                let ids = roots(tracker, &snapshot, |_| false)?;
                for window in &snapshot.windows {
                    if window.target.snapshot()?.input_revision != window.snapshot.input_revision {
                        return Err(Error::StateChanged.into());
                    }
                }
                Ok((snapshot, ids))
            });
        match attempt {
            Ok(value) => return value,
            Err(error)
                if error
                    .downcast_ref::<Error>()
                    .is_some_and(|e| matches!(e, Error::StateChanged)) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "fixture did not settle: {error:#}"
                );
                // Only a proved overlapping native observation is repeated; no
                // actions/writes are replayed and no eligibility error is hidden.
                tracker
                    .wait_for_change(revision, Some(Duration::from_millis(10)))
                    .unwrap();
            }
            Err(error) => panic!("ordinary root observation: {error:#}"),
        }
    }
}

fn selected(snapshot: &DesktopSnapshot, hwnd: HWND) -> &DiscoveredWindow {
    snapshot
        .windows
        .iter()
        .find(|w| w.target.hwnd() == hwnd)
        .unwrap_or_else(|| {
            panic!(
                "fixture window {hwnd:?} missing; gap: {:?}",
                snapshot
                    .unavailable
                    .iter()
                    .find(|gap| gap.hwnd == hwnd)
                    .map(|gap| &gap.error)
            )
        })
}

#[test]
fn ordinary_visible_and_minimized_roots_exclude_hidden_tool_and_owned_windows() {
    run(|| {
        let normal = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let hidden = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let tool = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WS_EX_TOOLWINDOW, None);
        let passive = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WS_EX_NOACTIVATE, None);
        let owned = Fixture::new(WS_POPUP | WS_VISIBLE, WINDOW_EX_STYLE(0), Some(normal.0));
        // SAFETY: zero-area unminimized proxy HWND (matching Shell_SystemDialogProxy) on private test desktop.
        let zero_sized = Fixture(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("zero-sized proxy"),
                WS_POPUP | WS_VISIBLE,
                30,
                30,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let (before, ids) = observed(&tracker);
        let target = selected(&before, normal.0).target.clone();
        assert_eq!(ids, HashSet::from([target.id().value()]));
        for hwnd in [hidden.0, tool.0, passive.0, owned.0, zero_sized.0] {
            assert!(!ids.contains(&selected(&before, hwnd).target.id().value()));
        }
        // SAFETY: minimize only this private desktop's own window, without activation.
        unsafe {
            let _ = ShowWindow(normal.0, SW_SHOWMINNOACTIVE);
        }
        let (after, ids) = observed(&tracker);
        let actual = selected(&after, normal.0);
        assert!(actual.snapshot.minimized && actual.snapshot.visible);
        assert_eq!(actual.target.id(), target.id());
        assert!(ids.contains(&target.id().value()));
    });
}

#[test]
fn native_cloaking_hides_an_otherwise_eligible_root() {
    run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (_, before) = observed(&tracker);
        assert_eq!(before.len(), 1);
        let cloak = BOOL(1);
        // SAFETY: change only this owned private desktop HWND's DWM cloak bit.
        unsafe {
            DwmSetWindowAttribute(
                fixture.0,
                DWMWA_CLOAK,
                (&cloak as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            )
            .unwrap();
        }
        let (snapshot, ids) = observed(&tracker);
        assert!(selected(&snapshot, fixture.0).snapshot.visible);
        let mut actual = 0u32;
        // SAFETY: independent readback of this fixture's actual DWM cloak state.
        unsafe {
            DwmGetWindowAttribute(
                fixture.0,
                DWMWA_CLOAKED,
                (&mut actual as *mut u32).cast(),
                size_of::<u32>() as u32,
            )
            .unwrap();
        }
        assert_ne!(actual, 0);
        assert!(ids.is_empty());
    });
}

#[test]
fn shell_metadata_and_foreign_logon_never_create_desktop_grants() {
    run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (mut snapshot, _) = observed(&tracker);
        let window = snapshot
            .windows
            .iter_mut()
            .find(|w| w.target.hwnd() == fixture.0)
            .unwrap();
        let pid = window.snapshot.pid;
        let original_class = window.class_name.clone();
        assert!(ordinary(window, 0, HWND::default(), HWND::default()));
        for class in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "EdgeUiInputTopWndClass",
        ] {
            window.class_name = class.into();
            assert!(
                !ordinary(window, pid, HWND::default(), HWND::default()),
                "{class}"
            );
            assert!(
                ordinary(window, pid + 1, HWND::default(), HWND::default()),
                "same class is not shell identity"
            );
        }
        // These are policy negatives, not an attempt to create another user's token.
        // SAFETY: borrowed process pseudo-handle for a read-only native token query.
        let actual = login(unsafe { GetCurrentProcess() }).unwrap();
        let retained = ProcessLease::open(pid).unwrap();
        assert_eq!(actual, login(retained.handle()).unwrap());
        window.class_name = original_class;
        assert_eq!(
            roots_for_login(&tracker, &snapshot, &actual, |_| false)
                .unwrap()
                .len(),
            1
        );
        for foreign in [
            Login {
                session: actual.session + 1,
                ..actual.clone()
            },
            Login {
                low: actual.low.wrapping_add(1),
                linked: None,
                ..actual.clone()
            },
            Login {
                high: actual.high.wrapping_add(1),
                linked: None,
                ..actual.clone()
            },
            Login {
                user: vec![0],
                ..actual.clone()
            },
        ] {
            assert!(
                roots_for_login(&tracker, &snapshot, &foreign, |_| true)
                    .unwrap()
                    .is_empty()
            );
        }
    });
}

#[test]
fn integrity_is_an_access_ceiling_not_a_logon_identity() {
    let host = Login {
        user: vec![1],
        integrity: 0x2000,
        elevated: false,
        ui_access: false,
        session: 1,
        low: 7,
        high: 0,
        linked: Some((8, 0)),
    };
    for integrity in [0, 0x1000, 0x2000] {
        assert!(host.permits(&Login {
            integrity,
            ..host.clone()
        }));
    }
    for integrity in [0x2100, 0x3000, 0x4000] {
        assert!(!host.permits(&Login {
            integrity,
            ..host.clone()
        }));
    }
    let elevated = Login {
        integrity: 0x3000,
        elevated: true,
        ..host.clone()
    };
    assert!(!elevated.permits(&elevated));
    assert!(!host.permits(&Login {
        low: 8,
        integrity: 0x1000,
        ..host.clone()
    }));

    let uiaccess_host = Login {
        integrity: 0x3010,
        ui_access: true,
        ..host.clone()
    };
    assert!(uiaccess_host.permits(&Login {
        low: 8,
        integrity: 0x3000,
        elevated: true,
        ..host.clone()
    }));
    assert!(uiaccess_host.permits(&Login {
        integrity: 0x3010,
        ui_access: true,
        ..host.clone()
    }));
    assert!(uiaccess_host.permits(&Login {
        low: 8,
        integrity: 0x3010,
        elevated: true,
        ui_access: true,
        ..host.clone()
    }));
    assert!(!uiaccess_host.permits(&Login {
        low: 8,
        integrity: 0x3011,
        elevated: true,
        ..host.clone()
    }));
    assert!(!uiaccess_host.permits(&Login {
        low: 8,
        integrity: 0x4000,
        elevated: true,
        ..host.clone()
    }));
    assert!(!uiaccess_host.permits(&Login {
        low: 9,
        integrity: 0x3000,
        elevated: true,
        ..host.clone()
    }));
}

#[test]
fn destroyed_identity_cannot_reenter_through_a_replacement_window() {
    run(|| {
        let original = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (old, ids) = observed(&tracker);
        let old_id = selected(&old, original.0).target.id();
        assert!(ids.contains(&old_id.value()));
        {
            let other = WindowTracker::new().unwrap();
            let (foreign, _) = observed(&other);
            let different_id = selected(&foreign, original.0).target.id();
            assert_ne!(different_id, old_id);
            assert!(roots(&tracker, &foreign, |_| false).unwrap().is_empty());
        }
        drop(original);
        let replacement = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        assert!(
            !roots(&tracker, &old, |_| false)
                .unwrap()
                .contains(&old_id.value())
        );
        let (new, ids) = observed(&tracker);
        let current = selected(&new, replacement.0);
        assert_ne!(old_id, current.target.id());
        assert!(ids.contains(&current.target.id().value()));
        assert!(!ids.contains(&old_id.value()));
        drop(new);
        drop(old);
        drop(tracker);
        drop(replacement);
    });
}

#[test]
fn another_private_desktop_is_not_an_enumeration_or_tracking_source() {
    run(|| {
        let local = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let other = std::thread::spawn(move || {
            run(move || {
                let foreign =
                    Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
                ready_tx.send(foreign.0.0 as usize).unwrap();
                done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            })
        });
        let foreign = HWND(ready_rx.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _);
        let foreign_rejected = matches!(tracker.track(foreign), Err(Error::InvalidTarget(_)));
        let (snapshot, ids) = observed(&tracker);
        done_tx.send(()).unwrap();
        other.join().unwrap();
        assert!(foreign_rejected);
        assert_eq!(
            ids,
            HashSet::from([selected(&snapshot, local.0).target.id().value()])
        );
    });
}

#[test]
fn stub_owned_app_window_is_admitted_as_independent_root_with_its_own_owned_popups() {
    run(|| {
        // Hidden StubWindow32-style dummy owner + WS_EX_APPWINDOW property sheet.
        let hidden_stub = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let props_sheet = Fixture::new(
            WS_POPUP | WS_CAPTION | WS_VISIBLE,
            WS_EX_APPWINDOW,
            Some(hidden_stub.0),
        );
        let child_popup = Fixture::new(WS_POPUP | WS_VISIBLE, WS_EX_APPWINDOW, Some(props_sheet.0));
        // Visible non-transparent popup owned by a hidden stub (matching tray
        // menus / Electron / Qt popups owned by a hidden tray HWND) is admitted
        // as a standalone overlay root; click-through shims remain excluded.
        let non_app_owned = Fixture::new(
            WS_POPUP | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(hidden_stub.0),
        );
        let hidden_owned_click_through = Fixture::new(
            WS_POPUP | WS_VISIBLE,
            WS_EX_TRANSPARENT,
            Some(hidden_stub.0),
        );
        let tracker = WindowTracker::new().unwrap();
        let (snapshot, _) = observed(&tracker);
        let grant = eligible(&tracker, &snapshot, |_| false).unwrap();

        let stub_id = selected(&snapshot, hidden_stub.0).target.id().value();
        let props_id = selected(&snapshot, props_sheet.0).target.id().value();
        let child_id = selected(&snapshot, child_popup.0).target.id().value();
        let non_app_id = selected(&snapshot, non_app_owned.0).target.id().value();
        let ct_id = selected(&snapshot, hidden_owned_click_through.0)
            .target
            .id()
            .value();

        assert!(grant.roots.contains(&props_id));
        assert!(!grant.overlays.contains(&props_id));
        assert!(grant.owned.contains(&child_id));
        assert!(!grant.roots.contains(&stub_id));
        assert!(!grant.roots.contains(&non_app_id));
        assert!(!grant.roots.contains(&ct_id));
        assert!(!grant.overlays.contains(&ct_id));

        let mut catalog = crate::family::Catalog::default();
        let obs = catalog
            .observe(snapshot, Some(&grant), &HashSet::new())
            .unwrap();
        catalog.apply(obs);
        assert_eq!(
            catalog.members[&props_id].role,
            anyremote_session::WindowRole::Independent
        );
        assert_eq!(catalog.members[&props_id].parent, None);
        assert!(!catalog.members[&props_id].floating_overlay);
        assert_eq!(
            catalog.members[&child_id].role,
            anyremote_session::WindowRole::Owned
        );
        assert_eq!(catalog.members[&child_id].parent, Some(props_id));
        // Hidden-stub-owned frameless WS_POPUP joins the same-thread visible
        // ordinary root as a same-thread owned popup rather than being dropped.
        assert_eq!(
            catalog.members[&non_app_id].role,
            anyremote_session::WindowRole::Owned
        );
        assert_eq!(catalog.members[&non_app_id].parent, Some(props_id));
        assert!(!catalog.members.contains_key(&stub_id));
        assert!(!catalog.members.contains_key(&ct_id));

        // Once the visible ordinary roots hide (simulating a hidden-to-tray app),
        // a visible non-transparent popup owned by a hidden stub is admitted as a
        // standalone floating overlay while click-through shims remain excluded.
        // SAFETY: hides only these private desktop test fixtures.
        unsafe {
            let _ = ShowWindow(props_sheet.0, SW_HIDE);
            let _ = ShowWindow(child_popup.0, SW_HIDE);
        }
        let (after_hide, _) = observed(&tracker);
        let grant_hidden = eligible(&tracker, &after_hide, |_| false).unwrap();
        assert!(grant_hidden.roots.contains(&non_app_id));
        assert!(grant_hidden.overlays.contains(&non_app_id));
        assert!(!grant_hidden.roots.contains(&ct_id));
        assert!(!grant_hidden.overlays.contains(&ct_id));
        let obs_hidden = catalog
            .observe(after_hide, Some(&grant_hidden), &HashSet::new())
            .unwrap();
        catalog.apply(obs_hidden);
        assert_eq!(
            catalog.members[&non_app_id].role,
            anyremote_session::WindowRole::Independent
        );
        assert!(catalog.members[&non_app_id].floating_overlay);
    });
}

#[test]
fn hidden_owner_captioned_dialogs_admit_as_ordinary_roots_and_bind_managed_launch() {
    run(|| {
        // 1. Delphi / HeidiSQL / MFC startup pattern: hidden owner + captioned
        // dialog WITHOUT WS_EX_APPWINDOW must admit as an ordinary independent
        // root (not floating_overlay) and bind to the managed launch app_id.
        let hidden_owner = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let startup_dialog = Fixture::new(
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(hidden_owner.0),
        );
        // 2. Classic Delphi visible 0x0 TApplication owning both main form and
        // sibling modal dialog (neither with WS_EX_APPWINDOW).
        // SAFETY: isolated private non-input test desktop fixture owned by Fixture.
        let zero_extent_app = Fixture(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("TApplication"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let delphi_main = Fixture::new(
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(zero_extent_app.0),
        );
        let delphi_modal = Fixture::new(
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(zero_extent_app.0),
        );
        // 3. Framed WS_EX_NOACTIVATE window on the same thread must NOT be
        // stolen by granted_roots as an ordinary independent root; when a
        // visible ordinary root shares its thread, it joins as Owned.
        let noactivate_card =
            Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WS_EX_NOACTIVATE, None);

        let tracker = WindowTracker::new().unwrap();
        let (snapshot, _) = observed(&tracker);
        let grant = eligible(&tracker, &snapshot, |_| false).unwrap();

        let owner_id = selected(&snapshot, hidden_owner.0).target.id().value();
        let dialog_id = selected(&snapshot, startup_dialog.0).target.id().value();
        let main_id = selected(&snapshot, delphi_main.0).target.id().value();
        let modal_id = selected(&snapshot, delphi_modal.0).target.id().value();
        let card_id = selected(&snapshot, noactivate_card.0).target.id().value();

        for (name, id, hwnd) in [
            ("startup_dialog", dialog_id, startup_dialog.0),
            ("delphi_main", main_id, delphi_main.0),
            ("delphi_modal", modal_id, delphi_modal.0),
        ] {
            let w = selected(&snapshot, hwnd);
            assert!(
                grant.roots.contains(&id),
                "{name} (id={id}) must be ordinary root: vis={} rect={:?} owner={:?} root_owner={:?} style=0x{:x} ex=0x{:x}",
                w.snapshot.visible,
                w.snapshot.window,
                w.snapshot.owner,
                w.root_owner,
                w.style.0,
                w.extended_style.0
            );
            assert!(
                !grant.overlays.contains(&id),
                "{name} (id={id}) must not be floating overlay"
            );
        }
        assert!(!grant.roots.contains(&owner_id));
        assert!(!grant.roots.contains(&card_id));
        assert!(grant.owned.contains(&card_id));

        let mut catalog = crate::family::Catalog::default();
        let launch_app = catalog.reserve_managed().unwrap();
        catalog
            .update_managed(
                launch_app,
                vec![crate::native::ProcessLease::open(std::process::id()).unwrap()],
            )
            .unwrap();
        let obs = catalog
            .observe(snapshot, Some(&grant), &HashSet::new())
            .unwrap();
        catalog.apply(obs);

        for id in [dialog_id, main_id, modal_id] {
            let member = &catalog.members[&id];
            assert_eq!(member.app_id, launch_app);
            assert_eq!(member.role, anyremote_session::WindowRole::Independent);
            assert_eq!(member.parent, None);
            assert!(!member.floating_overlay);
        }
        assert_eq!(
            catalog.members[&card_id].role,
            anyremote_session::WindowRole::Owned
        );
        assert!(!catalog.members[&card_id].floating_overlay);

        // 4. Once hidden_owner becomes visible, it becomes an Independent root
        // and startup_dialog flips cleanly to Owned under hidden_owner.
        // SAFETY: shows only our private desktop test fixture.
        unsafe {
            let _ = ShowWindow(hidden_owner.0, SW_SHOWNOACTIVATE);
        }
        let (after_show, _) = observed(&tracker);
        let grant_shown = eligible(&tracker, &after_show, |id| {
            catalog.members.contains_key(&id)
        })
        .unwrap();
        assert!(grant_shown.roots.contains(&owner_id));
        assert!(!grant_shown.roots.contains(&dialog_id));
        assert!(grant_shown.owned.contains(&dialog_id));
        let obs_shown = catalog
            .observe(after_show, Some(&grant_shown), &HashSet::new())
            .unwrap();
        catalog.apply(obs_shown);
        assert_eq!(
            catalog.members[&owner_id].role,
            anyremote_session::WindowRole::Independent
        );
        assert_eq!(catalog.members[&owner_id].app_id, launch_app);
        assert_eq!(
            catalog.members[&dialog_id].role,
            anyremote_session::WindowRole::Owned
        );
        assert_eq!(catalog.members[&dialog_id].parent, Some(owner_id));
        assert_eq!(catalog.members[&dialog_id].app_id, launch_app);
    });
}

#[test]
fn unowned_frameless_app_window_alone_on_thread_is_ordinary_root_while_stub_owned_stays_overlay() {
    run(|| {
        // Truly unowned frameless WS_POPUP (e.g. Qt FramelessWindowHint /
        // borderless login app) alone on its thread follows Windows taskbar
        // semantics and admits as an ordinary root binding managed launches.
        let frameless_app = Fixture::new(WS_POPUP | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        // Hidden-stub-owned frameless WS_POPUP without WS_EX_APPWINDOW has no
        // taskbar button and stays a floating overlay (never hijacking a
        // desktop=None managed launch).
        let hidden_stub = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let stub_frameless = Fixture::new(
            WS_POPUP | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(hidden_stub.0),
        );

        let tracker = WindowTracker::new().unwrap();
        let (snapshot, _) = observed(&tracker);
        let grant = eligible(&tracker, &snapshot, |_| false).unwrap();

        let app_win_id = selected(&snapshot, frameless_app.0).target.id().value();
        let stub_popup_id = selected(&snapshot, stub_frameless.0).target.id().value();

        assert!(grant.roots.contains(&app_win_id));
        assert!(!grant.overlays.contains(&app_win_id));
        assert!(grant.roots.contains(&stub_popup_id));
        assert!(grant.overlays.contains(&stub_popup_id));

        // In desktop=None managed-only mode, frameless_app binds launch_app
        // while stub_frameless does NOT.
        let mut catalog = crate::family::Catalog::default();
        let launch_app = catalog.reserve_managed().unwrap();
        catalog
            .update_managed(
                launch_app,
                vec![crate::native::ProcessLease::open(std::process::id()).unwrap()],
            )
            .unwrap();
        let obs = catalog.observe(snapshot, None, &HashSet::new()).unwrap();
        catalog.apply(obs);
        assert_eq!(catalog.members[&app_win_id].app_id, launch_app);
        assert_eq!(
            catalog.members[&app_win_id].role,
            anyremote_session::WindowRole::Independent
        );
        assert!(!catalog.members.contains_key(&stub_popup_id));
    });
}

#[test]
fn standalone_interactive_overlays_admit_topmost_noactivate_and_popup_tool_windows() {
    run(|| {
        // Monoid-style bottom-right approval card: topmost + WS_EX_NOACTIVATE, non-transparent.
        // SAFETY: isolated private non-input test desktop fixture owned and destroyed by Fixture.
        let ssh_card = Fixture(unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_APPWINDOW,
                w!("STATIC"),
                w!("SSH Approval"),
                WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                100,
                100,
                360,
                141,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        // 1Password-style Quick Access / unlock popup: unowned WS_POPUP + WS_EX_TOOLWINDOW.
        // SAFETY: isolated private non-input test desktop fixture owned and destroyed by Fixture.
        let password_popup = Fixture(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Quick Access"),
                WS_POPUP | WS_VISIBLE,
                200,
                200,
                400,
                300,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        // WeChat-style tray hover unread preview: WS_EX_LAYERED | WS_EX_TOOLWINDOW
        // with neither WS_POPUP nor WS_EX_TOPMOST must be admitted by default.
        // SAFETY: isolated private non-input test desktop fixture owned and destroyed by Fixture.
        let wechat_hover = Fixture(unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Weixin"),
                WS_VISIBLE,
                160,
                160,
                353,
                222,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        // Click-through helper shim (Tao Thread Event Target / transparent tooltip) must be excluded.
        // SAFETY: isolated private non-input test desktop fixture owned and destroyed by Fixture.
        let click_through = Fixture(unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                w!("STATIC"),
                w!("Helper"),
                WS_POPUP | WS_VISIBLE,
                10,
                10,
                360,
                141,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        // Tiny (< 16x16 physical even at high DPI) non-transparent helper shim must be excluded.
        // SAFETY: isolated private non-input test desktop fixture owned and destroyed by Fixture.
        let tiny_helper = Fixture(unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Tiny"),
                WS_POPUP | WS_VISIBLE,
                10,
                10,
                4,
                4,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        // Non-topmost WS_EX_NOACTIVATE visible non-transparent surface is admitted
        // as a standalone overlay when no visible ordinary root shares its thread.
        let passive = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WS_EX_NOACTIVATE, None);

        let tracker = WindowTracker::new().unwrap();
        let (snapshot, _) = observed(&tracker);
        let grant = eligible(&tracker, &snapshot, |_| false).unwrap();

        let ssh_id = selected(&snapshot, ssh_card.0).target.id().value();
        let pwd_id = selected(&snapshot, password_popup.0).target.id().value();
        let wechat_id = selected(&snapshot, wechat_hover.0).target.id().value();
        let ct_id = selected(&snapshot, click_through.0).target.id().value();
        let tiny_id = selected(&snapshot, tiny_helper.0).target.id().value();
        let passive_id = selected(&snapshot, passive.0).target.id().value();

        for admitted in [ssh_id, pwd_id, wechat_id, passive_id] {
            assert!(grant.roots.contains(&admitted));
            assert!(grant.overlays.contains(&admitted));
        }
        for excluded in [ct_id, tiny_id] {
            assert!(!grant.roots.contains(&excluded));
            assert!(!grant.overlays.contains(&excluded));
        }

        // Once a visible ordinary root exists on the exact same thread, same-thread
        // tool/no-activate popups revert to owned-popup membership instead of standalone overlays.
        let normal = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let (with_normal, _) = observed(&tracker);
        let grant_with_normal = eligible(&tracker, &with_normal, |_| false).unwrap();
        let normal_id = selected(&with_normal, normal.0).target.id().value();
        assert!(grant_with_normal.roots.contains(&normal_id));
        assert!(!grant_with_normal.overlays.contains(&pwd_id));
        assert!(grant_with_normal.owned.contains(&pwd_id));
        assert!(!grant_with_normal.overlays.contains(&wechat_id));
        assert!(grant_with_normal.owned.contains(&wechat_id));
        assert!(!grant_with_normal.overlays.contains(&ssh_id));
        assert!(grant_with_normal.owned.contains(&passive_id));
    });
}

#[test]
fn remote_ime_candidate_and_status_overlays_are_never_admitted() {
    for ime_class in [
        "WeType.NativeCandidate.Decoration.v2",
        "WeType.NativeCandidate.Direct2D.v2",
        "wetype.statusbar.window",
        "WeType.NativeVMode.Direct2D",
        "Sogou_IME_Candidate",
        "WeaselCandidateWindow",
        "BaiduIME_Candidate",
        "MSIME.Candidate",
        "IME",
        "MSCTFIME UI",
        "Shell_InputSwitchTopLevelWindow",
    ] {
        assert!(
            is_ime_overlay_class(ime_class),
            "expected IME overlay class to be excluded: {ime_class}"
        );
    }
    for app_class in [
        "Tauri Window",
        "Chrome_WidgetWin_0",
        "Chrome_WidgetWin_1",
        "CASCADIA_HOSTING_WINDOW_CLASS",
        "STATIC",
    ] {
        assert!(
            !is_ime_overlay_class(app_class),
            "legitimate app class must not be excluded as IME: {app_class}"
        );
    }

    for ime_proc in [
        "wetype_renderer",
        "wetype_update",
        "wetype_server",
        "TextInputHost",
        "ctfmon",
        "WeaselServer",
        "SogouCloud",
        "ChsIME",
    ] {
        assert!(
            is_ime_overlay_process(ime_proc),
            "expected IME process to be excluded from overlays: {ime_proc}"
        );
    }
    for app_proc in [
        "monoid-ssh-agent-ui",
        "1Password",
        "WindowsTerminal",
        "chrome",
    ] {
        assert!(
            !is_ime_overlay_process(app_proc),
            "legitimate overlay process must not be excluded: {app_proc}"
        );
    }
}

#[test]
fn explorer_snap_layouts_and_xaml_shell_flyouts_are_excluded_from_overlays() {
    for universal_cls in [
        "tooltips_class32",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "TaskListThumbnailWnd",
        "TaskSwitcherWnd",
        "TaskSwitcherOverlayWnd",
        "MultitaskingViewFrame",
        "ForegroundStaging",
        "Shell_Dim",
        "Shell_SystemDim",
        "Shell_LightDismissOverlay",
    ] {
        assert!(
            is_universal_shell_chrome_class(universal_cls),
            "expected cross-Windows shell chrome class to be excluded: {universal_cls}"
        );
    }
    for shell_cls in [
        "Xaml_WindowedPopupClass",
        "XamlExplorerHostIslandWindow",
        "XamlExplorerHostIslandWindow_WASDK",
        "MultitaskingViewFrame",
        "Shell_TrayWnd",
        "TrayNotifyWnd",
        "#32768",
    ] {
        assert!(
            is_shell_overlay_class(shell_cls),
            "expected explorer shell overlay class to be excluded: {shell_cls}"
        );
    }
    for ordinary_cls in [
        "CabinetWClass",
        "OperationStatusWindow",
        "Chrome_WidgetWin_1",
        "Open With",
        "Credential Dialog Xaml Host",
    ] {
        assert!(
            !is_shell_overlay_class(ordinary_cls),
            "non-overlay class must not be in shell overlay exclusion list: {ordinary_cls}"
        );
        assert!(
            !is_universal_shell_chrome_class(ordinary_cls),
            "non-overlay class must not be in universal shell chrome list: {ordinary_cls}"
        );
    }
    for shell_proc in [
        "ShellExperienceHost",
        "StartMenuExperienceHost",
        "SearchApp",
        "SearchHost",
        "SearchUI",
        "LockApp",
        "Cortana",
    ] {
        assert!(
            is_shell_experience_process(shell_proc),
            "expected Win10/Win11 shell experience process to be excluded: {shell_proc}"
        );
    }
    for app_proc in [
        "Weixin",
        "Telegram",
        "Discord",
        "CredentialUIBroker",
        "OpenWith",
    ] {
        assert!(
            !is_shell_experience_process(app_proc),
            "legitimate app/dialog process must not be excluded as shell experience: {app_proc}"
        );
    }
}

#[test]
fn eligible_cached_handles_discover_visible_stub_owned_apps_and_untracked_gaps() {
    run(|| {
        let hidden_stub = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let props_sheet = Fixture::new(
            WS_POPUP | WS_CAPTION | WS_VISIBLE,
            WS_EX_APPWINDOW,
            Some(hidden_stub.0),
        );
        let untracked_gap = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();

        let mut snapshot = tracker.discover_visible().unwrap();
        // Hidden untracked stub is omitted from `discover_visible()`, yet the
        // visible WS_EX_APPWINDOW sheet owned by it must still be admitted.
        assert!(
            !snapshot
                .windows
                .iter()
                .any(|w| w.target.hwnd() == hidden_stub.0),
            "hidden stub must be skipped by discover_visible()"
        );
        snapshot
            .unavailable
            .push(anyremote_windows_control::UnavailableWindow {
                hwnd: untracked_gap.0,
                z_order: 99,
                error: Error::StateChanged,
            });

        let mut cache = EligibilityCache::default();
        let grant_first = eligible_cached(&tracker, &snapshot, &mut cache, |_| false).unwrap();
        let props_id = selected(&snapshot, props_sheet.0).target.id().value();
        assert_eq!(grant_first.roots, HashSet::from([props_id]));
        assert!(
            !cache.processes.is_empty(),
            "eligible_cached should populate process admission cache"
        );
        assert!(
            tracker.existing(untracked_gap.0).unwrap().is_none(),
            "unavailable gap lookup must not newly track untracked handles"
        );

        let grant_second = eligible_cached(&tracker, &snapshot, &mut cache, |_| false).unwrap();
        assert_eq!(grant_second.roots, HashSet::from([props_id]));
        assert!(
            cache.uncloaked_revisions.contains_key(&props_id),
            "confirmed uncloaked root should populate uncloaked revision cache"
        );

        // Cloaking the window emits EVENT_OBJECT_CLOAKED, advances its
        // event_revision, invalidates the uncloaked cache entry, and excludes it.
        let cloak = BOOL(1);
        // SAFETY: cloak only this owned private desktop test fixture.
        unsafe {
            DwmSetWindowAttribute(
                props_sheet.0,
                DWMWA_CLOAK,
                (&cloak as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            )
            .unwrap();
        }
        let rev_before_cloak = selected(&snapshot, props_sheet.0).target.event_revision();
        let deadline = Instant::now() + Duration::from_secs(2);
        while selected(&snapshot, props_sheet.0).target.event_revision() == rev_before_cloak {
            assert!(Instant::now() < deadline, "cloak WinEvent did not arrive");
            let _ = tracker.wait_for_change(tracker.revision(), Some(Duration::from_millis(10)));
        }
        let after_cloak = tracker.discover_visible().unwrap();
        let grant_cloaked = eligible_cached(&tracker, &after_cloak, &mut cache, |_| false).unwrap();
        assert!(
            !grant_cloaked.roots.contains(&props_id),
            "cloaked window must be excluded even with a warm EligibilityCache"
        );
        assert!(
            !cache.uncloaked_revisions.contains_key(&props_id),
            "cloaked window must be evicted from uncloaked_revisions"
        );
    });
}

#[test]
fn modal_dimmer_backdrops_are_excluded_and_unwrap_owned_dialogs_generically() {
    run(|| {
        use windows::Win32::{
            Foundation::COLORREF,
            Graphics::Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
            },
        };

        let _pixels = super::super::PhysicalPixels::new().unwrap();
        let mut mon = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: read-only primary monitor work area query on private desktop.
        unsafe {
            let hmon = MonitorFromPoint(
                windows::Win32::Foundation::POINT { x: 0, y: 0 },
                MONITOR_DEFAULTTOPRIMARY,
            );
            assert!(GetMonitorInfoW(hmon, &mut mon).as_bool());
        }
        let work = mon.rcWork;
        let work_w = (work.right - work.left).max(320);
        let work_h = (work.bottom - work.top).max(240);

        let create_rect =
            |ex: WINDOW_EX_STYLE, style: WINDOW_STYLE, rect: [i32; 4], owner: Option<HWND>| {
                // SAFETY: private non-input test desktop fixture destroyed by Fixture::drop.
                Fixture(unsafe {
                    CreateWindowExW(
                        ex,
                        w!("STATIC"),
                        w!(""),
                        style,
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        owner,
                        None,
                        None,
                        None,
                    )
                    .unwrap()
                })
            };

        // 1. Structural unowned monitor-covering dimmer (matching Shell_SystemDim)
        //    chained through a 0x0 proxy owning a centered WS_EX_APPWINDOW dialog
        //    (matching Windows Defender Firewall's Shell_SystemDialog).
        let zero_proxy = create_rect(
            WINDOW_EX_STYLE(0),
            WS_POPUP | WS_VISIBLE,
            [0, 0, 0, 0],
            None,
        );
        let sys_dimmer = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left, work.top, work_w, work_h],
            Some(zero_proxy.0),
        );
        // SAFETY: sets uniform translucent alpha on our private-desktop fixture.
        unsafe {
            SetLayeredWindowAttributes(sys_dimmer.0, COLORREF(0x00FF_FFFF), 0x72, LWA_ALPHA)
                .unwrap();
        }
        let firewall_dialog = create_rect(
            WS_EX_APPWINDOW,
            WS_POPUP | WS_VISIBLE,
            [work.left + 80, work.top + 80, 450, 417],
            Some(sys_dimmer.0),
        );

        // 2. Shell_Dimming_Window_Prop dimmer owning a frameless popup without WS_EX_APPWINDOW.
        let prop_dimmer = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left + 10, work.top + 10, 300, 200],
            None,
        );
        // SAFETY: sets property only on our private-desktop test fixture.
        unsafe {
            SetPropW(
                prop_dimmer.0,
                w!("Shell_Dimming_Window_Prop"),
                Some(HANDLE(std::ptr::dangling_mut())),
            )
            .unwrap();
        }
        let frameless_dialog = create_rect(
            WINDOW_EX_STYLE(0),
            WS_POPUP | WS_VISIBLE,
            [work.left + 120, work.top + 120, 360, 260],
            Some(prop_dimmer.0),
        );

        // 3. Two-hop RealApp -> Dimmer -> ModalDialog (must bypass dimmer and attach
        //    modal directly to RealApp without admitting dimmer into the family).
        let app_root = create_rect(
            WINDOW_EX_STYLE(0),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            [work.left + 20, work.top + 20, 640, 480],
            None,
        );
        let owned_dimmer = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left, work.top, work_w, work_h],
            Some(app_root.0),
        );
        // SAFETY: sets uniform translucent alpha on our private-desktop fixture.
        unsafe {
            SetLayeredWindowAttributes(owned_dimmer.0, COLORREF(0), 0x60, LWA_ALPHA).unwrap();
        }
        let owned_modal = create_rect(
            WINDOW_EX_STYLE(0),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            [work.left + 100, work.top + 100, 320, 220],
            Some(owned_dimmer.0),
        );

        // 4. Legitimate non-dimmer layered windows that must NOT be classified as backdrops:
        //    (a) small fading-in layered popup at alpha=0 (must never strand fade-in flyouts),
        //    (b) monitor-covering opaque LWA_ALPHA=255 popup,
        //    (c) monitor-covering chroma-key LWA_ALPHA | LWA_COLORKEY HUD,
        //    (d) monitor-covering translucent framed app window.
        let small_fade_in = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left + 40, work.top + 40, 280, 180],
            None,
        );
        let full_opaque = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left, work.top, work_w, work_h],
            None,
        );
        let full_colorkey = create_rect(
            WS_EX_LAYERED,
            WS_POPUP | WS_VISIBLE,
            [work.left, work.top, work_w, work_h],
            None,
        );
        let translucent_framed = create_rect(
            WS_EX_LAYERED,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            [work.left, work.top, work_w, work_h],
            None,
        );
        // SAFETY: sets layered attributes on our private-desktop fixtures.
        unsafe {
            SetLayeredWindowAttributes(small_fade_in.0, COLORREF(0), 0, LWA_ALPHA).unwrap();
            SetLayeredWindowAttributes(full_opaque.0, COLORREF(0), 255, LWA_ALPHA).unwrap();
            SetLayeredWindowAttributes(
                full_colorkey.0,
                COLORREF(0x00FF_00FF),
                128,
                LWA_ALPHA | LWA_COLORKEY,
            )
            .unwrap();
            SetLayeredWindowAttributes(translucent_framed.0, COLORREF(0), 200, LWA_ALPHA).unwrap();
        }

        let tracker = WindowTracker::new().unwrap();
        let (snapshot, _) = observed(&tracker);
        let grant = eligible(&tracker, &snapshot, |_| false).unwrap();

        let id_of = |hwnd: HWND| selected(&snapshot, hwnd).target.id().value();
        let sys_dim_id = id_of(sys_dimmer.0);
        let fw_id = id_of(firewall_dialog.0);
        let prop_dim_id = id_of(prop_dimmer.0);
        let frameless_id = id_of(frameless_dialog.0);
        let app_id = id_of(app_root.0);
        let owned_dim_id = id_of(owned_dimmer.0);
        let modal_id = id_of(owned_modal.0);

        // Positive checks: all three dimmers excluded from roots AND owned.
        for dim_hwnd in [sys_dimmer.0, prop_dimmer.0, owned_dimmer.0] {
            let w = selected(&snapshot, dim_hwnd);
            let id = w.target.id().value();
            assert!(is_dimmer_or_dismiss_backdrop(w));
            assert!(!grant.roots.contains(&id));
            assert!(!grant.owned.contains(&id));
            assert!(!grant.overlays.contains(&id));
        }

        // Negative checks: legitimate layered windows stay non-backdrop.
        for legit_hwnd in [
            small_fade_in.0,
            full_opaque.0,
            full_colorkey.0,
            translucent_framed.0,
        ] {
            assert!(
                !is_dimmer_or_dismiss_backdrop(selected(&snapshot, legit_hwnd)),
                "legitimate layered window must not be misclassified as dimmer backdrop"
            );
        }

        // Unwrapped Firewall dialog promotes to ordinary independent root.
        assert!(grant.roots.contains(&fw_id));
        assert!(!grant.overlays.contains(&fw_id));

        // Unwrapped owned modal stays owned (by app_root), NOT root.
        assert!(grant.roots.contains(&app_id));
        assert!(!grant.roots.contains(&modal_id));
        assert!(grant.owned.contains(&modal_id));

        // Catalog observation in desktop mode verifies exact family topology.
        let mut catalog = crate::family::Catalog::default();
        let obs = catalog
            .observe(snapshot, Some(&grant), &HashSet::new())
            .unwrap();
        catalog.apply(obs);

        assert!(!catalog.members.contains_key(&sys_dim_id));
        assert!(!catalog.members.contains_key(&prop_dim_id));
        assert!(!catalog.members.contains_key(&owned_dim_id));

        assert_eq!(
            catalog.members[&fw_id].role,
            anyremote_session::WindowRole::Independent
        );
        assert_eq!(catalog.members[&fw_id].parent, None);
        assert_eq!(catalog.family(fw_id).unwrap().len(), 1);

        assert_eq!(
            catalog.members[&modal_id].role,
            anyremote_session::WindowRole::Owned
        );
        assert_eq!(catalog.members[&modal_id].parent, Some(app_id));
        let app_family: HashSet<u64> = catalog
            .family(app_id)
            .unwrap()
            .into_iter()
            .map(|m| m.target.id().value())
            .collect();
        assert!(app_family.contains(&app_id));
        assert!(app_family.contains(&modal_id));
        assert!(!app_family.contains(&owned_dim_id));

        // When no visible ordinary root shares the thread, a frameless dialog
        // behind a Shell_Dimming_Window_Prop dimmer promotes to a standalone
        // floating overlay rather than being orphaned.
        // SAFETY: hides the sibling ordinary fixtures on this private test desktop.
        unsafe {
            let _ = ShowWindow(firewall_dialog.0, SW_HIDE);
            let _ = ShowWindow(app_root.0, SW_HIDE);
            let _ = ShowWindow(owned_modal.0, SW_HIDE);
            let _ = ShowWindow(small_fade_in.0, SW_HIDE);
            let _ = ShowWindow(full_opaque.0, SW_HIDE);
            let _ = ShowWindow(full_colorkey.0, SW_HIDE);
            let _ = ShowWindow(translucent_framed.0, SW_HIDE);
        }
        let (solo_snapshot, _) = observed(&tracker);
        let solo_grant = eligible(&tracker, &solo_snapshot, |_| false).unwrap();
        assert!(!solo_grant.roots.contains(&prop_dim_id));
        assert!(solo_grant.roots.contains(&frameless_id));
        assert!(solo_grant.overlays.contains(&frameless_id));

        // Clean up the custom window property before Fixture drops.
        // SAFETY: removes only the test property we set on our private fixture.
        unsafe {
            let _ = RemovePropW(prop_dimmer.0, w!("Shell_Dimming_Window_Prop"));
        }
    });
}
