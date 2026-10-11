# 任务栏预览面板的画面转发

2026-10-11，在专用 Windows 11 VM 中验证：把远端原生任务栏预览面板捕获为像素，经 QUIC 传到 Host，再把点击传回远端 Shell。已拿到红、绿、蓝三个原生标签预览，并通过同一链路选择绿色标签、关闭蓝色标签。源程序日志确认执行了对应动作。

实现位于独立、MIT、`publish=false` 的 [shell-preview 实验](../experiments/shell-preview/README.md)。它复用正式仓库的 `anyremote-capture`，尚未接入完整产品客户端。本轮“画面转发”使用逐帧 LZ4 无损压缩，没有接入 H.264 等视频编码器。

最新客户端已改为默认最小化启动，通过本机任务栏图标 **AnyRemote - Taskbar Video Preview** 的悬停打开预览。下文原有 Host 截图属于上一轮独立大窗口展示；新增悬停浮层及自有按钮控制已通过 VM 内的记录图像 UI 验证，真实 Host 用户验收尚待完成。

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

客户端默认最小化，任务栏图标标题是 **AnyRemote - Taskbar Video Preview**。从按钮移入浮层时，中间的连接区域保持展开；移出按钮、浮层和连接区域，外部点击，或者实际前台窗口变化时，客户端收起面板并发送取消。主窗口保留只读画面、状态和操作提示，不再转发主窗内的鼠标输入，原来的 **Open preview** 按钮已移除。目前限定主显示器的底部任务栏，未验证副任务栏、竖向任务栏及自动隐藏。

当前 8 项单元测试和全部 targets 的严格 Clippy 检查通过，但它们不替代任务栏实际交互验证。新增 [`examples/hover_fixture.rs`](../experiments/shell-preview/examples/hover_fixture.rs) 只允许在 `ANYREMOTE-LAB` 中运行：读取已经保存的面板 BMP，在客户端请求打开时发布这张图像，记录命令。它不建立源端连接，也不对真实源窗口执行动作，目的是隔离“源端与客户端在同一桌面，源移动鼠标反过来打断本机悬停”的反馈。该 fixture 只能证明本机悬停、收起和按钮处理，不能证明新一轮真实采集、QUIC 或远端标签激活／关闭。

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

单条 QUIC 连接内使用一条双向可靠流。服务端使用本轮自签证书，客户端只信任指定证书；随机 token 用于取得控制权，服务端同一时刻只允许一个控制者。部署不向系统证书库安装信任。

下行包含 surface 身份、generation、源屏幕物理坐标、帧尺寸和 WGC 时间戳，以及独立 LZ4 压缩的 BGRA8。JSON 长度、像素尺寸及解压后长度都有边界检查。采集与发送之间用 latest-value 槽，正在等待上一次传输时可以替换尚未发送的帧；已经交给 QUIC 的可靠字节仍需交付。因此本次功能闭环不能证明弱网无积压，也没有得出帧率、码率或端到端延迟指标。

上行传预览打开、指针移动、左键按下／释放和取消。客户端按显示区域把坐标映射到源物理像素；服务端校验 generation、窗口归属、当前位置和遮挡关系，再注入到远端会话。XAML 的完全透明像素不能开始点击手势。按钮事件保留边沿，相邻移动可合并；取消有独立状态，不依赖输入队列剩余容量。按住后移出面板仍保留有符号坐标，先移到释放位置再松开，避免把已取消的关闭手势变成原位置的一次点击。

WinEvent、WGC 帧通知和消息循环驱动状态与刷新，没有新增周期采样定时器。Shell 自己的悬停与动画仍由 Shell 决定。QUIC keepalive、空闲和握手期限用于连接存活及失败检测，不是帧调度。

诊断 `probe` 的 `--observe-ms` 在打开和点击后保留一段有界观察时间，让 Shell 完成动画或处理输入，再读取源 APP 的独立日志。输入注入确认只证明输入已提交，不能当成 Shell 已执行任务。`--hold-until-stopped` 用于保持按住状态验证停止清理；这些等待只在验收程序中使用。

## 运行入口

前提是专用 `ANYREMOTE-LAB` VM 管理通道在线，并且目标 APP 已在普通用户会话 1 中发布任务栏组。启动脚本不代为创建目标 APP，也不会关闭其他实验的窗口。

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Build
```

客户端默认最小化。将鼠标停在任务栏中的 **AnyRemote - Taskbar Video Preview** 图标，再移入浮层点击远端面板的缩略图或关闭按钮；移出上述区域可收起。标签关闭是源 APP 的真实动作；若之前已关闭一项，后续显示两项属于当前源状态。新入口的 VM UI 验证已通过，真实 Host 用户验收尚待完成，不沿用上一轮独立窗口的验收结论。

可用 `-AppId 'Appid: <identity>'` 选择其他任务栏按钮；默认连接 `192.168.42.2:48765`。`-NoClient` 只部署源助手。每次新部署生成独立目录与凭据，记录在 `artifacts/shell-preview-20261011/demo.json` 及本轮 `run.json`；证书和 token 路径从记录读取，不应写入提交。

关闭客户端后保留源助手；重新打开客户端或停止本轮部署使用：

```powershell
./experiments/shell-preview/Start-Demo.ps1 -Reopen
./experiments/shell-preview/Start-Demo.ps1 -Stop
```

`-Reopen` 使用已记录的运行实例。`-Stop` 先核对 PID、创建时间和完整路径，再向该轮唯一命名事件发送停止请求；源助手在输入线程上取消手势、释放采集资源，写入并刷新 `shutdown_complete pressed=false` 后退出。启动脚本对仍存活的源进程等待最多 10 秒，并核对这条确认；超时或确认缺失则保留本轮现场，不强杀源助手，也不继续删除其凭据和防火墙规则。

确认退出后，脚本删除本轮限定程序／UDP 端口／Host 地址的 VM 防火墙规则及两端密钥、token，保留日志和公开证书。可用 `-Record <path>` 选择具体一轮。管理通道只负责部署和回收，交互数据走直接 QUIC。

## 能力边界

- 这条路线传的是已经显示在远端桌面的 Shell 面板。它不要求读取标签初始发布历史，也不要求注入源 APP 或 Explorer；但隐藏的虚拟标签仍不因此获得独立可采集表面。
- 本轮源是传统 `RegisterTab` 的自有三标签 fixture。现代 Edge 标签、Jump List、普通 APP 菜单和 UAC 没有因为这次成功而自动成为已验证项。传统标签的结构化采集和 Host 原生镜像另见 [标签报告](taskbar-tabs.md)。
- 发现逻辑目前针对主 `Shell_TrayWnd`、底部任务栏和按钮附近的有界面板，依赖本轮 Windows 的 Shell 类名及 alpha 表现。多显示器、副任务栏、自动隐藏、多个同时出现的 Shell 弹层和不同缩放组合未完成验证。
- 输入使用远端会话的真实指针，需要该远端桌面的交互独占。它不是让多个客户端同时拥有各自独立的 Shell 悬停状态；锁屏和安全桌面也不在这个普通用户助手的范围内。
- Host 当前实现任务栏按钮悬停触发的应用自有透明浮层，没有注册 Host 原生任务栏标签，也没有把视频注入 Explorer 原生面板。本地按钮使用自己的还原／前置／最小化及系统菜单逻辑；Jump List、Shift／中键新建实例和任务栏拖动排序不支持，不能视为完整产品级任务栏集成。
