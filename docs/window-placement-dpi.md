# 单 APP 的位置、尺寸与 DPI

v8 已实现客户端视口驱动的原生窗口尺寸调整、实际 DPI 回报和有条件恢复。输入使用画面几何代际校验，布局变化后等待新采集会话的画面。2026-10-02 已在 Windows 11 Pro VM 验证尺寸适配、真实 96→120→96 DPI 切换、断开恢复及保留本机修改。

请求某个 DPI 不会直接改变任意第三方 APP 的绘制密度。主机可以把支持 per-monitor DPI 的原生窗口移到现有、DPI 匹配的显示器；没有匹配显示器时，按实际 DPI 换算尺寸，并明确报告仍需客户端缩放。当前实现不修改 Windows 全局缩放，也不伪造 `WM_DPICHANGED`。

产品约束：不能为了远程 APP 适配而更改远端现有显示器的分辨率或缩放比例。下文 v9–v12 已分别验证独立虚拟显示器和 remote IDD 会话，以及断开后回到原显示器、原窗口状态。通过 VM 设置页切换缩放只用于诊断 APP 的真实 DPI 响应，不属于产品适配流程。

## 主窗口边缘与透明合成（2026-10-04）

主窗口现在保留本机 DWM 边框和阴影。`--frameless` / **Hide frame** 只隐藏本机标题栏，通过 `WM_NCCALCSIZE` 调整布局，保留系统边框样式和调整大小能力。普通窗口切换时，内容的屏幕位置和像素尺寸不变；顶部保留内容区之外的一个物理边框像素，边缘命中不会抢走第一行 APP 像素。最大化时使用系统边框内缩量，使内容回到工作区。远端 APP 的调整大小能力也应用于自绘标题栏窗口。

主图改为预乘 BGRA → D3D11 交换链 → DirectComposition，不再经过丢弃 alpha 的 GDI `BitBlt`。APP 图像中的透明像素保持透明；GDI 绘制的状态栏和本地组词覆盖区仅修复自身区域的 alpha。每次失效通知提交完整当前画面，`Present(0)`，没有新增帧时钟、固定等待或周期重绘。硬件设备不可用时尝试 WARP；遇到设备移除/重置时，在当前绘制内重建一次设备并重提该帧。其余错误记录为 `composition_error`，不会假报为成功绘制。

同时修正了一处真实的少一像素问题：浮点数除法后再乘回并向下取整，可能把应为 800 的边长变成 799。缩放矩形现在用整数比例计算，限制缩放比例的那条边精确铺满，绘图与指针映射共用这个矩形。

验证证据在 `artifacts/window-decoration-20261004/`：

| 验证 | 结果 |
| --- | --- |
| 完整工作区测试、Clippy | 208 项测试执行通过，Clippy 无警告；包含主图四边像素、alpha、隐藏原生窗口几何和实际 GPU 上传/回读测试 |
| 实际 Edge 连接 | `matrix02/results.json` 的 10 项检查通过：隐藏/恢复标题栏、最大化/最小化/还原、96/144/192 DPI；输入拒绝和丢弃增量均为零，存在实际提交帧且无合成错误 |
| 输入法位置回归 | `ime-position.json` 的 10 项检查通过；沿用远端占位输入法与 DPI 同步 |
| VM 实际截图 | `decoration-caption.png`、`decoration-custom.png` 和 `visual-record.json`；隐藏标题栏后细边框和阴影仍在，内容矩形不变。用于截图的客户端随后关闭，确认没有按键残留 |

主窗口捕获范围仍是远端客户区。标准非客户区由本机 DWM 绘制；客户区内 APP 自绘像素保留 alpha。这不代表已传输了任意第三方 APP 在客户区之外绘制的专用边框或阴影。Windows 11 的圆角遵循系统策略，虚拟机、最大化等场景可能不提供圆角，本轮 VM 截图不能作为普通桌面圆角效果的证据。设备重建分支已编译检查，但尚未通过真实 RDP 断连/显卡重置触发验证。

本轮还保留了 `matrix01` 的失败：原先长时间运行的 Edge PID 12876 出现窗口代理请求超时，产生 3 次拒绝；没有将它计为边框验证成功，也没有关闭其浏览器或标签页。通过的 `matrix02` 使用独立 Edge PID 1612。该旧实例的代理超时仍需单独定位。

依据：[DWM 自定义边框](https://learn.microsoft.com/en-us/windows/win32/dwm/customframe)、[Windows 11 圆角条件](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/ui/apply-rounded-corners)、[DirectComposition 初始化](https://learn.microsoft.com/en-us/windows/win32/directcomp/initialize-directcomposition)。

## v15 窗口状态与客户端边框（2026-10-02）

最大化现在表示“最大化本机承载窗口，并让远端 APP 按本机可用内容区域重新布局”。最小化进入本机任务栏；还原保留普通窗口的位置和尺寸。最小化期间没有新图像，也可以通过独立的窗口状态通知和视口请求恢复。此行为已在实际 Rust GUI 客户端验证。

协议 v15 把窗口语义与边框绘制分开：视口请求带 `normal / maximized / minimized`，状态通知带标题、最小化/最大化/调整尺寸能力和已经应用的布局代际。当前由 Windows 原生客户端边框执行；后续 RemoteAny 自绘边框可以使用相同语义。标准系统标题栏的标题和能力映射到本机；Edge 的自绘标签/标题栏继续保留在 APP 图像中。`system_caption` 目前由样式与客户区偏移判断，是实验性识别方式，不能覆盖所有自绘窗口。

本机布局代际阻止过期远端通知撤销新操作。原生拖拽进行时由本机控制窗口状态，远端尺寸调整仍由实际尺寸消息触发。清理远端输入时保留本机原生拖拽持有的鼠标捕获，修复了“从最大化拖回普通窗口时，拖动被打断、窗口保留最大化尺寸”的问题。没有增加 resize 防抖、周期状态同步或固定等待；实验脚本的事件等待只有失败期限。

### 远端原生最大化

手动试用进一步发现：点击远端标题栏按钮后，客户端保留了已经结束的鼠标手势，因而推迟应用远端状态，直到另一次移动/失焦才生效。此前的原生窗口命令检查没有经过这个点击路径。现已在远端确认释放后结束本机手势，先完成鼠标状态同步，再在同一次通知中应用窗口状态；最大化引起的源窗口位移也不再当作 APP 自行拖动。

首次切换 DPI 时，Chromium 的布局和尺寸约束可能晚于显示配置 API 返回。现在只在首张新画面确认之前，根据原生事件允许一次重新读取约束并应用视口，随后关闭这次纠正机会；没有轮询或无限重试。真实 192→96→192→96→192 DPI 往返的尺寸及新帧代际验证通过，见 `late-dpi-02/report.json`。该轮未检查网页内容是否已经绘制；后续发现其中一张首帧只有背景，因此它不能作为页面内容完整的证据。

单靠外部 `SetWindowPos` 无法让已最大化的 Edge 持续保持指定客户区：Chromium 会再次按远端显示器工作区调整。新增显式启用的 `anyremote_window_agent.dll`，通过指定 GUI 线程的 `WH_CALLWNDPROC` 加载，在目标窗口所属线程安装 subclass；不安装桌面全局 hook。适配器保留真正的原生最大化状态，在 `WM_GETMINMAXINFO` 和 `WM_WINDOWPOSCHANGING` 中约束客户区，保留 APP 的最小跟踪尺寸。[SetWindowsHookExW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowshookexw) · [SetWindowSubclass](https://learn.microsoft.com/en-us/windows/win32/api/commctrl/nf-commctrl-setwindowsubclass) · [WM_GETMINMAXINFO](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-getminmaxinfo)

请求使用物理像素。Notepad++ 的窗口线程使用 system-aware 逻辑坐标，适配器通过 `PhysicalToLogicalPointForPerMonitorDPI` 转换后再修改原生消息，避免尺寸再次放大。它仍以原来的 96 DPI 绘制，回报 `dpi_mismatch=true`，没有把这称为原生 192 DPI 重绘。最大化外框的不可见调整边缘可以位于工作区之外，要求客户区完整落在工作区内。[坐标转换语义](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-physicaltologicalpointforpermonitordpi)

普通断开移除 subclass 和 thread hook。宿主异常退出时，适配器在下一次窗口消息中检查进程句柄并移除自身；为避免悬空回调，实验 DLL 被 pin 在 APP 中直到 APP 退出，正常断开也不会卸载 DLL 映像。本轮实测了正常断开，异常退出恢复尚未做端到端验收。当前只验证 x64 普通权限应用；不同位数直接拒绝，受保护进程、提权 APP、其他架构和拒绝加载 DLL 的应用不在成功范围内。DLL 是实验依赖，不是已完成的通用兼容方案。

### 实测结果

环境为 Windows 11 Pro build 26300 的 remote IDD 会话。Edge 始终为 PID 8504 / HWND 66774，Notepad++ 为 PID 4532 / HWND 984136。实际 GUI 客户端运行在专用 VM 内，通过限于 ANYREMOTE-LAB 的 Hyper-V Socket loopback 连接；主机键鼠没有用于自动实验。另有主机无界面协议工具验证实际中英文输入。

| 检查 | 结果 |
| --- | --- |
| Edge 的 15 项状态检查 | 本机与远端发起最大化、最小化、从任务栏还原、回到普通位置尺寸，以及三轮连续切换，全部通过 |
| 最大化内容范围 | Edge 的普通内容为 1600×1000 @192，最大化为 3840×1911 @192，逐步核对实际新帧与客户端请求一致 |
| Notepad++ 的 15 项状态检查 | 全部通过；按实际 96 DPI 检查尺寸换算，逐步核对标准标题映射 |
| 原生拖动 | 两个 APP 均通过普通拖动、从最大化拖回普通窗口；源窗口也恢复普通状态 |
| 没有图像时还原 | 最小化后控制通道仍有效；原先最大化的窗口从任务栏恢复到最大化，再还原到原普通矩形 |
| 正常断开 | 关闭 VM 客户端后，适配器不再应答私有消息；Notepad++ 原生最大化恢复 3840×1978 客户区，鼠标和修饰键均未按下 |

证据目录为 `artifacts/window-state-20261002/`：`edge-final.json`、`native-frame-03.json`、`drag-v8.json`、`drag-v7.json`、`detach-01.json`。`protocol-01/report.json` 记录 1600×1000 普通 → 1800×1100 最大化 → 最小化 → 还原 → 中文输入提交；它与真实 GUI 的测试分别记录。保留的失败包括最大化边缘被错误限制、原生捕获被清理打断，以及 system-aware 消息坐标未转换；不把这些失败批次列为成功。

自动实验结束后，两个原 APP 均回到原 console 的 96 DPI、原位置和客户区尺寸，PID/HWND 不变，`held_keys=[]`，最新记录见 `restoration-final.json`。全 workspace/all-targets/all-features 的 377 次测试执行通过（公共模块会在不同目标重复执行），Clippy `-D warnings`、格式检查和十个 PowerShell 脚本的语法检查通过。

复用 `scripts/Test-LabWindowState.ps1` / `Test-LabWindowDrag.ps1` 可执行上述 GUI 检查。脚本要求专用 VM，核对 PID/HWND，使用原生窗口命令、真实 VM 鼠标和事件等待。`-AllowDpiScaling` 显式允许按 APP 的实际 DPI 校验尺寸，并不会略过尺寸检查。测试中的 loopback 入口只用于后台验证；主机手动试用仍使用 parent partition 连接。

另加 `Test-LabRemoteCaption.ps1`：由 Edge 自己的 hit-test 确定按钮位置，向真实客户端的鼠标消息入口投递按下/抬起，客户端再通过协议和远端 `SendInput` 点击按钮；之后不再移动鼠标，核对最大化、还原、最小化和任务栏恢复。该测试不向源窗口发送最大化命令。测试客户端使用仅限专用 VM loopback 的 `--lab-loopback-input`：同一桌面上的收发两端会互相夺走焦点/捕获，该开关仅为这项输入链路测试屏蔽这种干扰；它不验证本机物理鼠标的焦点/捕获切换，也不用于主机手动试用。三轮共十五项检查通过，证据为 `caption-final.json`；随后原生状态回归的十五项检查也通过，见 `state-after-caption.json`。此前不含此隔离的 `caption-before.json` 受同桌面失焦干扰，不能作为用户问题的准确复现。

手动试用结束时还发现实验 baseline fixture 的两小时任务期限已到，其窗口已消失。会话本身返回 console，但旧包装脚本因此提前退出，漏掉了其余 APP 的恢复。脚本现会完成其他 APP 的恢复，再报告该 fixture 的失败；本次 Edge 和 Notepad++ 已独立恢复并核验，随后新建了 baseline。不能把旧 fixture 的恢复列为成功。

当前仍是单主窗口客户端：独立菜单、对话框的多窗口映射尚未接入。客户端外框的关闭按钮仍是断开连接并恢复会话、保留 APP；它尚未映射为关闭远端 APP。远端自绘栏中的关闭按钮仍属于 APP 自己。完整 RemoteAny 边框需要为“关闭 APP”和“断开”提供各自明确的操作，并处理关闭时的保存对话框。

### 手动反馈后的失败路径修复（2026-10-03）

用户截图中的比例失配还有第二条原因：首次 1600×1000 @192 请求在查询 APP 最小/最大尺寸时失败，远端已经改变 DPI，但已应用布局代际仍为 0。客户端虽然允许显示实际可用画面，却继续用失败请求的代际 1 阻止窗口状态通知。因此 APP 最大化到远端屏幕大小后，本机承载窗口仍保持普通大小，出现大幅缩放和留黑。此前只检查成功请求及已结束手势，没有覆盖这个失败分支。

客户端现让像素和窗口状态使用同一套有效请求判定：已拒绝的当前请求不再阻挡后续 APP 状态，旧请求的失败也不能撤销更新的请求；旧像素仍必须满足原来的几何校验。尺寸查询的失败期限从 250ms 改为 2s，并记录 Win32 错误及耗时；收到答复立即继续，没有固定等待、轮询或延迟重试。

补充的页面像素检查还复现了独立问题：Edge 被远端 Notepad++ 完全遮住时，DPI 切换后采到标题栏和绿色背景，等待 10s 仍没有输入框；显式点击抬起 Edge 后内容恢复。这与 Chromium 的遮挡处理一致，但未对 Edge 内部线程做跟踪：[Chromium 原生遮挡说明](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/docs/windows_native_window_occlusion_tracking.md)。现在仅在专用 remote IDD 模式下，首次连接和从最小化恢复时，将选定 APP 抬到前面，保留 owner 家族原有置顶标志；普通 resize 不反复改层级。这不等于解决了任意多个后台 Chromium 窗口持续渲染的问题，多窗口激活和层级同步仍需实现。

验证新增了主机独立隐藏桌面：普通 GUI 客户端走 parent partition → VM 连接，不使用 `--lab-loopback-input`，也不切换用户桌面。测试向客户端鼠标入口发送按下/抬起，由协议转发到远端真实 `SendInput`；点击后不补发鼠标移动。它覆盖正常客户端代码，但仍不能替代物理鼠标的焦点/捕获手动验收。

证据根目录为 `artifacts/window-debug-20261003/`：

| 检查 | 证据与结果 |
| --- | --- |
| 重建会话后的首次连接 | `isolated-final-01/caption-report.json`：1600×1000 @192，布局请求 1 成功；源按钮最大化、还原、最小化及本机任务栏恢复共 5 项通过 |
| 加入抬窗处理后的 GUI 回归 | `isolated-final-02/caption-report.json`：上述 5 项通过；普通和最大化分别为 1600×1000、3840×1911 |
| 被其他 APP 遮挡后连接、DPI 往返 | `covered-before-final.json`、`dpi-content-final-02/report.json`：96→192→96→192，精确尺寸及输入框白色区域全部通过，无需额外点击 |
| 最大化、最小化、还原后的内容与输入 | `window-content-final/report.json`：4 次页面区域检查通过；原生窗口标题 `Committed: Window controls 输入正常` 独立确认输入提交，见 `app-receipt-final.json` |
| 普通窗口从最小化恢复后的页面 | `restore-content-final/report.json` 与 PNG：1600×1000 @192 的输入框内容恢复，无需再点击 |

像素检查只验证这张已知测试页的指定白色区域，不是通用空白页识别，也不在产品路径中过滤帧。早期 `content-baseline`、`activate-baseline` 和 `content-no-agent` 使用错误取样区域，不能列为产品失败；后续 `dpi-content-final` 使用正确区域复现了上面的遮挡问题。`content-failure-after/initial.png` 保留背景空白证据，`activation-content-final` 保留点击后的恢复。测试工具失败时也会保存最后一帧。最终 workspace/all-targets/all-features 共 382 次测试执行通过，Clippy `-D warnings` 通过。

自动实验结束后，两个原 APP 的 PID/HWND 不变，回到 console 的原位置、客户区和 96 DPI，所有鼠标及修饰键均释放；见 `restoration-final.json`。隐藏客户端均已关闭。新的手动试用会话单独记录在 `manual-demo-ready.json`，打开窗口前仍需与用户协调时机。

## 多窗口重叠实测（2026-10-02）

多窗口需要独立图像流和窗口关系。微软 [Enhanced RemoteApp](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/ead02bce-64ef-41d6-aa06-8565956b9fe7) 明确支持取得远端被遮挡窗口的完整内容；RAIL 另行同步窗口层级和激活状态。我们的 remote IDD 会话接管不会自动提供这一整层能力，需要在自有协议中实现。

WGC 的 [IncludeSecondaryWindows](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.includesecondarywindows) 从 Windows 11 24H2 提供，默认关闭。它把满足样式和层级条件的附属窗口合进主窗口纹理，并裁剪超出主窗口范围的部分。因此该选项不足以承载独立的弹窗，也不能作为 Windows 10 的基础方案。

已新增 `examples/multiwindow_probe.rs` 和 `scripts/Invoke-LabMultiwindowProbe.ps1`。程序只允许在 ANYREMOTE-LAB 运行，采集控制器、测试 APP 和外部遮挡窗口分别位于不同进程；复用项目的 WGC、显式点击激活和原生消息唤醒代码。窗口事件、图像回调和原生消息驱动正常流程，只有失败期限，没有固定 sleep 或周期采样。

在 Windows 11 Pro 10.0.26300 VM 的控制台和自建 remote IDD 会话中，以下 **17 项检查分别全部通过**。采集使用独立 HWND，输入使用真实 SendInput，测试程序为普通用户权限、没有 UIAccess。未启动主机 GUI 客户端或操作主机鼠标键盘。本轮不是 Windows 10 或其他 Windows 构建的兼容性验收。

| 检查 | 实测结果 |
| --- | --- |
| 独立窗口采集 | A 首帧颜色正确，纹理 466×353 px |
| 完全遮挡后刷新 | B 完全盖住 A，改变 A 的颜色后取得时间戳更新的蓝色像素；B 独立纹理保持绿色 |
| 两窗激活与输入 | A/B 各收到一次点击和 F24，前台窗口与目标相符 |
| 外部进程遮挡 | C 不加入 APP 窗口集合；重新抬起 A 后点击，C 的点击计数保持 0 |
| 超界 owned popup | P 超出 A 右侧 160 px，单独采集完整 246×213 px；A 的独立图像仍是自身内容 |
| 附属窗口合成对照 | IncludeSecondaryWindows 把 P 合进 A，但纹理仍为 466×353 px，超界内容被裁掉 |
| 模态输入约束 | owner 禁用时拒绝向它点击；P 收到点击和 F24，owner 计数不变 |
| 弹窗销毁 | 收到销毁事件、旧 HWND 失效，释放 P 的采集，owner 重新可点击 |
| 显示/隐藏 | B 隐藏后再显示，窗口身份不变 |
| 原生菜单 | 实际 TrackPopupMenuEx 创建的 #32768 窗口可独立采集；Escape 取消菜单，命令结果为 0 |
| 原生对话框 | 实际 MessageBoxW 创建的 #32770 窗口包含完整文字和按钮；owner 禁用，Escape 返回 IDCANCEL 后恢复 |
| 最小化后恢复 | B 最小化期间改变内容，恢复后取得新颜色的画面；没有将最小化期间持续出帧作为前提 |
| owner/owned 置顶状态 | 普通 owner 加置顶 popup，激活操作后两者原置顶标志均保持 |
| 原本置顶的目标 | 激活后目标仍置顶，普通 owner 不被永久置顶 |
| 持键时激活 | 按住 Ctrl 后进行层级调整，GetAsyncKeyState 与 APP 内 GetKeyState 均保持按下，结束后正常释放 |
| 外部置顶窗口 | 恢复原置顶标志后仍受遮挡时拒绝注入；目标和外部窗口均未收到点击 |
| 跨进程事件 | 收到 CREATE、DESTROY、SHOW、HIDE、FOREGROUND |

最终证据：控制台 `artifacts/multiwindow/e1ee9f8b3d6c4ef99f56a19dd816922a/`，remote IDD `artifacts/multiwindow/136074c2cfc24fa590600683b0d356c0/`，均含 `report.json`、二进制哈希和原始 PNG。菜单和对话框还检查了内容已经绘制，避免把黑色首帧当成功；内容判定仅用于已知 fixture 的测试，不是产品中的帧过滤规则。最初 10 项的历史记录仍保留在 `3c7b170a8eff4e13b1beae109c0aa945`。

### Settings 遮挡时的激活

这里的“激活限制”指后台程序请求把 APP 切到前台被 Windows 拒绝。Settings 当时占据前台；目标 APP 和控制器调用 SetForegroundWindow 都返回 false，SetWindowPos(HWND_TOP) 返回成功但实际命中仍是 Settings。由于输入代码检查点击位置是否属于目标，点击被拒绝，避免误点 Settings。这个复现无需提升目标权限；它符合 Windows 的[前台切换限制](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow)，但 API 不提供这次拒绝所对应的具体规则编号。

已在 `src/window_activation.rs` 实现显式点击的处理，并接入 app-host：先尝试常规激活和抬窗；仍受遮挡时，暂时切换目标的 TOPMOST/NOTOPMOST 层级，**在实际注入前恢复原有置顶标志**，重新核验点击命中，然后让真实鼠标点击完成原生激活。普通非置顶目标经过 NOTOPMOST 后可位于其他非置顶窗口上方，这与 [SetWindowPos 的层级语义](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)一致。该路径只用于显式点击，悬停不会抢前台。

置顶/取消置顶会传播到 owner/owned 窗口，因此实现保存并恢复整个同 PID owner 家族的置顶标志，恢复失败就拒绝输入。不会伪造 Alt，也不使用会[重置按键状态的 AttachThreadInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-attachthreadinput)，没有修改全局前台锁定设置。上表验证了混合置顶状态、Ctrl 持键以及外部真实置顶遮挡。跨 PID owner 家族在需要这条备用路径时明确拒绝，待 APP 归属策略实现后再支持。

控制台诊断 `bb0ab937880e482fa38d00135ca0d36d` 和 remote IDD 诊断 `2a36b4f51d5043e98343dc8512a22f59` 均在 Settings 前台复现旧路径失败和新路径成功。随后用实际 app-host 加无界面协议客户端再次验证：`artifacts/viewport-activation-20261002-115229/viewport-probe.json` 的 29 步通过，包括从 Settings 前台点击聚焦、文字输入、旧几何 Clear 拒绝、当前 Clear 生效，以及 96/144/192 DPI 原生图像尺寸。服务端日志在 `artifacts/multiwindow-validation-20261002/host.jsonl`；PID 2608、普通用户、UIAccess=false，目标始终是 PID 6608 / HWND 5833460。

### 弹窗关闭通知

先前 P 已销毁且 WinEvent 已到达，WGC Closed 在 4 秒失败期限内仍未到达。新增对照证实：派发创建 capture item 的线程上的原生消息后，Closed 随即到达。报告中 `wgc_closed_at_retirement=false`、`closed_after_message_pump=true`。在当前环境中，free-threaded frame pool 不代表 capture item 所属线程可以不处理窗口消息。

已让 app-host 的 CapturePump 使用 `host_events::MessageWake`：内核事件与原生消息共同唤醒采集线程，处理消息后再消费命令/图像。正常等待没有期限、没有轮询间隔；测试另设失败期限。单元测试覆盖等待前到达的通知和原生消息派发。窗口输入目标仍依据 WinEvent、HWND 有效性和身份立即撤销，不延迟到 WGC Closed；后续多窗口协议仍需独立窗口 ID/代际来处理 HWND 复用。

### 隐藏窗口的 DPI 恢复

已复现上一轮记录的 DPI 恢复失败条件：同一 APP 在 remote IDD 中经历 144→192→120→144 DPI，断开前隐藏窗口。回到 96 DPI 控制台后，隐藏 HWND 仍报告 144；旧恢复代码在恢复可见性之前检查 DPI，因而提前失败。显示同一窗口后，Windows 自行把它更新到 96 DPI，不需要伪造消息。历史原进程已经退出，无法重放其内部状态，但本轮得到相同错误并确认了隐藏窗口这个触发条件。

`Invoke-LabConnectionSequence.ps1` 现在先核对 HWND/PID，恢复原 placement/可见性，再核对真实 DPI、外框、客户区和普通/最大化状态。恢复前的观察单独记为 `app_observed_before_restore`，没有增加等待或全局设置修改。

| 对照 | 证据 | 结果 |
| --- | --- | --- |
| 保持可见再断开 | 会话 `connection-v10-demo-20261002-112914-49c01c1012f2` | 原代码即可回到 96 DPI |
| 隐藏后断开，原代码 | 会话 `connection-v10-demo-20261002-113816-1645995ed223` | 复现 Console APP DPI has not returned to its original value |
| 只恢复显示 | 探针 `417d78c39bd7429084565123ee6490c8` | 同一窗口 144→96 DPI |
| 隐藏后断开，修正顺序 | 会话 `connection-v10-demo-20261002-113941-da6166887cb8` | 96 DPI、原外框/客户区完整恢复 |
| 实际协议客户端断开 | 会话 `connection-v10-demo-20261002-114918-1cc396ea73fa` | 从 192 回到 96 DPI，原位置/尺寸恢复 |
| 原来最大化，隐藏后断开 | 会话 `connection-v10-demo-20261002-115529-5aea3a41e9f6` | 96 DPI、Show=3、原最大化外框和 normal rect 全部恢复 |

会话证据在 `artifacts/session-demo-v11/<会话名>/restoration.json`。修正后的三轮均 `app_restoration.verified=true`、`cleanup_errors=[]`，provider DLL 和会话配置恢复。测试结束后关闭基准 APP、测试 host 和实验 Settings，删除本轮任务；交互会话检查没有鼠标键或修饰键残留，本轮进程清零。证据索引和清理记录在 `artifacts/multiwindow-validation-20261002/`。全工作区测试共 333 次执行通过，Clippy、格式和 PowerShell 解析检查通过。

运行方式（已恢复专用 VM 管理控制器后）：

```powershell
cargo build --locked --bin anyremote-text-fixture --example multiwindow_probe --target-dir target/checkpoint-v12
# 没有存活基准 APP 时先准备；脚本拒绝覆盖仍在运行的基准实例。
$baseline = ./scripts/Start-LabSessionBaseline.ps1 | ConvertFrom-Json
$session = ./scripts/Start-LabSessionClient.ps1 -SessionOnly | ConvertFrom-Json
try {
    ./scripts/Invoke-LabMultiwindowProbe.ps1
} finally {
    ./scripts/Stop-LabSessionClient.ps1 -RunName $session.run
}
```

`SessionOnly` 启动原有远程会话实验而不打开宿主机 GUI，也不要求单窗口 app-host 存活；调用方必须在 finally 中恢复会话。该入口仍依赖已准备好的 provider、控制台中存活的原始 fixture 和固定实验账号。`Start-LabSessionBaseline.ps1` 保留 fixture 供连续实验，完成后应关闭其窗口并删除返回的实验任务。`Start-LabBaselineHost.ps1 -BaselineRecord $baseline.record` 可为实际协议测试启动普通用户 host；同样需要在客户端断开后清理。`Invoke-LabMultiwindowProbe.ps1 -ActivationStudy -SettingsForeground` 重跑 Settings 诊断；`-BaselineRecord $baseline.record -HideBaseline` 在当前远程会话中重跑 DPI 切换与隐藏条件。普通流程未添加周期计时器或固定等待。

**当前结果是机制验证，尚未把多窗口流接入客户端。** 独立采集、重叠输入、普通系统菜单/模态框、激活及正常断开恢复已有闭合的实测证据；单窗口真实 host 也已接入激活与消息处理修正。APP 归属仍按同一 PID，不能覆盖浏览器等多进程程序。后续协议需携带窗口 ID/生命周期、owner、层级、激活确认，以及每窗独立的图像几何代际。客户端拖动只改变本机位置时，远端仅为输入调整层级，并在所属虚拟屏内安排窗口；模态弹窗优先激活且禁止向禁用 owner 注入。第三方框架、自绘菜单、透明阴影、跨客户端 DPI、异常终止恢复和 Windows 10/其他构建属于后续兼容性及集成验收范围，不能从这组 fixture 推断全部可用。

## 第三方 APP 补测与客户端外框（2026-10-02）

本轮使用 Windows 11 Pro build 26300 中的 Notepad++ 8.9.8.1 portable x64 和 Edge 152.0.4191.66。Notepad++ 来自[官方 release](https://github.com/notepad-plus-plus/notepad-plus-plus/releases/tag/v8.9.8.1)，ZIP SHA-256 为 `beddf5548e75c97930d1575ba1c7d113e6e2b33d0a200310e734ca08e225f414`，已与官方资产 digest 核对。应用使用独立实验目录/浏览器 profile，不修改宿主机应用配置。Edge 使用本地测试页面，未测试公网浏览和真实账户登录。

输入由 `examples/app_compat_client.rs` 通过实际 Hyper-V Socket 协议发往 app-host，再由 SendInput 注入。管理通道只负责准备、读取证据和清理。探针保存 ACK 和图像，APP 收到输入另用文件内容或窗口标题/像素确认；截图等待采集开始时间晚于最后一次输入确认，避免把输入前排队的画面当结果。

| 应用 / 行为 | 结果与边界 |
| --- | --- |
| Notepad++ 点击、Ctrl+A、Unicode、Enter、Ctrl+S | 保存的 UTF-8 文件逐字节匹配两行中英文输入，WGC 显示完整文字；自动测试未操作真实 IME 候选框 |
| Notepad++ Ctrl+O | 原生 Open 对话框出现，owner 被禁用，Ctrl 松开后无持键残留；主窗口流上的 Escape 被拒绝。独立对话框尚未自动接入客户端，实验通过管理通道关闭它作清理 |
| Notepad++ 菜单 | 原生菜单属于非客户区，当前客户区图像没有包含它；需要后续扩展采集范围和坐标语义 |
| Notepad++ DPI | 窗口报告 system-aware，remote IDD 切到 144/192 后 GetDpiForWindow 仍为 96。现有 DIP 换算使显示偏大，尚未解决；不能把字体变大称为 per-monitor 原生 DPI 适配。手工试用先固定 100% |
| Edge 输入与页面动作 | 点击、Ctrl+A、中英文 Unicode、Tab、Enter 成功；页面实际提交的文字进入标题和状态区，背景颜色变化与截图相符 |
| Edge 新窗口 | window.open 创建独立 HWND，与主窗口同 PID，但 Win32 owner=0；不能仅沿 owner 链发现所有应用窗口。本轮观察到新窗口，尚未在客户端自动展示 |
| Edge DPI 与大小 | 修正非客户区测量后，同一 PID/HWND 在 144 DPI 精确取得 1200×750，在 192 DPI 精确取得 1600×1000；检查同时要求 DPI、实际像素尺寸和新采集代际满足条件 |
| 断开恢复 | 两个应用都保持原 PID/HWND，回到控制台后恢复原 96 DPI、外框及客户区尺寸；会话配置与基准窗口恢复通过 |

Edge 补测发现 `AdjustWindowRectExForDpi` 会按窗口样式加入标准标题栏，但 Chromium 的 `WM_NCCALCSIZE` 有自己的客户区，导致请求 1600×1000 却得到 1600×1058。`window_placement::outer_for_client` 已改为测量真实外框与客户区的差值；DPI 切换可能在 SetWindowPos 内改变边距，因此最多做一次立即校正。没有周期重试；APP 最小尺寸、工作区和上限仍然约束结果。原生 fixture 的视口回归也通过。

客户端支持 `--frameless`，也可点击状态区右侧的 **Hide frame / Show frame**。2026-10-04 起该开关只隐藏本机标题栏，保留原生细边框、阴影和调整大小能力，详见本文开头。普通窗口切换时保持内容区的屏幕位置与尺寸；隐藏后可拖动底部状态区。没有占用 F11 等远端快捷键。VM 中的实际 GUI 检查确认鼠标悬停不切换、点击隐藏/恢复、内容矩形保持以及状态区 HTCAPTION 命中，测试窗口已关闭。

证据位于 `artifacts/third-party-20261002/`：

- `notepad-console-02/` 与 `notepad-file-verified.json`：完整图像与文件字节。
- `notepad-open-dialog/`、`notepad-dialog-observation.json`、`notepad-disabled-owner/`：真实模态窗口与拒绝输入。
- `edge-console-01/`、`edge-commit-observation.json`、`edge-popup-observation.json`：Chromium 输入和独立 HWND。
- `remote-dpi-observation.json`：Notepad++ awareness=1、Edge awareness=2 的对照。
- `edge-remote-final/`：修正后真实 144/192 DPI 和精确客户区尺寸；此前失败与约束尺寸的对照仍保留。
- `client-frame-ui.json`：实际客户端外框切换验证。
- `session-restoration.json`、`app-restoration.json`：会话和两个第三方 APP 的恢复。

`Invoke-LabInteractiveTask.ps1` 使用普通用户交互任务和文件事件，不操作宿主机桌面；结果采用 UTF-8 文件的 base64，避免 Windows PowerShell 管理通道把中文替换为问号。任务执行临时脚本文件，避免多个窗口记录超过 Windows 命令行长度限制。`Start-LabSelectedAppHost.ps1` 以明确的 PID/HWND/可执行文件路径启动 host。`Start-LabThirdPartyDemo.ps1` 准备已运行应用的实验会话，`Show-LabThirdPartyClient.ps1` 打开宿主机客户端；后者会创建基于进程退出事件的 watcher，关闭客户端后恢复会话与应用。宿主机 GUI 展示仍需协调用户操作时机。

最终工作区执行了 355 项测试，Clippy（warnings 为错误）、Rust 格式检查及 7 个新增 PowerShell 脚本的语法检查均通过。`index.json` 汇总本轮证据与试用记录。

### 试用中发现的最大化问题

用户点击 Edge 自绘标题栏的最大化按钮后，远端客户区扩大到 3840×2064，超过原型的 2048 单边和 16 MiB BGRA 帧上限。几何信息已切到新尺寸，但图像被拒绝，因此新帧屏障持续阻止输入。后续无图像的状态更新还会错误显示 streaming。

已将窗口适配和传输统一到共享的 4096 单边、64 MiB 帧上限，并将实验协议升到 v14，要求主机和客户端一起更新。超过上限仍会在分配前被拒绝；状态会显示尺寸限制或等待新画面。没有增加计时器，也没有自动取消 APP 的最大化。

`artifacts/maximize-20261002/edge-01/report.json` 记录了实际协议点击 Edge 的最大化按钮、3840×2064/192 DPI 采集、中英文输入并提交、点击还原按钮、1600×1000 下继续输入，以及 3800×1900 大视口请求。截图确认页面收到两次输入，恢复后原 PID/HWND 不变。断开后两个 APP 的窗口恢复通过，未残留鼠标或修饰键。362 项测试、Clippy 和格式检查通过，包括 4K 帧与后续帧的边界、2048 以外的输入坐标和超限拒绝。

本轮修复的是最大化导致画面与输入失效。远端最大化仍按远端显示器工作区生效，再由客户端适配显示；尚未将远端最小化/最大化与本地承载窗口状态联动。超过 4096 单边的画面也仍不在当前原型支持范围内。

## 无边框窗口与拖动预研（2026-10-02）

建议由远端 APP 决定操作含义，桌面客户端在确认系统拖动后移动本机承载窗口，远端 APP 保持在虚拟屏内。普通内容交互继续转发原始输入。窗口外观是否有边框不能决定输入路由；标题栏中的搜索框、按钮和标签页也不能统一当作拖动区。

本节包含源码分析、独立 Rust 原生实验，以及随后接入客户端/host 的 v13 演示。**三种机制均已端到端实测；第三方 APP 兼容性尚未验收。**

### v13 客户端演示

窗口 **AnyRemote - Frameless Drag Examples** 有三个模式按钮。选择后拖动上方蓝色区域；Clear 和文本框仍是普通控件。

| 模式 | 已验证的行为 |
| --- | --- |
| 1 Native caption | APP 返回 HTCAPTION，远端确认原生移动循环后，客户端进入自己的 Windows 移动循环；本机移动 96×64 px，远端位置不变 |
| 2 Client-area gesture | APP 在客户区按下后发起系统移动；首次实际位移确认是移动后，客户端接管并按本机总位移 96×64 px 移动。远端首次确认前移动了 25×16 px，接管后不继续跟随 |
| 3 APP-managed move | APP 自行 SetWindowPos；持续转发固定起点的有符号鼠标位移，并将远端实际平移映射到客户端。此次远端 98×66 px，对应客户端 96×64 px；没有误入本机系统移动 |
| Escape | 模式 1 本机移动后按 Escape，恢复完整初始矩形，日志明确记录 cancelled=true |

协议版本升为 `anyremote-app-demo-v13`，两端必须一起更新。DOWN 分配单调递增的手势 ID；PointerMotion 传递从按下开始的累计位移，PointerFinish 只释放匹配的按压。纯平移更新采集坐标而不重建 WGC 或取消手势；尺寸、DPI、目标变化仍经过新帧屏障。

本机接管时立即结束远端原生按压，再由客户端 Windows 管理后续移动。远端不会在本机拖动期间一直持键，也不需要新增心跳或计时器。实测系统拖动持续超过 15 秒仍正常完成，远端在接管阶段已释放。客户端只在本次本机移动期间安装线程级 [WH_KEYBOARD hook](https://learn.microsoft.com/en-us/windows/win32/winmsg/about-hooks)，观察 Escape 及本机消费的按键状态，结束后卸载。

端到端证据位于 `artifacts/frameless-client/ab849e23768c4ed48af916c2de20d53f/`：`mode1.json`、`mode2.json`、`mode0-cancel.json` 及各轮 `client-trace.jsonl`。模式 3 在原始转发路径完成后通过；最终一轮补测针对修改过的本机交接与 Escape 路径。319 次测试执行、全工作区 Clippy 和格式检查通过。

复跑（要求已有本仓库专用 VM、控制器、会话 provider 和测试账号）：

```powershell
cargo build --locked --bin anyremote-app-host --bin anyremote-app-client --bin anyremote-text-fixture --target-dir target/checkpoint-v12
./scripts/Start-LabFramelessDemo.ps1
```

脚本部署普通用户 fixture/host、启动会话客户端，并在客机隐藏旧演示窗口以免遮挡新目标；会话结束时原 fixture 的位置与可见性由现有恢复流程复原。关闭客户端仍触发会话恢复。辅助自动测试 `Invoke-LabClientDragProbe.ps1` 会占用宿主机鼠标和键盘；使用前必须明确告知占用开始，退出并释放后明确告知结束。不能在用户操作电脑时继续运行。

这三个例子使用自有 Win32 fixture。模式 3 仍受网络延迟及远端屏幕边界约束；系统接管后的本机移动不逐帧等待网络。第三方 APP、标签页分离、Snap、跨屏 DPI 与原生缩放仍需要另行验收。无边框 APP 的真实非客户区可能与窗口样式推算值不同，当前视口会报告约束后的实际大小，精确适配需继续完善。

### 三种需要区分的行为

| APP 行为 | 可以观察到的信息 | 建议处理 |
| --- | --- | --- |
| 自绘标题区域返回 `HTCAPTION`，由 Windows 移动 | 命中测试、系统移动开始/结束事件、`GUI_INMOVESIZE` | 可以进入本机窗口拖动 |
| 命中仍为 `HTCLIENT`，APP 在按下后调用系统移动 | 按下前无法仅凭命中测试确定；操作后有系统移动事件 | 先送原始输入，再根据实际系统状态协商接管 |
| APP 自己处理按下/移动并调用 `SetWindowPos` | 通常只有捕获和位置变化，没有系统移动事务 | 保留原始拖动和固定坐标锚点；不能仅凭位置变化就强行接管 |

Electron 官方的 [`app-region: drag` / `no-drag`](https://www.electronjs.org/docs/latest/tutorial/custom-window-interactions) 说明了自绘区域与可交互控件的区别。Qt 的 [`startSystemMove`](https://doc.qt.io/qt-6/qwindow.html#startSystemMove) 则说明系统拖动可以由 APP 在处理普通输入之后发起；其 [Windows 实现](https://github.com/qt/qtbase/blob/dev/src/plugins/platforms/windows/qwindowswindow.cpp) 使用释放 capture 和发布系统命令。本轮没有运行 Electron/Qt 成品 APP，不能把机制实验当作这两类 APP 已通过。

[`WM_NCHITTEST`](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-nchittest) 是针对一个屏幕坐标的查询，不提供整张可拖动区域地图；结果还可能随布局、缩放和鼠标状态改变。命中结果可以作为提示，但不适合逐帧扫描整窗或长期缓存。查询走工作线程并使用有失败上限的 [`SendMessageTimeout`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendmessagetimeoutw)，避免目标 APP 挂起时卡住客户端 UI。不能假定所有 APP 的命中处理都是无副作用的。

### 接入前确认的冲突

1. 原先 `refresh_geometry` 在任何几何变化后释放持键/按压并重建采集，客户端也因画面身份改变而取消 capture。v13 对活动手势中的纯平移保留采集与输入，其余布局变化继续受屏障保护。
2. 原先根据不断变化的客户区原点生成鼠标坐标，直接放开几何限制会重复叠加位移。独立实验复现了 60 px 意图变成 120 px；v13 使用按下时的固定屏幕锚点。
3. 原先协议只有无符号图内坐标，无法表达窗外连续拖动。v13 增加带手势 ID 的有符号累计位移；持续输入仍受目标 capture、输入桌面和实际屏幕范围约束。
4. v13 订阅 `EVENT_SYSTEM_MOVESIZESTART/END`，并核对 `GUI_INMOVESIZE` 和 `hwndMoveSize`。不能仅依赖 capture：原生实验中进入系统循环后 capture 曾暂时为 0。

### Rust 原生实验

`examples/frameless_drag_probe.rs` 只允许在 `ANYREMOTE-LAB` 运行。它创建没有系统标题栏的 Win32 窗口，提供上述三种拖动实现和不可拖动区域，使用真实 `SendInput`，记录窗口矩形、WndProc 消息、WinEvent 和 GUI 线程状态。测试用的 WinEvent observer 与 fixture 在同一进程，以 `WINEVENT_OUTOFCONTEXT` 投递；没有注入第三方进程，也没有通过 Hyper-V 键鼠接口操作提示。生产 host 的跨进程观察链路仍需接入验收。

| 实验 | 结果 |
| --- | --- |
| `HTCAPTION` + 固定起点，依次移动至 20/40/60 px | 最终移动 60 px，系统开始/结束事件各 1 次 |
| `HTCLIENT` 后由 APP 发起系统移动 | 同样移动 60 px，系统开始/结束事件各 1 次 |
| APP 自己 `SetWindowPos` + 固定起点 | 移动 60 px，系统开始/结束事件均为 0 |
| 系统拖动、APP 自行移动分别使用不断更新的窗口原点 | 两者都移动 120 px，确认重复计算问题；这是预期复现缺陷，不是正确产品行为 |
| 系统进入拖动，期间不移动远端鼠标，随后松开 | 窗口保持原位置，系统循环正常结束 |
| 系统拖动 60 px 后 Escape，再释放左键 | 回到初始矩形，无 capture 或移动循环残留 |
| 右下角原生命中及缩放 | 命中 `HTBOTTOMRIGHT`，向右移动 60 px 后宽度增加 60 px，位置不变 |
| 三种实现中的不可拖动区域 | 均为普通点击，窗口不移动，也不进入系统循环 |

最终一轮在 192 DPI 下保持同一测试窗口 PID 7612 / HWND 2556874，共 11 个场景符合预期。完整数据见 [原生实验报告](../artifacts/frameless-drag/ecaf860743cb42bf929c10f8ac804fff/report.json)。报告内的 `passed` 表示符合该实验预期，包含复现错误映射的两个对照组。实验进程已退出，临时计划任务已删除，原文本 APP 仍存活。正常路径由消息/条件变量唤醒；仅保留事件缺失、挂起和实验失控的失败期限，没有固定 sleep 或周期轮询。

复跑命令如下，前提是专用 VM 控制器可用、实验账号已拥有可交互会话。工具会在客机短暂激活自己的测试窗口：

```powershell
cargo build --locked --example frameless_drag_probe --target-dir target/checkpoint-v12
./scripts/Invoke-LabFramelessProbe.ps1
```

### 建议的协议和坐标处理

微软 [RAIL 本机移动/缩放流程](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/348a2e91-3ea5-415d-ad67-348d96c3f1bd) 采用“远端开始 → 客户端本机处理 → 结束同步 → 远端确认”的过程。可以借鉴操作所有权的交接，继续使用 AnyRemote 自己的协议；不需要接入 RDP。RAIL 会同步其远端窗口位置，而本项目倾向让远端窗口留在虚拟屏内，因此不能直接照搬坐标同步语义。

建议先实现以下状态流，再做预测或缓存优化：

1. **原始按下。** 记录 `gesture_id`、目标窗口身份、按下时的画面代际、客户端屏幕坐标、远端坐标和缩放比例。普通输入路径保持现有按下/移动/松开语义。
2. **远端确认。** 订阅系统移动开始/结束事件，以 [`GetGUIThreadInfo`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-guithreadinfo) 的移动状态/窗口身份交叉核对，再发送与该手势绑定的开始通知。命中是 `HTCLIENT` 时也有机会识别后续系统行为。开始事件只说明进入移动或缩放，不携带边角类型；缩放方向还需可信命中或额外证据，不能凭事件编号猜测。
3. **客户端接管。** 只有同一手势仍按住且前台/连接有效时，才交给本机窗口管理器移动承载窗口。后续每一帧本机窗口移动不等待网络。远端鼠标可以留在初始锚点，APP 保持原地；上面的 stationary 场景只验证了这一步所需的远端条件，尚未验证完整本机接管。开始通知晚于松开时必须收尾，不能补造一次新的按下。
4. **结束与取消。** 使用带手势身份的结束/取消通知，远端仅释放该连接拥有的按压；Escape、失焦、断连、窗口销毁和乱序旧消息都必须有明确状态转移。本机窗口位置与远端虚拟屏位置独立。尺寸/DPI 改变才进入现有视口适配及新帧屏障；远端实际接受的约束尺寸需要回报。

未被本机接管的原始拖动应使用固定锚点：`remote_screen = remote_down + (client_screen_now - client_screen_down) × scale_at_down`。这里的客户端坐标必须是屏幕坐标，不能随着本机窗口移动而重新以其客户区为原点。拖动位移使用有符号数/足够精度；按下后的原目标 capture/系统循环允许合法的窗外轨迹，仍要核验实际屏幕范围和目标身份。虚拟屏边缘也有物理边界，不能承诺无限拖动；需要本机接管，或在明确结束后重新安置远端窗口。

几何状态应区分纯平移与内容布局/DPI/表面变化。纯平移仍需更新屏幕原点和验证绑定，但不应自动释放当前合法的拖动，也不应让一次按键因为窗口移动而丢失。尺寸/DPI/目标变化继续保留新帧屏障。不能直接删除现有代际检查：普通点击、跨 DPI、窗口句柄复用及 A→B→A 的旧消息仍必须拒绝。

### 实现顺序与未验证边界

标准系统移动接管、手势身份和未接管路径的固定锚点已在 v13 打通。后续验证缩放约束、跨客户端 DPI 的手势重定基准和第三方 APP。

完全由 APP 编写的拖动、标签页拖出新窗口、owned popup、透明区域点击穿透和自绘最大化按钮没有统一的外部语义接口。仅凭窗口在鼠标按住时发生位置变化，无法可靠排除 APP 动画或布局调整；应先保证原始输入可用，必要时再增加应用/框架适配。双击标题栏、Snap、最大化后拖动还原、跨 DPI 显示器、拖动时断连，以及第三方 Electron/Qt/WinUI APP，均未在本轮覆盖。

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
