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
black/white content, and received input updates a small visual receipt; neither
source uses a periodic animation timer. Never run the fixture on a normal user
desktop by bypassing that machine check.

The runtime owns one MTA thread, a Windows message pump and one shared D3D11
device. Network tasks run on Tokio and communicate through a bounded command
queue. The native thread waits on window changes and message wakeups; it has no
polling timer. Control/input replies and media use separate QUIC streams. While
a media send is in flight, capture retains the newest owned raw image. The host
does not drop already encoded predictive frames to catch up. A timed-out frame
requires an IDR before continuing. Capture/codec failures retire the attachment
and remain observable in the event stream.

Video includes an opaque mapping ID and physical capture origin derived from
DWM frame bounds, alongside the actual control snapshot. Pointer coordinates
are image pixels, translated to client pixels only by the host. Recent mappings
are bounded to 64; stale or unknown mappings cannot create a native input target.
When position/focus changes without a new capture, the host can re-present an
owned image only while its layout still matches. Presentation time advances,
while `capture_timestamp_100ns` retains the original pixel acquisition time.

Keyboard reset establishes the input epoch and control lease. Activate requests
must satisfy Windows foreground policy. Pointer/key operations use the formal
controller's current desktop, target, epoch and geometry checks. Focus loss,
resize, input release, detach and disconnect release owned input and invalidate
its epoch. Failed cleanup keeps the lease in `Releasing` and blocks replacement;
a later attach retries the native pending cleanup before claiming a target.
Secure desktops and elevated-target input are not implemented by this host.

Stdout is JSONL. Its `ready` event includes PID, bound address, session ID and
authorized window IDs/HWNDs. Diagnostic events, including fixture input, go to
stderr. Write `quit` on stdin or press Ctrl+C for explicit cleanup and shutdown.
The `activation_attempt` diagnostic includes request time, calling/target thread
IDs, the native return value and immediate foreground HWNDs for activation issues.
Window enumeration, metadata, presentation and native-input verification are
provided by the separate debug client and acceptance scripts.
