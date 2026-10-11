# Shell identity and modern tabs probe

An unpublished MIT Windows x64 experiment. It has its own Cargo workspace and does not depend on the research demo or production crates. See [the report](../../docs/taskbar-identity.md) for measured results and limitations.

```powershell
cargo build --manifest-path experiments/shell-identity/Cargo.toml
cargo clippy --manifest-path experiments/shell-identity/Cargo.toml --all-targets -- -D warnings
```

The executable supports:

```text
fixture LOG.jsonl
query HWND OUTPUT.json
control HWND COMMAND
tab-lifetime OUTPUT.json
watch HWND OUTPUT.jsonl
select HWND INDEX
```

`fixture` opens three ordinary native windows, with explicit window AppUserModelIDs A/A/B. Each publishes three `WindowTab` objects and retains their COM references. Buttons set and clear the native overlay, start/stop taskbar flashing, and read the window's modern tab collection. Closing the three windows terminates the process. Shell notifications arrive through the window message loop; there is no sampling timer.

`query` runs in a separate process and reads a window's explicit AppUserModelID and `WindowTabManager.Tabs` titles/order. It neither injects a DLL nor simulates input. It does not enumerate an application's private tab model if the application has not published it through this API.

`control` only accepts the fixture's window class. Commands: 1/2/3 red/green/blue overlay, 4 clear, 5 start flashing, 6 stop flashing, 7 snapshot, 8 close, 9 rename and move the first tab to the end, 10 remove tab at index 1. The class check limits accidental targeting; it is not an authentication boundary. Its five-second send deadline is a diagnostic hang limit, not a refresh timer.

`tab-lifetime` uses an invisible owned window and compares collection access before and after releasing the application's `WindowTab` reference. On the tested systems the collection retains a slot, but its item becomes null. Treat the recorded behavior as an observed lifetime constraint, not a documented guarantee across Windows builds.

`watch` subscribes to a published window's modern tab switch/close/thumbnail request events, using a message-only observer window. It logs its observer HWND; `control OBSERVER_HWND 8` unsubscribes and exits. It does not change the source tab collection. It copies the first available thumbnail reference on a worker apartment, with a 16 MiB bound and no queue. One real Edge JPEG was copied and decoded successfully. However, Image was initially null and became available on a second immediate read in a callback; reliable completion ordering is **not** established. This is a diagnostic, not a complete capture implementation. `select` is restricted to fixture windows and calls SetActiveTab; this notifies Shell and is not an application tab-switch command.

`Run-Cases.ps1 -Exe PATH -Out FRESH_DIRECTORY` starts an owned fixture, checks cross-process snapshots before/after rename, reorder and removal, validates the measured lifetime behavior, then closes it. `-KeepDemo` preserves the windows on success only. File changes wake the test through FileSystemWatcher; ten-second deadlines detect hangs rather than drive capture.

`Read-LabTabs.ps1` is the Host-side read-only acceptance entry for the recorded, already-running VM Edge. It checks PID/HWND before querying and does not activate windows. The optional record argument allows a refreshed experiment record. This lab wrapper uses the existing research management scripts at runtime; the Rust workspace itself has no research build dependency.

For a local acceptance entry, run `Show-Fixture.ps1`. This displays the native Windows behaviors directly; it is not a complete AnyRemote transport or a production frontend. VM experiments use the same executable in the ordinary interactive user session and retain their evidence under the root ignored `artifacts/taskbar-identity-20261011/` directory.
