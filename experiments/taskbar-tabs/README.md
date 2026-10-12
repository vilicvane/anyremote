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

## Thumbnail sizing in the lab fixture

The October 12 integration run exposed a source-fixture failure: the Shell
requested 400-pixel thumbnails, while this fixture's `DwmSetIconicThumbnail`
calls rejected them with `E_INVALIDARG`. The resulting gray placeholders were
already present in the remote Shell. They were not dropped video frames.

The Host and VM copies of `dwmapi.dll` had identical SHA-256
`434edd020c6eb30aee968004641fce6b21569e53f21695250b5055c4a93904c2`
(PE version 10.0.26100.9278). Matching Microsoft symbols and static inspection
identified `DwmGetIdealIconicThumbnailSize` and `GetWindowTabOwner`. In this
build, the ordinary submission path fits a 200-DIP square, scaled using the
calling thread's `GetDpiForSystem()`, to the primary work area's aspect ratio.
This is distinct from `GetDpiForWindow()`. For example, moving a hidden proxy
to a 192-DPI monitor need not change its process's 96 system DPI.

This is **not** a general 200-DIP DWM limit: an internal tab-owner property
allows larger submissions. Our controlled legacy `ITaskbarList3::RegisterTab`
proxies had no such property. No public contract was found for setting that
property or for making legacy registration use the exception. We do not set
private window properties. `WindowTabManager` has a separate public object and
thumbnail-event model; this investigation does not establish that it owns the
internal property or validate its image limits.

Only this fixture and its legacy mirror now fit the submitted bitmap to the
intersection of the requested dimensions, the observed ordinary-path limit,
and the original image. They preserve image proportions and do not upscale.
The work-area ratio constrains either width or height, including portrait
displays. This policy does not resize images in the generic capture or video
transport. Each submission logs the original request, source and submitted
sizes, work area, system/window/thread DPI state, and real DWM HRESULT.

`dwm_thumbnail_diagnostics` is a VM-only example for direct API comparisons
under different thread DPI contexts. Its hidden windows are not registered
with the Shell, so API success there does not prove a visible Shell preview.
Likewise, `DwmIsCompositionEnabled() == true` does not guarantee that a later
`DwmInvalidateIconicBitmaps` succeeds: the latter uses a process-local DWM port
and reports transport or compositor errors separately. No retry loop was added.

The public contracts remain
[the requested thumbnail bounds](https://learn.microsoft.com/en-us/windows/win32/dwm/wm-dwmsendiconicthumbnail),
[bitmap ownership and format](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticonicthumbnail),
and [legacy tab registration](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-registertab).
Static evidence and controlled API results are retained under
`artifacts/shell-preview-integrated-20261012/9b630d98af204d5f978eec293017dfcc/`.
The deployed policy passed a real Shell hover and click check, including the
same process moving from 96 to 192 DPI while retaining system DPI 96. All three
400×215 requests were submitted as 200×107 and accepted; captured Shell pixels
show all three colored thumbnails. Evidence is in
`artifacts/shell-preview-integrated-20261012/81efd61105354d80a0a6d798a1a9c7fb/`.

The fixture also activates its parent synchronously after a tab selection,
after releasing its model borrow. It preserves maximized state and forwards
non-close proxy system commands to the parent, following the Windows classic
TabThumbnails sample. This removes an extra queued activation in this fixture;
the real Shell mouse-down still deactivates the APP, as the deployment log
confirms. It does not establish flicker-free input for arbitrary applications.
