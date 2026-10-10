use super::{invalid, protocol::unescape};
use crate::linux::Size;
use std::io;

pub(super) const STATE_FORMAT: &str = "#{pane_width}|#{pane_height}|#{cursor_x}|#{cursor_y}|#{alternate_on}|#{alternate_saved_x}|#{alternate_saved_y}|#{cursor_flag}|#{insert_flag}|#{origin_flag}|#{wrap_flag}|#{keypad_cursor_flag}|#{keypad_flag}|#{scroll_region_upper}|#{scroll_region_lower}|#{mouse_standard_flag}|#{mouse_button_flag}|#{mouse_all_flag}|#{mouse_sgr_flag}|#{pane_tabs}";

/// Terminal state exposed by tmux's public format interface. Coordinates are
/// zero based. This is not a complete terminal-emulator checkpoint: tmux 3.4
/// does not export every parser mode or the current SGR pen through formats.
#[derive(Debug)]
pub struct TerminalState {
    /// Dimensions in character cells.
    pub size: Size,
    /// Cursor column and row, zero based.
    pub cursor: (u16, u16),
    /// Whether the alternate screen is active.
    pub alternate: bool,
    /// Cursor saved when entering the alternate screen.
    pub saved_cursor: (u16, u16),
    /// Whether the cursor is visible.
    pub cursor_visible: bool,
    /// Insert rather than overwrite mode.
    pub insert: bool,
    /// Cursor positions are relative to the scrolling region.
    pub origin: bool,
    /// Automatic wrapping at the right margin.
    pub wrap: bool,
    /// Application cursor-key encoding.
    pub application_cursor: bool,
    /// Application numeric-keypad encoding.
    pub application_keypad: bool,
    /// Top and bottom scrolling-region rows, inclusive and zero based.
    pub scroll_region: (u16, u16),
    /// Mouse button press/release reporting.
    pub mouse_standard: bool,
    /// Mouse motion reporting while a button is pressed.
    pub mouse_button: bool,
    /// All mouse motion reporting.
    pub mouse_all: bool,
    /// SGR mouse coordinate encoding.
    pub mouse_sgr: bool,
    /// Tab-stop columns, zero based.
    pub tabs: Vec<u16>,
}

/// A bounded visible-screen snapshot, plus the saved primary screen when an
/// alternate buffer is active. Rows contain tmux-generated SGR escape sequences.
/// Historical scrollback is not included. `pending` is an unfinished application
/// escape sequence and must precede live bytes when restoring a terminal parser.
#[derive(Debug)]
pub struct PaneSnapshot {
    /// Publicly observable terminal modes and cursor state.
    pub state: TerminalState,
    /// Visible rows, with style sequences and no newline terminators.
    pub visible: Vec<Vec<u8>>,
    /// Saved primary-screen rows; meaningful only when `state.alternate` is true.
    pub saved: Vec<Vec<u8>>,
    /// Incomplete parser input that precedes subsequent output events.
    pub pending: Vec<u8>,
}

impl PaneSnapshot {
    pub(super) fn parse(
        state: &[Vec<u8>],
        visible: Vec<Vec<u8>>,
        saved: Vec<Vec<u8>>,
        pending: Vec<Vec<u8>>,
    ) -> io::Result<Self> {
        let line = state
            .first()
            .ok_or_else(|| invalid("missing terminal state"))?;
        let text = std::str::from_utf8(line).map_err(|_| invalid("invalid terminal state"))?;
        let fields: Vec<_> = text.split('|').collect();
        if fields.len() != 20 {
            return Err(invalid("incomplete terminal state"));
        }
        let num = |i: usize| {
            fields[i].parse::<u16>().map_err(|_| {
                invalid(&format!(
                    "invalid terminal state number at field {i}: {:?}",
                    fields[i]
                ))
            })
        };
        let flag = |i| num(i).map(|n| n != 0);
        let state = TerminalState {
            size: Size::new(num(0)?, num(1)?)?,
            cursor: (num(2)?, num(3)?),
            alternate: flag(4)?,
            saved_cursor: if flag(4)? { (num(5)?, num(6)?) } else { (0, 0) },
            cursor_visible: flag(7)?,
            insert: flag(8)?,
            origin: flag(9)?,
            wrap: flag(10)?,
            application_cursor: flag(11)?,
            application_keypad: flag(12)?,
            scroll_region: (num(13)?, num(14)?),
            mouse_standard: flag(15)?,
            mouse_button: flag(16)?,
            mouse_all: flag(17)?,
            mouse_sgr: flag(18)?,
            tabs: fields[19]
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().map_err(|_| invalid("invalid tab stop")))
                .collect::<io::Result<_>>()?,
        };
        Ok(Self {
            state,
            visible,
            saved,
            pending: unescape(&pending.join(&b'\n'))?,
        })
    }
}
