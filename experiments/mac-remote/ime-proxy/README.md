# InputMethodKit remote composition lab

This isolated macOS input method accepts native composition operations from the
paired [QUIC host](../link/README.md). It is not a product backend or a general
keyboard hook. Device results and limitations are in the
[IME research report](../../../docs/mac-remote-ime-prestudy.md).

Build with macOS Command Line Tools:

```sh
bash experiments/mac-remote/ime-proxy/build.sh /private/path/build
```

The bundle is ad hoc signed, Apple Silicon, deployment target macOS 14. Install
the built `AnyRemote Input Lab.app` in `~/Library/Input Methods/`, register it with
the [TIS helper](../ime-source/README.md), and add it in System Settings → Keyboard
→ Text Input → Edit → +. Select **AnyRemote Input Lab**. Save and later restore the
original input source. A source selection is not proof of an active text client;
verify the `ime_activated` log and `ime_status` against the intended application.
Do not replace a running input method binary: finish composition, select the
original source, stop the known lab process, then replace and restart it.

The socket is `~/Library/Application Support/AnyRemoteIME/lab.sock` (0600, private
0700 parent, same-UID single peer). An existing endpoint is never blindly removed.
The host is the network authentication/lease boundary. Do not expose this socket
through an unauthenticated proxy. Each native request is limited to 64 KiB;
composition text is limited to 4096 UTF-16 units, outgoing messages to 64 records
and 256 KiB. State and IMK calls run on the AppKit main queue.

Public lab operations are `ime_status`, `ime_begin`, `ime_update`, `ime_commit`,
and `ime_cancel`. Mutations require the host epoch, bound target PID, current
context generation, composition ID, and (after Begin) sequence. Update additionally
takes `text`, `selection_start`, and `selection_length` in UTF-16 units; a surrogate
pair cannot be split. A known collapsed selection is required at Begin. The host's
internal `ime_cancel_all` is not accepted from a remote client.

The proxy only permits TextEdit, Safari, and the dedicated MacFixture. It checks
that the graphic session and target text client are active. It reads only the
marked text it owns to verify cleanup. Each operation retains its controller,
client, context generation and composition identity, rechecks them after each
client IPC, and rejects a marked range that moved from the original insertion
point. Clearing state is conditional on still owning the same composition.
Reentrant cancellation is bounded; uncertain writes or cleanup failures retain
`cleanup_pending` and block further mutation.

Build08 explicitly registers KeyDown and left/right/other MouseDown with IMK.
`handleEvent` attempts strict cancellation before returning `NO`, so ordinary
local input can continue. The default KeyDown-only mask let IMK end marking
before its `commitComposition:` callback on an outside click; build06/07 Safari
tests then retained the text and correctly refused to delete an unowned range.
Context loss and transport EOF request cancellation, without the proxy confirming
unselected text. If the application already ended marking, matching old text is
insufficient permission to delete it. Events aimed at another view, window or
application are not guaranteed to reach this controller. This is not a global
mouse interceptor or a guarantee that every focus change cancels composition.

`candidate_anchor_rect` uses Quartz global points. Its kind is `composition_start`
when marked text exists, otherwise `insertion_point`. It is not a precise
composition-end caret. `NSAttributedString` is required to preserve the requested
selection; the ordinary-string path selected the entire marked range in the lab.

Metadata logs contain operation IDs, lengths, ranges, lifecycle and cleanup
outcomes, not a document dump. `ime_commit` returning success means the IMK call
completed; application content/browser events provide separate delivery evidence.
There is no automatic retry of a possibly committed operation.

Device evidence is under `artifacts/mac-remote-20261013/phase4/`:

- Build06: `textedit-ready06` and `textedit-commit06` verify native update,
  cancellation and commit; `safari-cancel06`, `safari-release06` and
  `safari-pointer06` verify cancellation and host barriers. Wrong sequence,
  context generation, UTF-16 surrogate selection and native epoch are rejected
  in `safari-sequence06`, `safari-stale06`, `safari-surrogate06` and
  `safari-epoch06`. `safari-crash06` followed by `safari-recover06`
  verifies timeout cleanup after the CLI was killed. `textedit-cancel06` was a
  stale-generation rejection, not the successful cancellation run.
- Build08: `safari-focus08b` verifies one local left-click via VNC. Native PID
  12319 logged `local_key_or_mouse`, `cleanup_ok=true` at uptime 22195.245;
  reply id 7 had no composition and no cleanup pending. The textarea returned to
  its 26-unit UTF-16 baseline, including the two `nihao` strings retained by the
  earlier failed `safari-focus06/07` tests. Only this run's new marked text was
  cancelled. `safari-focus08` tested release without a timely local click and
  does not establish mouse cancellation. `safari-cancel08` and
  `safari-commit08` also passed against the same build.

Right/middle clicks, other applications or windows, sleep and focus changes
during an in-flight mutation are not covered by that successful click case.
Windows native candidate UI and user-driven mixed-language/focus acceptance
remain pending; CLI/AX tests do not establish that GUI acceptance.
