# macOS Remote API experiments

These independent native probes investigate a Mac as the remote host for clients
on any platform. They are not the product backend and do not depend on the old
Windows research repository. The AppKit fixture and ScreenCaptureKit probe use
Swift to exercise the macOS SDK directly; reusable product implementations remain
separate Rust work.

New native device tests share [AnyRemote Test Lab](test-lab/README.md). Its first
two modes cover [Safari and TextEdit menu enumeration and invocation](../../docs/mac-remote-menu-prestudy.md).

Build with macOS Command Line Tools:

```sh
bash experiments/mac-remote/fixture/build.sh /path/to/lab/build
bash experiments/mac-remote/probe/build.sh /path/to/lab/build
```

The current probe build targets Apple Silicon and macOS 14+. This is a deployment
target, not an OS compatibility test result. Both apps are ad hoc signed. Rebuilding
the probe can invalidate macOS privacy grants even while System Settings displays
the old entry as enabled. Check each newly launched process; stable signed upgrades
need separate validation. Do not modify TCC databases or disable system protections.

Start the permission UI through Launch Services:

```sh
open -n '/path/to/lab/build/AnyRemote Mac Probe.app' --args \
  --mode permissions --output-dir /path/to/lab/results/permissions
```

Request Screen Capture and Accessibility in that window, then allow this precise
app in System Settings. These actions require the device user's approval. The
probe checks screen capture, Accessibility and post-event access separately.

Start the [fixture](fixture/README.md), which logs its PID and window numbers:

```sh
open -n /path/to/lab/build/MacFixture.app --args \
  --output-dir /path/to/lab/results/fixture --self-test-duration 1800
```

The fixture logs only its own windows and input. The probe rejects a target PID
whose live bundle identifier is not `dev.anyremote.research.MacFixture`. Capture
requires an explicit fixture window ID. AX actions require an exact, unique
fixture window title. Neither probe installs a service or switches user sessions.

After obtaining the actual fixture PID and Canvas window ID from `fixture_ready`
and `window_created`, run the bounded matrix:

```sh
bash experiments/mac-remote/run-matrix.sh /path/to/lab/build \
  /path/to/lab/results/matrix-01 FIXTURE_PID CANVAS_WINDOW_ID
```

It measures visible/covered capture, explicit AX minimize/restore, a Unicode
PID-directed input event, and existing capture streams through minimize/restore and
hide/show. Its fixed waits define measurement phases. The exit trap restores only
the fixture's state. Match probe timestamps to fixture acknowledgements; posting
a distributed notification or CGEvent is not proof of delivery.

For minimize/hide transitions, the matrix waits at most 20 seconds for the first
complete capture frame before starting the three-second baseline and changed-state
phases. The probe's total 11-second measurement interval starts when `startCapture`
returns, not when this readiness check finishes: waiting for the first frame and
launching the command probes consume that interval. The matrix requires a complete
frame at least one second after the restore/show command was posted; otherwise it
reports the run as inconclusive. `phase-timing.json` records the observed timestamps.
This check establishes timing only. Confirm `window_minimized`/`window_restored`
and `application_hidden`/`application_unhidden` in the fixture log before assigning
frames to states. A capture summary spanning all phases cannot by itself prove
that frames continued while the window was minimized or the app was hidden.

Individual probe modes: `status`, `permissions`, `inventory`, `capture`,
`fixture-command`, `input`, `ax`. Pass them with `open -n -W ... --args` to preserve
app identity. `capture` accepts `--duration` (1–60 seconds), `--window-id`, and
optional `--save-frame yes`. A 75-second end deadline bounds stuck capture calls.
`ax` supports `inspect`, `raise`, `minimize`, `restore`; its messaging timeout is
two seconds. `input` accepts at most 64 UTF-16 units and defaults to one down/up
pair posted to the fixture PID, with inherited event flags and immediate exit.

Input experiment parameters can be varied independently with the same signed build:

| Option | Default | Experiment |
| --- | --- | --- |
| `--input-exit-delay-ms 0...1000` | `0` | Keep the sender's main run loop alive after posting; a nonzero delay schedules exit asynchronously. |
| `--input-path pid\|session` | `pid` | Compare PID posting with `cgSessionEventTap`; session posting is rejected unless the fixture is the frontmost application immediately before posting. |
| `--input-clear-flags yes\|no` | `no` | Clear modifier flags on both down/up events when set to `yes`. |
| `--input-chunking whole\|grapheme` | `whole` | Send one down/up pair per Swift `Character` instead of one pair containing the whole string. |

The `input_posted` record includes these options, the observed frontmost PID,
chunk count, and event count. These parameters test possible delivery differences;
they do not establish a fix. Exit delay is not a delivery acknowledgement, and
neither the session foreground check nor posting pins focus for later delivery.
Confirm the fixture's `input_event`, `insert_text`, and `text_changed` records for
each trial. Compare the default with a 250 ms exit delay before changing another
variable; use `open -g -n -W` for headless probes so launching them does not take
focus from the fixture.

The matrix explicitly uses `--input-exit-delay-ms 250` for its Unicode trial.
This is a bounded observation window that keeps the short-lived research sender
alive after posting. It does not delay input posting, prescribe a product input
delay, or confirm delivery. The probe default remains zero for controlled lifetime
comparisons; assess each trial using the fixture's received events.

Logs are JSONL inside the specified output directory. A second launch in the same
directory chooses a unique filename instead of overwriting the first log. Use a
new directory for each concurrent or repeated case. The matrix checks the final
probe exit event because `open` alone does not propagate application failures.

Interpretation limits:

- `completeFrames` counts SCK complete buffers, not encoded/network-delivered frames.
- Every complete buffer is logged as `frame`; other SCK statuses are logged as
  `frame_status`, each with uptime. `capture_start` records configured pixel size.
- Pixel hashes sample a regular grid; a changed hash proves changed sampled pixels.
  An unchanged hash does not prove every pixel is identical.
- PTS and callback times are recorded separately. Optional PNG generation runs on
  the capture callback queue and must be disabled for performance measurements.
- Unicode input is not raw keyboard synchronization or IME composition. Verify
  fixture `insert_text` and `text_changed` events before claiming text delivery.
- The matrix does not test lock, logout, another user session, sleep, closed lid,
  virtual displays, IMK, audio, codecs, QUIC or full remote desktop integration.

Capability sources and research priorities: [macOS capability study](../../docs/mac-remote-capabilities.md).

Separate second-stage tools preserve the authorized capture/input probe binary:

- [Session observer](session/README.md): public session/display observations and
  one explicitly requested private switch to the login window.
- [Virtual display](virtual-display/README.md): one bounded private display,
  runtime ABI checks, and cleanup verification.
- [Fixture move sender](fixture-command/README.md): explicit relocation of the
  fixture's own Canvas to a non-main display, with fixture-owned restoration.

Device results: [capture and input](../../docs/mac-remote-prestudy.md),
[lock, sleep, and session return](../../docs/mac-remote-session-prestudy.md), and
[virtual display lifecycle](../../docs/mac-remote-virtual-display-prestudy.md).
Those first- and second-stage tools do not implement product control arbitration,
adaptive capture geometry, or a remote client transport.

Third-stage experiments add a separate [native bridge](bridge/README.md) and
[Rust QUIC link / Windows viewer](link/README.md). They test changing capture
geometry, explicit control leases, and real TextEdit/Safari interaction without
changing the previously authorized probe. See the [device evidence and remaining
boundaries](../../docs/mac-remote-interaction-prestudy.md); this remains an isolated
research client, not formal macOS product support.

Fourth-stage experiments add an [InputMethodKit proxy](ime-proxy/README.md),
[TIS source helper](ime-source/README.md), and the viewer's local Windows IME path.
They test native marked text through QUIC with TextEdit and Safari. See the
[IME evidence and candidate-anchor limitations](../../docs/mac-remote-ime-prestudy.md).

The separate H.264/D3D11 performance experiment, offline codec checks and latency
boundaries are documented in [video research](../../docs/mac-remote-video-prestudy.md).
It preserves the existing JPEG/IME acceptance window and uses a separate Mac bundle.
