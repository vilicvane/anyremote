# 同一会话中的 APP 与完整桌面视图

2026-10-09。目标是让客户端在独立 APP 和完整桌面之间切换，保留同一 Windows 登录会话及 APP 实例。UAC 临时呈现安全桌面，结束后返回原视图。这不是把会话交给 RDP。

**本轮已确认捕获与安全桌面控制的底层可行性；没有完成客户端模式切换。** 普通桌面的网络视频、全局输入路由及连续安全桌面视频仍需集成。当前结果不等于 RDP 全功能兼容。

## VM 实测

环境为 `ANYREMOTE-LAB`、Windows build 26300、App Sandbox / GPU-PV 和现有 WRDS provider / remote IDD。APP 与探针在 Session 1，provider 活跃时 console 标识为 Session 13。显示拓扑为一个 3840×2160 输出。本轮没有操作 Host 桌面。

| 检查 | 结果 | 证据边界 |
| --- | --- | --- |
| 完整普通桌面 | WGC `CreateForMonitor` 与 DXGI 均取得图像；目视包含壁纸、图标、任务栏及 APP | WGC 的 D3D 设备报告为 hardware；未测整桌面编码和传输性能 |
| 多个窗口重叠 | 两个独立进程的窗口按真实桌面遮挡关系呈现 | 直接捕获 Windows 合成后的显示输出；不自行拼接窗口，不显示被遮挡或最小化窗口的隐藏内容 |
| APP 与桌面捕获共存 | 原 APP 的 WGC 实例保持存活，同时捕获显示器 | 第一次静态用例无新 APP 帧，等待 5 秒到期，不能用它证明恢复；后续 UAC 用例获得更新的 APP 帧 |
| UAC 捕获及取消 | Session 1 的 SYSTEM 助手进入 WinSta0/Winlogon；DXGI 截图目视确认专用目标的真实 UAC，Escape 注入 2/2，发起端独立返回 1223 | 只取消本实验固定、校验过的只读目标；本轮没有测试凭据输入型提示或网络控制 |
| UAC 后恢复 | 普通桌面恢复，两个 APP 仍在；原 APP 的同一个捕获对象返回新帧 | PID 9016、HWND 197370、TID 8392 不变，捕获没有重建；尚未测试客户端自动切换 |
| 收尾恢复 | Session 1 返回本机，原 APP 的位置及 96 DPI 恢复，标题恢复，启动时间不变 | 新建窗口、探针、UAC 临时服务均已退出；在恢复后的交互会话核对鼠标及修饰键无残留 |

UAC 前后 APP 帧时间戳分别为 `864504999999` 和 `864595333333`（100 ns）。两帧内容哈希相同，因为测试没有修改原 APP 的正文；不能把更新的时间戳描述为正文发生变化。

25 秒观察中，显示器 WGC 收到 138 帧，其中 28 次读取当前输入桌面返回 AccessDenied，之后恢复为 Default。**WGC 回调仍发生不能证明取得 UAC 像素。** 安全桌面的成功证据来自 SYSTEM 助手的独立截图及取消结果。正式切换应依据桌面状态及权限，不能仅看普通捕获是否仍在出帧。

普通桌面的初次静态用例在 3 秒内仅收到一帧，这是事件驱动采集的结果，不是 1 fps 性能测量。安全桌面 DXGI 的等待约 11 ms，CPU 读回并保存 PNG 约 314 ms；其适配器为 Microsoft Basic Render Driver。这些诊断值不代表连续视频或端到端延迟。10 月 6 日同类环境曾需 GDI 回退，本轮 DXGI 成功不能消除设备及桌面变化后的重建需求。

## 实现增量与复现

- `src/capture.rs` 共用 WGC 初始化，新增 `new_monitor_event_driven`；原有 HWND 入口保留。显示器入口包含鼠标，沿用帧事件和原生帧率上限。
- `examples/desktop_capture_probe.rs` 仅允许运行于专用 VM，保存显示器帧、会话状态和可选 APP 捕获的前后证据。容量为 1 的唤醒通道合并通知；实验期限和无帧超时不是周期采样计时器。
- `Test-LabActiveSessionUac.ps1` 将普通用户发起任务显式绑定 `TargetSession`，避免多会话时落入错误桌面。

在专用 VM 已建立的远程会话内运行下列探针；输出目录必须不存在，HWND/PID 应来自当次记录：

```powershell
desktop_capture_probe.exe --out C:\AnyRemoteLab\full-session-new --seconds 25 --window <HWND> --pid <PID>
```

等待输出目录的 `monitor-0-ready.json` 就绪后，可从现有 VM 管理通道运行 `Test-LabActiveSessionUac.ps1` 的固定目标取消实验。本轮 UAC 用例使用同一个存活的 APP 捕获对象贯穿安全桌面切换。

检查：探针 release 构建、严格 Clippy 和继承的三个桌面像素判定测试通过；APP host 编译检查通过。对 APP host 的严格 Clippy 仍有未修改的 `microphone.rs`、`passkey_stream.rs`、`system_passkey.rs` 既有 lint，不将其计为本轮通过。

## 正式实现的切换语义

会话及 APP 生命周期应独立于视图。APP 模式选择一个窗口及其关联弹层；桌面模式选择该会话的一块或多块显示输出。仅切换呈现范围不应触发注销、RDP 接管、APP 重启或默认重置 APP 的 DPI / 位置。独立 APP 适配造成的窗口布局，需要与桌面模式的显示拓扑策略协调；多屏合成尚未在本轮验证。

切换时先结束旧视图的输入手势并释放持键，再发布新视图代次、坐标变换和首个有效画面，随后接受新视图输入。旧代次的指针包不可作用于新桌面。视频解码器也应收到尺寸与编码配置变化的明确边界。已有 QUIC 连接可以作为后续会话级通道的基础，但本轮没有测试同一条连接上的模式切换。

UAC 是临时安全桌面状态：保存用户选择的 APP / 桌面视图，由目标会话的 SYSTEM 助手提供安全桌面画面及输入；安全桌面结束后恢复保存的视图，并重新确认画面和输入坐标。普通用户的监视器捕获不能获得安全桌面权限。微软对 Desktop Duplication 明确要求只有 LocalSystem 可以访问安全桌面，桌面切换也可能要求重新创建捕获对象。[DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput)

完整桌面扩大了用户可见和可控的范围，模式切换应在授权模型中明确表达。已有 APP 连接本身不应隐式授予整桌面或安全桌面控制。连续安全桌面视频、全局键鼠、凭据型 UAC、锁屏登录、SAS、多显示器及受保护内容均不在本轮验收范围。

先前的同一会话 RDP 接管限制仍存在；这里的两种视图共用 AnyRemote 会话，因此不需要触发那条接管路径。

## 本机证据

原始记录位于正式版根目录 `artifacts/full-session-20261009/`，不会进入 Git。相对于当前 `research/docs/` 的链接如下：

- [普通桌面记录](../../artifacts/full-session-20261009/remote-desktop.json)、[截图](../../artifacts/full-session-20261009/remote-desktop.png)。
- [双窗口与静态 APP 捕获](../../artifacts/full-session-20261009/app-desktop-app.json)、[重叠截图](../../artifacts/full-session-20261009/overlapping-windows.png)。
- [UAC 独立结果](../../artifacts/full-session-20261009/uac-cancel.json)、[提示截图](../../artifacts/full-session-20261009/uac.png)。
- [贯穿 UAC 的捕获记录](../../artifacts/full-session-20261009/uac-transition.json)、[恢复后的桌面](../../artifacts/full-session-20261009/desktop-after-uac.png)。
- [会话和窗口恢复](../../artifacts/full-session-20261009/session-restoration.json)、[管理侧清理](../../artifacts/full-session-20261009/final-cleanup.json)、[交互会话最终核对](../../artifacts/full-session-20261009/final-interactive-cleanup.json)。管理进程不能跨会话查询 HWND，其记录中的 `hwnd_owner=0` 不代表窗口消失；窗口身份及持键以交互会话核对为准。

首次会话启动遇到过期 fixture PID，未进入会话接管；后用当前存活 APP 的记录完成测试，并在收尾按原字节恢复旧 fixture 记录。另有初次证据目录权限失败，之后仅向实验账户授予本轮新建目录写权限。失败记录保留，未计入通过项。
