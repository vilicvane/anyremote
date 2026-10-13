# AnyRemote protocol debug client

This private Windows application exercises the session protocol and native
viewer. It is separate from the product launcher and `apps/desktop`.
Commands arrive as JSON lines on standard input; events are JSON lines on
standard output. Standard error is reserved for process diagnostics. No media
payload, certificate private key or per-frame pixel dump is logged.

```powershell
cargo build -p anyremote-debug-client
target/debug/anyremote-debug-client identities --directory artifacts/new-debug-identity
target/debug/anyremote-debug-client --connect 127.0.0.1:44330 --identity artifacts/new-debug-identity/client.json
```

Identity generation creates a new directory containing mutually authenticated
server/client identities. Give the host `server.json` and the client
`client.json`. Existing identity directories are not overwritten. There is no
certificate verification bypass. Use `--software` to explicitly select WARP
and software decoding; the default requests D3D11 decoding and never falls
back silently. D3D11 surfaces do not themselves prove hardware codec execution.

`--no-activate` keeps the visible native viewer from taking foreground focus.
It is intended for automated tests where host and client share the experiment
VM's desktop. The viewer still presents real pixels. The ordinary viewer accepts
keyboard, pointer buttons and wheel messages, preserves raw key metadata, and
stretches its image to the current client size. Resizing the local viewer does
not resize the remote window.

Wait for `connected` and the server `Welcome` event before sending requests.
Each command has a caller-assigned nonzero `id`; IDs must be unique while a
request remains outstanding. Server replies are correlated with that ID and
also include their internal `wire_id`.

| JSON command | Meaning |
| --- | --- |
| `{"id":1,"cmd":"list"}` | Enumerate host windows and stable window IDs. |
| `{"id":2,"cmd":"attach","window_id":42}` | Attach one window; does not grant foreground/input. |
| `{"id":3,"cmd":"focus"}` | Activate the attached host window; on success send a fresh keyboard reset. |
| `{"id":4,"cmd":"inputreset"}` | Explicitly reset input and acquire the current epoch. |
| `{"id":5,"cmd":"resize","size":[803,451]}` | Request remote physical client size. |
| `{"id":6,"cmd":"keyframe"}` | Request an IDR with recovery parameters. |
| `{"id":7,"cmd":"state"}` | Emit local queue/input/display state and request server state. |
| `{"id":8,"cmd":"view","size":[960,540]}` | Resize only the local viewer client. |
| `{"id":9,"cmd":"detach"}` | Release the attachment and forget automatic reconnect target. |
| `{"id":10,"cmd":"disconnect"}` | Close QUIC; host performs owned input cleanup. |
| `{"id":11,"cmd":"reconnect"}` | Reconnect after `disconnected`; reattach the previous ID only in the same host session. |
| `{"id":12,"cmd":"quit"}` | Close connection/window and terminate. EOF also terminates. |

After `focus`, wait for the automatic reset's `InputAck` with
`state.synchronized=true` before sending input. `resize`, foreground loss or
native input failure can invalidate that epoch; use `inputreset` or `focus` to
recover. A different server `session_id` emits `session_changed` and requires a
new `list`/`attach`. The client never attaches an old numeric ID to a new host
incarnation automatically.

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
An outside-client point can therefore be rejected even when inside the image.
IME/text composition is not part of this debug protocol yet.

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
`disconnected`, `session_changed`, `view`, and `quit`. `reply.message` and
`server.message` contain `anyremote-session::ServerEvent` with its native serde
representation. `sample.points` entries contain `point` and `[B,G,R,A]` in
`bgra`; presented samples additionally include `capture_point`, client origin,
client size, and capture timestamp.

Frame diagnostics include generation, sequence, mapping, dimensions, timing,
compressed picture/raw alpha bytes and queue counters. They are emitted on the
first presented frame, IDRs, and each 60th presentation. `state` provides current
metadata on demand. There are no recurring diagnostic/presentation timers.

The native thread owns the decoder, swapchain and Win32 pump; a separate Tokio
worker owns QUIC. Commands and events each have 128 queue slots, requests and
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
and prediction-chain recovery after bounded-queue overflow. Full native input
and presentation acceptance is performed in the dedicated experiment VM through
the root debug-session scripts; ordinary tests do not inject input on the host.
