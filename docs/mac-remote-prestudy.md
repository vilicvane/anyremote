# macOS Remote 首轮设备预研

日期：2026-10-13。状态：已完成旧构建 baseline、`matrix02` 和逐帧记录的 `matrix03`。专用窗口可见／遮挡捕获、AX 状态操作、前台及后台 Unicode 文本交付已有设备证据；matrix03 最小化期间无 complete 帧，隐藏期间只有一张与前帧采样相同的 complete 帧，两者恢复后继续捕获。锁屏、会话接管及 IME 尚未验收。

本轮研究从任意客户端平台控制 Mac Remote 上的 APP 或桌面，允许技术限制下的本机／远端互斥控制，目标是两端切换时保留原会话和 APP 实例。本文只记载设备证据和实验状态；公开 API、私有接口及 Apple 自带产品的资料依据见 [技术路线与证据边界](mac-remote-capabilities.md)。资料中的能力不算本机已经通过的验收。

后续设备实验另见 [锁屏、显示睡眠与会话切回](mac-remote-session-prestudy.md)、[虚拟显示器生命周期](mac-remote-virtual-display-prestudy.md) 和 [跨机交互与控制权](mac-remote-interaction-prestudy.md)。本文保留首轮构建及测试状态，不将后续结果倒填为首轮验收。

## 设备与工具环境

以下硬件和工具信息由本轮主任务远程检查获得；`environment-matrix02.txt` 保存了系统、硬件、SDK、Swift 和两个实验二进制的哈希，`environment-matrix03.txt` 补充 v3 二进制签名及源码哈希。Rust 版本来自前序环境检查，捕获 JSONL 本身不包含完整工具清单。

| 项目 | 本轮记录 |
| --- | --- |
| 设备 | MacBook Pro，型号标识 `MacBookPro18,2` |
| 处理器／内存 | Apple M1 Max，10 核 CPU，32 GB |
| 实际系统 | `sw_vers` 返回 macOS `27.0.1`，build `26A434`；按原始值保留，不根据版本名称推算 build。 |
| 开发工具 | Command Line Tools，SDK `15.5`，Swift `6.1.2` |
| 已有 Rust | `1.77.2`；本轮原生探针以 Swift 直接调用 SDK，不以此 Rust 版本构建正式后端。 |
| 登录账户 | `vilicvane`；新 probe 日志记录当前用户 ID `501`、会话在 console、登录已完成。 |
| 屏幕快照 | probe 记录 `1728 × 1117` points、scale `2`。 |
| Mac 实验目录 | `/Users/vilicvane/anyremote-lab/20261013/` |
| 本地结果目录 | `artifacts/mac-remote-20261013/results/`；不进入 Git。 |

SDK 15.5 与运行系统 27.0.1 是不同维度。本轮仅在实际 macOS 27.0.1 上执行。matrix03 签名信息中 probe 的 `VersionMin = 917504` 对应 14.0，fixture 的 `VersionMin = 1179648` 对应 18.0；Swift 默认 target 记录为 `arm64-apple-macosx18.0`。fixture 构建当时仅设置 `MACOSX_DEPLOYMENT_TARGET=14.0`、未传显式 target，其 `Info.plist` 中的 14.0 与实际 Mach-O 最低版本不一致，不能声称已验证 macOS 14 部署。为保留已测二进制与权限，本轮收尾不重新构建；目标版本修正及兼容性需后续单独验证。

## 探针与证据范围

独立入口位于 [`experiments/mac-remote/`](../experiments/mac-remote/README.md)，包含 AppKit fixture、ScreenCaptureKit probe 和有界矩阵脚本。它不依赖 `research/` 构建，不是正式 macOS 后端。

- fixture bundle：`dev.anyremote.research.MacFixture`，提供自身窗口、可变化画面、输入与状态事件日志。
- probe bundle：`dev.anyremote.research.MacProbe`，分别检查 `screenCapture`、`accessibility` 和 `postEvent`；捕获必须指定 fixture PID 和窗口 ID。
- 两个 app 当前使用 ad-hoc 签名。每次重建后需要检查新进程的实际权限，不能仅根据系统设置中旧条目的开关状态判定成功。

本文读取了上述本地结果目录的现存 JSONL，并查看 `capture-baseline/first-frame.png`。日志中的 `uptime`／`uptime_seconds` 是同一设备的单调时间；fixture 的 `timestamp` 为 UTC。初步 baseline 对应北京时间约 2026-10-13 17:21:38。

## 已取得的 baseline

**这些结果来自旧 probe PID `4851` 与旧 fixture PID `4831`，不是后续构建的验收。** 当前权限恢复后的矩阵记录另见下文，不能把两个构建的结果混用。

| 观察项 | 设备证据 | 能支持的结论 |
| --- | --- | --- |
| 旧构建授权状态 | `authorized/probe.jsonl` 的 PID `4743` 三项权限均为 `true`；capture PID `4851` 启动时也是如此。 | 当时启动的旧构建具备对应权限检查结果。 |
| 测试窗口身份 | fixture PID `4831` 创建 Text `344`、Canvas `345`；probe 指定 target PID `4831`、window ID `345`。 | 采集目标与专用 fixture 日志可以对应。 |
| 动态测试刺激 | fixture 收到 `animate`，记录 `stimulus_started`；30 秒刺激结束时计数为 `899`。 | 命令被接收且动画计时器继续运行；实际像素变化由下列捕获 hash 佐证，不能仅凭计时器断言后台绘制。 |
| SCK 窗口捕获 | `158` 个 complete buffer，`157` 次相邻采样 hash 变化，status `0` 计数 `158`，probe 正常退出 `code: 0`。 | 可见 Canvas 的短时动态捕获成立，不是仅保存了一张旧帧。 |
| 尺寸 | 捕获帧 `1400 × 1016` pixels，对应 Canvas `700 × 508` points、scale `2`。 | 本轮窗口尺寸与 Retina 比例一致。 |
| 首帧核对 | PNG 显示 `AnyRemote Fixture — Canvas`、`Frame 8 · RUNNING`、`Window 345`。 | 图像内容与目标窗口身份相符。 |
| 旧 fixture 清理 | `fixture-old-quit/probe.jsonl` 发送 `quit`；旧 fixture 日志有 `command_received: quit`、`fixture_exit` 和窗口关闭记录。 | 旧测试进程收到退出命令，并有 fixture 侧退出证据。 |

捕获摘要记录首个／末个 complete callback 时间为 `3613.5712898333336`／`3618.8843392916669`，间隔约 `5.313` 秒。这只是本机 SCK 缓冲到达与测试刺激的短时记录，未测编码、网络传输、客户端呈现或端到端延迟，也不是性能基准。

`changedFrames` 依赖规则网格采样 hash；变化意味着采样像素发生变化，未变化不能证明每个像素均相同。首帧保存也可能占用捕获回调队列，因此性能测量应关闭保存 PNG。

## ad-hoc 重建后的权限问题

在 probe 重建并重新启动后，同一 bundle ID 的新进程不再继承先前可用的权限状态：

| 结果文件 | PID | Screen Capture／Accessibility／Post Event | 其他记录 |
| --- | --- | --- | --- |
| `authorized/probe.jsonl` | `4743` | `true / true / true` | 旧构建状态检查。 |
| `capture-baseline/probe.jsonl` | `4851` | `true / true / true` | 旧构建捕获 baseline。 |
| `authorized-rebuilt/probe.jsonl` | `4985` | `false / false / false` | 重建后新进程。 |
| `permissions-rebuilt/probe.jsonl` | `4998` | `false / false / false` | `screen_request`、`accessibility_request` 都返回 `false`；日志内后续查询仍为 `false`。 |
| `authorized-after-help/probe.jsonl` | `5185` | `false / false / false` | 后续新进程仍未恢复。 |
| `authorized-vnc-all/probe.jsonl` | `5492` | `true / true / true` | VNC 中重新添加授权后，新启动进程确认恢复。 |
| `authorized-vnc-v3-all/probe.jsonl` | `6308` | `true / true / true` | v3 probe 授权完成后，新进程再次确认三项可用。 |

设备记录支持“ad-hoc 重建前后，新进程权限从可用变为不可用，重新授权后恢复”的结论。构建脚本可确认签名方式为 `codesign --sign -`。`environment-matrix02.txt` 保存了恢复后 probe 的 designated requirement（绑定 cdhash）与二进制哈希，但缺少重建前的配对签名记录和 TCC 决策详情，不能进一步声称已定位到某个 TCC 内部故障。稳定签名的升级与授权保持需要另测。

主任务通过用户开启的 Screen Sharing 登录 VNC，在系统设置中重新添加当前 probe 的权限。恢复判断来自 PID `5492` 及后续矩阵新进程的实际检查；VNC 维护入口自身的可用性不计入 AnyRemote 自有捕获／输入链路验收。

## matrix02 结果

`matrix02` 使用 fixture PID `5082`、Text `380`、Canvas `381`；可见／遮挡、AX 操作和两次穿越状态变化的捕获都指向同一 fixture 进程与 Canvas。主任务记录矩阵完整结束，本地 24 个子步骤 JSONL 均以 `exit code: 0` 结束。成功退出只说明探针执行完成，具体能力按下表和 fixture 事件交叉判定。

前一轮 `matrix01` 在快速退出的 status 探针上遇到 `open -W` 注册等待失败；该探针 PID `5509` 自身已写出 `exit code: 0`，因此不归为权限失败。矩阵脚本已改为检查明确的最终 probe 退出记录，并保存 Launch Services 诊断。`matrix01` 不是完整矩阵证据。

| 用例 | 设备结果 | 证据边界 |
| --- | --- | --- |
| 当前构建三项权限 | PID `5492` 和矩阵 probe 检查均为 `true / true / true`。 | 本次准确二进制的权限恢复；不推导未来重建会保留授权。 |
| 可见窗口捕获 | PID `5592`：`125` complete、`123` changed，`1400 × 1016`，无 stream error。 | 专用 Canvas 短时动态捕获。 |
| 遮挡后捕获 | PID `5615`：`125` complete、`124` changed，`1400 × 1016`，无 stream error。 | fixture 的 Text 窗口覆盖 Canvas；所有 complete 帧时间位于 `canvas_covered` 与 `canvas_uncovered` 之间。 |
| AX inspect／minimize／restore | 枚举 2 个 AX 窗口，目标标题唯一；三次操作返回 `0`，fixture 后续收到最小化／还原状态通知。 | AX setter 返回成功与动画完成不同步，立即读回仍是旧状态。 |
| 最小化／恢复穿越既有流 | PID `5692`：`212` complete、`210` changed，恢复后持续记录变化 hash，无 stream error。 | 最小化阶段帧显著减少；本轮不能断言完全停帧，也不能算后台持续 30 Hz 捕获。 |
| 隐藏／显示穿越既有流 | PID `5752`：`230` complete、`225` changed，恢复后持续记录变化 hash，无 stream error。 | 隐藏阶段帧显著减少；本轮不能断言完全停帧，也不能算后台持续 30 Hz 捕获。 |
| Unicode 定向输入 | PID `5644` 记录 `input_posted`，`deliveryAcknowledged: false`；没有匹配的 `insert_text`／`text_changed`。 | 当时未验收；后续修复 fixture 文本系统并验证发送进程寿命，结果见 v3 输入专项。 |
| 矩阵结束恢复 | inventory 显示原 Text／Canvas 均在屏；fixture 收到 show、restore 和 stop-animation，记录 `stimulus_stopped`。 | cleanup 的重复 uncover 被拒绝，原因为 `cover not active`；前面的 uncover 已有还原确认，未遗留遮挡。 |

### 遮挡与 AX 动作时序

fixture 在 `uptime_seconds = 5652.776349` 记录 `canvas_covered`，并确认 Text frame 包含 Canvas frame；在 `5657.502492` 记录 `canvas_uncovered` 且原 Text frame 已还原。covered 流 complete callback 范围为 `5653.028541–5657.277240`，完整落在该区间。这是同一 APP 的另一个不透明测试窗口遮挡下的结果，不能直接替代跨 APP、Spaces 或受保护内容验收。

AX minimize 在 `5658.219990` 返回 `0`，立即读回 `minimized: false`；fixture 的 `window_minimized` 在 `5658.795111` 才到达，约晚 `575 ms`。AX restore 在 `5658.801971` 返回 `0`，立即读回 `minimized: true`；`window_restored` 在 `5659.360733` 到达，约晚 `559 ms`。因此本轮 AX 操作有后续状态确认，产品不能把 setter 返回视作窗口动画已经结束。

### 最小化／隐藏期间的捕获范围

下表的状态区间使用 fixture 侧实际通知，帧时间使用 probe callback 单调时间。只有前 5 帧以及每第 30 帧会单独写入日志，其余 complete 帧只进入累计值。

| 状态 | fixture 确认的区间 | 包围该状态的相邻帧记录 |
| --- | --- | --- |
| Canvas 最小化 | `5663.110296–5666.343524`，约 `3.233 s` | `#90 @ 5662.402522`；`#120 @ 5667.192691`。 |
| APP 隐藏 | `5674.271407–5677.476170`，约 `3.205 s` | `#90 @ 5673.903179`；`#120 @ 5678.120165`。 |

两段完整状态区间均落在第 90 和第 120 个 complete 帧之间，所以区间内最多有 29 个 complete 帧；这排除了本轮约 30 Hz 连续交付，但稀疏日志不足以判断是否完全为零或准确恢复首帧延迟。恢复后的第 120、150、180、210 帧持续出现不同 hash，可确认既有流恢复了变化画面。fixture 的动画计时器在此期间继续计数，只代表刺激逻辑运行，不证明窗口后台实际绘制。

minimize-stream 在前一项 AX restore 动画完成前枚举窗口：`5659.211625` 的 inventory 得到过渡中的 `752 × 509` points，流因而配置为 `1504 × 1018` pixels。hide-stream 在窗口稳定后枚举为 `700 × 508` points，流为正常 `1400 × 1016`。本轮不使用这两个流作画质、分辨率一致性或性能比较；后续应等待还原通知及稳定窗口几何，再开始独立测量。

`phase-timing.json` 的 `recoverySeconds` 为恢复命令到最后一帧的观测余量，用来保证恢复后仍留有采样时间；它不是恢复耗时。

矩阵中的定时等待用来定义实验阶段，不是产品帧调度或轮询设计。Launch Services 的 `open` 成功、通知发送成功、`CGEvent` 投递成功，都不足以证明目标收到输入或状态变化。

## matrix03：完整帧记录与稳定尺寸复测

v3 fixture PID `6195` 创建 Text `504`、Canvas `505`；v3 probe 先经 PID `6308` 确认三项权限可用。矩阵把 AX 最小化／还原移至捕获测试之后，消除了 matrix02 中前一项 AX 还原动画影响下一项初始窗口尺寸的问题。捕获改为逐 complete 帧记录，非 complete 状态也单独记录。24 个子步骤均有最终 `exit code: 0`。

本轮使用的源码快照为 `probe-matrix03.swift`、`fixture-matrix03.swift`、`run-matrix03.sh`，保存在本地结果目录；`environment-matrix03.txt` 记录各源码和二进制的 SHA-256。probe CDHash 为 `bb62a2317b48ce7a9f6c7e1f1dd912e9604c6c73`，fixture CDHash 为 `b3fdc900ea52f83fa942791bec765f858794c0b3`。后续源码改动不能倒推为本轮执行的内容。

### 四条流的完整记录

四条流的每一行 `frame` 序号均从 1 连续递增，数量与 `completeFrames` 相同；所有配置和实际帧均为 `1400 × 1016`。各流 `streamError` 为空，正常结束。

| 流 | probe PID | complete 帧 | changed 次数 | 非 complete 状态 |
| --- | --- | --- | --- | --- |
| visible | `6496` | `126` | `125` | 无。 |
| covered | `6520` | `124` | `123` | 无。 |
| minimize-stream | `6568` | `236` | `235` | 1 次原始 status `3`，时间 `7432.630184`。 |
| hide-stream | `6629` | `251` | `248` | 1 次原始 status `3`，时间 `7444.908499`。 |

fixture 的遮挡确认区间为 `7423.566976–7428.217206`。covered 的 124 个 complete 帧全部在该区间内，帧日志时间范围为 `7423.801498–7427.985053`；123 次相邻 hash 变化说明同一 APP 测试窗口遮挡下仍能取得变化内容。这个结论仍限于本轮 fixture，不涵盖任意 APP、其他 Spaces 或受保护画面。

### 实际最小化／隐藏区间内的帧数

使用 fixture 侧状态通知界定区间，按 `begin <= frame.uptime < end` 统计全部 complete 帧；不是按发送状态命令的时刻切分。

| 状态 | fixture 通知区间 | 区间内 complete 帧 | 恢复后的首个 complete 帧 |
| --- | --- | --- | --- |
| Canvas 最小化 | `7433.191736–7436.370421`，约 `3.179 s` | `0`。 | `#100 @ 7436.377969`，在还原通知后约 `7.548 ms`。 |
| APP 隐藏 | `7444.864677–7448.059446`，约 `3.195 s` | `1`：`#100 @ 7444.876875`。 | `#101 @ 7448.093244`，在取消隐藏通知后约 `33.798 ms`。 |

最小化前最后一个 complete 帧为 `#99 @ 7432.599506`，与恢复后 `#100` 之间间隔约 `3.778 s`；间隙包含最小化动画与整个最小化状态。隐藏区间内唯一的 `#100` 在隐藏通知后约 `12.198 ms` 到达，采样 hash `8208025861210144052` 与隐藏前的 `#99` 完全相同；此后到恢复首帧之间约 `3.216 s` 没有 complete 帧。

这组逐帧证据把 matrix02 的“最多 29 帧”范围收窄为本轮的 `0`／`1`。最小化和隐藏时不能按可见／仅遮挡状态期待持续新画面；同一捕获流可在恢复后继续输出变化帧，无需重建目标 APP。以上恢复间隔是单次、相对于 fixture 通知的 callback 观察，不是端到端延迟保证，也不是最小化／隐藏期间持续绘制的证明。

## v3 输入专项：fixture 修复、进程寿命与后台交付

v3 fixture 显式建立并持有 `NSTextStorage`、`NSLayoutManager`、`NSTextContainer`，修复了此前测试文本视图缺少可用 TextKit 文本系统的问题。事件是否投递、是否进入 `insert_text`、文本存储是否变化三者分别记录。以下成功结果都有 fixture 侧交叉确认，不仅是发送端 `input_posted`。

### 同一二进制的退出时机对照

用同一 v3 probe 向前台 fixture 发送 `Z`，对比投递后立即退出与继续存活约 250 ms，各做 3 次：

| 条件 | 交付结果 | 发送端记录后的实际退出时间 | fixture 侧证据 |
| --- | --- | --- | --- |
| `inputExitDelayMs: 0` | `0 / 3` 次送达。 | `0.0626`、`0.0820`、`0.0778 ms`。 | 对应 3 次发送均没有匹配的键事件、`insert_text` 或文本变化。 |
| `inputExitDelayMs: 250` | `3 / 3` 次送达。 | `259.888`、`256.332`、`259.198 ms`。 | 每次均有 keyDown、`insert_text: Z` 和 keyUp，文本 UTF-16 长度依次到 `1`、`2`、`3`。 |

250 ms 组的首个 keyDown 在发送记录后约 `2.194`、`2.173`、`2.704 ms` 到达。延后退出保留了发送进程的处理时间，不能把 250 ms 当作输入传输延迟或必需的最小等待。这个对照支持发送进程寿命会影响本次路径；正式实现应验证持续运行的输入组件及交付语义，不沿用每次输入后固定等待的探针做法。

### 文本内容和后台窗口

| 用例 | 发送记录 | fixture 确认 |
| --- | --- | --- |
| 16 个 UTF-16 单元整串 | `input-v3-long`：`MAC-REMOTE-FG-03`。 | `insert_text` 全串匹配，文本长度 `3 → 19`。 |
| Unicode 整串 | PID `6437`：`AnyRemote 中文🙂`，1 个 chunk／2 个键事件。 | `insert_text` 全串匹配，UTF-16 长度 `19 → 33`。 |
| Unicode 按 grapheme 分块 | PID `6440`：同一字符串，13 个 grapheme／26 个键事件。 | 13 次插入按顺序拼接为原字符串，UTF-16 长度 `33 → 47`。 |
| matrix03 前台输入 | PID `6548`：`MAC-REMOTE-FG-01`。 | `insert_text @ 7428.512033`，UTF-16 长度 `47 → 63`。 |
| 后台 PID 定向输入 | PID `6791` 向 fixture `6195` 投递 `BACKGROUND-01`；记录前台 PID `5101`，主任务通过进程检查识别为 System Settings。 | fixture 已在 `7534.863027` 进入 inactive；keyDown 在 `7549.153210`、`insert_text` 在 `7549.156112`，UTF-16 长度 `63 → 76`；`is_key_window: false`，该次交付没有伴随 `application_active`。 |

`AnyRemote 中文🙂` 是 13 个 grapheme、14 个 UTF-16 单元。`text-proof-v3/first-frame-6804.png` 可见三次 `Z`、长串、两次中文与 emoji、matrix03 字串及后台输入字串，图像与最终文本事件一致。

本轮只能证明专用 AppKit 测试 APP 的前台及后台 Unicode 文本交付。探针以 keycode `0` 构造事件，观察到 keyUp 的字符为 `a`，不能据此声称原始按键同步正确。此路径也没有验收 IME 组合态、候选位置、鼠标、完整快捷键、任意第三方 APP 或并发本机输入隔离；已提交 Unicode 文本不等于输入法重定向。

## 尚未验收的范围

本轮没有验证任意第三方 APP、多窗口弹层／菜单栏、完整桌面切换、锁屏、切出 console、另一个登录用户、两端互斥接管、无头、虚拟显示器、合盖、睡眠或重启。IME、原始键盘同步与持键释放、鼠标和完整快捷键、音频、编解码、QUIC 及跨平台客户端呈现也未验收。

这些范围应依据 [能力研究](mac-remote-capabilities.md) 分别建立证据。SCK 成功捕获一个测试窗口，不等同于完整远程 APP 功能或同一会话本机接回已经成立。

## 本轮收尾

`fixture-v3-quit/probe.jsonl` 对应的退出命令已在 fixture 侧收到；PID `6195` 于 `uptime_seconds = 7663.647176` 记录 `fixture_exit`，随后 Text `504` 与 Canvas `505` 均记录 `window_closed`。主任务另以进程检查确认 fixture `6195` 和权限 UI `6303` 均已停止。

主任务已主动断开 VNC 并关闭浏览器页，停止本机临时代理 PID `95460`，复查 `127.0.0.1:59080` 不再监听，并关闭本轮 SSH master 连接。系统 Screen Sharing、Tailscale 和已经授予的 probe 权限保留，便于后续在同一环境继续实验。前述进程、监听端口和 SSH 复查来自主任务操作记录，不由 fixture JSONL 推导。

## 本地证据索引

下列路径相对仓库根目录，文件只留在本机 `artifacts/`，仓库文档不嵌入设备画面、凭据或协议内容。

- baseline：`artifacts/mac-remote-20261013/results/capture-baseline/probe.jsonl`、`capture-baseline/first-frame.png`。
- 旧 fixture：`artifacts/mac-remote-20261013/results/fixture/fixture-events-FA737D7D-AD37-47F0-9859-09F8E8906667.jsonl`。
- 动画命令／退出命令：`artifacts/mac-remote-20261013/results/animate/probe.jsonl`、`fixture-old-quit/probe.jsonl`。
- 权限过程：`artifacts/mac-remote-20261013/results/permissions/probe.jsonl`、`authorized/probe.jsonl`、`authorized-rebuilt/probe.jsonl`、`permissions-rebuilt/probe.jsonl`、`authorized-after-help/probe.jsonl`。
- 新 fixture：`artifacts/mac-remote-20261013/results/fixture-final/fixture-events-47F9C7C7-0A6C-470D-8FEE-2D3605073628.jsonl`。
- 恢复后权限：`artifacts/mac-remote-20261013/results/authorized-vnc-all/probe.jsonl`。
- 矩阵环境与二进制身份：`artifacts/mac-remote-20261013/results/environment-matrix02.txt`。
- 矩阵：`artifacts/mac-remote-20261013/results/matrix02/`；各步骤有 `probe.jsonl`、`launch.log`，两项状态穿越捕获另有 `phase-timing.json`。`matrix01/` 只保留未完成首轮及清理记录。
- v3 权限与构建身份：`artifacts/mac-remote-20261013/results/authorized-vnc-v3-all/probe.jsonl`、`environment-matrix03.txt`。
- v3 矩阵与源码快照：`artifacts/mac-remote-20261013/results/matrix03/`、`probe-matrix03.swift`、`fixture-matrix03.swift`、`run-matrix03.sh`。
- v3 fixture：`artifacts/mac-remote-20261013/results/fixture-final-v3/fixture-events-B5349760-3C70-4F46-BE71-B06943B2C462.jsonl`。
- v3 输入寿命对照：`artifacts/mac-remote-20261013/results/input-v3-delay0-{1,2,3}/probe.jsonl`、`input-v3-delay250-{1,2,3}/probe.jsonl`，脚本 `input-v3.sh`。
- v3 长串／Unicode／后台输入：`artifacts/mac-remote-20261013/results/input-v3-long/`、`input-v3-unicode-whole/`、`input-v3-unicode-grapheme/`、`input-v3-background/`，脚本 `input-unicode-v3.sh`。
- v3 文本画面：`artifacts/mac-remote-20261013/results/text-proof-v3/probe.jsonl`、`text-proof-v3/first-frame-6804.png`。
- v3 退出命令：`artifacts/mac-remote-20261013/results/fixture-v3-quit/probe.jsonl`；退出与窗口关闭确认位于 v3 fixture 日志尾部。
- `fixture/fixture-events-F53B476E-F96F-4774-920C-F4C9273A58E9.jsonl` 在本地快照中为空，不提供实验结论。
