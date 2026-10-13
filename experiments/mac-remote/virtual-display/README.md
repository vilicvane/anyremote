# Bounded private virtual-display probe

This separate AppKit experiment creates exactly one temporary display with one
1280 × 720, 1×, 60 Hz mode. It does not capture pixels, inject input, request privacy
permissions, move other apps' windows, or call display-configuration APIs to change
the main screen, arrangement, resolution of existing displays, or mirroring.
This helper leaves the existing capture/input probe unchanged. The separate fixture
was extended with bounded Canvas relocation and restoration actions for the combined
display experiment; this helper itself does not move that window.

The display-creation mechanism is **private API**, not an Apple-supported product
interface. It is based on the upstream [DeskPad private declarations](https://github.com/Stengo/DeskPad/blob/c3349f0e237e000cb4826fb3ea1cdd1c44949461/DeskPad/CGVirtualDisplayPrivate.h)
and [creation sequence](https://github.com/Stengo/DeskPad/blob/c3349f0e237e000cb4826fb3ea1cdd1c44949461/DeskPad/Frontend/Screen/ScreenViewController.swift),
examined at commit `c3349f0e237e000cb4826fb3ea1cdd1c44949461`. The adapted minimal ABI
declarations retain the [DeskPad MIT license](DeskPad-LICENSE.txt). This probe uses
runtime class lookup and checks every private selector's argument and return ABI
before calling it. Missing or different selectors fail preflight; no guessed
fallback is attempted. Matching type signatures do not prove private API semantics
remain compatible with a particular OS.

The device's `display-preflight01` run rejected the upstream declaration of
`CGVirtualDisplayMode.initWithWidth:height:refreshRate:`: DeskPad declares width and
height as `NSUInteger` (`Q` on arm64), while this system's runtime reported
`unsigned int` (`I`); the refresh-rate argument matched `double` (`d`). The probe
now declares and requires `I, I, d` for this selector, based on that observed runtime
metadata. This is a recorded device-specific correction, not a fallback that accepts
multiple signatures. All other private-selector checks remain unchanged.

Build separately with macOS Command Line Tools:

```sh
bash experiments/mac-remote/virtual-display/build.sh /path/to/lab/virtual-display-build
```

This creates `VirtualDisplayProbe.app`, bundle ID
`dev.anyremote.research.VirtualDisplayProbe`, with ad hoc signing and no entitlements.
The build explicitly passes `-target arm64-apple-macos14.0`; inspect
`virtual-display-build.txt` for the actual Mach-O minimum version. That target does
not establish macOS 14 runtime compatibility. The probe is unsandboxed; DeskPad's
sandbox exception is not copied into it. Creating a display is the tested operation,
not an entitlement or distribution validation.

Read display state and private ABI availability without creating anything:

```sh
open -g -n -W /path/to/lab/virtual-display-build/VirtualDisplayProbe.app --args \
  --inspect-only --output-dir /path/to/lab/evidence/virtual-display-preflight
```

Create one bounded test display in the current graphical login session:

```sh
open -g -n -W /path/to/lab/virtual-display-build/VirtualDisplayProbe.app --args \
  --duration 30 --output-dir /path/to/lab/evidence/virtual-display-run
```

`--duration` defaults to 20 seconds and accepts 1–120 seconds. It requests normal
cleanup after that interval; main-queue scheduling may postpone the request. A
separate SIGALRM process deadline is set in `main` to `ceil(duration + 10)` seconds,
including the cleanup allowance. Both requested and hard deadlines are logged in
`start`. Each invocation writes
a unique `virtual-display-<UUID>.jsonl`; read its `exit` event because `open -W`
alone is not an application-result assertion. A second active instance is rejected.
The window Close button, app quit request, SIGTERM, and SIGINT request the same
release procedure. No fixture relocation action is implemented in this probe.

The baseline and subsequent public Core Graphics snapshots include online IDs,
active/main/builtin/mirroring state, global bounds, mode dimensions, pixel dimensions
and refresh rate. `virtual_display_ready` requires the observed new display to be
active, non-main, outside a mirror set, exactly 1280 × 720 at 1×, with the original
display records unchanged. The requested 60 Hz is also logged alongside the observed
mode; a reported zero refresh rate is not a timing measurement. Reconfiguration
callbacks drive later observations. If the new display becomes main/mirrored, changes
mode, or existing displays change, the probe releases only its own display and fails.

Adding/removing a display inherently notifies WindowServer and may cause macOS to
reposition windows. The probe cannot promise the OS leaves third-party window
positions untouched. It uses a unique serial each run to avoid intentionally reusing
a saved arrangement, and never tries to repair global settings or move other apps.
Observed invariant failure is evidence to investigate, not permission for such repair.

On stop, the strong display reference is released. `deallocation_observed` requires
the weak reference to become nil and includes the then-current display list.
`cleanup_verified` additionally requires the new display ID to disappear and the
original display records to match the baseline. These are separate observations;
setting a variable to nil alone does not prove WindowServer removed the display.
Cleanup gets five seconds for callbacks and autorelease processing. No repeated
polling timer is used; an immediate sample, one subsequent run-loop sample, callbacks,
and the final deadline supply the evidence.

If a private call or main-queue deadline stalls, SIGALRM writes a static
`watchdog_exit` JSON line directly to the already-open log descriptor and calls
`_exit(70)`. This handler uses no Objective-C, locks, or dispatch queues; its emergency
record intentionally omits ordinary timestamps and sequence numbers. A hard kill,
crash, or failed log sink cannot supply
in-process cleanup proof. Process termination drops its resources, but removal must
be checked externally with a later `--inspect-only` snapshot and the saved display ID.
Do not claim cleanup merely because the process exited. Caught exceptions from the
creation sequence take the ordinary release path.

Exit codes: `0` means a successful inspect or a validated run with verified cleanup;
`1` creation/private-call failure; `2` unavailable ABI, invariant failure, duplicate
instance or requested mode not observed; `3` cleanup was not verified by its deadline;
`64` invalid arguments; `70` watchdog exit; `74` evidence I/O failure. A run can retain
its earlier nonzero failure code even when cleanup subsequently succeeds.

The device runs `display-lifecycle01` and `display-move02` both observed a new,
non-main, non-mirrored 1280 × 720 display at 1×, followed by object deallocation,
display removal, baseline restoration, and exit code 0. In each run the object was
already deallocated while its display ID was still in the online list; the later
removal observation is the cleanup evidence. Only these bounded runs and recorded
display properties were checked, not every system setting or third-party window.

In `display-move02`, the same fixture Canvas window 674 moved from physical display
1 at 2× to helper-created display 7 at 1×, then returned to its exact saved frame
when display 7 was removed. Its existing capture stream received 1,763 complete
frames, with 366 consecutive sampled-hash changes and no recorded stream error.
These counts show delivery across the transition, not correct size adaptation:
the probe always configured 1,400 × 1,016 output pixels for this 700 × 508-point
window. The saved `on-virtual/first-frame-7744.png` visibly contains the 700 × 508
1× window in the upper-left quarter, with the remainder black. Neither dynamic
content-rectangle/scale handling nor 2× virtual-display rendering was tested.
The experiment therefore proves the observed 1× capture path, not a complete
Retina or resolution-switching implementation. Evidence is under
`artifacts/mac-remote-20261013/results/display-move02/` in the workspace.

The full [device report](../../../docs/mac-remote-virtual-display-prestudy.md) also
records the separate SIGKILL experiment and its external cleanup checks. The killed
helper did not produce a normal cleanup or exit event.
