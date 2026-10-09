# AnyRemote：Windows APP 远程交互预研

本分支为 `research/windows-app-remoting`，保留预研实现与历史；正式版在同一远端的 `main` 分支独立开发。本机目录和实验数据的位置见 [工作目录说明](docs/workspace-layout.md)。

本项目目前是 Rust 实验工具，用于验证单 APP 窗口采集、关联弹窗、输入投递和 Windows 会话边界。目标是主机无显示器或锁屏时仍能远程使用 APP，解锁后继续操作同一实例的原生窗口，并支持经过授权的 UAC 操作。

当前方案的已知限制：在已测试的 Windows 版本上，同一登录会话一旦由 AnyRemote 的自定义协议 provider 接管，退出 AnyRemote 或返回本机后仍不能由普通 RDP 接管。原 APP 可以继续在本机或 AnyRemote 中使用；注销会话会结束这些 APP。2026-10-09 已将此项记录为当前方案的 limitation，不再列作原因未明的待验证项。这不等于所有其他远程桌面方案都不可用，也不代表已经满足原先保留同实例、与 RDP 交替使用的目标。见 [交接排查](docs/rdp-session-handoff-investigation.md)。

当前能力、剩余验证和已知缺口的汇总见 [验证状态](docs/validation-status.md)。下文保留各轮实验记录，其中早期的“尚未实现／待验收”应结合后续结果阅读。

当前实测、证据与方案判断见 [Windows 预研记录](docs/windows-prestudy.md)。已实现 Rust 单 APP 客户端，并在 Windows 11 Pro build 26300 用自定义 provider + remote IDD 接管原会话，验证锁屏接入、交互和正常断开后的本机恢复。2026-10-06 已接入 [QUIC 网络 Demo](docs/quic-demo.md)，并完成主机与 VM 之间的 UDP 网络验证；真实公网和完整产品生命周期仍待验收。

## 单 APP 客户端演示

QUIC 入口为服务端 `--listen / --tls-cert / --tls-key`、客户端 `--connect / --server-cert`，继续使用会话 token。网络模式默认 60 fps、H.264 目标 12 Mbps，以及按 RTT 调整的有限帧窗口。窗口、弹层、DPI、IME、原生认证转发均已通过网络回归，音频和麦克风另有确定信号验证。当前音频仍走可靠流；本轮主机没有音频端点，VM 也回退到软件编码，因此尚未验收本轮真人通话与 GPU 性能。[运行方法、证据与限制](docs/quic-demo.md)

2026-10-05 已接入默认通信麦克风转发，启动时关闭，使用 Opus 发送到 VM 虚拟录音设备；确定信号、静音、重启和断连实测见 [麦克风](docs/microphone.md)。同日接入 Edge 官方 WebAuthn 代理与 Host Windows 认证入口；能力查询及错误返回已通过真实连接验证，真实认证器的签名验证仍待用户配合，范围见 [Passkey 转发](docs/passkey.md)。

最新 v17 补齐五按钮、双向滚轮、透明弹窗和模态窗口间的输入交接；真实 Edge 的右键菜单、文件对话框、侧键导航与 remote IDD 下的 192 DPI／4K 交互已验证。[本轮实现与边界](docs/windows-prestudy.md#通用鼠标透明弹窗与模态交接v172026-10-03) 演示产物使用 `target/checkpoint-v17/release`；之前的一次断连清理停滞未在本轮复现，仍保留为未解决项。

2026-10-01 已在 Windows 11 Pro 客机验证：WGC 捕获指定 HWND 的客户区，经过 Hyper-V Socket 传到宿主机原生客户端，再通过同一连接把点击、普通按键和 Unicode 输入事件交回客机的 SendInput。源 APP 始终为同一 PID/HWND；自动验收的画面输入计数为 `0 → 1 → 2 → 3`，用户也已实际确认客户端的鼠标和键盘可用。[自动验收](artifacts/app-demo-20261001-01/self-test-02/self-test.json)

当前实验环境中的客机 APP host 保持运行时，可以打开客户端：

```powershell
.\scripts\Show-LabAppClient.ps1
```

第二版已换成原生文本编辑框，并加入连续鼠标移动、客户端系统光标和本地输入法处理。WGC 不再把鼠标指针画进视频帧；客户端立即移动本地指针，远端回传标准指针形状。2026-10-01 自动实测已确认按钮区域的箭头、编辑框的文本光标，以及实际插入 `AnyRemote 中文输入`、退格和插入位置同步。[交互回执](artifacts/app-demo-20261001-02/exercise-04/exercise.json) · [客机编辑框原始状态](artifacts/app-demo-20261001-02/fixture-after-exercise-exact.json)

输入法在客户端组词、显示候选框，确认后发送 Unicode；候选框位置按远端插入位置映射。用户已实际确认操作可用，客户端记录了 11 次输入法提交、26 个 UTF-16 单元，无输入拒绝或丢弃；这是本机输入法与原生 EDIT 的验证，不代表所有输入法或应用。[手工操作记录](artifacts/app-demo-20261001-02/viewer-status-user-confirmed.json) 自定义/隐藏指针、鼠标离开后的远端悬停、长文本提交事务和通用 APP 插入位置识别仍未完成；后台窗口激活也存在已记录的前台限制。

第三版针对用户反馈的闪烁和按钮没有按压效果作了修复：客户端在内存中合成完整画面后一次显示，只在内容改变时重绘；真实左键按下、移动、松开分别传递。按钮按住时的原生状态和画面、松开后的 Clear 动作、拖动选择文字都已实测；取消与断连会结束按压，未误触发 Clear。76 项测试、格式和 Clippy 检查通过，用户已确认闪烁和按钮按压反馈两个问题都已消失。[按住画面](artifacts/app-demo-20261001-03/exercise-20261001T124500635Z-377722e4/event-004.png) · [松开画面](artifacts/app-demo-20261001-03/exercise-20261001T124500635Z-377722e4/event-005.png) · [实验状态](artifacts/app-demo-20261001-03/status.json)

第四版保留本机输入法候选栏，增加远端字体元数据与客户端组词文字绘制。客机原生 EDIT 已实际回传 Segoe UI、约 18.67 像素 EM、400 字重及黑字白底；客户端在原尺寸下取整为 19 像素，与 fixture 字体设置相符。此批保持 v3 原 APP 的 PID/HWND，未重新创建文本窗口。用户已实际反馈外观没有明显问题，记录了 9 次 IME 提交、43 个 UTF-16 单元，输入拒绝与丢弃均为 0。[字体实测](artifacts/app-demo-20261001-04/text-style-probe-live/text-style-probe.json) · [用户确认状态](artifacts/app-demo-20261001-04/status.json) 字体提供器不支持的应用使用近似样式；精确基线、跨行排版和复杂文字整形仍有边界。

键盘现在转发窗口收到的原始按下/松开、扫描码、扩展位、左右修饰键和重复次数，由远端 APP 解释组合；本机 IME 提交继续使用 Unicode。每个连接维护自己实际按下的键，按请求核对状态，并在失焦、断连或队列异常时重置，不自动补造按下。v6 已实测 Ctrl+A、Shift 选择、连续重复、左右 Ctrl、按住时断连和约 5 秒无请求后的释放；旧 epoch 事件不会改动新 epoch 的持键状态。[状态协议与边界](docs/windows-prestudy.md#原始键盘事件与状态管理v62026-10-01) 普通 EDIT 自身缺少 Ctrl+A，因此演示 APP 也加入了标准全选命令；协议没有按快捷键逐项特判。跨端剪贴板、键盘布局/切换状态同步及本地与远程同时按同一键的来源隔离仍未实现。

第七版改为事件驱动：WGC 到帧后主动推送，输入与画面独立传送，客户端收到变化才通知窗口重绘；没有固定帧率或周期性画面轮询。连续 Unicode 作为一批调用 SendInput，完整校验紧邻注入执行。相同 APP、尺寸和测试文字的各 30 次实测中，从发送整段文字到收到完整字形像素的中位数由 **160.19 ms 降至 34.63 ms**，p95 由 **174.86 ms 降至 47.24 ms**。这是自动 Unicode 输入到图像接收的结果，未包含真实 IME 选词、客户端绘制或显示器扫描输出。[v6 基线](artifacts/app-demo-20261001-07/latency-v6/latency.json) · [v7 结果](artifacts/app-demo-20261001-07/latency-v7-final/latency.json) · [测量方法与边界](docs/windows-prestudy.md#事件驱动与完整字形延迟v72026-10-01)

随后通过真实 GUI 的文字队列完成 10 轮验证：从提交入口到完整字形所在画面完成 BitBlt，中位数 **38.94 ms**、p95 **55.94 ms**，每轮均有完整像素证据且没有诊断丢失。自动工具走同一 Unicode 提交路径，但没有操作真实 IME 候选栏；BitBlt 返回也不代表显示器已完成扫描输出。[GUI 绘制测量](artifacts/app-demo-20261001-07/latency-gui-final/latency.json)

最初的交互演示传输原始 BGRA；当前视频路径见下文。Hyper-V Socket 用于本机 VM 验证，无需 VM 网卡，也不使用 RDP。客户端和客机端都使用普通用户令牌。输入按固定 PID/HWND、画面几何代际、实际窗口尺寸、前台和遮挡情况校验，锁屏或安全桌面期间明确暂停。持键或按住鼠标时保留存活检测和超时释放；空闲时没有这个周期心跳。

源窗口部分移出屏幕后，WGC 可捕获的像素可能超出系统鼠标可达区域。v7 已验证在显式点击时最小平移同一窗口、完成原生 Clear 操作，并在断连后恢复位置；源 PID/HWND 不变。v8 已实现视口尺寸适配：客户端报告可用物理尺寸和 DPI，主机按实际窗口 DPI 换算客户区，遵守 APP 尺寸约束与工作区，并在断连后有条件恢复。每次布局建立新的画面几何代际，必须收到匹配的新图才能继续指针输入；尺寸 A→B→A 也会拒绝旧坐标。

视口请求 144 DPI、远端实际仍为 96 DPI 时，主机只调整对应的 DIP 空间范围并回报 `dpi_mismatch`，由客户端缩放图像。已有匹配 DPI 的显示器时可尝试移动原生窗口，由 Windows 和 APP 处理真实 DPI 变化；实现不更改全局缩放，也不伪造 DPI 消息。v8 已在 VM 同一实例验证尺寸约束、旧坐标拒绝、原生字体随真实 96→120→96 DPI 重建、普通与最大化状态恢复，以及断开时保留本机新调整。任意 DPI、多显示器及第三方 APP 兼容性尚未全部验证。实测、恢复边界及必要超时见 [位置与 DPI 研究](docs/window-placement-dpi.md)。

服务入口：`anyremote-app-host --hwnd ... --pid ... --service ... --token-file ... --out ...`；客户端入口：`anyremote-app-client --vm ... --service ... --token-file ... --out ...`。会话 token 不写入日志。`scripts/Set-LabAppChannel.ps1` 登记专用 Hyper-V Socket GUID，结束全部演示后可在提权 PowerShell 中使用 `-Mode Remove` 清理；该脚本不更改 RDP 配置。

2026-10-02 的虚拟显示器实验验证了真实 144/192 DPI：在 VM 临时安装签名 IDD，通过 Rust 工具动态创建 3840×2160 扩展屏；同一个 APP 从原屏 96 DPI 移入后，字体 EM 从 19 像素重绘为 29/38 像素，客户端收到原生 1200×750 / 1600×1000 图像。原屏始终保持 1024×768、96 DPI。修复了跨屏恢复时高 DPI 最小尺寸阻止返回原屏的问题，普通和最大化状态恢复均通过。显示器移除后的系统重排、重建后的编号/模式变化仍需纳入产品生命周期管理；驱动及临时证书已从 VM 清理。[实验结果与限制](docs/window-placement-dpi.md#v9-虚拟显示器实测2026-10-02)

[UAC 控制实验](docs/uac-control.md) 已在宿主机和 Windows 11 Pro 客机验证临时 SYSTEM 服务、同会话 Winlogon 助手、真实提示捕获、详情展开、Escape 取消，以及批准固定诊断程序后实际以高完整性运行。宿主机 UAC 会打断用户桌面，须事先说明并确认操作时机；已获授权的 VM 实验批次内，客机 UAC 可按已确认范围自主执行，无须逐次重新请求许可。

[锁屏输入实验](docs/lock-input.md) 已完成完整补测：三组锁屏 F24 均未抵达原 APP，SendInput 返回依次为 2、0、0；锁屏前后四组均有回执和像素确认。锁屏采集继续，但普通用户进程的全局输入路径不满足本机锁屏操控原 APP 的要求。

两条路径都已取得实测结果：普通虚拟屏完成自动 100%→150%→200% 原生 DPI 切换和撤屏后的窗口恢复；v11 自定义 provider + remote IDD 完成凭据验证、原 Session/PID/HWND 接管、单 APP 画面/鼠标/原始 Ctrl+A/文字交互，以及正常断开后的 console 恢复。锁屏接入后，经客户端 Clear 点击也实际到达原 APP。传输使用我们自己的 Hyper-V Socket 协议，没有使用 RDP wire protocol。[DPI 实验与限制](docs/window-placement-dpi.md#v10-自动缩放与恢复事务2026-10-02) · [v11 会话证据与边界](docs/windows-prestudy.md#v11-远程会话接管与最小客户端2026-10-02)

在当前已准备好的 VM 和控制器上运行 `./scripts/Start-LabSessionClient.ps1`，会打开 **AnyRemote - Remote Session**，默认以 800×500 DIP 展示并将客户端所在显示器的 DPI 同步到 remote IDD。宿主机 200% 时，远端同一 APP 原生绘制 1600×1000；传回图像按 1:1 显示。`-ContentScalePercent 100` 可显式测试 100%，`-ValidationProbe` 在同一连接内自动验证多次 DPI 切换、文字与旧坐标拒绝。v12 已核对真实 96/144/192 DPI、原生字体重建和正常断开后的窗口/DPI 精确恢复。[v12 实测](docs/window-placement-dpi.md#v12-客户端同步远程会话-dpi2026-10-02)

关闭客户端触发会话接回和配置恢复；一次实验最长一小时。此版本仍使用固定测试账号和已启动的 APP helper。断开后会接回可交互 console，尚未实现原锁态恢复；会话路径上的 UAC、异常恢复、普通 Windows 版本覆盖和与 RDP 的交替使用需要后续验收。

首批实验已完成。专用 Hyper-V VM 使用固定 4 GiB 内存、4 vCPU、无网络配置；客机取消与批准两轮 UAC 均通过，活跃提示期间未借助人手或 Hyper-V 输入。注册、模块和临时任务清理已核验，客机策略及依赖服务配置已恢复。该批次 VM 于 **10:19:12 UTC 确认状态为 Saved**，控制器于 **10:19:35 UTC 退出**；之后已恢复运行，用于上面的交互演示。主机 TermService 未改动。[首批状态与证据索引](artifacts/lab-validation-20261001-01/status.json)

v13 已将无边框拖动接入演示客户端：`./scripts/Start-LabFramelessDemo.ps1` 打开三个可切换例子，分别验证 HTCAPTION、客户区发起系统移动、APP 自行移动。前两种由客户端本机接管，第三种保留原始位移并跟随 APP 的实际位置。固定锚点、手势身份、原生 Escape 取消和远端按键释放已有实测；第三方 APP 尚未验收。[研究、运行方法与证据](docs/window-placement-dpi.md#v13-客户端演示)

第三方补测已通过 Notepad++ 的中英文编辑/保存，以及 Edge 的输入、页面提交、真实 144/192 DPI 和精确客户区尺寸。修正了 Chromium 自绘标题栏导致的尺寸偏差。客户端右下角可切换 **Hide frame / Show frame**，也可用 `--frameless` 启动。Notepad++ 的 system-aware 缩放、非客户区菜单和独立弹窗仍有明确限制。[第三方实测与试用入口](docs/window-placement-dpi.md#第三方-app-补测与客户端外框2026-10-02)

v15 将窗口状态与客户端边框分开：最大化使用本机可用内容尺寸，最小化进入本机任务栏，还原保留普通位置/尺寸；标准标题映射到本机，后续可复用于 RemoteAny 自绘边框。Edge 与 Notepad++ 的两组 15 项 GUI 状态检查及拖拽还原通过。原生最大化约束依赖显式加载到选定 APP 线程的实验 DLL，当前只验收 x64 普通应用。[实现、证据与兼容边界](docs/window-placement-dpi.md#v15-窗口状态与客户端边框2026-10-02)

2026-10-03 根据手动反馈，修复了首次 DPI 请求失败后阻塞窗口状态同步的问题，并在专用远程会话首次连接、从最小化恢复时抬起选定 APP，避免 Edge 被完全遮挡后不绘制页面。普通客户端在主机隐藏桌面完成按钮状态回归，DPI 往返和页面内容另有像素验证；未使用主机当前桌面的输入。多窗口层级同步仍待实现。[失败原因、补测和限制](docs/window-placement-dpi.md#手动反馈后的失败路径修复2026-10-03)

Edge 输入法定位现通过异步 MSAA caret 补充原生光标接口，移除了以最后点击位置作为组词锚点的回退，并修正 Chromium 子窗口的字体识别。三档 DPI、不同点击位置及组合期间 Home/End 更新已有自动验证；系统候选栏继续使用本机输入法。[定位修复与验证边界](docs/windows-prestudy.md#edge-输入法位置补测2026-10-03)

## 构建

2026-10-05 已贯通 WGC → GPU 颜色转换 → 硬件 H.264 → GPU 解码 → DirectComposition，并将实验 remote IDD 提升到 120Hz。完整 Edge 的近 4K 输入到呈现提交中位数为 34.1 ms、P95 为 36.9 ms；连续动画约 120 fps。圆角 alpha 保持无损，输入法、DPI、窗口控制和音频已回归。该指标不含显示器扫描，行业同机对照尚未完成；[GPU 路径、共享表面处理与实测边界](docs/video-gpu-pipeline.md) 记录完整证据。

2026-10-04 主窗口已接入低延迟 H.264，默认固定质量 QP 18，菜单保持 LZ4 无损、透明度单独保留。SIMD 颜色转换、原地裁切和两帧解码确认限制减少处理与积压；VM 动画负载下，1600×1000 的输入到图像提交中位数从约 86 ms 降到 56 ms。当时接近 4K 为约 291 ms；后续 GPU 优化见上文。支持硬件优先、软件回退、CBR 与 LZ4 对比；[视频实现与验证](docs/video-coding.md) 记录质量、帧率的取舍和实测范围。

2026-10-04 音频已接入 GUI 客户端：远端 APP 进程树的音频通过独立 Hyper-V socket 实时传输，本机 WASAPI 播放；右下角 `Mute / Unmute` 控制本机静音，模式按钮可切换 Opus 5 ms / Opus 10 ms / PCM。真实 Edge → 隐藏客户端 → 本机输出回采的 14 项检查通过，覆盖三档播放、静音、恢复时不补播旧声音和快速切换，另有 10 项窗口/DPI 回归通过。Opus 载荷为 128 kbps，包含音频包头后分别为 192 / 160 kbps；界面显示实际接收带宽和缓冲时长。`scripts/Start-LabAudioDemo.ps1` 准备完整 Edge 测试，`scripts/Test-LabAudioClient.ps1` 可复验。当前仍需虚拟机播放端点，自动设备切换和精确音画同步尚未完成；一次未复现的输入确认超时也保留在记录中。普通 Windows 10 的 API 支持、浏览器进程隔离边界及证据见 [音频验证记录](docs/windows-prestudy.md#单-app-音频首轮验证2026-10-04)。

多窗口重叠实验已在控制台和自建 remote IDD 会话中分别通过 17 项检查，包括遮挡后刷新、独立弹窗、原生菜单/MessageBox、最小化恢复、置顶状态和持键保护。Settings 前台遮挡时的显式点击激活、WGC 关闭通知的原生消息处理已修正并接入 host；实际协议客户端的 29 步验证通过。隐藏窗口断开后的 DPI 恢复也已复现并修正，普通和最大化恢复均通过。多窗口流尚未接入客户端，第三方 APP 与更多 Windows 版本仍需验收。[实测结果、证据与运行方法](docs/window-placement-dpi.md#多窗口重叠实测2026-10-02)

已验证环境：Windows build 26300、Rust/Cargo 1.98.1、`x86_64-pc-windows-msvc`、Visual Studio 2022 Build Tools 与 Windows SDK。

Opus 通过 `opus 0.4.0` / `opusic-sys 0.7.5` 从源码静态链接 libopus 1.6.1，需要 CMake。安装 Visual Studio 的 C++ CMake tools 后，可在当前 PowerShell 中指定其路径；不需要修改全局 Cargo 配置或 PATH：

```powershell
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products '*' -property installationPath
$env:CMAKE = Join-Path $vs 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
```

绑定与原生库的许可文本位于 `third-party/opus/`，分发已链接的程序时应保留。运行时不依赖另外安装 Opus DLL。

```powershell
cargo build --locked --bins
cargo test --locked --bins
cargo clippy --locked --all-targets -- -D warnings
```

自定义协议的 Rust 加载探针已实现，包含独立 DLL 和有超时限制的检查程序。以下命令只编译并在子进程中检查 COM 接口，不注册系统组件；输出目录必须尚不存在：

```powershell
cargo build --locked --workspace --bins --lib
cargo test --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
.\target\debug\anyremote-rds-probe.exe smoke --dll target\debug\anyremote_rds_provider.dll --out artifacts\rds-smoke-new
```

`scripts/Invoke-RdsProviderProbe.ps1` 是系统加载实验工具，需要已授权的临时注册与 TermService 重启范围，并从已提权的控制台执行。默认 DLL 仅观察生命周期；显式编译 `anyremote-rds-provider` 的 `lab-connection` feature，并在专用客机使用 `-LabConnectionSequence`，才启用一次受事件控制的连接序列。独立 COM 检查与真实 TermService 回调分别保存，不能把前者冒充系统实测。实验范围、恢复方式和结果见预研记录。

从实际 Windows 用户桌面的 PowerShell 执行以下实验。某些代理运行环境使用独立桌面，结果不能代替真实用户桌面；先检查 `doctor` 的 `thread_desktop`、`input_desktop`、Session ID 和 token。

## 已提供的实验

```powershell
# 会话、锁状态、输入桌面、权限与 OS；只读
.\target\debug\anyremote-probe.exe doctor

# 只枚举 H.264 硬件 MFT，不代表已经编码成功
.\target\debug\anyremote-probe.exe encoders

# 实际硬件 MFT 编码 60 帧合成 NV12，随后用系统解码器回验
.\target\debug\anyremote-probe.exe encode-test --frames 60 --out artifacts\encode-01

# 自动打开专用测试 APP，验证遮挡、弹窗、缩放、最小化、隐藏和恢复
.\target\debug\anyremote-probe.exe scenario --out artifacts\scenario-01

# 输入必须真实抵达测试窗口，并出现在采集画面中才算成功
# Windows 若拒绝前台切换，请在提示后的 30 秒内点击测试窗口
.\target\debug\anyremote-probe.exe scenario --out artifacts\input-01 --allow-input --focus-wait-seconds 30

# 90 秒观察窗口，供人手动锁屏/解锁、触发/取消 UAC 或切换会话
# 此命令自身不执行上述操作；计时结束关闭自己创建的测试 APP
.\target\debug\anyremote-probe.exe watch-fixture --seconds 90 --out artifacts\transition-01

# 单独观察会话，不启动 APP，也不采集图像
.\target\debug\anyremote-probe.exe observe-session --seconds 90 --out artifacts\session-01.jsonl

# 采集明确指定的 HWND；十进制或 0x 十六进制均可
.\target\debug\anyremote-probe.exe capture --hwnd 0x123456 --seconds 15 --out artifacts\window-01
```

采集输出目录必须是新目录或空目录，编码输出目录必须尚不存在；观察日志也不覆盖已有文件。`artifacts/` 是本机实验数据，默认忽略。采集任意 HWND 会保存该窗口的实际内容。

## 如何判断实验成功

测试 APP 分别输出计时器计数、实际主窗口绘制次数和输入计数。WGC 图像带有 32 位计数、洋红同步标记及反码校验。捕捉日志同时记录源时间戳、尺寸和解出的计数，区分进程运行、APP 绘制、收到新画面和收到输入。

阶段开始前排队的帧不会计入新帧。新版探针将首张旧帧另存为 `*.initial-queued.png`，以便检查静态窗口的初始图像；它不是该阶段持续采集成功的证据。每阶段最后一张新帧保存为 PNG，逐帧信息保存在 JSONL，汇总在 `summary.json`。

`--allow-input` 只发送五组成对 F24 按下/释放事件，并逐次检查测试窗口是否仍在前台。前台不可用会跳过；焦点变化会中止。输入成功还要求测试 APP 状态与画面校验计数同时吻合。这里测的是本机输入到 CPU 读回图像，不是网络往返或客户端显示延迟。

观察模式每秒保存一次 APP 状态与捕捉结果。捕捉关闭或上一轮报告错误时尝试重建，并记录结果；无新帧本身不会触发重建。重建前校验测试进程仍存活、HWND 仍属于该进程。观察模式不会关闭其他 APP，不安装服务、不更改 Windows 安全策略。

## 代码入口

- `src/capture.rs`：WGC `CreateForWindow` → D3D11 → CPU BGRA，处理尺寸改变与资源释放。
- `src/bin/app_host.rs` / `src/bin/app_client.rs`：事件驱动的单 APP 交互、原始键盘状态、IME 提交和视口请求。
- `src/window_placement.rs` / `src/source_geometry.rs`：实际尺寸/DPI 适配、条件恢复与捕获代际校验。
- `src/host_events.rs` / `src/host_pipeline.rs`：原生事件唤醒、有限 ACK 队列和只保留最新画面的队列。
- `src/bin/fixture.rs`：原生 Win32 主窗口、owned popup、同 PID 的无 owner 遮挡窗口、画面校验标记。
- `src/experiment.rs`：阶段实验、证据保存、输入确认、转换观察和测试实例清理。
- `src/lock_input.rs`：锁屏输入试次、独立事件标记与像素确认、锁定/解锁状态机及累计输入预算。
- `src/session.rs`：WTS 会话及锁状态、input/thread desktop、token 与 OS 信息。
- `src/encoder.rs`：Media Foundation H.264 硬件编码器枚举。
- `src/encode_probe.rs`：异步硬件 MFT 的合成 NV12 编码、drain、码流保存与软件解码回验。
- `src/bin/uac.rs`：临时 SYSTEM 服务、Winlogon 助手、受保护证据目录及退出清理。
- `src/secure_desktop.rs`：核验 consent 前台、读取 UIA、展开固定诊断目标详情并发送取消输入。
- `src/desktop_capture.rs`：Desktop Duplication 与 GDI 诊断捕获、帧元数据及像素检查。
- `crates/rds-provider/src/lib.rs`：自定义 RDS provider 的 COM Factory/Manager/Listener、受限回调日志；`lab_connection.rs` 是默认关闭的客机连接实验。
- `src/bin/rds_probe.rs`：在独立子进程中经真实 DLL ABI 检查接口、引用生命周期和日志，默认 15 秒超时。

独立诊断程序中的 GPU → CPU 读回用于验证内容正确性；交互客户端的 GPU 颜色路径见上文。

本机已验证：锁屏及 UAC 提示期间，该测试 APP 的 WGC 内容继续更新；解锁后同一 PID/HWND 接收原生点击和 F24；普通桌面的 10 次 F24 投递和像素确认全部成功；NVIDIA 硬件 MFT 的 60 帧编码及解码通过；SYSTEM 助手已捕获真实 UAC，展开详情、取消提示，并批准固定目标后核实其高完整性运行。普通 SendInput 在补测的三个锁屏试次均未抵达原 APP，可用的通用非 RDP 锁屏输入方案仍未确认；UIA 控件操作、无显示器、凭据输入型 UAC 和 WebRTC 联网也待验证，详见预研记录。
