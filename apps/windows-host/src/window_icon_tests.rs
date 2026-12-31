//! Native acceptance uses only this test process's hidden windows and icons.
//! No focus, input, screen capture, external process or desktop changes.

use super::*;
use anyremote_windows_control::WindowTracker;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
    mpsc,
};
use windows::{
    Win32::{Foundation::*, System::LibraryLoader::GetModuleHandleW},
    core::w,
};

fn color_icon(pixel: [u8; 4]) -> OwnedIcon {
    // SAFETY: private DIB/mask owned by this fixture; CreateIconIndirect copies
    // both before their RAII owners drop. The DIB pointer has exactly 32x32 pixels.
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = Bitmap(
            CreateDIBSection(
                None,
                &bitmap_info(32, 32),
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .unwrap(),
        );
        for item in std::slice::from_raw_parts_mut(bits.cast::<u8>(), 32 * 32 * 4)
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
        {
            item.copy_from_slice(&pixel);
        }
        let zeros = [0u8; 128];
        let mask = Bitmap(CreateBitmap(32, 32, 1, 1, Some(zeros.as_ptr().cast())));
        OwnedIcon(
            CreateIconIndirect(&ICONINFO {
                fIcon: TRUE,
                hbmMask: mask.0,
                hbmColor: color.0,
                ..Default::default()
            })
            .unwrap(),
        )
    }
}

fn mono_icon(and: u8, xor: u8) -> OwnedIcon {
    // SAFETY: doubled-height monochrome buffer matches the owned mask geometry.
    unsafe {
        let mut bits = [0u8; 256];
        bits[..128].fill(and);
        bits[128..].fill(xor);
        let mask = Bitmap(CreateBitmap(32, 64, 1, 1, Some(bits.as_ptr().cast())));
        OwnedIcon(
            CreateIconIndirect(&ICONINFO {
                fIcon: TRUE,
                hbmMask: mask.0,
                ..Default::default()
            })
            .unwrap(),
        )
    }
}

#[test]
fn native_raster_preserves_straight_alpha_and_copy_ownership() {
    let original = color_icon([0, 0, 255, 128]);
    let copy = copy_borrowed(original.0.0 as usize).unwrap();
    let mut inspected = ICONINFO::default();
    // SAFETY: owned icon is live and returned mask/color bitmaps are wrapped below.
    unsafe {
        GetIconInfo(copy.0, &mut inspected).unwrap();
    }
    let inspected_color = Bitmap(inspected.hbmColor);
    let _inspected_mask = Bitmap(inspected.hbmMask);
    // CreateIconIndirect stores this straight source color. Native rendering
    // composites it: the black result is premultiplied, not the input bitmap.
    assert_eq!(
        &plane(inspected_color.0).unwrap().bgra[..4],
        &[0, 0, 255, 128]
    );
    assert_eq!(&render(&copy, 48, 0).unwrap()[..3], &[0, 0, 128]);
    assert_eq!(&render(&copy, 48, 255).unwrap()[..3], &[127, 127, 255]);
    drop(original);
    let icon = rasterize(&copy, 48).unwrap().unwrap();
    assert_eq!(
        (icon.width, icon.height, icon.rgba.len()),
        (48, 48, 48 * 48 * 4)
    );
    assert!(
        icon.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [255, 0, 0, 128])
    );
}

#[test]
fn native_monochrome_transparency_and_inversion_are_distinct() {
    let transparent = rasterize(&mono_icon(255, 0), 48).unwrap().unwrap();
    assert!(transparent.rgba.iter().all(|&value| value == 0));
    let white = rasterize(&mono_icon(0, 255), 48).unwrap().unwrap();
    assert!(white.rgba.iter().all(|&value| value == 255));
    assert!(rasterize(&mono_icon(255, 255), 48).unwrap().is_none());

    // GDI DrawIconEx bilinear scaling can round (white - black) by ±1..±2 across
    // RGB channels and slightly overshoot premultiplied channel vs alpha by 1 LSB.
    let black_px = [10u8, 20, 205, 255];
    let white_px = [61u8, 70, 255, 255];
    let recovered = straight_rgba(&black_px, &white_px).expect("tolerate 1-LSB GDI rounding");
    assert_eq!(recovered[3], 205);
    assert_eq!(recovered[0], 255);

    // Large per-channel divergence or inverted white < black must still reject.
    assert!(straight_rgba(&[10, 20, 30, 255], &[60, 80, 30, 255]).is_none());
    assert!(straight_rgba(&[50, 50, 50, 255], &[49, 49, 49, 255]).is_none());
}

#[derive(Clone, Copy)]
enum Mode {
    Custom,
    DelayedCustom,
    Class,
    Absent,
    Slow,
}

struct State {
    icon: HICON,
    mode: Mode,
    dpi: Arc<AtomicU32>,
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE installs the fixture State, kept on the UI thread's
    // stack through message-loop shutdown. All other messages use native APIs.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if message == WM_GETICON {
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State);
            state.dpi.store(lparam.0 as u32, Ordering::SeqCst);
            return match state.mode {
                Mode::Custom => LRESULT(state.icon.0 as isize),
                Mode::DelayedCustom => {
                    std::thread::sleep(Duration::from_millis(100));
                    LRESULT(state.icon.0 as isize)
                }
                Mode::Slow => {
                    std::thread::sleep(Duration::from_millis(600));
                    LRESULT(0)
                }
                Mode::Class | Mode::Absent => LRESULT(0),
            };
        }
        if message == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

struct Fixture {
    hwnd: HWND,
    thread: Option<std::thread::JoinHandle<()>>,
    dpi: Arc<AtomicU32>,
}
impl Fixture {
    fn new(mode: Mode) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let dpi = Arc::new(AtomicU32::new(0));
        let recorded = dpi.clone();
        // SAFETY: this thread owns its unique class, hidden HWND and icons;
        // the State remains live until WM_DESTROY ends its message loop.
        let thread = std::thread::spawn(move || unsafe {
            let class_name: Vec<u16> = format!(
                "AnyRemote.Icon.Test.{}.{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let instance = GetModuleHandleW(None).unwrap();
            let custom = color_icon([0, 0, 255, 128]);
            let class_icon = color_icon([0, 255, 0, 255]);
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                hIcon: if matches!(mode, Mode::Absent) {
                    HICON::default()
                } else {
                    class_icon.0
                },
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let state = State {
                icon: custom.0,
                mode,
                dpi: recorded,
            };
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                PCWSTR(class_name.as_ptr()),
                w!("AnyRemote icon acceptance"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                120,
                90,
                None,
                None,
                Some(instance.into()),
                Some((&state as *const State).cast()),
            )
            .unwrap();
            sender.send(hwnd.0 as usize).unwrap();
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            // No original custom/class icon is destroyed by the reader.
            assert!(rasterize(&custom, 16).unwrap().is_some());
            assert!(rasterize(&class_icon, 16).unwrap().is_some());
            UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(instance.into())).unwrap();
        });
        Self {
            hwnd: HWND(receiver.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _),
            thread: Some(thread),
            dpi,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: close only this fixture HWND; join waits for its owning thread.
        unsafe {
            PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap();
        }
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
fn authorized_custom_window_icon_precedes_class_and_uses_native_dpi() {
    let fixture = Fixture::new(Mode::Custom);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let dpi = target.snapshot().unwrap().dpi;
    let icon = read(&target, 48).unwrap().unwrap();
    assert!(
        icon.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [255, 0, 0, 128])
    );
    assert_eq!(fixture.dpi.load(Ordering::SeqCst), dpi);
    assert!(read(&target, 0).is_err());
    assert!(read(&target, MAX_EDGE + 1).is_err());
    drop(tracker);
    assert!(
        read(&target, 48).is_err(),
        "retained HWND must not outlive authorization observer"
    );
}

#[test]
fn authorized_class_fallback_and_ended_window_rejection() {
    let fixture = Fixture::new(Mode::Class);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let icon = read(&target, 48).unwrap().unwrap();
    assert!(
        icon.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0, 255, 0, 255])
    );
    drop(fixture);
    assert!(read(&target, 48).is_err());
}

#[test]
fn hung_window_message_budget_allows_class_fallback() {
    let fixture = Fixture::new(Mode::Slow);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let started = Instant::now();
    let icon = read(&target, 48).unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "must not wait for the 600ms APP handler"
    );
    assert!(
        icon.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0, 255, 0, 255])
    );
}

#[test]
fn authorized_process_fallback_tolerates_missing_image_icon() {
    let fixture = Fixture::new(Mode::Absent);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    // This exact test executable usually has no icon resource. Either a real
    // resource at 48px or unavailable is valid; an unrelated stock icon is not.
    let expected = process_icon(&target, std::process::id(), 48)
        .unwrap()
        .and_then(|icon| rasterize(&icon, 48).unwrap());
    assert_eq!(
        read(&target, 48).unwrap().map(|icon| icon.rgba),
        expected.map(|icon| icon.rgba)
    );
}

#[test]
fn revoked_observer_rejects_an_in_flight_icon_reply() {
    let fixture = Fixture::new(Mode::DelayedCustom);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let worker = std::thread::spawn(move || read(&target, 48));
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.dpi.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "icon query did not reach the fixture"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(tracker);
    assert!(worker.join().unwrap().is_err());
}

#[test]
fn same_ui_thread_is_rejected_before_any_window_message() {
    // SAFETY: create/destroy a hidden own-thread standard window; no focus/input.
    unsafe {
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("icon same-thread rejection"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            120,
            90,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(hwnd).unwrap();
        let result = read(&target, 48);
        DestroyWindow(hwnd).unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("separate worker thread")
        );
    }
}

#[test]
fn parse_icon_location_handles_quotes_commas_indices_and_rejects_malformed() {
    assert_eq!(
        parse_icon_location(
            r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Default\Google Profile.ico,0"
        ),
        Some((
            r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Default\Google Profile.ico"
                .to_owned(),
            0
        ))
    );
    assert_eq!(
        parse_icon_location(r#""C:\Users\Doe, John\Google Profile.ico",0"#),
        Some((r"C:\Users\Doe, John\Google Profile.ico".to_owned(), 0))
    );
    assert_eq!(
        parse_icon_location(r"C:\Windows\System32\shell32.dll,-16739"),
        Some((r"C:\Windows\System32\shell32.dll".to_owned(), -16739))
    );
    assert_eq!(
        parse_icon_location(r"C:\Icons\badge.ico"),
        Some((r"C:\Icons\badge.ico".to_owned(), 0))
    );
    assert_eq!(
        parse_icon_location(r#""C:\Icons\badge, 1.ico""#),
        Some((r"C:\Icons\badge, 1.ico".to_owned(), 0))
    );
    assert_eq!(
        parse_icon_location(r#""C:\Path\badge.ico,0""#),
        Some((r"C:\Path\badge.ico".to_owned(), 0))
    );
    assert_eq!(
        parse_icon_location(r#""C:\Windows\System32\shell32.dll,-16739""#),
        Some((r"C:\Windows\System32\shell32.dll".to_owned(), -16739))
    );

    assert_eq!(parse_icon_location(""), None);
    assert_eq!(parse_icon_location(r#""C:\unclosed.ico"#), None);
    assert_eq!(parse_icon_location(r#""C:\bad.ico" extra"#), None);
    assert_eq!(parse_icon_location(r#""C:\bad.ico",notanint"#), None);
    assert_eq!(parse_icon_location("C:\\bad\n.ico,0"), None);
}

#[test]
fn relaunch_icon_resource_policy_rejects_unc_relative_and_disallowed_extensions() {
    assert!(resolve_relaunch_icon_path(r"\\attacker\share\badge.ico,0").is_none());
    assert!(resolve_relaunch_icon_path(r"..\badge.ico,0").is_none());
    assert!(resolve_relaunch_icon_path(r"C:\Windows\notepad.txt,0").is_none());
    assert!(resolve_relaunch_icon_path(r"%ANYREMOTE_UNSET_ENV_VAR_999%\badge.ico,0").is_none());
    assert!(resolve_relaunch_icon_path(r"%SystemRoot%\explorer.exe,0").is_some());
}

fn build_solid_32x32_ico(bgra: [u8; 4]) -> Vec<u8> {
    let pixel_bytes = 32usize * 32 * 4;
    let mask_bytes = 32usize * 4; // 32 rows * 32 bits padded to 4-byte boundary
    let dib_size = 40 + pixel_bytes + mask_bytes;
    let mut ico = Vec::with_capacity(22 + dib_size);
    // ICONDIR (6 bytes)
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = icon
    ico.extend_from_slice(&1u16.to_le_bytes()); // count = 1
    // ICONDIRENTRY (16 bytes)
    ico.push(32); // width
    ico.push(32); // height
    ico.push(0); // color count
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bit count
    ico.extend_from_slice(&(dib_size as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // offset
    // BITMAPINFOHEADER (40 bytes; height doubled for XOR + AND planes)
    ico.extend_from_slice(&40u32.to_le_bytes());
    ico.extend_from_slice(&32i32.to_le_bytes());
    ico.extend_from_slice(&64i32.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    ico.extend_from_slice(&((pixel_bytes + mask_bytes) as u32).to_le_bytes());
    ico.extend_from_slice(&[0u8; 16]);
    for _ in 0..(32 * 32) {
        ico.extend_from_slice(&bgra);
    }
    ico.extend(std::iter::repeat_n(0u8, mask_bytes));
    ico
}

#[test]
fn relaunch_icon_resource_precedes_wm_geticon_on_native_window() {
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

    struct TempFile(PathBuf);
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let ico_path = std::env::temp_dir().join(format!(
        "anyremote-relaunch-icon-test-{}.ico",
        std::process::id()
    ));
    let _temp = TempFile(ico_path.clone());
    // Solid blue BGRA = [255, 0, 0, 255] -> straight RGBA = [0, 0, 255, 255]
    std::fs::write(&ico_path, build_solid_32x32_ico([255, 0, 0, 255])).unwrap();

    // Fixture Mode::Custom serves semi-transparent red via WM_GETICON.
    let fixture = Fixture::new(Mode::Custom);
    let resource = format!("{},0", ico_path.display());
    // SAFETY: sets PKEY_AppUserModel_RelaunchIconResource on our own hidden fixture HWND.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(fixture.hwnd).unwrap();
        store
            .SetValue(
                &PKEY_AppUserModel_RelaunchIconResource,
                &PROPVARIANT::from(resource.as_str()),
            )
            .unwrap();
    }

    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let icon = read(&target, 32).unwrap().unwrap();
    assert_eq!((icon.width, icon.height), (32, 32));
    assert!(
        icon.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0, 0, 255, 255]),
        "expected PKEY_AppUserModel_RelaunchIconResource blue pixels, got {:?}",
        &icon.rgba[..16]
    );

    // Clear the window property before Fixture destroys its HWND.
    // SAFETY: clears our own hidden fixture HWND's property store entry.
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(fixture.hwnd) {
            let _ = store.SetValue(
                &PKEY_AppUserModel_RelaunchIconResource,
                &PROPVARIANT::default(),
            );
        }
    }
}
