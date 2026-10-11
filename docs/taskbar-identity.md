# 任务栏身份、叠加图标、提醒与现代标签 API

2026-10-11 的独立 Windows x64 实验，源码位于 `experiments/shell-identity/`，证据位于本机忽略目录 `artifacts/taskbar-identity-20261011/`。这不是正式版的注入、传输或窗口管理库。

## 分组与身份

同一 fixture 进程创建三个窗口，分别在显示之前设置窗口级 AppUserModelID：`AnyRemote.Identity.RemoteA`、`AnyRemote.Identity.RemoteA`、`AnyRemote.Identity.RemoteB`。Windows 任务栏显示两个组，A 中的两个窗口共用一个图标；B 的叠加状态独立。独立观察进程通过 `SHGetPropertyStoreForWindow` 读回这些显式 ID，无需注入。

产品应给远端应用分配本地命名空间中的稳定身份，并把远端会话/应用身份纳入映射，避免与用户本机同名应用合并。同一进程不等于同一应用组，也不能把全部 AnyRemote 本地承载窗口都使用进程默认 ID。系统启发式生成的隐式 AppUserModelID 没有同等公共读取保证。[微软 AppUserModelID 文档](https://learn.microsoft.com/en-us/windows/win32/shell/appids)

## Overlay 生命周期与组内恢复

原始 HICON 在每次 `SetOverlayIcon` 返回后立即 `DestroyIcon`。实际任务栏仍显示图标，符合 Shell 复制图像的契约。顺序如下：

| 操作 | 观察到的 A 组 | B 组 |
| --- | --- | --- |
| A1 发布红，A2 发布绿，B1 发布蓝 | 绿 | 蓝 |
| A2 清除自己的图标 | 恢复 A1 的红 | 蓝 |
| A1 清除自己的图标 | 无 overlay | 蓝 |

证据：`events-02.jsonl` 中三次原始句柄销毁均成功；`overlays-green-blue.png`、`overlay-restored-red.png`、`overlay-cleared-flash.png` 已实际查看。不能只缓存一个“组当前图标”：清除最新来源后还需要恢复其他仍然有效的窗口来源。[SetOverlayIcon 的组与资源语义](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-setoverlayicon)

此 API 没有公开的完整当前图像 getter。精确像素采集仍应在源进程调用时复制有效 HICON；之前缩略图按钮实验验证的颜色/掩码复制机制可以复用，但本轮没有对第三方 APP 的 SetOverlayIcon 安装拦截器。当前 fixture 的日志是独立原生 API 语义验证，不冒充通用截获证据。

## 提醒事件

对后台 fixture 调用 `FlashWindowEx(FLASHW_TRAY | FLASHW_TIMERNOFG)`，任务栏组出现提醒背景。通过 `RegisterShellHookWindow`，同桌面的观察窗口收到 `HSHELL_FLASH = 32774`，携带正确源 HWND；随后显式 `FLASHW_STOP`。无需把 DLL 注入源进程即可收到后续提醒通知。

本轮自身闪烁由同进程三个观察窗口记录；另有跨进程的同期证据：`events-02.jsonl` 收到 HWND 262598 的 HSHELL_FLASH，此 HWND 属于托盘 fixture PID 4444，身份观察者为 PID 2620。它证明不同进程间也能收到通知，但不是对原始 FlashWindowEx 参数的截获。

`FlashWindowEx` 的 BOOL 返回的是调用前活动状态，不是成功/失败；日志字段因此命名为 `previous_active`。Shell 通知不是原始调用记录，不能恢复 `uCount`、`dwTimeout`，也不能据此完整读取已经开始的闪烁状态。若仅需要“这个窗口需要注意”，可使用此事件；需要原始参数则拦截对应 API。微软明确把 `RegisterShellHookWindow` 标为可能变化、非通用用途接口，因此这是可选能力而非唯一实现依赖。[Shell 通知](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registershellhookwindow)、[FlashWindowEx](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-flashwindowex)

## 现代 WindowTabManager

不能用传统 `ITaskbarList3::RegisterTab` 的成功证明现代 Edge 标签集成已验证。微软在 Edge 118 发行说明中明确采用公共 `WindowTabManager` 支持 Alt+Tab 标签、标签撕出和任务栏网站分组。[Edge 发行说明](https://learn.microsoft.com/en-us/deployedge/microsoft-edge-relnote-archive-stable-channel)、[API 概述](https://learn.microsoft.com/en-us/uwp/api/windows.ui.shell.windowtabmanager?view=winrt-26100)

本轮普通未打包、未签名 Rust Win32 fixture 中，`IsSupported` 和 `IsTabTearOutSupported` 均为 true。为每个窗口发布并持有 Alpha/Beta/Gamma 后，**独立进程**按 HWND 经 `GetWindowIdFromWindow`、`GetForWindow`、`Tabs` 读取到完整三项和顺序。`foreign-05.json` 的观察者 PID 10692，与源进程 PID 6488 不同，且此前没有启动观察者。这证明本轮环境的现代 API 集合存在无注入晚接入读取路径；不能把早期传统 RegisterTab 的“无 getter”结论直接套到它。

发现一个实际生命周期陷阱：集合本身没有使 app 的 `WindowTab` 对象保持存活。`Append` 后只保留 manager/collection、释放最后一个应用引用，集合 Size 仍为 1，但 GetAt 返回空对象；Windows Rust 投影把这种结果显示成 `Error(0x00000000)`。保留 WindowTab 引用后恢复正常。独立 Windows SDK C++/WinRT 对照也复现同一行为，排除了 Rust GUID、HWND 转换和调用权限猜测。证据为 `rust-lifetime-host.json`、`cpp-lifetime-host.txt`；可用 `tab-lifetime` 命令重跑。

读取者必须处理查询过程中标签关闭、空项和集合变化，不应把 Size 视为所有后续对象仍有效的承诺。当前 probe 遇到空项会明确记录失败阶段，正式库应返回类型化的不完整快照并由事件/版本协调恢复。

随后在普通用户会话启动 Edge 155.0.4283.45 的隔离 profile，打开两个本地页面。Edge PID 3812 / HWND 2819062 已有两个标签后，外部观察者 PID 1332 直接读取到 `AnyRemote Modern Alpha`、`AnyRemote Modern Beta`，顺序与浏览器画面相同，也读到显式 AppID `MSEdge.edgeprofile.Default`。没有浏览器扩展或进程注入。证据为 `modern/edge-query.json`、`modern/edge-record.json` 与 `edge-start.png`。之后运行只读验收入口的另一进程 PID 3336 得到相同结果。

现代接口的逐项边界如下，不等于完整远程标签镜像已实现：

| 项目 | 本轮结果 |
| --- | --- |
| 现有 Edge 的标题、数量、顺序 | 无注入晚接入读取通过 |
| 源标签改名、重排、删除后重新读取 | 自有 fixture 通过，`modern/cases-07/verified.json` |
| 原始图标 | 能取得 WindowTabIcon 对象，但没有公开像素/glyph getter；其对象不支持直接查询为 IRandomAccessStreamReference，fixture 与 Edge 均如此 |
| 外部订阅 Shell 缩略图请求 | fixture 源 PID 5668，观察者 PID 4800，收到相同标题、大小及 Image 非空的 TabThumbnailRequested；见 `modern/cases-07/watch.jsonl` |
| 缩略图真实字节 | 补测从真实 Edge 取得 2333 字节 JPEG，347×347，解码后为 Alpha 页；通过 AgileReference 在 MTA 线程读取，复制后的文件在观察者退出后仍可使用 |
| 回调顺序 | **可靠性未解决**：同一回调第一次 Image 查询为空，紧接第二次查询可用。不能保证通知到达时源已填写 Image，也未验证通用完成信号 |
| 真实 Edge 的事件订阅 | 补测收到 TabThumbnailRequested 和 TabSwitchRequested，独立观察者 PID 10372；见 `modern/cases-09/edge-watch.jsonl` |
| 外部 SetActiveTab | 对自有 fixture 调用后，源窗口标题未变、未记录 TabSwitchRequested；这符合通知 Shell 的 API 语义，不能作为命令源 APP 切换的入口 |
| Shell 触发源切换/关闭 | 实际点击 Alt+Tab 中的 Beta，外部观察者记录切换请求，源 Edge 确实切到 Beta 页。关闭补测点击活动 Beta 对应的主窗口卡片 X，结果整个 Edge 窗口退出、没有 TabCloseRequested，不能算单标签关闭通过 |

图标对象的直接接口探测只排除了这一条简单转换路径，不能证明所有可能的图标回读方式都不存在。`watch` 的缩略图读取是可运行诊断：只尝试第一幅可用图像、上限 16 MiB，通过 AgileReference 在 MTA 线程读取，避免阻塞源回调。单幅复制通过，不等于可靠实时采集已完成，不能直接作为已验证基础库。

补测发现，临时交互 PowerShell 的启动/退出会扰动 Shell 选择界面。先完成部署，再仅通过 App Sandbox 的 HvSocket 发送 VM 输入，才稳定保留 Alt+Tab。`socket-alttab-2.png` 显示 Alpha/Beta 两项缩略图；`socket-beta-settled.png` 显示实际切换结果；`edge-thumbnail-09.jpg` 是从 WinRT Image 读取并解码的内容图像，并非裁剪屏幕截图。因此先前“观察不到 Edge 事件”的结果属于测试方法干扰，已由本次正向证据覆盖。

本轮真正驱动切换的是源机器的 Shell；观察者只订阅并记录请求，不能据此声称它有主动控制能力。公开 WindowTabManager 没有 request-switch/request-close 方法；删除公开集合的条目也不代表关闭源应用内部标签。进程内保留原 handler 再转发请求只是候选路线，注册截获、事件参数构造、对象身份、原线程执行与注销生命周期都未验证，不能归类成确定可行、只待实现。

最终源码补充了自有 fixture 生产者契约：SetImage 后调用 `WindowTab.ReportThumbnailAvailable()`；这向 Shell 报告图片就绪，不是观察者可订阅的 ready 事件。修正经过 build/clippy 检查，未重跑旧 fixture 图片测试。上述实际 Edge 图像及事件来自已运行的 Edge 自己的生产者，使用修正之前的 `probe-08` 只读观察代码，不受此 fixture 修正影响。[缩略图请求契约](https://learn.microsoft.com/en-us/uwp/api/windows.ui.shell.windowtabmanager.tabthumbnailrequested?view=winrt-26100)

`WindowTabCollection` 的公开接口是 `IVector`/`IIterable`，不是 `IObservableVector`。管理器公开的事件也不是应用修改集合的通知。因此本轮跨进程读取只能先作为初始快照/恢复手段，不能单凭这个结果承诺无注入、无轮询的完整实时变更流。

## 验收入口与边界

`experiments/shell-identity/Show-Fixture.ps1` 打开本机三个原生窗口。可以观察两个任务栏组，在 A 的两个窗口依次设置红/绿，清除绿看到红恢复；B 的蓝保持；再试后台窗口闪烁和停止。该入口直接验证 Windows 行为，不经过 AnyRemote 网络链路。VM 中使用同一个二进制，没有操作 Host 键鼠或修改 Host 设置。

`./experiments/shell-identity/Read-LabTabs.ps1` 读取留存的实验 Edge 当前标签，已实际运行通过。它检查记录的 PID/HWND，再从 VM 独立进程执行 query，不移动焦点、不发送按键。最新验收记录位于 `artifacts/taskbar-identity-20261011/modern/edge-live-record.json`；关闭实验后已重新打开相同隔离 profile 的两个页面。历史 `edge-record.json` 保留用于对照当时的查询证据。VM 管理通道和该 Edge 实例需仍在运行。`Run-Cases.ps1` 是自有窗口的可重复验证入口，检查分组 ID、标签改名/重排/删除及引用生命周期。

当前重点剩余不确定性是现代标签的完整采集/控制路径：图像可用时机如何可靠协调、没有源修改事件时如何保持集合一致、以及如何让客户端动作直接请求源 APP 切换/关闭。现有快照、事件与单次图像复制结果不能掩盖这些缺口。

没有采样计时器；fixture 使用消息循环。控制命令的 5 秒超时只用于避免测试目标挂起。没有验证系统 Explorer 崩溃重启、跨完整性级别、全部 Windows 构建、多屏任务栏或分组关闭设置，这些不能由本轮成功自动推导。
