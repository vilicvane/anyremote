//! Opt-in native keyboard/pointer receipts and reset cleanup in the dedicated VM.

#[cfg(windows)]
mod native {
    use anyremote_input::{Button, KeyIdentity, KeyboardEvent, ReceiveFailure};
    use anyremote_windows_control::{
        ClientPoint, ControlFailure, Error, HeldPointerBounds, InputController, ScreenPoint,
        TrackedWindow, WindowSnapshot, WindowTracker,
    };
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{
                HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
            },
            UI::{
                HiDpi::{
                    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                    SetThreadDpiAwarenessContext,
                },
                Input::KeyboardAndMouse::{
                    EnableWindow, GetAsyncKeyState, GetCapture, GetFocus, ReleaseCapture,
                    SetCapture, SetFocus, VK_F24, VK_LBUTTON,
                },
                WindowsAndMessaging::*,
            },
        },
        core::w,
    };

    thread_local! {
        static DOWNS: Cell<u32> = const { Cell::new(0) };
        static UPS: Cell<u32> = const { Cell::new(0) };
        static LEFT_DOWNS: Cell<u32> = const { Cell::new(0) };
        static LEFT_UPS: Cell<u32> = const { Cell::new(0) };
        static CANCEL_MODES: Cell<u32> = const { Cell::new(0) };
        static UP_AFTER_CANCEL: Cell<bool> = const { Cell::new(false) };
        static ALLOW_CANCEL: Cell<bool> = const { Cell::new(true) };
        static LEFT_DOWN_POSITION: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
        static LEFT_DOWN_CLIENT: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            WM_CANCELMODE => {
                CANCEL_MODES.set(CANCEL_MODES.get() + 1);
                if ALLOW_CANCEL.get() {
                    // SAFETY: cancel this fixture's own active drag before input UP.
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                LEFT_DOWNS.set(LEFT_DOWNS.get() + 1);
                LEFT_DOWN_CLIENT.set((lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32));
                let mut point = POINT::default();
                // SAFETY: record the physical cursor position at our native DOWN.
                let position = unsafe { GetPhysicalCursorPos(&mut point) }
                    .ok()
                    .map(|()| (point.x, point.y));
                LEFT_DOWN_POSITION.set(position);
                // SAFETY: this is the fixture's own mouse press. Its normal drag
                // behavior owns capture until the matching native release arrives.
                unsafe {
                    let _ = SetCapture(hwnd);
                    let _ = SetFocus(Some(hwnd));
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                LEFT_UPS.set(LEFT_UPS.get() + 1);
                UP_AFTER_CANCEL.set(CANCEL_MODES.get() > 0);
                // SAFETY: release the capture acquired by this fixture's DOWN.
                unsafe {
                    let _ = ReleaseCapture();
                }
                return LRESULT(0);
            }
            _ => {}
        }
        if wparam.0 == usize::from(VK_F24.0) {
            match message {
                WM_KEYDOWN => {
                    DOWNS.set(DOWNS.get() + 1);
                    return LRESULT(0);
                }
                WM_KEYUP => {
                    UPS.set(UPS.get() + 1);
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        // SAFETY: Windows supplied these arguments to our live registered proc.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

    impl PhysicalPixels {
        fn new() -> windows::core::Result<Self> {
            // SAFETY: only this fixture thread changes DPI context, before windows exist.
            let previous =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            if previous.0.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            Ok(Self(previous))
        }
    }

    impl Drop for PhysicalPixels {
        fn drop(&mut self) {
            // SAFETY: restore the saved thread context after its fixture is destroyed.
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }

    struct Fixture(HWND);

    impl Fixture {
        fn new() -> windows::core::Result<Self> {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                lpszClassName: w!("AnyRemoteControlInputFixture"),
                ..Default::default()
            };
            // SAFETY: class/proc have static lifetime. This program has one fixture.
            if unsafe { RegisterClassW(&class) } == 0 {
                return Err(windows::core::Error::from_thread());
            }
            // SAFETY: all handles belong to this thread and this dedicated VM.
            let result = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class.lpszClassName,
                    w!("AnyRemote native input fixture: keyboard and pointer cleanup"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    80,
                    80,
                    620,
                    240,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
            };
            match result {
                Ok(hwnd) => Ok(Self(hwnd)),
                Err(error) => {
                    // SAFETY: window creation failed, so the class has no windows.
                    unsafe {
                        let _ = UnregisterClassW(class.lpszClassName, Some(HINSTANCE::default()));
                    }
                    Err(error)
                }
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: this thread owns the fixture window and registered class.
            unsafe {
                if IsWindow(Some(self.0)).as_bool() {
                    let _ = DestroyWindow(self.0);
                }
                let _ = UnregisterClassW(
                    w!("AnyRemoteControlInputFixture"),
                    Some(HINSTANCE::default()),
                );
            }
        }
    }

    struct Cover(HWND);
    impl Cover {
        fn new() -> windows::core::Result<Self> {
            // SAFETY: Reuse the live fixture class for a second owned VM window.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("AnyRemoteControlInputFixture"),
                    w!("AnyRemote first-click foreground cover"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    80,
                    80,
                    620,
                    240,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )?
            };
            Ok(Self(hwnd))
        }
    }
    impl Drop for Cover {
        fn drop(&mut self) {
            // SAFETY: Only destroy the second window owned by this VM example.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    fn snapshot(target: &TrackedWindow) -> Result<WindowSnapshot, Error> {
        // Retry observation only; never retry an injected input operation.
        for _ in 0..16 {
            match target.snapshot() {
                Err(Error::StateChanged) => continue,
                result => return result,
            }
        }
        Err(Error::StateChanged)
    }

    fn verify_begin_click(input: &mut InputController) -> Result<(), Box<dyn std::error::Error>> {
        let cover = Cover::new()?;
        // SAFETY: Select only this example's own new window in the dedicated VM.
        unsafe {
            let _ = SetForegroundWindow(cover.0);
            let _ = SetFocus(Some(cover.0));
        }
        // SAFETY: Read the current foreground HWND without mutating any window.
        if unsafe { GetForegroundWindow() } != cover.0 {
            return Err("first-click cover did not acquire foreground".into());
        }
        let rejected = input
            .keyboard(8, &[KeyboardEvent::KeyboardReset { epoch: 5 }])
            .expect_err("ordinary reset must reject a background target");
        if !matches!(rejected.cause, ControlFailure::Keyboard(ref e)
            if matches!(e.cause, ReceiveFailure::Backend(Error::NotForeground)))
        {
            return Err(format!("unexpected background-reset failure: {rejected}").into());
        }
        let before_receipts = receipts();
        let point = ClientPoint { x: 60, y: 60 };
        let geometry = snapshot(input.target())?;
        // SAFETY: Simulate foreign capture with this example's second owned window.
        unsafe {
            SetCapture(cover.0);
        }
        let foreign = input.begin_click(9, 6, &geometry, point, Button::Left);
        // SAFETY: Release the capture established immediately above even on rejection.
        unsafe {
            let _ = ReleaseCapture();
        }
        if !matches!(foreign, Err(ref e) if matches!(e.cause, ControlFailure::Native(Error::OutsideTarget)))
        {
            return Err(format!("foreign-capture click was not rejected: {foreign:?}").into());
        }
        if input
            .keyboard(10, &[KeyboardEvent::KeyboardReset { epoch: 7 }])
            .is_ok()
        {
            return Err("begin-click background permission escaped into ordinary reset".into());
        }
        let mut stale = snapshot(input.target())?;
        stale.client.left -= 1;
        let rejected = input.begin_click(11, 8, &stale, point, Button::Left);
        if !matches!(rejected, Err(ref e) if matches!(e.cause, ControlFailure::Native(Error::StaleGeometry)))
        {
            return Err(format!("stale click geometry was not rejected: {rejected:?}").into());
        }
        wait_receipt(before_receipts)?;
        let geometry = snapshot(input.target())?;
        let cancel_modes = CANCEL_MODES.get();
        let accepted = input.begin_click(12, 9, &geometry, point, Button::Left)?;
        if !accepted.synchronized || accepted.epoch != 9 || !input.owns_button(Button::Left) {
            return Err("begin-click did not retain synchronized DOWN ownership".into());
        }
        let mut expected = before_receipts;
        expected[2] += 1;
        wait_receipt(expected)?;
        verify_down_position(&geometry, point)?;
        if CANCEL_MODES.get() != cancel_modes {
            return Err("begin-click reset after DOWN cancelled the new drag".into());
        }
        let held = input.keyboard_state();
        for (sequence, epoch) in [(12, 10), (13, 9)] {
            if input
                .begin_click(sequence, epoch, &geometry, point, Button::Left)
                .is_ok()
                || input.keyboard_state() != held
                || !input.owns_button(Button::Left)
            {
                return Err("stale begin-click disturbed current mouse ownership".into());
            }
        }
        input.button(
            9,
            &stale,
            ClientPoint { x: -100, y: -100 },
            Button::Left,
            false,
        )?;
        expected[3] += 1;
        wait_receipt(expected)?;
        if input.owns_button(Button::Left) || CANCEL_MODES.get() != cancel_modes {
            return Err("begin-click normal UP did not finish without cancellation".into());
        }
        println!(
            "begin_click=true background_reset_rejected=true foreign_capture_rejected=true stale_geometry_rejected=true stale_click_preserved_drag=true exactly_one_down_up=true"
        );
        Ok(())
    }

    fn receipts() -> [u32; 4] {
        [DOWNS.get(), UPS.get(), LEFT_DOWNS.get(), LEFT_UPS.get()]
    }

    fn verify_scope(
        input: &mut InputController,
        tracker: &WindowTracker,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let primary = input.target().clone();
        let modal = Cover::new()?;
        let member = tracker.track(modal.0)?;
        let before = input.keyboard_state();
        input.set_targets(&[primary.clone(), member.clone()])?;
        if input.keyboard_state() != before {
            return Err("adding a scope member changed keyboard ownership".into());
        }
        if input.set_targets(std::slice::from_ref(&member)).is_ok()
            || input
                .set_targets(&[primary.clone(), member.clone(), member.clone()])
                .is_ok()
            || input.keyboard_state() != before
        {
            return Err("invalid scope update changed existing ownership".into());
        }
        // SAFETY: This VM fixture owns both windows. Simulate a disabled owner
        // and an independently focused modal member without another controller.
        unsafe {
            let _ = EnableWindow(primary.hwnd(), false);
            let _ = SetForegroundWindow(modal.0);
            let _ = SetFocus(Some(modal.0));
        }
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let mut expected = receipts();
            input.keyboard(20, &[KeyboardEvent::KeyboardReset { epoch: 20 }])?;
            input.keyboard(21, &[key(20, true)])?;
            expected[0] += 1;
            wait_receipt(expected)?;
            let geometry = snapshot(&member)?;
            input.button(
                20,
                &geometry,
                ClientPoint { x: 60, y: 60 },
                Button::Left,
                true,
            )?;
            expected[2] += 1;
            wait_receipt(expected)?;
            ALLOW_CANCEL.set(false);
            let removal = input.set_targets(std::slice::from_ref(&primary));
            if !matches!(removal, Err(ref error) if error.cleanup.is_some())
                || !input.owns_button(Button::Left)
                || input.keyboard_state().synchronized
            {
                return Err("failed member removal discarded scoped ownership".into());
            }
            expected[1] += 1;
            wait_receipt(expected)?;
            ALLOW_CANCEL.set(true);
            // The failed replacement must retain the old modal authorization,
            // so this reset can finish the previously rejected pointer cleanup.
            input.keyboard(22, &[KeyboardEvent::KeyboardReset { epoch: 21 }])?;
            expected[3] += 1;
            wait_receipt(expected)?;
            if input.owns_button(Button::Left) {
                return Err("scoped reset did not release the modal button".into());
            }
            input.set_targets(std::slice::from_ref(&primary))?;
            if input.keyboard_state().synchronized {
                return Err("scope removal did not invalidate the old input epoch".into());
            }
            println!(
                "scope=true disabled_primary_modal_input=true removal_failure_preserved_scope=true scoped_capture_cleanup=true"
            );
            Ok(())
        })();
        ALLOW_CANCEL.set(true);
        let cleanup = input.release_all();
        // SAFETY: Restore only this fixture's owner after the modal test, on all
        // result paths, before the modal and controller are destroyed.
        unsafe {
            let _ = EnableWindow(primary.hwnd(), true);
            let _ = SetForegroundWindow(primary.hwnd());
            let _ = SetFocus(Some(primary.hwnd()));
        }
        cleanup?;
        result
    }

    fn wait_receipt(expected: [u32; 4]) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: dispatch only this thread's messages. Receipt counts are
            // updated exclusively by its window procedure, not by SendInput results.
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    if message.message == WM_QUIT {
                        return Err("fixture closed before input receipt".into());
                    }
                    DispatchMessageW(&message);
                }
            }
            let actual = receipts();
            if actual == expected {
                return Ok(());
            }
            if actual
                .iter()
                .zip(expected)
                .any(|(actual, expected)| *actual > expected)
            {
                return Err(format!(
                    "unexpected native receipts: actual={actual:?} expected={expected:?}"
                )
                .into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "native receipt timeout: actual={actual:?} expected={expected:?}"
                )
                .into());
            }
            // SAFETY: no borrowed handles; this waits for native messages with a
            // failure deadline, without a pacing timer or injecting additional input.
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    None,
                    remaining.as_millis().max(1) as u32,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if result == WAIT_FAILED {
                return Err(windows::core::Error::from_thread().into());
            }
            if result == WAIT_TIMEOUT {
                return Err("native input receipt deadline expired".into());
            }
        }
    }

    fn key(epoch: u64, down: bool) -> KeyboardEvent {
        KeyboardEvent::KeyEvent {
            epoch,
            key: KeyIdentity {
                virtual_key: VK_F24.0,
                scan_code: 0,
                extended: false,
            },
            down,
            repeat: false,
            repeat_count: 1,
            system: false,
        }
    }

    fn verify_down_position(
        geometry: &WindowSnapshot,
        point: ClientPoint,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let expected = (
            geometry.client.left + point.x,
            geometry.client.top + point.y,
        );
        let actual = LEFT_DOWN_POSITION.get();
        if actual != Some(expected) {
            return Err(format!(
                "native pointer position: actual={actual:?} expected={expected:?}"
            )
            .into());
        }
        let client = LEFT_DOWN_CLIENT.get();
        if client != (point.x, point.y) {
            return Err(
                format!("native client position: actual={client:?} expected={point:?}").into(),
            );
        }
        println!("left_down_physical={expected:?} left_down_client={client:?}");
        Ok(())
    }

    fn verify_pending_cleanup(tracked: TrackedWindow) -> Result<(), Box<dyn std::error::Error>> {
        let mut expected = receipts();
        let mut input = Some(InputController::new(tracked.clone())?);
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let controller = input.as_mut().unwrap();
            controller.keyboard(1, &[KeyboardEvent::KeyboardReset { epoch: 10 }])?;
            let geometry = tracked.snapshot()?;
            controller.button(
                10,
                &geometry,
                ClientPoint { x: 60, y: 60 },
                Button::Left,
                true,
            )?;
            expected[2] += 1;
            wait_receipt(expected)?;
            verify_down_position(&geometry, ClientPoint { x: 60, y: 60 })?;

            // Simulate an application refusing to cancel its drag. Cleanup must
            // retain ownership, and Drop must quarantine the unfinished release.
            ALLOW_CANCEL.set(false);
            if controller.release_all().is_ok() || !controller.owns_button(Button::Left) {
                return Err("failed capture cancellation lost mouse cleanup ownership".into());
            }
            wait_receipt(expected)?;
            // SAFETY: only this thread's own fixture acquired mouse capture.
            if unsafe { GetCapture() } != tracked.hwnd() {
                return Err("rejected cancellation unexpectedly released native capture".into());
            }
            drop(input.take());
            if !matches!(
                InputController::new(tracked.clone()),
                Err(Error::CleanupPending)
            ) {
                return Err("dropped unfinished cleanup did not quarantine the desktop".into());
            }
            ALLOW_CANCEL.set(true);
            InputController::recover_pending()?;
            expected[3] += 1;
            wait_receipt(expected)?;
            // SAFETY: recovery has dispatched the fixture's native button UP.
            let released = unsafe {
                GetCapture() == HWND::default() && GetAsyncKeyState(i32::from(VK_LBUTTON.0)) >= 0
            };
            if !released {
                return Err("pending cleanup recovery left native mouse state held".into());
            }
            input = Some(InputController::new(tracked.clone())?);
            Ok(())
        })();

        // Every assertion path re-enables fixture cancellation, then retries only
        // this process's owned input before destroying its tracked target window.
        ALLOW_CANCEL.set(true);
        let active_cleanup = input.as_mut().map(InputController::release_all).transpose();
        drop(input.take());
        let pending_cleanup = InputController::recover_pending();
        if let Err(error) = active_cleanup {
            return Err(
                format!("fixture result={result:?}; active cleanup failed: {error}").into(),
            );
        }
        if let Err(error) = pending_cleanup {
            return Err(
                format!("fixture result={result:?}; pending cleanup failed: {error}").into(),
            );
        }
        result
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        if std::env::var("COMPUTERNAME").as_deref() != Ok("ANYREMOTE-LAB") {
            return Err("input_fixture only runs in the dedicated ANYREMOTE-LAB VM".into());
        }
        let _physical_pixels = PhysicalPixels::new()?;
        let fixture = Fixture::new()?;
        // A background task launcher may inherit a hidden startup show state.
        // SAFETY: reveal only our own acceptance window without moving/resizing it.
        unsafe {
            SetWindowPos(
                fixture.0,
                None,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            )?;
        }
        // SAFETY: request foreground only for this newly created fixture in the VM.
        unsafe {
            let _ = SetForegroundWindow(fixture.0);
        }
        // SAFETY: read native foreground state without changing another process.
        if unsafe { GetForegroundWindow() } != fixture.0 {
            return Err(
                "Windows did not grant this fixture foreground; no input was injected".into(),
            );
        }
        // SAFETY: select only this thread's own newly created foreground window.
        unsafe {
            let _ = SetFocus(Some(fixture.0));
        }
        // SAFETY: GetFocus queries this thread's input queue without mutation.
        if unsafe { GetFocus() } != fixture.0 {
            return Err("fixture did not acquire keyboard focus; no input was injected".into());
        }
        let tracker = WindowTracker::new()?;
        let tracked = tracker.track(fixture.0)?;
        let mut input = InputController::new(tracked.clone())?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            input.keyboard(1, &[KeyboardEvent::KeyboardReset { epoch: 1 }])?;
            input.keyboard(2, &[key(1, true)])?;
            wait_receipt([1, 0, 0, 0])?;
            if input.keyboard_state().pressed.len() != 1 {
                return Err("accepted F24 DOWN was not retained for cleanup".into());
            }
            input.release_all()?;
            wait_receipt([1, 1, 0, 0])?;
            if !input.keyboard_state().pressed.is_empty() {
                return Err("F24 cleanup ownership remains pending".into());
            }

            input.keyboard(3, &[KeyboardEvent::KeyboardReset { epoch: 2 }])?;
            input.keyboard(4, &[key(2, true), key(2, false)])?;
            wait_receipt([2, 2, 0, 0])?;

            input.keyboard(5, &[KeyboardEvent::KeyboardReset { epoch: 3 }])?;
            let geometry = input.target().snapshot()?;
            let point = ClientPoint { x: 60, y: 60 };
            input.move_pointer(3, &geometry, point)?;
            input.button(3, &geometry, point, Button::Left, true)?;
            wait_receipt([2, 2, 1, 0])?;
            verify_down_position(&geometry, point)?;
            if !input.owns_button(Button::Left) {
                return Err("accepted mouse DOWN was not retained for cleanup".into());
            }
            // Capture acquired by this accepted DOWN must not retire otherwise
            // unchanged geometry during the same drag gesture.
            let submitted = input.try_move_held_pointer_with_receipt(
                3,
                &geometry,
                point,
                HeldPointerBounds::Exact,
            )?;
            if submitted
                != Some(ScreenPoint {
                    x: geometry.client.left + point.x,
                    y: geometry.client.top + point.y,
                })
            {
                return Err("owned capture did not submit the expected screen point".into());
            }
            input.keyboard(6, &[KeyboardEvent::KeyboardReset { epoch: 4 }])?;
            wait_receipt([2, 2, 1, 1])?;
            if input.owns_button(Button::Left) {
                return Err("keyboard reset did not release mouse ownership".into());
            }
            // SAFETY: capture is thread-local; only our fixture acquires it.
            let capture = unsafe { GetCapture() };
            if CANCEL_MODES.get() != 1 || !UP_AFTER_CANCEL.get() || capture != HWND::default() {
                return Err("pointer reset did not cancel capture before its native UP".into());
            }
            input.keyboard(7, &[key(4, true)])?;
            wait_receipt([3, 2, 1, 1])?;
            let held = input.keyboard_state();
            if input.move_pointer(3, &geometry, point).is_ok() {
                return Err("pointer command from the retired epoch was accepted".into());
            }
            if input.keyboard_state() != held || held.pressed.len() != 1 {
                return Err("stale pointer traffic disturbed newer keyboard ownership".into());
            }
            input.release_all()?;
            wait_receipt([3, 3, 1, 1])?;
            // SAFETY: receipt of the matching UP has already been dispatched.
            if unsafe { GetAsyncKeyState(i32::from(VK_F24.0)) } < 0 {
                return Err("F24 remains held after the fixture received UP".into());
            }
            // SAFETY: the fixture has received the matching native button UP.
            if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0 {
                return Err("left mouse button remains held after reset".into());
            }
            verify_begin_click(&mut input)?;
            verify_scope(&mut input, &tracker)?;
            Ok(())
        })();
        if result.is_err() {
            // SAFETY: diagnostics only read the current thread and foreground.
            let (foreground, focus) = unsafe { (GetForegroundWindow(), GetFocus()) };
            eprintln!(
                "receipts={:?} keyboard={:?} foreground={foreground:?} focus={focus:?} target={:?}",
                receipts(),
                input.keyboard_state(),
                input.target().snapshot(),
            );
        }
        // Cleanup is attempted on both success and every receipt/assertion failure.
        let cleanup = input.release_all();
        if let Err(error) = cleanup {
            return Err(format!("fixture result={result:?}; final cleanup failed: {error}").into());
        }
        result?;
        drop(input);
        verify_pending_cleanup(tracked)?;
        println!(
            "passed=true f24_down_receipts={} f24_up_receipts={} left_down_receipts={} left_up_receipts={} cancel_mode_receipts={} up_after_cancel={} quarantine_recovered=true owned_keys=0 owned_buttons=0",
            DOWNS.get(),
            UPS.get(),
            LEFT_DOWNS.get(),
            LEFT_UPS.get(),
            CANCEL_MODES.get(),
            UP_AFTER_CANCEL.get(),
        );
        Ok(())
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows in the dedicated ANYREMOTE-LAB VM.");
}
