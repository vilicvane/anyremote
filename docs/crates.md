# 可复用 crates

正式版 `main` 的独立 Rust workspace 采用 MIT。产品构建不读取 `research/`，基础库不互相依赖。当前没有执行 crates.io 发布。

| crate | 对应用层提供的能力 | 留给应用层的职责 |
| --- | --- | --- |
| `anyremote-windows-capture` | HWND / HMONITOR 的事件驱动 WGC、自有 GPU 帧、显式 CPU 读回、帧率配置及源关闭状态 | 窗口家族、DPI、会话、编码、显示、权限和 UAC 路由 |
| `anyremote-input` | 原始键盘消息解析、发送批次确认、失焦/重连屏障、鼠标按键所有权和失败释放保留 | 有序传输、接收端键盘状态和 OS 注入、坐标映射、权限及 IME |
| `anyremote-windows-audio` | 进程树音频、默认/指定麦克风、系统语音处理、事件取消和设备变化通知 | 编码、播放、虚拟麦克风、同步、网络缓冲与用户授权 |
| `anyremote-windows-webauthn` | 类型化创建/认证请求、原样 clientData、原生认证器选择、取消、原始结果字节 | 可信请求来源与 RP 策略、服务端签名验证、MS-RDPEWA、会话通道和产品代码签名 |
| `anyremote-tmux` | Linux 上的 tmux Control Mode、pane 输入输出与状态快照、tmux PTY 附着、明确 detach/reap | 认证、网络、控制端租约、终端渲染与完整状态恢复、布局与会话结束策略 |

## 命名与平台边界

Windows 原生实现使用 `anyremote-windows-*`，公开 API 中的 HWND、D3D11、WASAPI 与系统 WebAuthn 语义不隐含跨平台承诺。`anyremote-input` 保持平台无关，只提供输入状态和所有权模型；Win32 消息解析不调用 Windows API。

`anyremote-tmux` 按其实际能力命名，当前仍只在 Linux 导出 `linux` 模块。Control Mode 与 PTY 附着都围绕同一个 tmux socket/session：前者访问受管理 pane，后者转发完整 tmux 前端。`Pty` 只能由 tmux 附着获得，没有独立创建 PTY 或启动任意命令的公开入口，因此本次不拆通用 PTY 包，也不新增终端抽象层。

这些包尚未发布，重命名后使用新包名和 Rust crate 路径，不保留旧名转发包。Terminal Demo 仍叫 `anyremote-terminal-demo`；它的服务名、socket 名及协议标识属于演示程序，不随基础库重命名。

## 公共 API 约定

每个包有独立 metadata、MIT 文件、README、变更记录、rustdoc 和示例。公共条目缺文档会导致编译失败。当前版本为 0.1.0，尚未承诺稳定 API；后续不兼容修改提升 0.x minor，兼容修复提升 patch。发布前单独检查包名、版本和 crates.io 状态。

窗口、音频和认证仅在 Windows 导出运行接口；tmux 在 Linux 导出运行接口，使用调用方的 Tokio runtime 和系统 tmux；input 无平台依赖。Windows 目标为当前完整功能系统，未加入旧系统回退层。MSRV 声明为 Rust 1.88；workspace 锁定依赖供开发/CI 复现，公共库依赖仍使用兼容版本范围。

库不启动全局 runtime、不引入轮询计时器、不擅自启动提权助手、不改变设备默认设置。阻塞 API 明确标注，回调不承担未界定的后台队列。源关闭、设备变化、取消、输入同步失败与系统错误可由调用方区分；系统错误保留原始 HRESULT 和错误链。

捕获线程拥有 COM 生命周期，输出纹理自有；音频线程持有源进程句柄和取消事件；WebAuthn 操作持有请求字节和取消 ID；键盘通过批次号与 epoch 区分发送快照和后续意图。不得用 `Drop` 替代需要系统交互的输入释放或声称原生认证 UI 已取消。

WGC 捕获对象的创建线程还必须处理 Windows 消息。VM 对照中，仅用 channel 阻塞等待可以收到帧，却收不到源关闭；单独保留被捕获窗口的 UI 消息循环仍不足，捕获线程接入消息循环后关闭通知通过。无消息循环的测试还记录过 `GraphicsCapture.dll_unloaded` 异常退出，因此示例和 API 明确要求保持消息循环与资源释放次序。[WebRTC 的 WGC 测试也强调窗口消息循环对关闭事件的重要性](https://webrtc.googlesource.com/src/+/a05e955d17705b25691ef6cfc081f2e2ce921e4b/modules/desktop_capture/win/wgc_capturer_win_unittest.cc)；本项目对捕获线程的要求来自本轮 VM 对照。

## 其他预研模块的边界

| 模块 | 后续适合的拆分 | 本批未直接打包的原因 |
| --- | --- | --- |
| 编解码与渲染 | D3D11 图像/转换、Media Foundation 编解码、Opus 适配分别提供输入输出与背压接口 | 预研 GPU 层仍与 alpha sidecar、特定帧协议和 Demo 统计交叉依赖；不应通过复制整个 host 才能使用 |
| TSF 输入法 | 通用上下文/事务模型、Windows TIP 与安装宿主分开 | COM 注册、DLL 生命周期、跨权限 broker 和客户端事务仍混在实验 crate 中 |
| 会话与远程显示 | 会话控制库、WRDS provider 插件、IDD 驱动部署分别管理 | 驱动、签名和安装器不是普通应用层 rlib，仍有已记录的 RDP 接管限制 |
| 窗口状态/弹层 | 发现与事件模型独立于捕获；适配和焦点控制由宿主协调 | 需要先确定正式版多顶层窗口和 APP/桌面视图生命周期 |
| QUIC | 复用 Quinn，应用层只抽象所需通道语义 | 预研同步适配器自带全局 runtime、固定 ALPN、证书名和每 APP 连接约定，不直接作为公共 API |
| 文件/剪贴板与协议 | 消息模型、文件接收状态机和 Windows 剪贴板适配分开 | 预研代码含固定实验限额、同步应答和磁盘 staging 策略，需要结合正式数据通道设计 |

这些是后续抽取边界，不是已实现的占位 crate。预研仍可运行和查阅，未把它的旧协议作为正式版兼容负担。基础库应被独立示例或应用实际调用后，再按依赖顺序继续拆分。

## 验证入口

```powershell
cargo fmt --all --check
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo clippy --workspace --all-targets -- -D warnings
$env:RUSTDOCFLAGS = '-D warnings'
cargo doc --workspace --no-deps
cargo package --workspace --exclude anyremote-terminal-demo --locked
```

普通检查不录制麦克风、不抓取用户窗口、不显示认证选择器。捕获真实像素测试只在 `ANYREMOTE-LAB` 活动桌面运行，创建并关闭自己的窗口；验证池关闭后帧仍可读，以及缩放后的完整尺寸与颜色。隐藏但未激活的 Windows desktop 曾返回零尺寸，不能作为该测试的替代环境。

WebAuthn 的历史真实 Hello/1Password 成功属于预研证据；本批自动检查不冒充新库的完整认证验收。音频实际设备变化、麦克风信号和默认设备切换也需要结合后续应用验收，单元测试只证明取消与错误分类等限定行为。

## 本批验证记录（2026-10-09）

- Windows Rust 1.98.1：22 项单元/公开 API 测试、4 项文档示例检查通过。两个真实平台测试默认忽略，单独放到实验 VM 执行。
- `ANYREMOTE-LAB`：窗口捕获、缩放后新增区域的像素、源关闭通知、自有 GPU 帧在窗口和捕获对象关闭后读回通过；进程音频的初始化、提前取消、重新打开和目标进程退出通过。测试只操作自有测试窗口/进程，结束后确认无残留测试进程。
- Rust 1.88 的全部 target 编译、严格 Clippy、rustdoc 和四个包解包后的独立构建通过。CI 已包含 Windows 检查、最低 Rust 版本以及 Linux 可移植模块检查；本地尚未执行 Linux 检查。
- 本机证据保存在忽略目录 `artifacts/crates-20261009/`，包括 `capture-vm-resize-test.json` 与 `audio-vm-test.json`。库与示例不依赖这些文件。

这些结果确认了抽取后已覆盖的资源和状态语义，不能替代后续产品中的编码、传输、真实认证、麦克风信号和完整 APP/桌面切换验收。

## 包重命名验证（2026-10-13）

- Windows workspace 的全部 target 测试、文档示例、严格 Clippy、严格 rustdoc、Rust 1.88 编译及五个公共包的打包后独立构建通过。
- Linux workspace 测试和严格 Clippy 通过，包含隔离 tmux server 上的 pane 输入/快照与 detach/reap 集成测试；`anyremote-tmux` 打包后在 Linux 独立构建通过。
- 独立消费者 `experiments/shell-preview` 的全部 target 编译、严格 Clippy、无默认 feature 构建和研究快照导出脚本的依赖过滤检查通过。两个 lockfile 没有升级外部依赖。
- 修正捕获测试的 crate 文档与平台条件属性顺序，使非 Windows 构建继续满足 `missing_docs`。本次没有重跑需要实验 VM 的 Windows 捕获/音频设备测试，也没有执行真实认证或重新导出预研快照。
