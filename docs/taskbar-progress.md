# 远端任务栏进度采集验证

2026-10-11，Windows 11 Pro 26H2 / 26300.9457，x64，普通用户交互会话。实现位于 [独立实验](../experiments/thumbbar/README.md#taskbar-progress)，沿用缩略图工具栏的受控进程内拦截，不向正式公共 crates 暴露实验注入接口。

## 结果

**精确采集可行，无注入读取也有一条能力受限的路径。** 任务栏进度不像按钮列表那样必须永久保留首次发布的全部数据；晚接入后，只要后续状态和值足够明确，就能恢复完整的当前进度。

| 路径 | 本轮能取得的信息 | 限制 |
| --- | --- | --- |
| UI Automation，无注入 | Shell 当前显示的近似比例；不确定进度节点及无进度时节点消失 | 原始 completed/total 丢失；所检查的属性无法区分 normal/paused/error；任务栏分组可能只显示一个成员的进度 |
| 提前拦截两种进度调用 | 原始 HWND、五种状态、完整 u64 completed/total、调用结果与顺序 | 当前只验证受控 x64 STA fixture；任意 APP 自动接入仍需正式工程化 |
| 晚接入后仅观察 Value | 能取得新的原始分子分母 | 之前可能是 paused/error，不能直接假定 normal |
| 晚接入后观察明确状态和值 | 可以补齐当前状态，或明确得知 no-progress/indeterminate | 状态切换产生的 Shell 通用填充值不能冒充 APP 的真实比例 |
| 本机验收窗口重新打开 | 从保留的采集日志恢复到本机任务栏，无需 APP 再提交 | 验证的是快照重建；没有新增 QUIC 断连、丢包测试 |

推荐沿用精确采集作为主路径；UIA 结果可标记为近似、状态可能未知的辅助信息。不得将 UIA 读出的比例静默升级为精确进度，也不能将未知状态当成 normal。

## 采集语义

拦截 `ITaskbarList3::SetProgressState(HWND, TBPFLAG)` 和 `SetProgressValue(HWND, u64, u64)`，原调用照常执行，记录参数及 HRESULT。没有进度 getter；这两个入口的公开定义分别见 [SetProgressState](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-setprogressstate) 和 [SetProgressValue](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-setprogressvalue)。

- 五种状态：无进度、不确定进度、普通、错误、暂停。
- Value 在已知无进度或不确定进度时开始普通进度；在错误或暂停时保持该状态。
- `100/100` 不自动移除进度条，完成或取消后需要显式 no-progress。
- 不确定进度切换到错误/暂停时，Windows 可以显示一个通用填充值，它不是实际完成比例。模型将数值保留为未知，等待新的 Value。
- failed HRESULT 不更新状态。两个数值以十进制字符串序列化，避免 JavaScript 的浮点数丢失 u64 精度。
- 按源 HWND 分开记录。任务栏分组的优先级是 error、paused、normal、indeterminate，同级确定进度选择较小比例；协议不应提前压成一个进程级百分比。分组规则来自上述官方文档，本轮验证了两个窗口的原始数据隔离，未穷举分组呈现规则。

`none` 是明确无进度；JSON `null` 是未知状态。数值记录中的 `0/0` 也不等于 0%。本机这个 build 对 `0/0` 和 `101/100` 返回成功，原参数被保留；未为其未明确规定的视觉效果建立可移植保证。

## 无注入对照

另起一个测试程序，不加载助手 DLL，再从独立进程读取 Shell 的 UIA 树。检查 RangeValue、Value、Name、HelpText、ItemStatus。实际结果：

| 源状态与数值 | UIA 观测 |
| --- | --- |
| Normal，75/100 | RangeValue 约 `0.749992370372631`，HelpText 为 `Operation 74.999237 percent complete` |
| Paused，75/100 | 与上行相同，所检查属性中没有暂停标记 |
| Error，75/100 | 与上行相同，所检查属性中没有错误标记 |
| Indeterminate | ProgressBar 节点仍在，没有 RangeValue；HelpText 为 `Operation in progress` |
| No progress | 对应 ProgressBar 节点消失 |

记录确认 `hook_loaded: false`。这里的比例有显示量化误差，不能恢复原始分子分母。HelpText 是本地化展示文本，不建议产品依赖解析英文句子。UIA 控件结构取决于 Shell 实现；本轮没有测试事件订阅、跨 build 或在多个分组窗口中反查每个源 HWND。因而它还不是可直接替代精确采集的通用后端。

## 自动验证及用户入口

进程内实验使用首次接入和晚接入两组，共 22 个检查点，逐项比较截获数据与源程序的独立调用记录。覆盖状态切换、错误/暂停下更新数值、完成后显式清除、超过 2^53 的值、u64 上界及两个源窗口。晚接入用例先在源端设置暂停和 `37/100`，再安装助手；仅收到 `45/100` 时状态仍未知，收到明确 paused 后才补齐。

Host 的原生任务栏自检依次通过 busy、25%、paused、75%、error、normal、100%、no-progress，最后保留 75%。关闭自检窗口后，新进程重新打开验收窗口，成功呈现 normal / 75/100。重开前后源采集日志的 SHA-256 相同，证明不依赖源 APP 再次提交。这里检查的是本机 API 调用成功及参数，视觉效果留给用户验收。

验收窗口名为 **AnyRemote - Taskbar Progress**。点状态或百分比按钮会改变 VM 测试程序的进度，再把采集结果映射到本机任务栏。点百分比不会自动解除暂停/错误；点击 **Normal** 恢复，**No progress** 清除，**Busy** 显示不确定进度。界面显示原始数值。

```powershell
pwsh -NoProfile -STA -File experiments/thumbbar/Show-Mirror.ps1 `
  -Record artifacts/taskbar-progress-20261011/mirror.json -ProgressOnly
```

实验使用现有 VM 管理通道，每次操作有数秒开销，不代表产品传输延迟。采集由原 API 调用触发，不使用轮询采样计时器；本机小窗口在操作或 Refresh 后读取结果，尚未接持续订阅。测试中的有界等待仅用于窗口就绪、命令完成和诊断超时。

本轮本地 Rust 测试共 10 项通过，包含新增的三项状态/精度测试；Clippy `-D warnings` 通过。新增 hook 后，原工具栏的四组 VM 用例也重新运行通过。

本机证据在根目录 `artifacts/taskbar-progress-20261011/`，不进入 Git：

- `progress-cases.json`、`progress-early.jsonl`、`progress-late.jsonl`、`verified.json`：检查点、原始调用及参数比较。
- `uia-cases.json`：五种状态的无注入对照。
- `mirror-selftest.json`：原生 Host 显示调用验收。
- `reconnect-presented.json`、`reconnect-verified.json`、`source-hash-*-reconnect.txt`：重开恢复及源端无重发的证据。
- `mirror.json`：本轮用户验收记录，仅在源进程和 VM 会话仍存活时有效。
