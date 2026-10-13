# anyremote-tmux

Event-driven access to persistent Linux tmux terminals. MIT, Rust 1.88+.
Requires Linux, tmux in `PATH`, and a caller-owned Tokio runtime with I/O and
process support. Non-Linux builds expose no backend API.

## Direct pane access

`linux::control` connects through tmux Control Mode. Application bytes, pane IDs
and topology notifications are separate from the tmux frontend: there are no
tmux status bars, borders, menus or prefix-key bindings in the output stream.

```rust,no_run
# #[cfg(target_os = "linux")]
# async fn direct() -> std::io::Result<()> {
use anyremote_tmux::linux::{Name, Tmux, control::Event};
let tmux = Tmux::new(Name::new("my-app")?);
let mut control = tmux.control(&Name::new("work")?).await?;
let pane = control.list_panes().await?.remove(0);
control.select_output(pane.id).await?;
let snapshot = control.snapshot(pane.id).await?;
// Initialize your terminal from snapshot, then consume subsequent events.
control.input(pane.id, b"printf 'hello\\n'\r").await?;
if let Event::Output { pane, bytes } = control.next_event().await? {
    // Deliver bytes unchanged to this pane's terminal parser.
}
control.detach().await?;
# Ok(())
# }
```

Snapshot commands establish an ordered boundary: earlier output covered by the
snapshot is removed, later bytes remain in order. The snapshot includes the
visible/saved screens, exported modes, cursor, tab stops and unfinished escape
sequence. **It is not a complete terminal checkpoint**: tmux's public formats do
not export all modes, current SGR pen state or pending-wrap state. Scrollback is
not included. The caller implements rendering and chooses its fidelity policy.

`next_event` is cancellation safe. Cancelling a command is not: drop that control
instead of continuing its response stream or replaying input. No background task
or runtime is owned. Drain events continuously; lines, responses and queued events
have finite limits, and tmux may disconnect a slow control client. Drop requests
client termination; await `detach` when process reaping must be confirmed.

`resize_single_pane` changes the containing tmux window, including its local
attachments. Split windows are rejected so sibling panes and layouts cannot be
silently rearranged. Authentication, per-pane controller leases, session shutdown,
UI organization and network framing remain application responsibilities.

```sh
cargo run -p anyremote-tmux --example control
```

The example leaves its dedicated server alive; remove it with
`tmux -L anyremote-control-example kill-server` when no longer needed.

## tmux frontend over a PTY

`Tmux::attach` is a separate lower-level option for forwarding the complete tmux
frontend. It includes tmux's own UI and keyboard handling; the pane Demo uses
Control Mode above instead.

The PTY is owned by a tmux attachment; this crate does not expose standalone
PTY creation or arbitrary process spawning.

```rust,no_run
# #[cfg(target_os = "linux")]
# async fn example() -> std::io::Result<()> {
use anyremote_tmux::linux::{Name, Size, Tmux};

let tmux = Tmux::new(Name::new("my-app")?);
let attachment = tmux.attach(&Name::new("work")?, Size::new(100, 30)?)?;
attachment.pty().write_all(b"printf 'hello\n'\r").await?;
let mut bytes = [0; 4096];
let count = attachment.pty().read(&mut bytes).await?;
attachment.pty().resize(Size::new(120, 40)?)?;
attachment.detach().await?;
# Ok(())
# }
```

`Tmux::attach` starts a tmux client on an owned PTY, creating the session when
absent. `detach().await` kills and reaps **only that client**. The tmux server,
shell and programs remain alive. Drop requests client termination as a fallback;
use explicit detach when reaping must be confirmed. An existing server retains
its configuration; new servers use `/dev/null` unless `with_configuration` is set.

The PTY speaks `xterm-256color`. Reads and writes can run concurrently; callers
must serialize readers and writers separately. Reads are cancellation safe.
Cancelling `write_all` can leave an input prefix delivered: do not replay it.
Output is a stateful byte stream, not independently droppable video frames.
Linux slave closure is reported as read EOF. Resizing uses `TIOCSWINSZ`.

The crate owns no runtime, timer, unbounded queue, network connection or global
service. It runs as the calling Unix user and does not alter global tmux config.
Authorization, controller leases, terminal emulation, history policy, tmux server
lifetime, multi-client sizing and explicit session termination belong to the
application. tmux can also be attached locally or over SSH using the same socket.
This does not migrate an arbitrary shell already running outside tmux.

```sh
cargo run -p anyremote-tmux --example attach
cargo test -p anyremote-tmux -- --include-ignored
```

The ignored integration test creates and removes its own tmux server and verifies
that detaching reaps the client while the same shell PID survives reattachment.
The example leaves its session alive; remove it with
`tmux -L anyremote-example kill-session -t example` when finished.
