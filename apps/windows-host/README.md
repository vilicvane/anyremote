# AnyRemote Windows host

This is the first Windows host application over authenticated QUIC sessions.
It is a workspace application (`publish = false`), separate from the desktop
product frontend. It uses the formal control, capture, graphics and video crates.

```powershell
cargo run -p anyremote-windows-host -- --init-identities NEW_IDENTITY_DIRECTORY
cargo run -p anyremote-windows-host -- --listen 127.0.0.1:4433 --identity NEW_IDENTITY_DIRECTORY/server.json --window DECIMAL_HWND
```

There are two explicit authorization scopes, with at most 64 starting windows:

- `--window HWND` admits that strong window lifetime and its observed same-process
  owner/menu descendants. Other independent windows in the process are excluded.
- `--app-window HWND` also retains a handle to that process lifetime and admits
  its independent top-level windows as they appear. This debug-host grant does
  not define a general Windows APP as a PID or authorize other processes.

The host's private `family::Catalog` assigns APP identities and re-evaluates
native relationships. Clients use host window IDs, never arbitrary remote HWNDs.
`WindowOpened`, `WindowChanged` and `WindowClosed` update the catalog; the last
admitted window closing ends that APP identity with `AppClosed`. Under a process
grant, closing the initial window leaves surviving independent windows available.
Detaching or disconnecting leaves external applications running. One attachment
is active at a time: it displays a selected root plus its associated surfaces.
Selecting another independent root replaces the attachment after confirmed input
cleanup. Reconnect creates new connection/attachment IDs for surviving windows.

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
machine and creates two source windows with an explicit process grant. F24 toggles their
black/white content. Visible panels show input counts, pointer coordinates and
the last key/button action; a small receipt also changes with every input. The
black/white sampling region remains clear for acceptance checks. Fixture mode
logs source paints, native input and window/menu lifecycle events. F8 opens a
native menu, F9 an owned modal window that disables its owner, F10 an independent
top-level, F11 closes only the current window, and Esc closes the modal. The
fixture has its own UI thread so native menu tracking does not block the host
input actor. Neither source uses a periodic animation timer. Never run the fixture on a normal user
desktop by bypassing that machine check.

The runtime owns the native MTA thread and Windows message pump. Network tasks
run on Tokio and communicate through a bounded command queue. `ActiveAttachment`
owns one controller and funnels release, retirement and disconnect through one
cleanup path. Public `WindowTracker::discover` supplies strong identities and
native facts; APP admission remains host policy. `WindowStream` owns per-surface
capture/bindings, composition, mapping history and delivery state. Normal work
waits on window changes and message wakeups. An incomplete observation retries
at 10 ms intervals for at most one second, releasing input and rejecting new
input until observation recovers; releases remain available. This bounded
recovery is not a normal polling or input batching loop.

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

The root and visible associated windows share one attachment and encoded video
stream. A private GPU compositor draws premultiplied BGRA layers in native
z-order on a transparent physical-pixel canvas, without CPU composition/readback.
Each frame and `Mapping` carries a front-to-back `surfaces` table with window
identity, geometry, enabled/foreground state and that surface's capture time.
The host translates image pixels to the matching native client area; disabled
owners and nonclient regions do not become clickable through an overlaid surface.

Recent mapping history retains only metadata, bounded to 64 entries. A family
has at most 64 authorized input targets and 16 visible capture surfaces; the
catalog contains at most 256 windows. The canvas is bounded to 16384 pixels per
axis and 256 MiB of BGRA. Stale or unknown mappings cannot create a native target.
When position/focus changes without a new capture, the host can re-present an
owned image only while its layout still matches. Presentation time advances,
while `capture_timestamp_100ns` retains the original pixel acquisition time.
The newest unbound capture is retained across transient window observation
changes, so a static source's only update is not lost. It can be bound only to
the same layout; resize/DPI/nonclient changes still require a matching new frame.

Keyboard reset establishes the input epoch and control lease. Activate requests
must satisfy Windows foreground policy; an observed foreground refusal is
reported as `NotForeground`, distinct from identity, geometry and platform errors.
Each activation makes one native request, then waits up to three seconds for a
stable observation without repeatedly invoking activation. This is an observation
deadline, not a hard bound on synchronous Windows calls. The `Activation` result carries its foreground outcome and resulting window
snapshot together, allowing the client to wait for a presented mapping with that
geometry before its first pointer action. If Windows refuses activation,
`BeginClick` can establish a new
epoch using a pending real user DOWN. The controller validates the mapped target,
raises it with guarded owner-family topmost restoration if needed, and verifies
the hit target before inserting that one DOWN. There is no extra synthetic click.
Windows and the application decide whether this click activates the source;
the ACK reports native input ownership. Its matching ordinary UP releases the
owned button in the same epoch even without foreground. No reset follows the DOWN.
One `KeyboardReceiver` and `Buttons` state covers the explicitly admitted family;
the host uses `InputController::set_targets` without duplicating native ownership.
Adding targets preserves the epoch. Removing any target first releases input and
invalidates synchronization; failed cleanup retains the old scope and pending
ownership. Complete cleanup includes `resume_after_mapping`, the host's published
mapping upper bound, and requests a fresh keyframe. A focused viewer must first
present a mapping strictly above that bound with an enabled foreground surface,
then send a new-epoch reset and await its ACK and mapping barrier. An unfocused
stdio controller must explicitly reset or focus.
Ordinary pointer/key operations use the formal controller's current desktop,
target, epoch and geometry checks. Family focus loss,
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
provided by the separate debug client and acceptance scripts. The dedicated-VM
`Test-RemoteWindowFamily.ps1` checks menus, modality, independent windows and APP
closure; `-ViewerFocus` additionally tests focused-viewer automatic input recovery.
These posted viewer messages exercise WndProc routing, not physical local input.
