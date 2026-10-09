# 多 DPI 与会话交接验证

2026-10-08。多窗口独立 DPI 已实现并通过实测；AnyRemote 与本机之间的正常往返保留 APP 实例。普通 RDP 不能接管本次用过自定义 provider 的原会话。2026-10-09 的[后续排查](rdp-session-handoff-investigation.md)已通过 LSM 运行日志定位到会话保留的协议 GUID 检查；用户随后同意将其记录为当前方案的 limitation。跨协议交接未通过，不再列作原因未明的待验证项。

## 独立 DPI 的实现

remote IDD 现在支持最多四条显示路径，每条固定 3840×2160、120 Hz，横向排列。组控制器负责分配拓扑，每个 APP host 通过 `--remote-display-index` 选择一条路径。客户端依然发送原有 viewport / DPI，单个 host 的请求只改变对应显示器的缩放，并把 APP 放回指定显示器。

Windows 的 `IddCxAdapterDisplayConfigUpdate` 接收整个布局，所以两个进程不能各自提交仅含自己的路径。驱动在同一把锁下完成读取、修改和提交，保留其他路径的 DPI。旧单显示器缩放命令在多路径状态下明确拒绝，防止旧调用覆盖新布局。拓扑命令使用 IOCTL 0x810 / 0x811，与刷新相位诊断的 0x802 / 0x803 分开。

驱动保存的是请求值；Windows 的实际 DPI 仍通过显示消息、窗口几何和新捕获帧确认。没有新增产品轮询或帧定时器。原生测试的超时只用于限制实验时间。[显示配置 API](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/nf-iddcx-iddcxadapterdisplayconfigupdate)、[逐路径缩放字段](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_displayconfigpath)

## 实测结果

目标为 ANYREMOTE-LAB 的 Windows 11 Pro；应用报告的 `RtlGetVersion` 为 build 26300。两份 Per-Monitor V2 原生 EDIT fixture 始终属于 Session 1，PID 为 1156 / 10860，HWND 为 393822 / 1442784。第二份窗口保留文本 `b`，第一份在输入验证后为 `a`。

| 验证项 | 结果 |
| --- | --- |
| 100% / 150%、150% / 200%、200% / 100% | 两窗口分别获得 96 / 144 / 192 DPI；原生字体随 DPI 重建 |
| 两个 host 并发更新不同显示路径 | 两个请求均保留，没有互相覆盖 |
| 把两窗口交换到对方显示器 | DPI 跟随目标显示器；PID、HWND、文本保持 |
| 四显示器 100% / 125% / 150% / 200%，再缩回两条 | 实际显示拓扑与 DPI 符合请求 |
| 多路径状态收到旧单屏缩放请求 | 拒绝，原拓扑保持 |
| 两个真实 QUIC 客户端同时连接 | 分别收到 96 / 144 DPI 的有效画面；鼠标、Ctrl+A、原始按键落到对应 EDIT |
| 关闭第一客户端，以 200% 重连 | 第一窗口为 192 DPI；第二窗口仍为 144 DPI，文本保留 |
| 第一窗口最大化、还原、最小化、还原 | 第二窗口 DPI 保持，第一窗口恢复有效画面 |
| 返回本机 | 两窗口回到各自原位置、客户区尺寸和 96 DPI；无残留按键 |
| RDP 对照结束后再次连接 AnyRemote | 同一组原 PID/HWND 再次通过四项真实客户端验证，随后再次恢复本机 |

证据根目录：`artifacts/multi-dpi-20261008/`。`results-02.json` 为六项原生验证；`clients-01/results.json` 和 `clients-after-rdp/results.json` 各为四项实际 QUIC 验证；`full-restoration.json` 和 `after-rdp-restoration.json` 为逐窗口恢复及输入释放证明。

自动验证完成并保存恢复证明后，关闭这两个实验窗口，另开 PID 6332 / 9016 供人工验收，避免旧 baseline 的两小时任务期限打断试用。人工入口记录在 `manual-demo.json`，不把这组新实例算进前述跨会话连续性证据。

上述字体是 APP 自己按 DPI 重绘，未放大低 DPI 截图。测试客户端使用 100% / 150% 覆盖值，便于在同一 Host 屏幕比较；没有要求修改 Host 显示设置。尚未把两个物理 Host 显示器间的真实拖动列为本轮人工验收完成，也不把原生 fixture 结果推广为所有第三方 APP 的 DPI 兼容保证。

组内槽位当前由实验控制器静态分配，单端断开时保留，整个会话结束时恢复。正式实现仍需会话级显示租约，处理动态增加窗口、跨进程归属和连接替换；同一个 APP 新建无 owner 顶层窗口的独立客户端生命周期仍在原来的待办范围。

## 普通 RDP 对照：未通过原会话接管

Host 使用 Windows 自带 RDP ActiveX，只连接实验 VM，在屏幕外创建不激活的诊断窗口。未注入 Host 键鼠。临时 RDP 防火墙规则仅允许 192.168.42.1 访问 VM 的 192.168.42.2:3389。

1. 原 Session 1 在 console 时，RDP 账号认证成功，但返回 `OnLogonError=-5`，表示会话占用确认；尚未完成接管。
2. 主动断开 Session 1 后，RDP 登录成功，却进入同一 SID 的 Session 6；原 APP 仍在 Session 1。
3. 调用 `WTSConnectSessionW(1, 6, ..., TRUE)` 被拒绝，错误 7069：`ERROR_TS_INCOMPATIBLE_SESSIONS`。
4. 把 Session 1 接回 console 后再次调用，仍为 7069。此时 `WTSClientProtocolType` 对 Session 1 返回 0、Session 6 返回 2，所以只看这个字段不能判断能否交接。
5. 对纯 RDP Session 6 做 RDP → console → 断开 → RDP 重连，成功接回同一 Session 6。这证明本次账号、RDP 连接和基本恢复路径可用。
6. 原 Session 1 接回 console；退出本次创建的空 Session 6，关闭诊断客户端，还原 RDP 禁止连接值为 1、listener 启用值为 1，并删除临时防火墙规则。随后同一批 APP 重新接入 AnyRemote，显示、DPI、输入和本机恢复均通过。

`rdp-live-session.txt`、`rdp-explicit-handoff.txt`、`rdp-from-restored-console.txt`、`rdp-baseline-reconnected.txt`、`rdp-cleanup.txt` 保存上述结果。`rdp-07/events.jsonl` 和 `rdp-08/events.jsonl` 有真正的 `login_complete` 事件，不能把它们当作接管原 APP 的成功证据。

本轮结束时，证据只把问题限定在这台 VM 的会话兼容/仲裁路径，尚未分离自定义 protocol、remote IDD 和会话历史各自的影响。后续 RDP-first 对照和 LSM 跟踪已确认本次 7069 的直接原因是会话保留的协议 GUID 与接入端不一致，详见上文链接。经过 console 不能清除这个记录；本轮没有改协议类型来冒充 RDP，没有注销原 APP 会话，没有修改 Windows 二进制。

官方依据：[会话连接参数](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw)、[RDP 登录事件](https://learn.microsoft.com/en-us/windows/win32/termserv/imstscaxevents-onlogonerror)、[系统错误码](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--6000-8199-)。

## 环境与检查

新驱动版本为 0.15.0.1；DLL SHA-256 为 `4C5C4D24DA0B3A5C34073F8DB6956D81F66BEF20048996028999B4A8BA055C0B`。构建、签名校验、客机安装和可选 PhaseProbe 构建均完成。安装前修正了 VM 错误的时区/时间；旧的离线 remote IDD 节点处于待重装状态，删除那个已确认非活动的节点后，新驱动正常加载。没有修改 Host 时间或显示设置。

服务端 101 项测试通过，七个相关 PowerShell 脚本语法检查通过，Rust 格式检查通过。拓扑探针 Clippy `-D warnings` 通过；服务端严格 Clippy 仍有六处原有的 `microphone.rs` / `passkey_stream.rs` / `system_passkey.rs` 风格告警，本轮没有修改这些模块。当前 VM 的 NVIDIA 设备未枚举为在线；本轮结果不包含硬件编码性能结论。

复测入口：先构建 `anyremote-app-host` 和 `remote_display_topology`，安装新 remote IDD，再用 `Start-LabDemoGroup.ps1 -IndependentDisplays` 准备组。`Test-LabRemoteDpi.ps1` 在客机交互会话运行，`Test-LabIndependentDpiClients.ps1` 在 Host 隐藏桌面运行。人工入口为 `Show-LabDemoGroup.ps1 -Record <run.json> -Frameless`；最后一个客户端关闭后，现有 watcher 恢复所有 APP 和本机会话。
