# AnyRemote Windows host

This is the first Windows host application over authenticated QUIC sessions.
It is a workspace application (`publish = false`), separate from the desktop
product frontend. It uses the formal control, capture, graphics and video crates.

```powershell
cargo run -p anyremote-windows-host -- --init-identities NEW_IDENTITY_DIRECTORY
cargo run -p anyremote-windows-host -- --listen 127.0.0.1:4433 --identity NEW_IDENTITY_DIRECTORY/server.json --window DECIMAL_HWND
```

Repeat `--window` to authorize up to 64 existing top-level windows. Clients list
and attach only these registered window lifetimes; an arbitrary remote HWND is
never accepted. Closing a source permanently removes that lifetime. Detaching
or disconnecting leaves external applications running. One attachment is active
at a time in this initial host. Disconnect retires its connection and attachment
IDs; reconnect lists the surviving source windows and obtains a new attachment.

`--listen ADDRESS:PORT` is the QUIC UDP endpoint; the default is loopback port
4433. The supplied identity establishes mutual TLS trust and a peer certificate
fingerprint. Identity creation writes separate `server.json` and `client.json`
files without overwriting an existing identity directory. Do not distribute the
server's private identity to clients. No certificate bypass or implicit anonymous
network input is available. Deployment, firewall configuration and provisioning
are separate from starting this process.

The default graphics and encoder policy requires hardware. `--software`
explicitly selects WARP plus the software H.264 encoder. There is no silent
backend fallback. `--fixture` is restricted to the dedicated `ANYREMOTE-LAB`
machine and creates two owned source windows for acceptance. F24 toggles their
black/white content. Visible panels show input counts, pointer coordinates and
the last key/button action; a small receipt also changes with every input. The
black/white sampling region remains clear for acceptance checks. Fixture mode
logs source paints, capture arrivals and geometry binding results to diagnose stale
pixels. Neither source uses a periodic animation timer. Never run the fixture on a normal user
desktop by bypassing that machine check.

The runtime owns the native MTA thread and Windows message pump. Network tasks
run on Tokio and communicate through a bounded command queue. `ActiveAttachment`
owns the controller and funnels release, retirement and disconnect through one
cleanup path. `WindowStream` owns capture, immutable pixel/geometry bindings,
mapping history and delivery state. The native thread waits on window changes
and message wakeups; it has no polling timer.

A separate MTA worker owns the encoder, with one queued job and one completion
slot. Encoding therefore does not occupy the native actor. A completion is
published only for the current attachment and the job's still-valid geometry;
discarding an encoded picture forces a fresh IDR. Capture retains the newest
owned raw image while encoding or transmission is busy. Control/input replies
and media use separate QUIC streams. Capture/codec failures retire the attachment
and remain observable in the event stream.

Detaching cancels the attachment's encoding without waiting for the worker.
Process shutdown releases native input before joining it. The encoder's
three-second deadline is cooperative: synchronous driver calls and contention
on the shared D3D11 device cannot be given a hard termination bound.

The lab also confirmed an unresolved Windows CaptureService deadlock when source
closure races with stopping capture. `GraphicsCaptureSession::Close` can block
the native actor, preventing retirement notifications and normal shutdown.
This is tracked separately from the refactor; see the
[source-close diagnosis and follow-up](../../docs/remote-debug.md#状态所有权重构与关闭故障同日).

Video includes an opaque mapping ID and physical capture origin derived from
DWM frame bounds, alongside the actual control snapshot. Pointer coordinates
are image pixels, translated to client pixels only by the host. Recent mappings
are bounded to 64; stale or unknown mappings cannot create a native input target.
When position/focus changes without a new capture, the host can re-present an
owned image only while its layout still matches. Presentation time advances,
while `capture_timestamp_100ns` retains the original pixel acquisition time.
The newest unbound capture is retained across transient window observation
changes, so a static source's only update is not lost. It can be bound only to
the same layout; resize/DPI/nonclient changes still require a matching new frame.

Keyboard reset establishes the input epoch and control lease. Activate requests
must satisfy Windows foreground policy; an observed foreground refusal is
reported as `NotForeground`, distinct from identity, geometry and platform errors.
The `Activation` result carries its foreground outcome and resulting window
snapshot together, allowing the client to wait for a presented mapping with that
geometry before its first pointer action. If Windows refuses activation,
`BeginClick` can establish a new
epoch using a pending real user DOWN. The controller validates the mapped target,
raises it with guarded owner-family topmost restoration if needed, and verifies
the hit target before inserting that one DOWN. There is no extra synthetic click.
Windows and the application decide whether this click activates the source;
the ACK reports native input ownership. Its matching ordinary UP releases the
owned button in the same epoch even without foreground. No reset follows the DOWN.
Ordinary pointer/key operations use the formal controller's current desktop,
target, epoch and geometry checks. Focus loss,
resize, input release, detach and disconnect release owned input and invalidate
its epoch. A `Detached` reply or unsolicited `AttachmentRetired` notification
reports logical retirement and native cleanup separately. Failed cleanup keeps
the lease in `Releasing` and blocks replacement;
a later attach retries the native pending cleanup before claiming a target.
Secure desktops and elevated-target input are not implemented by this host.

Stdout is JSONL. Its `ready` event includes PID, bound address, session ID and
authorized window IDs/HWNDs. Diagnostic events, including fixture input, go to
stderr. Write `quit` on stdin or press Ctrl+C for explicit cleanup and shutdown.
The `activation_attempt` diagnostic includes request time, calling/target thread
IDs, the native return value and immediate foreground HWNDs for activation issues.
Window enumeration, metadata, presentation and native-input verification are
provided by the separate debug client and acceptance scripts.
