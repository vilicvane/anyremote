# 任务栏预览面板的画面转发

2026-10-11，在专用 Windows 11 VM 中验证：把远端原生任务栏预览面板捕获为像素，经 QUIC 传到 Host，再把点击传回远端 Shell。已拿到红、绿、蓝三个原生标签预览，并通过同一链路选择绿色标签、关闭蓝色标签。源程序日志确认执行了对应动作。

实现位于独立、MIT、`publish=false` 的 [shell-preview 实验](../experiments/shell-preview/README.md)。它复用正式仓库的 `anyremote-capture`，尚未接入完整产品客户端。本轮“画面转发”使用逐帧 LZ4 无损压缩，没有接入 H.264 等视频编码器。

客户端默认最小化启动，通过本机任务栏图标的悬停打开预览。当前新增实现把这个入口与一个明确绑定的远端 APP HWND/PID 接通：还原本地窗口可查看并点击实际 APP，任务栏浮层仍显示该 APP 的远端原生预览；同时加入原生 DPI 和双向焦点同步。**真实 VM 网络探针已通过 100%→200%→150%→200%、实际焦点切换与恢复，主窗口／任务栏浮层的组合人工验收仍待完成。** 下文分别保留此前独立窗口、记录图像浮层、真实 Shell 动作和本轮 APP 探针的证据。

## 实际捕获的是哪个窗口

预览面板由远端 Explorer 绘制。源助手先用 UIA AutomationId `Appid: AnyRemote.Lab.Tabs.Source` 找到真实任务栏按钮，再把远端指针移到按钮上，让 Shell 打开面板。助手常驻该用户会话；打开面板和后续输入直接走 QUIC，不再逐次启动交互诊断进程。

本机实测找到的面板载体是 `XamlExplorerHostIslandWindow`，进程为 Explorer。这个 HWND 的矩形是整个 1920×1080 显示区域，直接按 HWND 外框裁切会得到过大的空白。普通 `EnumWindows` 也不能作为唯一发现方式；实现结合打开期间的 WinEvent SHOW 与窗口身份检查识别该 XAML island。

WGC 对这个 HWND 返回带 alpha 的像素，其中真正面板约为 650×158。源码扫描非零 alpha 的范围，要求它不是整幅不透明图像，且位于选定任务栏按钮附近，然后只发布这个范围。圆角、阴影、标题和三幅缩略图都来自 Shell；上一轮客户端把预乘 alpha 合成到独立窗口背景，新增客户端则通过自己的非激活 layered popup 保留与本机桌面的透明合成。两者都没有按标签结构重画面板。

默认采用窗口 WGC。即使指定 `-Monitor`，XAML island 仍使用窗口捕获：监视器最终合成图已经失去用来定位这个透明载体的 alpha。`-Monitor` 仅为非 island 面板保留监视器裁切分支，本轮没有把该分支列为已验证能力。

## 已有实测证据

证据根目录为本机 `artifacts/shell-preview-20261011/`，以下路径均相对此目录。图像通过 `probe` 的 QUIC 接收端保存；动作结论同时核对源 fixture 的日志，不以“发送成功”代替实际执行。

| 项目 | 实际结果 | 证据 |
| --- | --- | --- |
| 原生三标签面板 | 接收到红、绿、蓝三项，标题与棋盘图像完整可见；650×158，`window-alpha-crop`，类名 `XamlExplorerHostIslandWindow` | `71f98c9a4f4449e08510a655c25c886a/window-probe/preview.bmp`、`frame.json` |
| 上一轮 Host 独立测试窗口 | 原生 Win32 客户端实际接收并显示三标签，保留圆角并正确合成 alpha；已检查窗口渲染截图。这不是新增任务栏悬停浮层的截图 | `72258dc3f6444581a4e9ddc89919f05e/host-client.png`、`host-window.json` |
| 选择绿色标签 | 远端 Shell 触发 `source_activate`，`index=1`、`tab=262844`；接收端随后报告预览生命周期结束 | 同轮 `select-green/evidence.txt`、`click.json` |
| 关闭蓝色标签 | 远端 Shell 触发 `source_close`，`tab=3736636`、`remaining=2` | 同轮 `close-blue/evidence.txt` |
| 源实例与标签对应关系 | 历史 fixture PID 10600，三个标签 HWND 为 262854、262844、3736636 | 同轮 `select-green/evidence.txt` 的注册及发布日志 |
| 后续选择、关闭 | 选择红色标签记录 `source_activate index=0`、sequence 12；关闭绿色标签记录 `source_close remaining=1`、sequence 13 | `f35b7d8d827d44bca7ab05ab6ce724be/action-evidence.txt` |

`fixture.json` 是验收入口，会随 fixture 重建更新。本轮重建时记录过三标签实例 PID 4244，不能用这个入口证明历史 PID 10600 的状态，也不能把旧 PID 当成当前存活保证；上表历史动作使用各轮保存的日志核对。

源日志中的 `island_alpha` 与 `island_alpha_bound` 还记录了 Shell 展开动画时范围发生变化。稳定帧的矩形例如 `[989,862,1639,1020]`；矩形和 generation 会随本次显示更新，不能把某张截图的位置当成以后固定的输入坐标。

追加验证覆盖了以下生命周期场景。测试直接通过 QUIC 操作真实 Shell，源 fixture 独立日志用于排除意外激活或关闭。

| 场景 | 实际结果 | 证据 |
| --- | --- | --- |
| 快速关闭并重新打开面板 | 同一个 Shell island 再次显示时分配新 generation，继续收到像素 | `1c4f3779793d4538b90765020495f4ef/safety-evidence.txt` |
| 旧 generation 输入 | 三条旧输入均以 `stale preview generation` 拒绝 | 同上 |
| 关闭按钮按下后拖出释放 | `(416,20)` 按下，`(-20,-20)` 释放；fixture 没有新增关闭 | 同上 |
| 按住关闭按钮时断连 | `(416,20)` 按下后连接断开，源记录 `cancel pressed=false`；fixture 没有新增动作 | 同上 |
| 点击透明像素 | `(0,0)` 不能开始手势，后续无所属按键的释放也被拒绝；fixture 没有新增动作 | 同上 |
| 取消后面板消失 | VM 桌面截图中预览面板已消失，源 APP 保留两项 | 同轮 `after-blur.png` |
| 按住关闭按钮时停止源助手 | `(200,20)` 按下后发送命名停止事件；依次记录 `cancel pressed=false`、`shutdown_complete pressed=false` 并退出；fixture 没有新增关闭 | `9d199a629bfb455f8113e99d925541e9/shutdown-evidence.txt` |

这里的取消与重开是协议侧实测。新增悬停浮层通过鼠标区域和实际前台窗口变化判断收起；下文单列 VM UI 验证，不能与协议 `Blur` 的证据混为一项。

## 新增本机任务栏悬停入口

公开 DWM 接口提供缩略图位图和 Peek 定制，没有提供在 Explorer 原生预览面板中嵌入任意交互视频控件的接口。`DwmSetIconicThumbnail` 接收窗口或标签的静态位图；`DWMWA_DISALLOW_PEEK` 禁止的是悬停缩略图时的全尺寸 Peek，并不能用来禁止任务栏预览面板。参见微软的 [DwmSetIconicThumbnail](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticonicthumbnail) 和 [DWMWINDOWATTRIBUTE](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute) 文档。

本轮新增方案使用应用自有的透明浮层。客户端先用 UIA 验证属于自身 AppID 的任务栏按钮，只在该按钮范围内覆盖一个 `alpha=1/255` 的输入窗口，用来捕获悬停并避免 Explorer 默认预览与远端面板竞争。其他 APP 的按钮不覆盖，也不注入或修改 Explorer。视频浮层显示远端的原始预乘 BGRA，按本机 DPI 等比缩放，放在按钮上方并限制于显示器工作区。

曾尝试在按钮按下时隐藏覆盖窗口，再用 `SendInput` 原位重发按下事件给 Explorer。两轮严格 VM 检查都发现首次点击未还原窗口，即使注入返回成功，或先发送零位移 MOVE 再 DOWN，仍不能建立正确行为。因此已取消这条点击接力方案，不再宣称保留 Explorer 全部原生交互。

现在覆盖窗口接收完整的左键手势，直接控制自己的客户端主窗：最小化时还原、后台时前置、已在前台时最小化；移出按钮或超过系统拖动阈值则取消这次点击。右键提供客户端主窗自己的标准系统菜单。VM 已验证首次点击还原并取得前台、再次点击最小化，以及右键菜单出现和收起。它不支持 Explorer Jump List、Shift／中键新建实例、任务栏拖动排序，也不再向 Explorer 重发按钮事件。远端视频浮层仍显示真实原生面板像素，这项本地按钮策略不会把远端标题、缩略图或关闭按钮改成结构化重绘。

客户端默认最小化，未绑定 APP 时标题是 **AnyRemote - Taskbar Video Preview**；绑定后更新为 **AnyRemote — 源窗口标题**。从按钮移入浮层时，中间的连接区域保持展开；移出按钮、浮层和连接区域，外部点击，或者实际前台窗口变化时，客户端收起面板并发送取消。未绑定 APP 的主窗口保留只读诊断画面；绑定后主窗口展示实际 APP 并转发鼠标移动和左键。原来的 **Open preview** 按钮已移除。目前限定主显示器的底部任务栏，未验证副任务栏、竖向任务栏及自动隐藏。

此前悬停版本的 8 项单元测试和全部 targets 的严格 Clippy 检查通过；这是旧版本的检查数，不是本轮 APP/DPI/焦点组合的验收结果。新增 [`examples/hover_fixture.rs`](../experiments/shell-preview/examples/hover_fixture.rs) 只允许在 `ANYREMOTE-LAB` 中运行：读取已经保存的面板 BMP，在客户端请求打开时发布这张图像，记录命令。它不建立源端连接，也不对真实源窗口执行动作，目的是隔离“源端与客户端在同一桌面，源移动鼠标反过来打断本机悬停”的反馈。该 fixture 只能证明本机悬停、收起和按钮处理，不能证明新一轮真实采集、QUIC 或远端标签激活／关闭。

完整 UI 验收记录为 `artifacts/shell-preview-20261011/hover-acceptance-latest.json`，对应 VM 目录 `C:\AnyRemoteLab\shell-hover-20261011\acceptance-903dae21597441aca82c7576acdee5f3`，结果 `passed=true`。下表都是该记录图像 fixture 的客户端 UI 结果，不是新增真实源 APP 动作证据。

| 场景 | 结果与断言 | case |
| --- | --- | --- |
| 仅覆盖自己按钮 | shield 矩形与独立 UIA 查询到的自身 AppID 按钮完全相等 | `01-anchor` |
| 悬停打开 | 显示 650×158 浮层，矩形 `(1034,866)–(1684,1024)`；浮层不取得前台，主窗仍最小化 | `02-hover-open` |
| 浮层点击 | 记录对应 generation 的按下、释放 | `03-popup-click` |
| 按住后移出释放 | 保留负坐标释放 `(-1004,-837)`，随后 `Blur`；浮层隐藏 | `03b-release-outside`、`04-leave` |
| 按钮第一次点击 | 主窗 `iconic=false` 且 `foreground=true` | `05-owner-click-first` |
| 按钮第二次点击 | 主窗再次最小化 | `06-owner-click-second` |
| 再次悬停 | 新 `Open` 后浮层重新显示 | `07-reenter` |
| 连续 20 次点击 | 注入循环中不插等待；收到严格交替的 40 个按下／释放边沿 | `08-rapid-clicks` |
| 自有右键系统菜单 | 同进程 `#32768` 菜单显示，随后取消并确认消失 | `09-system-menu` |

清理结果 `closed=true`、`left_released=true`。已检查的 `artifacts/shell-preview-20261011/hover-ui.png` 显示浮层位于本客户端任务栏按钮上方，透明圆角正常。可复跑脚本为 [`Test-HoverFixture.ps1`](../experiments/shell-preview/Test-HoverFixture.ps1)，要求先部署 fixture 和 BMP，再在 `ANYREMOTE-LAB` 的普通交互会话 1 内执行。脚本只操作 VM 鼠标并在结束时恢复位置，没有使用 Host 输入；其中有界等待用于验收观察，客户端运行路径没有对应的轮询定时器。

新版真实客户端随后已在 Host 启动并完成 QUIC 建连。只读检查确认主窗口最小化、任务栏覆盖窗口可见，DPI 为 192，按钮区域为 `[2610,2064,2698,2160]`；记录在 `artifacts/shell-preview-20261011/host-hover-ready.json`。此检查没有移动 Host 鼠标，也不代表用户已完成实际悬停和远端点击验收。

## 传输和输入语义

### 本轮新增的 APP、DPI 与焦点连接

`-TargetWindow` 和 `-TargetPid` 一起指定真实 APP 主窗口；`-AppId` 指定它在远端任务栏中的组。源端保留进程句柄并核对 HWND/PID/线程身份，分别捕获这个 APP 与 Explorer 预览。注册给任务栏的虚拟标签不会被当成独立可采集窗口。客户端的主窗口和悬停浮层因此操作同一源实例，不会在点击缩略图时另起 APP。目前主窗口只转发鼠标移动和左键，尚无键盘、输入法或滚轮接入。

客户端发送本地 APP 承载窗口的真实 DPI。`-RemoteDisplay` 将其转换为缩放比例，只通过当前 VM 会话的 remote IDD 控制接口修改私有显示路径 0，让 APP 与 Explorer 都获得系统 DPI 变化。96、144、192 DPI 分别对应 100%、150%、200%；不是把旧位图放大，也不修改 Host 或 VM 控制台显示设置。三标签 fixture 使用 PMv2，按 `WM_DPICHANGED` 调整窗口、控件和字体。状态栏分别显示 Local / APP / Shell DPI；只有观察到实际 DPI 与匹配尺寸的新帧，才能证明调整完成，IOCTL 返回成功本身不够。

APP 获得匹配 DPI 的图像时，客户端按源像素大小调整正常窗口大小并限制在本机工作区。它同时记录 DPI 与已适配的帧尺寸：`GetDpiForWindow` 可能先于 APP 处理 `WM_DPICHANGED` 返回新值，最终尺寸到达后仍需再次适配，不能把中间尺寸当作完成。源尺寸稳定后保留用户调整。任务栏浮层按本地任务栏 DPI 与源 Shell DPI 的比例定位。若 APP 承载窗口和主任务栏位于不同 DPI 的显示器，当前单个远端显示路径优先跟随 APP 承载窗口，浮层仍可能缩放；这种混合 DPI 组合不属于本轮验收。

焦点使用 `WindowFocus { active, request }` 和源端 `focus_ack`、`focus_revision` 同步。本地失焦先取消所属手势，再请求源 APP 真正失焦；源端通过自己位于屏幕外的可激活辅助窗口承接前台，而不是伪造 `WM_KILLFOCUS`。源端状态变化可请求本地承载窗口前置或回到先前的外部窗口。递增请求号阻止旧状态覆盖新本地意图，ACK 与独立远端变化分开处理，避免本地请求的回声再次抢焦点；重连从收到的 ACK 后继续编号。Win32 前台转换可能异步完成，源端观察实际结果后再确认。Windows 拒绝请求时会报告失败，不能将请求提交当成焦点已切换。Host 外部窗口的前台切换仍受系统策略约束，已观察到拒绝时的错误提示；远端的 UIAccess 不赋予本地客户端无条件抢占 Host 前台的权限。

`-UiAccess` 仅为本实验在 VM 内启动具有 UIAccess 的源助手，支持后台源进程的真实前台切换。当前 guest 管理命令运行在会话 0 的提权 AnyRemoteLab 用户下；启动器先创建临时 SYSTEM 计划任务，再通过 WTS 获取并复制普通交互用户的 token，在副本上启用 UIAccess。启动前核对会话、SID、完整性级别和文件哈希，源助手仍是普通用户进程。这个临时 token 启动器只允许 `ANYREMOTE-LAB`，不是正式部署方案。产品若采用 UIAccess，应使用受信代码签名、`uiAccess="true"` 清单及受保护的安装目录，并核对微软限定的适用范围；签名本身不代表完整部署要求已满足。参见微软 [UIAccess 要求](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)。本轮不修改证书库、UAC 策略或账户权限。

断连和源端停止会撤销手势、释放辅助前台窗口，并请求恢复源端启动时的私有显示 DPI。重连在发送初始状态前，等待上一连接的恢复完成并发布最终快照；事件通知直接唤醒等待，没有轮询或固定延迟。握手期限限制失败等待，源停止会唤醒并拒绝连接；恢复未完成时也不接受控制命令。`Session.ps1 -Stop` 再把整个实验会话送回控制台，关闭专用 anchor，并恢复原 `fixture.json` 的精确字节。这两层清理不能互相代替。

`window_probe` 已在真实 VM 中通过以下步骤。证据目录是 `artifacts/shell-preview-20261011/window-probe-714b11181cfb4597a4252767f5813677/`；`result.json` 为 `passed=true`、`restoration_errors=[]`、`test_error=null`。全部步骤保持同一个 APP PID 5152、HWND 524638。

| 步骤 | 观察结果 | 证据文件 |
| --- | --- | --- |
| 初始 100% 与重复请求 | APP/Shell 都是 96 DPI，完整帧 566×313 | `00-initial.json`、`01-dpi-96.json` |
| 切到 200% | APP/Shell 都是 192 DPI，完整帧 1138×629 | `02-dpi-192.json` 及同名 BMP |
| 切到 150% | APP/Shell 都是 144 DPI，完整帧 852×471 | `03-dpi-144.json` 及同名 BMP |
| 再切到 200% | APP/Shell 都是 192 DPI，重新收到完整帧 1138×629 | `04-dpi-192.json` 及同名 BMP |
| 失焦／激活／再失焦 | `active=false/true/false`，实际 foreground 在辅助窗口 1049654 与 APP 524638 间切换；请求 ACK 为 1/2/3 | `05-focus-inactive.json` 至 `07-focus-inactive.json` |
| 恢复 | APP/Shell 返回 96 DPI、566×313，原 APP 重新取得前台，ACK 为 4 | `08-restore-dpi.json`、`09-restore-focus.json` |

本轮源部署记录 `2787bdfd54dc48e39e4d684cdcab0a09/run.json` 确认源助手 PID 9268、会话 1，实际 token 为 `ui_access=true`、`elevated=false`。同目录 `geometry.jsonl` 中四次原生焦点调用均 `accepted=true`，随后实际前台确认均 `confirmed=true`；这不是仅以协议 ACK 推断焦点。

静态 APP 的 DPI 增长暴露了 WGC 问题：首帧的内容尺寸超过旧纹理，丢弃它并 `Recreate` 后可能一直没有完整新帧。仅关闭 session 并复用旧 pool 也返回了 `E_UNEXPECTED`。现在仅在这个不完整增长路径上完整更换 pool 和 session、重绑到帧事件，并保留捕获选项、item 及 GPU 设备。本轮诊断记录了两次成功更换 pool，静态 APP 随后交付完整帧；没有新增刷新定时器。公共采集库中的临时诊断已移除，实验本身的几何日志仍保留。

移除诊断后的源部署 `8fbbf413eb044712b0881dcf08008b55` 已完整复跑通过，结果位于 `window-probe-b374f87dd4464d6b94c8af1b0b049433/result.json`，入口 `window-probe-final.json` 记录 `exit=0`。以下追加检查也已完成；它们分别证明真实源动作、采集资源所有权和客户端焦点顺序，不能合并成未经人工验收的 Host 使用结论。

| 检查 | 结果 | 证据 |
| --- | --- | --- |
| 真实 APP 鼠标点击 | 在 APP 像素坐标 `(93,260)` 发送按下／释放；源 fixture 独立记录 `oracle_reorder`，PID 5152、sequence 63 | `app-click-ab62838343104bd09fe5f961d01d2a87/10-app-click-input.json`、`app-click-source.jsonl` |
| 点击后的真实任务栏预览 | 仍能捕获 `XamlExplorerHostIslandWindow` 的 650×160 原生面板，模式 `window-alpha-crop` | `8fbbf413eb044712b0881dcf08008b55/preview-after-app-click/frame.json`、`preview-final.json` |
| 捕获帧资源生命周期 | 实际 VM 集成测试通过，覆盖持有帧跨越 resize、关闭源与释放 capture 后的完整像素 | `capture-ownership-test.txt`，`frame_outlives_capture_and_preserves_complete_pixels` |
| 本地真实窗口＋模拟源焦点状态 | 本地得失焦、远端得失焦、合并 ACK／独立变化及无回声检查通过；测试窗口已关闭 | `window-focus-ui-latest.json`，guest `acceptance-94e9b0f400a64887a396802875a4ddeb` |

点击探针自身只判断协议及图像交付，保留 `source_action_verified=false`；上表的 APP 动作结论来自单独的源日志，不能只引用 probe 的 `passed=true`。最终 workspace 检查、shell-preview 的 20 项测试、三标签 fixture 的 1 项测试、所有 targets 的严格 Clippy 及 capture crate 打包验证均通过；旧悬停版本的 8 项测试仍仅作为历史记录保留。Host 用户的组合验收仍待完成。

最终交付的源部署 `08c2459758cf4ad2a86133352f4203a3` 再次通过完整 DPI／焦点探针：`window-probe-delivery.json` 记录 `exit=0`，`window-probe-f75db40eb52a432782629677b47a4ca2/result.json` 为 `passed=true` 且无恢复错误。`host-window-ready.json` 的 PMv2 观察确认 Host 客户端 PID 9928 已还原并可见，标题 **AnyRemote — AnyRemote VM Tab Source**，192 DPI、物理客户区 1154×709。`host-connected-source.jsonl` 同时确认原 APP PID 5152 为 192 DPI、画面 1138×629，已处理失焦请求 ACK 5。这是本轮交付时的就绪快照，用户的任务栏浮层与 APP 组合人工验收仍待完成。

`Test-WindowFocus.ps1` 用模拟源状态单独检查本地焦点顺序；其证据范围与上述真实 VM 网络探针不同。会话恢复的独立证据保存在 `session-ffe9949a167340c6a8d2c8c5c2ecb498/session.json`：`state=stopped`、provider DLL 与 APP 位置恢复通过、`cleanup_errors=[]`，专用 anchor 已关闭，原共享 fixture 记录恢复成功。备份基线 SHA-256 为 `5BAF315EA43F6A7F3F8D19F0FA8BB5F509214A818EF46966E0AEBA935F2F4AA9`；该归档不依赖会被下一轮覆盖的顶层 `session.json`。

### QUIC 与手势

单条 QUIC 连接内使用一条双向可靠流。服务端使用本轮自签证书，客户端只信任指定证书；随机 token 用于取得控制权，服务端同一时刻只允许一个控制者。部署不向系统证书库安装信任。

下行包含 surface 身份、generation、源屏幕物理坐标、帧尺寸和 WGC 时间戳，以及独立 LZ4 压缩的 BGRA8。JSON 长度、像素尺寸及解压后长度都有边界检查。采集与发送之间用 latest-value 槽，正在等待上一次传输时可以替换尚未发送的帧；已经交给 QUIC 的可靠字节仍需交付。因此本次功能闭环不能证明弱网无积压，也没有得出帧率、码率或端到端延迟指标。

上行传预览打开、指针移动、左键按下／释放和取消，以及独立的 APP 指针、焦点和 DPI 请求。客户端按显示区域把坐标映射到源物理像素；服务端校验 generation、窗口归属、当前位置和遮挡关系，再注入到远端会话。XAML 的完全透明像素不能开始点击手势。按钮事件保留边沿，相邻移动可合并；取消有独立状态，不依赖输入队列剩余容量。按住后移出面板仍保留有符号坐标，先移到释放位置再松开，避免把已取消的关闭手势变成原位置的一次点击。

WinEvent、WGC 帧通知和消息循环驱动状态与刷新，没有新增周期采样定时器。Shell 自己的悬停与动画仍由 Shell 决定。QUIC keepalive、空闲和握手期限用于连接存活及失败检测，不是帧调度。

诊断 `probe` 的 `--observe-ms` 在打开和点击后保留一段有界观察时间，让 Shell 完成动画或处理输入，再读取源 APP 的独立日志。输入注入确认只证明输入已提交，不能当成 Shell 已执行任务。`--hold-until-stopped` 用于保持按住状态验证停止清理；这些等待只在验收程序中使用。

## 运行入口

前提是专用 `ANYREMOTE-LAB` VM 管理通道在线，并已有验证过的 provider、remote IDD 和研究 text-fixture 部署构件。新一轮先创建私有远程显示会话，再启动 PMv2 三标签 APP，最后绑定其实际 HWND/PID。下面命令从仓库根目录执行；已有本实验 active session 时复用记录，不重复 `Session.ps1 -Start`。

```powershell
cargo build --release --manifest-path experiments/taskbar-tabs/Cargo.toml --target-dir experiments/taskbar-tabs/target --bins
./experiments/shell-preview/Session.ps1 -Start
./experiments/shell-preview/Start-Fixture.ps1
$fixture = Get-Content artifacts/shell-preview-20261011/fixture.json -Raw | ConvertFrom-Json
./experiments/shell-preview/Start-Demo.ps1 -Build -TargetWindow $fixture.hwnd -TargetPid $fixture.pid -RemoteDisplay -UiAccess
```

`Session.ps1` 为旧 SessionOnly 包装器创建独立 text-fixture anchor，并备份其共享状态文件；三标签 APP 是另一个被绑定的实际目标。`Start-Fixture.ps1` 仅按保存的 PID/创建时间替换自己上一轮三标签实例。省略绑定参数仍可单独运行历史预览实验，但不能验收 APP、原生 DPI 或焦点联动。

客户端默认最小化。将鼠标停在本客户端任务栏图标，再移入浮层点击远端面板的缩略图或关闭按钮；移出上述区域可收起。收到 APP 状态后图标标题会包含远端窗口标题。标签关闭是源 APP 的真实动作；若之前已关闭一项，后续显示两项属于当前源状态。

人工验收按以下顺序进行，记录源 fixture 日志和客户端所见，不能只检查网络发送成功：

1. 悬停本地任务栏按钮，确认完整原生预览、圆角和阴影；选择另一标签，确认本地 APP 窗口显示同一实例的新内容并获得焦点。
2. 点击本地 APP 中的普通按钮，确认远端真实动作；切到其他本地窗口后，源 APP 应失焦且不再留下按住状态。再单击 APP 按钮，确认首次点击也生效。
3. 从远端直接激活或离开该 APP，核对本地对应状态；也检查已经选中的同一标签再次被选择，以及快速来回切换不会把焦点拉回。上述组合行为仍需 Host 人工验收，不能只以独立探针或模拟源结果代替。
4. 检查状态栏的三个实际 DPI。100%/150%/200% 的循环由下文网络 probe 在私有远程显示上完成；不需要为实验修改 Host 显示设置。
5. 关闭客户端后核对源日志恢复完成，使用 `-Reopen` 重新连接同一 APP；最后按下述顺序停止 source 与会话，并确认 APP/标签状态未被重建。

自动 DPI/焦点诊断需要先关闭唯一客户端，保留源助手；同一时刻只能有一个控制者：

```powershell
cargo build --release --manifest-path experiments/shell-preview/Cargo.toml --target-dir experiments/shell-preview/target --example window_probe
$run = Get-Content artifacts/shell-preview-20261011/demo.json -Raw | ConvertFrom-Json
$probeOut = Join-Path $run.directory ('window-probe-' + [Guid]::NewGuid().ToString('N'))
& ./experiments/shell-preview/target/release/examples/window_probe.exe $run.connect $run.certificate $run.token_file $probeOut
```

成功标准是新目录 `result.json` 的 `passed=true`、`restoration_errors` 为空，并且各步 JSON 的实际 APP/Shell DPI 和 BMP 尺寸一致。每步十秒期限是诊断失败界限，不是运行时刷新等待。已通过轮次见上文；每次修改后复跑仍需保留自己的结果，不能引用旧目录作为新版本通过证据。

可用 `-AppId 'Appid: <identity>'` 选择其他任务栏按钮；默认连接 `192.168.42.2:48765`。`-NoClient` 只部署源助手。每次新部署生成独立目录与凭据，记录在 `artifacts/shell-preview-20261011/demo.json` 及本轮 `run.json`；证书和 token 路径从记录读取，不应写入提交。

关闭客户端后保留源助手；重新打开客户端或停止本轮部署使用：

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Reopen
./experiments/shell-preview/Start-Demo.ps1 -Stop
./experiments/shell-preview/Session.ps1 -Stop
```

`-Reopen` 使用已记录的运行实例。清理先执行 `Start-Demo.ps1 -Stop`，成功后再执行 `Session.ps1 -Stop`。前者核对 PID、创建时间和完整路径，再向该轮唯一命名事件发送停止请求；源助手在输入线程上取消手势、恢复自己改变的焦点/DPI、释放采集资源，写入并刷新 `shutdown_complete pressed=false` 后退出。启动脚本对仍存活的源进程等待最多 10 秒，并核对这条确认；超时或确认缺失则保留本轮现场，不强杀源助手，也不继续删除其凭据和防火墙规则。

确认退出后，脚本删除本轮限定程序／UDP 端口／Host 地址的 VM 防火墙规则及两端密钥、token，保留日志和公开证书。可用 `-Record <path>` 选择具体一轮。管理通道只负责部署和回收，交互数据走直接 QUIC。

## 能力边界

- 这条路线传的是已经显示在远端桌面的 Shell 面板。它不要求读取标签初始发布历史，也不要求注入源 APP 或 Explorer；但隐藏的虚拟标签仍不因此获得独立可采集表面。
- 本轮源是传统 `RegisterTab` 的自有三标签 fixture。现代 Edge 标签、Jump List、普通 APP 菜单和 UAC 没有因为这次成功而自动成为已验证项。传统标签的结构化采集和 Host 原生镜像另见 [标签报告](taskbar-tabs.md)。
- 发现逻辑目前针对主 `Shell_TrayWnd`、底部任务栏和按钮附近的有界面板，依赖本轮 Windows 的 Shell 类名及 alpha 表现。多显示器、副任务栏、自动隐藏、多个同时出现的 Shell 弹层和不同缩放组合未完成验证。
- 输入使用远端会话的真实指针，需要该远端桌面的交互独占。它不是让多个客户端同时拥有各自独立的 Shell 悬停状态；锁屏和安全桌面也不在这个普通用户助手的范围内。
- Host 当前实现任务栏按钮悬停触发的应用自有透明浮层，没有注册 Host 原生任务栏标签，也没有把视频注入 Explorer 原生面板。本地按钮使用自己的还原／前置／最小化及系统菜单逻辑；Jump List、Shift／中键新建实例和任务栏拖动排序不支持，不能视为完整产品级任务栏集成。
