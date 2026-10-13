# NativeBridge input session notes

`InputSession` is a main-thread component used by the GUI bridge. Its callbacks,
`bind`, `claim`, `release`, `handle`, `snapshot`, and `axSnapshot` must run on that
thread. The async `activate` method is MainActor-isolated. The transport owns
disconnect/shutdown handling and calls `release`.
This component creates no network endpoint, polling loop, or independent timer.

Instantiate it during `applicationWillFinishLaunching` when possible. Apple may
deliver a session-resign notification between will-finish and did-finish when an
app starts in an inactive session. Workspace observers use
`NSWorkspace.shared.notificationCenter`, not the default notification center.

## Target and ownership

`bind(pid:windowID:)` accepts only live `com.apple.TextEdit`, `com.apple.Safari`, or
`dev.anyremote.research.MacFixture`. An explicit window ID must appear in the
calling session's CG window metadata and belong to that PID. The retained running
application, bundle ID, termination state, and launch date are checked again for
commands. A PID alone is not treated as a durable identity.

Each `claim(route:)` allocates a new nonzero UInt64 epoch and a private CGEvent source.
The explicit route is `pid` or `session`. The native method and a wire `claim`
without `input_route` default to `pid`; the experimental GUI defaults to
`session` and explicitly sends its selected `input_route` when the user claims.
Changing the GUI route releases control and requires another explicit claim.
Existing held inputs are
released on their original route before the new route can be selected; pending
cleanup prevents the change. There is no automatic route fallback.
Claim does not activate an app or require it to be on-console. This leaves an
explicit `pid` off-console experiment possible; it does not establish off-console
input delivery. Normal `session` input still requires the active console.
Every input command, including `activate`, requires the current epoch and granted
post-event permission. `activate` is a separate explicit operation using
`NSWorkspace.openApplication` with `activates = true`,
`createsNewApplicationInstance = false`, `addsToRecentItems = false`, and
`promptsUserIfNeeded = false`. It checks the live target and epoch before awaiting,
then checks permission, epoch, PID and launch date again at completion. It does not
select or raise a particular AX window or promise which text responder receives a
later key. The system request cannot be cancelled: a local revocation during the
await rejects the result but cannot undo activation already requested. If the
target exits after the first check, the open call can still launch a replacement;
the completion check detects the different instance, rather than guaranteeing
that no replacement process could have started.

The `pid` route uses `CGEvent.postToPid`. Window ID binding and mapping are not
window-directed event delivery: the app still chooses its responder/window.
The outer capture/geometry component checks each pointer mapping against the
current selected window geometry. Neither layer currently performs AX hit-testing
to prove which UI element is under the point. Initial TextEdit/Safari trials must
explicitly activate the app and click the intended control, then observe the result.

The explicitly claimed `session` route uses `CGEvent.post(tap: .cgSessionEventTap)`. Normal
input requires the active logged-in console and the bound PID to be frontmost.
Pointer/scroll positions must also lie inside the first non-desktop, visible,
nonzero-alpha window whose bounds contain the point, in CG window stacking order,
and that window must belong to the target PID. This conservative metadata check
is not an exact hit-test: click-through overlays or transparent parts of window
bounds can cause rejection. Checks and event delivery are not atomic; the route
uses the shared session, can move the Mac's global pointer, and can affect the
device owner's current input state. The current operating model is exclusive
foreground app control, without a system-enforced local-input lock or a separate
input session. Physical input from the owner can still interfere. Capture mode
does not select the input route: `window`/`app` capture can accompany global
session input, and `desktop` capture does not remove the target guards.
Owned mouse UP and explicit release bypass frontmost/point checks so a focus or
geometry change cannot itself prevent cleanup. Ordinary key UP still passes the
session foreground gate; explicit release can clear owned keys after focus loss.
Activation remains an explicit
operation and can precede the foreground requirement for subsequent input.

`snapshot()` reports `owned`, nullable `epoch`, target identity, held keys/buttons,
private modifier flags, frontmost PID, permissions, and public console/login hints.
Only this bridge's owned modifiers contribute to posted event flags. A normal app
focus change does not revoke ownership.

## Command semantics

| Operation | Fields and behavior |
| --- | --- |
| `key` | `keycodeMac: 0...127`, Boolean `down`, optional Boolean `repeat`, and `epoch`. `repeat: true` is accepted only for down on an already held non-modifier key and sets CGEvent autorepeat to one without adding another held record. Ordinary duplicate down, unmatched up and modifier repeat fail. UP permits omitted `repeat` or `false`, but rejects `true`. Command, Option, Control, Shift and Fn use owned modifier state and `flagsChanged`. Caps Lock (57) is rejected because latch synchronization is not implemented. |
| `text` | Nonempty `text` of at most 64 UTF-16 units plus `epoch`; requires all owned keys/buttons released. Creates one virtual-key-0 down/up pair with explicit Unicode and empty flags. Both events carry the string, matching the earlier probe source; insertion count and editing behavior are target-specific acceptance results, not a posting API guarantee. |
| `pointer` | `action: move/down/up`, `button: 0/1/2`, `epoch`; the outer bridge supplies a finite Quartz global point. Down/up pairs share a mouse event number. Move becomes a dragged event when the named button is held. Duplicate down/unmatched up fail. An owned up may omit the point and uses the last posted pointer position so a stale mapping cannot prevent release. Click count is one; double-click, raw relative motion, pressure devices and gestures are not implemented. |
| `scroll` | Finite pixel `dx/dy` within ±32767, plus `epoch`. Uses two axes, pixel units and continuous scrolling; the fractional component is represented in CGEvent's 16.16 fields, with rounded integer point deltas. Needs a mapped point or previous pointer point. After bounds/route checks, posts an independent mouse-move event at that point immediately before the scroll on the same route, and updates the last pointer point. It adds no sleep and does not warp the system pointer. Gesture/momentum phases and natural-scroll preference conversion are not implemented. |
| `activate` | Requires the current `epoch` and post-event permission, then asynchronously requests activation of the bound app and verifies the same instance/epoch on completion. It does not silently claim control. |

Input event success results mean `posted`, with `deliveryAck: false`; activation
separately reports the system open-call completion and observed frontmost PID.
Neither is a target-UI acknowledgement. The void CGEvent
posting API supplies no target-delivery acknowledgement. Logs omit committed text
content and record its UTF-16 length. AX snapshots are an explicit separate
diagnostic operation that can include the target app's visible text.

## Release and session return

`release(reason:)` revokes the epoch first, then posts up events for only the
bridge's owned ordinary keys, buttons, and modifiers, in that order. It clears an
individual owned record only after event creation and the post call on the lease's
original route. If permission is absent, creation fails, or a `pid` target cannot
currently be verified and is not confirmed terminated, it retains unposted
releases and the original source/target/route. `cleanup_pending: true`
blocks claim/rebind until a subsequent release attempt clears them. The ledger
tracks attempted posting, not confirmed key/button state inside an app. Permission
may change after a preflight check, and posting cannot report that race.

On the `pid` route, if the bound application instance is confirmed terminated,
its records can be discarded with `target_gone_no_delivery: true`; old releases
are never sent to a replacement process that reuses the PID. On the `session`
route, cleanup still posts best-effort global UP events after target exit, focus
change, or session change. These releases can affect the owner's global input
state like ordinary remote control; a private source is not a separate user
session. If post permission is unavailable, session records remain pending even
when the target exited. Forced bridge termination cannot guarantee cleanup. The
owner must inspect pending cleanup before replacing or discarding this component.

Workspace system sleep and target exit release immediately when their callbacks
run. A session resign is recorded without revoking, so `pid` off-console trials
remain possible; normal `session` input fails its console guard. A subsequent
session-become notification revokes with `session_return`.
A become notification without a previously observed resign does not fabricate a
return. There is no automatic re-claim, replay of held keys, or focus stealing on
return. These are session-switch notifications, not a public lock-screen API.
Screen sleep alone and private lock-state hints are not ownership triggers here.

For `session_return`, `workspace_sleep`, `target_terminated`,
`local_release_button`, and `post_event_permission_lost`, `release` emits
`input_released` even when no epoch or held inputs currently exist. The main IPC
owner uses that revocation notification to advance `control_generation` and reject
claims queued before the local revocation. `InputSession` does not own this queue
generation or perform network admission checks itself.

Shutdown is implemented by the main owner, not this input component. Current
`main.swift` enters stopping/revocation before cleanup, rejects further input and
claims, and retains the process on an interactive quit if releases remain pending.
Only status/release requests remain accepted, and the local Quit button can retry
after permission recovery. SIGINT, SIGTERM and the configured experiment deadline
take the forced path: they still attempt release but log `exit_cleanup_incomplete`
and proceed when cleanup remains pending. This does not guarantee target or global
key/button state was released. See the [bridge README](README.md) for shutdown and
crash boundaries.

## Bounded AX evidence

`axSnapshot` reads only elements whose AX owner PID equals the bound app PID.
It prioritizes the focused element, then up to eight target windows and their
children, to depth six and 48 nodes. Each element has a 40 ms AX messaging timeout;
the traversal stops starting new calls after 300 ms. An in-progress call can finish
after that budget; this synchronous diagnostic is not a hard real-time operation.
It records role/subrole, title, value, selection/range and position/size, read
errors, and truncation reasons. Strings are limited to 1024 characters per field.
Secure text fields omit value/selection text. Cross-process Safari accessibility
elements are reported as skipped rather than inspecting a different PID.

No source-level implementation or AX read proves behavior in another app. Device
acceptance must separately cover TextEdit and Safari typing/shortcuts, pointer and
drag routing, scrolling, moving across display scales, stale mapping up/release,
permission loss, disconnect while held, target exit, session return and Unicode.

## IME and identity boundaries

Unicode `text` is committed text, not marked composition. Apple documents that
application frameworks may ignore a CGEvent Unicode string and translate its key
code themselves. Preserving a client's native candidate UI while reflecting marked
text on a Mac app requires a separate input-method bridge experiment through an
active `IMKInputController`/`IMKTextInput` client, including replacement/selection
ranges, cancellation and caret geometry. This class does not claim that capability
and does not use AX value replacement as a substitute for editing/IME semantics.

Use the new stable GUI bundle identity/path and keep this authorized binary intact
through the trial matrix; do not rebuild the old probe. A stable certificate-backed
designated requirement is the appropriate upgrade-identity direction, but TCC grant
retention across updates must be measured separately. An unchanged bundle ID with
ad-hoc signing alone has already been insufficient in this experiment.

Official sources checked 2026-10-13:

- [CGEventSourceStateID](https://developer.apple.com/documentation/coregraphics/cgeventsourcestateid): independent source state for remote-control programs.
- [Unicode event strings](https://developer.apple.com/documentation/coregraphics/cgevent/keyboardsetunicodestring(stringlength:unicodestring:)) and [event fields](https://developer.apple.com/documentation/coregraphics/cgeventfield).
- [Global mouse coordinates](https://developer.apple.com/documentation/coregraphics/cgevent/init(mouseeventsource:mousetype:mousecursorposition:mousebutton:)).
- [Application opening and completion](https://developer.apple.com/documentation/appkit/nsworkspace/openapplication(at:configuration:completionhandler:)) and [open configuration](https://developer.apple.com/documentation/appkit/nsworkspace/openconfiguration).
- [Session resign](https://developer.apple.com/documentation/appkit/nsworkspace/sessiondidresignactivenotification) and [session become](https://developer.apple.com/documentation/appkit/nsworkspace/sessiondidbecomeactivenotification).
- [InputMethodKit](https://developer.apple.com/documentation/inputmethodkit) and [IMKInputController](https://developer.apple.com/documentation/inputmethodkit/imkinputcontroller).
- [Code signing identity and designated requirements](https://developer.apple.com/library/archive/technotes/tn2206/_index.html).
