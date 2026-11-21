# macOS 窗口化 APP 的菜单镜像

2026-11-21 在 wsh-mbp（Apple Silicon，macOS 27.0.1，英文界面）上，用获辅助功能授权的 [AnyRemote Test Lab](../experiments/mac-remote/test-lab/README.md) 读取 Safari 菜单，并通过 TextEdit 菜单操作两个已保存的临时文档。本次测的是 Mac 端读取与执行能力。

## Safari

通过目标进程的 `AXMenuBar` 读取顶层项目和 Window 菜单的直接子节点。后台与前台均读到 10 个顶层项目，包含 Apple 菜单。以下计数包含 AX 返回的全部直接节点，不等同于最终应绘制的命令数。

| 读取时机 | 子节点 | 启用 | 有勾选标记 |
| --- | ---: | ---: | ---: |
| Safari 在后台 | 28 | 2 | 0 |
| 已确认 Safari 前台，Window 菜单收起 | 29 | 16 | 1 |
| 执行顶层项目 AXPress 后 | 29 | 16 | 1 |
| 执行菜单 AXCancel 后 | 29 | 16 | 1 |

收起时已能读取标题、快捷键和状态。例如 Minimize 的快捷键字符为 M，后台禁用，前台启用。打开时顶层项目的 AXSelected 从 false 变为 true，关闭后恢复 false；AXExpanded 在打开时仍为 false。本轮观测窗口内收到的 opened/closed 通知均为 0。因动态标题已脱敏，不能从这些计数断言所有标题完全相同。

## TextEdit

第一轮先展开 File，再执行 Close，两个文档均关闭。第二轮打开 A、B 后明确将焦点切回 A；读取实际焦点和文档 URL，核实 File 的 AXSelected=false，直接从菜单树找到启用的 Close（Cmd-W）并执行 AXPress。A 的窗口从 AXWindows 消失，B 的窗口仍存在且身份相同。再把焦点切至 B，展开 File 并执行 Close，确认 B 也消失。两轮都未发送快捷键。

## 客户端含义

可以为当前远端窗口绘制应用菜单，按需读取各层。激活窗口或切换文档时重新读取可用状态；本地选中命令后，由远端在有效控制权下复核目标进程、焦点窗口和项目，再执行该项目支持的动作。动态子菜单、自绘菜单、弹出对话框后的窗口接管和跨网络菜单镜像仍需分别验证。

## 复现与证据

启动方式见测试宿主说明。此机的 NSRunningApplication.processIdentifier 多次返回 -1（包括当前进程），初次结果无效。统一宿主匹配真实可执行文件路径及 NSRunningApplication 身份，只接受唯一正 PID；操作前核验前台 APP 和 AX 聚焦应用。首次临时探针创建过测试文件，因窗口枚举失败而中止，该轮不计入成功结果。

统一宿主使用固定路径、Bundle ID 及 Apple Development 签名。一次授权后，本机在同路径更新签名构建，再次启动时 AXIsProcessTrusted() 仍为 true。本轮未验证其他系统权限或证书轮换。

完整证据在外层仓库被忽略的 `artifacts/mac-menu-20261121/`。第一轮为 `run-01/safari.json`、`run-01/textedit.json`，第二轮为 `run-02/status.json`、`run-02/textedit.json`。动态文档／网页标题未写入结果。
