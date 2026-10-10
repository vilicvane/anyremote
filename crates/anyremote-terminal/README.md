# anyremote-terminal

Event-driven Linux PTY attachments to persistent tmux sessions. MIT, Rust 1.88+.
Requires Linux, tmux in `PATH`, and a caller-owned Tokio runtime with I/O and
process support. Non-Linux builds expose no backend API.

```rust,no_run
# #[cfg(target_os = "linux")]
# async fn example() -> std::io::Result<()> {
use anyremote_terminal::linux::{Name, Size, Tmux};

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
cargo run -p anyremote-terminal --example attach
cargo test -p anyremote-terminal -- --include-ignored
```

The ignored integration test creates and removes its own tmux server and verifies
that detaching reaps the client while the same shell PID survives reattachment.
The example leaves its session alive; remove it with
`tmux -L anyremote-example kill-session -t example` when finished.
