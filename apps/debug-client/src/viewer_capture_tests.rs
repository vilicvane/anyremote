use super::*;

#[test]
fn local_screenshot_focus_loss_ends_only_the_captured_drag() {
    let _classes = VIEWER_CLASS.lock().unwrap();
    let viewer = Viewer::new(true, true).unwrap();
    let surface = viewer.surface_hwnd();
    // Establish capture on a hidden surface without moving the physical mouse
    // or activating a window on the interactive desktop.
    // SAFETY: both HWND and capture belong to the calling test thread.
    unsafe {
        SetCapture(surface);
        assert_eq!(GetCapture(), surface);
        viewer.state.contact.set(7);
        viewer.state.left_press.set(Some((7, [20, 40])));
        drain_routed();

        // A registered hotkey can consume DOWN and deliver only its F10 UP.
        SendMessageW(
            surface,
            WM_KEYUP,
            Some(WPARAM(0x79)),
            Some(LPARAM(0xc0440001u32 as i32 as isize)),
        );
        assert_eq!(GetCapture(), surface);
        assert_eq!(viewer.state.contact.get(), 7);
        let events = drain_routed();
        assert!(
            events
                .iter()
                .any(|(id, event)| *id == viewer.id() && matches!(event, Event::Key(_)))
        );
        assert!(
            !events
                .iter()
                .any(|(_, event)| matches!(event, Event::Focus(false) | Event::CaptureLost))
        );

        SendMessageW(surface, WM_KILLFOCUS, None, None);
        assert!(GetCapture().is_invalid());
        assert_eq!(viewer.state.left_press.get(), None);
        assert_eq!(viewer.state.contact.get(), 0);
        let events = drain_routed();
        assert_eq!(
            events
                .iter()
                .filter(|(id, e)| *id == viewer.id() && matches!(e, Event::Focus(false)))
                .count(),
            1
        );
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, Event::CaptureLost | Event::Button(_, _, _)))
        );
    }
}

#[test]
fn cancelling_a_drag_after_capture_transfers_preserves_the_new_owner() {
    let _classes = VIEWER_CLASS.lock().unwrap();
    let source = Viewer::new(true, true).unwrap();
    let receiver = Viewer::new(true, true).unwrap();
    // SAFETY: use two hidden HWNDs on this thread. User32 sends the real
    // WM_CAPTURECHANGED synchronously when the second window takes capture.
    unsafe {
        SetCapture(source.surface_hwnd());
        source.state.contact.set(9);
        source.state.left_press.set(Some((9, [20, 40])));
        drain_routed();
        SetCapture(receiver.surface_hwnd());
        assert_eq!(GetCapture(), receiver.surface_hwnd());
        assert_eq!(source.state.contact.get(), 0);
        assert_eq!(source.state.left_press.get(), None);
        let events = drain_routed();
        assert_eq!(
            events
                .iter()
                .filter(|(id, e)| *id == source.id() && matches!(e, Event::CaptureLost))
                .count(),
            1
        );

        SendMessageW(source.surface_hwnd(), WM_CANCELMODE, None, None);
        assert_eq!(GetCapture(), receiver.surface_hwnd());
        SendMessageW(receiver.surface_hwnd(), WM_CANCELMODE, None, None);
        assert!(GetCapture().is_invalid());
    }
}
