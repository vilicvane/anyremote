# macOS 锁屏、显示睡眠与登录会话切换实测

本阶段在同一台 Mac 上验证了两个不同状态：**普通锁定仍在 console 时，显示睡眠与唤醒对窗口捕获的影响；显式切出登录会话后，原 APP 的捕获、文本交付与本机返回。** 本机证据支持：显示保持唤醒时，已授权 probe 能在锁定状态及切出后的原会话中捕获专用测试 APP；切回后同一 APP 进程、窗口和文本仍在。它不是正式跨平台客户端、任意 APP 兼容性或输入隔离的验收。

日期：2026-10-13。本报告追加第二阶段证据，不改写 [第一阶段报告](mac-remote-prestudy.md) 的历史验收状态。产品目标仍是任意客户端平台控制 Mac Remote 的 APP／桌面并进行融合，可接受本机与远端互斥，理想情况是两端切换原实例。资料路线见 [公开与私有能力边界](mac-remote-capabilities.md)。

## 环境、工具与统计口径

- MacBook Pro `MacBookPro18,2`，M1 Max 10 核、32 GB；实际 `sw_vers` 为 `27.0.1 / 26A434`。本报告不推断其他系统版本兼容性。
- 用户 UID 为 `501`；Security 登录会话 ID 为 `100014`。二者是不同标识，不能互换。
- 第一组锁定实验 fixture PID `7070`，Text `564`、Canvas `565`；第二组切出实验使用后续启动的 fixture PID `7638`，Text `673`、Canvas `674`。两组不是同一个 APP 实例；第二组内部的切出与切回保持同一实例。
- [独立 session 观察器](../experiments/mac-remote/session/README.md) 使用 AppKit、Security、CoreGraphics 和 IOKit，不读取图像或注入输入。原 Mac Probe 的捕获／输入进程启动日志记录 `screenCapture`、`accessibility`、`postEvent` 均为 `true`；此权限条件不能省略。
- 观察器默认只观察。显式 `--switch-to-login-window` 才在就绪约 3 秒后，通过动态加载私有 `login.framework` 单次调用 `SACSwitchToLoginWindow`。它不自动解锁或选择用户。
- 下表时间是同一设备、同次启动的单调秒数。捕获帧统计按逐帧日志 `uptime` 分类；不是端到端显示延迟。`complete` 指完整图像 buffer；变化数是相邻完整帧规则网格像素采样 hash 的变化，不是每个像素的全量比较，也不等同于 APP 每次绘制。
- 所有状态快照均为采样。通知与状态查询可能存在顺序差；通知记录时刻也不是不可分割的系统切换瞬间。整个实验未把某一个私有提示当作全部状态的权威。

## 普通锁定与显示睡眠必须分别观察

用户后来确认，先前离开设备后发生了自动锁屏。第一组最初两轮观察中，最后一个未锁定样本为 `8831.083076`；后续 `state-now` 首个锁定样本为 `9158.370099`。其间没有连续观察，因此本轮没有捕到普通锁定的进入边沿，也不能把 fixture 的 `application_inactive` 当作精确锁屏时刻。

`state-now` 的 120 个状态快照（`9158.370099–9277.325609`）均为 `IOConsoleLocked=true`、`on_console=true`、session `100014`，物理显示 `active=0/asleep=1`。这与会话已经切出 console 是不同状态。

第一轮临时唤醒使用 `caffeinate -u -t 30`；稳定对照使用 `caffeinate -du -t 120`，即临时唤醒并阻止显示睡眠。它们没有解除锁定，也没有修改系统睡眠配置；相关有界进程在收尾前已经结束。

| 捕获运行 | 条件及证据 | complete／变化 | 帧尺寸 | 结果范围 |
| --- | --- | --- | --- | --- |
| `lock01/locked-through-unlock`，probe `7426` | `9198.365154–9262.106075`，状态样本覆盖锁定且显示睡眠 | `0 / 0` | 配置 `1400×1016`，无实际完整帧 | 1855 次 status `1`，正常停止采集后以无帧结果退出。目录名称不代表发生过解锁。 |
| `lock01/awake-through-unlock`，probe `7514` | 临时唤醒物理显示后开始；原会话仍锁定 | `869 / 309` | 全部 `1270×922` | 完整帧 `9321.201782–9350.772267`；整轮 summary 为 `9382.456175`，无 stream error。 |
| `lock01/awake-proof`，probe `7540` | 物理显示已再次睡眠，锁状态仍为真 | `0 / 0` | 配置 `1400×1016` | `9379.545394–9381.719440`，62 次 status `1`。 |
| `lock01/awake-stable-proof`，probe `7564` | 再次唤醒并临时阻止显示睡眠，锁状态仍为真 | `63 / 62` | `1400×1016` | 完整帧 `9432.105211–9434.214567`；PNG 是真实 Canvas `565`，不是登录画面。 |
| `lock01/locked-text-proof`，probe `7595` | 上述稳定唤醒阶段的 Text `564` | `32 / 2` | `1400×1016` | 完整帧 `9488.128256–9489.179407`，PNG 保留锁定期间插入的文本。 |

第一轮唤醒的 observer PID `7510` 有 124 个状态快照，`IOConsoleLocked` 始终为真，session 与 `on_console` 不变。`9320.715099` 已见显示 `active=1/asleep=0`；`9350.811189` 收到 `NSWorkspaceScreensDidSleepNotification`，这条通知附带的即时查询仍返回旧显示标志，下一次 `9351.718715` 才读到 `active=0/asleep=1`。最后一个完整帧比睡眠通知早 `38.922 ms`，之后直到该流结束没有新的完整帧。不能称此后一直有 idle 回调：该流的 83 个 status `1` 从 `9379.584268` 才开始出现。

`awake-proof` 的同期 observer 样本 `9378.717462、9379.716598、9380.717995、9381.717899、9382.717629` 均确认显示睡眠且锁定，补齐了此前只见零帧的归因证据。随后 `9429.670011` 收到显示唤醒通知，显示再次 active，锁状态没有变为假。

稳定唤醒 observer PID `7557` 的 132 个状态快照覆盖 `9429.721234–9548.655379`，锁始终为真。Canvas 首帧 PNG 可见 `Frame 3264 · RUNNING / Window 565`，fixture 同帧日志在 `9432.097977`。这里既有真实窗口图像，又有连续像素变化，可排除只收到旧帧或锁屏画面的解释。

`1270×922` 是 probe 当时从 SCK 读取的 `635×461` 窗口几何乘二配置。同期 fixture 内部仍报告 `700×508`。本轮只确认这两个观察面存在几何差异；唤醒或合成动画是可能解释，尚未确定根因，不能据此做画质、缩放或性能比较。

## 锁定且显示睡眠时的 PID 文本交付

probe `7428` 在 `9198.395093` 向 fixture `7070` 发送 `LOCKED-PID-01`。fixture Text `564` 的 key-down 在 `9198.397065` 到达，约晚 `1.972 ms`；`insert_text` 在 `9198.406996`，约晚 `11.903 ms`，文本存储长度由 0 变为 13。相邻状态样本 `9198.373170` 与 `9199.373279` 均为锁定且显示睡眠。

该事件 `is_key_window=false`，fixture 没有记录重新激活；probe 只在发送时记录 `frontmostPid=606`，没有持续观测整个系统的焦点。后续 `locked-text-proof` 的 [PNG](../artifacts/mac-remote-20261013/results/lock01/locked-text-proof/first-frame-7595.png) 显示了同一 Text 窗口内的文本。

这只证明已授权 probe 向指定测试 APP PID 交付这一条 Unicode 文本路径。它不证明能控制登录界面、绕过认证、向任意第三方 APP 投递全部快捷键，或与真实键鼠输入完全隔离。原始键同步、IME 组合态等范围仍见第一阶段的未测边界。

## 显式切出及现场返回：以通知和状态为切点

`session-switch01` 使用 observer `7805`、fixture `7638`。启动时仍为锁定、`on_console=true`、内置 display `1` active。私有函数于 `10075.320830` 开始调用，在 `10075.523815` 返回 `OSStatus=0`；此时快照仍是 on-console，不能将返回码当作已经切出。

| 观察点 | 单调时刻 | 状态 |
| --- | --- | --- |
| `session_did_resign_active` | `10076.575630` | `on_console=false`，session `100014`；该进程可见 main display 变为非内置 `9`，尺寸 `1728×1117`。 |
| 非活动会话中创建新捕获流 | `10080.438889` | probe `7844` 启动即读到 `on_console=false`，目标仍为 fixture `7638` / Canvas `674`。 |
| `session_did_become_active` | `10116.971936` | 用户现场返回后，`on_console=true`，`IOConsoleLocked=false`，同一 session `100014`，main display 回到内置 `1`。 |
| `session_return_observed` | `10116.972503` | 同一观察进程记录 resign 后的 become；最终 `saw_session_inactive=true`、`saw_session_return=true`。 |

按上述通知记录的非活动区间为 **40.396305 秒**。现有捕获进程也独立收到同一对 NSWorkspace 通知，时间分别为 `10076.575521` 与 `10116.971620`，与独立观察器相符。用户明确反馈已经回到桌面并能看到三个 fixture 窗口；这是现场确认，不能扩张为所有窗口都经过逐项内容验证。

一个有意义的反例是：切出时 `10076.574012` 收到私有名称 `com.apple.screenIsUnlocked`，但同期 `IOConsoleLocked=true`，而调用者 `on_console=false`。因此这个分布式通知不能直接解释为物理 console 已经解锁。本报告使用公开会话通知、会话字典及独立锁提示分别描述状态。

display `9` 是该会话切出后实际观察到的显示身份变化；本报告不将它等同于我们显式创建的 CGVirtualDisplay，也不把一个 session 的视图当作机器所有会话的显示清单。

## 原有捕获流跨过切出与切回

probe `7797` 对 fixture `7638` / Canvas `674` 只启动一次 SCK 流，从 `10070.094676` 到 summary `10131.643446`。共收到 **1209 个 complete、832 次相邻采样变化**，全部为 `1400×1016`；另有 16 次 status `1`、1 次 status `3`，没有 stream error，退出 code `0`。

以下按独立 observer 的 resign／become 通知时间，以完整帧日志到达时间划分；不按私有函数的返回时间划分：

| 区间 | complete | 段内变化数 | 首个／最后完整帧到达时刻 |
| --- | ---: | ---: | --- |
| resign 通知前 | 187 | 126 | `10070.128176–10076.466025` |
| resign 后、become 前 | 847 | 672 | `10077.032749–10116.780052` |
| become 通知后 | 175 | 32 | `10117.187657–10131.599215` |

段内变化数不含跨段边界的两次变化，所以 126 + 672 + 32 = 830，整流变化数为 832。

- 切出边界：第 187→188 完整帧间隔 `566.724 ms`；第 188 帧在 resign 通知后 `457.119 ms` 到达。
- 切回边界：第 1034→1035 帧间隔 `407.605 ms`；第 1035 帧在 become 通知后 `215.721 ms` 到达。
- 非活动段内最大相邻完整帧间隔 `103.274 ms`；整轮最大间隔 `1.983575 s` 出现在切回后的 `10120.748363→10122.731938`，两帧采样 hash 相同。

这些值是本次 complete buffer 的日志间隔，不是编码、网络或客户端显示延迟。fixture 的动画刺激在 `10099.921448` 已停止，早于切回；静态内容、实际窗口变化与 SCK 输出节奏均会影响帧数。因此不能宣称全程固定 30 fps、零中断或把整轮最大间隔全部归因于会话切换。已验证的是同一流在切出期间仍有动态目标图像，并在切回后继续出帧。

## 非活动会话中启动新流及交付文本

切出期间的 probe `7844` 在 `10080.438889` 创建新 SCK 流，首帧 `10080.481177`，最后帧 `10083.477625`，共 **89 个 complete、86 次变化**，均为 `1400×1016`。启动与停止均在 resign／become 通知之间，启动时权限检查均为真、`on_console=false`。其 [首帧 PNG](../artifacts/mac-remote-20261013/results/session-switch01/new-stream/first-frame-7844.png) 是真实 Canvas `674`，可见 `Frame 719 · RUNNING`，与 fixture 同帧事件 `10080.454715` 相符。此证据排除了只有切出前旧流才能继续的解释。

文本交付均以 fixture 自己的接收日志为准，不能把 probe 的 `input_posted` 当作送达确认：

| 文本 | probe post | fixture key-down | fixture insert_text | 文本存储长度 |
| --- | --- | --- | --- | --- |
| `BEFORE-SWITCH-01` | `10069.979750` | `10069.983522` | `10070.002212` | `0→16` |
| `INACTIVE-PID-01` | `10080.335884` | `10080.338534` | `10080.341111` | `16→31` |

第二条发生在 on-console 为假的区间，key-down 距 post 约 `2.650 ms`，insert_text 距 post 约 `5.227 ms`，目标始终为 PID `7638` / Text `673`，`is_key_window=false`。这两个时间差不是产品端到端输入延迟，也不涵盖输入排队、远程传输或候选窗口。

返回后的 Text 捕获 `text-return` 有 **95 complete / 2 次变化**；[PNG](../artifacts/mac-remote-20261013/results/session-switch01/text-return/first-frame-7917.png) 显示 `BEFORE-SWITCH-01INACTIVE-PID-01`。返回后的 Canvas 捕获 `canvas-return` 有 **156 complete / 155 次变化**，仍为窗口 `674`，PNG 可见新的动画计数 `1307`。两次捕获目标仍为 PID `7638`，fixture 从 `9662.207703` 的 ready 到这些事件使用同一日志与窗口 ID，提供了原实例和状态保留的设备证据。

## 计时器异常、修正及验收

旧观察器用 `dispatch_after` 安排 119 秒收尾，两轮仍在约 119 秒记录周期样本，随后被独立 120 秒 `SIGALRM` 终止，没有正常收尾标记。它说明正常退出没有及时完成，不使此前样本无效。Apple 的文档与开源实现说明，`dispatch_after` 到时异步排队且有默认 leeway；旧实现“119 秒一定完成”的假设不成立。旧版没有回调入口记录，不能唯一归因具体实测延迟。

目前改为单次 `DISPATCH_SOURCE_TYPE_TIMER`、`DISPATCH_TIMER_STRICT`、零 leeway，保留 120 秒信号保护；`deadline_scheduled` 记录计划时刻，`timer_fired` 在查询收尾状态之前记录实际回调。以下五轮完整日志均正常收尾，无 `hard_deadline`：

| 运行 | 回调相对目标延迟 | `observer_stopped` 的 elapsed |
| --- | ---: | ---: |
| `state-now` | `0.131000 ms` | `119.002138 s` |
| `lock01/awake-observer` | `0.053042 ms` | `119.000797 s` |
| `lock01/awake-stable-observer` | `0.131542 ms` | `119.001383 s` |
| `session-switch01/session` | `0.172208 ms` | `119.002400 s` |
| `display-crash01/session` | `0.128417 ms` | `119.002433 s` |

这是本机这几轮的截止验证，不是实时调度保证；主队列阻塞、系统睡眠或进程挂起仍可推迟用户态执行。源端 probe 自身的旧 duration 定时器也曾晚于请求时长，因此各表均使用实际日志时间，不以请求的 60 秒代替实际运行区间。

## 已知缺口与虚拟显示专项

当前只有原生实验工具，**没有正式输入仲裁、控制权租约、持键清理或检测本机切回后停止远端控制的实现**。观察器记录 `session_return_observed` 后继续运行到截止，既不关闭 SCK，也不阻止其他已授权 probe 发事件。不能把“能检测返回”写成“已经避免两端抢输入”。

本轮也没有验收登录界面远控、FileVault 启动前界面、自动认证、其他用户并发登录、权限撤回恢复、任意第三方 APP、完整桌面传输、跨平台客户端融合或整套 IME 路径。私有切出符号和行为没有 Apple 公共 API 的稳定保证；成功只限本机版本、当前权限与已登录会话。

显式虚拟显示的创建、APP 移动、捕获及恢复见 [虚拟显示器设备预研](mac-remote-virtual-display-prestudy.md)。本阶段可独立确认的交叉证据是：`display-lifecycle01` 的显示 `6` 创建／移除过程中，session observer 一直读到 `IOConsoleLocked=true`、session `100014`；这本身不证明窗口移动或输入语义。该证据不能与会话切出时系统呈现的显示 `9` 混为同一个实验。

## 收尾与已测版本

`phase2-finish/identity.txt` 保存本轮二进制与五个源码文件的 SHA256；本地五个源码 hash 已逐项与远端记录核对一致。session 源码为 `a340d114e49b84f3c69d78ebae2f103e9cce3d2b832c7e4a8b0a90c3a8c32d97`。原 probe 的 CDHash 保持 `bb62a2317b48ce7a9f6c7e1f1dd912e9604c6c73`；finish status PID `8028` 在 `10345.278592` 仍记录三项权限为真、on-console 为真。

第二阶段 fixture 使用单独重新构建的测试版本，Mach-O `minos=14.0`、SDK `15.5` 已由 finish 身份记录核对；这不改变第一阶段旧 fixture 最低版本的历史说明，也不表示已经在 macOS 14 运行。

旧 fixture `7070` 达到 1800 秒自测期限，`10317.847091` 记录退出，随后两个窗口关闭。fixture `7638` 收到显式 quit 后在 `10345.329732` 记录退出。最后一个独立 observer `7960` 在 `10373.753432` 正常收尾：session 仍为 `100014`、on-console 为真、锁提示为假、仅有内置 display `1`。

主任务的 `2026-10-13 11:15:33 UTC` 最终进程检查没有残留实验 APP 或 `caffeinate` 进程，并已关闭 SSH master。它是本轮工具清理结果，不代表产品已经实现断连恢复或用户会话的自动清理策略。

## 证据索引与资料

所有本机证据位于仓库根目录 `artifacts/mac-remote-20261013/results/`，被 Git 忽略；以下相对链接仅用于此工作区核对，不代表随仓库发布了原始日志。

| 范围 | 证据 |
| --- | --- |
| 旧 timer／未发生锁定的初始观察 | [lock01/session.jsonl](../artifacts/mac-remote-20261013/results/lock01/session.jsonl)、[session-b.jsonl](../artifacts/mac-remote-20261013/results/lock01/session-b.jsonl)、同目录旧 `session-source.m`／`observer-identity.txt` |
| 锁定及显示睡眠状态 | [state-now/session.jsonl](../artifacts/mac-remote-20261013/results/state-now/session.jsonl) |
| 唤醒、重新睡眠与稳定唤醒 | [awake-observer.jsonl](../artifacts/mac-remote-20261013/results/lock01/awake-observer.jsonl)、[awake-stable-observer.jsonl](../artifacts/mac-remote-20261013/results/lock01/awake-stable-observer.jsonl)；`lock01` 下同名 capture 子目录及 PNG |
| 锁定时输入和原 fixture | [locked-input/probe.jsonl](../artifacts/mac-remote-20261013/results/lock01/locked-input/probe.jsonl)、[fixture-phase2 日志](../artifacts/mac-remote-20261013/results/fixture-phase2/fixture-events-2D58100E-544C-44DA-A7D3-543DE38FA826.jsonl) |
| 切出／切回独立观察时间线 | [session-switch01/session.jsonl](../artifacts/mac-remote-20261013/results/session-switch01/session.jsonl) |
| 同一流、非活动中新流 | [across/probe.jsonl](../artifacts/mac-remote-20261013/results/session-switch01/across/probe.jsonl)、[new-stream/probe.jsonl](../artifacts/mac-remote-20261013/results/session-switch01/new-stream/probe.jsonl) |
| 同实例输入及恢复后图像 | `session-switch01/input-before`、`input-after`、`text-return`、`canvas-return`；[fixture-display 日志](../artifacts/mac-remote-20261013/results/fixture-display/fixture-events-27FC6983-6B09-4DB7-B6BE-DE304CD55846.jsonl) |
| 独立虚拟显示生命周期 | [display-lifecycle01 日志](../artifacts/mac-remote-20261013/results/display-lifecycle01/virtual-display-1DD0A694-B776-4666-A099-7734A10A2F07.jsonl) |
| 最终版本、权限、进程清理 | [identity.txt](../artifacts/mac-remote-20261013/results/phase2-finish/identity.txt)、[status/probe.jsonl](../artifacts/mac-remote-20261013/results/phase2-finish/status/probe.jsonl)、[final-process-check.txt](../artifacts/mac-remote-20261013/results/phase2-finish/final-process-check.txt)、[最后 observer](../artifacts/mac-remote-20261013/results/display-crash01/session.jsonl) |

官方 API 及私有路线来源均于 **2026-10-13** 核对，精确链接集中于 [session 观察器 README](../experiments/mac-remote/session/README.md)：Apple `SessionGetInfo`、`CGSessionCopyCurrentDictionary`、`NSWorkspace` session 通知、Fast User Switching 归档和 Dispatch 文档；Chromium `login_util.cc`／`curtain_mode_mac.cc` 是私有接口的公开实现证据。公开 API、私有符号和本机实验结果在本文分别标注，资料可行性不替代设备验收。
