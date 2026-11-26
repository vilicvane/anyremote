# AnyRemote Windows host

This is the first Windows host application over authenticated QUIC sessions.
It is a workspace application (`publish = false`), separate from the desktop
product frontend. It uses the formal control, capture, graphics and video crates.
Pass `--allow-clipboard-exchange` to grant the selected attachment explicit
text and ordinary-file exchange for this run. See [Windows exchange](../windows-exchange/README.md).

Use `--allow-app-audio` to grant capture of the process tree rooted at the
mapped application. The client can request PCM after attaching that source.
Microphone forwarding requires an explicit local render endpoint supplied as
`--virtual-microphone-endpoint ENDPOINT_ID` and a separate client action.
The host waits for the selected ordinary-desktop application to own foreground
input and for the endpoint to open before accepting microphone samples.
See the [Windows channel contract](../../docs/windows-client-channels.md).

The ordinary-desktop APP ↔ selected-monitor switching and OLE cancellation
checkpoint passed 84 VM checks on one frozen host/client build on 2026-10-29.
A separate coordinator checkpoint verified desktop handoff, held-key return and
APP survival after host Stop. The standalone High input broker subsequently
passed native High/Medium input, asynchronous detach and held-input disconnect
cleanup checks. These are separate acceptance snapshots, using QUIC loopback
and explicit software media; they do not establish hardware or cross-machine
acceptance. Coordinated High startup and cleanup passed the separate High03
native gate, including consent delayed beyond 45 seconds and retained-APP Stop.
Secure-desktop control remains
unimplemented. See the
[client integration contract](../../docs/windows-client-integration.md),
[ordinary-desktop evidence](../../docs/remote-debug.md) and
[High input evidence](../../docs/windows-input-broker.md).

```powershell
cargo run -p anyremote-windows-host -- --init-identities NEW_IDENTITY_DIRECTORY
cargo run -p anyremote-windows-host -- --listen 127.0.0.1:4433 --identity NEW_IDENTITY_DIRECTORY/server.json --window DECIMAL_HWND
```

There are two explicit window authorization scopes, with at most 64 starting windows:

- `--window HWND` admits that strong window lifetime and its observed same-process
  owner/menu descendants. Other independent windows in the process are excluded.
- `--app-window HWND` also retains a handle to that process lifetime and admits
  its independent top-level windows as they appear. This debug-host grant does
  not define a general Windows APP as a PID or authorize other processes.

`--desktop` separately authorizes full ordinary-privilege interactive control of
the current login's desktop, including Run, the taskbar and applications outside
the launcher list. Protocol launch grants are configured independently of this desktop access. Normal UIPI
boundaries still apply. The grant can be used alone or with window/launcher
grants. Without it, `ListDisplays`
returns an empty directory and `AttachDesktop` is rejected. The client chooses
a current host-issued display ID, never an HMONITOR. `Start-RemoteDebug.ps1`
and `Start-WindowsSession.ps1` expose the same explicit grant as `-Desktop`;
the session coordinator forwards `--desktop` to its ordinary user host.

`--allow-app-search` permits the paired client to search and start classic
applications discovered for this user at Host startup. `--allow-launch-by-path`
separately permits starting a local executable by its complete drive path with
an empty argument list. Both grants default to off. These applications share
the managed Job and window lifecycle described below. [Client protocol](../../docs/windows-client-integration.md#搜索已安装应用和按路径启动)

`--launchers ABSOLUTE_JSON_PATH` adds configured launchers. Each definition has
`id`, `label`, an existing absolute `executable`, `arguments`, and optional
`directory`. The peer selects only the ID. A suspended root is assigned to an
owned Windows Job before execution; the host retains job members' process
handles and admits their independent/owned windows. APPs remain alive with no
windows or after root exit while a child remains. The job never kills APPs when
the host closes. Network disconnect preserves the APP ID, process and job;
host restart does not yet recover these jobs. `AppExited` confirms an empty job.
`CloseApp` uses ordinary window close and does not terminate processes.
Console-subsystem APPs receive their own Windows console and input/output
buffers; GUI APPs do not acquire an extra console. This separates APP standard
I/O from host logging, including when the host exits first. It is normal Windows
console behavior, not a terminal protocol or a redirected terminal stream.

`--session-control ABSOLUTE_JSON_PATH` binds this user-side host to a locally
authorized coordinator run. `--log-directory NEW_DIRECTORY` redirects output
for launch without inherited standard handles. Windows session changes are
observed off the actor and revoke this generation before further input, text,
activation or APP mutation. Revocation retires the attachment and confirms both
keyboard and text cleanup; stale acknowledgments and reconnect cannot regrant.
The network remains available for status after return. See
[Windows sessions and APPs](../../docs/windows-session.md) for installation,
coordinator lifetime, recovery and protocol acceptance.

The host's private `family::Catalog` assigns APP identities and re-evaluates
native relationships. Clients use host window IDs, never arbitrary remote HWNDs.
`WindowOpened`, `WindowChanged` and `WindowClosed` update the catalog; the last
admitted window closing ends an explicit debug-window grant with `AppClosed`.
Managed launcher APPs instead remain until `AppExited`. Under a process
grant, closing the initial window leaves surviving independent windows available.
Detaching or disconnecting leaves external applications running. One attachment
is active at a time: it displays a selected root plus its associated surfaces,
or one selected monitor. Switching between APP and desktop retires the old
attachment and confirms keyboard/pointer/text cleanup before attaching the new
view. The QUIC connection, Windows login and APP process/job remain the same.
Reconnect creates new connection/attachment IDs for surviving sources.
Parallel views, combined multi-monitor capture and display configuration are
not implemented in this stage.

`--listen ADDRESS:PORT` is the QUIC UDP endpoint; the default is loopback port
4433. The supplied identity establishes mutual TLS trust and a peer certificate
fingerprint. Identity creation writes separate `server.json` and `client.json`
files without overwriting an existing identity directory. Do not distribute the
server's private identity to clients. No certificate bypass or implicit anonymous
network input is available. Deployment, firewall configuration and provisioning
are separate from starting this process.

The default graphics and encoder policy requires hardware. `--software`
explicitly selects WARP plus the software H.264 encoder. There is no silent
backend fallback. `--fixture` is restricted to the dedicated `ANYREMOTE-LAB` and
`ANYREMOTE-A9457` VMs and creates two source windows with an explicit process grant. F24 toggles their
black/white content. Visible panels show input counts, pointer coordinates and
the last key/button action; a small receipt also changes with every input. The
black/white sampling region remains clear for acceptance checks. Fixture mode
logs source paints, native input and window/menu lifecycle events. F4 opens a
hidden-owner menu, F5 a hidden capture window, F6 clears focus, and F7 opens a
native combo dropdown. F8 opens a native menu, F9 an owned modal window that disables its owner, F10 an independent
top-level, F11 closes only the current window, and Esc closes the modal. The
fixture has its own UI thread so native menu tracking does not block the host
input actor. Neither source uses a periodic animation timer. Never run the fixture on a normal user
desktop by bypassing that machine check.

`Test-RemoteApps.ps1 -AppFixture -Desktop -LocalFixtureEvidence` reads this run's
native fixture receipts only on the `ANYREMOTE-LAB` loopback endpoint. It checks
menu/combo selection, reset without focus, hidden capture and hidden-owner menus,
alongside the existing APP/desktop roundtrip. Esc/Enter DOWN ends the hidden-owner
menu before a separate UP; the test verifies that owner remains foreground and
the UP retains synchronized input and arrives before fixture restoration. The
script checks generic VK_SHIFT plus scan code and parks the pointer outside all
sampled pixels. `run-10` passed all eight checks. These fixture windows do not establish OLE
`DoDragDrop` capture or cancellation support.

The parent runtime owns the native MTA thread, Windows message pump, strong
window/display identities and input controller. Network tasks communicate with it
through a bounded command queue. `ActiveAttachment` funnels release, retirement
and disconnect through one cleanup path. Public `WindowTracker::discover`
supplies native facts; APP admission remains host policy. Parent `WindowStream`
and `DesktopStream` retain only authorized scene snapshots and input mapping
history. `ViewResources::{Window,Desktop}` owns matching input/stream resources
in each variant, so they cannot be paired incorrectly. The stream is last to
preserve input cleanup/quarantine before media retirement; the former
`ViewStream` module has been removed.
An incomplete catalog observation retries at 10 ms intervals for at most one
second, releasing input and rejecting new input until observation recovers;
releases remain available. This is bounded recovery, not normal polling.

A single supervised `--media-worker` child owns WGC, the GPU compositor and the
encoder. It receives only explicit authorized scenes over private stdin/stdout
pipes, and returns bounded H.264/alpha packets. Raw BGRA images remain on its
shared D3D11 device. The child receives no QUIC identity or input authority.
Its local window identities cannot create parent input targets: the parent
checks scene revision, retained source lifetimes, surface order and native
geometry before publishing a picture and its mapping. For monitors, the child
uses read-only `DisplayObservation` values and checks device name, physical bounds,
DPI and virtual-desktop facts; native handles and tracker IDs are not compared
across processes. These observations carry no lifetime ID or input authority and
add no display-notice HWND to the WGC thread. This makes no claim about helper
windows inside Windows' WGC implementation. The parent retains its event-driven
`DisplayTracker` and validates every returned frame against the authorized lifetime.
Window and monitor capture share `MediaDelivery` and the existing
bounded encoder, rather than creating a second send-credit state machine.

Native display-read failures invalidate the scene while retaining the diagnostic
chain. A failed monitor-capture start or frame read is likewise classified as scene invalidation
only if re-observation fails or shows changed native facts; unchanged facts leave
the original capture error terminal. Completion predicates preserve typed errors
and return encoding credit. Codec and packet failures remain terminal media errors.

There is one pending scene update, one encoded picture awaiting delivery credit,
one queued encode job and one encoder completion. Native work is event driven;
static windows need no periodic capture or heartbeat. Discarded pictures return
credit and require an IDR. Control/input replies and media retain separate QUIC
streams. Startup, scene application (including capture removal), native media
work, encoding and shutdown each have a five-second supervision deadline.
The encoder also retains its three-second cooperative codec deadline.

Detaching releases owned input and retires its mapping immediately; the child
acknowledges media cleanup separately. `CleanupResult` describes joint keyboard,
pointer and remote text ownership, not CaptureService health. A stalled/failed media worker produces a
`Fault`, terminates only that owned child and prevents further attachments in
this host incarnation. No automatic worker restart occurs. Status, window
catalog, connection control and host exit remain available. Process shutdown
waits a bounded interval to confirm child exit, and reports failure if it cannot
confirm termination. A kill-on-close Windows job also contains the child if the
parent crashes.

This contains a confirmed Windows CaptureService source-close/stop deadlock;
it does not patch the system service. Killing a client process does not prove
service-side resources recovered, so repeated retries are deliberately disabled.
Waiting for the public item `Closed` event or reversing pool/session Close order
is not a proven repair. See [diagnosis and regression cases](../../docs/capture-service-deadlock.md).

The root and visible associated windows share one attachment and encoded video
stream. A private GPU compositor draws premultiplied BGRA layers in native
z-order on a transparent physical-pixel canvas, without CPU composition/readback.
Each window frame and `Mapping` carries `mapping.Window` with a front-to-back
`surfaces` table, window
identity, geometry, enabled/foreground state and that surface's capture time.
The host translates image pixels to the matching native client area; disabled
owners and nonclient regions do not become clickable through an overlaid surface.

Desktop frames instead carry `mapping.Desktop`: display ID, topology revision,
physical bounds and DPI. `Attachment.target` and `Attached.view` are likewise
typed window/desktop variants; desktop views have no invented window/client
rectangle. Pointer coordinates are validated against the selected display and
translated to physical screen coordinates. Ordinary desktop nonclient input
and foreground changes between APPs are allowed. Display topology changes
retire the old display lifetime, attachment and mappings; clients must select a
fresh display ID. This does not recreate a closed monitor capture automatically.
An empty monitor topology is recoverable. Failed native observations or invalid
geometry retire old identities without permanently closing the tracker; only
identity or revision exhaustion is terminal. Unit regressions cover removal,
empty topology and recovery, while topology changes still need end-to-end testing.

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
Desktop focus does not request window activation: the client waits for an
actually presented matching display, a reset ACK and a newer mapping before
opening the input gate. Its controller shares the same keyboard/button
ownership and cleanup core. Reset-only desktop batches do not require a focused
foreground APP. Captured desktop pointers validate the original desktop, strong
capture-owner lifetime and physical-input conflicts without requiring that owner
to be visible. Foreground menu mode additionally validates its native menu-owner
relationship. Owned keyboard UPs require the original active desktop's release
eligibility, so a menu ending on DOWN does not invalidate its matching UP.
The backend's default owned-UP policy still checks the target; APP behavior is
unchanged. A button release does not need a live old mapping.
With a separately installed helper, `--desktop --input-broker INSTALLED_EXE`
routes the whole desktop attachment's keyboard/pointer ownership to the linked
High process. The host stays Medium. Coordinated starts select the installed
helper through `Start-WindowsSession.ps1 -Desktop -InputBroker INSTALLED_EXE`;
the protected session configuration is the only backend source, so a coordinated
host rejects a separate `--input-broker` argument. APP attachments still use the
Medium path. The real UAC
prompt authorizes local helper startup, not remote control of the secure desktop.
See [installation and remaining High checks](../../docs/windows-input-broker.md).

Ordinary desktop OLE now recognizes message-only capture through the accepted
gesture's retained native thread identity. Cleanup waits for the asynchronous
`WM_CANCELMODE` callback and, when still valid, scoped semantic cancellation;
it does not equate message delivery with completed cleanup. The two native OLE
acceptance groups passed. Failed cancellation still retains ownership and blocks
replacement. APP-scope OLE and High OLE acceptance remain separate gaps; a full
desktop grant does not promise cancellation support in every third-party APP.

`--text-service ABSOLUTE_DLL_PATH` enables remote text through an explicitly
installed, matching `anyremote_windows_text_tip.dll`. Machine registration and
target-user enablement are separate deployment steps; starting the host does
neither. `TextCommand` discovers native capabilities and drives composition or
one committed Unicode insertion over the input stream. Results use `TextResult`,
independent of keyboard ACKs. Text generations bind the authorized attachment,
target and keyboard epoch; caret events also carry verified physical geometry.
Remote text currently accepts APP views only; desktop text requests return an
explicit unavailable result. Desktop TSF routing is a later stage.

Revocation releases keyboard/pointer input immediately. The control lease stays
`Releasing` until both input and text cleanup are confirmed. A missing HWND is
not cleanup proof, and unknown text results are never replayed. Static contexts
use events; each native text operation has one three-second dispatch/edit
deadline, and host shutdown permits eight seconds for the in-flight operation
and cleanup. Native calls remain on the text worker. No client-local IME or
candidate UI is implemented. See [remote text](../../docs/remote-text.md) for
protocol commands and the dedicated `--text-fixture` acceptance entry.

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

`Test-RemoteApps.ps1 -AppFixture -Desktop` is the VM acceptance entry for a host
started with `--desktop` and a fixture launcher.
It checks APP → primary-monitor desktop → original APP on one connection,
stable logon/APP identity, fresh attachments, mapped dimensions, decoded and
actually presented F24 pixels, nonclient button ownership and switching cleanup.
`-LocalFixtureEvidence` adds automated native Shift UP and desktop-control checks
on the dedicated loopback VM; other runs need independent fixture-log checks. A
protocol cleanup result alone is not proof that the source consumed the release. See
[Windows session acceptance](../../docs/windows-session.md#验收) for parameters.

The 2026-10-29 `run-10` passed eight APP/desktop checks, including decoded and
independently captured viewer pixels, stable APP identity, switching cleanup,
native menus/dropdowns, reset without focus, hidden capture and separate hidden-menu
Esc/Enter DOWN/UP with synchronized native receipts. `regression-06` passed all
15 baseline, 13 window-family/focus and eight media-isolation checks using the same
host/client binaries. All phases exited with code 0, without forced termination
or cleanup errors. The harness waits for actual presentation and synchronized,
non-arming input before a new family key DOWN; it does not force focus/reset or
replay rejected input.

The final source passes 69 host tests (two private subprocess entries ignored),
strict Clippy and Rust 1.88 checks. Four actual `claude-opus-5-5` / `xhigh` English
reviews led to matching view resources, desktop input and media-topology fixes.
See the [desktop acceptance record](../../docs/remote-debug.md#桌面往返验证记录2026-10-29)
for the preserved failed runs, final evidence and scope. OLE capture/cancellation
is the next discrete gap before UAC; desktop TSF and elevated-target input also
remain unfinished.
