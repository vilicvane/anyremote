# 普通 APP 的管理员权限窗口

本轮实现普通 `Default` 桌面中的混合权限窗口：选中的主 APP 保持 Medium，另一个 High 进程的窗口通过明确的 owner 关系归属于它。管理员窗口沿用现有独立捕获、客户端辅助窗口、几何版本和原始输入协议。

## 实现

- `anyremote-app-host` 继续以 Medium 运行。网络协议解析、QUIC、画面捕获和编码保持在这个进程中。
- `anyremote-input-helper` 在同一用户、同一会话的 Default 桌面以 High 运行。它只接收一个指定本地进程的命名管道连接，没有网络监听，也没有执行任意命令的接口。
- 管道限制到当前用户与 SYSTEM，禁止远程连接，校验内核提供的客户端/服务器 PID、会话和服务端完整性级别。服务端持有原进程句柄，拒绝 PID 生命周期变化。
- 助手在每批输入前验证活跃且未锁定的 Default 桌面、选定 APP 的进程和 HWND 生命周期，以及真实前台/指针命中窗口的归属。批次先完整验证，再一次调用 `SendInput`，记录实际接受的前缀。
- 助手独立记录已注入的 DOWN。连接断开或普通输入进程退出时，只释放自己持有的键和按钮。不属于本连接的 UP、窗口范围外的 DOWN/指针移动会被拒绝。请求超时或应答不确定时关闭管道，不重试可能已经注入的输入。
- 高权限观察器把窗口生命周期和几何变更通知给普通主进程。通知使用 WinEvent、内核事件和管道，没有定时扫描窗口或固定输入等待间隔。2 秒管道请求期限只负责故障退出；空闲连接等待事件。
- 客户端退出后的实验会话恢复流程会等待助手退出，并检查 `pending_releases == 0`。
- 窗口命中测试、取消捕获和点击前激活通过助手执行，提供 `HitTest` / `CancelCapture` / `ActivateForClick`，不代理任意窗口消息。每次重新校验会话、目标进程和 APP 归属；取消操作还要求助手持有鼠标按键，激活要求点击坐标在目标窗口内且没有助手持有的鼠标按键。100 ms 是无响应窗口的调用期限，不是输入等待间隔。

发现窗口时改为沿 `GetWindow(GW_OWNER)` 的明确 owner 链查找。旧的 `GA_ROOTOWNER` 会沿 `GetParent` 返回的链查找；对于具有 owner 的 `WS_OVERLAPPED` 窗口，可能停在辅助窗口自身。这是本次测试最初未发现跨进程弹窗的直接原因。参见 [GetAncestor](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getancestor) 和 [GetParent](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getparent) 的定义。

## 验证和入口

`Start-LabPrivilegeFixture.ps1` 启动两个真实进程：Medium 主窗口和 High 管理员窗口。主窗口中的按钮通过测试专用内核事件显示已启动的 High 窗口，便于反复验收，不会每次触发 UAC。关闭管理员窗口会重新启用主窗口；关闭主进程会让管理员测试进程退出。

`Start-LabThirdPartyDemo.ps1 -PrivilegedInput` 为任意已选 APP 接上助手。省略此开关仍可运行原来的普通权限实验。

```powershell
$env:ANYREMOTE_LAB_CONFIG = Join-Path $PWD 'artifacts/appsandbox-migration/lab-config.json'

./scripts/Test-LabPrivilegeClient.ps1 `
  -Record artifacts/privileged-windows-20261006/demo-final.json `
  -Fixture artifacts/privileged-windows-20261006/fixture.json `
  -Out artifacts/privileged-windows-20261006/retest

./scripts/Show-LabThirdPartyClient.ps1 `
  -Record artifacts/privileged-windows-20261006/demo-final.json -Frameless
```

这些记录引用本次运行的进程和会话；会话结束后需重新运行 fixture 和 demo 启动器。验收入口和自动测试共用同一个真实客户端，不通过 UIA 或直接向远端控件发送文字来替代输入链路。

本轮 VM 证据目录：`artifacts/privileged-windows-20261006/`。

| 检查 | 结果 |
| --- | --- |
| 主 APP / 网络 host 保持 Medium，独立窗口 High | 8192 / 8192 / 12288 |
| QUIC 客户端显示管理员窗口、主窗口处于模态禁用状态 | 通过 |
| 客户端 Ctrl+A、输入 abc、点击 Commit | High APP 的独立状态文件确认文字和点击次数 |
| 拖动管理员窗口原生标题栏 | 位置改变，指针状态释放 |
| 点击管理员窗口原生关闭按钮，再操作主窗口 | 弹窗移除，主窗口重新启用并收到输入 |
| 拒绝不属于助手的 UP 和选定 APP 外的指针移动 | 两个请求均拒绝，输入连接继续可用 |
| Unicode 中文和 emoji | High 原生 EDIT 收到 `中文🙂`，包含完整代理对 |
| 杀死持有 Ctrl 的普通权限输入进程 | 助手独立释放 1 个键；实际状态从按下恢复为 0；无待释放键 |
| 管道读超时、取消、后续消息与 PID 身份 | 单元测试通过 |

`Test-LabPrivilegedInputLease.ps1` 使用专用 VM 输入进程执行拒绝、Unicode 和崩溃测试。它与真实 APP host 使用同一套助手客户端代码。崩溃测试故意省略最后一个 Ctrl UP，排除网络 host 自己清理按键造成的假阳性。原始文字接收状态通过事件等待到完整字符串；`SendInput` 成功只说明进入输入队列，不说明应用已处理完 WM_CHAR。

## 当前边界

- 本轮支持普通桌面的管理员辅助窗口。安全桌面上的 UAC、登录界面和受保护凭据画面仍走另一条能力路径；这里不会越过桌面边界注入输入。此前 SYSTEM UAC 探针的结果不能当成本客户端已接入 UAC。
- 没有 owner 关系、也不属于已选进程的新进程窗口不会自动加入，以免误接管无关 APP。需要明确授权关联的场景仍需补关联协议。
- 本轮验证了原始按键和 Unicode 提交；高权限 APP 内的 TSF 组合态、字体/光标辅助信息尚未完成同等覆盖。
- 助手由实验 VM 的高权限任务启动。正式产品仍需把它接入受保护的安装、启动、恢复和升级机制。当前实现能处理普通输入进程崩溃；助手自身被强制终止后的未确认输入恢复尚未实现。

## 2026-10-07：管理员窗口拖动回归

用户实测暴露了先前立即发送 DOWN/MOVE/UP 的用例没有覆盖的路径。持续拖动产生新几何版本时，客户端曾隐藏等待新帧的辅助窗口，并把旧图像版本的按下状态取消；取消消息由 Medium host 直接发给 High 窗口，被 UIPI 拒绝，造成鼠标状态无法结束。普通权限和 High 对同一测试 HWND 分别调用 `WM_CANCELMODE`、`WM_NCHITTEST`，前者均返回错误 5，后者均成功。

修复后，同一生命周期的辅助窗口在几何更新期间保留显示和已有拖动；新点击仍要求有效的新画面。辅助窗口继续由远端处理移动，主窗口才会触发本地原生拖动接管。命中测试失败会明确报错，避免误当成客户区。

回归脚本在按住鼠标的情况下等待两次独立的几何和图像更新，再松开；另一路在原生移动循环中触发客户端失焦，检查远端捕获、鼠标和修饰键释放，并继续输入。测试窗口通过原生窗口消息记录 `moving`、`capture` 和 `left_down`，管理通道只读取记录，避免启动交互式观察进程改变焦点。取消后的实际按键状态另行检查。以上 8 项客户端回归均通过。

证据目录：`artifacts/privileged-windows-reopen-20261007/`。`message-integrity-probe.json` 记录权限差异，`validation-instrumented/` 记录完整客户端回归。

## 2026-10-07：持续移动和最大化

第二次用户实测暴露了另一条路径：窗口移动也会重建 WGC，客户端又等待新图像才更新位置，连续移动期间便一直停留在旧位置。普通权限的同一测试窗口也能复现。该逻辑来自辅助窗口实现 `82d2d17`；`2fcc81a` 修复了取消与隐藏导致的卡死，但没有解决位置等待图像的问题。此前逐步等待新图像的测试没有覆盖连续移动。

现在 WinEvent 观察器区分位置与图像布局：平移只更新位置；窗口尺寸、客户区偏移、DWM 边界、DPI、显示隐藏和生命周期变化仍使旧图像失效。高权限助手沿用同一观察器。窗口相对坐标的捕获可以跨平移继续采集；新的点击仍校验当前原生几何。客户端立即应用位置元数据，保留等待重绘时的已有画面，也不再为无图像变化的输入确认复制整张辅助窗口图像。运行路径没有新增计时器。

辅助窗口的最大化状态加入协议 v31。客户端将完整图像映射到本机工作区，避免把远端显示器原点相对主 APP 的负坐标直接搬到本机。还原时恢复相对 owner 的位置，嵌套弹窗沿 owner 的变换定位。两端工作区比例不一致时完整等比适配；这里尚未为每个辅助窗口独立协商远端最大化布局，因此可能留出空余区域。

持续拖动测试在隐藏测试桌面按 DWM 刷新发送 180 个连续移动事件；移动过程中不等待远端图像，也不操作 Host 的物理输入。约 1.5 秒内的结果如下，位置更新次数不是视频帧率：

| 版本与权限 | 仍在拖动时观察到的位置数 | 图像代次 | 最长位置停顿 |
| --- | ---: | --- | ---: |
| 修复前，Medium | 1（始终未移动） | 1 → 179 | 1491 ms |
| 修复后，Medium | 163 | 1 → 1 | 41 ms |
| 修复后，High | 162 | 1 → 1 | 25 ms |

两种权限各通过 13 项 VM 客户端检查，包括持续移动、两次最大化与还原、原生标题栏拖动、失焦取消后输入、关闭子窗口后继续操作主窗口。最大化后的本机窗口边界为 `[0, 0, 3840, 2064]`，与 Host 工作区一致。274 项本地测试通过，包括无新图像时的原生窗口位置更新、尺寸 ABA、DPI 变化、负坐标显示器和最大化 owner 的弹窗映射。

对照证据：`baseline-medium-geometry/`、`fixed-medium-geometry-retest/`、`fixed-high-geometry/`，均位于上述证据目录。`fixed-medium-geometry/` 的首次运行在第二次最大化失败，是测试脚本在客户端还原完成前读取旧窗口尺寸；补充本机尺寸就绪条件后的完整重跑通过。证据保留用于区分产品行为和观察时序。
