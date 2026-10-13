# macOS 输入投递路线：资料与本轮观察

资料访问日期：2026-10-13。本文件记录输入路由的选择依据，不作为所有应用兼容或本机输入隔离的验收报告。桥源码、设备结果及外部项目的观察分别表述。

## 本轮设备观察

下列是主控本轮设备实验回报；本文件编写者没有并行连接或操作 Mac，也没有独立重放这些步骤。设备是此前同一台 MacBook Pro，macOS 27.0.1 / 26A434；精确请求、时间与结果以本轮主控保存的原始日志和最终实测报告为准。

- MacBridge 的 screen capture、Accessibility、post-event 三项检查均为 true。TextEdit PID 9144 在后台、System Settings PID 9365 在前台时，`NSRunningApplication.activate(options: [.activateIgnoringOtherApps])` 返回 false。
- 原始 `CGEvent.postToPid` 路径下，后台 TextEdit 收到 Unicode 文本；Cmd+A、Undo/Redo 和鼠标操作没有表现出预期效果。文本送达不证明快捷键或鼠标已送达控件。
- 通过 LaunchServices 的 `open -a TextEdit` 前置后，同一输入路径的 Cmd+A、Undo/Redo 与 Unicode 对照成功。此前失败不能概括成 TCC 未授权或 TextEdit 不接受合成按键。
- 前置 Safari 后，原始键码 0、Shift + 键码 0 及 Unicode 有效果；click、drag、scroll 未命中测试页面，页面计数保持 `Clicks 0`、`Drag releases 0`、`Scroll 0`，输入焦点仍在地址栏，文本进入地址栏。实验没有按 Enter，也没有因此导航外网。

这些观察把激活、键盘 responder、鼠标路由分成了不同待解释问题。它们尚不能确定鼠标失败发生于 WindowServer、AppKit、Safari 与 WebContent 之间的哪一层，也不能证明补充某个字段就能修复。

## 官方接口语义

### 激活与窗口前置

Apple 在 [macOS 14 AppKit release notes](https://developer.apple.com/documentation/macos-release-notes/appkit-release-notes-for-macos-14) 和 [WWDC23：What’s new in AppKit](https://developer.apple.com/videos/play/wwdc2023/10054/) 中说明，激活受用户意图约束；`activate` 是请求，`ignoringOtherApps` 参数／option 已被忽略。协作激活依赖当前 active 应用 yield；第三方调用者不能仅靠这个 option 取得相同上下文。三项 TCC 授权不构成激活成功保证。这解释了为何需要独立的前台对照，但不能单凭资料认定本机返回 false 的唯一原因。

[NSWorkspace.openApplication](https://developer.apple.com/documentation/appkit/nsworkspace/openapplication(at:configuration:completionhandler:)) 是公开的应用打开入口，[OpenConfiguration.activates](https://developer.apple.com/documentation/appkit/nsworkspace/openconfiguration/activates) 默认为 true。WWDC 明确提到 NSWorkspace 会处理打开应用／URL 时的激活上下文。后续产品仍须观察实际 frontmost PID、目标实例和目标窗口，而不是把完成回调当作控件已经取得焦点。

公开 AX raise 的语义是把窗口带到前面，类似点击标题栏；[accessibilityPerformRaise](https://developer.apple.com/documentation/appkit/nsaccessibilityprotocol/accessibilityperformraise()) 的返回值仅表示动作已触发。它不是“所有后续输入都命中该窗口”的确认。普通窗口还存在 [acceptsFirstMouse](https://developer.apple.com/documentation/appkit/nsview/acceptsfirstmouse(for:)) 的首次点击策略；不能无条件把一次后台点击算作控件操作成功。

### PID 路径与会话路径

- [CGEvent.postToPid](https://developer.apple.com/documentation/coregraphics/cgevent/posttopid(_:)) 是公开接口，返回 void，没有目标控件接收确认。其文档没有承诺为调用者补齐窗口命中、应用激活或 responder 状态。
- [CGEvent.post(tap:)](https://developer.apple.com/documentation/coregraphics/cgevent/post(tap:)) 把事件放入指定位置的事件流，并经过该位置的 event taps。
- [cgSessionEventTap](https://developer.apple.com/documentation/coregraphics/cgeventtaplocation/cgsessioneventtap) 位于 HID 与远控事件进入登录会话的位置；[cgAnnotatedSessionEventTap](https://developer.apple.com/documentation/coregraphics/cgeventtaplocation/cgannotatedsessioneventtap) 位于事件已被标注为流向某个应用的位置。二者不是 PID 投递的别名。

此前已测桥构建的原始 PID 实现用全局 Quartz point 构造 CGEvent，记录 click count、event number、pressure 等，但没有构造 NSEvent 的目标 window number。绑定 `window_id` 与坐标 mapping 只证明本桥的目标选择和几何检查，不等于操作系统已经按窗口路由该事件。

[mouseEventWindowUnderMousePointer](https://developer.apple.com/documentation/coregraphics/cgeventfield/mouseeventwindowundermousepointer) 和 [mouseEventWindowUnderMousePointerThatCanHandleThisEvent](https://developer.apple.com/documentation/coregraphics/cgeventfield/mouseeventwindowundermousepointerthatcanhandlethisevent) 是公开的 CGEventField（常见数值为 91、92）。Apple 页面未给出“填写这两个字段即可可靠投递后台鼠标”的保证，不应把它们与私有窗口坐标 setter 混称为同一个已验证方案。

公开 [NSEvent.mouseEvent](https://developer.apple.com/documentation/appkit/nsevent/mouseevent(with:location:modifierflags:timestamp:windownumber:context:eventnumber:clickcount:pressure:)) 接受 `windowNumber`，但 `location` 明确是对应窗口的 base coordinate，`timestamp` 是启动后的秒数；这不同于本桥现有的 Quartz 全局 point。其 [cgEvent](https://developer.apple.com/documentation/appkit/nsevent/cgevent) 桥接也不构成跨进程投递保证。本轮不引入未经设备验证的混合坐标配方。

## 外部源码证据及局限

| 项目与精确入口 | 可以据此确认的实现 | 不能据此确认的结论 |
| --- | --- | --- |
| [Chromium input_injector_mac.cc](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/remoting/host/input_injector_mac.cc)，本次读取 blob `629a055db72b3444a51746a8054133dcaed82107` | `cg_event_post_func_` 使用 `CGEventPost(kCGSessionEventTap)`；当前 macOS 27 鼠标分支构造 CGEvent，管理按钮、drag、click state 和 event number。move／drag 直接传全局 point，该文件没有 `CGWarpMouseCursorPosition`、`CGAssociateMouseAndMouseCursorPosition` 或 `CGDisplayMoveCursorToPoint` 调用，也没有给鼠标路径增加固定等待。 | 这不是后台 PID 鼠标投递的证明，也不保证本机桥的独立 event source 与全部输入组合均兼容。 |
| [RustDesk input_service.rs](https://github.com/rustdesk/rustdesk/blob/master/src/server/input_service.rs) 的 `VirtualInputState::new` | 使用 CombinedSessionState 与 Session tap；源码注释记录物理鼠标可能干扰远程修饰键序列，其设计假设由 RustDesk 操作被控端。 | 该注释不是本机并发输入测试；不能把会话注入宣传为本机／远端输入隔离。 |
| [axcli input.rs @ ce6ef8e](https://github.com/andelf/axcli/blob/ce6ef8e65d210fbcf4f8d3d8d8d4bbeda5d2fde6/src/input.rs#L169) | PID 点击配方同时使用 NSEvent、91/92、subtype 3、私有 `CGEventSetWindowLocation`；后台还添加 Command。scroll 先发 MouseMoved，等待 100 ms，再带窗口字段和私有 local location 发 scroll。 | 它的效果不能归因于“只加 91/92”。额外 Command 会改变原始点击语义；固定等待与私有字段不应直接成为本桥默认实现。源码注释对 field 55 与窗口号的描述与其 scroll 使用 raw field 51 不一致，应以独立验证为准。 |
| [safari-mcp helper @ 49c3268](https://github.com/achiya-automation/safari-mcp/blob/49c326843191877beffd0c9f6c2b79d5aaa7cbe4/safari-helper.swift#L359)；[issue 29](https://github.com/achiya-automation/safari-mcp/issues/29) | helper 包含 AXPress、窗口字段 PID 路径，以及 warp + HID tap 的前台点击 helper。这里的全局路径是 HID tap，不是 Session tap。issue 作者报告部分 macOS 26 Safari 鼠标事件无效果。 | 作者关于 WebContent 过滤／OS 变化的解释不是本机 27.0.1 根因证明；不能据此宣布所有 PID 路径不可行。 |
| [yabai window_manager.c @ dd84572](https://github.com/asmvik/yabai/blob/dd845723416f5fe92af49fad5ebab00369e07edd/src/window_manager.c#L1269) 与 [extern.h](https://github.com/asmvik/yabai/blob/dd845723416f5fe92af49fad5ebab00369e07edd/src/misc/extern.h#L81) | 前置路线组合私有 `_SLPSSetFrontProcessWithOptions`、`SLPSPostEventRecordTo` 的合成记录和 AXRaise。这里核实的符号是 `_SLPSSetFrontProcessWithOptions`。 | 不应把常见的 `CGSSetFrontProcessWithOptions` 名称直接当作当前已核实 ABI，也不应把这一组合描述成公共 AppKit 激活接口或稳定 SDK 保证。 |

## 本轮实验选择

保留原始 `pid` baseline，集中一次构建新增显式 `session` 路由，用相同应用、窗口和坐标做阳性对照；不自动 fallback，不增加私有 event 字段或额外 Command。上述资料段落初次写入时，新增路由尚在实现；下节记录随后 build04 的特定设备结果。

会话路由须显式取得控制权，并核对当前前台目标、登录会话状态、当前映射及窗口几何。先在前置且无遮挡的 Safari 测试页验证 click 计数、drag release 和 scroll 变化，再比较 TextEdit 选区；保留 posted 与实际页面／AX／fixture 反馈的区别。它操作共享会话，前台检查与投递之间也不是系统原子操作，不能据此承诺并发本机用户输入隔离。

失焦、会话切换、断连、过期请求和 owned key/button release 需要独立审查：普通操作拒绝过期前台上下文，与清理已按下输入的要求不同。route 必须随控制租约固定，旧租约的清理不能改用新路由。最终行为、清理策略与验证结果以更新后的输入实现说明和本轮实测报告为准。

## build04：重复键与 PressAndHold 对照

2026-10-13 追加。以下直接核对了主控下载的请求、客户端回执、AX 结果和 JPEG，没有为分析重建 native 或修改 Mac 的键盘偏好。两组都使用显式 `session` 路由、Safari PID 9215、窗口 982；重复序列均为一次普通 down、三次 `repeat: true` down、一次 up，中间没有脚本固定等待。桥对已持有的非修饰键设置 `keyboardEventAutorepeat = 1`，重复事件不增加 held ledger 记录。

| 对照 | 实际结果与证据 | 可以确认的边界 |
| --- | --- | --- |
| `safari04`，keycode 0 / `a`，epoch 6 | [请求](../../../artifacts/mac-remote-20261013/phase3/safari04.jsonl)；[回执](../../../artifacts/mac-remote-20261013/phase3/safari04/client-events.jsonl) id 6–10 均成功投递。初始画面 `Safari 中文🙂aA`、13 UTF-16 单位；id 11 AX 和 [repeat.jpg](../../../artifacts/mac-remote-20261013/phase3/safari04/repeat.jpg) 为 `Safari 中文🙂aAa`、14 单位，只追加一次 `a`。同一 AX 结果另有位于输入框上方的 `AXDialog → AXList`，frame 为 `[525,289,267,54]`，八个已列出的子元素属于 PID 2007。 | 本机 [safari-exit01.log](../../../artifacts/mac-remote-20261013/phase3/safari-exit01.log) 第 344 行明确 PID 2007 是 `com.apple.PressAndHold`。交叉证据支持重复 `a` 进入系统重音候选路径，不能把“未追加三个 a”记成重复投递失效。未据此声称每个 repeat 都进入网页 DOM。 |
| `repeat02`，keycode 51 / Backspace，epoch 9 | [请求](../../../artifacts/mac-remote-20261013/phase3/repeat02.jsonl)；[回执](../../../artifacts/mac-remote-20261013/phase3/repeat02/client-events.jsonl) id 6 的 AX 为 `Safari 中文🙂aAa`，选区 `[14,0]`；id 7–11 为一次普通 down、三次 repeat、up；id 12 AX 及 [backspace-repeat.jpg](../../../artifacts/mac-remote-20261013/phase3/repeat02/backspace-repeat.jpg) 为 `Safari 中文`，选区 `[9,0]`。 | 删除了末尾 `a`、`A`、`a`、`🙂` 共四个字符；emoji 占两个 UTF-16 单位，因此长度下降五个单位，符合四次 Backspace 操作。图中还显示网页的 `deleteContentBackward` 事件。这是 APP 效果证据，不只依赖 `posted: true`。 |

表中 AX 选区表示 `[location,length]`。[前一组 safari03 的 AX](../../../artifacts/mac-remote-20261013/phase3/safari03/client-events.jsonl) id 17、23，以及 `repeat02` id 6、12 的已返回窗口中，都只有标题为 `Window` 的共享提示小对话框，没有 `safari04` 这项额外的 PressAndHold 列表。这进一步支持它与字母重复步骤相关，而非把一直存在的共享提示误当成重音面板；AX 快照有界，仍不据缺失节点声称遍历了全部系统窗口。

Apple 将 [CGEventField.keyboardEventAutorepeat](https://developer.apple.com/documentation/coregraphics/cgeventfield/keyboardeventautorepeat) 定义为区分重复 key-down 的整数标记；[NSEvent.isARepeat](https://developer.apple.com/documentation/appkit/nsevent/isarepeat) 表示同一次持续按住产生的重复事件。它们不承诺每次事件都插入字符。[Apple 的重音输入说明](https://support.apple.com/en-au/guide/mac-help/mh27474/mac) 明确以长按 `a` 打开重音菜单为例；[键重复设置说明](https://support.apple.com/en-gb/guide/mac-help/mchl0311bdb4/mac) 则以长按 Delete 连续删除为例。两次设备结果符合这一区别，当前无需把 repeat 伪装成新按压或关闭系统 PressAndHold 偏好。

`repeat.jpg` 来自单窗口捕获，配置明确不包含 child windows；独立系统输入面板可能不在该帧内。仅过滤 Safari 的 app capture 也不能预先假定涵盖其他进程的系统面板。本例已有 AX 与进程日志说明系统面板路径被触发，画面里没有候选栏不能反推没有触发。面板的实际外观、候选选择和单 APP 捕获覆盖范围仍需单独观测；这不是客户端原生 IME composition bridge 的通过证据。

GUI 侧应保留“初次 down／同一 held key 的 repeat／最终 up”语义。当前 `gui.rs` 仅在本租约已经观察到初次 down 时转发 repeat，失焦或撤权后清空本地持键，不能从后来的重复事件重新建立按下状态。验收应分开记录普通字符、Backspace／方向键和支持重音菜单的字母；不可要求所有字母长按都追加相同数量字符。客户端系统决定传入重复事件的节奏，本轮无间隔 CLI 序列不证明 GUI 物理长按、macOS 本机重复延迟／速度或网络下的重复节奏已验收。网页当前还未记录 `KeyboardEvent.repeat`；后续可补该诊断字段，在 APP 效果和系统面板证据之外核对 DOM 观察值，无需重建 native。
