# Fixture Canvas move sender

This independent AppKit experiment app sends exactly one `move-to-display`
notification to a live MacFixture process. It does not modify or rebuild the
authorized capture/input probe, and it calls no API that requests Accessibility,
screen capture, or input-monitoring permissions.

Build on the Mac with Command Line Tools. The binary explicitly targets Apple
Silicon and macOS 14; that target is not a compatibility test result.

```sh
bash experiments/mac-remote/fixture-command/build.sh /path/to/lab/build
```

Start the virtual-display helper and obtain its actual `display_id`. Wait for the
display layout to settle, then obtain the live fixture PID and Canvas window
number from the fixture log. Use Launch Services in that GUI session:

```sh
open -g -n -W '/path/to/lab/build/AnyRemote Fixture Move Command.app' --args \
  --target-pid FIXTURE_PID --display-id DISPLAY_ID --duration 30 \
  --output-dir /path/to/lab/results/move-command-01
```

All four arguments are required. PID must be a positive Int32, display ID a
positive UInt32, and duration finite in `(0, 60]` seconds. The display ID is a
`CGDirectDisplayID`, not an array index. Before posting, the sender verifies that
`NSRunningApplication(processIdentifier:)` identifies a running application with
bundle ID `dev.anyremote.research.MacFixture`. It posts the notification named
`dev.anyremote.research.MacFixture.command`, with `object` equal to that PID's
decimal string, `action: "move-to-display"`, and numeric `display_id`/`duration`.
It has no other action or generic notification interface.

The fixture independently validates the display, Canvas state, and move duration,
and owns the recovery deadline. The sender posts immediately, keeps its main run
loop alive for a scheduled 250 ms observation window, then writes `exit` and exits.
This lifetime window is neither a product input delay nor delivery confirmation.

Each invocation creates a unique `fixture-command-<UUID>.jsonl` in the output
directory. `sender_ready`, `command_posted`, `error`, and `exit` records contain
monotonic `uptime_seconds`, sender PID, and `deliveryAck: false`. Invalid startup
arguments or inability to open the log fail to stderr with a nonzero process exit.
`exit.code == 0` only establishes that the sender posted and completed its lifetime
window. `open -W` does not propagate the app's exit code, so inspect the JSONL.

Before measuring capture, match the fixture's `canvas_moved_to_display` event to
the target PID, Canvas number, and display ID, and require `move_verified: true`.
Confirm `canvas_frame_restored` after the deadline or after using the unchanged
probe's `--mode fixture-command --target-pid PID --action restore-frame`. Restore
before removing the virtual display when testing ordinary cleanup. See the
[fixture's movement and restoration contract](../fixture/README.md).
