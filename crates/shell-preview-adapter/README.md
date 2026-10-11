# Shell preview client adapter snapshot

This MIT, unpublished package is a generated client-only snapshot of the
`experiments/shell-preview` experiment from AnyRemote's separate formal repository.
The package name remains `anyremote-shell-preview-lab`. The research
`anyremote-app-client` attaches it to its existing main HWND for taskbar preview
presentation and input; the adapter does not introduce another main viewer.

This is a research integration, not a formal product component. The integrated
launcher and adapter have connected to the VM, received APP video at a matching
192 DPI, 1600×1000 viewport, and completed the initial input handoff. Integrated
taskbar interaction still needs user acceptance. Earlier standalone preview tests
do not establish integrated acceptance. An initial viewport ACK timeout remains
under investigation; the successful connection followed a reopen.

The final build also completed the first connection of a fresh run with the
same APP instance: `147d5c6d85be4d2ebea5a71086c3d700/readiness.json` under the formal
repository's local integration artifacts. It had matching DPI/size and an
acknowledged initial input handoff. This did not reproduce the earlier timeout,
and does not prove that its cause is fixed. User interaction acceptance is pending.

## Generate and build

Edit the original experiment, then run this command from the adjacent formal
repository's root:

```powershell
./experiments/shell-preview/Export-ResearchAdapter.ps1
```

The exporter copies an explicit whitelist of client, popup, hover geometry and
transport sources; removes the capture dependency; and disables source/server
configuration branches, including under `--all-features`. It generates
`Cargo.toml`, copies the MIT license, and records source and generated-file hashes
in `snapshot.json`. `source_base_commit` identifies the source checkout's base
commit; the file hashes identify the actual exported content, which may include
uncommitted changes. The exporter preserves this README.

Do not edit generated Rust files or the manifest here: a later export replaces
them. Re-export after changing the experiment, then build from the research
repository root:

```powershell
cargo build --release --bin anyremote-app-host --bin anyremote-app-client
```

The research repository depends on this directory through its own local path.
All this package's dependencies come from the registry. Building the research
client does not read the adjacent formal repository, depend on its capture crate,
or run the export script. The two repositories remain independently buildable;
the generator is a development-time copy operation.

## Runtime boundary

The research APP host/client retain APP video, normal input, IME, layout and DPI.
The separate preview source must use `--external-app` with the same HWND/PID: it
observes APP identity/focus, captures the native Shell panel, and rejects APP
pointer and DPI commands. It does not restore DPI it did not own. The connection
record is passed to the research client with `--shell-preview-record`.

The attachment requests control through `Boundary` callbacks. The APP client
first clears composition/gestures and waits for its input cleanup ACK. Preview
commands then run in order. A new `Barrier`/`input_ack` fence prevents an old
snapshot from satisfying either preview opening or input release. Returning APP
control also requires no held preview pointer and settled focus. Failure closes
the viewer instead of allowing overlapping input controllers.

For the complete lab lifecycle, use
`experiments/shell-preview/Start-IntegratedDemo.ps1` from the formal repository.
It prepares fresh records, supports `-NoClient`, `-Reopen`, and `-Stop`, and preserves
the existing APP and remote session. This orchestration script is not a build
dependency of the snapshot.

Native Shell preview presses can temporarily deactivate the remote APP. Focus
mirroring avoids unnecessary local activation flicker; it does not erase real
inactive pixels drawn by the remote APP. The native control evidence and the
integration status are documented in the formal repository's
`docs/taskbar-preview-video.md`.
