# anyremote-windows-control

Event-driven window/display observation and owned native input for current Windows.
Observation and control share the same `TrackedWindow`; keyboard state comes
from `anyremote-input`, without another copy of its ownership state. MIT licensed.

```rust,no_run
# #[cfg(windows)] {
use anyremote_windows_control::WindowTracker;
use windows::Win32::Foundation::HWND;
# let hwnd = HWND(std::ptr::dangling_mut()); // Supply an explicitly selected HWND.
let tracker = WindowTracker::new()?;
let target = tracker.track(hwnd)?;
let revision = tracker.revision();
let geometry = target.snapshot()?;
println!("{}: {:?}", geometry.id.value(), geometry.client);
// Blocking event wait; use a worker, not the application's UI message thread.
tracker.wait_for_change(revision, Some(std::time::Duration::from_secs(30)))?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Identity, events and geometry

`WindowTracker::new` starts a dedicated WinEvent message thread attached to the
calling thread's desktop. It does not activate or move windows. `track` requires
a top-level window on that desktop and retains a process handle plus a private
window property. Access denial fails explicitly. HWND/PID/TID reuse alone cannot
restore an old identity; a missing/replaced cookie permanently retires that lease.
This cookie is a cooperative lifetime check, not protection against a malicious
process. Repeated tracking of a live window shares one lease. Final lease drop
removes only its own matching property.

Notifications coalesce into revision counters, with a maximum of 4096 live
registrations and no unbounded event queue or polling timer. `wait_for_change`
blocks until a newer revision, shutdown, observation failure or caller deadline;
timeout returns the unchanged revision. Re-read snapshots after wakeup.
Native GUI loops can instead include the borrowed `change_event()` handle in
`MsgWaitForMultipleObjectsEx`. This auto-reset event has one consuming waiter;
notifications coalesce and snapshots/revisions remain authoritative. Do not
close/reset the handle or wait on it after dropping the tracker. No additional
notification thread or shutdown polling timer is needed.
`StateChanged` means an event raced the read: retry the observation, not an input
operation that already reached Windows. Dropping the tracker joins its observer
and invalidates snapshots/control; surviving leases retain their marker for
explicit input cleanup until their own drop.

All rectangles use physical screen pixels, including negative monitor origins
and mirrored client windows. No process-wide DPI setting is changed. A snapshot
distinguishes window lifetime, observed position, observed layout (size, client
insets and DPI), and input invalidation. `input_revision` includes relevant
**delivered** events even when the rectangle returns to its previous value.
Capture start/end wake observers without invalidating geometry; native capture
ownership is checked directly, so a gesture does not invalidate its own coordinates.
OS events still awaiting delivery and native changes between queries cannot be
made atomic. `layout_matches` compares observed layout only and does not prove
frame freshness. Owner HWND is native metadata; APP/popup membership remains
the application's decision. Child-control focus, caret and IME events are not a
separate public stream in this version.

## Desktop discovery

`WindowTracker::discover()` initially enumerates every top-level window on the
tracker's original desktop, including hidden and tool windows. Refresh after
the same `change_event` / `wait_for_change` notifications used by explicit
tracking. CREATE, SHOW, HIDE, DESTROY, parent, reorder, cloak and menu hints
coalesce into the existing revision counter; there is no discovery event queue
or polling timer. Native events are hints to re-read current facts, not a lossless
history of every short-lived popup. Windows does not promise an owner-change
event for every custom application, and unrelated events may also wake discovery.

Each successful `DiscoveredWindow` contains the existing `TrackedWindow` lifetime,
geometry/state, owner/root/root-owner handles, class, style and native z-order.
The tracker retains discovered leases between calls; explicitly tracking that
HWND shares its identity. A later enumeration releases leases for absent windows.
Enumeration is bounded to 4096 windows. A racing z-order chain returns
`StateChanged`; individual access/identity/read failures remain explicit in
`DesktopSnapshot::unavailable`. Strong tracking requires the same private cookie
and process rights as `track`, so protected/elevated windows may be unavailable.
The snapshot revision is sampled before enumeration, preserving wakes that race
the read. The snapshot is not an atomic desktop transaction; revalidate a target
before use. Relationship HWNDs are native facts, not authorization or identity
tokens. The caller resolves them against strong entries and decides APP/window
membership; matching a PID alone never authorizes control.

`cargo run -p anyremote-windows-control --example discover -- 30` prints desktop
facts and per-window gaps without activating windows or injecting input.

## One coordinated input owner

`DisplayTracker` observes monitor identities and physical topology on its creating
thread. A hidden top-level notice window receives display/settings broadcasts;
the caller must pump Windows messages, then call `take_changed()` and `refresh()`.
It has no polling timer or worker. `TrackedDisplay::snapshot()` also re-reads native
topology before returning the strong display identity, physical monitor and virtual
screen bounds, device name, two-axis DPI and primary designation. Enumeration is
bounded to 64 monitors. Neither display trackers nor their targets are Send/Sync.

A native topology difference retires every identity in the previous topology.
Delivered display-change/DPI notifications retire it even if the geometry returns
unchanged, so removal/reappearance cannot revive an old target. Native events not
yet delivered remain an unavoidable observation race. Retained targets fail after
the tracker is dropped. A failed native topology read also retires prior targets;
recovery creates new identities even when the geometry is unchanged. `HMONITOR`
and a device name are interoperability metadata,
not substitutes for the tracker identity. Bind each captured frame to its actual
snapshot; never label an old frame with a freshly read snapshot.

`observe_displays()` instead returns read-only `DisplayObservation` values without
creating a window, notification hook or thread. These have no lifetime ID and cannot
be used as input targets. This is useful in a capture child whose WGC thread may
stall: it need not own a top-level window that could block synchronous broadcasts.
Native facts and borrowed monitor handles must be checked again before use; equal
facts cannot detect removal/reappearance between queries. The controlling process
must retain its event-driven `DisplayTracker` and validate every returned frame
against the authorized lifetime before publication.

`DesktopInputController::new(display, &windows)` explicitly grants ordinary-desktop
input for one tracked monitor. Its `WindowTracker` must observe the same desktop.
It shares `InputController`'s keyboard receiver, pointer ownership, process/desktop
gate and failed-release quarantine, so only one controller of either kind may
exist. Pointer coordinates are physical screen pixels within the selected monitor,
including nonclient areas and shell windows; keyboard input follows the current
foreground window even when it belongs to another APP or monitor. Ordinary APP
focus changes therefore do not revoke desktop authorization.

Native menus/dropdowns may retain capture after every button is up, including on
a hidden owner. Desktop pointer routing validates that live capture and its strong
window identity without requiring visibility. The current foreground menu owner
is also eligible while Windows reports menu mode. A standalone desktop reset needs
no focused window. New keyboard DOWNs/repeats still require a valid destination;
owned key UPs require the original active desktop, so an Esc/Enter DOWN can close
a menu without invalidating its matching UP. APP-scoped eligibility is unchanged.

Desktop first-click input never raises a window or changes topmost flags. It sends
one actual DOWN after the usual fresh-reset and foreign-input checks; Windows mouse
activation decides the outcome. Before DOWN, the controller retains the exact native
process, UI thread and desktop. Capture on that thread can then use a private
cookie-bound identity, including an OLE message-only window omitted by discovery.
This grants capture routing only: it does not make that window discoverable or
authorize standalone pointer/keyboard input. The combined gesture identity budget
is 64. Unknown or inaccessible capture identities keep cleanup pending.
Display loss and stale mappings do not
prevent owned UP/cleanup, and viewer focus loss, disconnect or view replacement must
still call `release_all`. Desktop input does not elevate, bypass UIPI, switch to the
secure desktop or provide IME text input.

`cargo run -p anyremote-windows-control --example displays -- 30` prints monitor
facts and delivered topology changes without capturing pixels or injecting input.
Use `--once` instead of `30` to query native facts once without a notice window.

### Window scopes

`InputController` is neither Send nor Sync and claims one controller per process
and desktop. It runs only on the original active, unlocked WinSta0/Default
desktop. It never switches a desktop or elevates privileges.
Initially, ordinary input requires the primary tracked foreground window and a
focus descendant. `set_targets(&[...])` explicitly authorizes additional modal,
menu or other top-level windows from the same tracker. The scope contains 1..=64
distinct members and must retain `target()`, the original primary identity.
Matching a PID, owner chain or window class never grants input permission.
Hidden/minimized members may remain authorized but cannot receive new input.

Keyboard input follows the actual foreground and focus inside this scope; a
disabled primary does not prevent an authorized modal from receiving input.
Pointers select a scope member by the supplied snapshot's strong identity and
hit-test that member or its child. A menu can receive input while its authorized
owner retains foreground/focus. Capture in either the foreground queue or the
selected target's queue usually belongs to an explicit member or its descendant.
The same-window system drag described below is the exception for an owned left
press. Foreign held modifiers/buttons and unrecognized capture are rejected.

Adding members preserves the current epoch and accepted input. Removing any
member first releases all input and invalidates the epoch, requiring a new reset.
The old scope remains installed if cleanup fails; retry cleanup without replacing
the controller. Cancellation follows explicit capture identities and retains the
original DOWN targets. Closed members do not prevent release, and a reused HWND
cannot acquire their former authorization. `set_targets` does not infer APP policy.

When tracking transient app windows, use `set_targets_preserving_root_drag(&members)`
to keep a single accepted left press on the primary window when an unrelated
member disappears. The controller checks the current cursor, foreground, and
capture, including the system drag receiver if present. A scope update performs
no movement or drop. The next MOVE or UP must satisfy its own routing checks.
If the original press cannot be retained, the usual removal and cleanup rules apply.

Feed ordered keyboard batches from `anyremote_input::Keyboard`. Return the
request sequence plus `keyboard_state()` to the sender even after an error;
never acknowledge attempted transitions as accepted. A successful newer reset
also cancels/releases owned pointer buttons. Pointer operations carry that same
keyboard epoch and a window snapshot. Stale epochs leave newer ownership alone;
stale geometry invalidates synchronization and attempts cleanup. Transport
ordering and connection identity belong to the caller: an epoch is not a global
connection or window identifier.

For an ongoing left-button drag, `try_move_held_pointer` requires the same
keyboard epoch and original pressed window. `HeldPointerMove::Applied` means
Windows accepted the movement. `AwaitingObservation` leaves the press owned
and the movement unsubmitted. Read the tracker revision before the attempt so
a change during the call can wake the waiter. Revalidate the gesture and
compute the point again from the newly observed window. Keep an absolute
deadline and preserve input order. Cancel on loss of ownership or expiry.

Use `try_move_held_pointer_within_client` when ordinary movements should stop
at the client edge. Pass the original pointer location. If the Windows drag
service takes over, the controller checks that original location and rejects a
move outside the window before it can become a drop at the edge.

`try_move_held_pointer_with_receipt` accepts either coordinate policy through
`HeldPointerBounds`. A successful submission returns the physical screen point
used to construct that input record, including any ordinary-client adjustment.
A caller that tracks window translation can compare this point with the
original press and the window's observed bounds. Windows can snap a window or
the application can handle the drag itself, so the window still needs observing.

For a root window in a native move/size loop, `try_move_held_window_on_screen`
can report the reachable screen pixel at a display edge. Once translation is
observed, pass the original grip relative to the client area. This keeps a
fitting client area inside its monitor's work area. An oversized client can
pan between its edges. Use `None` while the gesture is undecided or resizing.
These adjustments require the pressed root to hold capture in the native
move/size loop. Data drags keep the original destination.

During translation the application can reach a new position before the
tracker receives its location notification. If the presented and live
snapshots describe that same intermediate placement, pass both to
`try_continue_captured_translation` with the original grip. The controller
checks the intervening notifications, the held press and native capture at
submission. A change of receiver ends this path. A caller should preserve the
original deadline and MOVE/UP order on an unsubmitted observation wait.

Coordinates are physical pixel offsets from the target window's native client
origin. Nonclient pixels inside the authorized window bounds (such as classic
`HMENU` menu bars, `WS_VSCROLL`/`WS_HSCROLL` scrollbars, or dialog captions)
are admitted when `WindowFromPoint` still resolves to the target window;
application callers decide which nonclient areas are exposed. Button DOWN and
wheel operations submit their position in the same native record, without
waiting for an earlier cursor move. Button UP uses the current position
resulting from preceding ordered moves and ignores stale geometry, so it can
release accepted ownership. Moves outside the window bounds require an owned
button and native capture belonging to an authorized member. Use
`HeldPointerBounds::OrdinaryWindow` (the default for
`try_move_held_pointer_in_source`) to clamp ordinary moves to the window bounds
while keeping nonclient controls reachable.
For a same-window drag handed off to the Windows system drag receiver, ordinary
MOVE and user-requested UP also check the original press and live capture.
A provider can report drag start directly. A source without that event can
also be recognized when this controller submitted a drag movement while the
source thread held capture, then the source released capture and the system
receiver took over.
An intervening capture by another window disqualifies this second path.
The cursor must remain at the last position submitted by this controller,
and both positions must hit the same authorized root.

For a mapped button UP, pass a callback to `release_button_with_endpoint`
that resolves the presented frame and point to a window ID and physical
screen pixel. A source drag without a drop-target entry needs this proof.
It can end only at the pixel already reached through the live receiver,
within the original window and over its own thread. Windows and the
application decide whether to accept the drop. Ordinary button releases
do not consult the callback.
To capture native WinRT drag artwork, enable `set_drag_visual_observation(true)`
before the press. On tracker changes and before publishing a frame, call
`drag_visual()` for the currently selected controller. A live result identifies
the unique artwork window of the witnessed system receiver. Capture it with
its native alpha and clip it to the mapped view. End capture and discard cached
artwork on release, loss of ownership, or a missing result. The observation
reads no drag payload and grants no input to the artwork window.

On Windows 10 version 1809 and later, the window controller requests the six
standard UI Automation drag and drop-target events for its selected window's
subtree. Some providers emit their native drag notifications only while a
client is listening. One background MTA thread registers and removes the
event group. Ordinary input can start immediately. The callback reads no
element names, text or drag payloads.
Keyboard injection preserves scan codes, E0, left/right modifiers and repeats;
partial insertion records the accepted prefix and never replays the remainder.
Text/IME and privileged input are separate future capabilities.

`begin_click(sequence, epoch, geometry, point, button)` is the explicit exception
for a user's first real DOWN on a background window. Supply a new standalone
keyboard reset's sequence/epoch and the displayed frame's exact snapshot. It
cleans previous ownership, rejects foreign held keys/buttons/capture, validates
the target, and raises it only as needed for `WindowFromPoint` to hit that target
or its child. It preserves the existing topmost flags of its same-process owner
family using strong tracked lifetimes; cross-process owner families are rejected.
The temporary topmost roundtrip, if needed, is restored before DOWN. A restoration
failure is explicit and no DOWN is sent. The changed stacking order is deliberate.

Success acknowledges that reset and exactly one positioned DOWN were accepted.
Return its `KeyboardState` with the supplied sequence; use the same epoch for UP.
Do **not** reset again after success, because reset cancels the accepted drag.
The application may activate, remain inactive, or consume the click through
`WM_MOUSEACTIVATE`; success does not claim foreground. Subsequent ordinary keys
and pointer movement still require actual foreground, while owned UP remains
available after focus changes. Never call `begin_click` for hover or manufacture
an extra click to request activation. No Alt trick, shared input queue, or
`SetForegroundWindow` call is used. Synchronous `SetWindowPos` may call application
code and has no bounded synchronous timeout; an unresponsive APP can delay it.

On disconnect, focus/target change or cancellation, call `release_all` on the
controller thread. It invalidates synchronization, releases keys in reverse
order and sends `WM_CANCELMODE` before mouse UPs. APP window scopes request a
100 ms timeout; Windows may ignore it for same-thread/shared-input-queue calls.
Desktop gestures instead use asynchronous native completion callbacks. An elapsed
timeout or successful queue admission never permits fallback Escape. Capture that
remains after the actual `WM_CANCELMODE` completion can receive one
posted Escape DOWN and at most one UP. Each message revalidates the private capture;
capture ending between them can suppress UP. This is a message to that capture
identity, not global keyboard injection. Each accepted message is remembered
across retries and controller Drop; capture handoff never replays the request to
a new recipient. Some native sources may ignore cancellation. Only observing the
retained original threads and foreground queue without capture permits cleanup UP.
The original source HWND or observer ending does not end a surviving UI thread's
capture obligation. APP-scoped input retains its explicit window membership rules.
If cancellation fails, buttons remain owned. Keyboard cleanup still proceeds.
Keep the controller while cleanup is pending and retry
on the original active desktop. Normal owned button UP completes a gesture;
cleanup attempts to cancel it. Windows cannot generally acknowledge whether an
arbitrary application has consumed a queued DOWN: cancellation cannot retract
already completed actions or guarantee cancellation of unconsumed input.

Drop attempts cleanup; any remaining keys/buttons, their DOWN targets, capture
identities, cancellation progress and scope leases move
into a process-local quarantine. `InputController::recover_pending` retries only
that cleanup, outside the registry lock. A live controller or incomplete cleanup
blocks a new controller. Explicit cleanup is the only way to observe errors;
process termination cannot preserve this in-memory ownership.
For desktop cleanup, every thread that sends a cancellation must remain alive and
pump Windows messages until `release_all` or `recover_pending` returns `Ok`,
even after controller Drop. Process exit ends that obligation without guaranteeing cleanup.
`recover_pending` can itself send new requests, so its thread must pump as well;
it does not dispatch another thread's callbacks. Retain `WindowTracker` for its
cleanup-completion wake event. After dropping it, retry cleanup after each message
pump instead; its borrowed event handle is no longer available. A cleared
capture alone does not admit another gesture while cancellation is still queued
to a live recipient. Final callback state drop removes its weak registry entry;
late callbacks use nonreused numeric cookies, never freed memory pointers.
Posted Escape has no native consumption acknowledgment. Capture can end while
an admitted Escape remains queued; cleanup does not retract queued messages or
claim that an arbitrary application's internal key state has been reset.

[`SendInput`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)
is a global stream, with UIPI restrictions and no atomic HWND-targeted injection.
Foreground races and concurrent physical presses of the same owned key cannot
be excluded. An accepted UP confirms native insertion, not application delivery.
WTS session state is checked as well as the input desktop: an input-desktop handle
alone is insufficient for disconnected sessions.

## Integration and acceptance

Keep the tracker alive for the control session. React to its wakeups and network
disconnects on the input controller's owner thread; there is no hidden cleanup
timer. Capture stays in `anyremote-windows-capture`. Bind capture creation and
frame metadata to the same `TrackedWindow::id`, and carry the geometry actually
associated with each frame. A latest snapshot must never relabel an older queued
image. On layout/source change, discard stale images and re-establish that
binding; ordinary movement does not change image dimensions. The product owns
this coordination because frame timestamps, encoders and transport are outside
this package.

`cargo run -p anyremote-windows-control --example observe -- DECIMAL_HWND 30`
prints an explicitly selected window's changing geometry and state without input.
`cargo test -p anyremote-windows-control` creates only its own windows on a never
activated isolated desktop. It does not inject input into the user's desktop.
`cargo run -p anyremote-windows-control --example input_fixture` is an operational
acceptance entry on the interactive desktop of the dedicated `ANYREMOTE-LAB` VM
only. It creates its own window and checks actual keyboard/mouse message receipts,
reset cleanup and stale-epoch isolation; it also covers ordinary background-reset
rejection, foreign capture, stale click geometry, a background first DOWN, and
old begin-click requests preserving its accepted mouse ownership. Its scope case
also checks a disabled primary with a focused modal, failed removal retaining
owned capture and authorization, and successful removal invalidating the epoch. The example
refuses other computers. A passing same-process fixture does not establish that
every application's `WM_MOUSEACTIVATE` policy accepts the first click.

Version 0.1 is an initial API. No crates.io publication has been performed.
