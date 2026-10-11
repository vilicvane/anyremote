# Thumbnail toolbar feasibility probe

Windows x64 / MIT / unpublished experiment. Results and boundaries are in
[the investigation](../../docs/taskbar-thumbnail-toolbar.md).

This standalone Cargo workspace has no build dependency on `research/` or the
product crates. It is deliberately outside the public crate inventory. The lab
viewer uses the existing VM management scripts at runtime, not a product protocol.

## Build and check

```powershell
cargo build --manifest-path experiments/thumbbar/Cargo.toml
cargo test --manifest-path experiments/thumbbar/Cargo.toml
cargo clippy --manifest-path experiments/thumbbar/Cargo.toml --all-targets -- -D warnings
```

The fixture refuses to run outside `ANYREMOTE-LAB`. The hook and controller only
accept `thumbbar-fixture.exe`; they must not be retargeted to Explorer or arbitrary
applications. The DLL remains pinned until the fixture exits. No service, driver,
registry hook, startup entry, or global Windows hook is installed by this probe.

## VM cases

Copy these build outputs, `Run-Cases.ps1` and `Lab-Fixture.ps1` into a fresh, ordinary-user-writable
directory in the lab VM:

- `thumbbar-fixture.exe`
- `thumbbar-control.exe`
- `thumbbar-export.exe`
- `thumbbar-uia.exe`
- `anyremote_thumbbar_probe.dll`

In the VM's interactive user session, run `./Run-Cases.ps1 -Out <new-log-directory>`.
It creates and closes only its own fixtures. The four cases cover early HICON,
early image list, late attach without replay, and late attach with replay.
`cases.json` maps case names to process IDs and logs. Keep the output directory
fresh: process IDs alone are not durable identities.

The controller accepts `attach`, `publish`, `update`, `list`, `replay`, `ready`,
`click`, and `close`, followed by the original HWND. `click` also takes the original
button ID. It is a raw diagnostic command, not an authorization boundary.

`thumbbar-export LOG OUTPUT` produces a deliberately incomplete snapshot by default.
Pass `--from-first-publication` only when the controller established that attachment
preceded the first Add. The exporter never reads the fixture's `oracle_*` records.
Successful late Add calls are not proof of a complete snapshot.

`thumbbar-uia OUTPUT [invoke]` inspects the VM taskbar's accessibility tree and
records native window observations. It moves the VM pointer/focus, waits for shell
events with a diagnostic deadline, and is unsuitable for unattended Host use.
`snapshot-only` instead takes a read-only tree snapshot without moving input;
it includes RangeValue, Value, HelpText and ItemStatus observations.

## Host acceptance viewer

The retained local acceptance record can be opened while its source fixture and
the App Sandbox management process are still alive:

```powershell
pwsh -NoProfile -STA -File experiments/thumbbar/Show-Mirror.ps1 `
  -Record artifacts/thumbbar-20261010/mirror.json
```

The viewer displays original icon pixels, tooltip text, IDs and flags. Clicking
an enabled icon sends `WM_COMMAND / THBN_CLICKED` to the VM source window and
shows the receipt count and last ID. **Change remote state** toggles a tooltip,
disabled state and hidden state; **Replace remote icons** replaces the image list.
It reads state after each operation, without a polling timer. It is not a continuous
subscription to independent source-side changes. Each operation uses the slow lab
management channel, so its latency is not representative of AnyRemote transport.

The record binds `pid`, `start_ticks` (UTC .NET ticks), `hwnd`, `session_id`,
`guest_directory`, `lab_config`, and `observed_from_first_publication: true`.
Do not reuse the record after restarting the VM or fixture. Only a controller that
actually observed launch ordering may assert that last field.

`-SelfTest` exercises the native Host button, state change and image replacement,
then closes the Host form. Normal close also closes only the viewer; close the
owned VM fixture afterward to release the pinned DLL.

## Evidence verification

`verify.mjs` checks the retained 2026-10-10 evidence bundle under
`artifacts/thumbbar-20261010`. Its expected filenames are
`thumbbar-early-icons.jsonl`, `thumbbar-early-list.jsonl`,
`thumbbar-late-no-replay.jsonl`, `thumbbar-late-replay.jsonl`, and
`thumbbar-repeat-add.jsonl`. Copy fresh case logs under these names to rerun the
same assertions. The repeated-Add screenshot observation is manual evidence,
not an image-recognition assertion.

```powershell
node experiments/thumbbar/verify.mjs artifacts/thumbbar-20261010
```

Known experiment limits: one x64, medium-integrity, STA fixture per log; synchronous
JSON logging in hook callbacks; simple color-only Host icon display; no production
hook rollback, safe detach, Explorer-restart recovery or cross-integrity broker.
The Rust snapshot retains monochrome AND/XOR data even though this small viewer
does not display it. The unbounded evidence file and rereading it belong to the
finite experiment, not the proposed streaming implementation.

## Taskbar progress

The [progress investigation](../../docs/taskbar-progress.md) extends the same probe
with `SetProgressState` and `SetProgressValue`. `progress` in the exported JSON is
keyed by source HWND. A null state means unknown; the string `none` means an
explicitly absent progress indicator. Values are decimal u64 strings, preserving
all bits in JavaScript consumers. Generic Shell fill levels are not reported as
application-supplied percentages.

Copy `Run-ProgressCases.ps1` and `Run-ProgressUiaCases.ps1` alongside the VM binaries
and `Lab-Fixture.ps1`. Run each with `-Out <fresh-directory>` in the interactive
session. The first covers early/late capture, state changes, u64 values and two
windows; `-KeepDemo` keeps its last fixture alive and writes `demo.json`. The second
uses a fresh fixture without loading the interception DLL and inspects UIA.

Controller additions: `state HWND FLAG`, `value HWND COMPLETED TOTAL`, and `extra
HWND` (creates a second owned window). Add `session_id` and `lab_config` to the
fresh demo record on the Host. `log` is an explicit path beneath `guest_directory`;
progress-only viewing supports late attachment and does not assert early history.

```powershell
pwsh -NoProfile -STA -File experiments/thumbbar/Show-Mirror.ps1 `
  -Record artifacts/taskbar-progress-20261011/mirror.json -ProgressOnly
node experiments/thumbbar/verify-progress.mjs artifacts/taskbar-progress-20261011
```

The Host viewer uses `Progress-Presenter.cs` to call the local Windows taskbar API
after `TaskbarButtonCreated`. It lets you set 25/75/100%, normal, paused, error,
busy or no progress in the remote fixture and see the captured result on its local
taskbar button. **Normal** resumes a paused/error state; updating only the number
intentionally preserves that state. The full raw value and state appear in the
window. `-SelfTest -ProgressOnly` exercises these operations and closes the view.
`-Evidence <file>` records the source snapshot and successfully applied local API
arguments after the local taskbar is ready; this is not pixel-comparison evidence.

The live record is valid only while its source process and VM session remain
alive. Closing/reopening the viewer replays the capture log; it is a feasibility
check of state reconstruction, not a QUIC reconnect test or a production cache.
