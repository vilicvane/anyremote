# AnyRemote：Windows APP 远程交互预研

本项目目前是 Rust 实验工具，用于验证单 APP 窗口采集、关联弹窗、输入投递和 Windows 会话边界。目标是主机无显示器或锁屏时仍能远程使用 APP，解锁后继续操作同一实例的原生窗口，并支持经过授权的 UAC 操作。

RDP 兼容性目标是最终产品保留用户使用 RDP 的能力，允许通过交接或交替使用实现共存，不要求 RDP 与 AnyRemote 同时控制会话。具体交接和恢复行为仍需实测。

当前实测、证据与方案判断见 [Windows 预研记录](docs/windows-prestudy.md)。已实现 Rust 单 APP 客户端的最小交互闭环；跨机器网络传输和完整会话接管仍待实现。

## 单 APP 客户端演示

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

当前仍传输原始 BGRA，未接入视频编码器；Hyper-V Socket 仅用于本机 VM 验证，无需 VM 网卡，也不使用 RDP。客户端和客机端都使用普通用户令牌。输入按固定 PID/HWND、窗口尺寸、前台和遮挡情况校验，锁屏或安全桌面期间明确暂停。持键或按住鼠标时保留存活检测和超时释放；空闲时没有这个周期心跳。

源窗口部分移出屏幕后，WGC 可捕获的像素可能超出系统鼠标可达区域。v7 已验证在显式点击时最小平移同一窗口、完成原生 Clear 操作，并在断连后恢复位置；源 PID/HWND 不变。窗口尺寸、DPI 和虚拟显示器的后续方案见 [位置与 DPI 研究](docs/window-placement-dpi.md)。

服务入口：`anyremote-app-host --hwnd ... --pid ... --service ... --token-file ... --out ...`；客户端入口：`anyremote-app-client --vm ... --service ... --token-file ... --out ...`。会话 token 不写入日志。`scripts/Set-LabAppChannel.ps1` 登记专用 Hyper-V Socket GUID，结束全部演示后可在提权 PowerShell 中使用 `-Mode Remove` 清理；该脚本不更改 RDP 配置。

[UAC 控制实验](docs/uac-control.md) 已在宿主机和 Windows 11 Pro 客机验证临时 SYSTEM 服务、同会话 Winlogon 助手、真实提示捕获、详情展开、Escape 取消，以及批准固定诊断程序后实际以高完整性运行。宿主机 UAC 会打断用户桌面，须事先说明并确认操作时机；已获授权的 VM 实验批次内，客机 UAC 可按已确认范围自主执行，无须逐次重新请求许可。

[锁屏输入实验](docs/lock-input.md) 已完成完整补测：三组锁屏 F24 均未抵达原 APP，SendInput 返回依次为 2、0、0；锁屏前后四组均有回执和像素确认。锁屏采集继续，但普通用户进程的全局输入路径不满足本机锁屏操控原 APP 的要求。

后续优先普通 Windows 10/11 的非 RDP 方案。自定义 Remote Desktop Protocol Provider 已在 **Windows 11 Pro build 26300** 客机通过真实 TermService 的 **StartListen 回调**验证：同一 DLL 的策略 A/B 实验中，RDP-Tcp 均保持禁用，允许全局远程连接后出现 StartListen，并持续约 **60.790 秒**后收到 StopListen。这是当前 build 的受控实测，不是所有 Windows 版本的支持保证；provider 仍是被动探针，连接认证、原会话接管、输入设备和显示路径尚未实现。[A/B 证据结论](artifacts/lab-validation-20261001-01/rds-policy-assessment.json)

首批实验已完成。专用 Hyper-V VM 使用固定 4 GiB 内存、4 vCPU、无网络配置；客机取消与批准两轮 UAC 均通过，活跃提示期间未借助人手或 Hyper-V 输入。注册、模块和临时任务清理已核验，客机策略及依赖服务配置已恢复。该批次 VM 于 **10:19:12 UTC 确认状态为 Saved**，控制器于 **10:19:35 UTC 退出**；之后已恢复运行，用于上面的交互演示。主机 TermService 未改动。[首批状态与证据索引](artifacts/lab-validation-20261001-01/status.json)

## 构建

已验证环境：Windows build 26300、Rust/Cargo 1.98.1、`x86_64-pc-windows-msvc`、Visual Studio 2022 Build Tools 与 Windows SDK。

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

`scripts/Invoke-RdsProviderProbe.ps1` 是系统加载实验工具，需要已授权的临时注册与 TermService 重启范围，并从已提权的控制台执行。本批真实验证在专用客机完成；DLL 只记录加载和监听回调，不创建连接。独立 COM 检查与真实 TermService 回调分别保存，不能把前者冒充系统实测。实验范围、恢复方式和结果见预研记录的“Rust 加载探针”。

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
- `src/bin/fixture.rs`：原生 Win32 主窗口、owned popup、同 PID 的无 owner 遮挡窗口、画面校验标记。
- `src/experiment.rs`：阶段实验、证据保存、输入确认、转换观察和测试实例清理。
- `src/lock_input.rs`：锁屏输入试次、独立事件标记与像素确认、锁定/解锁状态机及累计输入预算。
- `src/session.rs`：WTS 会话及锁状态、input/thread desktop、token 与 OS 信息。
- `src/encoder.rs`：Media Foundation H.264 硬件编码器枚举。
- `src/encode_probe.rs`：异步硬件 MFT 的合成 NV12 编码、drain、码流保存与软件解码回验。
- `src/bin/uac.rs`：临时 SYSTEM 服务、Winlogon 助手、受保护证据目录及退出清理。
- `src/secure_desktop.rs`：核验 consent 前台、读取 UIA、展开固定诊断目标详情并发送取消输入。
- `src/desktop_capture.rs`：Desktop Duplication 与 GDI 诊断捕获、帧元数据及像素检查。
- `crates/rds-provider/src/lib.rs`：自定义 RDS provider 的 COM Factory/Manager/Listener、受限回调日志，无连接创建。
- `src/bin/rds_probe.rs`：在独立子进程中经真实 DLL ABI 检查接口、引用生命周期和日志，默认 15 秒超时。

目前的 GPU → CPU 读回用于验证内容正确性，不能代表产品的零拷贝媒体路径或性能上限。

本机已验证：锁屏及 UAC 提示期间，该测试 APP 的 WGC 内容继续更新；解锁后同一 PID/HWND 接收原生点击和 F24；普通桌面的 10 次 F24 投递和像素确认全部成功；NVIDIA 硬件 MFT 的 60 帧编码及解码通过；SYSTEM 助手已捕获真实 UAC，展开详情、取消提示，并批准固定目标后核实其高完整性运行。普通 SendInput 在补测的三个锁屏试次均未抵达原 APP，可用的通用非 RDP 锁屏输入方案仍未确认；UIA 控件操作、无显示器、凭据输入型 UAC 和 WebRTC 联网也待验证，详见预研记录。
