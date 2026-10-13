# Changelog

## Unreleased

- Rename the package to `anyremote-tmux` to describe its tmux-specific APIs;
  retain the Linux-only backend and its owned tmux frontend PTY.
- Add direct pane access through tmux Control Mode, typed pane/window IDs,
  bounded protocol parsing and ordered screen/state snapshots.
- Add isolated integration coverage for pane identity, output isolation,
  direct Ctrl+B input and incomplete escape sequences at snapshot boundaries.

## 0.1.0

- Add Linux tmux attachments with owned PTYs, event-driven I/O, resizing and explicit detach.
- Validate names and sizes; document cancellation, ownership and persistent-session boundaries.
