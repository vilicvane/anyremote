# macOS Remote：原生 IME 代理实验

初次实验：2026-10-13；Windows GUI 用户验收补充：2026-10-14。设备为 `wsh-mbp`（M1 Max，macOS 27.0.1 / 26A434），SDK 15.5。承接[跨机交互实验](mac-remote-interaction-prestudy.md)，独立实验不代表正式客户端已经支持 macOS。

本轮采用 Windows 本地输入法候选界面，通过 QUIC 把组词、更新、确认和取消交给 Mac 的 InputMethodKit 输入法。TextEdit 与 Safari 已实测保留真正的原生 marked text；这条路径不再只有最终 Unicode 文本提交。应用仍需处于同一图形会话的前台，Mac 本机与远端输入互斥。

## 实现与设备安装

- [IMK 代理](../experiments/mac-remote/ime-proxy/README.md)：独立 Objective-C 输入法，安装在用户的 `~/Library/Input Methods/AnyRemote Input Lab.app`，bundle/source ID 为 `dev.anyremote.inputmethod.lab`。
- [输入源工具](../experiments/mac-remote/ime-source/README.md)：使用公开 TIS API，记录原输入源、注册、选择、读回和恢复。
- [Rust host 与 Windows GUI](../experiments/mac-remote/link/README.md)：沿用配对 mTLS/QUIC，host 连接第三根本地 IMK socket；候选界面来自 Windows 本机输入法。

原输入源记录为 `com.apple.keylayout.ABC`。TIS 注册成功后能够枚举，但首次 `enable` 虽返回 OSStatus 0，读回仍未启用；通过 VNC 在系统设置的输入源列表中添加后才可选择。没有修改偏好数据库、TCC 或系统保护。选择输入源不等于已有活跃 IMK controller：重建后必须重新建立目标文本控件的输入上下文，以 `ime_activated` 及目标内容验证。

原生捕获桥沿用 phase3 已授权的固定 build04；没有为 IME 反复重建其 TCC 身份。本轮 IMK 输入法通过标准输入源安装工作，尚未验证稳定签名的产品安装、更新和卸载流程。

## 实机证据

证据位于被 Git 忽略的 `artifacts/mac-remote-20261013/phase4/`；Mac 日志原目录为 `/Users/vilicvane/anyremote-lab/20261013/results/phase4/` 和 `~/Library/Application Support/AnyRemoteIME/`。身份私钥不进入提交。

| 场景 | 已观察结果 |
| --- | --- |
| TextEdit 更新与取消 | `textedit-cancel01/`：`nihao` 更新为 `你好🙂`，native marked range 长度从 5 变 4；取消后 AX 文本完整恢复 `IME baseline: `。 |
| TextEdit 提交 | `textedit-commit01/`：提交 `中文输入🙂 ` 后 AX 文本为 `中文输入🙂 IME baseline: `，选区 `[7,0]`，未重复插入。 |
| NSString / attributed string 对照 | `textedit-geometry05/` 与 `textedit-attributed01/`：相同 `(length,0)` 请求，普通字符串实际选区为整段 `[11,5]`；无属性 `NSAttributedString` 正确得到 `[16,0]`。中文含 emoji 也按 UTF-16 得到正确末尾选区。最终实现使用 attributed string。 |
| Safari 更新与取消 | `safari-cancel02/`：`nihao`、`你好🙂` 均有原生 marked range 和正确末尾选区；取消恢复原 `Safari 中文`，标记长度归零。 |
| Safari 提交 | `safari-commit02/`：实际文本为 `Safari 中文中文输入🙂 `，选区 `[16,0]`，页面显示浏览器 composition / input 事件。 |

早期 `textedit-geometry01/02/04` 在重建后尚无目标 IMK controller，被 `No allowed active IMK client` 拒绝。它们保留为失败记录，不计为组词成功。

### 最终所有权检查与取消回归

build06 固定每次操作的 controller、client、context generation 和组词身份，在每次跨进程调用返回后复核；更新后的 marked range 起点必须仍是原插入点。旧操作不能清掉另一笔组词，取消重入有界处理，不确定结果保留 `cleanup_pending`。

| 用例与证据 | 结果 |
| --- | --- |
| `textedit-ready06/`、`textedit-commit06/` | 更新 `nihao` → `你好🙂` 后取消，AX 文本恢复 `中文输入🙂 IME baseline: `，选区 `[11,0]`；随后提交 `中文输入🙂 `，得到 `中文输入🙂 IME 中文输入🙂 baseline: `，选区 `[18,0]`，无剩余组词。 |
| `safari-cancel06/` | 原插入点 16；两次更新的 marked range 为 `[16,5]`、`[16,4]`；取消恢复 `Safari 中文中文输入🙂 `，选区 `[16,0]`，`composition_id=null`、`cleanup_pending=false`。 |
| `safari-release06/`、`safari-pointer06/` | 分别在释放控制权、远端 pointer-down 前完成取消屏障；AX 原文均恢复到上述 16 UTF-16 单位的基线，组词账本清空。 |
| `safari-sequence06/`、`safari-stale06/` | 错误 sequence、旧 context generation 分别被拒绝，未接受该次更新。 |
| `safari-surrogate06/`、`safari-epoch06/` | 拆开代理对的 UTF-16 选区、错误 native input epoch 分别被拒绝。这些 CLI 的非零退出是预期负向结果。 |
| `safari-crash06/`、`safari-recover06/` | 强制结束 CLI 后，连接超时触发清理；重新连接的 AX 读回为原 16 单位基线，`composition_id=null`、`cleanup_pending=false`。这不是对所有进程崩溃或网络故障的覆盖。 |

`textedit-cancel06/` 本身是在上下文尚未稳定时被 `Stale IMK context generation` 拒绝；成功的重试是 `textedit-ready06/`，不把前者计为取消成功。

### 本机鼠标接管：失败、定位与 build08 修复

`safari-focus06/`、`safari-focus07/` 保留了真实失败：远端组词 `nihao` 后，经 VNC 执行本机点击，IMK 的 `commitComposition:` 回调到达时 marked range 已不可用，文字仍留在原 textarea。build07 诊断确认 sender/client 身份未变；回调内以及回调返回后的单次查询都没有 marked range，但旧范围中的 5 个 UTF-16 单位仍与 `nihao` 相等。代理因此拒绝删除，保留 `cleanup_pending=true`；仅旧范围文字相等不能证明它仍是代理拥有的 marked text。

设备 SDK `IMKInputController.h` 说明：`recognizedEvents` 仅返回默认 KeyDown 时，IMK 自行处理组词范围外的点击并发送 `commitComposition:`。这不等于控件已经失焦。build08 显式注册 KeyDown、左/右/其他 MouseDown，在 `handleEvent` 内先按原严格归属检查取消，再返回 `NO` 让本机事件继续；没有放宽 marked range 或文本校验。

`safari-focus08b/` 验证了这次修复：输入法 PID 12319 在 uptime `22195.245` 记录 `reason=local_key_or_mouse`、`cleanup_ok=true`；客户端 id 7 读回 `composition_id=null`、`cleanup_pending=false`。本轮原文为 `Safari 中文中文输入🙂 nihaonihao`（26 UTF-16 单位，末尾两段来自前两次失败），新组词曾为 `[26,5]`；点击后截图中的 textarea 回到这份原文，并出现点击后的焦点事件。旧残留没有被追溯删除。`safari-focus08/` 未在组词期间及时点击，只验证了正常 release，不能计为本机点击成功。

同一 build08 的 `safari-cancel08/`、`safari-commit08/` 回归通过：取消回到 26 单位基线；提交后长度为 33、选区 `[33,0]`，没有剩余组词。本轮本机点击证据只覆盖 Safari 页面中这一次左键操作；未覆盖右键、中键、其他窗口/APP 点击、睡眠或更新期间的重入切焦点，不能宣称所有本机失焦均能取消成功。

## 候选定位的边界

`attributesForCharacterIndex` 的索引相对当前组词，长度为 n 时只有 0 到 n−1 的字符索引有效。TextEdit 和 Safari 的逐索引实测均为：合法字符返回有效矩形，n 返回全零。不能把插入点序号直接当字符索引，也不能用末字符位置加估计字宽来声称获得准确末尾光标。

另测公开的 `firstRectForCharacterRange:actualRange:`：TextEdit 包装返回值与同位置的 line-height 矩形在 Y 上相差一行高度；Safari 返回无效矩形。尚未定位这一包装差异的底层原因，因此最终路径不使用它，也不添加像素补偿。诊断源码快照为 `ime-proxy-build04.m`，相关逐索引数据保存在 `textedit-geometry05/`、`textedit-attributed01/`、`safari-attributed01/`。

最终候选锚点使用 IMK index 0：有组词时是组词起点，无组词时是当前插入点。协议明确给出 `candidate_anchor_rect`、`candidate_anchor_kind` 和 Quartz 全局左上坐标；客户端按捕获窗口的 `source_rect` 映射到视频区域，再交给 Windows 原生候选界面。它不是“精确跟随组词内部光标”的实现。

现用 egui 的 Preedit 事件只提供字符串，丢失 winit 提供的 preedit 光标/选区信息；实验按末尾选区发送，未传递 Windows TSF 的分段、属性或候选列表。不能据此宣称与 Windows Remote IME 完全等价。

## 所有权和取消

IMK socket 仅同 UID 可连接，目录 0700、socket 0600、单连接；没有另开网络监听。IPC、controller 和组词状态在 AppKit 主队列。请求、文本和队列有界，不轮询文档。

host 校验当前输入 epoch，绑定 attach 的 PID；代理再核对当前前台应用、活跃 controller、context generation、composition ID 和递增 sequence。取消只清除代理自己创建且读回范围及文本一致的 marked text，不重写整个文档。实验仅允许 TextEdit、Safari、MacFixture，开始时要求已知的折叠选区。

改变目标、释放控制权和 pointer-down 前，host 等待 IMK 取消屏障；5 秒仅用于判定清理失败并关闭连接，不增加正常输入批处理延迟。任一本地 socket EOF 关闭成对连接。生命周期变化时代理请求取消，不主动确认尚未选择的组词；如果应用已结束标记或归属无法确认，代理保留失败状态而不删除普通文本。应用自身结束标记的行为仍受上述已测边界约束。重连不重放 Commit。

Windows 客户端把后续普通键与新组词排在前一轮远端终态之后，避免确认中文后英文/回车抢先到达。上下文撤销还关闭本地旧组词的接收，须经过新的本机 IME 生命周期才能绑定新上下文；仅丢弃远端队列不足以保证这一点。

## Windows GUI 用户验收与剩余范围

Windows GUI 已在本机启动，附着 Safari PID 9215 / window 982，开启 **Native IME experiment**。验收入口为 `AnyRemote Mac — JPEG interaction lab` 右侧远端文本框；窗口失焦会释放控制权，返回后按 **Claim control → Activate**，再点击文本框。请用本机中文输入法分别检查选词提交、Escape 取消、确认后快速英文/回车及下一段中文，核对候选位置、重复/漏字和取消残留。准备状态截图为 `gui01-ready.png`。按用户要求保留 VNC 页面、连接和测试窗口；临时 `caffeinate -di -t 7200` 保持唤醒，不修改自动锁屏设置。

2026-10-14 用户确认：右侧远端 Safari 编辑时已有 Windows 本地候选界面，英文直接输入正常。本次沿用原 GUI 进程 PID 98680 和下表原二进制，没有部署新修复。设备 IMK 日志同时记录 `gui-3-1` 的原生 marked range 从 `[40,1]` 经 2、4、5 更新到 `[40,6]`，随后一次提交 2 个 UTF-16 单位；`gui-3-2` 在 Begin 后另一次直接提交 2 个单位。这补上了实际 Windows IME → QUIC → Mac IMK 的联合设备证据。日志快照为 `retry20261014/gui01-user-success.log`、`ime-user-success.jsonl`。

用户最初两次反馈中英文均无响应但 Send Text 可用；早期网络日志没有相应组词或普通按键回执。关闭实验开关后代理执行的单个 `n` 对照成功，id 1165/1166 为 Mac keycode 45 的 DOWN/UP，Safari 长度 37→38；用户重新打开实验开关并聚焦后确认上述成功。源码中等待 Enabled 的 gate 存在阻挡普通键的状态路径，但旧日志没有本机 Enabled/Disabled、焦点和 gate 状态，**不能将其认定为前两次失败的根因，也不能因本次成功声称该问题已修复**。没有为此添加未验证的 IMM 取消逻辑或替换当前可用程序。

候选框精确位置、快速中英文/回车/下一段组词顺序、用户 Escape 取消后是否无残留及反复切焦点尚未逐项验收。日志 id 1317 另有一次 pointer 被 `Session point is covered by another app or a non-target overlay` 拒绝，这是已有命中保护；现有证据不确定具体遮挡对象，不把它归为输入法提交失败。后续还应覆盖任意第三方应用、非折叠选区替换、多行/多屏/缩放、完整 UTF-16 选区和 TSF 属性、密码控件、稳定安装升级，以及本机接管的其他事件路径；没有用 TextEdit/Safari 两个样本代表全部应用兼容性。

后续由用户操作测试窗口，代理仅做后台代码、日志及连接检查，不再自行操作、切换或重启用户正在使用的窗口。

## 构建与检查

最终 Windows 实验程序构建、格式检查及 22 项测试通过；WSL Unix 路径 12 项测试通过，包含可选 IMK socket、epoch 校验、取消回执屏障和成对 EOF 清理。Mac Rust host 实际构建通过；原生 IMK build08 经 Clang 编译、临时签名及严格签名检查后完成上述 Safari 回归。这些检查不代替 GUI 用户验收。

| 产物 | SHA-256 |
| --- | --- |
| Windows `anyremote-mac-link.exe` | `3a5995da34e787e5d1eb89652705ec413a88ea97b5ee30e28a52f0695ec7c158` |
| Mac build08 `AnyRemoteInputLab` | `e2ae1fd0a9de5c3459052fd328ba40bf4b7a1aa7da75090bab3c8108f92ecf16` |
| build08 `ime-proxy/main.m` | `50f6e8ccaa2edecc48a4d3f7a9445ff060268447f6ff972ecdf02c07c86fa29d` |

设备构建、输入源与桥接日志已回收至 `remote-results/`，各版 IMK 日志位于 `native-logs/`。运行中的日志副本是回收时的快照，不代表后续用户验收已记录完毕。

依据包括设备 SDK `IMKInputSession.h` / `TextInputSources.h`、[Apple IMKServer](https://developer.apple.com/documentation/inputmethodkit/imkserver)、[Apple NSTextInputClient](https://developer.apple.com/documentation/appkit/nstextinputclient)、[Fcitx 的字符索引处理](https://github.com/fcitx-contrib/fcitx5-macos/blob/a5cb40f52fde1e6ba2ac94cdc3c663026c59cad2/macosfrontend/macosfrontend.swift#L215)及 [azooKey 作者的 attributed-string 记录](https://zenn.dev/azookey/articles/d06b4ee8039ba9)。外部实现用于形成对照假设，本机结论以上述原始结果为准。
