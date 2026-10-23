# anyremote-session

Internal (`publish = false`) session protocol and mutually authenticated QUIC
transport for the Windows host and independent debug client. It has no native
Windows dependency, desktop UI dependency, or dependency on `research/`.

## Ownership and recovery

`SessionState` lives for the host process. Disconnect retires the authenticated
connection and all its attachments, while the host retains the application and
stable window identity. Reconnecting produces new connection and attachment IDs.
One connection may attach several windows. IDs are nonzero and never reused
within the session; a host restart must use a fresh session identity.

`WindowInfo` identifies the host-admitted APP lifetime, native window role
(`Independent`, `Owned`, or `Menu`), and confirmed parent window when available.
These are host policy/lifetime identities; the protocol does not equate a PID
with an APP or claim every owned window is modal. `WindowOpened`, `WindowChanged`
and `WindowClosed` update the catalog. `AppClosed` means that APP has no remaining
admitted windows and does not close the transport or other APPs. An attachment
names its APP and independent root; closing a root does not imply closing its
other independent windows.

`LauncherInfo` exposes only a configured ID and label. `LaunchApp` accepts that
ID, never a peer-selected executable or command line. `AppLaunched` supplies the
stable APP ID while window discovery proceeds asynchronously. `AppInfo` remains
present through zero-window intervals; `AppExited` is the process-lifetime end.
`CloseApp` / `AppCloseRequested` request graceful close without authorizing force
termination. APP and launcher snapshots each contain at most 64 entries.

`WindowsSessionInfo` describes the single logon session bound to the host,
independently of its network incarnation. Its opaque identity is a SHA-256 digest
of the native session identity; user SID and logon details stay local. A nonzero
generation belongs to the local authorizer, and revision orders observations.
`RemoteAllowed` requires complete cleanup. `ReturnLocal` compares the observed
revision, closes remote authority, and replies `LocalReturnRequested` when the
request is accepted. This is not proof of native console/lock restoration:
`Returning` continues until the host confirms the final state through
`WindowsSessionChanged`. APPs survive while attachments and input are retired.
No network Resume operation exists. Local takeover is sticky for that grant;
only the local host or protected broker may authorize a new generation.

Views and input ownership are separate. `claim_control` allows one attachment at
a time. Switching, detaching, or disconnecting moves the lease to `Releasing`.
Only the native host calls `confirm_released`, after input cleanup succeeds.
Cleanup failure keeps the lease unavailable, including after its view disappears.
The state model does not duplicate keyboard epochs, held keys, or held buttons:
those remain in the native input controller. A new controller establishes its
epoch through an acknowledged keyboard reset or an explicit `BeginClick`.
`BeginClick` consumes that reset sequence/epoch together with the user's actual
button DOWN. It checks the presented mapping and native hit target before
injecting and owns the matching release. Its acknowledgement does not promise
that the application accepted activation; the application may reject or consume
the click through normal Windows mouse-activation behavior. Send its UP as an
ordinary `Button` in the same epoch, even if the target did not become foreground.
Never follow a successful `BeginClick` with another reset for that click.

Request IDs correlate responses; they do not make native operations idempotent.
The host serializes operations through its native actor. Control and input have
independent ordering, so input always carries the attachment, epoch, and (for
pointer input) a server-created mapping ID. Input for an old view cannot follow a
control switch. `Activation` carries its own resulting `WindowInfo` snapshot and
`Foreground` or `NotForeground` outcome. Normally clients wait for that result
and reset acknowledgement before input. Only an explicit `NotForeground` outcome may select
the real-click bootstrap for a pending user DOWN; platform, identity and geometry
errors must not trigger this fallback. Ordinary key and pointer operations still
require the native foreground checks.
The activation snapshot may name an owned/modal window instead of the attached
root. Its own window ID and input revision form the presentation barrier.

Wire requests use nonzero `RequestId` values; zero is never an unsolicited-reply
sentinel. `InputResult` terminates one input request with accepted/rejected outcome
and the available post-operation keyboard/button snapshot. `InputState` reports
unsolicited native state changes and does not acknowledge a keyboard sequence.
After completed cleanup, its optional `resume_after_mapping` records the highest
mapping already published by the host (`Some(0)` when none was published). A
client may automatically reset only after presenting a strictly newer mapping;
the host must publish a recoverable fresh image when observation is stable again.
`None` grants no automatic-resume permission. Repeated cleanup notifications may
raise this barrier, and a pending cleanup cannot carry it.
`CleanupResult` distinguishes confirmed release from pending native cleanup;
absence of a cleanup result means the operation did not perform cleanup.
`Detached` confirms logical view retirement and reports its cleanup result in the
same reply. `AttachmentRetired` reports unsolicited retirement. A pending cleanup
must not be treated as permission to acquire a replacement input lease.
`Error` terminates a request; `Fault` reports an asynchronous failure.

`Geometry` carries physical screen rectangles and capture origin. Pointer points
are physical image pixels. Only the host resolves a saved mapping into its native
window snapshot; received geometry never creates a native window token. Resize
requests specify physical client area. Remote text operations share the input
channel as described below; client-local IME integration remains separate.

`VideoHeader.surfaces` and `Mapping.surfaces` describe one composed family in
top-to-bottom order, bounded to 16 surfaces. Each surface retains its native
window/client geometry, enabled/foreground observations and capture timestamp.
All capture origins equal the composed canvas origin. The root is present even
when disabled by a modal window. A client tests the first surface containing
the point in its **window** rectangle, then requires that surface's enabled
client area; disabled and nonclient areas cannot fall through to lower windows.
Surface metadata belongs to those exact pixels, independently of catalog event
delivery. The host alone validates the saved native snapshots before injecting.

## Transport and credentials

`generate_identity_pair(directory)` creates `server.json` and `client.json` with
distinct private keys and server/client certificate usage. Both trust the same
CA; its signing key is discarded. Existing credentials are never overwritten.
Unix files are mode 0600; Windows files inherit the chosen directory's ACL.
Use a private directory and transfer only the client credential through a trusted
path. TLS verifies the authority, usage, and server name. There is no skip-verify
mode, password, or additional bearer token. `Identity::fingerprint()` and
`Link::peer_id` expose only the SHA-256 certificate fingerprint.

`Server::bind(address, &identity)` / `Server::accept()` and
`connect(address, &identity)` produce a `Link`. Create its media sender/receiver
before moving `control` and `input` stream halves into reader/writer tasks.
Control replies and notifications use `control`; input replies and input state
notifications use `input`. The host assigns the response channel explicitly from
the operation, independently of its error code. `read_message` and `write_message`
frame JSON with a checked 128 KiB
length. Call the request's `validate()` before native dispatch and a received
event's `validate()` before applying its state. Event validation checks the
activation outcome/snapshot and input outcome/cleanup contracts.
Idle reads may wait indefinitely; once the first framing byte arrives, the rest
has a ten-second deadline (`read_message_with_timeout` allows a different value).

Keep each control/input reader alive until connection shutdown. Cancelling and
restarting a read or write can abandon a partial JSON frame and is unsupported;
retire that channel/connection instead. No per-window connection is created.

Each video frame gets its own unidirectional stream, so cancellation resets only
that frame. `MediaSender::send(frame, deadline)` permits one outstanding frame per
link and waits for transport acknowledgement. This is not decoder/presentation
acknowledgement. There are at most two incoming media streams, an 8 MiB per-stream
receive window and a 16 MiB connection receive/send budget. `recv()` allows idle
waiting but gives a started frame ten seconds; `recv_with_timeout` makes that
recovery deadline explicit. Lengths are bounded before allocation and a single
byte EOF check rejects trailing data. Dropping either operation resets/stops its
stream. Control, input and video still share QUIC congestion control.

Applications must bound their raw/encoded/decoded queues. After sending fails,
discard dependent P pictures and request a fresh IDR. A receiver detecting a gap,
decode error or local queue loss must wait for IDR and request a keyframe. Every
IDR includes SPS/PPS. A new encoder generation also requires an IDR. Lossless
alpha is an optional raw plane in memory; media framing chooses raw or LZ4 on
the wire, verifies its exact dimensions, and never substitutes opaque pixels for
corrupt alpha.

## Remote text

Text operations use the existing input stream and the current synchronized input
epoch/control lease. `TextCommand::Open` names a server-authorized family window;
the host returns a fresh generation for Snapshot, Apply and Close. Native context
epochs and composition/transaction IDs remain distinct from that generation and
the keyboard epoch. Remote Apply does not accept the host-only Abort operation.
Each request completes through `TextResult`, never a keyboard sequence ACK. Native
work runs asynchronously, so text edit locks cannot block key/button UP or Detach.

`TextContext` contains native physical caret coordinates and `TextGeometry` without
a capture origin. Only a later match with an actual surface mapping can place a
client candidate window. A result's context is post-operation state; it must not
be used as a presentation binding. `diagnostic()` removes document contents from
normal command/event logs; wire values retain validated UTF-16 for native editing.

Detach retires the view before asynchronous text cancellation finishes.
`TextCleanupInProgress` permits waiting for matching `TextState::Complete` and an
available control lease; `CleanupPending` denotes failure and must not trigger an
automatic replacement. These notifications can arrive before the Detach reply
because control and input use separate QUIC streams. Failed or unknown text
outcomes retain cleanup ownership and never authorize replaying committed text.

## Checks

```console
cargo test -p anyremote-session
cargo clippy -p anyremote-session --all-targets -- -D warnings
```

Tests use temporary credentials and loopback UDP. They cover both directions of
TLS rejection, independent channels, bounded/fragmented framing, blocked media
deadline and reset, truncated/trailing media, lossless alpha, raw keyboard fields,
stale attachments, explicit-click reset identity, and cleanup-gated takeover. Native host/client acceptance is
provided separately by `apps/windows-host` and `apps/debug-client`.
