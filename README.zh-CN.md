# AnyRemote

[English](README.md) | 简体中文

**让远端应用，像本机窗口一样近在手边。**

AnyRemote 是一个使用 Rust 开发的 Windows 应用级远程桌面系统。与传统把所有操作关在一个整屏远程窗口里不同，AnyRemote 可以把远端 Windows 上的单个应用直接映射为本机原生顶层窗口——拥有独立的任务栏图标与分组、实时悬停预览、本机输入法、进程级音频、剪贴板、远端托盘图标、系统通知与通行密钥（Passkey）；同时随时支持在同一会话中一键切换到完整远程桌面视图。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/launcher-zh-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/launcher-zh-light.png" />
    <img alt="AnyRemote 启动器界面" src="docs/assets/launcher-zh-dark.png" width="840" />
  </picture>
</p>

---

## 核心特性

- **原生应用级窗口映射**
  - 通过全局启动器（默认 `Win+R`，可在设置中自定义或禁用）快速搜索远端窗口或启动远端应用。
  - 每个远端应用在本机呈现为独立顶层窗口，拥有独立任务栏分组、高清原应用图标与远端配色角标、任务栏实时预览与后台提醒闪烁。
  - 完整同步系统标题栏、自绘标题栏拖动与缩放命中、最小化/最大化/还原、无边框全屏，以及右键菜单与有主浮层窗口。
  - 支持按需映射远端系统托盘图标、同步 Windows Toast 通知，以及任务栏 SMTC 媒体播放控制。
- **无缝整桌面模式**
  - 随时在独立的本机 Windows 虚拟桌面中全屏打开远端任意显示器，保持同一远端会话不断线。
  - 应用模式与整桌面模式自由切换；退出整桌面后自动回到原虚拟桌面，并恢复进入前已映射的应用窗口。
- **低延迟 QUIC + GPU 硬件编解码与音频**
  - 基于 D3D11 与 Media Foundation 的硬件 H.264/HEVC 编解码管线，支持自动软件回退。
  - 基于 Opus（`48 kHz / 10 ms`）的进程级远端应用音频传输，并支持按需开启本机麦克风转发。
- **原始输入、本机输入法、剪贴板与通行密钥**
  - 尽量保留原始键鼠、触控与触控笔语义，明确处理持键、失焦、断连与重连状态。
  - 通过远端 TSF 文本服务（TIP）让本机中文/CJK 输入法候选框直接跟随远端光标位置原生输入。
  - 支持双向自动剪贴板同步、文件拖拽传输，以及 Windows 原生 WebAuthn / Passkey 转发。
- **无感独占型 Windows 系统服务（`AnyRemoteServer`）**
  - 以常驻 Windows 系统服务运行，基于原生回环 RDP 独占虚拟会话：空闲待命时不点亮也不干扰宿主机物理屏幕，已授权控制端接入时自动唤醒，本机物理接管控制台时平滑让出。
- **双向 TLS 安全认证与便捷配对**
  - 全部控制与媒体通道基于 QUIC 双向 TLS（mTLS）加密认证。
  - 支持 5 分钟有效期 12 位一次性配对码（`anyremote://pair?...`）或单文件配对包（`.anyremote.json`），随时即时吊销已授权设备。
  - 宿主机 Windows 登录凭据通过本机作用域 DPAPI 加密保存在受 ACL 保护的 `ProgramData` 目录中，不以明文落盘。
- **原生双语界面**：内置简体中文与 English，默认自动跟随系统语言。

---

## 快速上手

### 下载安装

预编译的 Windows 发布包（已同时内置桌面客户端与全部宿主机服务二进制文件）可在 [GitHub Releases](https://github.com/vilicvane/anyremote/releases) 直接下载：

- **Windows x64**：`anyremote-windows-x64-setup.exe`（NSIS 安装包）或 `anyremote-windows-x64-portable.zip`（便携压缩包）
- **Windows ARM64**：`anyremote-windows-arm64-setup.exe`（NSIS 安装包，适用于 Surface Pro 11 等设备）或 `anyremote-windows-arm64-portable.zip`（便携压缩包）

`main` 分支每次代码变更会自动刷新 `latest` 滚动构建；推送 `v*` 标签会自动创建版本草稿发布并附带 `SHA256SUMS.txt` 校验文件。

### 环境要求

- **Windows 10 / 11**（`x64` 或 `arm64`）
- **被控端（宿主机）**：Windows 专业版 / 企业版 / 教育版（独占虚拟会话需要系统自带的远程桌面服务 `TermService`）
- **控制端（客户端）**：任意版本 Windows 10 / 11，需安装 Microsoft Edge WebView2 Runtime（Windows 11 默认内置）
- 两端之间 UDP 互通（默认端口 `24946`，支持局域网或 Tailscale 等组网环境）

### 1. 配置被控端（宿主机）

1. 在需要被远程控制的 Windows 电脑上安装并打开 **AnyRemote**。
2. 进入 **设置**（按 `Ctrl+,` 或点击启动器右上角「设置」），切换到 **本机被控** 标签页。
3. 在 **系统服务与独占会话** 中输入当前 Windows 账户的登录密码（注意是账户密码，而非 Windows Hello PIN），可先点击 **验证凭据**，再点击 **配置并启用系统服务** 并通过 UAC 管理员授权。
   - 该步骤会自动安装并启动 `AnyRemoteServer` 系统服务、启用本地远程桌面连接、放行 UDP 防火墙规则，并自动注册远端输入法（TSF TIP）组件。
4. 点击 **开启被控** 进入独占待命状态。
5. 在 **配对新控制设备** 中点击 **生成一次性配对码**（复制 `anyremote://pair?...` 配对链接或 12 位配对码），或点击 **导出单文件配对包…**（`.anyremote.json`）。

### 2. 在控制端（客户端）连接

1. 在本地 Windows 电脑上安装并打开 **AnyRemote**。
2. 打开 **设置 → 远端连接 → 添加远端**：
   - **配对码连接**：粘贴 `anyremote://pair?...` 链接（或填写 `宿主机IP:24946` 与 12 位配对码），点击 **配对并连接**。
   - **导入配对包 / 身份文件**：选择导出的 `.anyremote.json` 文件，点击 **保存并连接**。
3. 按 **`Win+R`**（或左键点击托盘图标）唤起启动器，搜索远端窗口或应用，按 **`Enter`** 即可映射到本机桌面。

> [!TIP]
> 使用 `anyremote-desktop.exe --background` 可静默启动到系统托盘；也可以在 **设置 → 通用** 中开启「登录 Windows 后自动在后台启动 AnyRemote」。

---

## 整桌面模式与退出方式

按下 **`Win+R`** 唤起启动器，点击目标远端分组标题右侧的 **`···`** 菜单，选择 **打开桌面** 即可进入全屏远程桌面。AnyRemote 会为该远端分配一个独立的本机 Windows 虚拟桌面来承载整桌面视图。

进入整桌面后，可通过以下任意方式切回本机或退出整桌面模式：

| 操作 | 方式 |
| --- | --- |
| **顶部居中退出栏** | 刚进入整桌面时，屏幕顶部中央会自动浮现退出栏（4 秒后自动收起为居中细条）。之后随时将鼠标移至或点击顶部中央细条，即可点击 **退出桌面** 或 **启动器**。 |
| **快捷键：唤出退出栏 / 启动器** | 按 **`Ctrl+Alt+Home`** 展开顶部退出栏（已展开时再按一次可直接唤起启动器）。即使禁用了全局启动器快捷键也始终可用。 |
| **快捷键：立即退出整桌面** | 按 **`Ctrl+Alt+Pause`**（`Ctrl+Alt+Break`）直接退出整桌面模式。 |
| **切换本机虚拟桌面（不关闭）** | 按 **`Win+Ctrl+←`** 或 **`Win+Ctrl+→`** 切回本机桌面，远端整桌面继续在专用虚拟桌面中保持在线。 |
| **通过启动器远端菜单退出** | 按 **`Win+R`**，点击远端右侧 **`···`**，直接点击「聚焦桌面」旁的 **退出桌面** 按钮（或直接选择任意独立应用窗口自动切回应用模式）。 |
| **任务栏右键菜单** | 右键点击任务栏上的远端桌面图标，选择 **退出桌面**。 |

退出整桌面后，客户端会自动切回进入前的本机虚拟桌面，并恢复此前已映射的独立远端应用窗口。

---

## 升级与版本兼容性提示

- **宿主机升级后更新服务与配置**：当宿主机安装新版 AnyRemote 后，客户端会自动比对已安装的 `AnyRemoteServer` 服务程序、配置结构版本及远端输入法注册状态。若检测到滞后，**设置** 按钮与 **本机被控** 标签页会显示提示圆点，并在 **本机被控** 顶部展示一键 **立即更新服务** 横幅——授权 UAC 后即可完成平滑升级，保留原有加密凭据、服务器身份与已配对设备。
- **宿主机与客户端版本兼容性提示**：
  - 若两端通信协议版本不兼容，客户端会停止后台无效重连，并在 **设置 → 远端连接** 明确提示协议版本不兼容及升级指引。
  - 若协议版本一致但宿主机与客户端发布版本存在新旧差异，仍可正常连接，同时会在 **设置 → 远端连接** 与远端 **`···`** 菜单展示非阻塞兼容性更新提示。

---

## 从源码构建

### 构建依赖

- **Rust** 1.90+（`rustup`，MSVC 工具链）
- **Node.js** 22.12+ 与 **pnpm** 10.29.3
- **Visual Studio 2022 Build Tools**（使用 C++ 的桌面开发组件，并包含用于静态编译 `libopus` 的 CMake）
- **WebView2 Runtime**

### 一键打包完整 Windows 发布版与安装包

发布脚本会自动编译全部 4 个 Windows 宿主机二进制文件（`anyremote-windows-host.exe`、`anyremote-windows-input-broker.exe`、`anyremote-windows-text-service.exe`、`anyremote_windows_text_tip.dll`），打包进桌面端资源目录，编译前端并生成 `anyremote-desktop.exe` 及 NSIS 安装包：

```powershell
pnpm --dir apps/desktop install --frozen-lockfile

# 构建 x64 发布版与 NSIS 安装包
./scripts/Build-WindowsRelease.ps1 -Arch x64

# 构建 ARM64 发布版与 NSIS 安装包（需先安装 aarch64-pc-windows-msvc 目标）
./scripts/Build-WindowsRelease.ps1 -Arch arm64
```

如仅需生成 `anyremote-desktop.exe` 与宿主机二进制而跳过 NSIS 打包，可附加 `-SkipInstaller`。

### 运行检查与测试

```powershell
# Rust workspace（全部基础 crates、Windows Host、调试客户端及配对/吊销 E2E 测试）
cargo fmt --all --check
cargo test --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings

# 桌面端前端与 Tauri 后端
pnpm --dir apps/desktop run check
pnpm --dir apps/desktop run test
pnpm --dir apps/desktop run screenshots   # 从真实前端组件重新渲染 README 启动器截图
cargo fmt --manifest-path apps/desktop/src-tauri/Cargo.toml --check
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml --locked
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets --locked -- -D warnings
```

---

## 架构与可复用 Rust Crates

底层 Windows 能力与协议基础模块按独立公共 crate 标准组织在 `crates/` 下，采用 MIT 许可证。模块边界与打包校验见 [docs/crates.md](docs/crates.md)（校验脚本：`./scripts/Test-PublicCratePackages.ps1`）。

| Crate | 职责 |
| --- | --- |
| [anyremote-windows-graphics](crates/anyremote-windows-graphics/) | 共享 D3D11 设备、自有 GPU 图像、颜色转换与透明度处理 |
| [anyremote-windows-video](crates/anyremote-windows-video/) | Media Foundation H.264/HEVC 编解码、流换代、关键帧与有界背压 |
| [anyremote-windows-capture](crates/anyremote-windows-capture/) | Windows Graphics Capture 窗口/显示器捕获与自有 GPU 帧 |
| [anyremote-input](crates/anyremote-input/) | 原始键鼠输入同步与输入租约所有权 |
| [anyremote-text](crates/anyremote-text/) | UTF-16 文本事务、编辑上下文与严格组词序号 |
| [anyremote-windows-text](crates/anyremote-windows-text/) | 异步远端 TSF 组词、提交、光标几何与清理 |
| [anyremote-windows-control](crates/anyremote-windows-control/) | 窗口生命周期、WinEvent/几何观测与原生输入控制 |
| [anyremote-windows-session](crates/anyremote-windows-session/) | Windows 登录会话强身份、WTS 事件观测与目标用户进程启动 |
| [anyremote-windows-audio](crates/anyremote-windows-audio/) | 进程回环应用音频采集、默认麦克风与事件取消 |
| [anyremote-windows-webauthn](crates/anyremote-windows-webauthn/) | Windows 原生 WebAuthn / Passkey 创建、认证与取消 |
| [anyremote-tmux](crates/anyremote-tmux/) | Linux tmux pane 输入输出、状态快照与 PTY 附着 |

### 目录结构

```text
anyremote/
  apps/                     应用层（AGPL-3.0-only，支持商业授权）
    desktop/                Tauri 2 + React 桌面客户端与本机被控配置界面
    windows-host/           Windows 宿主机运行时与 AnyRemoteServer 系统服务
    debug-client/           原生 Rust 映射视图引擎、解码管线与协议调试客户端
    windows-input-broker/   面向高权限/UIPI 边界的受控输入代理
    windows-text-service/   远端 TSF TIP DLL 与注册工具
    windows-exchange/       双向剪贴板与文件交换服务
    windows-audio-render/   Opus 音频渲染与麦克风采集
    windows-passkey/        WebAuthn / Passkey 桥接
  crates/                   独立可复用的 MIT Rust 基础库及内部 AGPL-3.0 `anyremote-session`
  demos/                    GPU 视频回环与 Linux tmux 终端验证 Demo（MIT）
  docs/                     架构说明、接入契约与设计文档
  scripts/                  发布打包、验证与自动化测试脚本
  tools/                    应用层内部媒体压测工具（AGPL-3.0-only）
```

---

## 许可证

AnyRemote 采用**双层授权**：

- **应用层（`AGPL-3.0-only` + 商业授权）**：桌面客户端、Windows 宿主机服务及 `apps/` 下的配套程序、内部协议包 `crates/anyremote-session`、`tools/media-bench` 以及官方预编译发布包采用 **[GNU Affero General Public License v3.0（AGPL-3.0-only）](LICENSE)** 开源。
  - **商业授权提示**：如果你希望在专有/闭源商业产品或商业服务中使用、修改、集成、贴牌或分发 AnyRemote 应用层代码，且不希望受 AGPL-3.0 开源传染条款约束，请另行获取商业授权。商业授权请联系 [@vilicvane](https://github.com/vilicvane)。
- **可复用基础库与演示程序（`MIT`）**：`crates/` 下 11 个独立可复用的基础 crate（不含内部 `anyremote-session`），以及 `demos/` 与 `experiments/` 继续保持 **MIT 许可证**（详见各目录内的 `LICENSE` 文件）。
