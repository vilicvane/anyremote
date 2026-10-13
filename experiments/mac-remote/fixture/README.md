# macOS remote AppKit fixture

This independent research fixture provides two ordinary, resizable AppKit windows:
a native `NSTextView` and a colored capture target. It is not a product remote host.
It uses only macOS SDK frameworks, does not request screen capture or Accessibility
permissions, and does not inspect or control other applications.

Build on macOS with Command Line Tools installed:

```sh
bash experiments/mac-remote/fixture/build.sh /path/to/experiment/build
```

The output is an ad hoc signed, self-contained `MacFixture.app` with bundle ID
`dev.anyremote.research.MacFixture`. The script rebuilds that bundle in the chosen
output directory. Use a disposable experiment output directory, outside tracked
source. The build now explicitly passes `-target arm64-apple-macos14.0`, matching
the macOS 14 minimum in `Info.plist`. The subsequent explicit-target build on the
supplied Apple Silicon Mac was inspected with `vtool -show-build`, which reported
`minos 14.0` and `sdk 15.5`. This verifies that binary's recorded deployment minimum;
running it on macOS 14 has not been tested, so macOS 14 runtime compatibility remains
unvalidated.

The previous environment-variable-only build did not establish the binary's actual
minimum deployment version. SDK 15.5 / Swift 6.1.2 produced the `matrix03` fixture binary recorded in
`artifacts/mac-remote-20261013/results/environment-matrix03.txt` with
`VersionMin=1179648` (macOS 18.0).
The cause of the historical declared/requested-versus-binary version difference
has not been established.

Run in an existing graphical login session:

```sh
/path/to/experiment/build/MacFixture.app/Contents/MacOS/MacFixture \
  --output-dir /path/to/experiment/evidence \
  --self-test-duration 20 \
  --animate-for 5
```

For an interactive session, omit `--self-test-duration`. Opening the bundle in Finder
also works. To pass options through Launch Services:

```sh
open -n /path/to/experiment/build/MacFixture.app --args \
  --output-dir /path/to/experiment/evidence --self-test-duration 60
```

The app activates and brings its own windows forward at launch. `--self-test-duration`
sets a one-shot deadline that exits only this fixture, including if its windows are
hidden or minimized. A logged `fixture_ready` followed by `fixture_exit` verifies
the fixture lifecycle; it does not verify remote capture or input.

An initial prototype compiled but trapped during `NSTextView` construction: the
`init(frame:)` convenience path called back into an unimplemented subclass
`init(frame:textContainer:)`. Calling the designated initializer with a nil container
removed that trap but left the view without a text system: key events reached the
fixture without producing text. The fixture now constructs and retains an explicit
`NSTextStorage`/`NSLayoutManager`/`NSTextContainer` stack and gives the scroll document
view a nonzero frame after layout. `text_view_state` records text-system presence,
frame, first-responder type and focus success at creation, explicit focus, and key down.
Confirm actual `insert_text`/`text_changed` events, as well as `fixture_ready` and
`fixture_exit`; a successful build or received key event alone does not prove editing.

Each window has buttons for a native popup menu, a modal sheet, minimize, application
hide, and creating another text window. Use the Dock or app switcher to return after
Hide App. The native menu bar provides the same sheet/window actions, animation
start/stop, standard text editing commands, and Quit. The text view supports native
IME composition; type only deliberate test content, because its input is logged.

The canvas stays static until **Animate 5s** or `--animate-for SECONDS` is selected.
The latter accepts at most 60 seconds. A 30 Hz timer deliberately produces changing
pixels and a visible frame counter for capture experiments, then stops. This timer
is an experiment stimulus, not a proposed product polling or transport mechanism.
The emitted frame number records a redraw request; it does not prove compositor
presentation or remote delivery. Minimize/hide during animation to study that boundary.

JSONL events always go to stdout and additionally to a unique
`fixture-events-<UUID>.jsonl` inside `--output-dir`, when supplied. The `fixture_ready`
event contains the exact log path and initial window numbers. Logs contain:

- Sequence number, timestamp, monotonic system uptime, and this process's PID.
- Window number, title, outer frame, visibility, minimization, key status, and scale.
- Local key, mouse and scroll events dispatched to this app, including raw key code,
  modifiers, repeat, event timestamp, scrolling phase and precise deltas.
- Text insertion, marked-text updates and unmark events from the native text view.
- Focus, geometry, minimize/restore, app activation/hide, menu/sheet and animation events.

Window frames use Cocoa screen points with a bottom-left origin. Mouse locations use
the event window's own Cocoa coordinate space. Screen-capture pixel coordinates must
be transformed explicitly; do not confuse outer window frames with content bounds.
An NSRange location of `-1` represents `NSNotFound`. Input events without an AppKit
window omit window fields. The event monitor is local to this process, never global.

An experiment controller in the same user session can send a
`DistributedNotificationCenter` notification named
`dev.anyremote.research.MacFixture.command`, with `object` set to the fixture PID's
decimal string and `userInfo["action"]` set to one of:

- `animate` (optional numeric `duration`, default 30, maximum 60 seconds), `stop-animation`.
- `minimize`, `restore`, `hide`, `show`, `sheet`, `close-sheet`.
- `focus` (selected/default window), `focus-text` (first text window), `focus-canvas`.
- `cover`, `uncover` (the fixture's first text window covers its canvas, then restores its previous frame).
- `move-to-display` (required numeric `display_id`, optional numeric `duration`, default 30, maximum 60 seconds), `restore-frame`.
- `open-window`, `quit`.

Optional numeric `window_number` selects one of this fixture's windows. Window actions
default to its canvas window, or its first text window if the canvas was closed.
Hide/show affect this application; animate affects the canvas. Commands are logged
before dispatch. Missing actions, invalid durations and unknown windows/actions are
rejected and logged. Notifications are an experiment-only control surface for this
fixture's own state; they cannot target or inject input into other applications.

`cover` restores and shows only this fixture's text/canvas windows, saves the text
window's original frame, then places it in front at the canvas window's exact frame.
`canvas_covered` records both window numbers, the saved frame, and whether the actual
text frame contains the canvas frame. `uncover` restores that saved frame and records
`canvas_uncovered` with both window numbers and the restoration result. Closing either
participating window also restores the text frame. These logs describe requested
fixture layout; the capture experiment must independently verify compositor output.

`move-to-display` only moves this fixture's existing Canvas. Its explicit
`display_id` is a `CGDirectDisplayID`, not an `NSScreen` array index. The display must
be online, active, present in `NSScreen.screens`, and different from
`CGMainDisplayID()` and the Canvas's current display. The Canvas must be visible,
not minimized, and without an attached sheet. Its unchanged frame size must fit
inside the target's visible frame. A cover experiment and a display move cannot
overlap. The fixture saves the original frame/display, centers the Canvas on the
target without activating the app, and logs `canvas_moved_to_display` with the
requested and observed geometry, display IDs, deadline, and `move_verified`.
An unverified move is immediately restored. This validates AppKit geometry only;
capture output and display membership still need independent measurement.

`restore-frame`, the move deadline, a global screen-parameter change (including
target removal), Canvas close, and normal app termination restore only that Canvas
and log `canvas_frame_restored`. Restore prefers the saved display and exact frame;
if that display or layout changed, it constrains the frame to an available screen
and records both exact-frame and requested-frame restoration results. A force kill
cannot execute this cleanup. `display_layout_changed` and `window_screen_changed`
provide timing evidence. Wait for a new display to appear and its layout to settle
before sending the move command; creating/reconfiguring a display during a move
intentionally ends the move experiment.

The already authorized probe binary does not need rebuilding. Its AX mode only
inspects, raises, minimizes, or restores a window, and its `fixture-command` mode
sends only an action string. An independent display helper in the same GUI session
can send the additional fields through the existing notification channel:

```swift
guard let fixture = NSRunningApplication(processIdentifier: fixturePID),
      fixture.bundleIdentifier == "dev.anyremote.research.MacFixture" else {
    fatalError("Target PID is not the live fixture")
}
DistributedNotificationCenter.default().postNotificationName(
    Notification.Name("dev.anyremote.research.MacFixture.command"),
    object: String(fixture.processIdentifier),
    userInfo: ["action": "move-to-display", "display_id": NSNumber(value: displayID),
               "duration": NSNumber(value: 30)],
    deliverImmediately: true)
```

The helper must use the explicit ID of its own test display and validate the live
fixture PID immediately before posting. PID routing and a posted notification are
not authenticated IPC or delivery acknowledgement. Match the fixture's PID,
Canvas window number, target display ID, and `move_verified` log before starting
measurement. To restore before removing the virtual display, the helper can send
`action: "restore-frame"`; the unchanged probe also supports sending that action
through `--mode fixture-command --target-pid PID --action restore-frame`.
Confirm `canvas_frame_restored` before treating cleanup as complete.
