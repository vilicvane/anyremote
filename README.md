# AnyRemote

English | [简体中文](README.zh-CN.md)

**Your apps, a little closer.**

AnyRemote is an application-level remote desktop system for Windows built in Rust. Instead of trapping your workflow inside a single monolithic remote desktop window, AnyRemote streams individual remote Windows applications directly onto your local desktop as native top-level windows—with their own taskbar icons, per-app grouping, live previews, native CJK IME, audio, clipboard, tray icons, notifications, and Passkeys—while letting you jump into a dedicated Full Desktop view whenever you need it.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/launcher-en-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/launcher-en-light.png" />
    <img alt="AnyRemote Launcher" src="docs/assets/launcher-en-dark.png" width="840" />
  </picture>
</p>

---

## Features

- **Native App-Level Window Remoting**
  - Search and open remote windows or launch remote applications from a fast global Launcher (`Win+R`, customizable).
  - Each remote app appears as a native local window with its own Windows taskbar group, high-DPI icon + remote accent badge, live taskbar hover preview, and background attention flash.
  - Syncs native system titlebars, custom-chrome drag/resize hit testing, minimize/maximize/restore, borderless fullscreen, and owned popups/menus.
  - Mirrors opted-in remote notification-area tray icons, Windows Toast notifications, and SMTC taskbar media playback controls.
- **Seamless Full Desktop Mode**
  - Open any remote monitor in fullscreen inside a dedicated Windows Task View virtual desktop without losing your session.
  - Switch freely between App Mode and Full Desktop Mode on the same live remote session; exiting Full Desktop automatically restores your previously mapped app windows.
- **Low-Latency GPU Video & Audio over QUIC**
  - Hardware-accelerated D3D11 + Media Foundation H.264/HEVC encoding and decoding with automatic software fallback.
  - Per-process remote application audio over Opus (`48 kHz / 10 ms`) plus optional microphone passthrough.
- **Native Input, Local IME, Clipboard & Passkeys**
  - Preserves raw keyboard/mouse/touch/pen semantics with clean focus, hold-key, and reconnect state handling.
  - Remote TSF Text Input Processor (TIP) lets your local Windows IME candidate window follow the remote caret natively.
  - Automatic bidirectional clipboard sync, drag-and-drop file transfer, and native Windows WebAuthn / Passkey forwarding.
- **Headless Exclusive Windows Host (`AnyRemoteServer`)**
  - Runs as a persistent Windows System Service using native loopback RDP virtual sessions.
  - Leaves physical monitors untouched while idle (`Standby`), wakes automatically when an authorized client connects, and yields cleanly when you return to the physical console.
- **Mutual TLS Security & Simple Pairing**
  - All sessions authenticate via mutual TLS (mTLS) over QUIC.
  - Authorize new clients with a 5-minute 12-character one-time pairing code (`anyremote://pair?...`) or an exported `.anyremote.json` single-file bundle, with instant live revocation.
  - Host Windows credentials are encrypted at rest with machine-scoped DPAPI inside an ACL-protected `ProgramData` store.
- **Bilingual UI**: Built-in English and Simplified Chinese interfaces (follows system language by default).

---

## Quick Start

### Download

Prebuilt Windows releases (bundled with both the desktop client and all required Host service binaries) are published on [GitHub Releases](https://github.com/vilicvane/anyremote/releases):

- **Windows x64**: `anyremote-windows-x64-setup.exe` (NSIS installer) or `anyremote-windows-x64-portable.zip`
- **Windows ARM64**: `anyremote-windows-arm64-setup.exe` (NSIS installer, e.g. Surface Pro 11) or `anyremote-windows-arm64-portable.zip`

Rolling `latest` builds are updated automatically from `main`; versioned `v*` tags publish draft releases with release notes and `SHA256SUMS.txt`.

### Requirements

- **Windows 10 / 11** (`x64` or `arm64`)
- **Host PC**: Windows Pro / Enterprise / Education (Remote Desktop Services `TermService` is required for the exclusive virtual session service)
- **Client PC**: Any Windows 10 / 11 edition with Microsoft Edge WebView2 Runtime (preinstalled on Windows 11)
- Network connectivity between client and host over UDP (default port `24946`, e.g. LAN or Tailscale)

### 1. Set Up the Host PC

1. Install and launch **AnyRemote** on the Windows PC you want to control.
2. Open **Settings** (`Ctrl+,` or click **Settings** in the Launcher) and switch to the **Local Server** tab.
3. Under **System Service & Session**, enter your current Windows account password (account password, not Windows Hello PIN), click **Verify Credential**, then click **Configure & Enable Service** and approve the UAC prompt.
   - This installs and starts the `AnyRemoteServer` Windows service, enables loopback Remote Desktop, opens the UDP firewall rule, and registers the remote IME text service automatically.
4. Click **Turn On** to enter exclusive standby.
5. Under **Pair New Client Device**, click **Generate One-Time Code** (copy the `anyremote://pair?...` link or 12-character code) or **Export Pairing Bundle…** (`.anyremote.json`).

### 2. Connect from the Client PC

1. Install and launch **AnyRemote** on your client Windows PC.
2. Open **Settings → Remotes → Add Remote**:
   - **Pairing Code**: Paste the `anyremote://pair?...` link (or enter `host-ip:24946` + the 12-character code) and click **Pair & Connect**.
   - **Import Bundle / Identity File**: Select the exported `.anyremote.json` bundle and click **Save & Connect**.
3. Press **`Win+R`** (or click the AnyRemote tray icon) to open the Launcher, search any remote window or application, and press **`Enter`** to map it directly onto your desktop.

> [!TIP]
> You can launch AnyRemote minimized to the system tray using `anyremote-desktop.exe --background`, or enable **Start AnyRemote in background when signing in to Windows** under **Settings → General**.

---

## Full Desktop Mode & How to Exit

To open a full remote desktop, press **`Win+R`**, click the **`···`** menu on the remote header, and choose **Open Desktop**. AnyRemote places the fullscreen remote desktop on its own dedicated local Windows virtual desktop.

You can switch away from or exit Full Desktop mode at any time using any of the following:

| Action | How |
| --- | --- |
| **Top-Center Exit Bar** | On entry, a floating bar briefly appears at the top center. Afterward, hover or click the centered pull-tab at the top edge of the screen and click **Exit Desktop** (or **Launcher**). |
| **Keyboard: Show Bar / Launcher** | Press **`Ctrl+Alt+Home`** to expand the top exit bar (press again to open the Launcher). Works even if you disabled the global Launcher hotkey. |
| **Keyboard: Exit Immediately** | Press **`Ctrl+Alt+Pause`** (`Ctrl+Alt+Break`) to exit Full Desktop mode right away. |
| **Switch Local Virtual Desktop** | Press **`Win+Ctrl+←`** or **`Win+Ctrl+→`** to switch back to your local Windows desktop while keeping the remote desktop open on its dedicated virtual desktop. |
| **Launcher Remote Menu** | Press **`Win+R`**, click **`···`** next to the remote name, and click the **Exit Desktop** button next to **Focus Desktop** (or open any standalone app window to return to App Mode). |
| **Taskbar Right-Click** | Right-click the remote desktop icon on the Windows taskbar and choose **Exit Desktop**. |

Exiting Full Desktop mode returns you to your previous local virtual desktop and automatically restores the standalone remote app windows you had open before entering Full Desktop.

---

## Upgrading & Version Compatibility

- **Upgrading a Host PC**: After installing a newer version of AnyRemote on a Host PC, AnyRemote automatically checks whether the installed `AnyRemoteServer` binaries, configuration schema, or remote IME registration are behind the new app. When an update is needed, a badge appears on **Settings** and **Local Server**, and a one-click **Update Service** banner lets you upgrade via UAC while preserving your encrypted Windows credential, server identity, and paired devices.
- **Host ↔ Client Compatibility**:
  - If the Host and Client use incompatible wire protocol versions, AnyRemote halts automatic reconnect loops and shows an explicit version-mismatch notice in **Settings → Remotes**.
  - When both sides share the same protocol version but differ in app/host release version, AnyRemote connects normally and displays a non-blocking update hint in **Settings → Remotes** and the remote **`···`** menu.

---

## Building from Source

### Prerequisites

- **Rust** 1.90+ (`rustup`, MSVC toolchain)
- **Node.js** 22.12+ and **pnpm** 10.29.3
- **Visual Studio 2022 Build Tools** (Desktop development with C++ + CMake for vendored `libopus`)
- **WebView2 Runtime**

### Build a Complete Windows Release & Installer

The release script compiles all four Windows Host binaries (`anyremote-windows-host.exe`, `anyremote-windows-input-broker.exe`, `anyremote-windows-text-service.exe`, `anyremote_windows_text_tip.dll`), stages them as bundled resources, builds the React frontend, and produces both `anyremote-desktop.exe` and the NSIS installer:

```powershell
pnpm --dir apps/desktop install --frozen-lockfile

# Build x64 release + NSIS installer
./scripts/Build-WindowsRelease.ps1 -Arch x64

# Build ARM64 release + NSIS installer (requires aarch64-pc-windows-msvc target)
./scripts/Build-WindowsRelease.ps1 -Arch arm64
```

Pass `-SkipInstaller` if you only need `anyremote-desktop.exe` and staged host binaries without running NSIS packaging.

### Run Checks & Tests

```powershell
# Rust workspace (crates, Windows host, debug client, E2E pairing/revocation tests)
cargo fmt --all --check
cargo test --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings

# Desktop frontend & Tauri backend
pnpm --dir apps/desktop run check
pnpm --dir apps/desktop run test
pnpm --dir apps/desktop run screenshots   # Re-render README Launcher screenshots from live UI source
cargo fmt --manifest-path apps/desktop/src-tauri/Cargo.toml --check
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml --locked
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets --locked -- -D warnings
```

---

## Architecture & Reusable Rust Crates

AnyRemote's core Windows and protocol building blocks are organized as standalone MIT-licensed crates under `crates/`. See [docs/crates.md](docs/crates.md) for module boundaries and packaging checks (`./scripts/Test-PublicCratePackages.ps1`).

| Crate | Responsibility |
| --- | --- |
| [anyremote-windows-graphics](crates/anyremote-windows-graphics/) | Shared D3D11 device, owned GPU textures, color conversion, and alpha handling |
| [anyremote-windows-video](crates/anyremote-windows-video/) | Media Foundation H.264/HEVC encode/decode, stream epochs, keyframes, and bounded backpressure |
| [anyremote-windows-capture](crates/anyremote-windows-capture/) | Windows Graphics Capture (window & display) producing owned GPU frames |
| [anyremote-input](crates/anyremote-input/) | Raw keyboard/pointer synchronization and input lease ownership |
| [anyremote-text](crates/anyremote-text/) | UTF-16 text transactions, editing context, and strict composition sequencing |
| [anyremote-windows-text](crates/anyremote-windows-text/) | Asynchronous remote TSF composition, commit, caret geometry, and cleanup |
| [anyremote-windows-control](crates/anyremote-windows-control/) | Window lifecycle, WinEvent/geometry observation, and native input control |
| [anyremote-windows-session](crates/anyremote-windows-session/) | Windows logon session identity, WTS observation, and target-user process launch |
| [anyremote-windows-audio](crates/anyremote-windows-audio/) | Process-loopback app audio capture, default microphone capture, and event cancellation |
| [anyremote-windows-webauthn](crates/anyremote-windows-webauthn/) | Native Windows WebAuthn / Passkey creation, assertion, and cancellation |
| [anyremote-tmux](crates/anyremote-tmux/) | Linux tmux pane I/O, snapshots, and PTY attachment |

### Repository Layout

```text
anyremote/
  apps/                     Application layer (AGPL-3.0-only, commercial license available)
    desktop/                Tauri 2 + React + native Windows desktop client & Local Server UI
    windows-host/           Windows host runtime & AnyRemoteServer Windows Service
    debug-client/           Native Rust viewer engine, decoder pipeline & protocol CLI client
    windows-input-broker/   Privileged input helper for elevated / UIPI boundaries
    windows-text-service/   Remote TSF TIP DLL & registration CLI
    windows-exchange/       Bidirectional clipboard & file exchange worker
    windows-audio-render/   Opus audio playback & microphone capture
    windows-passkey/        WebAuthn / Passkey bridge
  crates/                   Reusable MIT-licensed Rust crates + internal AGPL-3.0 `anyremote-session`
  demos/                    Focused GPU video & Linux tmux terminal verification demos (MIT)
  docs/                     Architecture, protocol contracts, and design documentation
  scripts/                  Release packaging, verification, and test helper scripts
  tools/                    Internal application-layer media benchmarks (AGPL-3.0-only)
```

---

## License

AnyRemote uses a **dual-layer licensing model**:

- **Application Layer (`AGPL-3.0-only` + Commercial License)**: The AnyRemote desktop client, Windows Host service, companion apps under `apps/`, the internal protocol crate `crates/anyremote-session`, `tools/media-bench`, and official prebuilt releases are licensed under the **[GNU Affero General Public License v3.0 (AGPL-3.0-only)](LICENSE)**.
  - **Commercial Licensing**: If you wish to use, modify, integrate, white-label, or distribute AnyRemote's application layer in a proprietary or commercial product or service without complying with the AGPL-3.0 copyleft requirements, a separate commercial license is required. Please contact [@vilicvane](https://github.com/vilicvane) for commercial licensing inquiries.
- **Reusable Foundation Crates & Demos (`MIT`)**: The 11 standalone reusable crates under `crates/` (excluding internal `anyremote-session`), along with `demos/` and `experiments/`, remain licensed under the **MIT License** (see the `LICENSE` file in each crate or directory).
