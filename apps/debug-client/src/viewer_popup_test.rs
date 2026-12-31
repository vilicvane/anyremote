use super::*;
use crate::{presenter::Presenters, test_support};
use anyremote_windows_graphics::{Device, DevicePolicy, PixelFormat};
use windows::{Win32::System::StationsAndDesktops::*, core::PCWSTR};

#[test]
fn owned_popup_keeps_root_geometry_and_routes_input_on_a_private_desktop() {
    use std::{
        os::windows::{io::AsRawHandle, process::CommandExt},
        process::Command,
    };
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
    };
    const CASE: &str =
        "viewer::popup_test::owned_popup_keeps_root_geometry_and_routes_input_on_a_private_desktop";
    const PARENT: &str = "ANYREMOTE_POPUP_TEST_OWNER_PID";
    let owner = std::env::var(PARENT)
        .ok()
        .map(|id| id.parse::<u32>().unwrap());
    let name: Vec<_> = format!("AnyRemotePopup-{}", owner.unwrap_or_else(std::process::id))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    if owner.is_some() {
        // SAFETY: open only the parent's named non-input desktop. WARP and
        // IMM can keep process-wide UI threads alive after all HWNDs drop.
        // This exact test child releases its reference at process exit.
        unsafe {
            let desktop = OpenDesktopW(
                PCWSTR(name.as_ptr()),
                DESKTOP_CONTROL_FLAGS(0),
                false,
                0x1000_0000,
            )
            .unwrap();
            SetThreadDesktop(desktop).unwrap();
        }
        restored_window_placement();
        restore_after_monitor_removal();
        native_window_mode_changes();
        deferred_maximize_and_passive_restore();
        fullscreen::check_on_private_desktop();
        retire_during_native_gesture();
        cancel_native_resize_after_dpi_change();
        captured_drag_across_two_mappings();
        crate::native_ime::check_mapped_keyboard_fallback();
        exercise();
        return;
    }
    let private = std::thread::spawn(move || {
        // SAFETY: only this short-lived thread may be assigned by CreateDesktop.
        unsafe {
            CreateDesktopW(
                PCWSTR(name.as_ptr()),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x1000_0000,
                None,
            )
            .unwrap()
            .0 as usize
        }
    })
    .join()
    .unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CASE, "--nocapture"])
        .env(PARENT, std::process::id().to_string())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    // SAFETY: the child process owns every native UI and WARP worker on the
    // test desktop. Wait for their teardown before closing the parent's handle.
    let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 45_000) };
    if waited != WAIT_OBJECT_0 {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    // SAFETY: no thread in the parent is attached to the test desktop.
    unsafe { CloseDesktop(HDESK(private as *mut _)).unwrap() };
    assert_eq!(waited, WAIT_OBJECT_0, "private desktop child timed out");
    assert!(status.success(), "private desktop child failed ({status})");
}

fn captured_drag_across_two_mappings() {
    let a = Viewer::new(true, true).unwrap();
    let b = Viewer::new(true, true).unwrap();
    let frame_a = test_support::header(11, 1);
    let mut frame_b = test_support::header(22, 1);
    frame_b.attachment = frame_a.attachment + 1;
    let work = work_area(a.hwnd).unwrap();
    for (viewer, frame, offset) in [(&a, &frame_a, 0), (&b, &frame_b, 300)] {
        viewer
            .set_picture(frame, viewer.source_crop(frame), None)
            .unwrap();
        // SAFETY: both windows belong to this thread's non-input desktop.
        unsafe {
            SetWindowPos(
                viewer.hwnd,
                None,
                work.left + 20 + offset,
                work.top + 20,
                180,
                180,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
            .unwrap();
        }
    }
    a.surface_presented();
    b.surface_presented();
    let measure = |anchor| {
        layout::measure(
            anchor,
            [(frame_a.attachment, &a), (frame_b.attachment, &b)].into_iter(),
        )
        .unwrap()
    };
    let initial = measure(frame_a.attachment);
    assert_eq!(
        initial.iter().map(|w| w.attachment).collect::<Vec<_>>(),
        [frame_b.attachment, frame_a.attachment]
    );
    assert_eq!(initial[0].origin, [300, 0]);
    assert_eq!(measure(frame_b.attachment)[1].origin, [-300, 0]);
    // SAFETY: change only stacking of our test roots, without activation.
    unsafe {
        SetWindowPos(
            a.hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    assert_eq!(measure(frame_a.attachment), [initial[1], initial[0]]);
    let size = b.size().unwrap();
    let center = [(size[0] / 2) as i32, (size[1] / 2) as i32];
    let expected = b.source_crop(&frame_b).point(center, size).unwrap();
    let mut b_screen = POINT {
        x: center[0],
        y: center[1],
    };
    let mut desktop = frame_b.clone();
    desktop.mapping_id += 2;
    desktop.mapping = anyremote_session::media::ViewMapping::Desktop {
        display_id: 1,
        revision: 1,
        bounds: [0, 0, 100, 100],
        dpi: 96,
    };
    // SAFETY: send mouse messages only to A. The test never moves the system
    // cursor. B is resolved by its actual stacking, HWND and presented crop.
    unsafe {
        assert!(ClientToScreen(b.surface, &mut b_screen).as_bool());
        let send = |p: POINT| {
            let mut local = p;
            assert!(ScreenToClient(a.surface, &mut local).as_bool());
            let xy = (local.x as u16 as usize) | ((local.y as u16 as usize) << 16);
            SendMessageW(
                a.surface,
                WM_MOUSEMOVE,
                Some(WPARAM(1)),
                Some(LPARAM(xy as isize)),
            );
        };
        drain();
        SetCapture(a.surface);
        assert_eq!(GetCapture(), a.surface);
        send(b_screen);
        send(POINT {
            x: work.left + 250,
            y: b_screen.y,
        });
        send(b_screen);
        let mut disabled = frame_b.clone();
        disabled.mapping_id += 1;
        test_support::surfaces(&mut disabled)[0].enabled = false;
        b.set_picture(&disabled, b.source_crop(&disabled), None)
            .unwrap();
        send(b_screen);
        b.set_picture(&desktop, b.source_crop(&desktop), None)
            .unwrap();
        send(b_screen);
        ReleaseCapture().unwrap();
    }
    let points: Vec<_> = drain()
        .into_iter()
        .filter_map(|event| match event {
            Event::Move(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(points.len(), 5);
    let landing = anyremote_session::MappedPointerPoint {
        attachment: frame_b.attachment,
        mapping_id: frame_b.mapping_id,
        point: expected,
    };
    assert_eq!(
        points.iter().map(|p| p.landing).collect::<Vec<_>>(),
        [Some(landing), None, Some(landing), None, None]
    );
    assert!(points.iter().all(
        |p| p.route == Some((frame_a.attachment, frame_a.mapping_id))
            && p.in_frame(&frame_a).is_none()
            && p.signed_in_frame(&frame_a).is_some()
    ));
    // The UI loop can dispatch DOWN and UP before remote arbitration runs.
    // The source route is initialized from the actual DOWN, even after capture
    // is gone. A later viewer can never inherit the physical displacement.
    let _scope = a.state.enter();
    let start = SurfacePoint::capture(a.surface, [12, 14], WPARAM(1), true);
    let origin = start.origin.unwrap();
    let hit = anyremote_session::RequestId::new(41).unwrap();
    let press = a.observe_drag(hit, 9, 1, origin, &frame_a).unwrap();
    let screen = [b_screen.x, b_screen.y];
    assert_eq!(
        press.original_point(9, Some(screen)),
        Some((hit, origin.point(screen).unwrap()))
    );
    assert!(press.original_point(10, Some(screen)).is_none());

    // A modified left press is still one physical contact. Its UP over the
    // other surface retains the actual destination observed before release.
    b.set_picture(&frame_b, b.source_crop(&frame_b), None)
        .unwrap();
    drain();
    // SAFETY: only the two mapped surfaces on this private desktop participate.
    unsafe {
        SendMessageW(
            a.surface,
            WM_LBUTTONDOWN,
            Some(WPARAM(9)),
            Some(LPARAM(12 | (14 << 16))),
        );
        let mut target = b_screen;
        assert!(ScreenToClient(a.surface, &mut target).as_bool());
        let xy = target.x as u16 as usize | ((target.y as u16 as usize) << 16);
        SendMessageW(
            a.surface,
            WM_LBUTTONUP,
            Some(WPARAM(8)),
            Some(LPARAM(xy as isize)),
        );
        assert_ne!(GetCapture(), a.surface);
    }
    let buttons: Vec<_> = drain()
        .into_iter()
        .filter_map(|e| match e {
            Event::Button(p, Button::Left, down) => Some((p, down)),
            _ => None,
        })
        .collect();
    let [(down, true), (up, false)] = buttons.as_slice() else {
        panic!("expected one press and release")
    };
    assert_ne!(down.press, 0);
    assert!(down.modified && up.modified);
    assert_eq!((down.press, down.contact), (up.press, up.contact));
    assert_eq!(up.landing, Some(landing));
    // Replay the actual queued native pair after User32 has released capture.
    // There was no intervening WM_MOUSEMOVE. The video edge and B's own pixel
    // are different coordinates from the final position relative to A.
    let origin = down.origin.unwrap();
    let mut held = a
        .observe_drag(hit, down.press, 1, origin, &frame_a)
        .unwrap();
    held.bind_landing(
        anyremote_session::RequestId::new(42).unwrap(),
        vec![frame_a.attachment, frame_b.attachment],
    );
    let projected = origin.point(screen).unwrap();
    assert!(
        projected[0] >= frame_a.size[0] as i32
            || projected[1] >= frame_a.size[1] as i32
            || projected.iter().any(|axis| *axis < 0)
    );
    assert_eq!(up.screen, Some(screen));
    assert_eq!(
        held.finish_motion(up.press, screen, up.landing, origin.image),
        Some(projected)
    );
    let (_, motion) = held.next(true).unwrap();
    assert_eq!(motion.point, projected);
    assert_eq!(motion.landing.unwrap().over, Some(landing));
    assert!(held.next(true).is_none());
    b.set_picture(&desktop, b.source_crop(&desktop), None)
        .unwrap();

    // B now presents a desktop. Capture can still deliver a button-up to it
    // after another local window covers that exact screen pixel.
    let _scope = b.state.enter();
    let sample = || SurfacePoint::capture(b.surface, center, WPARAM(0), false);
    assert_eq!(sample().point, Some(expected));
    // SAFETY: place only the private test window over the tested pixel.
    unsafe {
        SetWindowPos(
            a.hwnd,
            Some(HWND_TOP),
            b_screen.x - 30,
            b_screen.y - 30,
            100,
            100,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
        .unwrap();
        assert_ne!(WindowFromPoint(b_screen), b.surface);
    }
    let covered = sample();
    assert_eq!(covered.point, None);
    assert_eq!(covered.signed, None);
}

fn retire_during_native_gesture() {
    for command in [SC_MOVE, SC_SIZE | WMSZ_BOTTOMRIGHT] {
        let viewer = Viewer::new(true, true).unwrap();
        let h = viewer.hwnd;
        let mut source = test_support::window(true, 1);
        // SAFETY: the owned HWND and the entire gesture run on a private desktop.
        unsafe {
            source.monitor_dpi = GetDpiForWindow(h);
            viewer.configure_mapping(90, &source).unwrap();
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
        let slot = Rc::new(RefCell::new(Some(viewer)));
        let retired = slot.clone();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let _service = ModalService::install(move || {
            count.set(count.get() + 1);
            if count.get() == 1 {
                return Some(0);
            }
            // The ordinary disconnect pump drops the whole departing ViewSlot.
            drop(retired.borrow_mut().take());
            Some(u32::MAX)
        });
        // SAFETY: this directly starts User32's normal nested loop on the
        // private viewer. No physical input or system foreground is changed.
        unsafe {
            SendMessageW(h, WM_SYSCOMMAND, Some(WPARAM(command as usize)), None);
        }
        assert!(calls.get() >= 2, "native loop did not service retirement");
        assert!(slot.borrow().is_none());
        assert!(
            MODAL_WINDOW.get().0.is_null(),
            "retired modal HWND still receives wakes"
        );
        let next = Viewer::new(true, true).unwrap();
        let completed = calls.get();
        // SAFETY: this wake belongs to a replacement HWND outside any native loop.
        unsafe { SendMessageW(next.hwnd, WAKE, None, None) };
        assert_eq!(calls.get(), completed);
    }
}

fn cancel_native_resize_after_dpi_change() {
    let viewer = Viewer::new(true, true).unwrap();
    let h = viewer.hwnd;
    let mut source = test_support::window(true, 1);
    // SAFETY: the window and all messages belong to the private test desktop.
    unsafe {
        source.monitor_dpi = GetDpiForWindow(h);
        viewer.configure_mapping(91, &source).unwrap();
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
    }
    let _ = drain_routed();
    let initial = source.monitor_dpi;
    let next = if initial == 144 { 192 } else { 144 };
    let _service = ModalService::install(move || {
        // SAFETY: the simulated monitor transition carries a live suggested
        // rectangle. Escape is posted only to this test's system resize loop.
        unsafe {
            let mut rect = RECT::default();
            GetWindowRect(h, &mut rect).unwrap();
            rect.right += 20;
            SendMessageW(
                h,
                WM_DPICHANGED,
                Some(WPARAM(((next << 16) | next) as usize)),
                Some(LPARAM(&rect as *const RECT as isize)),
            );
            PostMessageW(
                Some(h),
                WM_KEYDOWN,
                WPARAM(usize::from(VK_ESCAPE.0)),
                LPARAM(0),
            )
            .unwrap();
        }
        Some(u32::MAX)
    });
    // SAFETY: start a normal User32 sizing loop on the private viewer.
    unsafe {
        SendMessageW(
            h,
            WM_SYSCOMMAND,
            Some(WPARAM((SC_SIZE | WMSZ_BOTTOMRIGHT) as usize)),
            None,
        );
    }
    assert!(MODAL_WINDOW.get().0.is_null());
    let sizes: Vec<_> = drain_routed()
        .into_iter()
        .filter_map(|(_, event)| match event {
            Event::Viewport {
                attachment: 91,
                current,
            } => Some(current),
            _ => None,
        })
        .collect();
    assert_eq!(
        sizes,
        [LocalViewport {
            size: client_extent(h).unwrap(),
            dpi: next
        }]
    );
}

fn restored_window_placement() {
    for minimized in [false, true] {
        let original = Viewer::new(false, true).unwrap();
        original
            .update_frame(Some(anyremote_session::WindowFrame {
                system_caption: false,
                ..frame::STANDARD
            }))
            .unwrap();
        // SAFETY: these HWNDs belong to this worker on a private non-input desktop.
        unsafe {
            SetWindowPos(
                original.hwnd(),
                None,
                60,
                75,
                540,
                330,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            let _ = ShowWindow(original.hwnd(), SW_SHOWMAXIMIZED);
            if minimized {
                let _ = ShowWindow(original.hwnd(), SW_SHOWMINNOACTIVE);
            }
        }
        let saved = original.position().unwrap();
        assert_eq!(saved.bounds, [60, 75, 600, 405]);
        assert_eq!(saved.minimized, minimized);
        assert!(saved.maximized);
        drop(original);
        // SAFETY: this is a read-only comparison before and after a background show.
        let foreground = unsafe { GetForegroundWindow() };
        let (restored, configured) = Viewer::for_mapping(Some(saved), Some(1)).unwrap();
        assert!(configured);
        assert_eq!(restored.state.frame.get(), saved.frame);
        restored.show_background();
        // SAFETY: inspect only the test window, plus the foreground identity.
        unsafe {
            assert_eq!(GetForegroundWindow(), foreground);
            assert_eq!(IsIconic(restored.hwnd()).as_bool(), minimized);
            if minimized {
                let _ = ShowWindow(restored.hwnd(), SW_RESTORE);
            }
            assert!(IsZoomed(restored.hwnd()).as_bool());
            let mut origin = POINT::default();
            ClientToScreen(restored.hwnd(), &mut origin).ok().unwrap();
            let work = work_area(restored.hwnd()).unwrap();
            assert_eq!([origin.x, origin.y], [work.left, work.top]);
            let _ = ShowWindow(restored.hwnd(), SW_RESTORE);
            let mut rect = RECT::default();
            GetWindowRect(restored.hwnd(), &mut rect).unwrap();
            assert_eq!([rect.left, rect.top, rect.right, rect.bottom], saved.bounds);
            ClientToScreen(restored.hwnd(), &mut origin).ok().unwrap();
            assert_eq!(origin.y, rect.top);
        }
    }
}

fn restore_after_monitor_removal() {
    let saved = crate::desktop_resume::WindowPosition {
        bounds: [100_000, 100_000, 100_420, 100_320],
        frame: Some(anyremote_session::WindowFrame {
            system_caption: false,
            ..frame::STANDARD
        }),
        maximized: true,
        minimized: true,
    };
    // SAFETY: this test only reads the foreground identity on its private desktop.
    let foreground = unsafe { GetForegroundWindow() };
    let (viewer, configured) = Viewer::for_mapping(Some(saved), Some(41)).unwrap();
    assert!(configured);
    viewer.show_background();
    let position = viewer.position().unwrap();
    assert_eq!(position.frame, saved.frame);
    assert!(position.maximized && position.minimized);
    let [left, top, right, bottom] = position.bounds;
    let work = work_area(viewer.hwnd).unwrap();
    assert!(left >= work.left && right <= work.right);
    assert!(top >= work.top && bottom <= work.bottom);
    assert_eq!(right - left, 420.min(work.right - work.left));
    assert_eq!(bottom - top, 320.min(work.bottom - work.top));
    // SAFETY: only compare the foreground and presentation state of our private HWND.
    unsafe {
        assert_eq!(GetForegroundWindow(), foreground);
        assert!(IsIconic(viewer.hwnd).as_bool());
        let _ = ShowWindow(viewer.hwnd, SW_RESTORE);
        assert!(IsZoomed(viewer.hwnd).as_bool());
    }
}

fn native_window_mode_changes() {
    let viewer = Viewer::new(false, true).unwrap();
    viewer
        .configure_mapping(43, &test_support::window(true, 1))
        .unwrap();
    viewer.show_background();
    drain_routed();
    // SAFETY: these windows live on the parent's private non-input desktop.
    unsafe {
        let _ = ShowWindow(viewer.hwnd, SW_SHOWMAXIMIZED);
        assert!(IsZoomed(viewer.hwnd).as_bool());
    }
    assert!(drain_routed().iter().any(|(_, e)| matches!(
        e,
        Event::WindowMode {
            attachment: 43,
            previous: WindowMode::Normal,
            current: WindowMode::Maximized
        }
    )));
    assert!(viewer.reflect_mode(WindowMode::Minimized));
    // SAFETY: read the show state of the same private window.
    assert!(unsafe { IsIconic(viewer.hwnd) }.as_bool());
    assert!(viewer.reflect_mode(WindowMode::Normal));
    // SAFETY: read the show state of the same private window.
    unsafe {
        assert!(!IsIconic(viewer.hwnd).as_bool() && !IsZoomed(viewer.hwnd).as_bool());
    }
    assert!(
        !drain_routed()
            .iter()
            .any(|(_, e)| matches!(e, Event::WindowMode { .. } | Event::Viewport { .. }))
    );
    let viewport = viewer.viewport_after_mode(43).unwrap();
    assert_eq!(
        viewer.state.mapped_view.get().unwrap().last_viewport,
        Some(viewport)
    );
}

fn deferred_maximize_and_passive_restore() {
    let viewer = Viewer::new(false, true).unwrap();
    let source = test_support::window(false, 1);
    viewer.configure_mapping(43, &source).unwrap();
    drain_routed();
    // SAFETY: all show-state checks below only query the private desktop and our HWND.
    let visibility = || unsafe {
        (
            GetForegroundWindow(),
            IsWindowVisible(viewer.hwnd).as_bool(),
            IsIconic(viewer.hwnd).as_bool(),
        )
    };
    let (foreground, visible, iconic) = visibility();
    assert!(!visible && !iconic);
    assert!(!viewer.reflect_mode(WindowMode::Maximized));
    let initial = viewer.viewport_before_maximize(43, &source).unwrap();
    assert_eq!(viewer.local_viewport(43), Some(initial));
    assert!(!viewer.restore_minimized_background(false));
    assert_eq!(visibility(), (foreground, false, false));
    assert!(viewer.restore_minimized_background(true));
    assert_eq!(visibility(), (foreground, true, true));
    assert_eq!(viewer.local_viewport(43), None);
    let restored = viewer.viewport_before_maximize(43, &source).unwrap();
    assert_eq!(restored.dpi, initial.dpi);
    assert_eq!(
        restored.size,
        viewport::local_client_extent(&source, initial.dpi)
    );
    assert_eq!(viewer.viewport_before_maximize(44, &source), None);
    assert_eq!(visibility(), (foreground, true, true));
    assert!(
        !drain_routed()
            .iter()
            .any(|(_, e)| matches!(e, Event::WindowMode { .. }))
    );

    // Pre-maximizing a hidden mapping avoids a nested Normal->Maximized DWM
    // zoom animation when the first frame reveals the window, while preserving
    // a genuine normal restore rect instead of clobbering rcNormalPosition with
    // the full-screen maximized client extent.
    let max_viewer = Viewer::new(false, true).unwrap();
    let work = work_area(max_viewer.hwnd).unwrap();
    let mut max_source = test_support::window(false, 2);
    max_source.monitor_dpi = max_viewer.window_dpi();
    max_source.geometry.client = [work.left, work.top, work.right, work.bottom];
    max_source.mode = Some(WindowMode::Maximized);
    max_viewer.configure_mapping(44, &max_source).unwrap();
    drain_routed();
    // SAFETY: queries and reveals only our own private-desktop test HWND.
    unsafe {
        assert!(!IsWindowVisible(max_viewer.hwnd).as_bool());
        assert!(IsZoomed(max_viewer.hwnd).as_bool());
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(max_viewer.hwnd, &mut placement).unwrap();
        let norm_w = placement.rcNormalPosition.right - placement.rcNormalPosition.left;
        let norm_h = placement.rcNormalPosition.bottom - placement.rcNormalPosition.top;
        assert!(norm_w > 0 && norm_h > 0);
        if work.right - work.left > norm_w {
            assert!(
                norm_w < work.right - work.left,
                "pre-maximized normal width {norm_w} should stay strictly smaller than work width"
            );
        }
        assert!(max_viewer.reflect_mode(WindowMode::Maximized));
        max_viewer.show_background();
        assert!(IsWindowVisible(max_viewer.hwnd).as_bool());
        assert!(IsZoomed(max_viewer.hwnd).as_bool());
        assert_eq!(GetForegroundWindow(), foreground);
    }
    assert!(
        !drain_routed()
            .iter()
            .any(|(_, e)| matches!(e, Event::WindowMode { .. }))
    );

    // Reflecting Normal on a still-hidden pre-maximized mapping must clear
    // WS_MAXIMIZE in-place without prematurely revealing the window, so
    // initial viewport negotiation can never deadlock waiting for visibility.
    let hidden_unmax = Viewer::new(false, true).unwrap();
    hidden_unmax.configure_mapping(45, &max_source).unwrap();
    drain_routed();
    // SAFETY: queries only our own private-desktop test HWND.
    unsafe {
        assert!(!IsWindowVisible(hidden_unmax.hwnd).as_bool());
        assert!(IsZoomed(hidden_unmax.hwnd).as_bool());
        assert!(hidden_unmax.reflect_mode(WindowMode::Normal));
        assert!(!IsWindowVisible(hidden_unmax.hwnd).as_bool());
        assert!(!IsZoomed(hidden_unmax.hwnd).as_bool());
    }
    assert!(
        !drain_routed()
            .iter()
            .any(|(_, e)| matches!(e, Event::WindowMode { .. }))
    );
}

fn exercise() {
    let viewer = Viewer::new(true, true).unwrap();
    let mut frame = test_support::header(1, 1);
    frame.size = [560, 380];
    let client = [40, 20, 440, 300];
    test_support::geometry(&mut frame).client = client;
    let surfaces = test_support::surfaces(&mut frame);
    surfaces[0].geometry.client = client;
    surfaces[0].geometry.window = [32, 0, 448, 308];
    let root = surfaces[0].clone();
    for (id, rect) in [(31, [400, 35, 525, 100]), (32, [10, 285, 100, 345])] {
        let mut member = root.clone();
        member.window_id = id;
        member.geometry.client = rect;
        member.geometry.window = rect;
        surfaces.insert(0, member);
    }
    viewer.resize([400, 280]).unwrap();
    // SAFETY: show solely on the private non-input desktop, without activation.
    unsafe {
        let _ = ShowWindow(viewer.hwnd, SW_SHOWNOACTIVATE);
    }
    let device = Device::new(DevicePolicy::Warp).unwrap();
    let pixels = vec![127; 560 * 380 * 4];
    let image = device
        .upload(PixelFormat::Bgra8, frame.size, &pixels, 560 * 4)
        .unwrap();
    let mut output = Presenters::default();
    output.present(&viewer, &frame, &image).unwrap();
    let hwnd = popup::window(viewer.hwnd).unwrap();
    let mut rect = RECT::default();
    let mut root_origin = POINT::default();
    // SAFETY: inspect only the test's own HWNDs, region and foreground state.
    unsafe {
        assert_eq!(GetWindow(hwnd, GW_OWNER).unwrap(), viewer.hwnd);
        assert!(IsWindowVisible(hwnd).as_bool());
        assert_eq!(
            SendMessageW(hwnd, WM_MOUSEACTIVATE, None, None).0,
            MA_NOACTIVATE as isize
        );
        assert!(ClientToScreen(viewer.surface, &mut root_origin).as_bool());
        GetWindowRect(hwnd, &mut rect).unwrap();
        assert_eq!(
            [
                rect.left - root_origin.x,
                rect.top - root_origin.y,
                rect.right - root_origin.x,
                rect.bottom - root_origin.y
            ],
            [-30, 15, 485, 325]
        );
        assert_eq!(viewer.size().unwrap(), [400, 280]);
        let region = CreateRectRgn(0, 0, 0, 0);
        assert_eq!(GetWindowRgn(hwnd, region), COMPLEXREGION);
        assert!(PtInRegion(region, 470, 20).as_bool());
        assert!(PtInRegion(region, 20, 280).as_bool());
        assert!(!PtInRegion(region, 100, 60).as_bool());
        assert!(DeleteObject(region.into()).as_bool());
        drain();
        SendMessageW(hwnd, WM_MOUSEMOVE, None, Some(LPARAM(470 | (20 << 16))));
        let point = drain()
            .into_iter()
            .find_map(|event| match event {
                Event::Move(p) => p.in_frame(&frame),
                _ => None,
            })
            .unwrap();
        assert_eq!(point, [480, 55]);
        assert!(crate::input_gate::in_view(
            point,
            frame.size,
            &frame.mapping
        ));
        assert_eq!(
            viewer.ime_placement(
                &frame,
                crate::ime::ImePlacement {
                    caret: [480, 52, 480, 63],
                    document: [400, 35, 525, 100]
                }
            ),
            Some(crate::ime::ImePlacement {
                caret: [440, 32, 440, 43],
                document: [360, 15, 485, 80]
            })
        );
        SendMessageW(
            hwnd,
            WM_LBUTTONDOWN,
            Some(WPARAM(1)),
            Some(LPARAM(470 | (20 << 16))),
        );
        assert_eq!(GetCapture(), viewer.surface);
        // Holding a menu item and releasing back inside the owner uses the
        // same primary capture and frame identity as a root-originated drag.
        SendMessageW(
            viewer.surface,
            WM_LBUTTONUP,
            None,
            Some(LPARAM(60 | (30 << 16))),
        );
        assert_ne!(GetCapture(), viewer.surface);
        let buttons = drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Button(p, Button::Left, down) => Some((down, p.in_frame(&frame))),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(buttons, [(true, Some([480, 55])), (false, Some([100, 50]))]);

        let mut parent = RECT::default();
        GetWindowRect(viewer.hwnd, &mut parent).unwrap();
        SetWindowPos(
            viewer.hwnd,
            None,
            parent.left + 13,
            parent.top + 23,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
        let mut moved = RECT::default();
        GetWindowRect(hwnd, &mut moved).unwrap();
        assert_eq!([moved.left - rect.left, moved.top - rect.top], [13, 23]);
        let _ = ShowWindow(viewer.hwnd, SW_MINIMIZE);
        assert!(!IsWindowVisible(hwnd).as_bool());
        let _ = ShowWindow(viewer.hwnd, SW_RESTORE);
        assert!(IsWindowVisible(hwnd).as_bool());
    }
    let open = frame.clone();
    test_support::surfaces(&mut frame).retain(|s| s.window_id == root.window_id);
    frame.mapping_id += 1;
    output.present(&viewer, &frame, &image).unwrap();
    // SAFETY: the same reusable popup belongs to this hidden desktop.
    unsafe {
        assert!(!IsWindowVisible(hwnd).as_bool());
    }
    assert_eq!(viewer.size().unwrap(), [400, 280]);
    output.present(&viewer, &open, &image).unwrap();
    viewer.clear_surface();
    // SAFETY: clearing a mapping must also revoke and hide its popup.
    unsafe {
        assert!(!IsWindowVisible(hwnd).as_bool());
    }
    assert!(
        viewer
            .ime_placement(
                &open,
                crate::ime::ImePlacement {
                    caret: [480, 52, 480, 63],
                    document: [400, 35, 525, 100]
                }
            )
            .is_none()
    );
}
