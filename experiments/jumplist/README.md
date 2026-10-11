# Jump List experiment

Windows x64, Rust, MIT, unpublished standalone workspace. It does not depend on production crates or the research workspace at build time. Runtime VM scripts deliberately reuse the existing lab management channel.

The probe refuses to execute outside `ANYREMOTE-LAB`. It modifies only its own process's `ICustomDestinationList` vtable. It never injects Explorer or another application. JSON copying and logging are synchronous diagnostics, not a production interception API.

```powershell
cargo test --manifest-path experiments/jumplist/Cargo.toml
cargo clippy --manifest-path experiments/jumplist/Cargo.toml --all-targets -- -D warnings
cargo build --manifest-path experiments/jumplist/Cargo.toml --release
```

Copy the executable and `Run-Cases.ps1` into the same dedicated VM directory. Run `Run-Cases.ps1 -Out <new-directory>` in the ordinary interactive lab session. The fixture uses unique AppIDs and temporary unique file associations, then removes those registry keys. It leaves only owned Jump Lists, test documents and logs for inspection. `cleanup OUT APPID` removes that AppID's custom list and recent/frequent destinations; it never clears global history.

`Run-WinRtCases.ps1 -Out <new-directory>` separately checks WinRT `JumpList.LoadCurrentAsync` after `SaveAsync`: a different executable filename with the same explicit AppID can read back the two fixture items; a different AppID gets no items. It clears its own items and verifies the clear in a fresh process. The WinRT API did not return the legacy COM custom items. This is a separate, identity-dependent readback route, not proof of general cross-application support.

The `case` command publishes a real custom category, ordered tasks with a separator, and a known Recent category, then aborts a different replacement. In late mode it publishes v1 before observation, observes the complete v2 replacement, and verifies that v999's aborted publication does not replace v2. `query` runs independently with no hooks and retrieves Recent/Frequent. `export` replays only complete successful transactions. `execute` checks the persisted fixture link's target, arguments and working directory before executing it through Shell.

Current local acceptance entry:

```powershell
pwsh -NoProfile -STA -File experiments/jumplist/Show-Mirror.ps1 -Record artifacts/taskbar-jumplist-20261011/mirror.json
```

The simple Host window restores the committed snapshot, displays custom items and tasks, and sends each click to the VM's saved ShellLink. The VM records the launched process's exact arguments and working directory. The publisher can already have exited. `-SelfTest -Evidence <file>` exercises both visible button handlers and closes automatically. This UI is not a native Host taskbar Jump List and the RPC is not a production transport.

For source Shell inspection, run `Show-NativeFixture.ps1 -AppId <case-app-id> -Record <new-json-file>` inside the VM. It binds an ordinary window to the already-published identity without re-emitting the list. `Inspect-Menu.ps1 -Action open -AppId <case-app-id>` locates and right-clicks that taskbar button using its current UIA rectangle. Coordinate with any other VM input tests before doing so. `snapshot` inspects UIA without moving input; `escape` closes the menu. In this build the menu was visible in pixels but its item names were absent from the inspected UIA tree, so the actual Alpha invocation was validated by clicking its observed screenshot location. The source window was then closed using its recorded process creation time.

```powershell
node experiments/jumplist/verify.mjs artifacts/taskbar-jumplist-20261011
```

The detailed result and limitations are in [the report](../../docs/taskbar-jumplist.md).
