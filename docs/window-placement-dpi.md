# 单 APP 的位置、尺寸与 DPI

v8 已实现客户端视口驱动的原生窗口尺寸调整、实际 DPI 回报和有条件恢复。输入使用画面几何代际校验，布局变化后等待新采集会话的画面。2026-10-02 已在 Windows 11 Pro VM 验证尺寸适配、真实 96→120→96 DPI 切换、断开恢复及保留本机修改。

请求某个 DPI 不会直接改变任意第三方 APP 的绘制密度。主机可以把支持 per-monitor DPI 的原生窗口移到现有、DPI 匹配的显示器；没有匹配显示器时，按实际 DPI 换算尺寸，并明确报告仍需客户端缩放。当前实现不修改 Windows 全局缩放，也不伪造 `WM_DPICHANGED`。

产品约束：不能为了远程 APP 适配而更改远端现有显示器的分辨率或缩放比例。需要继续验证独立虚拟显示器承载目标窗口的方案，并保持断开后回到原显示器、原窗口状态。下文通过 VM 设置页切换缩放只用于诊断 APP 的真实 DPI 响应，不属于产品适配流程。

## 已确认的越界点击原因

2026-10-01 的 VM 实测：桌面为 1024×768，工作区为 1024×720，源窗口外框为 `(522,129)-(1282,649)`，客户区为 `(530,160)-(1274,641)`。WGC 仍返回完整 744×481 客户区；Clear 对应的系统鼠标坐标超出桌面，主机日志返回 `click outside virtual screen`。

只将外框左边缘移到 264，保留 PID 4608、HWND 459568、744×481 客户区及 96 DPI，Clear 即能通过原有 SendInput 路径触发。证据：`artifacts/app-demo-20261001-07/geometry-fit.json`、`after-fit-click.json`，以及 v6 的真实拒绝日志。这证明捕获范围与系统鼠标可达范围不同。[MOUSEINPUT 坐标定义](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput)

v7 已在同一实例验证：对原来屏外的 Clear 执行点击时自动最小平移、点击计数增加，断开后外框恢复为 `(522,129)-(1282,649)`；见 `offscreen-click-v7.json` 与 `geometry-restored-then-fit.json`。位置判断检查真实显示器，不能把多显示器之间的空洞当作有效区域。

v8 的视口适配会将窗口放入工作区。若之后本机又把窗口移到屏外，显式点击仍可触发最小平移，但原点击会被拒绝，必须等待新几何画面后重试。悬停不触发移窗，遮挡检查继续有效。

## v8 视口与原生尺寸

内容缩放可以与本机窗口 DPI 分开指定：`scripts/Show-LabAppClient.ps1 -ContentScalePercent 100`（客户端参数 `--content-scale-percent 100`）以 **800×500 物理像素**打开 APP 可用区，并请求 96 DPI 的内容。窗口边框、状态栏和坐标查询仍使用真实显示器 DPI；此时协议字段 `client_dpi` 表示内容请求密度。省略参数则继续跟随显示器缩放。对当前 96 DPI 源 APP，100% 模式实测发送和显示均为 800×500，像素比例为 1:1，源 PID/HWND 不变；该选项不会改变显示器设置。若源 APP 的实际 DPI 或尺寸约束不同，仍按实际返回结果显示，不能保证所有 APP 都是 1:1。

客户端在连接、窗口大小或 DPI 变化时发送独立的 `Viewport` 请求。首次创建以 APP 可用区 800×500 DIP 为目标，按实际窗口 DPI 换算外框，并限制在所在显示器工作区内；创建过程只提交最终视口。`ViewportSpec` 包含 APP 可用区的物理宽高、客户端 DPI 和递增的请求代际；可用区扣除本地状态栏，不使用上一帧的 letterbox 区域反推尺寸。最小化产生的零尺寸不发送。客户端先取消旧指针手势并完成键盘 reset，再提交最新视口；它与键盘 epoch 是不同的状态。

主机先核验固定 PID/HWND 和解锁后的 Default 桌面，再保存原生 `WINDOWPLACEMENT` 及实际几何。客户区的目标物理尺寸按以下公式取整：

```text
目标远端客户区像素 = 客户端可用区物理像素 × 远端窗口实际 DPI ÷ 客户端 DPI
```

这个换算保留两端相同的 DIP 空间范围。例如客户端要求 **900×600、144 DPI**，远端仍为 **96 DPI**，目标客户区是 **600×400**；返回的 `actual_dpi` 仍为 96、`dpi_mismatch=true`。客户端放大收到的图像，不能把这个结果称为远端已按 144 DPI 绘制。APP 的最小尺寸或工作区限制可能进一步改变实际大小。

`src/window_placement.rs` 使用窗口的实际 DPI 计算客户区对应的外框，查询 APP 的 `WM_GETMINMAXINFO`，并同时限制在工作区和当前单边 2048 像素的采集上限内。最大化窗口暂时恢复为普通窗口，再应用尺寸；不通过改变焦点或 Z 序完成布局。完成后重新读取实际客户区与 DPI，`constrained` 和 `detail` 报告约束结果。[SetWindowPos](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)

如果 APP 支持 per-monitor DPI，主机先查找现有、DPI 等于客户端请求的显示器；存在时尝试移入，让 Windows 和 APP 处理真实的 DPI 变化。显示器 DPI 通过位于该显示器内的临时隐藏 PMv2 窗口查询。移动后以目标 APP 的 `GetDpiForWindow` 实际返回值计算尺寸，不能根据请求值猜测已经切换。运行中观察到实际 DPI 改变时，主机按最新视口重新计算一次；普通窗口位置事件不会反复触发尺寸调整。

## 新几何必须配新画面

`Response.geometry` 返回源几何代际、实际物理宽高和 DPI、已应用的视口请求代际，以及 `pending_frame`、`constrained`、`dpi_mismatch`。布局 ACK 只说明该请求处理结果，不证明新画面已绘制或显示。

每次成功应用新视口，包括尺寸没有变化或被约束的请求，都会推进源几何代际并重建 WGC 会话。这样静态 APP 也能提供该代际的初始画面。原生目标窗口的位置事件另有递增计数；即使多个通知合并，或窗口从 A 尺寸变到 B 再回到 A，旧代际仍会失效。采集前后及发布前都核验实际客户区、DPI 和事件计数，不能仅因宽高相同就把旧图标成新代。

客户端可以继续缩放显示上一张图，但只有最新视口已应用、`pending_frame=false` 且实际像素与最新源几何代际一致时，才恢复指针输入。`Move`、`Click`、`LeftDown`、`LeftUp` 均携带 `geometry_generation`；主机再对当前原生几何校验。旧代际的松键事件会走本连接持有状态的取消与释放，避免因拒绝旧坐标留下按住状态。慢消费者队列也不会把旧代际像素合并进新代际元数据。

## 断连与恢复

主机在正常断连和可处理的连接错误后，先释放本连接持有的输入，再尝试恢复原生位置、尺寸与最大化状态。恢复要求 PID/HWND 仍有效，当前完整几何仍等于最后一次受管理的状态。若用户已在主机上移动、缩放或最小化窗口，保留新的本机状态；后续再次适配时，以该状态作为新的恢复基线。

恢复后还会检查实际外框、客户区、DPI 和显示状态。显示拓扑或系统缩放改变后，原几何未必能重现；此时记录恢复失败，不能声称 DPI 已还原。当前没有进程被强制终止或系统断电后的持久化恢复机制。第三方 APP 自行延迟调整窗口，也可能与本机用户操作无法仅凭几何区分，因此采取保守恢复策略。

## 事件驱动与必要超时

正常 GUI 路径没有固定帧率、画面轮询、resize 防抖或输入后的固定等待。视口队列只保留最新未发送请求；采集线程只保留最新几何命令，创建 WGC 会话时不持有提交命令的锁。输入 ACK、WGC `FrameArrived`、原生窗口/会话事件和 UIA 查询完成分别唤醒处理。静态窗口不会因一段时间没有新帧而失效。

当前保留以下失败或清理边界，它们不会使正常成功操作固定等待到期：

| 边界 | 当前上限与用途 |
| --- | --- |
| 建立连接、握手、发送 | 客户端连接 5 秒；客户端握手/发送 3 秒；主机认证/发送 5 秒。认证后双方的正常读等待无固定超时 |
| 输入 ACK | 客户端对已发送请求等待最多 5 秒，失败后断开并进入清理 |
| 持有键或鼠标 | 仅有持有状态时，客户端每 1 秒保活；主机 5 秒未收到请求后释放。完全空闲没有周期保活 |
| 原生按钮取消 | `WM_CANCELMODE` 最多 100 ms，避免挂起的控件阻止清理 |
| APP 尺寸约束查询 | `WM_GETMINMAXINFO` 最多 250 ms，挂起或失败明确拒绝布局 |
| UIA 字体查询 | 连接与事务各配置 100 ms，运行在独立线程；不按时间定期刷新 |
| 实验生命周期 | `--seconds` 是一次性结束期限；客户端还在取队列时拒绝超过 2 秒的旧输入，不为此启动刷新计时器 |

脚本演练的 `--exercise-pause-ms`、自测期限及诊断采样预算属于显式实验路径，不在正常 GUI 输入/画面路径。同步 `SetWindowPos` 仍依赖 APP 和窗口系统完成调用；没有固定 sleep 不等于所有原生调用都保证立即返回。

最终测试 APP 默认也不启动采样计时器。EDIT/BUTTON 保留原生处理，通过子类过程在实际输入、焦点、选择和取消事件后记录状态，再由合并的 `WM_APP` 消息写入证据。只有显式指定 `--sample-button-state` 或 `--poll-state` 才启用原来的 20 ms 按钮采样或 500 ms 状态轮询；默认不报告持续按住时间。

## v8 虚拟机实测

这些测试使用同一个源 APP：PID 5624、主 HWND 1573606、EDIT HWND 525102。客机只有一块 Hyper-V 显示器，1024×768，初始 96 DPI；没有虚拟显示驱动。DPI 测试通过虚拟机的 Windows 显示设置实际切换 100%→125%→100%，没有向 APP 伪造消息，也没有改变宿主机显示配置。

| 场景 | 实际结果 |
| --- | --- |
| 600×360 @96 的视口 | 源客户区 600×360，实际 DPI 96 |
| 900×540 @144 的视口 | 源客户区仍为 600×360，实际 DPI 96，`dpi_mismatch=true` |
| 过小视口 | 受 APP 最小尺寸约束为 480×280，`constrained=true` |
| 相同尺寸的新视口请求 | 源几何代际增加；旧代际 Clear 被拒绝，文字仍在；当前代际 Clear 后实际文字消失 |
| 正常断开 | 恢复初始外框 `(120,90)-(880,610)` 和 744×481 客户区 |
| 真实 96→120→96 DPI | 原生消息与 `GetDpiForWindow` 一致；字体 EM 高度 19→24→19 像素，客户区随布局调整；客户端实际 DPI 元数据及新帧一致，最终恢复 100% |
| 连续调整客户端窗口 | 最后视口 1374×871 @192，源客户区 687×436 @96，最新请求代际 5，输入屏障解除，无输入拒绝 |
| 本机另行移动、调整尺寸后断开 | 保留本机外框 `(240,140)-(940,640)`、客户区 684×461，未覆盖本机选择 |
| 最大化窗口连接、适配、断开 | 恢复最大化，外框和客户区与连接前完全一致 |

主要证据在 `artifacts/app-demo-20261001-08/`：`viewport-probe-02/viewport-probe.json`、`geometry-after-probe.json`、`dpi-125-guest.json`、`client-dpi-125.json`、`client-dpi-100-restored.json`、`client-after-resize.json`、`local-user-resize.json`、`maximized-restoration.json` 和 `host-trace.jsonl`。像素验证只判断专用 EDIT 区域有无文字墨迹，不是 OCR，也不代表真实 IME 选词已在每个尺寸/DPI 下验证。

保留了两次未通过的实验记录：第一次被 Settings 窗口遮挡，host 正确拒绝点击；另一轮工具把 DPI 切换后移到 x=24 的插入光标误判为文字，实际 EDIT 为空。工具改为按该帧的真实 caret 矩形精确排除后，原图计数从 25 变为 0，随后最大化完整实验通过，见 `viewport-probe-maximized-02/viewport-probe.json`。

本轮只验证了一块显示器上的 96/120 DPI。跨不同 DPI 显示器自动选屏、144/192 的真实远端重绘、第三方 APP、菜单/弹窗及所有 IME 的布局兼容性仍需后续验证。

关闭默认诊断采样后已部署新的最终 fixture（PID 7360、HWND 983866），独立重跑完整尺寸/文字/Clear 验收通过，见 `viewport-probe-final/viewport-probe.json`。这次替换是测试程序升级，不属于上面同实例 DPI 实验。最终客户端在宿主机 192 DPI 下只发出一次初始视口 1600×1000，对应源 APP 800×500 @96；`viewport_ready=true`，未触发最小尺寸约束，见 `client-final-open.json`。最终共 287 项测试执行、格式和 Clippy 检查通过。

## DPI 的边界

2026-10-02 对正在使用的客户端做了原生窗口查询和单窗口截图：客户端 HWND 208344084 实际为 PMv2、192 DPI，APP 视口 1600×999；源 APP HWND 2294544 为 96 DPI、800×500，字体 EM 高度 19 物理像素，未收到 DPI 变化。客户端只执行一次 `min(1600/800, 999/500) = 1.998` 的图像缩放，最后的 `BitBlt` 为 1:1；IME 字体也仅按画面比例换算一次。当前画面中的粗糙字缘来自低密度源图放大，不能把客户端窗口已经支持高 DPI 当作源 APP 已经按高 DPI 绘制。测试 APP 的固定 19 DIP 字号也独立于 DPI，不能用缩小字号代替密度适配。证据为 `client-dpi-native-readback.json` 和 `client-dpi-capture-01/capture.png`，均在 `artifacts/app-demo-20261001-08/` 下。本次检查未更改任何显示器设置。

| APP 类型 | 在不同 DPI 的显示器上移动同一个实例 |
| --- | --- |
| Per-monitor aware / V2 | 系统通知 DPI 变化；APP 按自身实现重新布局和绘制 |
| System DPI aware | 通常以系统 DPI 绘制；换 DPI 后可能被系统位图缩放 |
| DPI unaware | 通常按 96 DPI 绘制，再由系统放大；增加传输分辨率不能补回细节 |

这些差异由 APP 的 DPI 支持决定。`GetDpiForWindow` 对 DPI unaware 窗口返回 96，对 system-aware 窗口返回系统 DPI，对 per-monitor-aware 窗口返回所在显示器 DPI。[GetDpiForWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getdpiforwindow)

`SetThreadDpiAwarenessContext` 改变调用线程的坐标/缩放语义，不是设置另一个进程窗口绘制密度的 API。真实 `WM_DPICHANGED` 对应窗口所在显示器或有效 DPI 的变化，APP 据此调整字体和布局；伪造消息会使系统查询、非客户区、子窗口与输入坐标不一致。[线程 DPI 上下文](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddpiawarenesscontext) · [WM_DPICHANGED](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)

## 虚拟显示器方向

微软的 Indirect Display Driver 模型允许驱动报告显示器、可用模式并接收桌面图像，适合探索无实体屏幕的承载区域。[IDD 概览](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/indirect-display-driver-model-overview)

分辨率、EDID 中的物理尺寸、Windows 用户设置的缩放比例不是同一参数；不能把支持虚拟显示器直接等同于可任意设置单 APP 的 DPI。`SetDisplayConfig` 支持显示拓扑和模式调整，影响会话显示配置；目标缩放比例的稳定配置方式还需单独验证。[SetDisplayConfig](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setdisplayconfig)

当前实现并不包含虚拟显示驱动；它也不能作为锁屏输入的解决证据，显示区域不会自动改变安全桌面的输入权限。下一阶段需补多显示器、真实 144/192 DPI 和第三方 APP 的兼容验证。

### 下一轮虚拟显示器验收

目标是在不更改现有显示器分辨率和缩放的前提下，为同一个 APP 提供可管理的位置、尺寸和绘制密度。以下为待验证要求，不代表已经实现：

1. **连接与 DPI**：先记录原显示器标识、窗口普通/最大化状态、位置、客户区和实际 DPI；建立专用显示器并验证实际模式和缩放后，再移入同一 APP。核对 `WM_DPICHANGED`、`GetDpiForWindow`、字体像素及采集像素，验证 96→192→96 的真实重绘。
2. **窗口范围**：按专用显示器工作区限制外框和客户区，并测试最大化、最小尺寸、APP 自行移动、系统移窗快捷键、菜单和文件对话框。以原生窗口与显示拓扑事件触发重新校验；几何变化期间沿用现有新帧/输入屏障，不增加周期轮询。事件后纠正存在时间窗口，尚不能保证任意第三方 APP 在每一瞬间都不越界。用户主动接回本机时应结束远程位置管理，避免反复抢回窗口。
3. **断连与故障**：正常断连先释放输入，再恢复 APP 及其受管理窗口，确认恢复后最后撤下专用显示器。另测客户端崩溃、主机进程崩溃、显示器被拔除、原显示器不存在和重连。异常恢复需要持久记录与独立恢复逻辑，现有正常断连恢复不能替代这些证据。
4. **本机干扰**：验证本机切换窗口、输入和鼠标移动对远程操作的影响。虚拟显示器仍在同一交互窗口站中，不能提供独立焦点或独立键鼠状态；如本机用户接管，需要明确暂停/移交机制。[交互窗口站](https://learn.microsoft.com/en-us/windows/win32/winstation/window-stations)

本轮首先在实验 VM 检验虚拟显示器和真实 DPI 配置。显示驱动路线、签名、显示器身份稳定性及 Windows 10/11 差异仍需选型；锁屏、安全桌面和 RDP 共存沿用独立验收，不能从虚拟显示器成功推导它们已经解决。

## v9 虚拟显示器实测（2026-10-02）

结论：在普通 Windows 11 Pro 的同一个控制台会话中，增加虚拟显示器、让同一 APP 进行原生高 DPI 重绘、继续捕获与输入、再恢复到原屏，核心路径可行。本轮没有实现产品级虚拟屏生命周期服务，也没有验证任意第三方 APP 或锁屏操作。

实验使用 [Virtual Display Driver 25.7.23 发布包](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/25.7.23) 中的 `VirtualDisplayDriver-x86.Driver.Only.zip`；名称虽然含 x86，其 INF 声明 NTamd64。包 SHA256 为 `e24210692b442b39af763536330ce78b423f19342b7a7792c26de3944e418b3a`，DLL/目录签名由本机验证有效，发布者为 SignPath Foundation。VM 初次安装拒绝尚未受信任的发布者；仅在 VM 的 TrustedPublisher 中临时导入该叶证书后安装成功，没有关闭 Secure Boot、签名检查或启用测试签名。实验结束卸载 `oem1.inf`，删除该证书及新增的驱动配置键。

Rust `examples/virtual_display_device.rs` 使用官方 [SwDeviceCreate](https://learn.microsoft.com/en-us/windows/win32/api/swdevice/nf-swdevice-swdevicecreate) API 创建设备，以持有句柄维持设备寿命；显式事件或一次性实验期限结束时调用 `SwDeviceClose`。`examples/virtual_display_mode.rs` 枚举实际显示模式，只对观察到的 Virtual Display Driver 适配器执行 `CDS_TEST` 和模式切换，并核验其他活动显示器的边界、工作区和 DPI。没有周期性维持窗口位置或刷新画面的计时器。

### 结果

整个 APP 实验保持 PID **2636**、主 HWND **2294544**，通过已有 Hyper-V Socket 连接，无 RDP。原屏所有采样均为 **1024×768、96 DPI**。证据根目录为 `artifacts/virtual-display-20261002/`。

| 验证 | 结果与证据 |
| --- | --- |
| 动态创建与大尺寸 | 创建软件设备成功，PnP 状态 OK。虚拟屏从 800×600 切到 3840×2160@60 Hz，工作区位于 `(1024,0)` 右侧；原屏不变。`guest/results/virtual-mode-4k.json` |
| 200% 原生绘制 | 4K 模式下 Windows 自动选择 192 DPI；APP 收到真实 96→192 DPI 消息，字体 EM 19→38 像素，客户端收到 1600×1000，`dpi_mismatch=false`。`client-native192-status.json`、`client-native192-capture/capture.png`、`guest/fixture-on-virtual-192.json` |
| 独立设置 150% | 通过 Windows 显示设置 UIA，先选择已核对的虚拟屏再设置 150%；虚拟屏144 DPI、原屏96 DPI。APP 字体 EM 为29像素，客户端收到1200×750。`guest/results/virtual-scale-150.json`、`guest/results/virtual-dpi-150.json`、`client-native144-status.json` |
| 原生输入与新帧 | Rust 端到端工具验证 96→192、尺寸约束、文字出现、旧代际 Clear 被拒绝且文字保留、当前代际 Clear 清空。普通和最大化两组通过。`viewport-native192-fixed/viewport-probe.json`、`viewport-native192-maximized/viewport-probe.json` |
| 普通窗口恢复 | 修复后外框 `(537,151)-(1353,690)`、800×500 客户区、96 DPI 与原始几何完全一致。`guest/results/after-disconnect-fixed.json` |
| 最大化恢复 | 回到原屏96 DPI、最大化外框 `(-8,-8)-(1032,728)`，与连接前一致。`guest/results/maximized-before.json`、`guest/results/maximized-after.json` |
| 动态移除与重建 | 显式关闭设备后只剩原屏。用相同软件设备实例 ID 重建时显示器名称从 DISPLAY2 变成 DISPLAY3，当前模式回到800×600/96 DPI；重新切回4K后150%再次生效。`guest/results/after-remove.json`、`guest/results/after-recreate.json`、`guest/results/recreated-mode-4k.json` |
| 最终还原 | 第二次移除后重新应用原窗口位置，核验同一PID/HWND、800×500、字体19像素、96 DPI、一个原屏均恢复；临时驱动及证书已清理。`guest/final-summary.json`、`guest/cleanup.json` |

### 本轮发现的问题

1. **跨 DPI 恢复需要先回原屏，再恢复准确矩形。** 原窗口部分越出主屏；直接 `SetWindowPlacement` 时仍受192 DPI最小尺寸影响，放大后的矩形反而更多落在虚拟屏上，导致继续停在192 DPI。`PlacementLease::restore` 已改为先在原显示器工作区内执行一次原生移动/尺寸调整，确认真实 DPI 已回到原值，再恢复原始 placement。没有伪造 DPI 消息或固定等待。无法返回原显示器或 APP 最小尺寸不适合时，仍明确报错。
2. **移除屏幕后必须再校验位置。** 即使断连恢复已成功，移除虚拟屏时 Windows 仍将原本部分越界的外框从 x=537 调整到 x=215。本轮手动编排了移除后的第二次恢复，最终精确还原；产品中还需要由显示拓扑事件驱动的恢复事务，并继续尊重本机用户接管。
3. **不能把 DISPLAY 编号当作稳定身份。** 软件设备实例 ID 相同不保证活动显示器名称和模式相同。缩放在恢复4K模式后重新生效，不能简单称为所有缩放设置丢失。重连必须重新解析显示目标、检查模式和实际DPI，再开放捕获与输入。
4. **发布包配置仍有版本差异。** 包内 INF DriverVer 为2024-12-24；本轮写入的 VDDPATH/XML 模式列表没有反映在枚举结果中，驱动仍提供默认的多分辨率/刷新率列表。本轮以 Windows 实际枚举和读回值为准，尚未确认这个发布包的配置路径及支持范围。

UIA 缩放脚本 `scripts/Set-LabVirtualDisplayScale.ps1` 只适用于本轮已核验的两屏布局，操作前要求虚拟屏被选中且显示4K分辨率；它不适合作为通用产品 DPI 接口。第三方 APP、弹窗归属、用户移窗后的边界管理、设备意外消失、进程崩溃后的恢复和锁屏/UAC仍需后续覆盖。本轮对主机二进制及三个实验工具的88项测试执行、Clippy和格式检查通过。

## v10 自动缩放与恢复事务（2026-10-02）

普通虚拟显示器路径已完成无 UI 操作的 DPI 切换，以及 Windows 在缩放和撤屏时重新安排窗口后的精确恢复。实验仍使用签名 Virtual Display Driver 25.7.23，在 Windows 11 Pro build 26300 的原 console 会话中创建 3840×2160 扩展屏；原 Hyper-V 屏幕保持 1024×768、96 DPI。

新增 Rust `virtual_display_scale` 使用 `QueryDisplayConfig` 取得当前 source LUID/source ID，再通过 **未公开的 DisplayConfig -3/-4 DPI 数据包**读取和修改指定虚拟屏的相对缩放。数据结构及比例语义参考 [DisplayConfig 项目的固定提交](https://github.com/MartinGC94/DisplayConfig/tree/7de36ba395a393c497be64581cc54bd320c9c2f0)。工具要求专用客机名、显式 `--allow-undocumented-lab-api`、唯一且符合描述/硬件 ID 的实验显示器，并按系统返回的范围校验比例。写入后同时读回比例和位于目标屏的隐藏 PMv2 窗口实际 DPI；其他屏幕的边界和 DPI 必须保持不变。这不是微软公开支持的产品 DPI 接口，当前只证明该客机版本可用；不能据此承诺普通 Windows 10/11 全版本兼容。

`virtual_display_transaction` 在改 DPI **之前**保存原窗口 placement，依次执行 100%→150%→200%→150%→200%，每步移入同一原生 APP、应用 800×500 DIP 视口、读回真实 DPI/像素，然后恢复。最后撤下软件显示器，等待显示拓扑消息并再次恢复、校验窗口。没有周期轮询或固定 sleep；撤屏等待保留 10 秒失败期限。

### 实测结果

证据根目录为 `artifacts/dual-path-20261002/dual-path-v10/`。第一轮 `transaction-01/result.json` 使用旧 fixture PID 2636、HWND 2294544，五步均通过。补测时旧 fixture 的两小时任务期限已到，因此另起新 fixture；下面这轮全过程固定为 **PID 7124、HWND 458834**，不能把两个实验批次说成同一实例。

| 步骤 | 原生客户区与实际 DPI |
| --- | --- |
| 100% | 800×500，96 DPI |
| 150% | 1200×750，144 DPI |
| 200% | 1600×1000，192 DPI |
| 再次 150% / 200% | 分别回到上述精确尺寸与 DPI，均无约束或 DPI 不匹配 |
| 每步恢复 | 800×500、96 DPI，外框回到 `(537,151)-(1353,690)` |
| 撤屏后恢复 | Windows 先把 x=537 移至 x=215；事务再恢复 x=537，最终外框、客户区、DPI 和普通窗口状态与原始值一致 |

最终证据为 `transaction-new-offscreen/result.json`、同目录 `scale-*.json`、`new-offscreen-original.json` 及 fixture 的 DPI 事件记录。每次原生 DPI 变化由 APP 接收并重建布局；本轮没有重跑网络输入或 WGC 像素验收，这部分沿用上节 v9 已独立验证的范围。

保留的失败揭示了两个具体问题：第一次 scale 工具把虚拟屏任务栏随 DPI 改变造成的工作区变化也视为失败，已改为要求原有屏幕边界/DPI 不变并记录工作区；第一次越界恢复实验发现 Windows 会在改缩放时、placement lease 创建前移动窗口，外层事务现已提前保存并恢复最初快照。另一次 `source window no longer exists` 是旧 fixture 到期退出，不是 DPI 恢复成功证据。首次改模式命令因输出目录权限报错，实际模式已改变，后续以独立读回为准。

### 产品边界与下一步

这轮是独占测试 fixture 的正常结束事务。尚未接入正式 host 的显示器创建/撤销生命周期，也未处理本机用户在事务中主动接管、第三方 APP 延迟重排、弹窗、崩溃和断电恢复。`PlacementLease::move_to_monitor` 会重新验证目标显示器并保留恢复基线，但跨 DPI 的中间布局仍可能短暂越界；最终尺寸正确不能证明窗口每一瞬间都在虚拟屏内。正式整合时需要沿用几何代际和新帧输入屏障。

普通虚拟屏共享 console 的焦点、键鼠和安全桌面。它适合先解决原生 DPI、可管理的窗口承载区域与本机恢复；锁屏输入仍需独立会话方案。另一条 [远程会话 provider 路径](windows-prestudy.md#v11-远程会话接管与最小客户端2026-10-02) 在后续 v11 已验证原会话接管、remote IDD 出图、单 APP 交互和本机恢复；其演示暂固定 1280×720、96 DPI，尚未接入这里的动态 DPI 请求。

## v12 客户端同步远程会话 DPI（2026-10-02）

已把客户端视口中的 `client_dpi` 接入自建 remote IDD。客户端默认读取所在显示器的真实 DPI，创建 800×500 DIP 内容区，并在原生 `WM_DPICHANGED` / 尺寸消息到达时发送最新视口。客机 host 显式启用 `--sync-remote-display`，通过当前 Session 对应的设备接口发送缩放请求；驱动调用公开的 `IddCxAdapterDisplayConfigUpdate`，设置 `MonitorScaleFactor`。此路径不使用普通虚拟屏实验中的未公开 DPI 数据包，也不修改宿主机或客机原 console 显示器的缩放配置。

驱动现在提供固定 3840×2160 的远程会话表面。控制请求走 `EvtIddCxDeviceIoControl`，设备 DACL 限定实验账号和系统管理员；以 UMDF Identification 读取请求 token 的 Session ID，并要求与设备实例所属会话相同。API 返回成功只证明配置请求被接收，最终还要核对 APP 的实际 DPI、采集尺寸和画面代际。GUI 路径没有增加帧时钟、轮询或 resize 防抖。

[IddCx 显示配置 API](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/nf-iddcx-iddcxadapterdisplayconfigupdate) · [MonitorScaleFactor](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_displayconfigpath) · [IddCx 控制回调](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-idd_cx_client_config)

本次保持原生 APP **PID 8620 / HWND 1508152 / Session 2**。自动探针在同一连接中切换 DPI，每步等待真实新画面，并逐帧检查实际 DPI 与请求一致。证据根目录：`artifacts/session-demo-v11/connection-v10-demo-20261002-023814-fc3f0a75201e/`。

| 验证项 | 实际结果 |
| --- | --- |
| 100% / 150% | 600×360 DIP 分别得到 600×360 @96、900×540 @144 的原生像素 |
| 200%→100%→200% | 800×500 DIP 分别得到 1600×1000 @192、800×500 @96、1600×1000 @192 |
| 原生字体 | APP 的 DPI 消息与字体重建记录一致，EM 为 19 / 29 / 38 像素 |
| 输入与画面 | 150% 下输入 `Viewport`，新画面出现文字；过期几何代际的 Clear 被拒绝，重新采集仍有文字；当前代际 Clear 后文字消失 |
| 断开恢复 | runner 在接管前保存窗口，返回 console 后恢复；前后都是 96 DPI、744×481 客户区、外框 `(120,90)-(880,610)`，同 PID/HWND，核验通过 |

完整请求、ACK 和 PNG 在 [viewport-probe.json](../artifacts/session-demo-v11/connection-v10-demo-20261002-023814-fc3f0a75201e/client/viewport-probe.json)；精确恢复结果在 [restoration.json](../artifacts/session-demo-v11/connection-v10-demo-20261002-023814-fc3f0a75201e/restoration.json)；驱动缩放结果与 fixture 原生 DPI/字体记录在 [guest-dpi-evidence.json](../artifacts/session-demo-v11/connection-v10-demo-20261002-023814-fc3f0a75201e/guest-dpi-evidence.json)。最终 GUI 默认跟随宿主机 192 DPI，收到 1600×1000、`dpi_mismatch=false`，见 `connection-v10-demo-20261002-023908-5d7e6abf1a02/client/`。

同步 DPI 后修正了一个已有的 IME 字体换算问题：标准 Win32 EDIT 的 UIA 代理使用屏幕 DC 的 `LOGPIXELSY` 将已放大的原生字体换算为整数 point；再次乘目标窗口 DPI 会重复放大。现在只对 Win32 EDIT 使用相同屏幕 DC 的 DPI 换回像素，其他 UIA 提供器保持 point 语义。实测回传 EM 为约 18.67 / 29.33 / 38.67 像素，残余差异来自 UIA 整数 point 舍入；候选栏继续使用本机输入法。依据为微软公开的 [WindowsEditBoxRange.GetFontSize 源码](https://github.com/dotnet/wpf/blob/main/src/Microsoft.DotNet.Wpf/src/UIAutomation/UIAutomationClientSideProviders/MS/Internal/AutomationProxies/WindowsEditBoxRange.cs)。

恢复的责任放在会话 runner：APP host 断开时先释放输入；当 remote IDD 仍接管时，原 console 的显示器/DPI 不属于当前拓扑，因此延后窗口恢复，等会话接回原 console 再重放并核验接管前快照。实验 runner 也改为隐藏启动，避免其控制台窗口遮住 APP。原有普通 console 路径仍使用 placement lease 的条件恢复。

保留了未通过的实验：升级驱动后旧非活动设备仍指向待重装状态，首次会话失败；清除本实验的非活动设备后重新枚举成功。普通 WDF 队列未收到 IddCx 控制请求，改为专用回调。直接查询用户进程 Session 被权限边界拒绝，改为请求 token 身份识别。第一次完整探针在拒绝旧坐标后等待不会必然产生的新帧而超时，现显式请求新捕获代际验证文字仍在。上述失败均没有作为成功证据。

最终驱动版本 0.12.0.4，DLL SHA-256 `8A9FD518CE23A48FD207399543FD95BC8BAED921137189EC6EE43B16EFA41D51`；host SHA-256 `A9654C99C353C64BB843EF99412EE1C80E698E2C240E090AEB250B9828774E67`。82 项测试执行、Clippy、驱动 `/W4 /WX` 编译、签名/目录检查与 PowerShell 原生声明编译通过。

范围仍限当前 Windows 11 Pro build 26300 VM 和 PMv2 fixture。驱动允许 100%–500% 请求，但此次只验证 100%/150%/200%；窗口仍受协议单边 2048 像素上限约束。没有实测客户端跨不同 DPI 物理显示器的移动、第三方 APP、最大化状态的本轮会话恢复、崩溃恢复或会话 UAC。原锁态恢复与 RDP 交替使用仍沿用 v11 的未完成项。

实验结束已撤下三个软件设备实例、卸载 `oem1.inf`、删除本次临时加入的 TrustedPublisher 证书，保留原屏及 console 会话，见 `cleanup.json`。宿主机客户端重新连接新 fixture，800×500 @96、`viewport_ready=true`、`dpi_mismatch=false`，见证据根目录上一层 `client-restored.json`。主机、缩放工具和恢复事务的 75 项测试执行及对应 Clippy 通过；其中公共窗口模块测试会被多个目标重复执行，不代表 75 个独立用例。
