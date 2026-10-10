//! Demo adapter from a tmux screen snapshot to a native VT terminal.
//! Live application output bypasses this entirely.
use anyremote_terminal::linux::control::PaneSnapshot;
use std::io::Write;

pub fn render(snapshot: &PaneSnapshot) -> Vec<u8> {
    let s = &snapshot.state;
    let mut out = b"\x1b[?1049l\x1b[?6l\x1b[4l\x1b[?7l\x1b[r\x1b[0m\x1b[2J".to_vec();
    if s.alternate {
        rows(&mut out, &snapshot.saved);
        cursor(&mut out, s.saved_cursor);
        out.extend_from_slice(b"\x1b[?1049h\x1b[2J");
    }
    rows(&mut out, &snapshot.visible);
    out.extend_from_slice(b"\x1b[0m\x1b[3g");
    for &column in &s.tabs {
        cursor(&mut out, (column, 0));
        out.extend_from_slice(b"\x1bH");
    }
    write!(
        out,
        "\x1b[{};{}r",
        s.scroll_region.0 + 1,
        s.scroll_region.1 + 1
    )
    .unwrap();
    for (mode, enabled) in [
        (1, s.application_cursor),
        (7, s.wrap),
        (25, s.cursor_visible),
        (1000, s.mouse_standard),
        (1002, s.mouse_button),
        (1003, s.mouse_all),
        (1006, s.mouse_sgr),
    ] {
        write!(out, "\x1b[?{mode}{}", if enabled { 'h' } else { 'l' }).unwrap();
    }
    out.extend_from_slice(if s.application_keypad {
        b"\x1b="
    } else {
        b"\x1b>"
    });
    if s.insert {
        out.extend_from_slice(b"\x1b[4h");
    }
    if s.origin {
        out.extend_from_slice(b"\x1b[?6h");
        cursor(
            &mut out,
            (s.cursor.0, s.cursor.1.saturating_sub(s.scroll_region.0)),
        );
    } else {
        cursor(&mut out, s.cursor);
    }
    out.extend_from_slice(&snapshot.pending);
    out
}

fn rows(out: &mut Vec<u8>, rows: &[Vec<u8>]) {
    out.extend_from_slice(b"\x1b[0m");
    for (row, bytes) in rows.iter().enumerate() {
        cursor(out, (0, row as u16));
        out.extend_from_slice(bytes);
    }
}

fn cursor(out: &mut Vec<u8>, (x, y): (u16, u16)) {
    write!(out, "\x1b[{};{}H", u32::from(y) + 1, u32::from(x) + 1).unwrap();
}
