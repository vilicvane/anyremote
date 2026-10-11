# 任务栏与 Shell 能力验证总览

2026-10-11。本轮将传统标签、现代标签、Jump List、托盘、分组身份、overlay 和提醒拆成独立实验。它们不属于产品 crates workspace，不依赖预研源码构建；本机验收使用已有 VM 管理通道，尚未接入正式版客户端。

## 能力与接入路径

| 能力 | 无注入获取路径 | 需要观察的源调用 | 本轮状态 |
| --- | --- | --- | --- |
| [传统标签及自定义图像](taskbar-tabs.md) | 无完整标签关系／顺序 getter | RegisterTab、SetTabOrder、SetTabActive、UnregisterTab；DWM 图像提交 | 真实 Shell 缩略图／Peek、原图复制、Host 操作回传及重开恢复通过 |
| [现代标签](taskbar-identity.md) | WindowTabManager 可在异进程晚接入读取已发布集合，并观察 Shell 请求 | 不能从集合读取能力推导操作命令或可靠图像完成通知 | 真实 Edge 标题／顺序、Shell 切换事件及一幅缩略图复制、解码通过；主动切换／关闭转发与可靠图像完成时序仍有缺口 |
| [Jump List](taskbar-jumplist.md) | Recent/Frequent；WinRT 发布项有独立身份读取路径 | 传统 custom/tasks 的成功发布事务 | 原生菜单显示和点击、本机快照恢复后远端执行均通过 |
| [托盘](taskbar-tray.md) | GetRect 只接受已知标识；UIA 不提供完整原始状态 | Shell_NotifyIcon 的 Add/Modify/Delete/SetVersion | 图标和掩码复制、GUID/ID、状态、回调、原生菜单与 Host 图标恢复通过 |
| [分组身份](taskbar-identity.md) | 可读窗口显式 AppUserModelID | 隐式系统身份不能按显式 ID 推导 | 三窗口 A/A/B 显示两个任务栏组，异进程读取通过 |
| [Overlay](taskbar-identity.md) | 没有完整图像 getter | SetOverlayIcon 中复制有效 HICON | 真实任务栏组内覆盖、清除后恢复、立即销毁原 HICON 通过；本轮未增加该 API 的拦截器 |
| [注意力提醒](taskbar-identity.md) | Shell hook 可收到后续 HSHELL_FLASH | 精确次数／间隔需要 FlashWindowEx 调用信息 | 正确源 HWND 的事件和实际任务栏提醒通过；历史状态没有完整读回 |

此前的 [缩略图工具栏](taskbar-thumbnail-toolbar.md) 和 [进度条](taskbar-progress.md) 保留各自的证据与晚接入边界。不能把其他类别的可读回能力套用到工具栏按钮。

## 实现时必须保留的语义

- **unknown 与 empty 不同。** 晚接入缺失的标签、按钮、callback version 等字段保持未知，不将“没有观察到”解释为“源端不存在”。Jump List 下一次完整 Commit 可以恢复其 custom/tasks，工具栏或托盘的部分更新不一定可以。
- **资源按有效期复制。** 原始 HICON、HBITMAP、图像列表或 COM 对象不能作为跨进程／跨机器长期引用。保存图像字节和必要语义；失败复制不得继续标记旧图像为最新。
- **操作回到源 APP。** 标签选择/关闭、按钮点击、托盘 callback 均应回到相应源对象；Jump List 任务可能启动新进程，不一定有原 HWND。客户端不直接执行远端提供的任意本地路径。
- **本机 Shell 身份独立。** 本地 proxy AppID 应含远端会话及应用身份，避免与用户本机同名应用混组；overlay 清除应保留同组其他窗口仍然有效的来源。
- **通知与渲染分开。** 获取标签集合不保证可触发源切换，成功提交图片也不保证当前 Shell 正在显示它。通用 popup 菜单继续使用原窗口采集与输入链路。

公共 crates 适合承载 owned 图像、带完整性状态的快照、状态重建和类型化操作。进程内观测、Shell 本机呈现、远程传输应分别提供后端，不把本轮 JSON、VM 管理 RPC 或固定 fixture ID 变成公共协议。

## 窗口激活与焦点同步

产品行为约定：**远端窗口获得顶层激活时，客户端应激活对应的本地映射窗口，并使键盘输入指向该远端窗口。** 例如从远端 Jump List 启动任务、通过 Shell 切换窗口或打开需要输入的对话框，本机应跟随实际激活的目标。它属于窗口状态同步，不依赖下一帧图像到达，也不使用轮询计时器。

- 区分顶层激活与内部控件焦点。同一窗口内切换输入框时，保持本机映射窗口，只更新输入／IME 上下文；tooltip、悬浮卡片等不激活弹层保持原来的焦点所有者，不能因为出现了新画面就激活它。
- 事件使用远端会话和窗口身份定位映射。目标正在创建时，只保留仍然有效的最新激活意图；目标关闭、映射取消或会话断开后不能再激活旧窗口。完整桌面模式下，焦点留在桌面视图，由远端桌面处理内部窗口切换。
- 本地操作引起的远端激活确认需要与原操作关联。重复、迟到或上个连接的事件不能把用户重新拉回旧窗口；远端独立发生的新激活仍作为新的同步事件处理。应用远端状态产生的本地通知不再回传为新激活请求，避免往返循环。
- 逻辑目标与本机实际焦点分别记录。调用激活 API 后检查结果；Windows 拒绝前台切换时保留真实状态并提示用户，不把“已发出请求”当作“已获得焦点”。本机失焦继续执行输入库的释放与状态屏障，不能让旧持键跨目标遗留。

Windows 分别提供前台窗口与控件焦点事件；前台激活也受系统规则约束。参见 [WinEvent 事件](https://learn.microsoft.com/en-us/windows/win32/winauto/event-constants) 与 [SetForegroundWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow)。

这是正式接入时的行为要求，尚不是本轮已完成的端到端能力。预研客户端已有部分辅助窗口焦点处理，正式桌面客户端当前仍使用演示数据。验收需覆盖远端 A→B 切换、对话框打开／关闭、非激活弹层、本地切走后的迟到确认，以及断连后的输入释放。

## 可操作入口

```powershell
pwsh -NoProfile -File experiments/Show-ShellValidation.ps1
# 仅打开某项
pwsh -NoProfile -File experiments/Show-ShellValidation.ps1 -Feature Tabs
# 本机原生分组、overlay 和提醒对照（非远端镜像）
pwsh -NoProfile -File experiments/Show-ShellValidation.ps1 -Feature Identity
# 重新读取 VM 中保留的真实 Edge 标签（无注入）
pwsh -NoProfile -File experiments/shell-identity/Read-LabTabs.ps1
```

默认打开三个独立窗口：

| 窗口 | 操作与成功标准 |
| --- | --- |
| AnyRemote - Tab Previews | 悬停任务栏组，选择／关闭一个彩色预览；源端相应标签变化，本机同步返回的快照 |
| AnyRemote - Jump List | 点击任务项，下方收到 VM 的实际启动回执；发布进程可以已退出 |
| AnyRemote - Tray Icon | 本机通知区域出现采集到的图标；左右键回到源 fixture，菜单验收按钮选中远端真实菜单 |

验收记录绑定进程创建时间，源 fixture 退出后不会盲目复用旧 PID。普通关闭 Host 验收窗口会释放本机图标／窗口，保留源端 fixture 供再次打开。管理通道可能需要数秒，不代表 QUIC 产品延迟；这些窗口没有替代正式远程 APP 客户端。

## 证据位置与测试

本机 `artifacts/taskbar-{tabs,jumplist,tray,identity}-20261011/` 保存原始日志、截图及断言结果，均被 Git 忽略。每个实验目录的 README 提供独立 Cargo 构建、测试和复跑入口。源码与报告可提交；虚拟磁盘、运行记录、临时 Shell 数据及凭据不进入产品提交。

本轮验证覆盖技术路线和关键生命周期，不等于所有第三方 APP、所有图像类型、所有 Windows 构建均已兼容。未覆盖的项目逐项列在专项报告中，特别是任意第三方注入、Shell 私有固定项、完整实时订阅与现代标签图像/操作边界。
