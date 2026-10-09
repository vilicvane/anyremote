# 管理员 APP 的 TSF 可行性验证

2026-10-09。结论：管理员权限 APP 中的原生 TSF 组词可用；普通权限进程需要通过高权限助手接入。现有通用 TIP 和文本事务不必换路线，但当前客户端／host 尚未集成这个助手入口。

本轮只验证可能影响架构的权限边界，不展开完整客户端接入或应用兼容矩阵。环境为 ANYREMOTE-LAB、Windows 11 x64、Session 1 的 console 桌面。Host 未被注入键鼠，也没有弹出主机 UAC。

## 三个对照

| 调用路径 | 结果 |
| --- | --- |
| Medium 控制进程直接接入 High RichEdit | 失败。实际 `SendMessageTimeoutW` 返回访问被拒绝 `0x80070005` |
| High 控制进程直接接入 High EDIT / TSF RichEdit | 13 项原生验证通过；EDIT 正确拒绝宣称支持原生 composition，RichEdit 支持组词／提交／取消及原有保护 |
| Medium 控制进程 → 本地 High broker → 同一 High RichEdit | 6 项通过：权限核对、原生组词和光标几何回传、Unicode 提交、取消保留正文、失焦清理及重新聚焦、断开清理 |

跨权限实验通过令牌 API 确认控制进程为 8192（Medium），broker 和 APP 均为 12288（High）。目标 RichEdit 始终是 PID 13172、主 HWND 1049526、编辑控件 HWND 1443018。

输入 `ABC` 的原生 composition 期间，把事务光标从 0 移到 3，TSF 回传的物理插入点从 `[147,200,147,225]` 移到 `[185,200,185,225]`；APP 的原生文本读取为 `ABCoriginal`。提交 `管理员输入😀` 后文本为 `管理员输入😀original`；取消、失焦清理和断开都保留该正文，没有把未提交文字补交。

文本核验由 High broker 读取专用 fixture 的原生控件完成，独立于文本事务 ACK。只有自有测试文字被记录。失焦用例先执行客户端应发送的 Abort，再把原生焦点移到同窗按钮、移回编辑框；它验证这条明确的取消路径，不证明任意 APP 自行切换焦点时都能自动撤销组词。

## 实验接入方式

`examples/ime_integrity_probe.rs` 只允许运行在实验 VM，目标限定为显式指定 PID/HWND 的原生 fixture。它复用当前 `Bridge`、`Operation` 和已有 `Pipe::create_scoped`，没有修改 TIP 的编辑实现。

broker 没有网络监听；管道限同一用户、同一会话，并核对内核报告的客户端 PID 与启动时指定 PID 一致。它持有客户端进程句柄，客户端退出会取消管道等待；连接退出时释放 Bridge 租约。客户端不能提供新的目标 HWND 或 DLL 路径。进程和窗口身份在操作前复核。Focus 请求仅用于这个固定 fixture 的编辑框／Clear 按钮对照，不是产品输入接口。

`scripts/ime/Test-IntegrityRelay.ps1` 作为 Medium 控制端发送现有组词事务，保存每项结果。它使用异步管道等待；所有等待期限用于终止故障，没有轮询或产品帧／输入计时器。`Start-NativeFixtures.ps1 -Record` 与 `Test-NativeControls.ps1 -FixtureRecord` 支持独立实验记录，避免覆盖原有 fixture 清单。

对照还修正了一处诊断：桥接代码之前把所有消息发送失败都报告为 dispatcher timeout。现在先清除并立即读取 Win32 last error，将访问被拒绝与未提供错误码的超时分开；两种失败都不会自动重试文字。新 CLI 的 Medium → High 对照确认返回 `0x80070005`，不再误报超时。

## 证据与复现

本地目录 `artifacts/ime-integrity-20261009/`：

- `before.json`、`fixtures-high.json`：原注册路径、原 APP 身份及本轮测试窗口。
- `medium-to-high.json`：旧诊断的失败输出；`medium-to-high-error-code.json`：修正后的实际访问拒绝。
- `high-native.json`：13 项直接调用结果。
- `relay-a.json`：6 项 Medium → High 转发结果；`broker-a.json`：19 个请求、三方完整性级别和断开后的原生正文。
- `cleanup.json`：本轮两个 High fixture 已关闭、broker 已退出、输入状态全部释放、TIP COM 注册路径恢复；原 PID 9016、启动时间和 Session 1 保留。

构建入口：

```powershell
cargo build --locked --release --target-dir target/quic-demo -p anyremote-ime-bridge --lib --bin anyremote-ime-lab
cargo build --locked --release --target-dir target/quic-demo --bin anyremote-text-fixture --example ime_integrity_probe
```

仅在 VM 中注册实验 DLL并以 Elevated 交互任务启动 fixture；直接调用使用相同级别的交互任务。跨权限用例先启动 Medium `Test-IntegrityRelay.ps1`，读取其 `-Ready` 文件中的 PID，再启动 High probe，传入该 PID、同名管道、固定 fixture 身份与 DLL。broker 命令形式为：

```powershell
ime_integrity_probe.exe --pipe \\.\pipe\AnyRemote.ImeIntegrity.<id> --client-pid <Medium控制进程PID> --pid <High APP PID> --hwnd <主窗口> --edit <编辑框> --dll <实验DLL> --report <新结果文件>
```

双方启动要在控制端 45 秒连接期限内完成；每次使用新的就绪文件、结果文件和管道名。收尾从 High 上下文关闭本轮 fixture，并恢复实验前记录的 TIP 注册路径。本轮保留原有实验 TIP，没有卸载之前已经安装的组件。

本轮相关检查：`anyremote-ime-bridge` 的 10 项单元测试通过；该 crate 的 all-targets 与新 probe 的严格 Clippy 均通过；三个 PowerShell 脚本语法和修改文件的格式检查通过。probe 的 Clippy 首次因当前进程未配置 CMake 路径中断，使用仓库已有的 Visual Studio CMake 路径后通过，没有修改全局配置。

## 结论边界

此实验消除了“High APP 能否使用现有通用 TSF 编辑机制，以及 Medium 能否通过受限助手控制它”的可行性疑问。正式实现可把这条桥接入口接入已有高权限助手，网络 host 保持 Medium；还需实现连接／窗口切换和异步上下文通知的集成。

本轮没有声称完整客户端的 High 窗口 IME 已可验收：没有显示本机真实候选栏，没有重跑 QUIC / remote IDD 联合链路，也没有覆盖多个 UI 线程、所有编辑器或安全桌面。回传的光标矩形证明定位数据可跨权限取得，不能单独代替真实候选栏的视觉验收。这些范围属于后续接入和兼容验证，不把它们继续列作同一基础可行性问题。
