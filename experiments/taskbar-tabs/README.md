# Traditional tab thumbnail probe

An isolated Windows x64 / MIT experiment, outside the product Cargo workspace.
It observes `ITaskbarList3` registration/order/activation and DWM bitmap submission
inside its own VM fixture, then recreates native tab previews on the Host.
It is not a general injection library and does not hook Explorer or Edge.

```powershell
cargo build --release --manifest-path experiments/taskbar-tabs/Cargo.toml
cargo test --manifest-path experiments/taskbar-tabs/Cargo.toml
cargo clippy --manifest-path experiments/taskbar-tabs/Cargo.toml --all-targets -- -D warnings
node experiments/taskbar-tabs/verify.mjs artifacts/taskbar-tabs-20261011
pwsh -NoProfile -File experiments/taskbar-tabs/Show-Mirror.ps1
```

`Test-Mirror.ps1` additionally drives only this experiment's Host proxy windows,
checks source minimization/restoration, closes one source tab, and restarts the
Host mirror to compare restored membership. It requires a fresh three-tab source
and the existing lab management channel. It consumes one fixture tab and closes
its own Host windows when finished; it never drives the Host mouse or keyboard.

The source fixture only runs in `ANYREMOTE-LAB`. Copy the release DLL and binaries,
`Lab-Fixture.ps1`, and `Run-Cases.ps1` to a new scoped guest directory, then run
`Run-Cases.ps1 -Out <new-directory> -KeepDemo` in its ordinary interactive session.
Copy its `demo.json`, `demo-snapshot.json`, `cases.json`, and per-process JSONL
logs back to the Host evidence directory. The launcher validates the recorded
source process's creation time before forwarding any action.

Hover **AnyRemote - Tab Previews** in the Host taskbar to select or close individual
remote fixture tabs. The source remains running when the Host mirror closes;
reopening restores captured membership and owned image bytes. The three window
buttons request a source reorder, a new image generation, or source minimization.
Closing a tab really removes that source fixture tab; rerun the VM fixture cases
to restore all three.

The source main window labels the current selection as **Tab 1 - RED**, **Tab 2 -
GREEN**, or **Tab 3 - BLUE**, and fills its content area with that tab's matching
checkerboard. Selecting another taskbar preview changes the whole content area,
so the selected tab is visible independently of the window's foreground status.
The Host mirror displays the selected source thumbnail and its original title.

Bitmap copies are owned BGRA bytes; no remote HBITMAP value is used as a local
handle. The fixture deletes its bitmap immediately after each original DWM call.
The capture DLL stays pinned until source process exit. The model does not infer
complete membership from late image submissions.

The management transport is deliberately a diagnostic JSON bridge, not the
product protocol or a latency benchmark. Shell requests are answered from a
local cache; a worker serializes remote requests and posts latest snapshots to
the GUI thread. There is no sampling timer. Test deadlines bound stalled APIs.
Nonzero DWM frame flags, arbitrary-size images, all system-menu commands, general
title-change events, Explorer restart, and arbitrary third-party injection are
outside this probe's verified scope.

See [the evidence report](../../docs/taskbar-tabs.md) for visual versus API-only
results and the separate modern `WindowTabManager` route.
