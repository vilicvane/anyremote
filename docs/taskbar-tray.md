# 系统托盘图标采集验证

2026-10-11，独立实验位于 `experiments/tray/`。结论：**首次发布前在源进程观察 Shell_NotifyIcon，可以准确取得托盘图标、标识、提示、状态和回调版本，并在本机显示图标、向原窗口回传操作。任意运行中 APP 的完整快照依然没有公开通用读取接口。**

本轮只操作专用 VM 的自有 Rust fixture，客机为 Windows 11 Pro 26H2、build 26300.9457。没有注入 Explorer 或第三方 APP；正式版尚未接入托盘能力。

## 无注入路径与接入时机

`Shell_NotifyIcon` 提供 Add、Modify、Delete、SetVersion、SetFocus；`Shell_NotifyIconGetRect` 在调用方已知 HWND + ID 或 GUID 时返回图标矩形，没有图标枚举、原始像素、完整提示、回调消息或版本读取契约。因此它是定位辅助接口，不能作为完整接管已有图标的入口。

本轮也实际运行了外部 UIA 查询：overflow 关闭时没有源图标节点；打开后读到完整中文 tooltip、当前屏幕矩形和 `Invoke=true`，但节点 NativeWindowHandle 为 0，AutomationId 统一为 `NotifyItemIcon`，没有源 HWND、ID、GUID、回调版本或图标字节。UIA 因而可作为可见图标的有限交互辅助，不能把这些 UI 节点当成完整源注册信息。在折叠菜单关闭时，本轮 `Shell_NotifyIconGetRect` 返回的矩形也恰好是 overflow 箭头按钮的矩形；它不能保证定位到当前直接可见的源图标。

| 时机 | 已验证行为 | 可依赖的状态 |
| --- | --- | --- |
| Add 前安装观察 | Add 中图标、中文 tooltip、callback message、HWND/ID 或 GUID 均捕获，随后 SetVersion 捕获 | 可建立完整快照 |
| 已 Add/SetVersion 后接入 | 后续 tooltip、图标替换、hidden/show 修改均捕获 | 未观察到的 callback/version 保持 unknown，不能猜测 |
| 客户端断开后重开 | 源端继续记录，本机 viewer 重新读取捕获日志并创建 native NotifyIcon | 可复用源端快照，无需源 APP 再 Add |
| Delete 后 | 状态变为不存在，旧像素和版本被清除 | 再 Add 是新的初始化，不能沿用旧版本 |

托盘没有缩略图工具栏那种“固定按钮顺序”：显示位置和是否放入折叠菜单由 Shell 和用户设置管理。远端 `NIS_HIDDEN` 是 APP 的显式隐藏状态，不能等同于用户把图标放入 overflow。产品应保留客户端的托盘布局偏好。

## 捕获及资源生命周期

线程限定的 Windows hook 仅用于把实验 DLL 加载到自有 fixture。DLL 在其 UI 线程修改该 EXE 的正常导入表项，然后原样调用真正的 `Shell_NotifyIconW`。捕获日志来自 IAT 拦截，不由 fixture 主动上传；fixture 另记 oracle，验证器对比两条路径。

- `NIM_ADD` 时复制 32×32 HICON 的 BGRA 色彩及 AND mask；APP 在 API 返回后立即销毁原 HICON。之后独立 exporter 和 Host viewer 仍能读取并显示完整像素。
- 图标替换再次复制新像素。tooltip-only 修改把未声明的 HICON 故意设成无效值；捕获不读取该字段，原像素保留。
- `dwStateMask` 只修改声明的状态位。Delete 清理图标及版本；失败调用不会改 reducer。
- 既验证 `(HWND, uID=407)`，也验证独立 GUID。GUID 用于 Shell 操作寻址；callback 仍必须按该 APP 选择的版本解析 ID。

本实验只覆盖当前 Unicode 结构、一个图标/fixture 和正常 EXE 导入。生产拦截还需覆盖其他模块、动态加载、32 位、并发/卸载、授权及跨完整性等级。不得把本次受控 IAT 结果描述为已经能通用接管所有 APP。

## 回调、原生菜单与重开窗口

| 回调版本 | 编码 | 实测 |
| --- | --- | --- |
| 旧版 0 | WPARAM 为原始 ID，LPARAM 为鼠标事件 | ID 407 的 WM_LBUTTONUP 回到原窗口 |
| 版本 4 | LPARAM 高 16 位为 ID、低 16 位为事件；相关事件的 WPARAM 为有符号 16 位屏幕锚点 | NIN_SELECT 的坐标 `(-40,-80)` 原样到达，未误读为正数 |

本机左键回传可重新显示源 APP 隐藏的同一窗口。版本 4 右键回调在 VM 的 `(640,450)` 打开了真正的 `TrackPopupMenuEx` 原生菜单；截图保留两个菜单项。早期一轮键盘消息投递使菜单返回命令 701；在切换其他前台 APP 后复测，这种投递不能可靠操作原生菜单，因此已从验收入口移除。

追加直接右击 Windows Shell overflow 中的原图标，观察到 Shell 依次发送 `WM_RBUTTONDOWN`、`WM_RBUTTONUP`、`WM_CONTEXTMENU`。fixture 已修正为版本 4 只在 `WM_CONTEXTMENU` 打开菜单，旧版只在 `WM_RBUTTONUP` 打开，避免一次右击进入两层菜单。修正后的截图只有一次菜单，回调锚点为 `(1627,994)`。这次物理右击的后续键盘工具使菜单返回取消 0；它只作为真实 Shell 事件与画面证据，不能冒充命令 701 已执行。

最终回归明确发现：虽然 fixture 按标准模式在 `TrackPopupMenuEx` 前调用 `SetForegroundWindow`、结束后投递 `WM_NULL`，后台 RPC 发出的回调没有真实用户输入授予，VM 前台仍可能是 Edge。当前验收器通过 `GetMenuItemRect` 取得原生菜单项位置，并要求命中窗口属于源 PID、类名为 `#32768`、源线程仍拥有该菜单，才在专用 VM 中发送鼠标点击。当前源窗口分别实际返回 701 和 4093；前者恢复同一 HWND，后者产生了新的 tooltip IAT 捕获记录。

实验管理通道每个 RPC 都启动新的交互 PowerShell，跨 RPC 保留的菜单可能被取消。因此本机两个验收按钮会在同一个 RPC 中**重新打开**原生菜单并选中对应 fixture 项，而不是操作先前那个菜单实例；程序等待实际命令和后续效果，不把取消 0 记作成功。产品的持久输入通道仍需单独验收，不能从这个脚本限制推断产品是否存在同样问题。

要注意坐标语义：客户端托盘位置不能直接当远端桌面位置。可以选择远端有效锚点，再把产生的源菜单作为普通 popup surface 映射到本机托盘附近。旧版 APP 还可能调用 GetCursorPos；仅重打包新版本坐标并不能覆盖它，需与远端输入/鼠标位置策略协同。

Host 验收器显示真实捕获的图标，并创建本机 native NotifyIcon。原生托盘和窗口中的图标均可左右键操作。右键后的两个按钮是 **fixture 的验收控件**：它们选择远端真实菜单，不是任意 APP 菜单读取器。通用 APP 的菜单画面和点击应复用现有窗口捕获/输入能力；owner-draw、子菜单或 Chromium 自绘菜单不应硬改写为本机菜单项。

该 viewer 的回传固定使用本 fixture 的版本 4、ID 407 和 callback 消息，不是已经按任意捕获快照实现的通用路由器。它显示彩色 BGRA 平面；捕获保存了 AND mask，但 viewer 尚未重建 mask/单色/XOR 图标。

## 结果与证据

本机 `artifacts/taskbar-tray-20261011/` 保留：

- `cases.json`、三个 PID 的 `.jsonl`、`verified.json`：3 组、22 个状态检查点，独立捕获和 oracle 像素一致，早/晚接入、部分修改、GUID、旧/新回调均通过。
- `menu.png`：原生远端菜单实图；`menu.jsonl`：锚点、命令 701 及同一 HWND 重开记录。
- `mirror.json`：当前源进程/创建时间/会话，作为可重开验收入口；`mirror-selftest.json`：本机原生图标和变更自测结果。
- `reopened-applied.json`：关闭自测进程后，独立 Host viewer 从保留快照恢复图标及中文提示。期间发现隐藏 PowerShell 的控制台编码为 CP437；验收通道已在编码、解码两端明确使用 UTF-8。
- `uia-closed.json`、`uia-overflow-fixed.json`：外部 UIA 在 overflow 打开前后的实际结果；`shell-menu-fixed.png`、最终 `5408.jsonl`：修复后的真实 Shell 单次菜单及 v4 回调序列。最早失败的双菜单截图和日志也保留供对照。
- `menu-input-test.json`、`menu-input-second.json`：当前源进程的受限鼠标输入、原生菜单命令 701 / 4093 及实际效果；`mirror-selftest.json` 同时记录本机验收入口的两项菜单命令验证。

Rust reducer 三个单元测试、全目标 Clippy `-D warnings`、fmt 及 PowerShell 语法检查通过。管理通道仅供实验，延迟不代表产品传输性能；图标点击回传也不意味着完成通用菜单画面接入。

验收命令：

```powershell
pwsh -NoProfile -STA -File experiments/tray/Show-Mirror.ps1 -Record artifacts/taskbar-tray-20261011/mirror.json
```

关闭本机 viewer 会移除自己的托盘图标，源 APP 保留。需要彻底结束时只关闭记录中的 `tray-fixture.exe`，DLL 随进程卸载。

## 官方依据

- [Shell_NotifyIconW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyiconw)：操作和版本重设要求。
- [NOTIFYICONDATAW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/ns-shellapi-notifyicondataw)：有效字段、GUID、状态 mask 及 callback 参数布局。
- [Shell_NotifyIconGetRect](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyicongetrect)：已知标识到矩形的公开查询。
- [通知区域概述](https://learn.microsoft.com/en-us/windows/win32/shell/notification-area)：图标、菜单和通知的职责。
