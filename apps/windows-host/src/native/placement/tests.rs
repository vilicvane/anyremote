use super::*;

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn in_bounds_anchor_is_preserved_and_translation_is_minimal() {
    let work = rect(20, 40, 1020, 740);
    assert_eq!(
        fit_outer_rect([100, 120], [300, 200], work).unwrap(),
        rect(100, 120, 400, 320)
    );
    assert_eq!(
        fit_outer_rect([950, 690], [300, 200], work).unwrap(),
        rect(720, 540, 1020, 740)
    );
    assert_eq!(
        fit_outer_rect([-100, 0], [300, 200], work).unwrap(),
        rect(20, 40, 320, 240)
    );
}

#[test]
fn oversized_outer_extent_uses_work_area_not_full_monitor() {
    let work = rect(40, 30, 1920, 1040);
    assert_eq!(fit_outer_rect([0, 0], [2000, 1200], work).unwrap(), work);
    assert_eq!(
        fit_outer_rect([100, 100], [500, 1200], work).unwrap(),
        rect(100, 30, 600, 1040)
    );
}

#[test]
fn negative_monitor_and_out_of_i32_candidates_are_clamped_before_conversion() {
    let work = rect(-1920, -1080, 0, -40);
    assert_eq!(
        fit_outer_rect([-2000, -1200], [640, 480], work).unwrap(),
        rect(-1920, -1080, -1280, -600)
    );
    assert_eq!(
        fit_outer_rect([i64::MAX, i64::MIN], [640, 480], work).unwrap(),
        rect(-640, -1080, 0, -600)
    );
    let wide = rect(i32::MIN, i32::MIN, i32::MAX, i32::MAX);
    assert_eq!(
        fit_outer_rect([i64::MAX; 2], [i32::MAX; 2], wide).unwrap(),
        rect(0, 0, i32::MAX, i32::MAX)
    );
}

#[test]
fn empty_work_areas_and_nonpositive_extents_are_rejected() {
    for work in [rect(1, 0, 1, 20), rect(0, 2, 10, 1)] {
        assert!(fit_outer_rect([0, 0], [10, 10], work).is_err());
    }
    for extent in [[0, 20], [20, -1]] {
        assert!(fit_outer_rect([0, 0], extent, rect(0, 0, 100, 100)).is_err());
    }
}

#[test]
fn invisible_dwm_resize_border_expands_fit_without_allowing_client_outside_work_area() {
    let work = rect(0, 0, 3840, 1032);
    // 96 DPI Win11 custom-frame window (nc=8, inv=7, system resize frame limit=9).
    let window = rect(1450, 196, 2389, 837);
    let client = rect(1458, 196, 2381, 829);
    let extended = rect(1457, 196, 2382, 830);
    let expanded = expand_fit_for_frame(window, client, Some(extended), [9, 9], work);
    assert_eq!(expanded, rect(-8, 0, 3848, 1040));
    // Snapped 1918x1030 client (1934x1038 outer) fits with zero vertical clamping.
    let fitted = fit_outer_rect([1450, 196], [1934, 1038], expanded).unwrap();
    assert_eq!([fitted.width(), fitted.height()], [1934, 1038]);
    // Client rectangle stays strictly inside rcWork on every edge.
    assert!(fitted.top >= work.top && fitted.bottom - 8 <= work.bottom);
    assert!(fitted.left + 8 >= work.left && fitted.right - 8 <= work.right);

    // Invalid client outside outer window falls back unchanged.
    assert_eq!(
        expand_fit_for_frame(
            window,
            rect(1440, 196, 2381, 829),
            Some(extended),
            [9, 9],
            work
        ),
        work
    );
}

#[test]
fn high_dpi_unrounded_remote_frame_does_not_clamp_snapped_client_height() {
    let work = rect(0, 0, 3840, 2064);
    // 192 DPI (200%) remote window with CornerSquareGuard (DWMWCP_DONOTROUND):
    // DWM shrinks extended-frame inset from 11px to 7px while Win32 NC border
    // remains 13px (SM_CXSIZEFRAME=5 + SM_CXPADDEDBORDER=8 + SM_CXBORDER=1 = 14).
    let window = rect(-11, 0, 1931, 2071);
    let client = rect(2, 0, 1918, 2058);
    let extended = rect(-4, 0, 1924, 2064);
    let expanded = expand_fit_for_frame(window, client, Some(extended), [14, 14], work);
    assert_eq!(expanded, rect(-13, 0, 3853, 2077));
    // Local snapped viewer (corner=0, inv=11) requests 1916x2062 client
    // (1942x2075 outer). Must fit without clamping 2075 -> 2071 (-4px bottom gap).
    let fitted = fit_outer_rect([-11, 0], [1942, 2075], expanded).unwrap();
    assert_eq!([fitted.width(), fitted.height()], [1942, 2075]);
    assert!(fitted.left + 13 >= work.left && fitted.right - 13 <= work.right);
    assert!(fitted.top >= work.top && fitted.bottom - 13 <= work.bottom);

    // Full-work-area snapped window (3836x2062 client, 3862x2075 outer) also fits
    // without horizontal or vertical clamping.
    let full = fit_outer_rect([-11, 0], [3862, 2075], expanded).unwrap();
    assert_eq!([full.width(), full.height()], [3862, 2075]);
    assert!(full.left + 13 >= work.left && full.right - 13 <= work.right);
    assert!(full.top >= work.top && full.bottom - 13 <= work.bottom);

    // Standard system-caption window at 192 DPI (nc_top=58, nc_side/bottom=13,
    // inv=[7,0,7,7]): top title bar stays inside work while bottom expands 13px.
    let std_window = rect(100, 100, 1100, 900);
    let std_client = rect(113, 158, 1087, 887);
    let std_extended = rect(107, 100, 1093, 893);
    let std_expanded =
        expand_fit_for_frame(std_window, std_client, Some(std_extended), [14, 14], work);
    assert_eq!(std_expanded, rect(-13, 0, 3853, 2077));

    // Oversized custom non-client bottom region (e.g. 200px) is capped at the
    // DPI system resize frame limit rather than letting it spill off-screen.
    let deep_nc_client = rect(113, 100, 1087, 700);
    let capped = expand_fit_for_frame(std_window, deep_nc_client, None, [14, 14], work);
    assert_eq!(capped, rect(-13, 0, 3853, 2078));
}

#[test]
fn plans_are_sendable_without_promoting_native_handles_to_authority() {
    fn send<T: Send>() {}
    send::<ResizePlan>();
}

#[test]
fn offscreen_press_fits_a_normal_window_and_exposes_an_oversized_window_at_its_own_size() {
    assert_eq!(
        translated_for_press(
            rect(719, -54, 2959, 1209),
            [988, -5],
            rect(0, 0, 3840, 2064)
        )
        .unwrap(),
        rect(719, 0, 2959, 1263)
    );
    assert_eq!(
        translated_for_press(
            rect(-2600, -700, -200, 1200),
            [-2580, -40],
            rect(-1920, 0, 0, 1080)
        )
        .unwrap(),
        rect(-1940, -660, 460, 1240)
    );
    assert!(translated_for_press(rect(0, 0, 50, 40), [50, 20], rect(0, 0, 60, 50)).is_err());
}

mod native {
    use super::*;
    use crate::{native::PhysicalPixels, runtime::native_test_desktop};
    use anyremote_windows_control::WindowTracker;
    use std::cell::Cell;
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, WPARAM},
            UI::WindowsAndMessaging::*,
        },
        core::w,
    };

    thread_local! {
        static MAX_WIDTH: Cell<i32> = const { Cell::new(i32::MAX) };
        static WRITES: Cell<usize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == WM_WINDOWPOSCHANGING {
            // SAFETY: User32 provides a writable WINDOWPOS for this callback.
            let position = unsafe { &mut *(lp.0 as *mut WINDOWPOS) };
            WRITES.with(|value| value.set(value.get() + 1));
            if !position.flags.contains(SWP_NOSIZE) {
                position.cx = position.cx.min(MAX_WIDTH.with(Cell::get));
            }
        }
        // SAFETY: forward this own fixture's original callback arguments.
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    struct Fixture {
        target: TrackedWindow,
        marker: TrackedWindow,
        tracker: WindowTracker,
    }
    impl Fixture {
        fn new() -> Self {
            let class = w!("AnyRemoteNativeWorkAreaFixture");
            let wc = WNDCLASSW {
                lpszClassName: class,
                lpfnWndProc: Some(procedure),
                ..Default::default()
            };
            // SAFETY: both hidden windows belong only to this private non-input desktop/thread.
            let (hwnd, marker) = unsafe {
                assert_ne!(RegisterClassW(&wc), 0);
                (
                    CreateWindowExW(
                        WS_EX_NOACTIVATE,
                        class,
                        None,
                        WS_OVERLAPPEDWINDOW,
                        30,
                        30,
                        300,
                        200,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap(),
                    CreateWindowExW(
                        WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        None,
                        WS_POPUP,
                        0,
                        0,
                        20,
                        20,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap(),
                )
            };
            let tracker = WindowTracker::new().unwrap();
            let target = tracker.track(hwnd).unwrap();
            let marker = tracker.track(marker).unwrap();
            let this = Self {
                target,
                marker,
                tracker,
            };
            this.seal();
            this
        }
        fn seal(&self) {
            native_test_desktop::location_marker(&self.tracker, &self.marker);
        }
        fn move_own(&self, left: i32, top: i32) {
            // SAFETY: only the fixture HWND on the private desktop is moved without activation.
            unsafe {
                SetWindowPos(
                    self.target.hwnd(),
                    None,
                    left,
                    top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
                .unwrap()
            };
            self.seal();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: these are this thread's own hidden HWNDs. No input-desktop resources.
            unsafe {
                DestroyWindow(self.target.hwnd()).unwrap();
                DestroyWindow(self.marker.hwnd()).unwrap();
                UnregisterClassW(w!("AnyRemoteNativeWorkAreaFixture"), None).unwrap();
            }
        }
    }

    #[test]
    fn unreachable_press_moves_only_its_sealed_normal_root_without_resizing_or_replaying() {
        if native_test_desktop::isolated(concat!(
            module_path!(),
            "::unreachable_press_moves_only_its_sealed_normal_root_without_resizing_or_replaying"
        )) {
            return;
        }
        native_test_desktop::run(|| {
            let _dpi = PhysicalPixels::new().unwrap();
            let fixture = Fixture::new();
            // SAFETY: this window belongs to this private non-input desktop.
            unsafe {
                let _ = ShowWindow(fixture.target.hwnd(), SW_SHOWNOACTIVATE);
            }
            fixture.seal();
            let initial = fixture.target.snapshot().unwrap();
            let area = WorkArea::for_window(&fixture.target).unwrap();
            let client_point = anyremote_windows_control::ClientPoint { x: 5, y: 2 };
            // SAFETY: read-only value query under this thread's physical DPI scope.
            let virtual_top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
            let top = virtual_top - (initial.client.top - initial.window.top) - 7;
            fixture.move_own(area.work.left + 30, top);
            let before = fixture.target.snapshot().unwrap();
            let plan = ResizePlan::for_offscreen_press(&before, client_point, area).unwrap();
            fixture.move_own(before.window.left + 4, top);
            WRITES.with(|value| value.set(0));
            assert!(
                apply_resize_plan(&fixture.target, &plan)
                    .unwrap_err()
                    .is::<ResizeNotApplied>()
            );
            assert_eq!(WRITES.with(Cell::get), 0);
            let before = fixture.target.snapshot().unwrap();
            let plan = ResizePlan::for_offscreen_press(&before, client_point, area).unwrap();
            // The custom HWND would clamp any actual resize attempt.
            MAX_WIDTH.with(|value| value.set(10));
            apply_resize_plan(&fixture.target, &plan).unwrap();
            fixture.seal();
            assert_eq!(WRITES.with(Cell::get), 1);
            let after = fixture.target.snapshot().unwrap();
            assert_eq!(after.window, plan.outer);
            assert_eq!([after.client.width(), after.client.height()], plan.client);
            assert!(ResizePlan::for_offscreen_press(&after, client_point, area).is_err());
        });
    }

    #[test]
    fn same_size_offscreen_plan_moves_once_and_reports_real_app_constraints() {
        if native_test_desktop::isolated(concat!(
            module_path!(),
            "::same_size_offscreen_plan_moves_once_and_reports_real_app_constraints"
        )) {
            return;
        }
        native_test_desktop::run(|| {
            let _dpi = PhysicalPixels::new().unwrap();
            let fixture = Fixture::new();
            let area = WorkArea::for_window(&fixture.target).unwrap();
            let initial = fixture.target.snapshot().unwrap();
            // Keep most of the root on its original monitor even on a host
            // whose neighboring monitors touch these edges. Only 20px spill
            // outside rcWork; moving its whole body next door tests a different gate.
            fixture.move_own(
                area.work.right - i32::try_from(initial.window.width()).unwrap() + 20,
                area.work.bottom - i32::try_from(initial.window.height()).unwrap() + 20,
            );
            assert_eq!(WorkArea::for_window(&fixture.target).unwrap(), area);
            let before = fixture.target.snapshot().unwrap();
            let size = [before.client.width(), before.client.height()];
            let plan = ResizePlan::new(&before, size, area).unwrap();
            assert!(!plan.is_noop());
            assert_eq!(plan.client, size);
            WRITES.with(|value| value.set(0));
            apply_resize_plan(&fixture.target, &plan).unwrap();
            assert_eq!(WRITES.with(Cell::get), 1);
            fixture.seal();
            let actual = fixture.target.snapshot().unwrap();
            assert_eq!(actual.window, plan.outer);
            assert_eq!([actual.client.width(), actual.client.height()], size);
            assert!(!actual.visible && !actual.foreground);

            let noop = ResizePlan::new(&actual, size, area).unwrap();
            assert!(noop.is_noop());
            // Reuse this HWND's already accepted extent rather than assuming
            // a 200px caption can satisfy the OS minimum at every host DPI.
            let limit = actual.window.width();
            MAX_WIDTH.with(|value| value.set(i32::try_from(limit).unwrap()));
            let constrained =
                ResizePlan::new(&actual, [size[0] + 300, size[1] + 100], area).unwrap();
            assert!(constrained.outer.width() > limit);
            WRITES.with(|value| value.set(0));
            apply_resize_plan(&fixture.target, &constrained).unwrap();
            assert_eq!(WRITES.with(Cell::get), 1);
            fixture.seal();
            let actual = fixture.target.snapshot().unwrap();
            assert_eq!(actual.window.width(), limit);
            assert_ne!(actual.window, constrained.outer);
            MAX_WIDTH.with(|value| value.set(i32::MAX));
        });
    }

    #[test]
    fn client_taskbar_reservation_fits_the_window_on_the_actual_remote_monitor() {
        if native_test_desktop::isolated(concat!(
            module_path!(),
            "::client_taskbar_reservation_fits_the_window_on_the_actual_remote_monitor"
        )) {
            return;
        }
        native_test_desktop::run(|| {
            let _dpi = PhysicalPixels::new().unwrap();
            let fixture = Fixture::new();
            let area = WorkArea::for_window(&fixture.target).unwrap();
            let original = fixture.target.snapshot().unwrap();
            fixture.move_own(
                area.work.left,
                area.work.bottom - i32::try_from(original.window.height()).unwrap(),
            );
            let before = fixture.target.snapshot().unwrap();
            let client_work = Rect {
                bottom: area.work.bottom - 48,
                ..area.work
            };
            let size = [before.client.width(), before.client.height()];
            let plan = ResizePlan::fit_to(&before, size, area, client_work).unwrap();
            assert_eq!(plan.outer.bottom, client_work.bottom);
            apply_resize_plan(&fixture.target, &plan).unwrap();
            fixture.seal();
            let after = fixture.target.snapshot().unwrap();
            assert_eq!(after.window, plan.outer);
            assert_eq!([after.client.width(), after.client.height()], size);
            assert_eq!(WorkArea::for_window(&fixture.target).unwrap(), area);
        });
    }

    #[test]
    fn stale_baseline_or_work_area_is_rejected_before_any_write() {
        if native_test_desktop::isolated(concat!(
            module_path!(),
            "::stale_baseline_or_work_area_is_rejected_before_any_write"
        )) {
            return;
        }
        native_test_desktop::run(|| {
            let _dpi = PhysicalPixels::new().unwrap();
            let fixture = Fixture::new();
            let area = WorkArea::for_window(&fixture.target).unwrap();
            let before = fixture.target.snapshot().unwrap();
            let plan = ResizePlan::new(&before, [400, 300], area).unwrap();
            fixture.move_own(before.window.left + 10, before.window.top + 10);
            WRITES.with(|value| value.set(0));
            let rejected = apply_resize_plan(&fixture.target, &plan).unwrap_err();
            let rejected = rejected.downcast_ref::<ResizeNotApplied>().unwrap();
            assert!(matches!(
                rejected
                    .0
                    .downcast_ref::<anyremote_windows_control::Error>(),
                Some(anyremote_windows_control::Error::StateChanged)
            ));
            assert_eq!(WRITES.with(Cell::get), 0);

            let before = fixture.target.snapshot().unwrap();
            let mut plan = ResizePlan::new(&before, [400, 300], area).unwrap();
            plan.area.work.left += 1;
            assert!(
                apply_resize_plan(&fixture.target, &plan)
                    .unwrap_err()
                    .is::<ResizeNotApplied>()
            );
            assert_eq!(WRITES.with(Cell::get), 0);
            let mut other = before.clone();
            // Focus/title/same-shape WinEvents bump input_revision without changing
            // geometry or placement; they must not spuriously starve resize plans.
            other.input_revision += 1;
            assert!(plan.matches_before(&other));
            other = before.clone();
            other.layout_revision += 1;
            assert!(!plan.matches_before(&other));
            other = before.clone();
            other.position_revision += 1;
            assert!(!plan.matches_before(&other));
            other = before.clone();
            other.maximized = true;
            assert!(ResizePlan::new(&other, [400, 300], area).is_err());
            other = before;
            other.client.left = other.window.left - 1;
            assert!(ResizePlan::new(&other, [400, 300], area).is_err());
        });
    }
}
