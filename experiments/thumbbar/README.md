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

Copy these build outputs and `Run-Cases.ps1` into a fresh, ordinary-user-writable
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
