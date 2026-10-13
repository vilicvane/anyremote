# 任务栏预览面板的画面转发

## 2026-10-12：点击失焦修正，等待整合客户端复验

缩略图显示已由用户确认正常。本轮针对点击时的 inactive，保留真实 Shell 画面与 `SendInput`，在已确认属于当前预览的远端面板上临时设置 `WS_EX_NOACTIVATE`。租约覆盖原生面板的可见期间，直到真正隐藏才恢复；不会在鼠标释放刚进入输入队列时提前恢复，也不会冻结或过滤 APP 的 inactive 画面。改动在现有整合客户端使用的源助手中生效，没有另起一套客户端。

用户代为执行的三组对照保存在 `artifacts/preview-activation-20261012/`：原始物理点击在按住期间使 APP 失焦；临时 NOACTIVATE 配合物理点击仍能选标签，按住期间没有新增 APP 激活消息；直接发送窗口鼠标消息没有完成标签选择。松开时隐藏标签代理仍有一次真实的代理 → 父窗口交接，因此不能声称所有 `WM_ACTIVATE=false` 都消失。

接入后的 VM 回归使用同一 fixture PID 2192 / HWND 6554364，日志增加微秒、QPC 以及与实际绘制共用的 `WM_PAINT.active` 值。证据为 [`guard-cases.json`](../artifacts/preview-activation-20261012/guard-cases.json)、[`guard-source.jsonl`](../artifacts/preview-activation-20261012/guard-source.jsonl)、[`guard-fixture.jsonl`](../artifacts/preview-activation-20261012/guard-fixture.jsonl)：

| 操作 | 独立源端结果 |
| --- | --- |
| 红、绿、蓝缩略图分别按住约 250 ms 后松开 | `source_activate` 分别为 index 0 / 1 / 2；每次点击期间没有 inactive 的 `WM_PAINT`，选择后实际绘制为 active |
| 关闭按钮按下，移出面板再释放 | 没有标签关闭或选择，输入正常释放 |
| 按住缩略图时断连 | 没有误选或误关闭；清理后允许下一次连接 |
| 五轮清理 | 五次租约取得／归还、五次 `detach_complete`；最终鼠标左键释放，自有属性为 0，样式恢复到 2097288（不含 NOACTIVATE） |

最终只读核验见 [`guard-cleanup.json`](../artifacts/preview-activation-20261012/guard-cleanup.json)。fixture 在助手重启时也记录了真正的失焦绘制，已保留在完整日志中；上表按每次源端 `pointer_button` 时间区间核验，未删除这些事件。松开时仍可有代理激活消息，但这三次都在下一次 APP 绘制前恢复；不能据此保证任意第三方 APP 的同步非客户区绘制都不会闪动。Host 实际复验仍需用户确认。

随后用新增 [`Test-PreviewActivation.ps1`](../experiments/shell-preview/Test-PreviewActivation.ps1) 再跑一遍同一实例，五项均通过，汇总见 [`replay-f58c965ef0bb45f39c7e44e14cf9c89c/report.json`](../artifacts/preview-activation-20261012/replay-f58c965ef0bb45f39c7e44e14cf9c89c/report.json)。脚本按本次测量尺寸校验输入坐标，分别保存每轮日志及原生清理检查，并支持离线重算。66 项 Rust 测试及两个实验的全部 target 严格 Clippy 通过。

样式租约只用于专用 VM 中已关联的 Explorer 预览面板。它验证 HWND、PID、线程、会话和窗口类，并用自有公开 `SetPropW` cookie 区分 HWND 复用；只恢复自己添加的位，保留其他样式变化。异步 DESTROY 事件不凭裸 HWND 清理新实例。几何重新采集不结束租约，断连必须等待原生隐藏和清理完成才放行重连；错误显式记录，未新增运行时延迟计时器。强制杀进程无法保证 RAII 清理，这条实验路径尚不应当作已经具备崩溃恢复的正式公共库。

### 初次整合与历史回归

本轮把任务栏预览附着到 `research/` 中已有的 `anyremote-app-client` 主窗口，继续使用其 APP 视频、键盘、输入法、鼠标、窗口适配和原生边框。它仍是预研 Demo，不是正式产品客户端。**整合连接已收到 APP 画面，192 DPI、1600×1000 视口匹配，启动输入交接取得 ACK；随后用户实际试用仍看到点击时的 inactive，以及三个灰色加载中的缩略图，因此交互验收未通过。** 下文已通过的采集、点击和 Host 验收属于先前独立实验客户端，不能直接视为这次整合通过。

首次整合启动还暴露并定位了 [Window Agent DLL 的依赖缺失](../research/docs/window-agent-loading.md)：无 v6 manifest 的目标 APP 使用 Common Controls v5，注入 DLL 静态导入 `GetWindowSubclass` 导致 loader 硬错误。DLL 已增加自身的 v6 依赖，本机 v5/v6 并存加载回归通过；原挂起 fixture 保存 dump 后重启，远端会话保留。修复后的 VM 注入和视口调整已成功。

后续 APP 测试默认使用下面的整合入口；旧独立客户端只保留为采集、输入和焦点的隔离诊断工具。

两个远端助手绑定同一个 HWND/PID，并复用现有会话和 APP 实例。资源归属如下：

| 资源 | 整合后的归属 |
| --- | --- |
| APP 画面、视频编码、普通 APP 输入、窗口大小 | 预研 `anyremote-app-host` 和完整客户端继续负责 |
| 远端显示器 DPI | APP host 唯一负责；预览助手拒绝 `Configure`，断连时不恢复自己未持有的 DPI 设置 |
| Shell 预览画面及预览鼠标 | `shell-preview source --external-app` 负责；逐帧 LZ4 无损传输，独立于 APP 视频编码 |
| APP 身份和焦点 | 预览助手只观察绑定窗口的元数据，并在输入交接完成后执行焦点请求；不采集 APP 像素，不接受 `WindowPointer` |
| Shell DPI 元数据 | 每次发布读取远端 Shell 当前 DPI，不固定为连接初始值 |
| APP 实例和远端会话 | 启动器复用既有实例和 Session 1；停止本轮整合不关闭 APP、不停止会话 |

两条连接之间没有天然的命令顺序，因此交接必须有确认。进入预览或焦点控制前，完整客户端暂停冲突输入，取消本地输入法组词和未完成手势，等待 APP 通道清理 ACK。预览通道再执行自己的有序命令；`Barrier { request }` 只有在源输入线程处理完之前的命令后才更新 `input_ack`。打开时等待新 barrier，避免显示旧面板快照；归还 APP 输入控制时，必须同时看到本次 barrier 的 ACK、`pointer_pressed=false` 及焦点稳定，不能用旧快照中的“未按住”代替确认。交接失败或连接丢失时客户端关闭，避免两个输入控制器继续并行工作；即使已经打开预览、没有等待中的 boundary 回调，APP 主通道断连仍会关闭辅助通道。barrier 本身不代表异步 Shell 激活已经完成。

附着模式还补齐了末次快照处理：若预览关闭与 APP 最终激活合并在同一次更新，释放鼠标后立即重放该次焦点信息，不再等待后续画面。相应回归覆盖最后一帧后不再更新的情形。透明边缘、独立阴影和图标到浮层的凸包通行区域继续复用已有预览组件；没有增加悬停延迟计时器。

运行证据保存在 `artifacts/shell-preview-integrated-20261012/c9cf90c5193f448198289051e6d53643/`。其中 `client-91eb7b62f6734496a05e8ece4acef882/client-trace.jsonl` 记录 `shell_input_boundary` → `shell_input_acquired` → `shell_input_released`；`host-view-29a12b78ea464d26b3f616080d79c403/capture.png` 为 Host 实际完整客户端画面。该 VM 本轮使用 Microsoft 软件 H.264 编码、D3D11 解码，不代表硬件编码性能验证。首次连接还曾在视口请求的 5 秒期限内未收到 ACK，重新打开后成功；该冷启动问题单独追踪，不计为已解决。

最终构建重新启动的独立运行 `147d5c6d85be4d2ebea5a71086c3d700/readiness.json` 记录：同一 fixture PID 8968，首次连接直接收到画面，DPI/尺寸匹配，启动交接约 349 ms 完成，6 次输入 ACK、0 次拒绝。该次没有复现视口超时；host 已增加几何安装完成、输入处理完成、响应开始写入三处非阻塞阶段日志，为后续复现定位。55 项预览库测试、126 项完整客户端测试及预览库严格 Clippy 通过；Window Agent 的 debug/release 依赖加载测试通过。research 全 bin 严格 Clippy 仍有 `microphone.rs` / `system_passkey.rs` 的已有警告，未在本轮扩大修改范围。用户交互验收仍待反馈。

新增入口：

- [`Export-ResearchAdapter.ps1`](../experiments/shell-preview/Export-ResearchAdapter.ps1)：生成 `research/crates/shell-preview-adapter` 客户端快照；预研构建只引用本仓库内的快照与 registry 依赖，没有跨仓库构建依赖。源文件及快照文件哈希保存在 `snapshot.json`。
- [`Start-IntegratedDemo.ps1`](../experiments/shell-preview/Start-IntegratedDemo.ps1)：核对当前 APP 身份及会话，建立本轮网络配置，启动 APP host 和外部 APP 模式的预览助手。记录保存在 `artifacts/shell-preview-integrated-20261012/<run-id>/run.json`，默认最新入口为同目录的 `demo.json`。

先按[实验 README](../experiments/shell-preview/README.md#research-client-integration--2026-10-12)导出快照、构建源助手和预研二进制，再从正式仓库根目录运行。已有独立实验源助手应先按自己的记录停止；此入口不会自动停止未知实验进程。

```powershell
$fixture = Get-Content artifacts/shell-preview-20261011/fixture.json -Raw | ConvertFrom-Json
./experiments/shell-preview/Start-IntegratedDemo.ps1 `
  -TargetPid $fixture.pid -TargetWindow $fixture.hwnd `
  -ExpectedExecutable $fixture.exe -NoClient
./experiments/shell-preview/Start-IntegratedDemo.ps1 -Reopen
./experiments/shell-preview/Start-IntegratedDemo.ps1 -Stop
```

`-NoClient` 只准备源端，省略则同时打开完整客户端；`-Reopen` 复用本轮记录，`-Record` 可指定其他记录入口。默认 APP 视频为 QP 18、24 Mbit/s、60 FPS，本 fixture 不启用 Passkey。停止时核对本轮 PID、启动时间和路径，等待输入清理，只回收本轮助手及网络资源，保留 APP 和会话。

### 原生 Shell 对照修正了失焦画面的解释

[原生对照记录](../artifacts/shell-preview-20261011/c7741c0dc6a7483d8693aa45f6589c4b/native-focus-control-findings.md)在关闭 Host 客户端、不发送 QUIC 命令的情况下，直接操作 VM 中同一 APP 的任务栏预览。两次点击都出现 APP → Shell island → 隐藏标签代理 → APP 的前台变化；fixture 日志记录按住期间 `WM_ACTIVATE=false`，松开后恢复激活。这是源端真实 Shell 的行为。

此前焦点过渡修复避免的是把这段过渡反复映射为本地主窗口激活变化，并不保证 APP 捕获画面的非客户区或自绘内容始终呈现激活样式。若 APP 根据失焦重画，原始画面仍会如实传来。按住截图中的 Aero Peek 遮住了部分 APP，不能单独用该截图证明完整的 `INACTIVE` 字样；失焦结论有源窗口事件日志支持。原生对照为 96 DPI，先前转发日志没有时间戳，尚不能据此量化转发是否延长了失焦时间。

### 用户回归后的诊断：灰色缩略图与 inactive 是两条问题

用户截图对应运行 `artifacts/shell-preview-integrated-20261012/9b630d98af204d5f978eec293017dfcc/`。本轮已经找到下述源端原因，但新构建的实际部署回归仍在进行，**不能据此把整合客户端标为通过**。

**三张灰色加载占位图已经存在于远端 Shell。** [`fixture-user-observation.jsonl`](../artifacts/shell-preview-integrated-20261012/9b630d98af204d5f978eec293017dfcc/fixture-user-observation.jsonl) 记录 fixture 提交 400×215 缩略图时，`DwmSetIconicThumbnail` 返回 `0x80070057 / E_INVALIDARG`，而同轮 720×440 的 Peek 位图提交成功。随后受控尺寸对照中，160×100、200×108 提交成功，300×160、399×214、400×215 被拒绝。因此这三张占位图不能归因为 QUIC 丢帧或客户端没有刷新。

在本机与 VM 相同的 `dwmapi.dll` 10.0.26100.9278 中，静态分析和受控 API 对照定位到普通缩略图提交路径的尺寸检查：按调用线程的 `GetDpiForSystem()` 缩放 200 DIP，再按主显示器工作区比例计算范围。这不同于窗口所在显示器的 `GetDpiForWindow()`；本轮 APP 主窗为 192 DPI 时，进程的系统 DPI 仍是 96。新建、未注入的 fixture 在 96 → 192 切换后也保留这一差异，证据为 [`fresh96-to192-dwm.jsonl`](../artifacts/shell-preview-integrated-20261012/fresh96-to192-dwm.jsonl)。

这个结论只用于本轮受控的传统 `RegisterTab` 代理窗口，**不是所有 DWM 缩略图都只有 200 DIP 上限**。该版本还有内部 tab-owner 属性对应的另一条路径；本 fixture 不具备该属性，也没有为实验设置私有属性。现代 `WindowTabManager` 的上限未由本轮验证。完整证据、位图所有权及边界见 [taskbar-tabs 的尺寸说明](../experiments/taskbar-tabs/README.md#thumbnail-sizing-in-the-lab-fixture)。本轮源码修正仅让自有 fixture 及其 legacy mirror 把提交位图等比缩小到请求尺寸、观察到的普通路径范围和原图尺寸的交集，不改变通用采集或视频传输的图像尺寸；每次调用仍记录真实 HRESULT。修正后的真实 Shell 预览与整合客户端表现需要重新验收。

**点击时的 inactive 仍是真实的远端失焦，不能用本地窗口没有失焦来宣称已修复。** 本轮 [`client-trace.jsonl`](../artifacts/shell-preview-integrated-20261012/9b630d98af204d5f978eec293017dfcc/client-34a13e86c29345deaefe2dad9e82721e/client-trace.jsonl) 在约 50.711 秒记录 Host 主窗激活，直到约 93.295 秒才记录下一次失焦；两者之间的预览点击没有额外的 Host `local_window_activation=false`。对应 [`preview-user-observation.txt`](../artifacts/shell-preview-integrated-20261012/9b630d98af204d5f978eec293017dfcc/preview-user-observation.txt) 中，generation 67、75、82 均为以下顺序：

| 远端事件 | APP 状态 |
| --- | --- |
| 真实 Shell 鼠标按下 | `active=false`、`focus_transition=true` |
| 真实 Shell 鼠标释放 | `active=true`、`focus_transition=false` |

这些点击之间没有客户端主动请求失焦。源日志未带时间戳，因此可以确认顺序，不能量化持续时间。此前原生对照已经独立记录 APP → Shell → 隐藏代理 → APP 的实际前台变化；若 APP 在这段时间重画 inactive 样式，正常转发仍会显示它。

fixture 另有一个释放阶段的异步交接：隐藏标签代理收到激活后，原先把父窗口操作排入消息队列。本轮源码已改为同线程同步 `SendMessage`，在代理处理返回前更新标签并激活父窗口，同时避开 `RefCell` 重入借用。这只修正 **Shell 释放后代理 → 父窗口** 的交接，不会消除鼠标按下时 **APP → Shell** 的失焦，也不等于已经证明画面不会短暂呈现 inactive。实现没有冻结旧画面或延迟显示来遮住它。

### UIA 语义激活替代：本轮未找到可调用入口

为验证保留原生预览像素、但用语义动作替代 Shell 鼠标按下的可能性，新增 VM 专用 [`semantic_preview_probe`](../experiments/shell-preview/examples/semantic_preview_probe.rs)。它检查真实面板的 RawView 树，并在三张缩略图的物理坐标处调用 `ElementFromPoint`；若找到候选动作，可以调用 Invoke、SelectionItem 或 Legacy 默认动作，并关联 fixture 的真实 `WM_ACTIVATE` 日志，而不是只检查最终前台窗口。探针有界退出，诊断观察期限不进入产品输入路径。

同一未注入的 fixture PID 2404 / HWND 3866992 保留到两轮结束。现有 UIAccess source 负责打开实际预览；UIA 探针在同会话以普通 medium 权限运行：

| 显示 DPI | 实际源预览 | UIA 树及三个卡片中心的结果 | 证据 |
| --- | --- | --- | --- |
| 96 | 650×160 | 只有 XAML island、ContentBridge、InputSite 三个容器；没有缩略图子项，Invoke / SelectionItem 不可用，Legacy 默认动作为空 | [`semantic-native96-points.json`](../artifacts/shell-preview-integrated-20261012/semantic-native96-points.json)、[`frame.json`](../artifacts/shell-preview-integrated-20261012/semantic-uia96-open4/frame.json) |
| 192 | 1300×315 | 三个物理点仍只命中 InputSite，树和可用动作结果相同 | [`semantic-native192-points.json`](../artifacts/shell-preview-integrated-20261012/semantic-native192-points.json)、[`frame.json`](../artifacts/shell-preview-integrated-20261012/semantic-uia192-open/frame.json) |

六次探针均正常结束，没有输入注入或 `SetFocus`。观察期间没有新增 fixture `WM_ACTIVATE` 事件，是因为这些检查只读，**不是语义点击已成功避免失焦**：没有发现能调用的缩略图动作，所以该替代方案在本轮环境中未能继续到动作验证。结果也不能扩大为其他 Windows 构建、权限上下文或所有 Shell 面板都不存在此类接口。

后续代码复核还发现该版探针未保留 child/sibling 查询及 pattern 查询失败的 HRESULT，会把正常空节点和 provider 访问错误都表现为“未取得节点或动作”。因此上表只能证明当时客户端未取得这些接口，尚不能排除访问错误。继续验证须保留原始 HRESULT、空指针和 provider 信息，并区分普通 medium 与 UIAccess 调用上下文。

### 2026-10-12 本轮修正后的部署检查

缩略图尺寸策略和 fixture 的同步激活修正已部署。`artifacts/shell-preview-integrated-20261012/b14b7632da1e4e07988acc35eeaa784d/fixed-preview/preview.bmp` 显示三张彩色缩略图，fixture 日志确认点击选中绿色标签。直接向受控 proxy 发送激活消息的状态回归也通过：已最大化窗口选标签后仍最大化，最大化后最小化、再选标签恢复后仍最大化。这项状态回归不是物理鼠标无失焦测试。

另一次保留同一实例的 96 → 192 DPI 回归使用 `81efd61105354d80a0a6d798a1a9c7fb/`：进程 system DPI 保持 96，窗口 DPI 为 192。Shell 请求 400×215，fixture 提交 200×107，三次 `DwmSetIconicThumbnail` 均成功，`dpi-change-preview/preview.bmp` 实际显示三张彩色缩略图；点击蓝色卡片后日志确认 index 2，父窗口恢复 active。**日志仍记录点击期间 `WM_ACTIVATE=false`，因此 inactive 没有被本次修正解决。** 原始图片缩小仅发生在受控 fixture 提交给 DWM 之前，通用预览捕获和传输没有修改。

后一次整合客户端已打开，收到 1600×1000、192 DPI APP 图像，视口就绪，观察时输入 102 次接受、0 次拒绝；这是连接及画面证据，不替代用户交互验收。尺寸算法的 4 项测试、taskbar-tabs 全 target 严格 Clippy 通过；UIA 探针严格 Clippy 通过。没有新增产品延迟计时器。

## 已验证的独立实验基线

2026-10-11，在专用 Windows 11 VM 中验证：把远端原生任务栏预览面板捕获为像素，经 QUIC 传到 Host，再把点击传回远端 Shell。已拿到红、绿、蓝三个原生标签预览，并通过同一链路选择绿色标签、关闭蓝色标签。源程序日志确认执行了对应动作。

实现位于独立、MIT、`publish=false` 的 [shell-preview 实验](../experiments/shell-preview/README.md)。它复用正式仓库的 `anyremote-windows-capture`，尚未接入完整产品客户端。本轮“画面转发”使用逐帧 LZ4 无损压缩，没有接入 H.264 等视频编码器。

先前独立实验客户端默认最小化启动，通过本机任务栏图标的悬停打开预览。它把这个入口与一个明确绑定的远端 APP HWND/PID 接通：还原本地窗口可查看并点击实际 APP，任务栏浮层仍显示该 APP 的远端原生预览；同时加入原生 DPI 和双向焦点同步。**真实 VM 网络探针通过 DPI、焦点与恢复验证；最终三标签实验的 Host 组合验收也已通过，用户确认“正常弹出并能操作”。** 下文保留各阶段证据，不将这次验收扩大为完整客户端整合、所有 APP 或全部 Shell 用法的兼容性结论。

人工试用曾暴露浮层模糊、点击丢失和测试 APP 未激活父窗口的问题。会话生命周期、钩子命中判断及 fixture 的父窗口激活均已修正；用户先确认文字清晰，再在第三轮确认弹出和操作正常。

## 实际捕获的是哪个窗口

预览面板由远端 Explorer 绘制。源助手先用 UIA AutomationId `Appid: AnyRemote.Lab.Tabs.Source` 找到真实任务栏按钮，再把远端指针移到按钮上，让 Shell 打开面板。助手常驻该用户会话；打开面板和后续输入直接走 QUIC，不再逐次启动交互诊断进程。

本机实测找到的面板载体是 `XamlExplorerHostIslandWindow`，进程为 Explorer。这个 HWND 的矩形是整个 1920×1080 显示区域，直接按 HWND 外框裁切会得到过大的空白。普通 `EnumWindows` 也不能作为唯一发现方式；实现结合打开期间的 WinEvent SHOW 与窗口身份检查识别该 XAML island。

WGC 对这个 HWND 返回带 alpha 的像素，其中真正面板约为 650×158。源码扫描非零 alpha 的范围，要求它不是整幅不透明图像，且位于选定任务栏按钮附近，然后只发布这个范围。圆角、标题、三幅缩略图和采集到的边缘 alpha 都来自 Shell；这不意味着 WGC 一定包含桌面合成器的完整阴影。上一轮客户端把预乘 alpha 合成到独立窗口背景，新增客户端则通过自己的非激活 layered popup 保留与本机桌面的透明合成。两者都没有按标签结构重画面板。

默认采用窗口 WGC。即使指定 `-Monitor`，XAML island 仍使用窗口捕获：监视器最终合成图已经失去用来定位这个透明载体的 alpha。`-Monitor` 仅为非 island 面板保留监视器裁切分支，本轮没有把该分支列为已验证能力。

## 已有实测证据

证据根目录为本机 `artifacts/shell-preview-20261011/`，以下路径均相对此目录。图像通过 `probe` 的 QUIC 接收端保存；动作结论同时核对源 fixture 的日志，不以“发送成功”代替实际执行。

| 项目 | 实际结果 | 证据 |
| --- | --- | --- |
| 原生三标签面板 | 接收到红、绿、蓝三项，标题与棋盘图像完整可见；650×158，`window-alpha-crop`，类名 `XamlExplorerHostIslandWindow` | `71f98c9a4f4449e08510a655c25c886a/window-probe/preview.bmp`、`frame.json` |
| 上一轮 Host 独立测试窗口 | 原生 Win32 客户端实际接收并显示三标签，保留圆角并正确合成 alpha；已检查窗口渲染截图。这不是新增任务栏悬停浮层的截图 | `72258dc3f6444581a4e9ddc89919f05e/host-client.png`、`host-window.json` |
| 选择绿色标签 | 远端 Shell 触发 `source_activate`，`index=1`、`tab=262844`；接收端随后报告预览生命周期结束 | 同轮 `select-green/evidence.txt`、`click.json` |
| 关闭蓝色标签 | 远端 Shell 触发 `source_close`，`tab=3736636`、`remaining=2` | 同轮 `close-blue/evidence.txt` |
| 源实例与标签对应关系 | 历史 fixture PID 10600，三个标签 HWND 为 262854、262844、3736636 | 同轮 `select-green/evidence.txt` 的注册及发布日志 |
| 后续选择、关闭 | 选择红色标签记录 `source_activate index=0`、sequence 12；关闭绿色标签记录 `source_close remaining=1`、sequence 13 | `f35b7d8d827d44bca7ab05ab6ce724be/action-evidence.txt` |

`fixture.json` 是验收入口，会随 fixture 重建更新。本轮重建时记录过三标签实例 PID 4244，不能用这个入口证明历史 PID 10600 的状态，也不能把旧 PID 当成当前存活保证；上表历史动作使用各轮保存的日志核对。

源日志中的 `island_alpha` 与 `island_alpha_bound` 还记录了 Shell 展开动画时范围发生变化。稳定帧的矩形例如 `[989,862,1639,1020]`；矩形和 generation 会随本次显示更新，不能把某张截图的位置当成以后固定的输入坐标。

追加验证覆盖了以下生命周期场景。测试直接通过 QUIC 操作真实 Shell，源 fixture 独立日志用于排除意外激活或关闭。

| 场景 | 实际结果 | 证据 |
| --- | --- | --- |
| 快速关闭并重新打开面板 | 同一个 Shell island 再次显示时分配新 generation，继续收到像素 | `1c4f3779793d4538b90765020495f4ef/safety-evidence.txt` |
| 旧 generation 输入 | 三条旧输入均以 `stale preview generation` 拒绝 | 同上 |
| 关闭按钮按下后拖出释放 | `(416,20)` 按下，`(-20,-20)` 释放；fixture 没有新增关闭 | 同上 |
| 按住关闭按钮时断连 | `(416,20)` 按下后连接断开，源记录 `cancel pressed=false`；fixture 没有新增动作 | 同上 |
| 点击透明像素 | `(0,0)` 不能开始手势，后续无所属按键的释放也被拒绝；fixture 没有新增动作 | 同上 |
| 取消后面板消失 | VM 桌面截图中预览面板已消失，源 APP 保留两项 | 同轮 `after-blur.png` |
| 按住关闭按钮时停止源助手 | `(200,20)` 按下后发送命名停止事件；依次记录 `cancel pressed=false`、`shutdown_complete pressed=false` 并退出；fixture 没有新增关闭 | `9d199a629bfb455f8113e99d925541e9/shutdown-evidence.txt` |

这里的取消与重开是协议侧实测。新增悬停浮层通过鼠标区域和实际前台窗口变化判断收起；下文单列 VM UI 验证，不能与协议 `Blur` 的证据混为一项。

## 新增本机任务栏悬停入口

公开 DWM 接口提供缩略图位图和 Peek 定制，没有提供在 Explorer 原生预览面板中嵌入任意交互视频控件的接口。`DwmSetIconicThumbnail` 接收窗口或标签的静态位图；`DWMWA_DISALLOW_PEEK` 禁止的是悬停缩略图时的全尺寸 Peek，并不能用来禁止任务栏预览面板。参见微软的 [DwmSetIconicThumbnail](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticonicthumbnail) 和 [DWMWINDOWATTRIBUTE](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute) 文档。

本轮新增方案使用应用自有的透明浮层。客户端先用 UIA 验证属于自身 AppID 的任务栏按钮，只在该按钮范围内覆盖一个 `alpha=1/255` 的输入窗口，用来捕获悬停并避免 Explorer 默认预览与远端面板竞争。其他 APP 的按钮不覆盖，也不注入或修改 Explorer。视频浮层显示远端的原始预乘 BGRA，按本机 DPI 等比缩放，放在按钮上方并限制于显示器工作区。

曾尝试在按钮按下时隐藏覆盖窗口，再用 `SendInput` 原位重发按下事件给 Explorer。两轮严格 VM 检查都发现首次点击未还原窗口，即使注入返回成功，或先发送零位移 MOVE 再 DOWN，仍不能建立正确行为。因此已取消这条点击接力方案，不再宣称保留 Explorer 全部原生交互。

现在覆盖窗口接收完整的左键手势，直接控制自己的客户端主窗：最小化时还原、后台时前置、已在前台时最小化；移出按钮或超过系统拖动阈值则取消这次点击。右键提供客户端主窗自己的标准系统菜单。VM 已验证首次点击还原并取得前台、再次点击最小化，以及右键菜单出现和收起。它不支持 Explorer Jump List、Shift／中键新建实例、任务栏拖动排序，也不再向 Explorer 重发按钮事件。远端视频浮层仍显示真实原生面板像素，这项本地按钮策略不会把远端标题、缩略图或关闭按钮改成结构化重绘。

客户端默认最小化，未绑定 APP 时标题是 **AnyRemote - Taskbar Video Preview**；绑定后更新为 **AnyRemote — 源窗口标题**。从按钮移入浮层时，中间的连接区域保持展开；移出按钮、浮层和连接区域，外部点击，或者实际前台窗口变化时，客户端收起面板并发送取消。未绑定 APP 的主窗口保留只读诊断画面；绑定后主窗口展示实际 APP 并转发鼠标移动和左键。原来的 **Open preview** 按钮已移除。目前限定主显示器的底部任务栏，未验证副任务栏、竖向任务栏及自动隐藏。

此前悬停版本的 8 项单元测试和全部 targets 的严格 Clippy 检查通过；这是旧版本的检查数，不是本轮 APP/DPI/焦点组合的验收结果。新增 [`examples/hover_fixture.rs`](../experiments/shell-preview/examples/hover_fixture.rs) 只允许在 `ANYREMOTE-LAB` 中运行：读取已经保存的面板 BMP，在客户端请求打开时发布这张图像，记录命令。它不建立源端连接，也不对真实源窗口执行动作，目的是隔离“源端与客户端在同一桌面，源移动鼠标反过来打断本机悬停”的反馈。该 fixture 只能证明本机悬停、收起和按钮处理，不能证明新一轮真实采集、QUIC 或远端标签激活／关闭。

完整 UI 验收记录为 `artifacts/shell-preview-20261011/hover-acceptance-latest.json`，对应 VM 目录 `C:\AnyRemoteLab\shell-hover-20261011\acceptance-903dae21597441aca82c7576acdee5f3`，结果 `passed=true`。下表都是该记录图像 fixture 的客户端 UI 结果，不是新增真实源 APP 动作证据。

| 场景 | 结果与断言 | case |
| --- | --- | --- |
| 仅覆盖自己按钮 | shield 矩形与独立 UIA 查询到的自身 AppID 按钮完全相等 | `01-anchor` |
| 悬停打开 | 显示 650×158 浮层，矩形 `(1034,866)–(1684,1024)`；浮层不取得前台，主窗仍最小化 | `02-hover-open` |
| 浮层点击 | 记录对应 generation 的按下、释放 | `03-popup-click` |
| 按住后移出释放 | 保留负坐标释放 `(-1004,-837)`，随后 `Blur`；浮层隐藏 | `03b-release-outside`、`04-leave` |
| 按钮第一次点击 | 主窗 `iconic=false` 且 `foreground=true` | `05-owner-click-first` |
| 按钮第二次点击 | 主窗再次最小化 | `06-owner-click-second` |
| 再次悬停 | 新 `Open` 后浮层重新显示 | `07-reenter` |
| 连续 20 次点击 | 注入循环中不插等待；收到严格交替的 40 个按下／释放边沿 | `08-rapid-clicks` |
| 自有右键系统菜单 | 同进程 `#32768` 菜单显示，随后取消并确认消失 | `09-system-menu` |

清理结果 `closed=true`、`left_released=true`。已检查的 `artifacts/shell-preview-20261011/hover-ui.png` 显示浮层位于本客户端任务栏按钮上方，透明圆角正常。可复跑脚本为 [`Test-HoverFixture.ps1`](../experiments/shell-preview/Test-HoverFixture.ps1)，要求先部署 fixture 和 BMP，再在 `ANYREMOTE-LAB` 的普通交互会话 1 内执行。脚本只操作 VM 鼠标并在结束时恢复位置，没有使用 Host 输入；其中有界等待用于验收观察，客户端运行路径没有对应的轮询定时器。

新版真实客户端随后已在 Host 启动并完成 QUIC 建连。只读检查确认主窗口最小化、任务栏覆盖窗口可见，DPI 为 192，按钮区域为 `[2610,2064,2698,2160]`；记录在 `artifacts/shell-preview-20261011/host-hover-ready.json`。此检查没有移动 Host 鼠标，也不代表用户已完成实际悬停和远端点击验收。

## 传输和输入语义

### 本轮新增的 APP、DPI 与焦点连接

`-TargetWindow` 和 `-TargetPid` 一起指定真实 APP 主窗口；`-AppId` 指定它在远端任务栏中的组。源端保留进程句柄并核对 HWND/PID/线程身份，分别捕获这个 APP 与 Explorer 预览。注册给任务栏的虚拟标签不会被当成独立可采集窗口。客户端的主窗口和悬停浮层因此操作同一源实例，不会在点击缩略图时另起 APP。目前主窗口只转发鼠标移动和左键，尚无键盘、输入法或滚轮接入。

客户端发送本地 APP 承载窗口的真实 DPI。`-RemoteDisplay` 将其转换为缩放比例，只通过当前 VM 会话的 remote IDD 控制接口修改私有显示路径 0，让 APP 与 Explorer 都获得系统 DPI 变化。96、144、192 DPI 分别对应 100%、150%、200%；不是把旧位图放大，也不修改 Host 或 VM 控制台显示设置。三标签 fixture 使用 PMv2，按 `WM_DPICHANGED` 调整窗口、控件和字体。状态栏分别显示 Local / APP / Shell DPI；只有观察到实际 DPI 与匹配尺寸的新帧，才能证明调整完成，IOCTL 返回成功本身不够。

APP 获得匹配 DPI 的图像时，客户端按源像素大小调整正常窗口大小并限制在本机工作区。它同时记录 DPI 与已适配的帧尺寸：`GetDpiForWindow` 可能先于 APP 处理 `WM_DPICHANGED` 返回新值，最终尺寸到达后仍需再次适配，不能把中间尺寸当作完成。源尺寸稳定后保留用户调整。任务栏浮层按本地任务栏 DPI 与源 Shell DPI 的比例定位。若 APP 承载窗口和主任务栏位于不同 DPI 的显示器，当前单个远端显示路径优先跟随 APP 承载窗口，浮层仍可能缩放；这种混合 DPI 组合不属于本轮验收。

焦点使用 `WindowFocus { active, request }` 和源端 `focus_ack`、`focus_revision` 同步。本地失焦先取消所属手势，再请求源 APP 真正失焦；源端通过自己位于屏幕外的可激活辅助窗口承接前台，而不是伪造 `WM_KILLFOCUS`。源端状态变化可请求本地承载窗口前置或回到先前的外部窗口。递增请求号阻止旧状态覆盖新本地意图，ACK 与独立远端变化分开处理，避免本地请求的回声再次抢焦点；重连从收到的 ACK 后继续编号。Win32 前台转换可能异步完成，源端观察实际结果后再确认。Windows 拒绝请求时会报告失败，不能将请求提交当成焦点已切换。Host 外部窗口的前台切换仍受系统策略约束，已观察到拒绝时的错误提示；远端的 UIAccess 不赋予本地客户端无条件抢占 Host 前台的权限。

`-UiAccess` 仅为本实验在 VM 内启动具有 UIAccess 的源助手，支持后台源进程的真实前台切换。当前 guest 管理命令运行在会话 0 的提权 AnyRemoteLab 用户下；启动器先创建临时 SYSTEM 计划任务，再通过 WTS 获取并复制普通交互用户的 token，在副本上启用 UIAccess。启动前核对会话、SID、完整性级别和文件哈希，源助手仍是普通用户进程。这个临时 token 启动器只允许 `ANYREMOTE-LAB`，不是正式部署方案。产品若采用 UIAccess，应使用受信代码签名、`uiAccess="true"` 清单及受保护的安装目录，并核对微软限定的适用范围；签名本身不代表完整部署要求已满足。参见微软 [UIAccess 要求](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)。本轮不修改证书库、UAC 策略或账户权限。

断连和源端停止会撤销手势、释放辅助前台窗口，并请求恢复源端启动时的私有显示 DPI。重连在发送初始状态前，等待上一连接的恢复完成并发布最终快照；事件通知直接唤醒等待，没有轮询或固定延迟。握手期限限制失败等待，源停止会唤醒并拒绝连接；恢复未完成时也不接受控制命令。`Session.ps1 -Stop` 再把整个实验会话送回控制台，关闭专用 anchor，并恢复原 `fixture.json` 的精确字节。这两层清理不能互相代替。

`window_probe` 已在真实 VM 中通过以下步骤。证据目录是 `artifacts/shell-preview-20261011/window-probe-714b11181cfb4597a4252767f5813677/`；`result.json` 为 `passed=true`、`restoration_errors=[]`、`test_error=null`。全部步骤保持同一个 APP PID 5152、HWND 524638。

| 步骤 | 观察结果 | 证据文件 |
| --- | --- | --- |
| 初始 100% 与重复请求 | APP/Shell 都是 96 DPI，完整帧 566×313 | `00-initial.json`、`01-dpi-96.json` |
| 切到 200% | APP/Shell 都是 192 DPI，完整帧 1138×629 | `02-dpi-192.json` 及同名 BMP |
| 切到 150% | APP/Shell 都是 144 DPI，完整帧 852×471 | `03-dpi-144.json` 及同名 BMP |
| 再切到 200% | APP/Shell 都是 192 DPI，重新收到完整帧 1138×629 | `04-dpi-192.json` 及同名 BMP |
| 失焦／激活／再失焦 | `active=false/true/false`，实际 foreground 在辅助窗口 1049654 与 APP 524638 间切换；请求 ACK 为 1/2/3 | `05-focus-inactive.json` 至 `07-focus-inactive.json` |
| 恢复 | APP/Shell 返回 96 DPI、566×313，原 APP 重新取得前台，ACK 为 4 | `08-restore-dpi.json`、`09-restore-focus.json` |

本轮源部署记录 `2787bdfd54dc48e39e4d684cdcab0a09/run.json` 确认源助手 PID 9268、会话 1，实际 token 为 `ui_access=true`、`elevated=false`。同目录 `geometry.jsonl` 中四次原生焦点调用均 `accepted=true`，随后实际前台确认均 `confirmed=true`；这不是仅以协议 ACK 推断焦点。

静态 APP 的 DPI 增长暴露了 WGC 问题：首帧的内容尺寸超过旧纹理，丢弃它并 `Recreate` 后可能一直没有完整新帧。仅关闭 session 并复用旧 pool 也返回了 `E_UNEXPECTED`。现在仅在这个不完整增长路径上完整更换 pool 和 session、重绑到帧事件，并保留捕获选项、item 及 GPU 设备。本轮诊断记录了两次成功更换 pool，静态 APP 随后交付完整帧；没有新增刷新定时器。公共采集库中的临时诊断已移除，实验本身的几何日志仍保留。

移除诊断后的源部署 `8fbbf413eb044712b0881dcf08008b55` 已完整复跑通过，结果位于 `window-probe-b374f87dd4464d6b94c8af1b0b049433/result.json`，入口 `window-probe-final.json` 记录 `exit=0`。以下追加检查也已完成；它们分别证明真实源动作、采集资源所有权和客户端焦点顺序，不能合并成未经人工验收的 Host 使用结论。

| 检查 | 结果 | 证据 |
| --- | --- | --- |
| 真实 APP 鼠标点击 | 在 APP 像素坐标 `(93,260)` 发送按下／释放；源 fixture 独立记录 `oracle_reorder`，PID 5152、sequence 63 | `app-click-ab62838343104bd09fe5f961d01d2a87/10-app-click-input.json`、`app-click-source.jsonl` |
| 点击后的真实任务栏预览 | 仍能捕获 `XamlExplorerHostIslandWindow` 的 650×160 原生面板，模式 `window-alpha-crop` | `8fbbf413eb044712b0881dcf08008b55/preview-after-app-click/frame.json`、`preview-final.json` |
| 捕获帧资源生命周期 | 实际 VM 集成测试通过，覆盖持有帧跨越 resize、关闭源与释放 capture 后的完整像素 | `capture-ownership-test.txt`，`frame_outlives_capture_and_preserves_complete_pixels` |
| 本地真实窗口＋模拟源焦点状态 | 本地得失焦、远端得失焦、合并 ACK／独立变化及无回声检查通过；测试窗口已关闭 | `window-focus-ui-latest.json`，guest `acceptance-94e9b0f400a64887a396802875a4ddeb` |

点击探针自身只判断协议及图像交付，保留 `source_action_verified=false`；上表的 APP 动作结论来自单独的源日志，不能只引用 probe 的 `passed=true`。上述阶段的 workspace 检查、shell-preview 的 20 项测试、三标签 fixture 的 1 项测试、所有 targets 的严格 Clippy 及 capture crate 打包验证均通过；旧悬停版本的 8 项测试仍仅作为历史记录保留。该阶段尚未完成 Host 用户组合验收，最终结果见下文。

最终交付的源部署 `08c2459758cf4ad2a86133352f4203a3` 再次通过完整 DPI／焦点探针：`window-probe-delivery.json` 记录 `exit=0`，`window-probe-f75db40eb52a432782629677b47a4ca2/result.json` 为 `passed=true` 且无恢复错误。`host-window-ready.json` 的 PMv2 观察确认 Host 客户端 PID 9928 已还原并可见，标题 **AnyRemote — AnyRemote VM Tab Source**，192 DPI、物理客户区 1154×709。`host-connected-source.jsonl` 同时确认原 APP PID 5152 为 192 DPI、画面 1138×629，已处理失焦请求 ACK 5。这是本轮交付时的就绪快照，当时尚未完成用户的任务栏浮层与 APP 组合验收，最终结果见下文。

`Test-WindowFocus.ps1` 用模拟源状态单独检查本地焦点顺序；其证据范围与上述真实 VM 网络探针不同。会话恢复的独立证据保存在 `session-ffe9949a167340c6a8d2c8c5c2ecb498/session.json`：`state=stopped`、provider DLL 与 APP 位置恢复通过、`cleanup_errors=[]`，专用 anchor 已关闭，原共享 fixture 记录恢复成功。备份基线 SHA-256 为 `5BAF315EA43F6A7F3F8D19F0FA8BB5F509214A818EF46966E0AEBA935F2F4AA9`；该归档不依赖会被下一轮覆盖的顶层 `session.json`。

### 人工试用后的回归排查

2026-10-11 21:02，旧 SessionOnly 控制器的一小时期限结束，会话退回控制台。`user-popup-failure-source.jsonl` 记录实际 APP/Shell 已回到 96 DPI，而客户端仍为 192 DPI：650×158 的旧密度预览因而显示为 1300×316。这解释了变大、模糊；先前 192 DPI 的交付快照不能证明会话后来仍保持同样状态。

实验会话现改为明确停止的控制器生命周期，没有运行时到期时间。`Session.ps1 -Status` 核验控制进程的 PID、创建时间、路径、所属会话及线程，以及控制器所有权、计划任务无期限设置、会话状态和对应 remote IDD 接口；不再只相信旧记录的 `active`。源助手在专用会话失效时取消输入，发布带 `unavailable` 原因的终端状态并清空像素；客户端清除 APP 和浮层、停止发送输入，随后断连也保留原原因。QUIC 测试确认，失效发生在一幅大帧传输期间时，会先完整发送该帧，再发送终端状态及 FIN，避免留下截断帧。

另修复了一项可复现的焦点顺序问题：按住预览按钮时收到远端 APP 激活，客户端先转发释放，再应用激活，避免自己提前收起浮层并取消点击。`hover-focus-fix-result.json` 对应 VM 目录 `acceptance-c744fd19178e4799b2c8ed1499ebc790`，结果 `passed=true`、`closed=true`、`left_released=true`。这轮使用真实 VM 鼠标和窗口、模拟源 APP 焦点，覆盖持键期间激活、移出释放、20 次连续点击、任务栏按钮和中立窗口焦点；它证明客户端顺序，不证明真实远端 Shell 点击已经恢复。当时的 22 项库测试、三标签 fixture 的 1 项测试和全部 targets 的严格 Clippy 通过。

真实 192 DPI 重测还发现了 UIA 的过渡状态：任务栏已经采用新屏幕原点，按钮却暂时保留旧的 XAML 局部坐标。源因此可能悬停到 Search，并把它的小提示误认为预览。现在先验证按钮中心实际命中的 UIA 元素及祖先确属目标 AppID，再移动远端指针；未稳定时由 UIA 属性事件唤醒，没有轮询计时器。同时去掉了通用 `Xaml_WindowedPopupClass` 候选，避免 Search 提示误判。本机覆盖层也在新几何下做命中身份检查，未改变的覆盖层保留，避免反复隐藏。

部署 `bf38c37fd3c9436ba2db3eddc2e12dce` 的新增证据如下，路径均在该部署目录下：

| 验证 | 结果 | 证据 |
| --- | --- | --- |
| 真实 192 DPI 原生预览 | APP 1138×629、APP/Shell 192 DPI；`XamlExplorerHostIslandWindow` 直接提供 1300×316 像素，PNG 已检查；没有放大旧 96 DPI 位图 | `native192-verified/frame.json`、`preview.png` |
| 原生标签选择 | 点击后前台为标签 HWND 590456；fixture PID 5152 的独立 oracle 记录 sequence 157、`source_activate`、index 0 | `native192-click/click.json`、`fixture.jsonl` |
| 专用会话失效 | `passed=true`，APP／预览像素清空、`pointer_pressed=false`，原因明确为会话回到控制台；停止后确认 `shutdown_complete pressed=false` | `session-loss-verified/result.json`、`source.jsonl` |

后续源部署 `01a90248303b4bbfbf95bfa47ef1e46a` 在 `Configure(192)` 后立即 `Open`，无需等待固定延迟，仍取得 1300×316 原生预览并成功选择标签：`immediate192-click/frame.json`、`click.json` 和 `fixture-before-host-test.jsonl` 的 sequence 171、index 1 相互印证。`source-before-host-test.jsonl` 明确记录了 Search 旧坐标 `valid=false`，随后目标新坐标 `valid=true`。会话控制器管理改动保存在预研仓库提交 `2e8db24`。

同部署的第一次 Host 试用中，用户确认文字清晰，但点击仍无响应。`client-1d8f3da280c14cc9b05378f0efaae4d0.log` 记录 hook flags 33／18 缺少 `OVER_POPUP`，而 UI 线程命中 HWND 等于 popup，且收到原生消息 513／514；此前 VM 为 flags 97／82。直接阻断点是转发前的钩子命中判断。现在钩子只读 UI 线程发布的原子几何快照，边沿携带浮层代次；UI 线程再校验代次、窗口、透明度和焦点。隐藏、移动或源 generation 改变会使旧边沿失效，持键明确取消，仍只使用一条有序 DOWN／UP 来源。外部切走时另发失焦请求，阻止待处理的远端激活抢回焦点。源队列也已修正 `Blur` 丢弃先前释放命令的问题，并通过顺序回归测试。

新方案的 `hover-epoch-result.json` 对应 VM 目录 `acceptance-8da9fa88f2314e41870fd6d9f30ef897`，真实鼠标的 `-FocusOnClick` 全部用例通过，包括 20 次连续点击和移出释放；结果为 `passed=true`、`closed=true`、`left_released=true`。该阶段 29 项库测试、2 项 main 测试和 fixture 测试通过。第二轮 Host 日志随后确认 flags 97／82、真实 DOWN／UP 提交及源端 `pointer_button`，fixture sequence 195／199 分别激活 index 0／2，证明点击已送达。主窗口没有前置则是 fixture 仅调用 `ShowWindow`、未激活父窗口；现已补上真实前台请求并记录实际结果。

后续 DPI 联测还触发了 `windows 0.62.2` 的 UIA `[in] VARIANT` 所有权缺陷：生成的 COM 回调释放了调用者的 SAFEARRAY，造成堆损坏。原 WER 保留在 `738ee9f94ebf400bbb1ddda7a82020fc/crash.wer`。实验改用保持原 ABI 的原始 COM 回调，把入参立即视为借用、不执行 Drop；SAFEARRAY 所有权和 COM 生命周期测试通过。该问题及上游修复见 [windows-rs #3818](https://github.com/microsoft/windows-rs/issues/3818)、[#3886](https://github.com/microsoft/windows-rs/pull/3886)。`wer-cleanup.json` 确认临时诊断注册项已移除，`dump_count=0`。

最终部署为 `b09c2761954d407aa29d98e61db2a619`，目标 fixture PID 9280、父 HWND 5439678。`dpi-parent-click-results.json` 的 192→144→192 三轮均在配置后立即打开，通过并取得 1300×316／975×239／1300×316 原生预览，点击后的前台每次都是父窗口 5439678。`fixture-verified.jsonl` 中 sequence 17／26／35 为标签激活，19／28／37 为 `parent_activation accepted=true, active=true`；同目录保留完整 `source-verified.jsonl`。最新检查通过 31 项库测试、2 项 main 测试、1 项 hover fixture 测试，另有 taskbar-tabs 的 4 项测试及全部 targets 的严格 Clippy。

第三轮 Host 用户确认“正常弹出并能操作”；`client-60e14b8bbfc1498b891fa3c0a9d634fa.log` 同时记录实际边沿、命令提交和远端激活。清晰度、任务栏弹出及实际操作通过了这轮验收。用户随后又报告选中内容不明显、点击瞬间失焦、边缘生硬及斜向移动提前关闭，不能把前述确认扩展成这些细节也已验收。

### 标签反馈、焦点过渡及斜向悬停

测试 APP 现在明确显示所选标签编号、颜色名称和该标签的整块棋盘。部署 `8babc31d535046879f8dc4ae0d0c542f` 的 `selection-verified-results.json` 与 `fixture-selection.jsonl` 对照确认三个位置分别触发 index 0/1/2，父窗口均真实激活；画面改变来自远端 APP，客户端没有根据点击位置猜选中项。

Shell 会先把焦点交给 APP 的隐藏标签代理，再交给可见主窗。源现在把 NULL 前台或同 PID、非窗口族且不可见的前台标记为 `focus_transition`。这不改变实际 `active`、不放宽输入条件，也不把同 PID 的其他可见窗口算进窗口族。过渡期不确认焦点请求，客户端也不镜像中间失焦；SHOW/HIDE/DESTROY/FOREGROUND 事件负责继续观察。真正切到外部可见窗口、最小化或关闭仍立即同步。原始视频中的真实非客户区重绘仍会保留。

实际点击还观察到 Shell 面板本身短暂获得前台。源只在成功校验并注入本次 DOWN 后记住该面板的 HWND、PID、线程，将它及明确子窗口的临时前台同样标为过渡，不按整个 Explorer PID 豁免。UP 或本地采集退役不代表原生输入已处理；交接由实际接管后离开、原生隐藏／销毁及身份失效结束。新的 APP 焦点请求或断连撤销该身份。单测覆盖同批 DOWN→UP→Blur 先于原生处理的情况。

悬停保留区改为任务栏按钮与预览矩形的凸包，覆盖去往两端预览的直线斜向路径；没有延迟关闭计时器。此区域只用于保持打开，点击仍必须命中实际浮层和有效像素。凸包在按钮旁边会有少量侧翼，停在那里也会保持打开；区域外点击或切换前台仍会关闭。

`hover-corridor-focus-result.json` 的真实 VM UI 测试通过，目录为 `acceptance-932dc5183ae84b96a347a69edc2914b6`。左右各 16 个实际鼠标点均未重开或关闭浮层；模拟源发布 `active=false, focus_transition=true` 后，诊断从客户端实际绘制区域读到独特过渡色，并确认主窗保持前台，释放后恢复。另覆盖移出释放、20 次连续完整点击、最小化/还原和系统菜单，最终窗口关闭且左键已释放。这一测试验证客户端处理已知源状态，真实源标签选择由前段独立日志证明。

边缘问题另做了原生桌面对照。`alpha-native-ad99947532c7484da0f07bd20661fb78/native-pixel-analysis.json` 将源 BGRA 按预乘规则合成到同位置背景：410800 像素中 99.8973% 与原生桌面完全相同，全部通道误差不超过 2/255，所有不透明像素完全相同。面板上、右及下方检查区没有额外宽阴影。此次证据排除了采集、传输或二次预乘破坏透明边缘；远端原生面板本来就只有细边。

客户端另加独立的柔和阴影窗口，沿实际 alpha 轮廓模糊、按本机 DPI 缩放；它属于本地装饰，不能称作恢复丢失的远端阴影。阴影在预览下方且鼠标穿透，不改变预览像素、输入坐标和通行区。轮廓、尺寸或 DPI 变化才重新模糊，普通视频内容变化复用缓存，也没有计时器。

`hover-soft-shadow-result.json` 对应 `acceptance-ec72d05790894f86a5ffc45bd85541eb`，再次通过上述全部 VM UI 用例，并验证阴影区域命中穿透。`soft-shadow-verified/hover.png` 为完整 3840×2160 物理屏幕截图；`shadow-edge-analysis.json` 记录从内容边缘向外的暗化逐渐衰减到零，阴影窗口最外侧等于背景，没有硬裁剪。此前截图工具曾固定截取 1920×1080 左上角，未覆盖 4K 桌面底部浮层；现在按 PMv2 的实际虚拟屏幕尺寸截图。旧轮次的点击日志仍有效，旧截图不能用作阴影证明。

最终源部署 `c7741c0dc6a7483d8693aa45f6589c4b` 的 `settled-click-results.json`、`fixture-settled-final.jsonl` 再次确认 index 0/1/2 及父窗激活，独立 `focus-final/result.json` 确认失焦、激活及恢复通过。该轮先用 200ms 诊断观察期点击，六次仍处于 Shell 打开动画，源拒绝过期 generation，未产生 APP 动作；这些 `click-results.json` 的退出码不能作为点击成功证据。随后使用 800ms 的诊断观察期取得上述实际动作，产品没有加入这个等待。探针现在对最后观察到的意外输入拒绝返回失败，并明确标记 `source_action_verified=false`，动作仍须核对独立 APP 日志。最终 45 项库测试、2 项 main 测试、两个独立 fixture 测试及严格 Clippy 通过。

### QUIC 与手势

单条 QUIC 连接内使用一条双向可靠流。服务端使用本轮自签证书，客户端只信任指定证书；随机 token 用于取得控制权，服务端同一时刻只允许一个控制者。部署不向系统证书库安装信任。

下行包含 surface 身份、generation、源屏幕物理坐标、帧尺寸和 WGC 时间戳，以及独立 LZ4 压缩的 BGRA8。JSON 长度、像素尺寸及解压后长度都有边界检查。采集与发送之间用 latest-value 槽，正在等待上一次传输时可以替换尚未发送的帧；已经交给 QUIC 的可靠字节仍需交付。因此本次功能闭环不能证明弱网无积压，也没有得出帧率、码率或端到端延迟指标。

上行传预览打开、指针移动、左键按下／释放和取消，以及独立的 APP 指针、焦点和 DPI 请求。客户端按显示区域把坐标映射到源物理像素；服务端校验 generation、窗口归属、当前位置和遮挡关系，再注入到远端会话。XAML 的完全透明像素不能开始点击手势。按钮事件保留边沿，相邻移动可合并；取消有独立状态，不依赖输入队列剩余容量。按住后移出面板仍保留有符号坐标，先移到释放位置再松开，避免把已取消的关闭手势变成原位置的一次点击。

WinEvent、WGC 帧通知和消息循环驱动状态与刷新，没有新增周期采样定时器。Shell 自己的悬停与动画仍由 Shell 决定。QUIC keepalive、空闲和握手期限用于连接存活及失败检测，不是帧调度。

诊断 `probe` 的 `--observe-ms` 在打开和点击后保留一段有界观察时间，让 Shell 完成动画或处理输入，再读取源 APP 的独立日志。输入注入确认只证明输入已提交，不能当成 Shell 已执行任务。`--hold-until-stopped` 用于保持按住状态验证停止清理；这些等待只在验收程序中使用。

## 独立诊断实验的运行入口

前提是专用 `ANYREMOTE-LAB` VM 管理通道在线，并已有验证过的 provider、remote IDD 和研究 text-fixture 部署构件。新一轮先创建私有远程显示会话，再启动 PMv2 三标签 APP，最后绑定其实际 HWND/PID。下面命令从仓库根目录执行；已有本实验 active session 时复用记录，不重复 `Session.ps1 -Start`。

```powershell
cargo build --release --manifest-path experiments/taskbar-tabs/Cargo.toml --target-dir experiments/taskbar-tabs/target --bins
./experiments/shell-preview/Session.ps1 -Start
./experiments/shell-preview/Session.ps1 -Status
./experiments/shell-preview/Start-Fixture.ps1
$fixture = Get-Content artifacts/shell-preview-20261011/fixture.json -Raw | ConvertFrom-Json
./experiments/shell-preview/Start-Demo.ps1 -Build -TargetWindow $fixture.hwnd -TargetPid $fixture.pid -RemoteDisplay -UiAccess
```

`Session.ps1` 为旧 SessionOnly 包装器创建独立 text-fixture anchor，并备份其共享状态文件；三标签 APP 是另一个被绑定的实际目标。`Start-Fixture.ps1` 仅按保存的 PID/创建时间替换自己上一轮三标签实例。省略绑定参数仍可单独运行历史预览实验，但不能验收 APP、原生 DPI 或焦点联动。

客户端默认最小化。将鼠标停在本客户端任务栏图标，再移入浮层点击远端面板的缩略图或关闭按钮；移出上述区域可收起。收到 APP 状态后图标标题会包含远端窗口标题。标签关闭是源 APP 的真实动作；若之前已关闭一项，后续显示两项属于当前源状态。

人工验收按以下顺序进行，记录源 fixture 日志和客户端所见，不能只检查网络发送成功：

1. 悬停本地任务栏按钮，确认完整原生预览、圆角和阴影；选择另一标签，确认本地 APP 窗口显示同一实例的新内容并获得焦点。
2. 点击本地 APP 中的普通按钮，确认远端真实动作；切到其他本地窗口后，源 APP 应失焦且不再留下按住状态。再单击 APP 按钮，确认首次点击也生效。
3. 从远端直接激活或离开该 APP，核对本地对应状态；也检查已经选中的同一标签再次被选择，以及快速来回切换不会把焦点拉回。这些详细变化应按实际回归逐项核对，不能只以独立探针或简短用户确认代替。
4. 检查状态栏的三个实际 DPI。100%/150%/200% 的循环由下文网络 probe 在私有远程显示上完成；不需要为实验修改 Host 显示设置。
5. 关闭客户端后核对源日志恢复完成，使用 `-Reopen` 重新连接同一 APP；最后按下述顺序停止 source 与会话，并确认 APP/标签状态未被重建。

自动 DPI/焦点诊断需要先关闭唯一客户端，保留源助手；同一时刻只能有一个控制者：

```powershell
cargo build --release --manifest-path experiments/shell-preview/Cargo.toml --target-dir experiments/shell-preview/target --example window_probe
$run = Get-Content artifacts/shell-preview-20261011/demo.json -Raw | ConvertFrom-Json
$probeOut = Join-Path $run.directory ('window-probe-' + [Guid]::NewGuid().ToString('N'))
& ./experiments/shell-preview/target/release/examples/window_probe.exe $run.connect $run.certificate $run.token_file $probeOut
```

成功标准是新目录 `result.json` 的 `passed=true`、`restoration_errors` 为空，并且各步 JSON 的实际 APP/Shell DPI 和 BMP 尺寸一致。每步十秒期限是诊断失败界限，不是运行时刷新等待。已通过轮次见上文；每次修改后复跑仍需保留自己的结果，不能引用旧目录作为新版本通过证据。

可用 `-AppId 'Appid: <identity>'` 选择其他任务栏按钮；默认连接 `192.168.42.2:48765`。`-NoClient` 只部署源助手。每次新部署生成独立目录与凭据，记录在 `artifacts/shell-preview-20261011/demo.json` 及本轮 `run.json`；证书和 token 路径从记录读取，不应写入提交。

关闭客户端后保留源助手；重新打开客户端或停止本轮部署使用：

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Reopen
./experiments/shell-preview/Start-Demo.ps1 -Stop
./experiments/shell-preview/Session.ps1 -Stop
```

`-Reopen` 使用已记录的运行实例。清理先执行 `Start-Demo.ps1 -Stop`，成功后再执行 `Session.ps1 -Stop`。前者核对 PID、创建时间和完整路径，再向该轮唯一命名事件发送停止请求；源助手在输入线程上取消手势、恢复自己改变的焦点/DPI、释放采集资源，写入并刷新 `shutdown_complete pressed=false` 后退出。启动脚本对仍存活的源进程等待最多 10 秒，并核对这条确认；超时或确认缺失则保留本轮现场，不强杀源助手，也不继续删除其凭据和防火墙规则。

确认退出后，脚本删除本轮限定程序／UDP 端口／Host 地址的 VM 防火墙规则及两端密钥、token，保留日志和公开证书。可用 `-Record <path>` 选择具体一轮。管理通道只负责部署和回收，交互数据走直接 QUIC。

## 能力边界

- 这条路线传的是已经显示在远端桌面的 Shell 面板。它不要求读取标签初始发布历史，也不要求注入源 APP 或 Explorer；但隐藏的虚拟标签仍不因此获得独立可采集表面。
- 本轮源是传统 `RegisterTab` 的自有三标签 fixture。现代 Edge 标签、Jump List、普通 APP 菜单和 UAC 没有因为这次成功而自动成为已验证项。传统标签的结构化采集和 Host 原生镜像另见 [标签报告](taskbar-tabs.md)。
- 发现逻辑目前针对主 `Shell_TrayWnd`、底部任务栏和按钮附近的有界面板，依赖本轮 Windows 的 Shell 类名及 alpha 表现。多显示器、副任务栏、自动隐藏、多个同时出现的 Shell 弹层和不同缩放组合未完成验证。
- 输入使用远端会话的真实指针，需要该远端桌面的交互独占。它不是让多个客户端同时拥有各自独立的 Shell 悬停状态；锁屏和安全桌面也不在这个普通用户助手的范围内。
- Host 当前实现任务栏按钮悬停触发的应用自有透明浮层，没有注册 Host 原生任务栏标签，也没有把视频注入 Explorer 原生面板。本地按钮使用自己的还原／前置／最小化及系统菜单逻辑；Jump List、Shift／中键新建实例和任务栏拖动排序不支持，不能视为完整产品级任务栏集成。
