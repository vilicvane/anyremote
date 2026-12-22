# Windows 端真实场景试用与回归用例清单

> 本文档是 AnyRemote Windows 正式版的**活试用用例库**（living dogfooding matrix）。
> **维护原则**：
> 1. 每次收到用户反馈或新功能合入时，必须先审视“此前试用链路为什么漏掉了这个问题”，补齐对应盲区，并在**同一交互链路的相关分支**主动扩展探索性试用用例。
> 2. 所有试用都必须在双虚拟机（`ANYREMOTE-UI2` ↔ `ANYREMOTE-A9457`）或真实隔离环境中执行，**不得**向本机物理工作站注入输入或抢焦点；所有视觉类问题必须截图目视确认。
> 3. 完成修复与验收后同步更新本文件对应条目状态与发现日期。

---

## 一、历史用户反馈 → 盲区复盘映射表

| 编号 | 用户反馈 | 当时试用链路盲区 | 扩展后的相关链路探索范围 |
| --- | --- | --- | --- |
| F1 | 映射的 Terminal 窗口只能拖动一小段距离 | 仅测了普通 Win32 标题栏短距拖动，未测自绘标题栏跨距/快速拖动与源窗协调 | 自绘标题栏（Terminal / Notepad / Explorer / VS Code）长距离拖动、跨屏拖动、快速甩动 |
| F2 | Notepad 标签页拖动无反馈 | 未测试标签页撕出/重组及跨窗口源拖拽反馈 | Notepad / Explorer / Edge / VS Code 标签页拖出与重组、文件跨映射窗口拖拽 |
| F3 | 搜索应用列表闪烁、图标加载不稳定、映射窗口建立慢 | 未做高频连续输入搜索、冷启动图标全量加载、以及“点击启动 → 首帧呈现”体感耗时观测 | 连续快速键入/退格搜索、重复开关启动器、多图标并发现象、冷热启动首帧延迟 |
| F4 | Explorer 新建文本文件后双击打开无反应 | 仅用启动器直接打开应用，未以真实用户路径在 Explorer 中创建并双击打开关联应用 | Explorer 右键菜单新建/重命名/打开、关联外部应用拉起与自动映射、父子/关联窗口生命周期 |
| F5 | 任务栏多窗口图标未按应用合并 | 只测了单窗口，未开同一应用的 2+ 个独立窗口观察 Windows 任务栏分组 | 同一应用多窗口（Notepad×2、Explorer×2、VS Code×2）任务栏合并、切换与单窗关闭 |
| F6 | 输入法失效（Notepad / Explorer 地址栏 / 搜索框 / 文件重命名） | 仅验证了单线程经典编辑器，未覆盖多线程（Notepad `RichEditD2DPT`）、WinUI 3 / XAML Islands（Explorer 地址栏/搜索框）、Win32 子控件 `Edit`（`F2` 重命名）、以及候选框相对坐标是否落回屏幕右下角 | Notepad 正文 / `Ctrl+F` 查找 / `Ctrl+S` 保存对话框、Explorer 地址栏 / 搜索框 / `F2` 重命名、Windows Terminal、VS Code（正文/命令面板/终端）、Edge（地址栏/网页输入/密码框拦截）、中英文切换与选区替换 |
| F7 | 窗口未获焦时鼠标移动/滚轮未传递 | 仅在窗口激活聚焦状态下移动鼠标，未测背景窗口悬停与背景滚轮 | 未聚焦映射窗口的悬停高亮、未聚焦滚轮（垂直/水平/高精度小数增量）、未聚焦右键菜单、未聚焦直接双击 |
| F8 | FancyZones 贴边卡“远端布局未确认”、底部裁切、超宽屏任务栏缩略图黑边 | 仅在标准 16:9 尺寸下等待数秒后再缓慢拖动缩放，未测新窗刚开即贴边、快速连续缩放、超宽屏/窄长极端比例及任务栏缩略图实拍 | 新开窗口瞬间 FancyZones 贴边、连续快速贴边、最大化↔还原↔最小化↔还原、极端宽高比任务栏缩略图目视检查 |
| F9 | 鼠标光标形状未同步 | 从未断言不同区域/控件/窗口切换下的本地 `GetCursorInfo` | 聚焦与未聚焦悬停下的 `IDC_IBEAM` / `IDC_ARROW` / `IDC_HAND` / `IDC_SIZEWE` / `IDC_SIZENS` / 自定义光标、新建映射窗口首帧光标继承、移出到本机桌面后光标即时还原 |
| F10 | 触控板快速双击打开不稳定、新开文本文件分辨率错位 | 自动化脚本仅用慢速单点鼠标点击，未模拟触控板快速双击、微移容差、悬停提示闪现打断，以及窗口初建期间的外部自动贴边竞态 | 触控板 50–200ms 快速双击与三击选行、带文件悬停提示（tooltip）的聚焦/未聚焦双击、触控板双指高精度小数滚轮（`delta < 120`）与水平滚动 |
| F11 | 映射窗口上边缘边框偏粗（双层边框） | 未将映射窗口四边边框与原生 Win11 窗口做像素级放大对比 | 自绘标题栏窗口（Notepad / Explorer / Terminal / VS Code / Edge）与系统标题栏窗口的上下左右 4 边边框一致性、顶部 1–4px 拖动缩放（`HTTOP`）与标签点击不冲突 |
| F12 | Explorer 右键“在终端中打开”后点击终端窗口立刻消失（`InputHost.dll` `0xc0000409` 崩溃） | 未覆盖外部右键菜单拉起的 WinUI 3 / XAML Islands 应用在 `InputSite` 获焦状态下被点击附着文本服务的路径 | Explorer 右键“在终端中打开”后点击/输入/关闭；在 Explorer 搜索框 / Notepad 查找栏等 `InputSite` 获焦状态切出再切回（确保永不对 `InputHost.dll` 子类化导致进程崩溃） |
| F13 | 禁用映射窗口视频缩放、改为远端驱动实时 resize，并消除 PowerToys FancyZones 打开时的缩放闪烁 | 此前仅检查 resize 结束后的最终分辨率，未检查拖拽过程与外部瞬间贴边期间的视频拉伸/居中黑边跳动 | 映射窗口严格 1:1 左上角对齐裁切（零 `viewport::fit` 拉伸）、手动拖边框实时远端驱动 resize（含最小尺寸 clamp 松手回正）、后台停靠窗外部改尺寸后保持 1:1 及点击即刻收敛、独立桌面模式仍保留自适应缩放 |
| F14 | 拖边框时本地容器明显比内容跟手、且静止时窗口圆角处可见黑色背景三角 | 此前仅用原生 `SC_SIZE` 模态循环检验拖完结果，未在**拖动按住中途**抓帧比对容器与视频是否同步，也未在本地窗口被 PowerToys FancyZones 设为 `DWMWCP_DONOTROUND` 直角（而远端仍为圆角）的状态下放大检查四角 | 纯远端驱动同步更新（拖边框期间按住中途截图核验 `container == content` 零黑缝、左/上边框对侧锚定、低于最小宽度零越界零弹跳、`Esc` 中途取消回原尺寸、未聚焦停靠窗直接拖边框）、远端捕获期 `CornerSquareGuard`（`DWMWCP_DONOTROUND`）与本地直角/圆角 6× 放大核验及取消映射自动还原 |
| F15 | 映射窗口菜单上没有“取消映射” | 此前仅在 `GetSystemMenu` 追加了 `UNMAP_COMMAND` 并测了任务栏预览右键菜单，未测试现代 Win11 自绘标题栏应用（Explorer / Notepad / Terminal / VS Code）的**标题栏右键**与 **`Alt+Space`**，导致两者直接透传到远端打开无“取消映射”的远端系统菜单 | 自绘标题栏空白处右键（Explorer `TITLE_BAR_SCAFFOLDING_WINDOW_CLASS`、Notepad、VS Code、Terminal）与 `Alt+Space` 统一弹出本地系统菜单（含“取消映射”），同时确保右键标签页/搜索框仍正常打开远端应用自身上下文菜单，并核验点击“取消映射”仅本地解除而不关闭远端应用 |
| F16 | 未获取焦点时鼠标光标形状似乎未同步 | 此前仅用经典 Win32/Notepad 连续多步移动测过未聚焦悬停，未在 Electron / Chromium（VS Code）与 WinUI 3 上测**单次移入即停**时的光标收敛，且未发现 `hover_in_flight` 在 `ServerEvent::Error` 下可能死锁 | 在 Host 指针输入后增加有界两段收敛采样（`+16ms` / `+48ms` 后归零休眠）捕获异步 `SetCursor`，修复 `hover_in_flight` 错误清理与非前台窗口悬停回退，在 VS Code（编辑区 `IBeam` / 按钮 `Hand` / 标题栏 `Arrow`）聚焦与未聚焦单步移动下验证零滞后同步 |
| F17 | 任务栏右键菜单尚不支持“取消映射” | 此前仅测了窗口标题栏与任务栏缩略图右键系统菜单（`GetSystemMenu`），未覆盖右键点击 Win11 任务栏应用图标弹出的 Jump List 菜单 | 为每个映射应用/桌面 AUMID 动态维护 `ICustomDestinationList` 用户任务（单窗显示“取消映射”，同组多窗显示“取消映射全部窗口”与逐窗条目），经单实例参数静默解除映射且不弹出启动器，并在最后窗口关闭与进程退出时调用 `DeleteList` 清理 |
| F18 | 启动窗口会被 PowerToys FancyZones 自动对齐到区域左上角（及后续深色模式白色边框回归） | 此前未核查启动器 `GWL_EXSTYLE` 导致 FancyZones 自动贴边；首版修复曾改写 `GWL_STYLE` 为 `WS_POPUP`，在浅色模式测试 VM 上因白底掩盖而漏掉了深色模式下 `tao` `WM_NCCALCSIZE` 8px 非客户区白边与标题文字残影 | 保持 `GWL_STYLE` 由 `tao` 完整管理（不破坏 DWM 透明阴影与 `WM_NCCALCSIZE` 边距），仅通过 `WM_STYLECHANGING` 子类将搜索面板 `GWL_EXSTYLE` 设为 `WS_EX_TOOLWINDOW`（移除 `WS_EX_APPWINDOW`）并在**深色与浅色双主题**截图核验四边无白边；设置页恢复普通 `WS_EX_APPWINDOW` 窗口 |
| F19 | 点击“将会话管理权限还给远端”后客户端持续重连且连不上 | 此前仅用单元测试验证过 `ReturnLocal` 协议，未在双 VM 实机服务环境下端到端点击归还控制权并观察 `AnyRemoteServer` `DirectoryWatch` 与 `windows-session-host` 写 `journal.json` 并发竞态及客户端断连后重连状态机 | 端到端实测“归还控制权 → `windows-session-host` 完整恢复控制台（`journal.json` 无 `0x80070005` 共享冲突、`qwinsta` 回到 `console Active`）→ `AnyRemoteServer` 收敛到 `pausedLocalTakeover`（异常 `Pending`/协调进程退出自动 `Recover` 与恢复）→ 客户端停止自动重连并展示明确离线说明 → 远端重新待命后点击手动重连恢复正常” |
| F20 | `Shift + 拖动` 贴边到 PowerToys FancyZones 在 VS Code 上不生效（同时明确避免应用/环境专属补丁） | 此前仅测过 Notepad 这类根窗直接返回 `HTCAPTION` 的应用与“先拖后按 `Shift`”路径，未测“先按 `Shift` 再按下左键拖动（`Shift+Drag`）”修饰键门控，也未测 VS Code / Explorer 这类子窗口承载自绘标题栏的应用在拖动时走 `SetWindowPos` 投影而非本地原生 `WM_NCLBUTTONDOWN(HTCAPTION)` 移动循环（不触发 `EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND`） | 以纯通用 Win32 机制覆盖根窗与子窗自绘标题栏应用（VS Code / File Explorer / Notepad），实测 `Shift+Drag` 与 `Drag+Shift` 两种顺序均能通过 `SetWinEventHook` 触发本机原生 `EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND` 且零残键/误劫持标签与控件 |
| F21 | `Shift + 拖动` VS Code 贴入 FancyZones 满高格子后底部回缩留出约 14–16px 间隔；且最大化窗口拖动只能还原，无法一步还原并拖动 | 此前仅在 `EVENT_SYSTEM_MOVESIZEEND` 测了位移未测满高贴边后 `accept_native_size -> outer_for_client` 减去隐形 DWM 边框导致的底边回缩（尤其在 200% DPI / 奇数宽度取整触发 `accept_native_size` 及非 twin 分支未调 `fit_for_invisible_frame` 时），也未测最大化态拖拽子窗自绘标题栏时 `original.maximized` 阻断 `caption_drag` 交接 | 全链路实测 1) `Shift+Drag` 后于 `EVENT_SYSTEM_MOVESIZEEND` 贴入满高奇数宽格子（`959 x workH`）并静置等待 `SetWindowViewport` + `accept_native_size` 收敛，断言 `DWMWA_EXTENDED_FRAME_BOUNDS.bottom == rcWork.bottom`（`bottomGap == 0`）；2) 覆盖 VS Code / File Explorer / Notepad 最大化态一步拖移还原，断言单次拖拽内完成 `IsZoomed: True -> False`、按抓取比例锚定指针并触发原生 `EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND` |
| F22 | 映射 VS Code 后窗口不会自动跳到最前面（顺带暴露最大化远端窗口打开 12s 首帧超时死锁） | 此前映射打开验证未覆盖三类真实并发路径：1) PowerToys FancyZones 监听 `EVENT_OBJECT_SHOW` 立刻 `SetWindowPos` 改尺寸或最大化 `sync_window_modes` 触发首帧后视口重协商（`generation 1 -> 2 Pending`），导致 `focus_presented_window` 严格比对 `ready_generation() == Some(receipt.generation)` 误判“画面已变化”；2) 最大化窗口首帧期间 `Event::Viewport` 在 `modes.blocks_input()` 写入 `self.viewport.deferred` 永久锁死 `Presentation::Wait` 形成 12s 超时循环死锁；3) `show_mapping` 仅调用 `SetForegroundWindow` 且 `OpenReceipt::focus` 未识别 launcher 所属弹窗（`GA_ROOTOWNER`） | 覆盖全部 7 种映射前置路径：普通窗 / FancyZones `EVENT_OBJECT_SHOW -> SetWindowPos` 竞态 / 直接 CDP `open_mapped_window -> SetWindowPos -> focus_presented_window` / 最大化 VS Code / 最大化 Edge / 最小化恢复 / 已映射窗口被本地窗口遮挡后再次映射，全部在 `<2s` 内自动前置且零超时 |
| F23 | Microsoft Edge 标签页无法拖拽出标签栏形成新窗口 | 此前标签页拖拽仅测过 Notepad 等同步单阶段模式，未测试 Chromium/Edge 两阶段同线程兄弟窗口交接（`ReleaseCapture` → 新建并前置兄弟窗 `W2`（`Pending`）→ `WM_SYSCOMMAND(SC_MOVE)` 进入 `GUI_INMOVESIZE`（`Active`））、向上拖出窗外期间的 `workspace_drag` 预写捕获切换、以及**窗口已打开 TSF 文本租约（真实浏览点击后必现）**时 `observe_text()` / `poll_text()` 见 `!foreground` 误调 `release_view()` 中断拖拽，且客户端 `tick_parked()` 在拖拽期间自动前置新映射窗抢走本地捕获 | 全链路以纯通用 Win32 机制实测**已激活输入焦点（TSF 租约打开）**下的 Edge 三种标签拖出模式：最大化向下拖出、普通态向上拖出至空白桌面、普通态持续向下拖出（3/3 均稳定创建并跟随拖出新窗口、落位后自动映射并前置，且原窗口与新窗口几何像素级对齐），同时回归验证最大化 VS Code 一步还原拖动无退化 |
| F24 | 鼠标点击启动器映射 Edge 时窗口仍未自动跳到最前面 | 此前前置验收全部使用键盘（输入搜索词 + `Enter`）或直接 CDP 调用，漏掉了**鼠标点击启动器行后、在首帧 200–800ms 加载期间指针轻微漂移悬停到相邻行**的真实操作：`launcher.tsx` 的 `onPointerMove -> selectResult` 误递增 `interaction.current++` 取消待执行的 `opened.focus()`；且 `presentation.rs::Observation::result()` 仍调用严格 `ready()` 而非 `last_ready_generation`，使 `present_target()` 二次复核时遭遇 FancyZones 竞态也会提前退出 | 覆盖真实鼠标点击启动器映射 + 首帧等待期间立即漂移悬停相邻行（普通新开、最大化 + FancyZones `EVENT_OBJECT_SHOW -> SetWindowPos` 竞态、以及被本地应用遮挡的已映射窗口），全部在 `~286–639ms`（冷启 `<3.5s`）内自动前置且启动器自动收起 |
| F25 | Edge 标签页拖动完成度差：拖出中途无可视化浮窗、超过 ~1s 高频拖动突然中断、跨同应用双窗口标签栏拖入及拖出再回插原窗异常 | 此前仅用短距（<1s）单窗口拖动并在**松手后**核查最终窗口数，存在四大盲区：1) 未在**按住鼠标拖动中途**截屏查验新窗 `W2` 是否立即可见并实时跟手（客户端 `client.rs` 阻塞了拖拽中的 `related.advance`，且 host 媒体管线 `media_worker/media_stream/window_stream` 以 `position_revision` 丢弃了平移中的被动视图帧）；2) 未做 **>2.5s 连续 85Hz 高频拖动**压力测试（`runtime.rs` 逐移动同步 `observe()` 撞上 `W2` 自身的 `LOCATIONCHANGE` 致 1s `held motion deadline expired`）；3) 未测 **2 个同线程 Edge 窗口间拖入标签栏**（目标窗仅持 `SetCapture` 而无 `GUI_INMOVESIZE`，卡死 `Pending` 800ms 后 `scope changed` 中断）；4) 未测 **拖出 → 移动 → 拉回原窗标签栏回插 → 滑动 → 松手**（`workspace_drag.rs` 预写 `StateChanged` 误释放及 `retire/commit_window_attach` 对被动视图调用 `advance_input_scene`） | 每次标签拖出验证必须包含**按住中途多时间点实时坐标与截图目视核验**：1) 普通态 >3.4s 85Hz 连续长距拖动（中途 `W2` 浮于 `W1` 上方多检查点连续跟手、松手前置像素一致）；2) 最大化态拖出（`W2` 实时浮于最大化 `W1` 上方）；3) 拖出半透明浮窗 → 拖回原窗标签栏回插（`W2` 立即消失、标签完整归位并可继续沿标签栏滑动后松手，0 拒绝）；4) 跨双 Edge 窗口标签栏拖入并滑行 >1s 松手（标签由左窗迁至右窗、右窗自动前置）；5) 向上拖出至空白桌面；全程 `host.stderr.log` 强断言 0 异常（含 0 `held_motion_rejected`） |
| F26 | 实体机复测标签拖出仍不稳定、单标签时无法拖拽整个窗口（用户要求从第一性原理统一架构根治，拒绝打补丁） | 此前自动化用例存在 4 个贴近人类真实操作的盲区：1) **从未测试单标签浏览器窗口拖动**（普通态、最大化态、及单标签拖入第二窗口合并：单标签拖移直接平移主根窗 `W1`，既可走 `GUI_INMOVESIZE` 也可走应用自驱 `SetWindowPos + SetCapture`，原先仅模型化了 `Sibling` 交接而直接以 `source placement changed` 拒绝对主根窗本身的客户区平移，且 `observe_resize` 与最大化 `follow_root == false` 冲突、`bind_frame` 平移时未同步平移 `capture_origin` 致客户端裁剪框漂移提前 `Follow::End`）；2) **自动化 80ms 瞬按绕过了人类 ~500–900ms 悬停触发的标签预览弹窗**（非激活 owned popup `WS_EX_NOACTIVATE` 出现/消失或浮于向下拖出轨迹上触发 `window family changed since the presented mapping` / `an owned surface covers the root`）；3) **未做连续多轮快速撕出→回插压测**（短命窗口关闭撞上 `track_read_only` `InvalidTarget` 或 WGC `CreateForWindow` `E_INVALIDARG (0x80070057)`，未归类为 `SourceClosed`/`InvalidArgument` 场景失效而永久杀死媒体进程槽位 `idle media slot failed`）；4) **未彻底消除所有预写路径上的 `Error::StateChanged` 泄漏**（`source_capture.rs`、`workspace_drag.rs`、`prepare_pointer_move`、`layout_pixel` 并发移动 `StaleGeometry` 及 `root_gesture_scope` 读陈旧 `member.snapshot` / 单次 `thread_drag_owner` 均可能触发 `self.fail()` 中途中断拖拽） | 扩展 6 项第一性原理回归用例（S1–S6）：1) 人类悬停 550ms 后单标签普通态连续两次整窗拖动（验证中途实时跟手与两端像素级一致）；2) 单标签最大化态一步还原并拖拽（验证无 31px 黑边、不发 `WM_CANCELMODE`）；3) 单标签窗口拖入第二同应用窗口标签栏合并（验证中途即时合并 `count=2->1`）；4) 真实悬停 900ms 打开标签预览卡状态下直接向下穿越预览卡拖出新窗；5) 5 轮高频快速撕出→回插 + 第 6 轮拖出落位（强断言零 `idle media slot failed`）；6) 4.5s 280 步连续画圆压力拖动；同时全量回归 A1–A3、B1–B5 与最大化 VS Code 一步标题栏还原拖动（含 `EVENT_SYSTEM_MOVESIZESTART / END`） |
| F27 | 工作站 200% DPI（192 DPI）实机复测仍复现两项问题：多标签拖出中途偶发 `window changed during observation` 中断；单标签整窗拖动要么 `input ownership is being released`，要么 `thread_drag_release(source)` 成功后本地未跟手并把远端窗弹回原位 | 此前双 VM 自动化全部跑在 **96 DPI（100%）** 下，漏掉高 DPI 缩放（144 / 192 DPI）的真实系统行为与 4 处并发边界：1) 高 DPI 下 Chromium/Edge 单标签拖移首笔 `SetWindowPos` 会同时触发 DIP↔物理像素取整（宽/高变化 `+2px..+8px`，推进 `layout_revision`），导致 `classify_thread_drag`、`held_on_primary`、`Motion::observe`（在 `observe_resize == true` 常规点击下）、`handles_thread_drag`、`observed_source_translation` 与客户端 `source_drag.rs` 全部因 `layout_revision`/尺寸不等而拒收或弹回，且松手后未对 2–8px 远端尺寸漂移做空闲回正；2) `window_stream::hit_point` / `pointer` 仍按严格 `mapping_state()` 拒绝非激活悬停预览卡（`WS_EX_NOACTIVATE`）增删；3) 活动 `thread_drag` 期间若 `observe_with_gesture` 遇无关弹窗 `Closed`/`StaleTarget`、`refresh_family_with` 遇同线程/空前台瞬时 `Ok(None)`、`observe_text` 遇在途 `text_open`，或 `try_move_thread_drag` 强检源窗静止 `position_revision`/`input_revision` 都会引发不必要的队列等待或 `release_view()`；4) 短命窗在 `GetWindowInfo` 瞬间销毁返回 `ERROR_INVALID_WINDOW_HANDLE (0x80070578)` 未归类为 `Error::StaleTarget` | 在双 VM 分别于 **144 DPI（150%）** 与 **96 DPI（100%）** 双缩放档位执行完整回归（D7）：144 DPI 实测多标签撕出→回摆→再撕出、独立单标签 Edge 带 650ms 悬停预览卡连续 3 次整窗拖动（验证拖中 +1px DPI 取整不中断、两端零回弹、松手后 `child == cli` 自动回正）、单标签跨窗合并与最大化单标签一步拖移还原；96 DPI 全量回归 S1–S6（含 5 轮高频撕出/回插 0 `0x80070578` 媒体槽失效与 4.58s 280 步画圆）及最大化 VS Code 一步标题栏还原拖动（`START -> END`） |
| F28 | 工作站无法映射远端窗口（先报 `viewport observation timed out at Resizing(Some(192), 192)`，随后永久卡在 `远端尚未完成上一次窗口操作，请稍后重试。` / `CleanupPending`）；用户同时反馈长期在双 4K 200%、Surface（RDP 非常规/可变 DPI）与 Surface + VR Glasses（100% / 96 DPI）等不同显示拓扑间切换 | 此前试用全部在固定单一显示器缩放下运行，存在 4 处盲区：1) `AnyRemoteServer` 空闲循环每次重写 `service-status.json` 自触发 `DirectoryWatch` 形成 24/7 CPU/磁盘风暴；2) `native::placement::Before` 预写栅栏包含 `input_revision`，导致无关后台焦点/标题变更持续拒绝 `apply_resize_plan` 并在 8s 后报 `Resizing` 超时；3) 孪生屏模式（无每窗独立虚拟屏回滚）失败退役时 `PlacementModel` 死等 `Pending(Display)` DPI 回滚，且被应用钳制或拒收的异步还原缺少有界截止期，导致 `LeaseState::Releasing` 永久卡死 `CleanupPending`；4) 缺乏多显示器/混合 DPI/RDP 实时拓扑切换验收：未覆盖非标准 RDP DPI 吸附、Explorer 外部调整任务栏工作区、mid-`WM_DPICHANGED` 捕获错位、混合 DPI 双屏跨屏跳迁（`Stage::TwinHop`）、`WM_DISPLAYCHANGE` 离屏钳制及 RDP 重连瞬态 0 显示器容错 | 补齐 G1–G3 全链路回归：1) 5s 空闲态 `AnyRemoteServer` / `anyremote-windows-host` CPU 增量 `0 ms` 且 `service-status.json` 零抖动；2) 96 → 144 → 168 → 96 DPI 实时多窗（VS Code + Edge + File Explorer，含活跃与后台停靠窗）无缝 1:1 `Adapted` 切换；3) 混合 DPI 双屏（`DISPLAY2` 144 DPI + `DISPLAY1` 96 DPI）双向跨屏 `Stage::TwinHop` 实时 1:1 `Adapted` 切换与截图目视核验；4) 批量取消映射（`PreservedExternal` / `Restored`）后立刻快速重映射零 `CleanupPending`；5) 单元测试覆盖非标 RDP DPI 吸附、无显示器回滚退出、`WM_DISPLAYCHANGE` 离屏钳制（保留 24px 贴边隐形边框）与 `twin_monitor_for_origin` 匹配 |

---

## 二、核心试用用例矩阵（持续扩展）

### A. 应用启动、外壳集成与窗口生命周期
- [ ] **A1. 冷启动与首帧呈现**：通过启动器搜索并启动远端应用（Notepad、Explorer、VS Code、Terminal），核验无列表闪烁、图标完整、提示“已映射”与真实窗口呈现无明显空窗期。
- [x] **A2. Explorer 右键“在终端中打开”**（2026-12-19 双 VM 实测通过）：在远端 Explorer 文件夹空白处或文件夹条目右键 → 点击“在终端中打开” → Windows Terminal 弹出并映射 → **点击 Terminal 窗口不消失/不崩溃**（`Event Log` 零 `InputHost.dll` `0xc0000409` 崩溃）→ 正常输入命令（含中文 `echo 你好`）→ 关闭 Terminal 后 Explorer 保持可用。
- [x] **A3. `InputSite` 获焦切出再切回稳定性**（2026-12-19 双 VM 实测通过）：在 Explorer 搜索框 / 地址栏或 Notepad `Ctrl+F` 查找栏保持焦点（此时远端焦点位于 `InputSiteWindowClass` / `Windows.UI.Input.InputSite.WindowClass`）→ 切换到另一映射窗口 → 再点击切回原窗口，确认远端进程零崩溃且文本服务正常恢复。
- [ ] **A4. 同应用多窗口任务栏分组**：打开 2 个 Notepad 或 2 个 Explorer（`Ctrl+N`）→ 验证本机任务栏图标合并为同一组（与本地原生应用一致）→ 分别切换、独立缩放、关闭其中一个窗口不影响另一个。
- [ ] **A5. 模态对话框与公共文件对话框**：在 Notepad 按 `Ctrl+S` 打开“另存为”对话框（或 Explorer 右键“属性”）→ 确认对话框正常显示、可拖动、可输入中文文件名、取消/保存后焦点干净回到主窗口。
- [x] **A6. 映射窗口系统菜单“取消映射”全入口**（2026-12-20 双 VM 截图实测通过）：
  - 右键 Notepad / Explorer 自绘标题栏空白处弹出本地系统菜单（含“取消映射”），点击“取消映射”仅本地解除映射且远端应用保持存活；
  - 右键 Notepad 标签页仍正常弹出远端应用标签菜单（`New tab / Close tab / Close other tabs`），不被标题栏探测误劫持；
  - `Alt+Space` 与任务栏缩略图预览右键均弹出带“取消映射”的本地系统菜单；
  - PowerToys FancyZones 快捷键+拖动标题栏贴边保持正常可用。
- [x] **A7. 任务栏图标右键菜单（Jump List）“取消映射”**（2026-12-20 双 VM 截图与点击实测通过）：
  - 单窗口映射应用（Notepad）右键任务栏图标展示“取消映射”，点击后本地映射窗关闭、远端进程存活、启动器不误弹；
  - 同应用多窗口分组（Explorer ×2）右键任务栏图标展示“取消映射全部窗口”及各窗口独立“取消映射 · <标题>”条目，点击“取消映射全部窗口”后本组所有本机映射窗解除且远端保留。
- [x] **A8. 启动器搜索面板排除 FancyZones 且深/浅色模式边框无异常**（2026-12-20 双 VM 深色模式 1:1 裁切截图与样式探针实测通过）：
  - 搜索面板模式下保留 `tao` 原生 `GWL_STYLE`（`0x04CA0000`），仅通过 `WM_STYLECHANGING` 将 `GWL_EXSTYLE` 设为 `0x00000198`（`WS_EX_TOOLWINDOW | WS_EX_TOPMOST`，无 `WS_EX_APPWINDOW`），在深色模式与浅色模式下均为干净 1px 圆角阴影边框（零白色外框与标题文字残影），且原生排除 FancyZones、按当前指针显示器居中；
  - 切换到“管理远端 / 本机被控”页面自动恢复 `WS_EX_APPWINDOW` 普通窗口（非置顶），切回搜索后重新恢复浮层面板样式。
- [x] **A9. 远端系统托盘图标不叠右下角角标、悬浮标题标明远端来源**（2026-12-20 单元测试通过）：`tray_bridge.rs` 直接还原远端托盘图标原始 PNG（保留应用自身功能性状态角标），悬浮标题格式为 `<标题>（远端 · <远端名>）`（空标题回退 `远端托盘图标（<远端名>）`）。
- [x] **A10. 映射窗口自动前置与最大化窗口冷开无死锁**（2026-12-21 单元测试 + 双 VM 键盘与鼠标漂移全路径实测通过）：客户端与桌面端分别记录 `last_ready_generation`（`Target::Window` 在首帧就绪后的健康视口重协商期间持续可聚焦，仅在失败/退役/断连时撤销；`Observation::result()` 与 `focusable()` 统一按 `last_ready_generation` 判定，`Target::Display` 保持严格代次匹配）；`launcher.tsx` 区分被动指针悬停（`onPointerMove -> selectResult(id, false)` 不递增 `interaction.current`，不再误取消在途映射的自动前置）与显式键盘/点击改选；移除 `modes.blocks_input()` 期间向 `viewport.deferred` 的错误回写，根除最大化窗口打开 12s 首帧超时死锁；`viewer::show_mapping` 增加 `SetWindowPos(HWND_TOP)`、`BringWindowToTop` 与同进程 `AttachThreadInput` 前置兜底，`OpenReceipt::focus` 经 `GA_ROOTOWNER` 放行启动器子弹窗。双 VM 实测键盘与**真实鼠标点击+加载期悬停漂移相邻行**两种入口下的普通 VS Code/Edge、FancyZones `EVENT_OBJECT_SHOW -> SetWindowPos` 竞态、直接 CDP 竞态、最大化 VS Code/Edge、最小化恢复、以及被本地 Notepad 遮挡的已映射窗口全部即刻自动跳至最前且启动器收起。

### B. 文本输入与中文输入法（IME）全控件矩阵
> 每项均须同时验证：**1) 中文拼音预编辑/上屏正确；2) 本地候选框紧贴输入光标或输入框正下方（不得退回屏幕右下角）；3) 切回非编辑区或退出组合后物理快捷键正常。**
- [x] **B1. File Explorer 三大输入入口**（2026-12-19 双 VM 实测通过）：
  - 地址栏（点击空白处或 `Ctrl+L`）输入中文（`你好`），候选框紧贴地址栏正下方。
  - 搜索框（点击或 `Ctrl+F`）输入中文（`测试`），候选框紧贴搜索框正下方。
  - 文件重命名（选中文件按 `F2`）输入中文（`中文`），候选框紧贴重命名框。
- [ ] **B2. Windows 11 Notepad（多线程 `RichEditD2DPT` + WinUI 3 工具栏）**：
  - [x] 正文编辑区中文输入、选区替换、连续多句输入与 `Esc` 取消组合。
  - [ ] `Ctrl+F` 查找栏（XAML `TextBox`）中文输入与候选框定位。
  - [ ] `Ctrl+S` 另存为对话框文件名框中文输入。
- [x] **B3. Windows Terminal（WinUI 3 / XAML Islands）**（2026-12-19 双 VM 实测通过）：
  - PowerShell 命令行中文输入（`echo 你好`），候选框紧贴光标且回车正确输出。
- [ ] **B4. VS Code（Electron / Chromium）**：
  - 代码编辑器正文中文输入与候选框位置。
  - 命令面板（`Ctrl+Shift+P`）或快速打开（`Ctrl+P`）中文输入。
  - 集成终端中文输入。
- [ ] **B5. Microsoft Edge（Chromium）与敏感密码框安全边界**：
  - 地址栏、网页普通输入框中文输入。
  - 网页 `<input type="password">` 密码框必须识别为受保护输入（禁用远端预编辑组合、不泄露文本）。

### C. 鼠标光标形状同步
- [x] **C1. 聚焦窗口多区域切换**（2026-12-20 双 VM 实测通过）：Notepad 正文（`IDC_IBEAM`）↔ 标题栏（`IDC_ARROW`）；Explorer 搜索框（`IDC_IBEAM`）↔ 文件列表（`IDC_ARROW`）；VS Code 编辑区（`IDC_IBEAM`）↔ `Open Folder` 按钮（`IDC_HAND`）↔ 侧栏空白（`IDC_ARROW`）单步即刻切换零滞后。
- [x] **C2. 未聚焦悬停光标同步**（2026-12-20 双 VM 实测通过）：本机任务栏或本机应用在前台（非 AnyRemote 进程前台）及另一映射窗在前台时，单步悬停并停留在后台映射的 VS Code（`ed=ibeam / btn=hand / spl=arrow`）、Notepad（`ibeam / arrow`）与 Explorer（搜索框 `ibeam` / 链接 `hand`）均于首步即刻同步，无滞后一拍或卡死。
- [x] **C3. 新开映射窗口首帧光标继承**（2026-12-19 双 VM 实测通过）：双击文件新开 Notepad，鼠标直接落在正文区即刻显示 `IDC_IBEAM`。
- [x] **C4. 移出映射到本机桌面恢复**（2026-12-19 双 VM 实测通过）：光标从 `IDC_IBEAM` 移到本机桌面立即恢复 `IDC_ARROW`，无残留。
- [ ] **C5. 窗口边缘缩放光标与自定义光标**：悬停窗口四边/四角显示正确缩放箭头；在支持自定义光标的应用/网页上不报错且热点位置准确。

### D. 触控板与指针手势
- [x] **D1. 快速双击与微移容差**（2026-12-19 双 VM 实测通过）：双击打开 Explorer 文件夹与 `.txt` 文件一次成功。
- [x] **D2. 悬停提示（Tooltip）并发下的点击与双击**（2026-12-19 单元测试 + 双 VM 实测通过）：聚焦态（`HitTest::current`）与未聚焦态（`SelectionPress::matches`）均耐受无关 tooltip 表面增删。
- [x] **D3. 未聚焦直接双击与右键**（2026-12-19 双 VM 实测通过）：Notepad 在前台时直接双击后台 Explorer 中的 `shurufa.txt` 一次打开切换；右键 Explorer 弹出菜单并点击“在终端中打开”正常生效。
- [x] **D4. 触控板高精度滚轮与水平滚动**（2026-12-19 双 VM 垂直小数增量实测通过；待补水平滚轮）：在 Explorer 前台时向后台 Notepad 连续发送 10 次 `delta = -30` 滚轮，Notepad 平滑从 Line 1 滚动至 Line 7 且不抢焦点。
- [x] **D5. 选区拖拽与多窗口标签页拖出（含中途实时浮窗跟手、超长连续拖动、回插原窗与跨窗拖入）**（2026-12-21 单元测试 + 双 VM 中途逐帧与最终截图 5/5 实测通过，host 日志 0 异常；后续继续补充 Notepad/Explorer 标签页重组与正文三击选行）：
  - **同线程窗口拖拽统一抽象（第一性原理重构，100% 通用 Win32 机制）**：`anyremote-windows-control` 以统一的 `ThreadDragOwner::{SourceMove { native_loop }, SourcePending, SiblingActive(HWND), SiblingPending(HWND)}` + `try_move_thread_drag` / `try_release_thread_drag` 覆盖主根窗自身移动（`GUI_INMOVESIZE` 与应用自驱 `SetWindowPos + SetCapture`，含最大化一步还原与单标签整窗拖动）以及同线程兄弟顶层窗移动/捕获交接（多标签撕出与跨窗合并）；Host 侧通过单一路径 `Runtime::try_thread_drag_input` 与唯一真源 `Press::handles_thread_drag` 统一路由与 `observe()` 跳过策略，在 `window_stream::bind_frame` 开启 `allow_translation` 时复用同一根快照并同步平移 `capture_origin` 确保客户端 1:1 裁剪框零漂移；客户端 `apply_remote_source_restore`（在 `self.state.enter()` 作用域内按 `hidden_caption` 精确计算外框）支持非标题栏最大化一步还原与连续跟随而不发 `WM_CANCELMODE`。
  - **双 VM 中途逐帧与端到端实测（均在已点击开启 TSF 文本租约下执行）**：1) 普通态 **>3.5s 85Hz 连续长距拖动**（B1）与 **4.58s 280 步画圆压力拖动**（S6）：按住左键中途 `W2` 立刻浮于 `W1` 上方并多检查点实时平移跟手，松手自动前置且与远端像素一致；2) **最大化多标签 Edge 向下拖出**（B2）：`W2` 实时浮于最大化 `W1` 上方并精准落位；3) **拖出半透明浮窗 → 拖回原窗标签栏回插 → 沿原标签栏滑行 → 松手**（B3）；4) **双 Edge 窗口跨窗拖入标签栏并滑行 >1s 松手**（B4）：左窗 3→2 标签、右窗 1→2 标签且右窗自动前置；5) **向上拖出至空白桌面**（B5）。全套 `host.stderr.log` 异常与 `held_motion_rejected` 均为 0。
- [x] **D6. 单标签整窗拖拽、悬停预览弹窗免疫与高频媒体槽位存活压测**（2026-12-21 单元测试 + 双 VM S1–S6 全套及最大化 VS Code 一步标题栏拖拽回归全部通过，host 日志 0 异常）：
  - **单标签整窗拖动全场景**：1) 人类悬停 550ms 后单标签普通态连续两次整窗拖动（S1：`(480,216) -> (630,296) -> (760,366) -> (640,326)`，中途与双次松手两端 100% 像素一致）；2) 单标签最大化态按唯一标签一步还原并拖拽（S2：`zoom=True -> zoom=False`，`(196,141) -> (336,221)` 零 31px 底边黑条、两端像素级一致）；3) 单标签窗口按唯一标签拖入另一 Edge 窗口标签栏合并（S3：中途实时合并 `count=2 -> 1`、目标窗合并为 2 标签）。
  - **非激活悬停弹窗免疫（`WS_EX_NOACTIVATE`）**：`window_stream::source_landing_point` 与 `drag_scene` 仅阻断可激活 owned 弹窗（如模态对话框/菜单），忽略非激活悬停预览卡与 tooltip（出现、消失或横穿向下拖出路径均不再报错）；S4 真实悬停 900ms 弹出标签预览卡状态下直接向下拖出新窗一次成功。
  - **短命窗口媒体槽位永不致死与零预写 `StateChanged` 泄漏**：`anyremote-windows-capture` 将 `CreateForWindow` 遇关闭/隐藏/不可捕获窗口返回的 `E_INVALIDARG (0x80070057)` / `ERROR_INVALID_WINDOW_HANDLE` 及 `0x0` 尺寸明确归类为 `ErrorKind::SourceClosed` / `InvalidArgument`（保留原始 HRESULT），`media_worker::scene_invalidated` 将其与 `InvalidTarget` 一并作为非致命场景失效发 `Event::Invalidated` 重建而不销毁媒体槽位；同时全链路消除 `source_capture`、`workspace_drag`、`prepare_pointer_move`、`layout_pixel`（并发移动 `prewrite_landing_error`）与 `root_gesture_scope`（live `probe` + `thread_drag_owner_retry` + 同线程回泊瞬时无前台 `SourcePending`）上的所有预写 `StateChanged` 泄漏。S5 连续 5 轮快速撕出→回插 + 第 6 轮落位全程零 `idle media slot failed` 与零 `held_motion_rejected`，最大化 VS Code 一步标题栏还原拖动（`EVENT_SYSTEM_MOVESIZESTART / END`）无退化。
- [x] **D7. 高 DPI（144 / 192 DPI）单标签取整平移、全链路悬停卡免疫与屏幕空间拖拽零误释放**（2026-12-22 单元测试 + 双 VM 144 DPI 与 96 DPI 双档位全量实测及截图目视通过）：
  - **高 DPI 取整平移识别与零回弹跟手**：在 `anyremote-windows-control::input` 与 `windows-host::runtime::{source_resize,source_drag}` 统一以 `is_dpi_rounded_translation`（至少一轴双对边同向平移或移回原起点且宽/高差 `<= 16px`，严格排除一切单边/角边框缩放）放行 `classify_thread_drag`、`Motion::observe` / `Motion::admits`（不依赖 `!allow_resize`）、`handles_thread_drag`、`observed_source_translation` 与 `measure_released_motion`；客户端 `source_drag.rs::translation_destination` 保持本地窗口宽高恒定仅做左上角平移（`SWP_NOSIZE`），并在 `client.rs::flush_viewport` 空闲后对 1:1 DPI 匹配的 2–8px 远端尺寸漂移执行单次无环回正。
  - **悬停弹窗命中免疫与媒体槽/拖拽零误杀**：`window_stream::{hit_point,mapped_point}` 忽略未遮挡落点的 `WS_EX_NOACTIVATE` owned 弹窗；`anyremote-windows-control::input::{try_move_thread_drag,try_release_thread_drag}` 屏幕空间拖拽取消对源窗静止 `position_revision`/`input_revision` 的自冲突检查、`window.rs::GetWindowInfo` 将 `ERROR_INVALID_WINDOW_HANDLE (0x80070578)` 归类为 `Error::StaleTarget`、`media_worker::scene_invalidated` 纳入 `Error::Closed`；Host `observe_with_gesture`（放行 `Closed`/`StaleTarget` 查实时根证明）、`refresh_family_with` / `expire_pending_thread_drag` / `deferred::root_gesture_scope`（同线程或空前台瞬态保留统一有界 800ms `PendingThreadDrag` 宽限）与 `observe_text`（在途文本操作亦只撤销文本租约而不调 `release_view()`）彻底根除中途 `input ownership is being released` 与 `window changed during observation`。
  - **双缩放档位实测验收**：144 DPI（150%）下实测多标签撕出回插 + 再撕出（`cli==child==[1774x997]`）、独立单标签 Edge 带 650ms 悬停预览卡连续 3 次拖动（`(410,164)->(630,203)->(471,323)->(612,233)`，两端像素一致、拖中 +1px 取整松手自动回正 `[1078x669]`）、单标签跨窗合并与最大化单标签一步拖移还原（`(207,153,1308,834)` 两端同帧截图像素一致）全部 0 异常；96 DPI（100%）全量回归 S1–S3（像素级精确）、S5（5 轮高频撕出/回插 + 第 6 轮落位，0 `0x80070578` 媒体槽失效）、S6（4.58s 280 步画圆，0 `held_motion_rejected` / 0 `input ownership is being released`）与最大化 VS Code 一步标题栏还原拖动（`START -> END`，`cli==child==884x552`）全部通过。

### E. 窗口边框、分辨率缩放、贴边与任务栏缩略图
- [x] **E1. 四边边框像素一致性**（2026-12-19 双 VM 截图目视通过）：映射的 Notepad / Explorer / Terminal 四边均为均匀 1px 原生圆角细边（`top_inset = 0`，不再出现上边缘加粗双边）。
- [x] **E2. 新开窗口瞬间 FancyZones 贴边**（2026-12-19 双 VM 实测通过）：双击打开 `.txt` 后立即 `SetWindowPos` 贴边，自动收敛至 `cr == child`（`958x1030`）无黑边。
- [x] **E3. 窗口状态全循环**（2026-12-19 双 VM 最大化↔还原实测通过；待补最小化↔还原）：标准态 → 最大化 → 还原后 `cr == child == 884x712` 1:1 匹配。
- [x] **E4. 极端宽高比任务栏缩略图**（2026-12-19 双 VM 实测通过）：后台信箱态与超宽屏贴边态无左右黑边，恢复 1:1 后切回原生 DWM 缩略图。
- [ ] **E5. 越界弹窗阴影透明通道（2026-12-19 探索性试用新发现）**：Explorer 右键菜单超出父窗口底边时，越界区域周围的 Win11 菜单阴影渲染为黑色矩形块（见 `df-01-context-menu.png` 观察记录），后续需排查 owned popup 捕获/合成的 alpha 通道与圆角阴影处理。
- [x] **E6. 纯远端驱动同步 Resize 与禁止视频缩放**（2026-12-20 单元测试 + 双 VM 按住中途抓图实测通过）：映射应用窗口始终以 1:1 像素左上角 `(0, 0)` 对齐（绝不拉伸/居中闪黑边）；`viewer_resize.rs` 接管边框与角拖拉（含自绘标题栏顶边 `START_FRAME_GESTURE -> HTTOP`），指针拖动期间本地容器绝不提前抢跑，仅随每帧到达的 1:1 解码画面在 DXGI `Present` 前按对侧静止边锚定同步 `SetWindowPos`；实测覆盖右边界拖动按住中途截图（`cr == child == 1083x633` 零黑缝）、左边界拖宽（`rightDelta = 0`）、顶边自绘边框拖高（`bottomDelta = 0`）、低于 Explorer 最小宽度（按住与松手均稳停于 `503x633` 零越界零弹跳）、`Esc` 中途取消精准复原、未聚焦后台停靠窗直接拖边框自动激活并锚定缩放，以及新开 Notepad 瞬间 FancyZones 贴边收敛为 `944x1031` 1:1。
- [x] **E7. 映射窗口四角无黑边（FancyZones 直角与原生圆角兼容）**（2026-12-20 双 VM 6× 放大截图实测通过）：`apps/windows-host/src/window_stream.rs` 新增 RAII `CornerSquareGuard`，捕获期间将远端顶层窗 `DWMWA_WINDOW_CORNER_PREFERENCE` 暂设为 `DWMWCP_DONOTROUND`（`1`）以让 WGC 填满四角真实像素，取消映射释放捕获时恢复原值（`0`）；在本地映射窗被模拟 PowerToys FancyZones 设为 `DWMWCP_DONOTROUND` 直角与默认 Win11 圆角两种状态下 6× 放大核验四角均零黑像素三角与色度渗黑。
- [x] **E8. 全类型应用 `Shift+Drag` / `Drag+Shift` 原生移动循环交接（PowerToys FancyZones / Windows Snap 兼容）**（2026-12-20 单元测试 + 双 VM `SetWinEventHook` 6/6 实测通过）：不引入任何应用或环境专属补丁，在纯通用 Win32 协议层打通两条链路——1) 将 `Shift`/`Ctrl` 拖拽修饰键与辅助鼠标键/`Alt`/`Win` 区分（`non_drag_chord`），允许按住 `Shift` 起拖时进入标题栏手势及远端 `caption_child` 根窗跟随；2) 当任意子窗自绘标题栏应用在远端确认进入根窗移动（`GUI_INMOVESIZE` → `RootTranslation { caption_drag: true }`）时，客户端释放远端拖拽并无缝交接给本机原生 `WM_NCLBUTTONDOWN(HTCAPTION)` 移动循环（触发 `EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND`）。双 VM 挂载真实 `SetWinEventHook` 实测 **VS Code**、**File Explorer**、**Notepad** 三类应用的 `Shift+Drag` 与 `Drag+Shift` 共 6 组全部触发 `START -> END` 且位移 `delta=(224,70)` 像素级精确。
- [x] **E9. 满高贴边零底边回缩与最大化窗口一步拖动还原**（2026-12-21 单元测试 + 双 VM 截图与 `SetWinEventHook` 全量实测通过）：
  - **满高贴边零底边间隔**：客户端 `viewer_frame::invisible_insets` 与 `outer_for_client` 在计算 `rcWork` 可用尺寸时扣除隐形 DWM 缩放边框而非可见工作区，`accept_native_size` 采用远端实际像素（如 200% DPI/Electron 宽度取整）时不再按隐形边框缩减窗口高度；Host 侧非 `twin_monitor` 分支亦统一经 `fit_for_invisible_frame` 适配隐形边框。双 VM 实测 **VS Code**、**File Explorer**、**Notepad** 经 `Shift+Drag` 贴入满高奇数宽格子（`959 × workH`）并静置 2.5s 收敛后全部保持 `bottomGap = 0`（底边与任务栏像素级齐平）。
  - **最大化窗口一步还原并拖动**：Host 侧 `source_drag::Press::maximized_caption_handoff` 监听任意最大化根窗在持左键拖动下退出最大化并直接进入 `GUI_INMOVESIZE` 的通用 Win32 信号并下发 `caption_drag: true`（`anchored_drag_motion` 同步容忍该瞬态不提前中断）；客户端 `handoff_maximized_caption_move` 静默还原本地窗、按原抓取横向比例与纵向偏移锚定到实时指针、同步 `modes.accept_remote_normal()` 防止 `sync_window_modes` 取消手势，并交接至本机原生 `WM_NCLBUTTONDOWN(HTCAPTION)` 移动循环。双 VM 实测 **VS Code**、**File Explorer**、**Notepad** 最大化后单次拖拽一步完成 `IsZoomed: True -> False`、跟随指针到达新坐标并触发 `START -> END`。

### F. 独占会话控制权归还与重连恢复
- [x] **F1. 归还远端控制权（`ReturnLocal`）全链路与重新接入**（2026-12-20 双 VM 实测通过）：
  - 触发“将会话管理权限还给远端”后，`windows-session-host` 原子更新 `journal.json` 耐受并发读锁重试（零 `0x80070005` 失败与 `.tmp` 残留），完整到达 `phase = Complete`、`console_restored = true`，远端物理控制台 `qwinsta` 恢复为 `console Active`；
  - `AnyRemoteServer` 识别 `Complete`（及异常 `Pending` / 协调进程退出时的 `Recover` 恢复）并干净切换至 `pausedLocalTakeover`；
  - 客户端立即清除 `desired_online` 并取消自动重连，持续 10 秒零重试、界面平静展示“已将会话控制权交还给远端电脑。”；
  - 远端重新进入独占待命（`rearmExclusive`）期间客户端保持不自动抢占，用户点击“重新连接”后一次恢复 `online` 并正常列出远端窗口。

### G. 多显示器、动态 DPI、RDP 拓扑切换与常驻空闲稳定性
- [x] **G1. 消除 `Resizing` 超时、`CleanupPending` 永久卡死与服务 24/7 空闲 CPU/磁盘风暴**（2026-12-22 单元测试 + 双 VM 实测通过）：
  - `apps/windows-host/src/service.rs` 新增 `ServiceStatusPublisher` 去重未变化的 `service-status.json` 写入，消除 `DirectoryWatch` 自触发死循环；`ANYREMOTE-A9457` 5s 空闲实测 Service 与 Host CPU 增量均为 `0 ms`、`statusFileChanged = false`。
  - `apps/windows-host/src/native/placement.rs` 将 `input_revision` 移出 `Before` 预写几何栅栏（保留 `position_revision`/`layout_revision`/几何/模式校验），消除后台无关焦点/标题事件饿死 `apply_resize_plan` 导致的 8s `Resizing` 超时。
  - `apps/windows-host/src/runtime/{viewport_placement,viewport,viewport/modes,viewport/parked,cleanup}.rs` 向还原状态机传入 `expect_display_rollback`（孪生屏无每窗虚拟屏回滚时遇 DPI 差异直接收敛为 `PreservedExternal`，不再死等 `Pending(Display)`），并为异步还原与显示器回滚加入有界超时（`2s` / `4s`），双 VM 实测跨多档 DPI 批量取消映射与立即重映射全程零 `CleanupPending` 卡死。
- [x] **G2. 实时多档位 DPI 切换（96 ↔ 144 ↔ 168 DPI）、非标 RDP DPI 吸附与外部拓扑/工作区瞬态容错**（2026-12-22 单元测试 + 双 VM 5 张截图目视实测通过）：
  - `apps/windows-host/src/remote_display/{twin.rs,mod.rs}` 新增 `twin_scale_percent` / `twin_effective_dpi` 将非常规 RDP/自定义 DPI 吸附到最邻近的标准 Windows IDD 档位，在 `TwinDisplays::apply` 接受 Explorer 外部调整任务栏工作区（`rcWork`）不再硬报错，并将 PnP 拓扑切换中途的瞬态查询错误映射为 `StateChanged` 重试；`configure_viewport_display` 等待目标窗显示器与 `window_layout_ready` 就绪后再执行 `Source::capture` 与 `begin_update`，防止 `WM_DPICHANGED` 半途捕获错位。
  - 客户端 `apps/debug-client/src/{viewer,client_window_layout,client}.rs` 强化 `WM_DISPLAYCHANGE` / `WM_DPICHANGED`（取消在途远程缩放锚点、按 `clamp_rect_to_work` 将离屏/超大窗钳回 `rcWork` 且保留 24px 贴边隐形边框、刷新 `GetDpiForWindow` 与重发视口），并在 RDP 重连/锁屏瞬态 0 显示器期间容错重试而不杀死嵌入会话；`apps/desktop/src-tauri/src/launcher.rs` 跨显示器居中后复读 `WM_DPICHANGED` 物理尺寸二次居中。
  - 双 VM 实测 96 DPI → 144 DPI（150%）→ 168 DPI（175%）→ 96 DPI 连续实时切换，活跃与后台停靠的 VS Code、Edge、File Explorer 全部以 1:1 精确像素 `Adapted` 呈现，零黑边、零超时。
- [x] **G3. 混合 DPI 双屏双向跨屏 `Stage::TwinHop` 切换**（2026-12-22 单元测试 + 双 VM 混合 DPI 截图实测通过）：
  - `apps/windows-host/src/runtime/{viewport.rs,viewport/layout.rs,viewport_placement.rs}` 新增有界（每请求至多 1 次）`Stage::TwinHop` 跨孪生屏迁跃与 `rebaseline_after_twin_hop`，按客户端映射窗口原点匹配对应 DPI 的远端孪生屏（`twin_monitor_for_origin`）并等待 `WM_DPICHANGED` 落稳后再重设尺寸。
  - 双 VM 在 `DISPLAY2`（`1920×1080 @ 144 DPI`）+ `DISPLAY1`（`1024×768 @ 96 DPI`）真实混合 DPI 双屏下实测将映射 VS Code 从 `144 DPI` 移至 `96 DPI` 副屏（`A9_WIN` 精确迁入 `DISPLAY262 @ 96 DPI`，客户区 `531×392` 像素级 1:1 `Adapted`）、再移回 `144 DPI` 主屏（精确迁回 `DISPLAY261 @ 144 DPI`，客户区 `1778×997` `Adapted`）、再移至副屏并切回主屏 96 DPI，全程零异常且截图字形锐利无缩放模糊。
