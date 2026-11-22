# AnyRemote protocol debug client

The Windows debug executable exercises the session protocol and native viewer.
The desktop launcher embeds the same Rust client through `EmbeddedClient`.
The local JSONL commands `push-clipboard`, `pull-clipboard` and
`cancel-exchange` exercise the selected attachment's explicit clipboard and
file exchange when the source grants it. See [Windows exchange](../windows-exchange/README.md).
Its STA viewer thread owns the mapped HWND, native input, session state and
video presentation. Separate workers handle QUIC and Media Foundation decoding,
so a pending decode leaves the viewer's input method and window message pump responsive.
The launcher receives catalog updates and mapping confirmations through typed
callbacks. Opening a window shows its video surface in a native window. Closing
that window detaches the view and keeps the catalog connection open.
The mapped window draws its root client area under local DWM chrome. Menus
and dialogs that extend beyond the client appear at their mapped screen
positions in an owned popup. Its region follows the visible window rectangles
and leaves gaps between them interactive for other local windows. Opening a
menu preserves the root picture's size and keyboard focus. Initial sizing uses the physical source client
extent and the effective monitor scales on both ends. A DPI-unaware APP can
still report 96 DPI on a 150% source monitor. On attachment, resize, or a change
of local monitor DPI, the client sends the physical viewport and its DPI. An
authorized remote display can adopt the requested scale. Other displays preserve
their scale and the host converts the source client dimensions. Held input and
IME composition are released at the transition. Input resumes after the host's
measured result and a matching frame have both arrived. Pointer and IME
coordinates use the same crop as the presented pixels. Opening a minimized APP
first requests restoration and waits for its observed, visible client rectangle.
Reopening a mapping after a viewport error retries its current size and DPI.
For a press on root content, the host's native hit result decides whether to
enter a local caption move or border resize. Modified clicks and button
chords stay on the remote input path.
While dragging a selection or slider, captured motion outside the viewer
reaches the original remote client's nearest visible edge. An overlay or
changed layout stops motion into that area. The final legal move precedes
the owned button release. The APP protocol currently requires each move to
hit its published client area, including while the source holds capture.
The [client integration contract](../../docs/windows-client-integration.md)
describes the current wire protocol, supported host configurations and acceptance
boundaries for connecting a product client. JSONL commands below are this debug
application's adapter interface, not the network protocol itself.
The native window contains the video surface, APP/desktop list and command buttons,
input status, a JSON command editor, and a bounded protocol event log. Commands
can be entered in that editor; protocol events are also emitted as JSON lines on
standard output. Standard error is reserved for process diagnostics. No media
payload, certificate private key or per-frame pixel dump is logged.

```powershell
cargo build -p anyremote-debug-client
target/debug/anyremote-debug-client identities --directory artifacts/new-debug-identity
target/debug/anyremote-debug-client --connect 127.0.0.1:44330 --identity artifacts/new-debug-identity/client.json
# Optional: attach a known host window after Welcome and Windows authorization.
target/debug/anyremote-debug-client --connect 127.0.0.1:44330 --identity artifacts/new-debug-identity/client.json --attach 42
# Automation mode: additionally read JSON lines from stdin; EOF exits.
target/debug/anyremote-debug-client --connect 127.0.0.1:44330 --identity artifacts/new-debug-identity/client.json --stdio
```

The default GUI does not read stdin and remains open without a terminal input
pipe. `--stdio` explicitly enables the machine command stream; closing that
stream also closes the client. Both modes retain the same native viewer and
protocol log. Toolbar actions use the same requests as the JSON editor.

Add `--audio` for the debug client to play the selected APP's process-tree
audio when the host grants `--allow-app-audio`. The desktop launcher uses this
capability automatically. With a foreground APP selected and a host-configured
virtual microphone, `{"id":24,"cmd":"microphone","enabled":true}` explicitly opens
the local default communications microphone after the host accepts the request.
Send the same command with `"enabled":false` and a fresh ID to stop.
`state` reports `microphone_attachment`, `microphone_enabled` and the current
output generation's WASAPI frame count. A reconnect requires new microphone consent.

Identity generation creates a new directory containing mutually authenticated
server/client identities. Give the host `server.json` and the client
`client.json`. Existing identity directories are not overwritten. There is no
certificate verification bypass. Use `--software` to explicitly select WARP
and software decoding; the default requests D3D11 decoding and never falls
back silently. D3D11 surfaces do not themselves prove hardware codec execution.

`--no-activate` keeps the visible native viewer from taking foreground focus.
It is intended for automated tests where host and client share the experiment
VM's desktop. The viewer still presents real pixels. The video child accepts
keyboard, pointer buttons and wheel messages, preserves raw key metadata, and
stretches its image to the current video surface size. The local controls and
JSON editor keep their own keyboard input; Tab on the video surface remains a
remote raw key. Resizing this standalone diagnostic window changes its local
presentation. Use `viewport` to exercise the source sizing and DPI request that
the desktop client's mapped window sends automatically.

Click an APP row in the remote views list to display that window, then click its remote
client area in the video to send input. Attach / switch also displays the selected
row. Switching releases and detaches the old target before attaching the new one;
rapid selections keep only the latest requested target. The status line names
the current view and shows the pending target during a switch.

Hosts started with explicit desktop authority also publish display rows. Selecting
a Desktop row switches to that complete display, including the taskbar and window
title bars. Selecting the original APP row returns to the same running APP using
the same connection and Windows logon; views get fresh attachment IDs. Both directions
wait for native keyboard/pointer and TSF cleanup before granting the replacement.
Desktop focus resets against an actually presented matching frame, waits for the
reset ACK and a newer frame, and does not activate a fabricated root window.
For scripted input, wait for `state.synchronized=true` and `state.arming=false`;
the reset ACK alone does not prove that the subsequent picture was presented.
Foreground changes between APPs on that desktop do not pause input. Local viewer
focus loss still releases it. A display topology change retires its identity and
requires an explicit new selection. A standalone host with a locally installed,
explicitly authorized High input broker can control High and Medium targets in
the same desktop attachment using this existing client protocol. The broker's
local UAC startup and native acceptance are documented
[separately](../../docs/windows-input-broker.md); the separate High03 gate also
verified coordinated startup and cleanup. Secure-desktop control, High APP-view input and
desktop-view TSF remain unavailable. Ordinary-desktop OLE cancellation has native
acceptance; that evidence does not cover High OLE or APP-scope OLE.

The same operations are available through JSONL:

```json
{"id":1,"cmd":"list-displays"}
{"id":2,"cmd":"desktop","display_id":1}
{"id":3,"cmd":"focus"}
{"id":4,"cmd":"attach","window_id":42}
```

Use the IDs returned by this host. `Attached.view` and `attachment.target`
distinguish `Window` and `Desktop`; frame and mapping events carry a typed
`mapping` with either window geometry/surfaces or display bounds/revision/DPI.
Window and display IDs may have the same numeric value without representing
the same source. No HWND, HMONITOR or fake client rectangle is sent for a desktop.

The list groups native relationships by APP and parent, showing `Independent`,
`Owned`, and `Menu` roles plus disabled/foreground observations. Selecting an
owned/menu row selects its confirmed independent ancestor. New popups are
composited into the current video by the host without changing the attachment;
closing one reveals the underlying window. Another independent window in the
same APP remains selectable after the original root closes. Catalog pushes
(`WindowOpened`, `WindowChanged`, `WindowClosed`, `AppClosed`) remain visible in
the protocol log; `state` includes the full current catalog and presented header.
The status line distinguishes activation/reset in progress from ready or
paused input. A first click is held in a bounded pending gesture until the remote
activation and reset are acknowledged and an updated image mapping is ready.
If Windows rejects programmatic activation, a real pending button DOWN uses
`BeginClick`: the host validates and raises the selected window, hit-tests the
point, establishes a fresh epoch, and owns that exact DOWN. Its UP is delivered
after acknowledgment even while new video geometry is pending. Pure focus,
hover and wheel requests never manufacture a click. Keyboard input still waits
for the source to become foreground; an application can refuse mouse activation.
A five-second deadline, or a change of focus, attachment, or image layout,
cancels that gesture. Captured title bars and borders remain visible but
are excluded from APP-view pointer positioning. Releasing a button outside the
video still releases the corresponding owned remote button.
If an owned UP is blocked behind motion or another DOWN while activation is
still pending, the gesture is cancelled and owned input is released immediately.
An activation result carries its own fresh geometry; the click waits
for a new picture carrying that revision instead of reusing its pre-focus map.
For modal activation this is the actual activated window's revision, not the
root's. Every presented frame carries a top-to-bottom surface table. Input hits
the first window rectangle, then checks that window's enabled client area;
disabled windows and visible nonclient pixels block input to windows below them.
Opening, removing, moving, disabling or reordering a surface cancels an old
pending gesture. A confirmed host cleanup after family membership changes may
permit one fresh reset while the viewer remains focused and that family remains
foreground. The client first presents a mapping strictly newer than the host's
`resume_after_mapping` barrier, with an enabled foreground surface, then sends
that reset. Input still waits for its acknowledgement and a subsequent updated
picture. Old in-flight pictures and acknowledgements cannot reopen input;
repeated cleanup notifications can raise the barrier without extending its
five-second deadline. Pending cleanup, failed reset, local focus loss and
attachment changes never trigger a reset loop. Scripted sessions without native
viewer focus must explicitly use `focus` or `inputreset` after cleanup.

Wait for `connected`, the server `Welcome` event and a Windows session status
with `state="RemoteAllowed"` before requesting APP, view or input changes.
The client automatically queries the Windows session, APPs and configured
launchers after Welcome. Read-only catalogs and status remain available when
remote authority is unavailable.
Each command has a caller-assigned nonzero `id`; IDs must be unique while a
request remains outstanding. Server replies are correlated with that ID and
also include their internal `wire_id`.

| JSON command | Meaning |
| --- | --- |
| `{"id":1,"cmd":"list"}` | Enumerate host windows and authorized displays. The correlated reply contains windows; displays arrive separately. |
| `{"id":12,"cmd":"list-displays"}` | Enumerate authorized display lifetimes. |
| `{"id":14,"cmd":"desktop","display_id":1}` | Switch to one complete display without restarting the APP or Windows logon. |
| `{"id":2,"cmd":"attach","window_id":42}` | Attach one window; does not grant foreground/input. |
| `{"id":3,"cmd":"focus"}` | Activate the attached APP, or use the desktop's presented mapping; wait for reset and a fresh picture. |
| `{"id":4,"cmd":"inputreset"}` | Explicitly reset input and acquire the current epoch. |
| `{"id":15,"cmd":"release"}` | Release owned input and invalidate the epoch while retaining the attachment; wait for the actual server result and any asynchronous cleanup. |
| `{"id":13,"cmd":"begin-click","point":[60,100],"button":"left"}` | APP view only: send a real initial DOWN, including when programmatic foreground activation was denied; send the matching ordinary button UP afterward. |
| `{"id":5,"cmd":"resize","size":[803,451]}` | Request remote physical client size. |
| `{"id":25,"cmd":"viewport","size":[800,500],"dpi":144}` | Request the same physical viewport and scale as a mapped GUI. `viewport_applied` reports the actual size, APP and monitor DPI, display mode and mapping floor. `viewport_presented` confirms the first qualifying local picture. |
| `{"id":6,"cmd":"keyframe"}` | Request an IDR with recovery parameters. |
| `{"id":7,"cmd":"state"}` | Emit local queue/input/display state and request server state. |
| `{"id":8,"cmd":"view","size":[960,540]}` | Resize only the local viewer client. |
| `{"id":9,"cmd":"detach"}` | Release the attachment and forget automatic reconnect target. |
| `{"id":10,"cmd":"disconnect"}` | Close QUIC; host performs owned input cleanup. |
| `{"id":11,"cmd":"reconnect"}` | Reconnect after `disconnected`; reattach the previous ID only in the same host session. |
| `{"id":12,"cmd":"quit"}` | Close connection/window and terminate. In `--stdio` mode, EOF also terminates. |
| `{"id":40,"cmd":"launchers"}` | List configured launcher IDs and labels. |
| `{"id":41,"cmd":"apps"}` | List APP lifetimes, including APPs without a window yet. |
| `{"id":42,"cmd":"launch","launcher_id":"editor"}` | Launch a host-authorized entry; no executable path or command line is accepted. |
| `{"id":43,"cmd":"close-app","app_id":7}` | Request graceful close; wait for `AppExited` to confirm process exit. |
| `{"id":44,"cmd":"windows-session"}` | Query the bound Windows logon identity, authority generation and revision. |
| `{"id":45,"cmd":"return-local","expected_revision":3}` | Request local return using the observed revision; immediately stop local remote-input intent. |

`AppLaunched` returns a stable APP ID before its windows necessarily exist.
`WindowOpened` supplies selectable windows asynchronously. Disconnecting or
detaching preserves the APP. A managed APP can remain alive without windows;
`AppExited` confirms that its Job has no remaining processes. `AppClosed` applies
only to the historical `--window` / `--app-window` debug groups when their last
included window closes. `AppCloseRequested` confirms a normal
close request, not termination: an application may keep a save dialog open.
The local `state` output includes `apps`, `launchers`, `windows_session` and
`remote_allowed` alongside attachment and input state.

`release` sends the existing wire `InputCommand::Release` with the caller's
request ID; it does not detach, close the APP or report local completion before
the server replies. Its single correlated `InputResult` may report
Accepted/Complete or Rejected with CleanupPending/Pending; preserve that result
without relabeling it. For Pending, keep input disabled and observe the matching
`InputState` cleanup becoming Complete and the lease becoming Available; check
the final `Status` when confirming acceptance. The control and input streams
can deliver these facts in either order, including before the reply. Keep any
known text-generation cleanup obligation as well. Do not send another Release
or reset to manufacture completion. The attachment remains visible, and new
input requires a fresh `focus` / `inputreset` handshake and presentation barrier.
If disconnected, unattached or switching views, the command returns a local
command error instead of claiming a release succeeded.

The host's network `session_id`, Windows logon identity digest, local authority
generation, APP ID and input epoch have separate lifetimes. A reconnect confirms
Windows authority again before reattaching. `return-local` acknowledges only
request acceptance through `LocalReturnRequested`; `Returning` means native
return or cleanup is still pending. `WindowsSessionChanged` reports the final
state. Local takeover, locking or session disconnection cancels queued input,
focus recovery and automatic reattachment, clears the picture, and denies late
activation/reset replies. The connection can remain open for status queries.
There is no network resume command. Only a local host/broker grant can supply a
new generation, after which a new explicit focus or click is still required;
old keyboard, pointer and text operations are never replayed.

After a `focus` result with `Activation.outcome="Foreground"`, wait for the
automatic reset's accepted `InputResult` with
`state.keyboard.synchronized=true` before sending input. `resize`, foreground loss or
native input failure can invalidate that epoch; use `inputreset` or `focus` to
recover. A different server `session_id` emits `session_changed` and requires a
new `list`/`attach`. The client never attaches an old numeric ID to a new host
incarnation automatically.

If the first reset after `focus` is rejected with `InputRejected` or
`StaleGeometry` and cleanup is confirmed complete, the still-current focus intent
may retry once, including in `--stdio` mode without viewer focus. It first waits
for a newer actually presented mapping with the matching enabled foreground
surface, then sends a new-epoch reset and waits for its ACK and subsequent
mapping. Queued physical input is discarded, never replayed. Recovery keeps the
original five-second deadline; rejection of the retry, local focus loss, window
switching or disconnect ends it. State tests cover this rejection interleaving;
the final VM regression passed without triggering the recovery branch.

Raw scripted input uses the same `anyremote-input::Keyboard` sender as the
native viewer. For example, F24 with scan code `0x76`:

```json
{"id":20,"cmd":"key","message":256,"virtual_key":135,"lparam":7733249}
{"id":21,"cmd":"key","message":257,"virtual_key":135,"lparam":3228958721}
{"id":22,"cmd":"pointer","point":[60,60]}
{"id":23,"cmd":"button","point":[60,60],"button":"left","down":true}
{"id":24,"cmd":"button","point":[60,60],"button":"left","down":false}
{"id":25,"cmd":"wheel","point":[60,60],"delta":120,"horizontal":false}
```

`message`, `virtual_key`, and `lparam` are the original WM_KEY/WM_SYSKEY fields;
repeat count, extended scan code, previous-down and system-key metadata are
preserved. Pointer coordinates are physical pixels in the displayed image,
including its captured non-client region. The client sends the frame's
`mapping_id`; only the host maps it into a native target and validates geometry.
Scripted coordinates must fall inside the source client region. Native viewer
movement over the captured title bar or border is ignored before transmission,
so simply crossing those visible pixels does not invalidate the input epoch.
Remote text operations are available through explicit JSON commands; local IME
and candidate windows are not connected yet. After `focus` / `inputreset` confirms
synchronized input, use the following commands with a listed family window ID:

```json
{"id":30,"cmd":"text-open","window_id":42}
{"id":31,"cmd":"text-snapshot","generation":1}
{"id":32,"cmd":"text-apply","generation":1,"operation":{"kind":"begin","context":1,"composition":1}}
{"id":33,"cmd":"text-apply","generation":1,"operation":{"kind":"update","composition":1,"serial":1,"preedit":{"text":[20320,22909],"cursor":2,"attributes":[0,0]}}}
{"id":34,"cmd":"text-apply","generation":1,"operation":{"kind":"commit","composition":1,"serial":2,"text":[20320,22909]}}
{"id":35,"cmd":"text-close","generation":1}
```

Use the actual generation and native context epoch returned by the host; the
numbers above only illustrate the shape. Text positions count UTF-16 units, and
each update/commit/cancel serial must be consecutive. `cancel` replaces commit
with the same next serial and composition ID. A one-shot fallback insertion uses
`{"kind":"insert","context":1,"transaction":2,"text":[20320,22909]}`; its transaction
shares the composition ID domain. Never retry text after an unknown outcome.

Text requests receive a separate `TextResult`. Default logs remove preedit,
committed and surrounding text while retaining lengths and state. `TextContext`
provides native caret/geometry metadata; it does not claim a displayed video
mapping. Closing is allowed after local input invalidation for the exact service
generation. Window switching retains its latest target while normal text cleanup
is in progress, waits for both generation cleanup and the released control lease,
and stops on a cleanup failure or ten-second deadline.

Native focus loss invalidates sender intent and releases remote ownership.
Refocus blocks keys already held locally until their release and requires a
fresh acknowledged reset; it never converts an asynchronous key snapshot into
a remote press. Disconnect/reconnect keeps these physical-key blockers. A
script simulating a key must also send its release after a reset before using
that key again. Input rejection is visible in the server event; it is not
treated as successful injection.

Pixel verification is explicit:

```json
{"id":30,"cmd":"sample","points":[[60,60],[100,100]]}
{"id":31,"cmd":"sample-presented","points":[[60,60],[100,100]]}
```

`sample` reads the owned decoded BGRA image. `sample-presented` temporarily
starts WGC on this application's viewer, freezes the displayed image while the
sample is pending, maps the requested source pixel centers through the current
viewer scale and client inset, and returns actual compositor BGRA pixels. It
has a five-second capture deadline and can fail if Windows cannot capture the
viewer. This second oracle verifies visible presentation; an input ACK or
`frame.presented=true` (successful DXGI Present submission) alone does not.
Both commands accept 1–64 points and include the associated video header.
Decoded alpha is retained exactly for inspection. The debug HWND swapchain is
opaque; it does not implement a shaped or translucent product window.

Events use the `event` discriminator: `ready`, `connected`, `reply`, `server`,
`frame`, `state`, `sample`, `queue`, `focus`, `input_ignored`, `error`,
`disconnected`, `session_changed`, `input_resume`, `view`, and `quit`. `reply.message` and
`server.message` contain `anyremote-session::ServerEvent` with its native serde
representation. `sample.points` entries contain `point` and `[B,G,R,A]` in
`bgra`; presented samples additionally include `capture_point`, client origin,
client size, and capture timestamp.

Frame diagnostics include generation, sequence, mapping, surface routing, dimensions, timing,
compressed picture/raw alpha bytes and queue counters. They are emitted on the
first presented frame, IDRs, and each 60th presentation. `state` provides current
metadata on demand. There are no recurring diagnostic/presentation timers.

`ClientCore` is platform-neutral and owns connection/attachment identity,
request correlation, switching and protocol transitions. Its effects are applied
by the native adapter. `InputState` owns the keyboard sender, explicit activation
handshake and bounded pointer intent; host ownership is reported by protocol
results rather than duplicated in the UI. `VideoView` owns decoding, presentation,
the displayed image/mapping pair, recovery and pixel samples. These are private
application modules, keeping the reusable public crates independent of this UI.

The GUI thread owns the swapchain and Win32 pump. The embedded window uses STA
for native input methods. The standalone debug UI uses MTA for its capture
probes. In both modes a dedicated MTA worker decodes
one frame at a time and wakes the GUI with a same-device owned GPU image. Clearing
the mapping cancels in-flight decoding and discards completions from the old
attachment. A separate Tokio worker owns QUIC. Commands and events each have
128 queue slots, requests and
keyboard intent are capped at 256, and encoded video has three slots. Video
overflow discards its prediction chain and requests IDR; it never resumes a P
picture after dropping its reference. Input queue failure retires the
connection for host cleanup. A ten-second request deadline detects missing
ACKs; writes have a five-second deadline. These are recovery deadlines, not
batching delays. QUIC has its own bounded authenticated stream framing.

```powershell
cargo test -p anyremote-debug-client
cargo clippy -p anyremote-debug-client --all-targets -- -D warnings -D clippy::undocumented_unsafe_blocks
```

Tests cover command/raw metadata validation, physical pixel-center mapping,
client-region clipping, protocol/state transitions and prediction-chain recovery
after bounded-queue overflow. The root debug-session script uses `--stdio` in the dedicated VM,
checks protocol input and compositor pixels, and posts PID-guarded mouse messages
to the owned video child to exercise its WndProc, focus, activation, and release
paths. Those posted-message checks do not claim system `SendInput` coverage;
actual visible-window clicking is a separate acceptance step. Ordinary tests do
not inject input on the host.
