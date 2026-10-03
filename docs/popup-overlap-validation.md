# Edge 重叠弹层闪烁修复

2026-10-03，用户观察到标签悬浮卡片与关闭按钮 tooltip 反复交替闪烁。

## 已修复的两处问题

客户端每次收到更新，都对所有辅助窗口调用 `SetWindowPos(HWND_TOP)`。两层重叠时，即使位置、大小和顺序完全没有变化，也会先后把各层抬到最上面。现在仅在几何或可见性改变时放置窗口，使用 NOZORDER；另外比较整组真实 Z 顺序，仅在顺序变化且 APP 在前台时，用 DeferWindowPos 批量更新。后台 APP 的更新不会把它抬到前台。

服务端把异步文字查询“完成”通知也当成“查询结果失效”，辅助窗口立即再次查询，形成无输入、无新图像仍持续发送元数据的反馈。现在分别传入“发布元数据”和“重新查询文字信息”两个条件，完成通知只消费结果。没有增加轮询、节流或延时。

## 验证

- 原生隐藏桌面测试创建两个重叠的辅助窗口，连续 32 次相同状态同步，实际 WM_WINDOWPOSCHANGING 次数为 0；强制改变顺序后能够恢复目标顺序，后台状态更新不抬高窗口。
- VM 中的真实 Edge 通过修复版 GUI 客户端打开右键菜单和跨进程文件对话框，关闭后根窗口启用、键盘同步、鼠标释放均通过。
- 在原有 Apple Music 标签的关闭按钮附近悬停，实际同时捕获 tooltip 与标签悬浮卡片。12 秒观察中，最后一次状态更新发生在 2348 ms；余下 9652 ms 没有新的状态事件，两层都保持 ready。客户端输入拒绝为 0。
- 修复前保留的日志尾部包含 1715 条 frame_received，其中 1713 条无图像，跨度约 128.5 秒。它记录了故障时重复元数据的现象，不是吞吐或端到端延迟基准。
- 全工作区测试、Clippy `-D warnings`、格式检查通过。发布构建保存在 `target/checkpoint-popup-stable/release/`。

证据在 `artifacts/popup-overlap-20261003/`：`before-status.json`、`before-trace-tail.jsonl`、`hover-states.json`、`validation-summary.json`、`after-status.json`、`after-trace.jsonl`、`console-restoration.json`。真实 GUI 菜单/对话框结果在 `artifacts/full-edge-20261003/popup-console-gui/gui-tests.json`。自动验证运行于未激活的主机测试桌面，未使用主机物理输入；不把它当成用户在前台的最终视觉验收。

## 本轮另遇到的实验会话问题

退出旧客户端并恢复控制台后，自建 RDS provider 的再次连接在显示初始化阶段失败：LocalSessionManager 记录 `DisconnectedLoggedDesktopLocked → EvConnected` 与 `CsrConnected → EvCsrInitialized` 返回 `0x80004005`，随后关闭连接。握手已选中原会话 2，后续没有成功进入可用的 remote IDD 会话。首次重连后一个延迟启动的 host 留在控制台，已按进程与可执行路径核对后清理。

已保留日志；移除明确处于 Problem 45（不在场）的实验 remote IDD 设备节点后再次连接仍失败，未删除驱动包。不能据此判定驱动、会话状态、Windows build 或某次改动是根因。本轮将菜单和重叠弹层的实测改在 VM 控制台进行，源 DPI 为 96，客户端 DPI 为 192；因此这些结果不覆盖 remote IDD 重连或同 DPI 的视觉验收。未为恢复实验而重启/注销 VM，原 Edge PID、两个标签和窗口内容保留。

会话清理报告确认 provider 配置、会话和 DPI 已恢复；最后关闭自动验证客户端和 host，原 Edge 恢复到 `(10,10)-(1014,710)`、96 DPI，鼠标及修饰键均无持有。启动 host 的管理脚本为冷启动留出了 90 秒外层期限，host 自己的 ready 等待仍为 15 秒；这不改变输入或捕获调度。原来的同 DPI 手动演示尚未重新打开，必须先解决该会话重连问题。
