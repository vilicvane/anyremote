# 单 APP 的位置、尺寸与 DPI

窗口尺寸和位置可以在连接期间调整，并在断开时恢复。任意第三方 APP 的实际绘制 DPI，不能通过修改采集端线程的 DPI awareness 来指定。较通用的方向是让同一原生窗口位于具有目标 DPI 的显示器上，再由 APP 响应 DPI 变化；虚拟显示器可作为这个承载区域，但仍需验证其显示配置、驱动部署及 APP 兼容性。

## 已确认的越界点击原因

2026-10-01 的 VM 实测：桌面为 1024×768，工作区为 1024×720，源窗口外框为 `(522,129)-(1282,649)`，客户区为 `(530,160)-(1274,641)`。WGC 仍返回完整 744×481 客户区；Clear 对应的系统鼠标坐标超出桌面，主机日志返回 `click outside virtual screen`。

只将外框左边缘移到 264，保留 PID 4608、HWND 459568、744×481 客户区及 96 DPI，Clear 即能通过原有 SendInput 路径触发。证据：`artifacts/app-demo-20261001-07/geometry-fit.json`、`after-fit-click.json`，以及 v6 的真实拒绝日志。这证明捕获范围与系统鼠标可达范围不同。[MOUSEINPUT 坐标定义](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput)

`src/window_placement.rs` 为显式点击提供最小平移，并保存恢复信息。点击落在真实显示器内时保持当前位置；检查实际显示器而不仅是整个桌面的包围矩形，因此不会把多显示器之间的空洞当作有效区域。窗口太大时返回明确错误，不在一次点击中悄悄缩小画面。跨显示器导致 DPI 或客户区尺寸变化时拒绝旧坐标，等待新图。

恢复仅适用于仍由我们管理的位置。如果用户在主机上重新移动或最小化窗口，断开不覆盖其新状态。v7 已在同一实例验证：对原来屏外的 Clear 执行点击时自动平移、点击计数增加，断开后外框恢复为 `(522,129)-(1282,649)`；见 `offscreen-click-v7.json` 与 `geometry-restored-then-fit.json`。当前仅在明确点击时移窗，移回前的屏外悬停仍无法注入；因此仍可能产生被拒绝的 Move 回执。完整悬停和不移动本地窗口的体验需要后续显示区域方案。

## 连接时适配尺寸

客户端应报告可用视口的物理像素尺寸和 DPI。主机先保存原始 `WINDOWPLACEMENT`、显示器、客户区尺寸、DPI 和进程身份；然后按目标 APP 的最小/最大尺寸约束调整客户区。窗口外框应按该窗口 DPI 计算，不能把客户端像素直接当作远端外框尺寸。[SetWindowPos](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)

观察 `WM_SIZE`/窗口位置事件与 WGC 尺寸变化后，发布新的画面几何版本。输入必须关联该版本；调整中的旧坐标不能继续注入。断开先释放本连接持有的输入，再有条件恢复位置和尺寸。若主机显示拓扑已变，恢复到仍然存在的可用区域；若用户已自行调整，保留用户选择。

整个过程可由连接、视口变化、窗口事件、显示配置事件和断开事件驱动，不需要周期轮询或固定防抖等待。连续调整可以合并尚未处理的最新目标尺寸，而不是积压每个中间值。

## DPI 的边界

| APP 类型 | 在不同 DPI 的显示器上移动同一个实例 |
| --- | --- |
| Per-monitor aware / V2 | 系统通知 DPI 变化；APP 按自身实现重新布局和绘制，最有希望保持清晰 |
| System DPI aware | 通常以登录时系统 DPI 绘制；换 DPI 后可能被系统位图缩放 |
| DPI unaware | 通常按 96 DPI 绘制，再由系统放大；增加传输分辨率不能补回细节 |

这些差异由 APP 的 DPI 支持决定。[Windows DPI 模式说明](https://learn.microsoft.com/en-us/windows/win32/hidpi/high-dpi-desktop-application-development-on-windows)

`SetThreadDpiAwarenessContext` 只改变调用线程的坐标/缩放语义；它不是设置另一个进程窗口绘制密度的 API。向 APP 伪造 `WM_DPICHANGED` 也不能作为通用设置方案：消息应对应系统实际的窗口 DPI，否则系统查询、非客户区、子窗口和输入坐标可能不一致。[线程 DPI 上下文](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddpiawarenesscontext)、[WM_DPICHANGED](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)

## 虚拟显示器方向

微软的 Indirect Display Driver 模型允许驱动报告显示器、可用模式并接收桌面图像，适合探索无实体屏幕的承载区域。[IDD 概览](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/indirect-display-driver-model-overview)

它有望同时解决可操作的桌面范围、窗口目标分辨率及无显示器运行。但分辨率、EDID 中的物理尺寸、Windows 用户设置的缩放比例不是同一参数；不能把“支持虚拟显示器”直接等同于“可任意设置单 APP 的 DPI”。`SetDisplayConfig` 公开支持显示拓扑和模式调整，影响的是会话显示配置；目标缩放比例的稳定配置方式还需单独验证。[SetDisplayConfig](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setdisplayconfig)

后续应在 VM 里验证：同一实例跨 96/144/192 DPI、连接/断开与异常退出恢复、原生弹窗/菜单/IME 锚点、窗口最小尺寸、多显示器和本机重新接手。这里不把虚拟显示器当作锁屏输入的解决证据；它不会自动改变安全桌面的输入权限。
