//! Native carrier tests run on a never-activated desktop; they send no input.
use super::*;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};

unsafe extern "system" fn count_placements(
    hwnd: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        if message == WM_WINDOWPOSCHANGING {
            let count = &*(data as *const Cell<u32>);
            count.set(count.get() + 1);
        }
        DefSubclassProc(hwnd, message, wp, lp)
    }
}

fn fixture_frame(surface: Option<remote_wire::SurfaceKey>, width: u32, height: u32) -> Arc<Frame> {
    let mut response = tests::response_for_test(ResponseKind::Update, 0);
    response.surface = surface;
    response.width = width;
    response.height = height;
    response.geometry = Some(tests::geometry_for_test(1, 0, width, height));
    Arc::new(Frame {
        response,
        bgra: vec![255; width as usize * height as usize * 4].into(),
        received: Instant::now(),
        round_trip_ms: 0.0,
    })
}

#[test]
fn native_popup_extends_outside_root_moves_and_closes_without_stopping_connection() {
    std::thread::spawn(|| unsafe {
        let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
        let name: Vec<_> = format!("AnyRemoteSurfaceTest-{}", std::process::id())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let desktop = CreateDesktopW(
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x10000000,
            None,
        )
        .unwrap();
        SetThreadDesktop(desktop).unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let scene = Arc::new(Mutex::new(ClientScene::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let events = Arc::new(InputSignal::default());
        let notification = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(tests::telemetry_without_writer(false));
        let mut ui = Box::new(Ui {
            shell_preview: RefCell::new(None),
            surface_id: None,
            passive: Cell::new(false),
            scene: scene.clone(),
            children: RefCell::new(vec![]),
            paint_buffer: RefCell::new(None),
            compositor: RefCell::new(None),
            layered_buffer: RefCell::new(None),
            lab_loopback_input: false,
            remote_title: RefCell::new(String::new()),
            frame_hidden: Cell::new(false),
            native_size_move: Cell::new(false),
            gesture: Cell::new(None),
            next_gesture: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            drag_cancelled: Cell::new(false),
            shared: shared.clone(),
            events: events.clone(),
            stop: stop.clone(),
            mouse_down: Cell::new(None),
            mouse_buttons: Cell::new(Default::default()),
            mouse_tracking: Cell::new(false),
            composition_caret: Cell::new(None),
            composition_font: RefCell::new(None),
            composing: Cell::new(false),
            ime_echo: RefCell::new(ImeEchoGuard::default()),
            ime_position: Cell::new(None),
            last_paint: RefCell::new(None),
            preedit: RefCell::new(ime_composition::Composition::default()),
            ime_font: RefCell::new(None),
            ime_scopes: RefCell::new(vec![]),
            remote_ime: RefCell::new(client_ime::Session::default()),
            next_composition: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            ime_target: Cell::new(None),
            ime_canceling: Cell::new(false),
            ime_accepting: Cell::new(true),
            dispatched_key: RefCell::new(None),
            local_keyboard: Cell::new(false),
            notification_pending: notification.clone(),
            telemetry: telemetry.clone(),
            diagnostic_enabled: false,
            requested_commit_id: RefCell::new(None),
            diagnostic_capture: RefCell::new(DiagnosticCapture::default()),
            next_commit_id: Cell::new(0),
            dpi: Cell::new(96),
            content_scale_percent: None,
            dpi_changing: Cell::new(false),
            initializing: Cell::new(true),
        });

        let instance = HINSTANCE(GetModuleHandleW(None).unwrap().0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("AnyRemoteAppClient"),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let root = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AnyRemoteAppClient"),
            w!("Hidden carrier test"),
            WS_OVERLAPPEDWINDOW,
            50,
            50,
            900,
            640,
            None,
            None,
            Some(instance),
            Some((&mut *ui as *mut Ui).cast()),
        )
        .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let frame = fixture_frame(None, 800, 500);
            {
                let mut state = shared.lock().unwrap();
                state.connected = true;
                state.geometry = frame.response.geometry.clone();
                state.frame = Some(frame);
            }
            let key = remote_wire::SurfaceKey {
                id: 7,
                generation: 1,
            };
            let image = fixture_frame(Some(key), 300, 200);
            let state = Arc::new(Mutex::new(Shared {
                connected: true,
                geometry: image.response.geometry.clone(),
                frame: Some(image),
                ..Default::default()
            }));
            let info = remote_wire::SurfaceInfo {
                key,
                pid: 123,
                hwnd: 789,
                owner: 456,
                rect: [760, 30, 1060, 230],
                dpi: 96,
                title: "Menu".into(),
                enabled: true,
                no_activate: true,
                focused: false,
                ready: true,
                maximized: false,
            };
            {
                let mut s = scene.lock().unwrap();
                s.roster.push(info);
                s.states.insert(7, state);
            }
            sync_auxiliary_windows(root, &ui).unwrap();
            let popup = ui.children.borrow()[0].hwnd;
            assert_eq!(GetWindow(popup, GW_OWNER).unwrap(), root);
            assert_ne!(
                GetWindowLongW(popup, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0,
                0
            );
            let mut client = RECT::default();
            GetClientRect(popup, &mut client).unwrap();
            paint_layered(
                popup,
                &ui.children.borrow()[0].ui,
                [client.right, client.bottom],
            )
            .unwrap();
            assert_ne!(
                GetWindowLongW(popup, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                0
            );
            let mut before = RECT::default();
            GetWindowRect(popup, &mut before).unwrap();
            let mut root_rect = RECT::default();
            GetWindowRect(root, &mut root_rect).unwrap();
            assert!(
                before.right > root_rect.right,
                "popup must not be clipped to root"
            );
            SetWindowPos(
                root,
                None,
                root_rect.left + 100,
                root_rect.top + 60,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap();
            let mut after = RECT::default();
            GetWindowRect(popup, &mut after).unwrap();
            assert_eq!(
                [after.left - before.left, after.top - before.top],
                [100, 60]
            );
            // A tooltip overlapping another popup must remain in native scene
            // order across metadata-only updates, with no transient placements.
            let key2 = remote_wire::SurfaceKey {
                id: 8,
                generation: 1,
            };
            let image2 = fixture_frame(Some(key2), 200, 100);
            {
                let mut s = scene.lock().unwrap();
                let mut info2 = s.roster[0].clone();
                info2.key = key2;
                info2.hwnd = 790;
                info2.rect = [800, 40, 1000, 140];
                s.roster.insert(0, info2);
                s.states.insert(
                    8,
                    Arc::new(Mutex::new(Shared {
                        connected: true,
                        geometry: image2.response.geometry.clone(),
                        frame: Some(image2),
                        ..Default::default()
                    })),
                );
            }
            sync_auxiliary_windows(root, &ui).unwrap();
            let tooltip = ui
                .children
                .borrow()
                .iter()
                .find(|c| c.ui.surface_id == Some(8))
                .unwrap()
                .hwnd;
            SetWindowPos(
                popup,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
            .unwrap();
            assert!(reconcile_auxiliary_order(&[tooltip, popup], true).unwrap());
            assert_eq!(GetWindow(tooltip, GW_HWNDNEXT).unwrap(), popup);
            let count = Cell::new(0u32);
            for h in [popup, tooltip] {
                assert!(
                    SetWindowSubclass(
                        h,
                        Some(count_placements),
                        91,
                        (&count as *const Cell<u32>) as usize
                    )
                    .as_bool()
                );
            }
            for _ in 0..32 {
                sync_auxiliary_windows(root, &ui).unwrap();
                assert!(!reconcile_auxiliary_order(&[tooltip, popup], true).unwrap());
                assert_eq!(GetWindow(tooltip, GW_HWNDNEXT).unwrap(), popup);
            }
            assert_eq!(
                count.get(),
                0,
                "stable metadata moved or restacked a native popup"
            );
            assert!(!reconcile_auxiliary_order(&[popup, tooltip], false).unwrap());
            assert_eq!(
                count.get(),
                0,
                "background updates must not raise the application"
            );
            assert!(reconcile_auxiliary_order(&[popup, tooltip], true).unwrap());
            assert_eq!(GetWindow(popup, GW_HWNDNEXT).unwrap(), tooltip);
            for h in [popup, tooltip] {
                assert!(RemoveWindowSubclass(h, Some(count_placements), 91).as_bool());
            }
            // Translation is visible without a new image. Even a pending resize
            // must place the existing carrier immediately without hiding it.
            let mut before = RECT::default();
            GetWindowRect(popup, &mut before).unwrap();
            {
                let mut s = scene.lock().unwrap();
                let info = s.roster.iter_mut().find(|i| i.key.id == 7).unwrap();
                info.rect[0] += 80;
                info.rect[2] += 80;
                info.ready = false;
                s.states[&7]
                    .lock()
                    .unwrap()
                    .geometry
                    .as_mut()
                    .unwrap()
                    .pending_frame = true;
            }
            sync_auxiliary_windows(root, &ui).unwrap();
            let mut moved = RECT::default();
            GetWindowRect(popup, &mut moved).unwrap();
            assert!(
                ((moved.left - before.left) as f64
                    - 80.0 * f64::from(before.right - before.left) / 300.0)
                    .abs()
                    <= 1.0
            );
            assert!(IsWindowVisible(popup).as_bool());
            {
                let mut s = scene.lock().unwrap();
                s.roster.clear();
                s.states.clear();
            }
            sync_auxiliary_windows(root, &ui).unwrap();
            assert!(!IsWindow(Some(popup)).as_bool());
            assert!(ui.children.borrow().is_empty());
            assert!(!stop.load(Ordering::Relaxed));
        }));
        DestroyWindow(root).unwrap();
        drop(ui);
        SetThreadDesktop(original).unwrap();
        CloseDesktop(desktop).unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .join()
    .unwrap();
}
