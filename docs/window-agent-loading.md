# Window Agent 的独立 Common Controls 依赖

2026-10-12，将任务栏预览接入完整 APP 客户端时，首次连接在 Window Agent 安装阶段失败，目标三标签 fixture 随后不再响应窗口消息。已确认是注入 DLL 缺少自身的 Common Controls v6 依赖声明，并已修复 DLL 的构建配置。本机独立加载回归已通过；本轮 VM 完整客户端重验由整合记录单独追踪。

## 故障证据

本机证据位于正式仓库根目录的 `artifacts/shell-preview-integrated-20261012/ecb7cd7cefa44b07921c93041cb68ad3/`，不进入代码提交：

- `window-agent-wmnull.json`：目标 PID 8196、HWND 655710、线程 2680；`IsHungAppWindow=true`，连 `WM_NULL` 都没有响应。因此不是仅注册消息被过滤。
- `window-agent-process.json`：Window Agent DLL 已映射入目标，Common Controls 为 `5.82.26100.8328`。UI 线程等待 `UserRequest`，另一线程 6656 等待 `LpcReply`。
- `window-agent-wait-chain.json`：没有发现可枚举的等待环，也没有发现 WerFault；该结果不能排除 DLL loader 等待。
- `fixture-window-agent-hang.dmp`：线程 6656 的 RIP 位于 `NtRaiseHardError`，状态码 `0xC0000139`（`STATUS_ENTRYPOINT_NOT_FOUND`）。从寄存器及线程栈内的参数直接解出缺失名称 **`GetWindowSubclass`**。线程 2680 的栈内返回地址包含 `LdrLoadDll` 和 `LoadLibraryExW`，与等待 DLL 加载完成一致。
- `hang-stack-candidates.json`：按 dump 中模块范围筛选并符号化的栈内地址。它是辅助地址清单，不是完整的调试器栈展开；缺失入口结论来自 HardError 的实际参数。

原目标已保存 dump，随后按精确 PID 清理并重启为 fixture PID 8968、HWND 6226026。远端会话没有重启。本次故障恢复没有保留原 APP 实例，不能计作“实例不中断恢复”通过。

## 原因与修复

`research/build.rs` 只给主包的 EXE 和 examples 嵌入 Common Controls v6 manifest。`crates/window-agent` 是单独的 `cdylib`，原来没有自己的 manifest。常见已有 APP 自带 v6 依赖，因此早期 Edge 测试没有暴露问题；无 v6 manifest 的 APP 可以合法使用 v5，但 v5 没有名为 `GetWindowSubclass` 的导出。微软明确要求该函数使用 [Common Controls v6](https://learn.microsoft.com/en-us/windows/win32/api/commctrl/nf-commctrl-getwindowsubclass)。

修复在 DLL 自身嵌入 resource ID 2 的 manifest，显式依赖 `Microsoft.Windows.Common-Controls 6.0.0.0`。这是 DLL 自己的加载依赖，不要求修改目标 EXE，也不更改目标进程后续选择 Common Controls 的默认上下文。微软的 [DLL manifest 示例](https://learn.microsoft.com/en-us/previous-versions/windows/desktop/mmc/supporting-visual-styles-in-snap-ins)使用同一资源 ID。

修改位于 `crates/window-agent/build.rs` 和 `crates/window-agent/windows.manifest`。没有更换 Hook 或 subclass 逻辑，没有使用未公开 ordinal，也没有给 fixture 添加 v6 manifest 来绕过缺陷。`src/window_agent.rs` 的消息失败信息同时补充目标 HWND、owner、Win32 错误、窗口挂起状态和耗时，便于区分以后不同的失败原因。

## 可重复回归

```powershell
cargo test -p anyremote-window-agent --test isolated_dependency
cargo test --release -p anyremote-window-agent --test isolated_dependency
cargo clippy -p anyremote-window-agent --all-targets -- -D warnings
cargo check --bin anyremote-app-host
```

回归程序本身不带 v6 manifest。它显式构建当前 DLL，先加载 APP 默认的 v5，并确认该模块没有 `GetWindowSubclass` 命名导出；再加载 Window Agent，检查 DLL 实际 IAT 中的该函数指向另一份 v6 模块。最后再次从测试 APP 加载 `comctl32.dll`，确认仍得到原来的 v5。失败依赖被配置为返回错误，避免测试打开 loader 错误对话框而挂住。

debug/release 加载回归、crate 全目标严格 Clippy 及 APP host 检查已通过。修复后的 VM 整合运行已成功注入目标 fixture，并将其调整为 192 DPI、1600×1000，完整客户端收到 APP 视频；证据为正式仓库 `artifacts/shell-preview-integrated-20261012/c9cf90c5193f448198289051e6d53643/` 的成功重连记录。本次完整任务栏交互仍待用户验收；首次视口 ACK 超时也单独追踪，不由 DLL 加载修复涵盖。
