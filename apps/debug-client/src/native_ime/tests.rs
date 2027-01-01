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
fn transient_pending_lease_preserves_last_caret_for_query_char_position() {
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
            100,
            100,
            300,
            300,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let hwnd = window.0;
    let saved = ImePlacement {
        caret: [44, 159, 58, 187],
        document: [0, 0, 300, 300],
    };
    write_local(|s| {
        *s = Local::default();
        s.editor = None;
        s.placement = None;
        s.last_placement = Some(saved);
        s.pending_lease = true;
    });

    let mut query = IMECHARPOSITION {
        dwSize: size_of::<IMECHARPOSITION>() as u32,
        dwCharPos: 0,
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
    assert_eq!(result, 1);
    assert_eq!(query.cLineHeight, 28);
    assert_eq!(query.pt.x, 144);
    assert_eq!(query.pt.y, 259);

    write_local(|s| *s = Local::default());
}

#[test]
fn non_composing_control_navigation_and_shortcut_keys_bypass_local_ime_cleanly() {
    let back_scan = 0x000e_0001isize;
    let enter_scan = 0x001c_0001isize;
    let num_enter_scan = 0x011c_0001isize;
    let del_scan = 0x0153_0001isize;
    let shift_scan = 0x002a_0001isize;
    let a_scan = 0x001e_0001isize;
    let space_scan = 0x0039_0001isize;
    let period_scan = 0x0034_0001isize;
    let pkey = usize::from(VK_PROCESSKEY.0);

    // 1. Active composition owns Backspace and Enter locally (editing/committing preedit).
    write_local(|s| {
        *s = Local::default();
        s.composing = true;
        s.preedit_empty = false;
    });
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            back_scan,
            false,
            false,
            false
        ),
        (
            KeyOwner::Local,
            Some(KeyProbe::ActiveComposition {
                vk: 0x08,
                modifier: false,
            })
        )
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            0x08,
            back_scan,
            false,
            false,
            false
        ),
        (KeyOwner::Local, None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            enter_scan,
            false,
            false,
            false
        ),
        (
            KeyOwner::Local,
            Some(KeyProbe::ActiveComposition {
                vk: 0x0d,
                modifier: false,
            })
        )
    );
    // Even if Enter commits and ends composition, its matching WM_KEYUP stays Local.
    write_local(|s| s.composing = false);
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            0x0d,
            enter_scan,
            false,
            false,
            false
        ),
        (KeyOwner::Local, None)
    );

    // 2. Outside composition (or after preedit becomes empty before WM_IME_ENDCOMPOSITION),
    // Backspace, Enter, Numpad Enter, and Delete wrapped as VK_PROCESSKEY resolve strictly
    // from their hardware scan codes and route directly to remote without TranslateMessage.
    for &(composing, preedit_empty) in &[(false, false), (true, true)] {
        write_local(|s| {
            *s = Local::default();
            s.composing = composing;
            s.preedit_empty = preedit_empty;
        });
        for &(flags, expected_vk) in &[
            (back_scan, 0x08u16),
            (enter_scan, 0x0du16),
            (num_enter_scan, 0x0du16),
            (del_scan, 0x2eu16),
        ] {
            assert_eq!(
                key_owner_with_modifiers(
                    HWND::default(),
                    WM_KEYDOWN,
                    pkey,
                    flags,
                    false,
                    false,
                    false
                ),
                (KeyOwner::Remote(expected_vk), None),
                "down flags={flags:#x} composing={composing} preedit_empty={preedit_empty}"
            );
            assert_eq!(
                key_owner_with_modifiers(
                    HWND::default(),
                    WM_KEYDOWN,
                    pkey,
                    flags | (1 << 30),
                    false,
                    false,
                    false
                ),
                (KeyOwner::Remote(expected_vk), None),
                "repeat flags={flags:#x}"
            );
            assert_eq!(
                key_owner_with_modifiers(
                    HWND::default(),
                    WM_KEYUP,
                    pkey,
                    flags,
                    false,
                    false,
                    false
                ),
                (KeyOwner::Remote(expected_vk), None),
                "up flags={flags:#x}"
            );
        }
    }

    // 3. Modifiers wrapped as VK_PROCESSKEY (e.g. Shift for CN/EN tap toggle) translate
    // locally AND forward remotely so Shift+Enter / Shift+Arrows / Ctrl+A work.
    write_local(|s| *s = Local::default());
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            shift_scan,
            false,
            false,
            true
        ),
        (KeyOwner::Both(0xa0), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            enter_scan,
            false,
            false,
            true
        ),
        (KeyOwner::Remote(0x0d), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            pkey,
            enter_scan,
            false,
            false,
            true
        ),
        (KeyOwner::Remote(0x0d), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            pkey,
            shift_scan,
            false,
            false,
            false
        ),
        (KeyOwner::Both(0xa0), None)
    );

    // 4. Ctrl-only shortcuts (Ctrl+A) and Alt-only shortcuts bypass local IME directly,
    // while AltGr (Ctrl+Alt), plain letters, and IME toggles (Ctrl+Space, Ctrl+., Shift+Space)
    // probe the local IME cleanly.
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            a_scan,
            true,
            false,
            false
        ),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(HWND::default(), WM_KEYUP, pkey, a_scan, true, false, false),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_SYSKEYDOWN,
            pkey,
            a_scan,
            false,
            true,
            false
        ),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_SYSKEYUP,
            pkey,
            a_scan,
            false,
            true,
            false
        ),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(HWND::default(), WM_KEYDOWN, pkey, a_scan, true, true, false),
        (
            KeyOwner::Local,
            Some(KeyProbe::OutsideComposition {
                vk: 0x41,
                mode_toggle_chord: false,
            })
        )
    );
    assert_eq!(
        key_owner_with_modifiers(HWND::default(), WM_KEYUP, 0x41, a_scan, true, true, false),
        (KeyOwner::Local, None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            space_scan,
            true,
            false,
            false
        ),
        (
            KeyOwner::Local,
            Some(KeyProbe::OutsideComposition {
                vk: 0x20,
                mode_toggle_chord: true,
            })
        )
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            0x20,
            space_scan,
            true,
            false,
            false
        ),
        (KeyOwner::Local, None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            period_scan,
            true,
            false,
            false
        ),
        (
            KeyOwner::Local,
            Some(KeyProbe::OutsideComposition {
                vk: 0xbe,
                mode_toggle_chord: true,
            })
        )
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            0xbe,
            period_scan,
            true,
            false,
            false
        ),
        (KeyOwner::Local, None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            space_scan,
            false,
            false,
            true
        ),
        (
            KeyOwner::Local,
            Some(KeyProbe::OutsideComposition {
                vk: 0x20,
                mode_toggle_chord: true,
            })
        )
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYUP,
            0x20,
            space_scan,
            false,
            false,
            true
        ),
        (KeyOwner::Local, None)
    );

    // 5. Real-VK DOWN followed by VK_PROCESSKEY repeat/UP never leaks 0xE5.
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            0x41,
            a_scan,
            false,
            false,
            false
        ),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(
            HWND::default(),
            WM_KEYDOWN,
            pkey,
            a_scan | (1 << 30),
            false,
            false,
            false
        ),
        (KeyOwner::Remote(0x41), None)
    );
    assert_eq!(
        key_owner_with_modifiers(HWND::default(), WM_KEYUP, pkey, a_scan, false, false, false),
        (KeyOwner::Remote(0x41), None)
    );

    // 6. Pure classification checks for IME protocol keys vs non-IME keys.
    for vk in [0x15u16, 0x19, 0x1c, 0x1f, 0xe5, 0xe7, 0xf0] {
        assert_eq!(
            classify_key_outside_composition(VK_PROCESSKEY.0, Some(vk), false, false, false, false),
            NonComposingRoute::LocalIme,
            "vk=0x{vk:02x}"
        );
    }
    for vk in [
        0x08u16, 0x09, 0x0d, 0x1b, 0x21, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2d, 0x2e, 0x70, 0x74, 0x7b,
    ] {
        assert_eq!(
            classify_key_outside_composition(VK_PROCESSKEY.0, Some(vk), false, false, false, false),
            NonComposingRoute::DirectRemote(vk),
            "vk=0x{vk:02x}"
        );
    }
    // Unwrapped modifiers (such as VK_SHIFT while Pinyin/WeType is in English
    // mode) must still run TranslateMessage so solo Shift toggles back to CN.
    for vk in [0x10u16, 0x11, 0x12, 0xa0, 0xa1] {
        assert_eq!(
            classify_key_outside_composition(vk, Some(vk), false, false, false, false),
            NonComposingRoute::TranslateAndRemote(vk),
            "unwrapped modifier vk=0x{vk:02x}"
        );
    }

    write_local(|s| *s = Local::default());
}

#[test]
fn resolve_vk_from_parts_rejects_stale_zero_and_processkey_imm_values() {
    let pkey = VK_PROCESSKEY.0;

    // Non-VK_PROCESSKEY messages pass through directly unless out of bounds.
    assert_eq!(resolve_vk_from_parts(0x41, None, 0), Some(0x41));
    assert_eq!(resolve_vk_from_parts(0, Some(0x08), 0x08), None);
    assert_eq!(resolve_vk_from_parts(0xff, Some(0x08), 0x08), None);

    // Layout-invariant control/navigation/modifier scan codes always beat
    // stale, zero, or VK_PROCESSKEY ImmGetVirtualKey values.
    for invariant in [0x08u16, 0x09, 0x0d, 0x1b, 0x2e, 0x70, 0xa0] {
        for stale_imm in [0u16, 0x41, pkey, 0xff] {
            assert_eq!(
                resolve_vk_from_parts(pkey, Some(invariant), stale_imm),
                Some(invariant),
                "invariant=0x{invariant:02x} stale_imm=0x{stale_imm:02x}"
            );
        }
    }

    // Printable scan codes reject stale layout-invariant, zero, or 0xE5 IMM VKs,
    // while accepting a genuine layout-remapped printable IMM VK (e.g. AZERTY).
    for stale_imm in [0u16, 0x08, 0x0d, 0x20, pkey, 0xff] {
        assert_eq!(
            resolve_vk_from_parts(pkey, Some(0x41), stale_imm),
            Some(0x41),
            "stale_imm=0x{stale_imm:02x}"
        );
    }
    assert_eq!(resolve_vk_from_parts(pkey, Some(0x41), 0x51), Some(0x51));

    // When no scan code is available, fall back to a valid IMM VK only.
    assert_eq!(resolve_vk_from_parts(pkey, None, 0x41), Some(0x41));
    assert_eq!(resolve_vk_from_parts(pkey, None, 0x08), Some(0x08));
    assert_eq!(resolve_vk_from_parts(pkey, None, 0), None);
    assert_eq!(resolve_vk_from_parts(pkey, None, pkey), None);
    assert_eq!(resolve_vk_from_parts(pkey, None, 0xff), None);
}

#[test]
fn has_queued_ime_output_ignores_spurious_ime_notify_and_detects_real_output() {
    struct StaticWindow(HWND);
    impl Drop for StaticWindow {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window owned by this test.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    // SAFETY: hidden private STATIC window with no activation or visibility.
    let window = StaticWindow(unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let hwnd = window.0;

    let drain_hwnd = |hwnd: HWND| {
        let mut msg = MSG::default();
        // SAFETY: drains only messages posted to this private test HWND.
        unsafe { while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {} }
    };

    drain_hwnd(hwnd);
    assert!(!has_queued_ime_output(hwnd, false, false));
    assert!(!has_queued_ime_output(hwnd, true, false));
    assert!(!has_queued_ime_output(hwnd, false, true));

    // Spurious IMN_PRIVATE notifications never count as IME consumption.
    // SAFETY: posts a synthetic message to this thread's private hidden HWND.
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_IME_NOTIFY,
            WPARAM(IMN_PRIVATE as usize),
            LPARAM(0),
        )
    }
    .unwrap();
    assert!(!has_queued_ime_output(hwnd, false, false));
    assert!(!has_queued_ime_output(hwnd, true, true));
    drain_hwnd(hwnd);

    // Open/conversion/sentence status notifications only count for explicit mode-toggle chords.
    for notify in [
        IMN_SETOPENSTATUS,
        IMN_SETCONVERSIONMODE,
        IMN_SETSENTENCEMODE,
    ] {
        // SAFETY: posts a synthetic message to this thread's private hidden HWND.
        unsafe {
            PostMessageW(
                Some(hwnd),
                WM_IME_NOTIFY,
                WPARAM(notify as usize),
                LPARAM(0),
            )
        }
        .unwrap();
        assert!(!has_queued_ime_output(hwnd, false, true), "notify={notify}");
        assert!(has_queued_ime_output(hwnd, true, false), "notify={notify}");
        drain_hwnd(hwnd);
    }

    // Composition end and candidate close count only when probing an active composition.
    for (msg, wparam) in [
        (WM_IME_ENDCOMPOSITION, 0),
        (WM_IME_NOTIFY, IMN_CLOSECANDIDATE as usize),
    ] {
        // SAFETY: posts a synthetic message to this thread's private hidden HWND.
        unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0)) }.unwrap();
        assert!(!has_queued_ime_output(hwnd, false, false));
        assert!(has_queued_ime_output(hwnd, false, true));
        drain_hwnd(hwnd);
    }

    // Candidate list open/change and composition start always count as IME output.
    for (msg, wparam) in [
        (WM_IME_NOTIFY, IMN_OPENCANDIDATE as usize),
        (WM_IME_NOTIFY, IMN_CHANGECANDIDATE as usize),
        (WM_IME_STARTCOMPOSITION, 0),
        (WM_IME_COMPOSITION, 0),
        (WM_IME_CHAR, 0x4f60),
        (WM_DEADCHAR, usize::from(b'`')),
    ] {
        // SAFETY: posts a synthetic message to this thread's private hidden HWND.
        unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0)) }.unwrap();
        assert!(
            has_queued_ime_output(hwnd, false, false),
            "msg=0x{msg:x} wparam=0x{wparam:x}"
        );
        drain_hwnd(hwnd);
    }

    // Control WM_CHAR (Backspace, Enter, DEL) is ignored; printable WM_CHAR is detected.
    for control in [0x08usize, 0x0d, 0x1b, 0x7f] {
        // SAFETY: posts a synthetic message to this thread's private hidden HWND.
        unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(control), LPARAM(0)) }.unwrap();
        assert!(
            !has_queued_ime_output(hwnd, false, true),
            "char=0x{control:x}"
        );
        drain_hwnd(hwnd);
    }
    // SAFETY: posts a synthetic printable WM_CHAR to this thread's private hidden HWND.
    unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(usize::from(b'a')), LPARAM(0)) }.unwrap();
    assert!(has_queued_ime_output(hwnd, false, false));
    drain_hwnd(hwnd);
}

#[test]
fn hidden_surface_dispatch_resolves_processkey_control_keys_in_both_ime_and_physical_modes() {
    let view = viewer::Viewer::new(true, true).unwrap();
    let hwnd = view.surface_hwnd();
    viewer::drain_routed();

    let back_scan = 0x000e_0001isize;
    let enter_scan = 0x001c_0001isize;
    let num_enter_scan = 0x011c_0001isize;
    let del_scan = 0x0153_0001isize;
    let pkey = WPARAM(usize::from(VK_PROCESSKEY.0));

    let send = |message: u32, wparam: WPARAM, flags: isize| {
        dispatch(&MSG {
            hwnd,
            message,
            wParam: wparam,
            lParam: LPARAM(flags),
            ..Default::default()
        });
    };

    let collect_keys = || -> Vec<(u16, u16, bool, bool)> {
        viewer::drain_routed()
            .into_iter()
            .filter_map(|(id, event)| match event {
                Event::Key(key) if id == view.id() => Some((
                    key.key.virtual_key,
                    key.key.scan_code,
                    key.key.extended,
                    key.down,
                )),
                Event::Ime(..) | Event::ImeUnavailable => {
                    panic!("control key unexpectedly entered local IME")
                }
                _ => None,
            })
            .collect()
    };

    // 1. Physical-only mode (suspended HIMC): queued VK_PROCESSKEY messages still
    // resolve from hardware scan codes and never leak 0xE5 into RawKey.
    send(WM_KEYDOWN, pkey, back_scan);
    send(WM_KEYUP, pkey, back_scan | (0xc000_0000u32 as i32 as isize));
    send(WM_KEYDOWN, pkey, enter_scan);
    send(
        WM_KEYUP,
        pkey,
        enter_scan | (0xc000_0000u32 as i32 as isize),
    );
    assert_eq!(
        collect_keys(),
        [
            (0x08, 0x0e, false, true),
            (0x08, 0x0e, false, false),
            (0x0d, 0x1c, false, true),
            (0x0d, 0x1c, false, false),
        ]
    );

    // 2. Active IMM mode (not composing): Backspace, Enter, Numpad Enter, and Delete
    // wrapped as VK_PROCESSKEY bypass TranslateMessage and dispatch resolved VKs.
    {
        let _scope = viewer::enter_window(hwnd);
        physical_only(hwnd, false);
        write_local(|s| *s = Local::default());
    }
    send(WM_KEYDOWN, pkey, back_scan);
    send(WM_KEYDOWN, pkey, back_scan | (1 << 30));
    send(WM_KEYUP, pkey, back_scan | (0xc000_0000u32 as i32 as isize));
    send(WM_KEYDOWN, pkey, enter_scan);
    send(
        WM_KEYUP,
        pkey,
        enter_scan | (0xc000_0000u32 as i32 as isize),
    );
    send(WM_KEYDOWN, pkey, num_enter_scan);
    send(
        WM_KEYUP,
        pkey,
        num_enter_scan | (0xc000_0000u32 as i32 as isize),
    );
    send(WM_KEYDOWN, pkey, del_scan);
    send(WM_KEYUP, pkey, del_scan | (0xc000_0000u32 as i32 as isize));
    assert_eq!(
        collect_keys(),
        [
            (0x08, 0x0e, false, true),
            (0x08, 0x0e, false, true),
            (0x08, 0x0e, false, false),
            (0x0d, 0x1c, false, true),
            (0x0d, 0x1c, false, false),
            (0x0d, 0x1c, true, true),
            (0x0d, 0x1c, true, false),
            (0x2e, 0x53, true, true),
            (0x2e, 0x53, true, false),
        ]
    );

    // 3. Stale `composing == true` with `preedit_empty == true` (after empty preedit
    // update before WM_IME_ENDCOMPOSITION) still routes Backspace directly to remote.
    {
        let _scope = viewer::enter_window(hwnd);
        write_local(|s| {
            *s = Local::default();
            s.composing = true;
            s.preedit_empty = true;
        });
    }
    send(WM_KEYDOWN, pkey, back_scan);
    send(WM_KEYUP, pkey, back_scan | (0xc000_0000u32 as i32 as isize));
    assert_eq!(
        collect_keys(),
        [(0x08, 0x0e, false, true), (0x08, 0x0e, false, false)]
    );

    // 4. Orphaned `composing == true` (with `preedit_empty == false` and empty IMC
    // composition string) self-heals on Backspace/Enter instead of swallowing keys forever.
    {
        let _scope = viewer::enter_window(hwnd);
        write_local(|s| {
            *s = Local::default();
            s.composing = true;
            s.preedit_empty = false;
        });
    }
    send(WM_KEYDOWN, pkey, back_scan);
    send(WM_KEYUP, pkey, back_scan | (0xc000_0000u32 as i32 as isize));
    assert_eq!(
        collect_keys(),
        [(0x08, 0x0e, false, true), (0x08, 0x0e, false, false)]
    );
    assert_eq!(diagnostic_state(hwnd), (false, false, false));

    // 5. Real active composition ending via queued WM_IME_ENDCOMPOSITION keeps Backspace
    // strictly local and never leaks a remote delete behind the cleared preedit.
    {
        let _scope = viewer::enter_window(hwnd);
        write_local(|s| {
            *s = Local::default();
            s.composing = true;
            s.preedit_empty = false;
        });
    }
    // SAFETY: posts a synthetic WM_IME_ENDCOMPOSITION to our private hidden surface HWND.
    unsafe { PostMessageW(Some(hwnd), WM_IME_ENDCOMPOSITION, WPARAM(0), LPARAM(0)) }.unwrap();
    send(WM_KEYDOWN, pkey, back_scan);
    send(WM_KEYUP, pkey, back_scan | (0xc000_0000u32 as i32 as isize));
    assert!(collect_keys().is_empty());
    // Drain the synthetic WM_IME_ENDCOMPOSITION cleanly.
    let mut queued = MSG::default();
    // SAFETY: drains only messages posted to our private hidden surface HWND.
    unsafe { while PeekMessageW(&mut queued, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {} }

    {
        let _scope = viewer::enter_window(hwnd);
        write_local(|s| *s = Local::default());
    }
}

#[test]
fn preedit_empty_allows_followup_wm_char_while_active_preedit_still_suppresses_it() {
    let editor = editor();
    viewer::drain();

    // Active non-empty preedit suppresses non-IME WM_CHAR duplicates.
    write_local(|s| {
        *s = Local::default();
        s.composing = true;
        s.preedit_empty = false;
        s.local_key = true;
    });
    character(editor, u16::from(b'a'), false);
    assert!(viewer::drain().is_empty());

    // Once preedit_empty is true (post-commit before WM_IME_ENDCOMPOSITION),
    // a genuine printable WM_CHAR is delivered instead of silently dropped.
    write_local(|s| {
        *s = Local::default();
        s.composing = true;
        s.preedit_empty = true;
        s.local_key = true;
    });
    character(editor, u16::from(b'a'), false);
    let events = viewer::drain();
    assert!(
        matches!(events.as_slice(), [Event::Ime(_, Edit::Result(units))] if units == &[u16::from(b'a')])
    );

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
    let enter_flags = 0x1c0001;
    let letter_flags = 0x1e0001;
    // Outside composition, Enter wrapped as VK_PROCESSKEY bypasses the local IME.
    assert!(!key_route(hwnd, WM_KEYDOWN, 0xe5, enter_flags));
    assert!(!key_route(hwnd, WM_KEYUP, 0x0d, enter_flags));
    // Printable letters wrapped as VK_PROCESSKEY enter the local IME probe.
    assert!(key_route(hwnd, WM_KEYDOWN, 0xe5, letter_flags));
    assert!(key_route(hwnd, WM_KEYUP, 0x41, letter_flags)); // VK changed after IME.
    assert!(!key_route(hwnd, WM_KEYDOWN, 0x1b, 0x010001)); // Escape outside composition.
    write_local(|s| s.composing = true);
    // Hardware volume/media keys bypass local IME even during active composition
    // so surface_proc hands them straight to DefWindowProcW locally.
    for media_vk in 0xadu16..=0xb3 {
        assert!(!key_route(hwnd, WM_KEYDOWN, usize::from(media_vk), 1));
        assert!(!key_route(hwnd, WM_KEYUP, usize::from(media_vk), 1));
    }
    assert!(!key_route(hwnd, WM_KEYUP, 0x1b, 0x010001)); // Remote Escape still receives UP.
    assert!(key_route(hwnd, WM_KEYDOWN, 0x0d, enter_flags));
    write_local(|s| s.composing = false);
    assert!(key_route(hwnd, WM_KEYUP, 0x0d, enter_flags)); // Candidate Enter stays local.
    let original = input.1;
    drop(input);
    // The physical key's UP keeps its original owner across either transition.
    assert!(key_route(hwnd, WM_KEYDOWN, 0xe5, letter_flags));
    sync(hwnd, None, None, None);
    assert!(InputContext::get(hwnd).is_none());
    assert!(key_route(hwnd, WM_KEYUP, 0x41, letter_flags));
    let q_scan = 0x100001;
    assert!(!key_route(hwnd, WM_KEYDOWN, b'Q' as usize, q_scan));
    assert!(!key_route(hwnd, WM_KEYUP, b'Q' as usize, q_scan));
    assert!(!key_route(hwnd, WM_KEYDOWN, 0xe5, enter_flags));
    sync(hwnd, None, None, None);
    physical_only(hwnd, false);
    assert!(!key_route(hwnd, WM_KEYUP, 0xe5, enter_flags));
    assert_eq!(InputContext::get(hwnd).unwrap().1, original);
}

#[test]
fn right_shift_numlock_stale_compstr_healing_and_composition_anchor_stability() {
    // 1. Right Shift (0x36) and NumLock (0x45) resolve cleanly even with KF_EXTENDED set,
    // and Right Shift keeps a single key_tag regardless of bit 24.
    let rshift_ext = 1 | (0x36 << 16) | (1 << 24);
    let rshift_plain = 1 | (0x36 << 16);
    let numlock_ext = 1 | (0x45 << 16) | (1 << 24);
    assert_eq!(map_scan_code_to_vk(rshift_ext), Some(0xa1));
    assert_eq!(map_scan_code_to_vk(rshift_plain), Some(0xa1));
    assert_eq!(map_scan_code_to_vk(numlock_ext), Some(0x90));
    assert_eq!(key_tag(0xa1, rshift_ext), key_tag(0xa1, rshift_plain));

    // 2. ActiveComposition probe: Backspace (0x08), Enter (0x0D), and Escape (0x1B)
    // never let stale GCS_COMPSTR bytes suppress healing when TranslateMessage emits nothing,
    // while boundary navigation keys (Left Arrow) still respect live IMC preedit.
    for vk in [0x08u16, 0x0d, 0x1b] {
        assert!(!active_composition_consumed(vk, false, false, || true));
        assert!(active_composition_consumed(vk, true, false, || false));
        assert!(active_composition_consumed(vk, false, true, || false));
    }
    assert!(active_composition_consumed(0x25, false, false, || true));
    assert!(!active_composition_consumed(0x25, false, false, || false));

    // 3. Candidate placement stays anchored at composition start during non-empty preedit
    // instead of shifting right/up on every preedit character, then unlocks on commit/end.
    let start_anchor = ImePlacement {
        caret: [696, 1596, 713, 1616],
        document: [0, 0, 2880, 1824],
    };
    let shifted_degenerate = ImePlacement {
        caret: [709, 1597, 713, 1598],
        document: [0, 0, 2880, 1824],
    };
    let post_commit = ImePlacement {
        caret: [724, 1596, 741, 1616],
        document: [0, 0, 2880, 1824],
    };
    assert_eq!(
        resolve_document_placement(
            false,
            true,
            false,
            Some(start_anchor),
            Some(shifted_degenerate)
        ),
        Some(start_anchor)
    );
    assert_eq!(
        resolve_document_placement(false, true, false, None, Some(start_anchor)),
        Some(start_anchor)
    );
    assert_eq!(
        resolve_document_placement(false, true, true, Some(start_anchor), Some(post_commit)),
        Some(post_commit)
    );
    assert_eq!(
        resolve_document_placement(false, true, true, Some(start_anchor), None),
        Some(start_anchor)
    );
    assert_eq!(
        resolve_document_placement(false, false, false, Some(start_anchor), Some(post_commit)),
        Some(post_commit)
    );
    assert_eq!(
        resolve_document_placement(true, false, false, Some(start_anchor), Some(post_commit)),
        Some(post_commit)
    );
}

#[test]
fn wm_ime_setcontext_suppresses_legacy_preedit_during_pending_lease_and_tracks_transitions() {
    let mut native_editor = editor();
    native_editor.native_composition = true;
    let mut fallback_editor = editor();
    fallback_editor.native_composition = false;
    assert!(!should_suppress_ime_composition_window(None, false));
    assert!(should_suppress_ime_composition_window(None, true));
    assert!(should_suppress_ime_composition_window(
        Some(native_editor),
        false
    ));
    assert!(!should_suppress_ime_composition_window(
        Some(fallback_editor),
        false
    ));
    assert!(!should_suppress_ime_composition_window(
        Some(fallback_editor),
        true
    ));

    // SAFETY: creates a private hidden window owned exclusively by this test.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            40,
            40,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    };
    struct Destroy(HWND);
    impl Drop for Destroy {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window created above.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    let _guard = Destroy(hwnd);

    write_local(|s| {
        *s = Local::default();
        s.pending_lease = true;
    });
    // SAFETY: dispatches WM_IME_SETCONTEXT directly to our private hidden window.
    let res = unsafe {
        message(
            hwnd,
            WM_IME_SETCONTEXT,
            WPARAM(1),
            LPARAM(ISC_SHOWUIALL as isize),
        )
    };
    assert!(res.is_some());
    assert_eq!(read_local(|s| s.applied_native_ui), Some(true));

    write_local(|s| {
        s.pending_lease = false;
        s.editor = Some(fallback_editor);
    });
    // SAFETY: dispatches WM_IME_SETCONTEXT directly to our private hidden window.
    let res = unsafe {
        message(
            hwnd,
            WM_IME_SETCONTEXT,
            WPARAM(1),
            LPARAM(ISC_SHOWUIALL as isize),
        )
    };
    assert!(res.is_none());
    assert_eq!(read_local(|s| s.applied_native_ui), Some(false));

    // SAFETY: dispatches WM_IME_SETCONTEXT deactivation to our private hidden window.
    let res = unsafe {
        message(
            hwnd,
            WM_IME_SETCONTEXT,
            WPARAM(0),
            LPARAM(ISC_SHOWUIALL as isize),
        )
    };
    assert!(res.is_none());
    assert_eq!(read_local(|s| s.applied_native_ui), None);

    write_local(|s| *s = Local::default());
}

#[test]
fn pointer_click_suppresses_stale_caret_until_post_click_context_and_normalizes_1px_caret() {
    // 1. Degenerate <6px heights (e.g. Qt/WeChat 1px TSF carets) expand to a
    //    DPI-scaled line height while preserving exact (left, top); normal
    //    heights (>=6px) stay untouched.
    assert_eq!(
        normalize_caret_rect_for_dpi(96, [479, 917, 481, 918]),
        [479, 917, 481, 937]
    );
    assert_eq!(
        normalize_caret_rect_for_dpi(144, [100, 200, 100, 201]),
        [100, 200, 102, 230]
    );
    assert_eq!(
        normalize_caret_rect_for_dpi(96, [143, 917, 145, 929]),
        [143, 917, 145, 929]
    );

    // 2. Clicking a new input box clears stale `last_placement` and suppresses
    //    re-delivered pre-click `s.placement` until a newer `context_seq` arrives,
    //    allowing even mid-composition snapping to the post-click real caret.
    struct StaticWindow(HWND);
    impl Drop for StaticWindow {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window created in this test.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    // SAFETY: private hidden STATIC window for ClientToScreen & DPI queries.
    let window = StaticWindow(unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            100,
            100,
            600,
            600,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let hwnd = window.0;
    let ed = editor();
    let box_a = ImePlacement {
        caret: [40, 400, 42, 420],
        document: [0, 0, 600, 600],
    };
    let box_b_real_1px = ImePlacement {
        caret: [320, 80, 322, 81],
        document: [0, 0, 600, 600],
    };
    let query_pos = || {
        let mut q = IMECHARPOSITION {
            dwSize: size_of::<IMECHARPOSITION>() as u32,
            dwCharPos: 0,
            ..Default::default()
        };
        // SAFETY: `q` is a valid sized IMECHARPOSITION buffer.
        let ok = unsafe { request(hwnd, IMR_QUERYCHARPOSITION as usize, (&raw mut q) as isize).0 };
        assert_eq!(ok, 1);
        q
    };

    write_local(|s| {
        *s = Local::default();
        s.editor = Some(ed);
        s.placement = Some(box_a);
        s.last_placement = Some(box_a);
        s.last_context_seq = 5;
    });
    viewer::surface_context().last_click.set(Some([310, 75]));

    on_pointer_click(hwnd);
    read_local(|s| {
        assert_eq!(s.placement, None);
        assert_eq!(s.last_placement, None);
        assert_eq!(s.suppressed_before_seq, Some(5));
    });
    // Immediately after clicking Box B, IMR_QUERYCHARPOSITION anchors at Box B's click, NOT Box A.
    let q_click = query_pos();
    assert_eq!((q_click.pt.x, q_click.pt.y), (410, 175));

    // A pre-click sync tick carrying stale Box A (`context_seq == 5`) stays suppressed.
    update_document(hwnd, Some(ed), None, Some(box_a), false, 5);
    let q_still_click = query_pos();
    assert_eq!((q_still_click.pt.x, q_still_click.pt.y), (410, 175));

    // Even if composition begins during click RTT before post-click TextContext arrives,
    // the post-click TextContext (`context_seq == 6`) unsuppresses, snaps to Box B's real
    // caret, and expands its degenerate 1px height into a valid line height.
    write_local(|s| s.composing = true);
    update_document(hwnd, Some(ed), None, Some(box_b_real_1px), false, 6);
    read_local(|s| {
        assert_eq!(s.suppressed_before_seq, None);
        assert_eq!(s.placement, Some(box_b_real_1px));
    });
    let q_real = query_pos();
    assert_eq!((q_real.pt.x, q_real.pt.y), (420, 180));
    assert!(
        q_real.cLineHeight >= 16,
        "degenerate 1px caret must expand to a usable line height, got {}",
        q_real.cLineHeight
    );

    // 3. A titlebar/frame-gesture click cancels suppression and clears last_click so the
    //    real document caret restores immediately on the next sync tick without a refresh RTT.
    write_local(|s| s.composing = false);
    viewer::surface_context().last_click.set(Some([300, 12]));
    on_pointer_click(hwnd);
    assert_eq!(read_local(|s| s.suppressed_before_seq), Some(6));
    cancel_pointer_click(hwnd);
    assert_eq!(viewer::surface_context().last_click.get(), None);
    assert_eq!(read_local(|s| s.suppressed_before_seq), None);
    update_document(hwnd, Some(ed), None, Some(box_a), false, 6);
    let q_restored = query_pos();
    assert_eq!((q_restored.pt.x, q_restored.pt.y), (140, 500));

    // 4. WM_KILLFOCUS clears stale last_click so a later Alt+Tab refocus never reuses it.
    viewer::surface_context().last_click.set(Some([250, 250]));
    // SAFETY: dispatches WM_KILLFOCUS directly to our private hidden window.
    unsafe {
        let _ = message(hwnd, WM_KILLFOCUS, WPARAM(0), LPARAM(0));
    }
    assert_eq!(viewer::surface_context().last_click.get(), None);

    viewer::surface_context().last_click.set(None);
    write_local(|s| *s = Local::default());
}
