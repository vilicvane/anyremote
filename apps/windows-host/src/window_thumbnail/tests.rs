use super::*;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, PAINTSTRUCT,
        },
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

#[test]
fn aspect_bound_never_upscales_or_exceeds_the_private_budget() {
    for (source, expected) in [
        ([640, 480], [144, 108]),
        ([1920, 1080], [192, 108]),
        ([8, 4], [8, 4]),
        ([1, 8192], [1, 108]),
        ([8192, 1], [192, 1]),
    ] {
        let bytes = vec![255; source[0] as usize * source[1] as usize * 4];
        let result = worker::shrink(source, &bytes).unwrap();
        assert_eq!([result.width, result.height], expected);
        assert_eq!(
            result.rgba.len(),
            expected[0] as usize * expected[1] as usize * 4
        );
    }
}

#[test]
fn pixels_are_straight_rgba_and_transparent_rgb_is_zero() {
    let result = worker::shrink([2, 1], &[16, 32, 64, 128, 0, 0, 0, 0]).unwrap();
    assert_eq!(result.rgba, [128, 64, 32, 128, 0, 0, 0, 0]);
    assert!(worker::shrink([0, 1], &[]).is_err());
    assert!(worker::shrink([1, 1], &[0; 3]).is_err());
    assert!(worker::shrink([8192, 8192], &[]).is_err());
}

#[test]
fn box_filter_reads_every_edge_without_crossing_the_source() {
    let mut bytes = vec![0; 384 * 108 * 4];
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&[0, 0, 255, 255]);
    }
    for y in 0..108 {
        bytes[(y * 384 + 383) * 4..(y * 384 + 384) * 4].copy_from_slice(&[255, 0, 0, 255]);
    }
    let result = worker::shrink([384, 108], &bytes).unwrap();
    assert_eq!([result.width, result.height], [192, 54]);
    assert_eq!(&result.rgba[result.rgba.len() - 4..], &[128, 0, 128, 255]);
}

#[test]
fn packet_bounds_reject_truncation_extra_data_and_allocation_bombs() {
    let image = Thumbnail {
        width: 1,
        height: 1,
        rgba: vec![1, 2, 3, 4],
    };
    let mut bytes = Vec::new();
    write_packet(&mut bytes, &image, MAX_REPLY).unwrap();
    let decoded: Thumbnail = read_packet(&mut bytes.as_slice(), MAX_REPLY).unwrap();
    assert_eq!(decoded.rgba, image.rgba);
    let mut extra = bytes.clone();
    extra.push(1);
    assert!(read_packet::<Thumbnail>(&mut extra.as_slice(), MAX_REPLY).is_err());
    assert!(read_packet::<Thumbnail>(&mut &bytes[..bytes.len() - 1], MAX_REPLY).is_err());
    assert!(read_packet::<Thumbnail>(&mut u32::MAX.to_le_bytes().as_slice(), MAX_REPLY).is_err());
    assert!(
        validate_image(&Thumbnail {
            width: 193,
            height: 1,
            rgba: vec![0; 772]
        })
        .is_err()
    );
    assert!(
        validate_image(&Thumbnail {
            width: 1,
            height: 1,
            rgba: vec![0; 3]
        })
        .is_err()
    );
}

#[test]
fn cancellation_event_is_sticky_across_clones() {
    let cancel = Cancellation::new().unwrap();
    let other = cancel.clone();
    assert!(!cancel.cancelled());
    other.cancel().unwrap();
    assert!(cancel.cancelled());
    assert!(other.cancelled());
}

unsafe extern "system" fn fixture_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_PAINT {
        // SAFETY: only this fixture's paint HDC/brush are used and released.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let brush = CreateSolidBrush(COLORREF(0x003366cc));
            FillRect(dc, &paint.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    if message == WM_DESTROY {
        // SAFETY: terminates only this fixture's own GUI thread message pump.
        unsafe { PostQuitMessage(0) };
    }
    // SAFETY: pass unchanged native message parameters to the default procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct Fixture {
    hwnd: HWND,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Fixture {
    fn new(visible: bool) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        let name = format!(
            "AnyRemoteThumbnailFixture{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let thread = std::thread::spawn(move || {
            let _pixels = crate::native::PhysicalPixels::new().unwrap();
            let wide = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
            let class = WNDCLASSW {
                lpfnWndProc: Some(fixture_proc),
                lpszClassName: PCWSTR(wide.as_ptr()),
                ..Default::default()
            };
            // SAFETY: this thread owns the class/HWND and pumps its messages.
            // NOACTIVATE applies even to the explicitly ignored visible fixture.
            unsafe {
                assert_ne!(RegisterClassW(&class), 0);
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    class.lpszClassName,
                    w!("AnyRemote catalog thumbnail oracle"),
                    WS_POPUP,
                    40,
                    40,
                    320,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                if visible {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                sent.send(hwnd.0 as usize).unwrap();
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).as_bool() {
                    DispatchMessageW(&message);
                }
                UnregisterClassW(class.lpszClassName, None).unwrap();
            }
        });
        Self {
            hwnd: HWND(received.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _),
            thread: Some(thread),
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: normal close of only the still-owned fixture; no forced source
        // destruction while a successful thumbnail capture remains outstanding.
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

#[test]
fn hidden_root_is_unavailable_without_creating_a_capture_or_control_lease() {
    let fixture = Fixture::new(false);
    let tracker = anyremote_windows_control::WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let before = target.snapshot().unwrap();
    let cancel = Cancellation::new().unwrap();
    let error = read(&target, &cancel, true).unwrap_err();
    assert_eq!(
        error.downcast_ref::<Unavailable>(),
        Some(&Unavailable::Hidden)
    );
    let after = target.snapshot().unwrap();
    assert_eq!(Facts::from(&before), Facts::from(&after));
    assert!(!after.visible && !after.foreground);
}

#[test]
fn per_request_marker_rejects_replacement_and_does_not_remove_a_changed_value() {
    let fixture = Fixture::new(false);
    let tracker = anyremote_windows_control::WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let marker = Marker::new(&target).unwrap();
    marker.validate().unwrap();
    let name = marker.wide.clone();
    let replacement = marker.cookie ^ 2;
    // SAFETY: this is the test's own hidden HWND and known temporary data property.
    unsafe {
        SetPropW(
            fixture.hwnd,
            PCWSTR(name.as_ptr()),
            Some(HANDLE(replacement as *mut _)),
        )
        .unwrap();
    }
    assert!(marker.validate().is_err());
    drop(marker);
    // SAFETY: verify compare-before-remove, then remove only our test replacement.
    unsafe {
        assert_eq!(
            GetPropW(fixture.hwnd, PCWSTR(name.as_ptr())).0 as usize,
            replacement
        );
        RemovePropW(fixture.hwnd, PCWSTR(name.as_ptr())).unwrap();
    }
}

/// Build the Host first, then opt in on an otherwise idle interactive test
/// desktop with ANYREMOTE_THUMBNAIL_NATIVE_HOST set to that exact built exe and
/// ANYREMOTE_THUMBNAIL_NATIVE_OK=1. The default suite never starts WGC or shows
/// windows. This test uses its own non-activating source plus a separate Host
/// capture process; it does not attach a view or send any physical input.
#[test]
#[ignore = "requires explicit isolated interactive desktop and built Host; real WGC pixels"]
fn owned_visible_root_produces_native_thumbnail_without_activation() {
    assert_eq!(
        std::env::var("ANYREMOTE_THUMBNAIL_NATIVE_OK").as_deref(),
        Ok("1")
    );
    let image = std::path::PathBuf::from(
        std::env::var_os("ANYREMOTE_THUMBNAIL_NATIVE_HOST").expect("set exact built Host path"),
    );
    assert!(image.is_absolute() && image.is_file());
    assert_eq!(
        image.file_name().and_then(|name| name.to_str()),
        Some("anyremote-windows-host.exe")
    );
    // SAFETY: only observes the current foreground; the fixture never activates.
    let foreground = unsafe { GetForegroundWindow() };
    let fixture = Fixture::new(true);
    let tracker = anyremote_windows_control::WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let before = target.snapshot().unwrap();
    let cancel = Cancellation::new().unwrap();
    let result = read(&target, &cancel, true)
        .unwrap()
        .expect("native pixels required");
    assert_eq!([result.width, result.height], [192, 108]);
    for y in [4, 54, 103] {
        for x in [4, 96, 187] {
            let offset = (y * result.width as usize + x) * 4;
            assert_eq!(&result.rgba[offset..offset + 4], &[0xcc, 0x66, 0x33, 255]);
        }
    }
    assert_eq!(
        Facts::from(&target.snapshot().unwrap()),
        Facts::from(&before)
    );
    // SAFETY: this read-only observation ensures the source was not activated.
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);
}
