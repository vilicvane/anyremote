use super::*;
use crate::ime::{Ime, Target};
use anyremote_session::{RequestId, ServerEvent};
use anyremote_text::Reply;
use windows::core::w;

#[path = "../../../windows-lab/computer.rs"]
mod computer;
#[path = "mapped_lab.rs"]
mod mapped_lab;
#[path = "pinyin_lab.rs"]
mod pinyin_lab;

fn editor() -> Editor {
    let mut ime = Ime::default();
    let cmd = ime
        .next(
            Some(Target {
                attachment: 1,
                keyboard_epoch: 1,
                window: 2,
                desktop_revision: None,
            }),
            Some((1, 1)),
            None,
        )
        .unwrap();
    ime.sent(15, &cmd);
    ime.server(&ServerEvent::TextResult {
        request_id: RequestId::new(15).unwrap(),
        attachment: 1,
        generation: Some(2),
        outcome: Ok(Reply::accepted(Context {
            hwnd: 8,
            epoch: 3,
            supported: true,
            ..Default::default()
        })),
        cleanup: None,
    });
    ime.editor().unwrap()
}

// Called on the viewer suite's private Windows desktop.
pub(crate) fn check_mapped_keyboard_fallback() {
    let view = viewer::Viewer::new(false, true).unwrap();
    view.show_mapping();
    view.focus_surface().unwrap();
    let hwnd = view.surface_hwnd();
    assert!(InputContext::get(hwnd).is_none());
    sync(hwnd, Some(editor()), Some(&Context::default()), None);
    let association = InputContext::get(hwnd).map(|c| c.1);
    sync(hwnd, None, None, None);
    assert!(InputContext::get(hwnd).is_none());
    viewer::drain_routed();

    let key = |message, flags| {
        dispatch(&MSG {
            hwnd,
            message,
            wParam: WPARAM(usize::from(b'Q')),
            lParam: LPARAM(flags),
            ..Default::default()
        });
    };
    key(WM_KEYDOWN, 0x0010_0001);
    // The editor comes back while Q is held.
    sync(hwnd, Some(editor()), Some(&Context::default()), None);
    assert_eq!(InputContext::get(hwnd).map(|c| c.1), association);
    key(WM_KEYDOWN, 0x4010_0002);
    key(WM_KEYUP, 0xc010_0001u32 as i32 as isize);
    let keys: Vec<_> = viewer::drain_routed()
        .into_iter()
        .filter_map(|(id, event)| match event {
            Event::Key(key) if id == view.id() => Some((
                key.key.virtual_key,
                key.key.scan_code,
                key.down,
                key.repeat_count,
            )),
            Event::Ime(..) | Event::ImeUnavailable => panic!("raw key entered the text service"),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        [
            (0x51, 0x10, true, 1),
            (0x51, 0x10, true, 2),
            (0x51, 0x10, false, 1)
        ]
    );
}

#[test]
fn result_echoes_and_surrogates_are_delivered_exactly_once() {
    let editor = editor();
    write_local(|s| {
        s.echo = VecDeque::from([0x4f60]);
        s.char_echo = s.echo.clone();
        s.local_key = true;
    });
    character(editor, 0x4f60, true);
    character(editor, 0x4f60, false);
    character(editor, 0xd83d, true);
    character(editor, 0xde00, true);
    character(editor, 0xd83d, false);
    character(editor, 0xde00, false);
    let events = viewer::drain();
    assert!(
        matches!(events.as_slice(),[Event::Ime(_,Edit::Result(units))] if units==&[0xd83d,0xde00])
    );
}

#[test]
fn document_feed_checks_capacity_and_utf16_offsets() {
    write_local(|s| {
        s.feed = Some(Surrounding {
            text: "A😀B".encode_utf16().collect(),
            selection: [3, 0],
            composition: Some([1, 2]),
        })
    });
    let mut storage = [0u32; 12];
    let pointer = storage.as_mut_ptr() as isize;
    // SAFETY: storage is aligned, writable and the declared capacities below
    // do not exceed the real buffer. The null call queries the required size.
    unsafe {
        let bytes = request(HWND::default(), IMR_DOCUMENTFEED as usize, 0).0 as u32;
        assert_eq!(bytes, 40);
        storage[0] = 4;
        assert_eq!(
            request(HWND::default(), IMR_DOCUMENTFEED as usize, pointer).0,
            0
        );
        assert!(storage[1..].iter().all(|v| *v == 0));
        storage[0] = bytes;
        assert_eq!(
            request(HWND::default(), IMR_DOCUMENTFEED as usize, pointer).0,
            pointer
        );
        assert_eq!(&storage[..8], &[bytes, 0, 4, 32, 2, 2, 2, 2]);
    }
}

#[test]
fn composition_font_height_matches_caret_cell_height_and_clamps_by_dpi() {
    assert_eq!(composition_font_height(96, Some([10, 20, 12, 42])), 22);
    assert_eq!(composition_font_height(192, Some([10, 40, 12, 84])), 44);
    assert_eq!(composition_font_height(192, None), 40);
    assert_eq!(composition_font_height(192, Some([0, 0, 2, 4])), 28);
    assert_eq!(composition_font_height(192, Some([0, 0, 2, 300])), 96);
}

#[test]
fn query_char_position_answers_composition_start_and_cursor_without_feed_rtt() {
    struct StaticWindow(HWND);
    impl Drop for StaticWindow {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window created in this test.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    // SAFETY: hidden private STATIC window used solely for ClientToScreen in IMR_QUERYCHARPOSITION.
    let window = StaticWindow(unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            200,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let hwnd = window.0;
    write_local(|s| {
        s.editor = Some(editor());
        s.composing = true;
        s.cursor = 4;
        s.feed = None;
        s.placement = Some(ImePlacement {
            caret: [24, 48, 26, 92],
            document: [0, 0, 200, 200],
        });
    });

    for (pos, expected) in [(0, 1), (2, 1), (4, 1), (5, 1), (MAX_TEXT as u32 + 1, 0)] {
        let mut query = IMECHARPOSITION {
            dwSize: size_of::<IMECHARPOSITION>() as u32,
            dwCharPos: pos,
            ..Default::default()
        };
        // SAFETY: `query` is a valid, sized IMECHARPOSITION buffer.
        let result = unsafe {
            request(
                hwnd,
                IMR_QUERYCHARPOSITION as usize,
                (&raw mut query) as isize,
            )
            .0
        };
        assert_eq!(result, expected, "dwCharPos={pos}");
        if expected == 1 {
            assert_eq!(query.cLineHeight, 44);
        }
    }

    write_local(|s| *s = Local::default());
}

#[test]
fn empty_preedit_and_declined_processkey_do_not_swallow_backspace() {
    let back_scan = 0x000e_0001isize;
    write_local(|s| {
        *s = Local::default();
        s.composing = true;
        s.preedit_empty = false;
    });
    // While preedit has active text, Backspace belongs to the local IME.
    assert_eq!(
        key_owner(HWND::default(), WM_KEYDOWN, 0x08, back_scan),
        KeyOwner::Local
    );
    assert_eq!(
        key_owner(HWND::default(), WM_KEYUP, 0x08, back_scan),
        KeyOwner::Local
    );

    // Once preedit becomes empty (even before WM_IME_ENDCOMPOSITION arrives),
    // Backspace routes remotely instead of being swallowed.
    write_local(|s| s.preedit_empty = true);
    assert_eq!(
        key_owner(HWND::default(), WM_KEYDOWN, 0x08, back_scan),
        KeyOwner::Remote
    );
    assert_eq!(
        key_owner(HWND::default(), WM_KEYUP, 0x08, back_scan),
        KeyOwner::Remote
    );

    // Declined VK_PROCESSKEY probing covers editing/navigation keys, letters/digits
    // (for shortcuts like Ctrl+A/C/V/Z and Alt+<key>), function keys, and punctuation,
    // while excluding standalone modifier/lock keys and IME protocol keys.
    for vk in [
        0x08u16, 0x09, 0x0d, 0x1b, 0x20, 0x25, 0x26, 0x27, 0x28, 0x2e, 0x30, 0x41, 0x43, 0x56,
        0x5a, 0x74, 0xba, 0xbe,
    ] {
        assert!(can_probe_declined_processkey(vk), "vk=0x{vk:02x}");
    }
    for vk in [
        0x00u16, 0x10, 0x11, 0x12, 0x14, 0x15, 0x19, 0x5b, 0x5c, 0x90, 0x91, 0xa0, 0xa2, 0xa4,
        0xe5, 0xe7, 0xf0,
    ] {
        assert!(!can_probe_declined_processkey(vk), "vk=0x{vk:02x}");
    }

    // RemotePassthrough sticks across key repeats and release for the same physical scan code
    // (both Backspace and shortcut keys such as Ctrl+A).
    for (scan_code, lparam, real_vk) in [
        (0x0eu32, back_scan, 0x08u16),
        (0x1eu32, 0x001e_0001isize, 0x41u16),
    ] {
        write_local(|s| {
            s.held
                .insert(scan_code, KeyOwner::RemotePassthrough(real_vk));
        });
        assert_eq!(
            key_owner(
                HWND::default(),
                WM_KEYDOWN,
                usize::from(VK_PROCESSKEY.0),
                lparam | (1 << 30),
            ),
            KeyOwner::RemotePassthrough(real_vk)
        );
        assert_eq!(
            key_owner(
                HWND::default(),
                WM_KEYUP,
                usize::from(VK_PROCESSKEY.0),
                lparam,
            ),
            KeyOwner::RemotePassthrough(real_vk)
        );
    }
    write_local(|s| *s = Local::default());
}

#[test]
#[ignore = "requires a Windows interactive session with an IMM context"]
fn hidden_sta_surface_roundtrips_candidate_rect_and_keyboard_ownership() {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    struct Native(HWND);
    impl Drop for Native {
        fn drop(&mut self) {
            // SAFETY: the test owns its invisible window and the STA initialization.
            unsafe {
                let _ = DestroyWindow(self.0);
                CoUninitialize();
            }
        }
    }
    // SAFETY: initialize the same apartment as the native viewer and create
    // an invisible private window. No focus or desktop input is requested.
    let window = unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        Native(
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap(),
        )
    };
    let hwnd = window.0;
    let input = InputContext::get(hwnd).expect("interactive Windows IMM context");
    // An owned dialog can extend to the left of the viewer. The IME asks
    // the focused surface for both the caret and the dialog in screen pixels.
    write_local(|s| {
        s.placement = Some(ImePlacement {
            caret: [-20, 8, -20, 24],
            document: [-50, 0, 65, 75],
        })
    });
    let mut position = IMECHARPOSITION {
        dwSize: size_of::<IMECHARPOSITION>() as u32,
        ..Default::default()
    };
    let mut origin = POINT::default();
    // SAFETY: the test owns the window and supplies a complete writable structure.
    unsafe {
        assert!(ClientToScreen(hwnd, &mut origin).as_bool());
        assert_eq!(
            request(
                hwnd,
                IMR_QUERYCHARPOSITION as usize,
                (&raw mut position) as isize
            )
            .0,
            1
        );
    }
    assert_eq!(
        (position.pt.x, position.pt.y, position.cLineHeight),
        (origin.x - 20, origin.y + 8, 16)
    );
    assert_eq!(
        position.rcDocument,
        RECT {
            left: origin.x - 50,
            top: origin.y,
            right: origin.x + 65,
            bottom: origin.y + 75
        }
    );
    set_position(hwnd, Some([5, 4, 6, 15]), 1, false);
    let mut c = CANDIDATEFORM::default();
    // SAFETY: input belongs to this HWND, and the output is a sized Win32 form.
    assert!(unsafe { ImmGetCandidateWindow(input.1, 0, &mut c) }.as_bool());
    assert_eq!(c.dwStyle, CFS_EXCLUDE);
    assert_eq!(
        [c.rcArea.left, c.rcArea.top, c.rcArea.right, c.rcArea.bottom],
        [5, 4, 6, 15]
    );
    let flags = 0x1c0001;
    assert!(key_route(hwnd, WM_KEYDOWN, 0xe5, flags));
    assert!(key_route(hwnd, WM_KEYUP, 0x0d, flags)); // VK changed after selection.
    assert!(!key_route(hwnd, WM_KEYDOWN, 0x1b, flags)); // Escape outside composition.
    write_local(|s| s.composing = true);
    assert!(!key_route(hwnd, WM_KEYUP, 0x1b, flags)); // Remote Escape still receives UP.
    assert!(key_route(hwnd, WM_KEYDOWN, 0x0d, flags));
    write_local(|s| s.composing = false);
    assert!(key_route(hwnd, WM_KEYUP, 0x0d, flags)); // Candidate Enter stays local.
    let original = input.1;
    drop(input);
    // The physical key's UP keeps its original owner across either transition.
    assert!(key_route(hwnd, WM_KEYDOWN, 0xe5, flags));
    sync(hwnd, None, None, None);
    assert!(InputContext::get(hwnd).is_none());
    assert!(key_route(hwnd, WM_KEYUP, 0x0d, flags));
    let q_scan = 0x100001;
    assert!(!key_route(hwnd, WM_KEYDOWN, b'Q' as usize, q_scan));
    assert!(!key_route(hwnd, WM_KEYUP, b'Q' as usize, q_scan));
    assert!(!key_route(hwnd, WM_KEYDOWN, 0xe5, flags));
    sync(hwnd, None, None, None);
    physical_only(hwnd, false);
    assert!(!key_route(hwnd, WM_KEYUP, 0xe5, flags));
    assert_eq!(InputContext::get(hwnd).unwrap().1, original);
}
