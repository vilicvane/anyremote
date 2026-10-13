# macOS Remote：跨机交互与控制权实验

日期：2026-10-13。设备仍为 `wsh-mbp`（M1 Max，macOS 27.0.1 / 26A434）。本阶段承接[会话边界](mac-remote-session-prestudy.md)与[虚拟显示](mac-remote-virtual-display-prestudy.md)，使用独立实验实现，不代表正式客户端已有 macOS Remote 支持。

本轮确认 Windows 客户端可经 QUIC 控制 Mac 上的 TextEdit 和 Safari，用户已验收点击与中文提交；原 APP 在本机切出、切回后保留，旧控制权被撤销。可行路径依赖前台会话输入和两端互斥；任意后台 APP 的独立输入、透明浮层的准确命中及产品视频性能仍未解决。

后续的原生 IME marked text、候选定位和输入序列实验见[第四阶段报告](mac-remote-ime-prestudy.md)；下文保留本阶段提交文本路径的原始验收范围。

## 实验结构与复现入口

- [原生桥](../experiments/mac-remote/bridge/README.md)：Swift/AppKit/ScreenCaptureKit，负责权限、捕获、坐标与输入。独立 bundle `dev.anyremote.research.MacBridge`，没有重建旧授权 Probe。
- [Rust 链路与 Windows GUI](../experiments/mac-remote/link/README.md)：独立 Cargo workspace、Quinn QUIC、rustls 双向证书认证。Mac host 通过两个 0600 Unix socket 连接原生桥；Windows 接收完整 JPEG 并发送控制消息。
- [Safari 页面](../experiments/mac-remote/fixtures/interaction.html)与[TextEdit 文档](../experiments/mac-remote/fixtures/textedit-input.txt)是本轮专用内容。输入 allowlist 仅 TextEdit、Safari、MacFixture。

Mac 使用 Swift 6.1.2 / SDK 15.5、Rust 1.98.1；Windows 使用 Rust 1.98.1。原生构建使用 Swift 5 语言模式、最低部署版本 14.0，未在 macOS 14 设备验收。CaptureEngine 的主队列通知闭包仍有 Swift Sendable 编译警告；当前构建成功，不等于已完成 Swift 6 严格并发迁移。

身份文件、源码快照、日志和截图都在被 Git 忽略的 `artifacts/mac-remote-20261013/phase3/`；Mac 原始结果为 `/Users/vilicvane/anyremote-lab/20261013/results/phase3/`。证书私钥不进入提交。JPEG 是交互研究路径，不能从本轮结果推导产品码率、视频延迟或编码性能。

## 已观察的跨机结果

| 项目 | 本轮结果与边界 |
| --- | --- |
| Windows → Mac → 原生桥 | 真实 mTLS/QUIC 连接完成 status、窗口枚举、attach、连续 JPEG 与控制应答；不是单机 mock。 |
| 非配对身份 | `untrusted01-run.log` 记录 BadSignature，客户端退出 1。没有跳过证书校验。 |
| 互斥连接 | `busy01-run.log` 记录第二个客户端被拒绝；原连接保持占用。 |
| TextEdit 2× | 656×422 点窗口得到 1312×844 JPEG，图片内容完整。 |
| 同窗口缩放切换 | 同一 QUIC 连接、PID 9280、Canvas window 985，仅 attach 一次，1400×1016 → 700×508 → 1400×1016；mapping 3 → 6 → 7（期间另有显示布局更新代次）。 |
| 虚拟显示清理 | display 12 的 helper 记录 `cleanup_verified`、`baseline_restored=true` 和退出 0；窗口精确恢复由 fixture 日志另行核对。 |

缩放记录见 `scale01/client-events.jsonl`，1× 实图为 [actual-1x.jpg](../artifacts/mac-remote-20261013/phase3/scale01/actual-1x.jpg)，返回 2× 为 [actual-2x-restored.jpg](../artifacts/mac-remote-20261013/phase3/scale01/actual-2x-restored.jpg)。这些是原截图的逐字节副本。原场景按时间命名的 `scale-1x.jpg` 实际拍在搬移前，`scale-2x-return.jpg` 实际拍在返回前；必须以旁证元数据的尺寸、scale、display ID 为准，不能依赖预定名称。

## 按 PID 投递的实测边界

以下记录来自修正前的原生 build03，三项权限均已在新进程中确认：Screen Capture、Accessibility、Post Event。客户端应答中的 `posted=true` 只表示调用投递函数，不表示控件执行成功。

| 状态 | 可核实的效果 |
| --- | --- |
| TextEdit 后台，System Settings 前台 | PID Unicode 确实插入文档；原生 `NSRunningApplication.activate` 返回 false；Cmd+A、Undo、Redo 未产生预期效果，文本追加在原文前，没有替换原文。 |
| LaunchServices 将同一 TextEdit 实例置于前台 | Cmd+A 后 Unicode 替换为 `AnyRemote QUIC 中文输入🙂` 和第二行；Undo 恢复此前完整文本，Redo 恢复替换结果。三次 AX 读回与截图对应，PID/window 未更换。 |
| Safari 前台，原始 PID 路由 | Unicode、keycode 0、Shift+keycode 0 产生 `Safari 中文🙂aA`；鼠标点击、拖动、滚动没有命中页面，计数仍为 0。焦点留在地址栏，文本进入地址栏。没有按 Enter，没有由此导航外网。 |

证据分别为 `text01/`（激活被拒）、`text02/`（后台）、`text03/`（前台），以及 `safari01/`、`safari02/`。TextEdit 的最终值以 `result.focused.AXValue` 为准；Safari AX 可能因 WebContent 进程与遍历预算截断，不能把缺少节点当作控件不存在。

这说明文本提交、快捷键、鼠标命中是不同能力。尚不能把 PID 鼠标失败精确归因于某个缺失字段，或宣称所有后台 APP 都不能接收鼠标。

## 会话输入对照实现

build04 增加显式 `input_route=pid|session`。保留原 PID 路径；会话路径使用公开 `CGEvent.post(.cgSessionEventTap)`，不自动回退，不填猜测的私有字段，也不额外注入 Command。

会话路径只在原登录会话 on-console 且已登录、目标 APP 在前台时接收普通输入。鼠标额外用可见窗口的前后顺序与边界保守核验，顶层覆盖窗口属于其他 APP 时拒绝。CG 元数据不能精确描述透明区域或点击穿透，因此这不是完整系统 hit-test。会话输入会影响 Mac 的全局鼠标与按键状态，适合明确互斥的控制方式，不具备本机并行输入隔离。

激活改用 `NSWorkspace.openApplication`，请求不创建新实例，并在异步完成后核对 PID、launchDate、权限与 epoch。系统请求发出后不能撤销；若期间目标退出或本机撤权，完成检查只能发现失效，不能回滚已发起的激活。完成应答仍不代表某一文档或控件已经取得焦点。

build04 在重新添加 TCC 条目并启动同一二进制的新进程后，三项权限均为 true（`status06/`，native PID 10092，`bridge-session05.jsonl`）。本轮没有为通过测试而关闭遮挡检查。

| 会话路由设备验证 | 实际结果 |
| --- | --- |
| Safari 点击、文本、拖动、滚动 | `safari03/`：Clicks 0→1，文本框为 `Safari 中文🙂aA`；Drag 从 18,24 到 198,59，releases 0→1；Scroll 0→240。独立 AX 读回和 JPEG 对应。 |
| TextEdit 替换、撤销、重做 | `text07/`：内容从 `AnyRemote QUIC 中文输入🙂` 替换为 `Session route 中文输入🙂`，撤销恢复前者，重做恢复后者；第二行保持。三次 AX 值分别为 44、45、44 UTF-16 单位。 |
| Safari JavaScript alert | `safari05/window-alert.jpg` 能看到原窗口内的 alert；`safari06/app-alert.jpg` 能看到 APP 捕获中的同一 alert，Enter 后关闭。不能推广为所有独立菜单／系统弹窗都被窗口捕获包含。 |
| Backspace repeat | `repeat02/`：一次普通 down、三次 repeat、一次 up，将 `Safari 中文🙂aAa` 变为 `Safari 中文`，删除四个字符（其中 emoji 占两个 UTF-16 单位），14→9。 |
| 字母 a repeat | `safari04/` 只新增一个 a，同时 AX 新增列表的 PID 2007 对应本机 `com.apple.PressAndHold`。详见输入路由笔记；repeat 是系统长按语义，不承诺每次插入一个字符。 |
| Windows GUI 人工验收 | 用户操作最终 GUI 后明确反馈“点击和中文输入都正常”。界面读回显示左侧原生文本框为“测试”，同一 TextEdit 文档末尾出现“测试”；native 记录 epoch 14 提交 2 UTF-16 单位。失焦后界面显示 input released，native 对应 client_release。 |

有一项明确的误拒绝：`text04/` 鼠标因遮挡检查失败，独立 CG 窗口枚举显示 Notification Center 的 layer 21 窗口覆盖整个 1728×1117 点屏幕、alpha=1，实际只有右上角通知可见。通过 VNC 关闭该通知后，该全屏窗口消失，`text05/` 同坐标点击被接受。`text06/` 另一次同类拒绝没有同时枚举覆盖者，不能直接归因于同一通知。产品需要更精确的系统浮层与命中规则。

`safari04/` 创建 PressAndHold 面板触发 AXWindowCreated，捕获重配置期间旧 mapping 被拒，脚本退出并 Release；`safari05/` 切换 attach 后错误引用已清空的旧 `${seq}`，是测试脚本错误，后续 `safari06/` 用新 attach 的首帧完成 APP 对照。保留这些失败记录，不计为成功场景。

## 控制权与故障语义

`control_generation` 阻止本机撤回前排队的旧 Claim 重新接管；成功 Claim 产生独立 epoch，每条输入必须匹配。窗口几何由 `mapping_id` 约束，过期坐标拒绝。重连需要重新 attach、Claim，不自动续用旧控制权。

两根 native socket 任一断开都会关闭成对连接、释放输入并停止捕获。持键清理保存原 event source、目标与路由，只有实际调用释放投递后才从台账移除；权限缺失保留 `cleanup_pending`，阻止新 Claim。PID 路径目标确认退出后可丢弃旧目标台账；session 路径仍须尽力释放全局事件。

显式 Release／断连清理补发的 UP 不受新几何或前台检查阻挡，正常 owned mouse UP 也复用最后坐标。它可能完成点击、拖放，不是撤销动作。`cleanup_pending=false` 不构成目标应用接收确认，必须结合应用侧事件或实际内容验证。正常 Quit 有 pending 时保留进程供重试；信号或实验期限退出记录未完成清理。原生桥被 SIGKILL 后无法依靠自身台账补发，不能把 Rust host 崩溃清理能力推广成所有进程崩溃恢复。

`focus01/` 已复现普通 key UP 的限制：Safari owned Shift 后前置 TextEdit，status 仍 held_keys=[56]，key UP 被前台检查拒绝。CLI 在错误退出前发送显式 Release，收到 posted_key_ups=[56]、pending_keys=[]、cleanup_pending=false；这是清理投递证据，没有把焦点改变本身算作自动撤权。

`host-crash01/` 在 Safari 拖动时同时持有 Shift 和鼠标左键，强制 SIGKILL Rust host（PID 9465）。native EOF 清理记录 posted_button_ups=[0]、posted_key_ups=[56]、pending 均为空。重启 host 后 `recover01/` 初始状态 owned=false、epoch=null，原 Safari PID/window 不变；页面 releases 从 1→2，拖块为 258,79，确认鼠标释放实际到达页面。该结论不覆盖 native 自身 SIGKILL、权限丢失或网络黑洞。

`local-revoke01/` 验证 Mac 原生窗口的 **Release Remote Control**：epoch 15 失效，control_generation 从 36→37；随后携带旧 generation 36 的 Claim 被拒绝，没有重新接管。本轮通过 VNC 点击本机按钮，验证的是原生撤权入口，不是物理鼠标活动自动撤权。

`session-return01/` 保持同一连接、Safari PID 9215 / window 982，持有 epoch 16，但没有按住任何键或鼠标。切出记录 on_console=false；用户认证返回后 generation 39→40，reason=session_return，owned=false、epoch=null、held 均为空。随后旧 epoch 16 的 key 请求被拒绝。原捕获无需重 attach 即恢复，mapping 20→21→22、capture generation 56→57→58，最终 JPEG 保留页面文本、点击/拖动/滚动状态。两次负向脚本均按设计因拒绝应答退出 1，不能当作未处理故障。

源码审查另确认：session resign 只记录，返回时才撤权，不能据此宣称切出立即释放；鼠标覆盖检查只核对 PID，同一 APP 的另一窗口覆盖目标时仍可能接受并点到覆盖窗口。以上不是已完成的健壮控制验收。

目前本机 Release、会话返回、睡眠、目标退出会撤权；普通本机鼠标键盘活动和焦点变化没有自动识别为所有者接管。GUI 失焦会 Release，重新聚焦不自动 Claim。完整 IME composition、任意应用兼容、全桌面任意目标输入、无人值守认证、FileVault 与硬件视频编码不在本轮已验收范围。

## 资料与设备异常

[输入路由资料笔记](../experiments/mac-remote/bridge/input-routing-notes.md)列出 Apple 的协作激活语义与 Chromium 的 Session tap 实现，区分外部项目示例、issue 推测和本机证据。Apple 明确激活是请求：[AppKit macOS 14 release notes](https://developer.apple.com/documentation/macos-release-notes/appkit-release-notes-for-macos-14)。Chromium 当前鼠标路径直接使用全局 point 和 Session tap：[input_injector_mac.cc](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/remoting/host/input_injector_mac.cc)，无 cursor warp 或固定等待；这仅是实现选择依据。

Safari 首次 LaunchServices 启动后，系统日志记录 PID 9146 被 signal 9 终止，当时尚无窗口；再次启动的 PID 9215 正常展示专用页面。`safari-launch01.log`、`safari-exit01.log` 保留原始记录，发出 SIGKILL 的主体尚未定位，不能宣称该环境异常已修复。

临时 ad-hoc 签名重编译会使旧 TCC 授权失效。本轮首次授权后 Accessibility 已变 true，但旧进程 Post Event 仍为 false；退出并启动同一二进制后才三项都为 true。后续使用稳定签名的安装/升级流程仍需专项验收，不能要求产品用户每次这样操作。

## 构建、收尾与后续优先级

Windows 完成锁定依赖的 build、check、fmt 和 11 项测试；Mac/WSL Unix 路径各通过 7 项测试。Swift build04 编译成功，保留上文的 Sendable 警告。GUI 最终二进制 SHA-256 为 `f86992f1db4cc7ffdac36e653be47dd38bc27a99779fcf9eb908ab64e73e0447`；native build04 为 `c81dccbbb7b505c0c8c9b438ddd0256d1b2a3a347ac033c66e8312508f083761`。本机 `windows-gui-final-hash.json` 对应最终 GUI，较早 `local-build04-hashes.json` 中的 GUI hash 不代表最后一次构建。

收尾关闭 Windows GUI、Mac Rust host（PID 10237）与 native bridge（PID 10092）；native 记录 bridge_exit，两个 session03 socket 已移除，QUIC 59443 监听已停止。最终采样没有 held input 或 cleanup_pending。日志归档在 `remote-results/bridge-session05.jsonl`、`host04.log`，进程/监听检查见 `cleanup-final.txt`。保留原 TextEdit 与 Safari 内容；VNC 测试页面、临时本地代理及本轮 SSH master 均在完成后关闭。

后续优先处理三个方向：

1. 收紧控制权与输入恢复：普通 key UP 的失焦处理、切出时立即撤权、明确本机主动接管入口，再验证权限丢失和网络黑洞。
2. 完善窗口/浮层命中和会话视图：同一 APP 多窗口遮挡、透明系统浮层、菜单/独立弹窗，以及 APP 与完整桌面之间的连续切换。
3. 在交互边界稳定后接入硬件视频编码、音频与测量链路；分别测延迟、码率和弱网恢复，不能用当前 JPEG 实验推断。
