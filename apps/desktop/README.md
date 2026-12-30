# AnyRemote Desktop

Unified Windows desktop client and Local Server control center for [AnyRemote](../../README.md), built with Tauri 2, React, TypeScript, and a native Rust Win32/D3D11/Media Foundation viewer engine.

## Quick Run (Development)

Requires Node.js 22.12+, pnpm 10.29.3, Rust 1.90+, Visual Studio 2022 Build Tools (C++ & CMake), and WebView2 Runtime.

```powershell
pnpm install --frozen-lockfile
pnpm desktop
```

- Browser preview (demo dataset): `pnpm dev` at `http://127.0.0.1:1420` (do not run alongside `pnpm desktop`).
- Background resident launch: `anyremote-desktop.exe --background`.

## Building Complete Windows Releases & Installers

To produce a self-contained Windows NSIS installer bundled with all four Windows Host binaries (`anyremote-windows-host.exe`, `anyremote-windows-input-broker.exe`, `anyremote-windows-text-service.exe`, `anyremote_windows_text_tip.dll`):

```powershell
# From repository root:
./scripts/Build-WindowsRelease.ps1 -Arch x64

# Or from apps/desktop:
pnpm desktop:installer
```

For fast local executable-only builds without bundling host binaries or NSIS:

```powershell
pnpm desktop:build
# Output: src-tauri/target/release/anyremote-desktop.exe
```

## Key Desktop Capabilities

- **Global Launcher**: Triggered via `Win+R` (customizable or optional in **Settings → General**) or by clicking the tray icon. Adapts its accent theme to the highlighted remote.
- **Local Server Management**: One-click UAC setup and upgrade of `AnyRemoteServer` (exclusive loopback-RDP Windows Service + automatic TSF TIP IME registration), DPAPI credential verification, one-time pairing codes, `.anyremote.json` bundle export, and live client revocation.
- **Host Upgrade & Compatibility Prompts**: Detects outdated host binaries, config schema migrations, or missing TIP registration after app upgrades, and surfaces protocol/version compatibility notices for connected remotes.
- **Full Desktop Mode & Exit Controls**: Opens remote monitors on a dedicated Windows Task View virtual desktop with an auto-hide top-center Fluent exit bar, 1-click **Exit Desktop** in the remote `···` menu, `Ctrl+Alt+Home` (bar/launcher), `Ctrl+Alt+Pause` (immediate exit), and `Win+Ctrl+←/→` (switch local virtual desktop).
- **Native Windows Shell Integration**: Per-app `AppUserModelID` grouping, live taskbar hover previews, native DWM-rounded Fluent tray menu, Jump List unmap/exit tasks, mirrored remote tray icons, Windows Toast notifications, and SMTC taskbar playback controls.

## Architecture

| Location                          | Responsibility                                                                              |
| --------------------------------- | ------------------------------------------------------------------------------------------- |
| `src/domain/`                     | Platform-neutral directory, window, local server, and settings schemas (Zod)                |
| `src/state/`                      | Revision-ordered directory state, lazy asset loading, and async retry management            |
| `src/adapters/`                   | Tauri IPC and browser demo adapters                                                         |
| `src/i18n/`                       | Bilingual (`zh-CN` / `en`) message catalog and backend description localization             |
| `src/ui/`                         | Launcher, Remote Menu, Settings (`Remotes`, `Local Server`, `General`), and preview UI      |
| `src-tauri/src/host.rs`           | Authoritative state, action validation, reconnect backoff, and Shell action dispatch        |
| `src-tauri/src/remote.rs`         | Authenticated QUIC sessions, live directory projection, and version compatibility checks    |
| `src-tauri/src/local_server.rs`   | `AnyRemoteServer` readiness, upgrade detection, DPAPI credential setup, and pairing         |
| `src-tauri/src/desktop_bar.rs`    | Native Windows 11 Fluent auto-hide Full Desktop exit bar                                    |
| `src-tauri/src/tray_menu.rs`      | Native Windows 11 DWM-rounded Fluent tray popup menu                                        |
| `src-tauri/src/launcher*.rs`      | Global shortcut hook, DWM vsync animations, taskbar previews, and desktop-switch routing    |
| `src-tauri/src/task_view.rs`      | Dedicated Windows virtual desktop placement and return                                      |
| `src-tauri/src/shell*.rs`         | Window `AppUserModelID` grouping, Jump Lists, icons, and SMTC media controls                |
| `../debug-client/src/embedded.rs` | Native viewer thread, hardware decoder pipeline, input, IME, audio, clipboard, and Passkeys |

## Verification

```powershell
pnpm check
pnpm test
pnpm build
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo test --manifest-path src-tauri/Cargo.toml --locked
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked -- -D warnings
```

## License

Licensed under the [GNU Affero General Public License v3.0 (AGPL-3.0-only)](../../LICENSE). For proprietary or commercial distribution without AGPL-3.0 copyleft obligations, a separate commercial license is available—please contact [@vilicvane](https://github.com/vilicvane).
