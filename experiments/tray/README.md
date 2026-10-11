# Notification area experiment

Windows x64, MIT, unpublished standalone workspace. This is an owned-fixture feasibility probe, not a public injection API or a production transport.

```powershell
cargo test --manifest-path experiments/tray/Cargo.toml
cargo clippy --manifest-path experiments/tray/Cargo.toml --all-targets -- -D warnings
node experiments/tray/verify.mjs artifacts/taskbar-tray-20261011
pwsh -NoProfile -STA -File experiments/tray/Show-Mirror.ps1 -Record artifacts/taskbar-tray-20261011/mirror.json
```

The last command needs the retained VM fixture and current lab management channel. It checks the source process name and creation time. It displays the captured icon and tooltip in a Host window and native notification icon, with left/right click forwarding. The system tray icon can be under the overflow chevron. Closing the viewer removes its local icon; the remote fixture remains alive so the viewer can reconnect.

The right-click acceptance UI has two controls for this fixture's known menu items. Each choice reopens a native `TrackPopupMenuEx` popup and clicks its item in the same lab RPC: a new interactive RPC can dismiss the earlier popup. This does not select the earlier menu instance. The controller requires the item position to hit this fixture's own `#32768` menu, and the UI requires the actual command and effect acknowledgement. It does not read arbitrary APP menu semantics. A generic product should show the native remote popup through its ordinary window capture/input path, including custom drawn menus; that persistent input path still needs its own acceptance.

The viewer uses this fixture's fixed version 4 / ID 407 / callback message. It renders the captured color plane; although capture preserves AND masks, the viewer does not reconstruct monochrome/XOR icons. Neither behavior is a generic mirror API.

## VM reproduction

Build, then stage `tray-fixture.exe`, `tray-control.exe`, `tray-export.exe`, `anyremote_tray_probe.dll`, `Lab-Fixture.ps1`, `Test-Menu.ps1`, and `Run-Cases.ps1` into one dedicated `C:\AnyRemoteLab\tray-...` directory. Give the ordinary lab user Modify access only to that directory. In the VM's interactive ordinary-user session:

```powershell
./Run-Cases.ps1 -Out ./fresh-output -KeepDemo
```

Use a fresh output directory. This executes early HWND/ID, early GUID and late HWND/ID attachment cases. `demo.json` identifies the retained GUID fixture. The Host record additionally needs absolute `lab_config` and numeric `session_id`. Root `research/scripts` is used only as a lab runtime management channel; this Cargo workspace has no dependency on research sources.

## Boundaries

- The hook only patches the normal `Shell_NotifyIconW` IAT entry of our own `tray-fixture.exe`; the module is pinned until that fixture exits. There is no Explorer injection, global hook, dynamic import interception or arbitrary application attachment.
- Capture copies HICON color and mask bytes inside the source call before original handle destruction. The reducer reads capture records only; independent fixture oracle records are used solely for assertions.
- Early observation includes Add, SetVersion, Modify and Delete. Late partial updates retain unknown callback/version/initial fields. Shell GetRect is tested only with an already known identity, not as an enumeration API.
- Current full-size Unicode structure and color icons are the bounded test path. ANSI/old structure layouts, per-monitor resampling, notifications/balloons, Explorer restart, custom callback protocols and arbitrary menu input remain outside this experiment.
- No periodic sampling timer. FileSystemWatcher waits are event-driven and have test failure deadlines. The simple Host demo uses synchronous management RPC, so its multi-second latency is not product performance evidence.

See [the evidence report](../../docs/taskbar-tray.md).
