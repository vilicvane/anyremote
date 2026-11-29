# Windows 远端文本能力

Windows 客户端的独立映射窗口使用本机输入法和候选栏。获得键盘控制权的
普通 APP 可通过远端 TIP 接收原生组词，支持一次性插入的编辑框可接收已提交
的 Unicode 文本。远端尚未确认可编辑目标、拒绝文本编辑或目标失焦时，映射窗口
解除本机输入法关联。持有键盘控制权时按物理键转发，可编辑目标重新确认后再恢复
原输入法上下文。调试客户端的 JSONL 入口可独立测试协议与故障处理。

在 UI2 和 VIEW2 上，对同一个只读编辑框输入 Q、A、4、9、退格、2、回车。
客户端使用微软拼音中文模式。旧版漏掉了 Q 和 A 的按下和抬起；`60282b4`
下，源窗口收到了全部 14 条消息，扫描码逐项匹配。
[只读控件的新旧对照](../artifacts/paired-input-20261128/keys-60282b4/comparison.json)

远端编辑器能接收组词时，语言模式仍由本机输入法决定。在双标签 Terminal 上，
轻按一次 Shift 将本机微软拼音从中文切到英文，键盘布局保持 0804。在点击正文、
切换标签和两次换序前后共五次输入同一键序列，每次都由当时选中的标签收到。
[两端模式与实收按键](../artifacts/paired-input-20261128/keys-60282b4/terminal-key-traces.txt) · [标签与捕获状态](../artifacts/paired-input-20261128/keys-60282b4/terminal-english.json)

Host 仅为已选 APP 窗口家族中具有前台焦点的目标打开文本会话，并校验已确认的
键盘 epoch。完整桌面映射的文本请求返回 `Unavailable`。管理员窗口的键鼠
代理目前没有对应的 TSF 接口。

整桌面保留物理键鼠输入。当前 Host 即使配置了 APP 文本服务，也不会公布
`Welcome.desktop_text`。客户端已能把该可选能力下的请求绑定到已呈现的显示器帧、
唯一前台 APP 和输入几何版本。要启用它，源端还需要对本次受管 Host 实例及普通用户
已启用的同一前台编辑上下文作可撤销的独立确认。切换视图会先结束原 APP 文本租约。
目前这条路径未做双机拼音验收，已部署的 APP TIP 保持 ABI 2。

## 包与状态归属

- `anyremote-text`：平台无关的 UTF-16 文本模型、上下文、组词事务和类型化失败。
- `anyremote-windows-text`：持有 `TrackedWindow` 强身份的非阻塞会话。独立工作
  线程执行 TIP 接入、异步 edit session 请求和清理，通过有界事件交还结果。
- `apps/windows-text-service`：匹配的 TIP DLL 和显式安装工具。新 CLSID、profile
  与 IPC 命名空间独立于预研版本，安装不改变系统默认输入法。
- `anyremote-session` 和 Windows host：认证、APP/family 授权、键盘控制租约、
  文本 generation 与实际窗口几何绑定。客户端不能提交任意 HWND 或 DLL 路径。

公共包不依赖 `research/`、QUIC 或调试客户端。Windows 库依赖控制库已有的窗口
生命周期，不另建一套可被 HWND 重用绕过的目标身份。TIP 部署是单独动作；调用
库不会安装组件、提权或修改默认输入配置。

## 文本与键鼠如何协调

每次 Text Open 分配新的 host generation，绑定 attachment、已确认的键盘 epoch
和获焦窗口的 UI 线程子树。TIP 自身维护编辑上下文 epoch、composition ID 和
连续操作序号；这些身份各自解决不同层次的失效，不能相互替代。

客户端先建立输入控制权，再打开文本会话。host 一次仅接受一个在途文本请求，
背景上下文通知合并为最新状态。取消、失焦、成员移出 family、切窗和断连立即
撤销后续写入，键鼠 UP 不等待 TSF。控制租约保持 Releasing，直到键鼠和文本
分别确认清理完成。正常在途清理用 `TextCleanupInProgress`，失败或未知结果用
`CleanupPending`，不通过诊断字符串决定是否继续切换。

单纯平移会更新插入点的几何绑定；尺寸或布局版本变化则撤销文本会话，并在
联合清理完成后要求新的输入屏障、键盘 epoch 和文本 generation。编辑器也可能
主动结束组词并保留其正文，此时报告 `app_ended` 终态；适配层不能再把这些正文
当成仍由自己持有的预编辑而删除。主动 Cancel 和断连清理只处理仍属当前 lease
的原生组词，不能覆盖应用后来做的修改。

成功执行、明确拒绝和结果未知分别报告。未知的提交结果绝不重放；清理失败也
不能通过丢弃 worker 或新建 session 掩盖。逻辑 Detach 可以先返回，客户端须
处理后续文本清理事件和 Lease 变化；控制与输入通道间不假定到达顺序。

`Session::revoke`、`close` 和 Drop 都不等待编辑锁。需要确认清理的调用方保留
session 并读取 Closed 事件；Drop 本身不是原生清理完成证明。host 退出前释放
输入，再有界等待文本收尾，无法确认时明确记录。

显式 Detach 与所有者退出通知共享同一清理事务。先在原生写锁内取消仍持有的
组词，再退出 edit callback 后恢复目标线程原来的输入 profile。恢复必须得到
`S_OK`，且复读的 profile 类型、语言、CLSID、GUID 和 HKL 与原值一致，才确认
Complete。取消中的后台只读查询按取消处理，不伪报超时；已发送写操作的未知
结果仍保留为 OutcomeUnknown。失败会保留原始 HRESULT 和有界诊断信息。

如果撤权与已派发的 Attach 回复同时到达，worker 在原期限内读取这条回复。目标确认尚未接管就拒绝时，可以结束本次清理。目标已经接管时，仍须得到原生分离回执或原目标进程退出证明。回复缺失、超时或回滚结果未知时继续保持 Pending。Windows 事件回归覆盖了撤权时接受、拒绝和缺少回复三种情况。

2026-11-29，A9457 上的旧版 `3f14530` 在全部映射分离后仍保留附件 3 的租约。源端左键已经抬起，前台和原 Terminal 线程均无鼠标捕获。`WindowsSessionStatus` 给出的原因是等待文本 Attach 回复时收到撤权；只读检查确认文本线程仍在等该租约的释放事件或原 Terminal 进程退出。现场没有保存目标对 Attach 的回复。回归用真实 Windows 事件分别重现了旧库丢弃已经写好的回复，以及没有任何回复的情况。[会话状态](../artifacts/drag-visual-release-20261129/workstation-precut-windows-status.json) · [源端观察](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/native-before.json) · [等待目标](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/text-target-06.txt)

每个原生调用的派发与编辑锁等待共用三秒期限；host 退出前最多等待八秒收尾。
客户端正常断开触发即时撤销；强杀客户端依赖已有 QUIC 的三十秒空闲检测期限，
检测到连接失效后再执行清理。这些期限用于失败检测和收尾，不用于正常输入批处理。

## 接口与诊断

协议沿现有输入通道传递 `InputCommand::Text`，使用独立 `TextResult` 回执，不能
冒充键盘批次 ACK。调试客户端提供以下 JSONL 命令；实际 attachment 和键盘
epoch 来自已有连接状态，generation/context 从前一次响应取得：

```json
{"id":101,"cmd":"text-open","window_id":1}
{"id":102,"cmd":"text-snapshot","generation":1}
{"id":103,"cmd":"text-apply","generation":1,"operation":{"kind":"begin","context":1,"composition":1}}
{"id":104,"cmd":"text-apply","generation":1,"operation":{"kind":"update","composition":1,"serial":1,"preedit":{"text":[20013,25991],"cursor":2,"attributes":[0,0]}}}
{"id":105,"cmd":"text-apply","generation":1,"operation":{"kind":"commit","composition":1,"serial":2,"text":[20013,25991]}}
{"id":106,"cmd":"text-close","generation":1}
```

普通 EDIT 或不适合原生组词的选区使用一次性 `insert`，包含当前 context、新的
transaction ID 和 UTF-16 text。它与 composition 共用单调 ID 域，不能重用编号
重复提交。只读或敏感输入的能力与拒绝结果由原生上下文明确报告。

`TextContext` 发布有界周边文本、选区、输入提示和插入点；敏感字段不发布正文、
选区或插入点。窗口级几何仍属于已授权画面的信息。默认日志只保留文本长度
等元数据，不记录周边正文或提交文本。
插入点使用远端物理屏幕坐标。异步操作前后几何不一致时不发布旧插入点；host
再校验位置、布局与输入版本。客户端将 `TextGeometry`
与实际呈现的同窗口、同位置、布局及输入版本的 surface mapping 关联。映射
窗口按视频裁剪及客户区缩放转换插入点，布局不匹配时恢复系统候选位置。

映射窗口在本机 IMM 消息中读取 RESULTSTR、预编辑、UTF-16 光标和显示属性。
每次只有一个文本请求在途，尚未发出的相邻预编辑可以合并，提交和取消保持
顺序。键盘路由在 TranslateMessage 前确定，并沿用到对应按键释放。远端支持
原生组词时由目标 APP 绘制预编辑。仅支持插入时使用本机组合界面并发送一次
提交。输入法尝试在缺少文本能力的区域启动时，映射窗口的标题会显示提示。
输入提示和文档上下文来自当前编辑字段的缓存。切窗、断连或失焦会撤销本机
组词并清除缓存。任意选区的再转换需要文档版本协议，目前未开放。

## 部署与验收

构建 `anyremote-windows-text-service` 得到 DLL 与安装工具；TIP 的机器级注册
需要管理员权限，目标用户的启用和目标 UI 线程的临时激活是独立阶段。正式
安装器的命令与卸载边界见部署包 README。host 通过显式
`--text-service ABSOLUTE_TIP_DLL_PATH` 启用能力，未配置时返回 Unavailable。

安装工具通过 Windows 的实际计算机名限定在 `ANYREMOTE-LAB`、`ANYREMOTE-A9457` 和 `ANYREMOTE-VIEW2`。
先以管理员执行 `install --dll ... --record ...`，
再以目标交互用户执行 `enable --record ...`；运行时只检查启用状态，不替用户启用
profile。结束后先停本轮测试进程，目标用户执行 `disable`，管理员执行 `uninstall`。
完整命令见 [部署包 README](../apps/windows-text-service/README.md)。

`anyremote-windows-host --text-fixture` 仅在 ANYREMOTE-LAB 或 ANYREMOTE-A9457 创建自己的 RichEdit、
EDIT 和焦点控件。验收依据控件原生正文、选区、TSF composition 观察和键鼠
回执，不能只凭协议 Accepted 判定编辑已完成。

```powershell
./scripts/Test-RemoteText.ps1 -BinaryDirectory C:/AnyRemoteLab/text/binaries -TipDll C:/AnyRemoteLab/text/binaries/anyremote_windows_text_tip.dll -EvidenceDirectory C:/AnyRemoteLab/text/evidence-new
```

映射窗口专项使用同一版的 Host、debug-client 和 `cargo test --release -p
anyremote-debug-client --lib --no-run` 生成的测试 EXE。在已启用该版 TIP 的
实验 VM 内，以普通交互用户运行。脚本创建本轮专用身份，源编辑器保留在
控制台，映射窗口在同一会话的独立桌面上运行。

```powershell
./scripts/Test-MappedRemoteText.ps1 -BinaryDirectory C:/AnyRemoteLab/text/binaries -ViewerTestExe C:/AnyRemoteLab/text/viewer-test.exe -TipDll 'C:/Program Files/AnyRemoteText/anyremote_windows_text_tip.dll' -EvidenceDirectory C:/AnyRemoteLab/text/mapped-new
```

在 ANYREMOTE-A9457 上，源 RichEdit 独立观察到种子文本 `S|` 后的 `ni` 组词、
提交“你”及第二次组词的取消；普通 EDIT 收到一次 UTF-16 代理对 😀。
这项验证经由实际的 EmbeddedClient、QUIC、Host 和 TIP，组词输入由测试驱动。

本机系统输入法另用已安装 Microsoft Pinyin 和简体中文 Basic 输入组件的实验
VM 验收。将实验控制台切到 Microsoft Pinyin 后，设置
`$env:ANYREMOTE_VERIFY_PINYIN='1'`，运行上述测试 EXE 的
`--ignored --nocapture microsoft_pinyin_selects_a_candidate_on_the_mapped_surface`。
测试向自己的前台映射窗口发送真实键盘事件。实测 `nihao` 的逐段预编辑、
候选通知、空格选中“你好”一次以及下一次 Escape 取消均符合预期；两次组词
均无 raw 键泄漏。这项测试观察客户端消息，候选位置另由 Win32 IMM 的
设置／读取回归验证。未对候选窗截图做像素比对。

2026-11-22，UI2 上的 Carbon 映射 VIEW2 的普通权限 RichEdit。客户端与源
窗口均为 96 DPI。输入 `nihao` 时，源端原生控件读到 `ni'hao` 和活动
composition；客户端截图显示微软拼音候选栏紧邻插入光标下方，第一候选为
“你好”。按空格后，源控件实际读到 UTF-16 `4F60 597D`。再次输入 `ni`
并按 Escape，原控件保留“你好”，composition 归零。双机记录及两次候选截图
见 `artifacts/desktop-mode-20261122/pinyin-roundtrip-proof.json` 和同目录的
`popup-pinyin-{nihao,ni}.png`。该轮候选栏位置观测仅覆盖 96 DPI。

Windows TSF 的异步锁与原生组词机制依据微软文档：
[RequestEditSession](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession)、
[Compositions](https://learn.microsoft.com/en-us/windows/win32/tsf/compositions)。
以上测试覆盖普通权限、同架构的指定编辑控件。管理员 APP、安全桌面和候选窗
跨物理显示器移动仍需专项验收。

## 本轮验证记录（2026-10-23）

最终 VM 使用同一轮 `binaries-09`，原生编辑结果由独立 fixture 读取，不依赖协议
回执推断。完整索引在忽略目录
`artifacts/remote-text-20261023/acceptance-final.json`，各轮保留 `result.json`：

| 验收 | 最终证据目录 | 结果 |
| --- | --- | --- |
| 远端文本 | `run-08` | 13 项通过，覆盖中文/emoji/组合字符、取消、重复及跳号拒绝、选区提交、普通 EDIT、只读/密码字段、应用主动结束组词、平移/缩放、断开/重连及强杀客户端 |
| 布局变化清理 | `resize-probe-04` | 真实 F23 UP、原文恢复、原生 composition 归零，原输入 profile 五元组精确恢复 |
| 普通控制 | `regression-normal-03` | 15 项通过 |
| 窗口家族与 viewer focus | `regression-family-02` | 12 项通过 |
| 媒体进程隔离 | `regression-media-02` | 7 项通过；媒体阻塞时按键/鼠标 UP 约 33 ms、Detach 约 60 ms，约 5 秒后确认回收测试媒体子进程 |

最终文本轮次的 11 次在途清理全部到达 Complete，没有 OutcomeUnknown；这只是
该轮观测结果，协议仍保留未知写入和失败清理的明确状态。显式 Focus reset 的一次
恢复由客户端状态测试覆盖；最后一次 VM 普通回归没有再次触发该竞态。viewer
交互回归通过自有窗口 WndProc 触发，不冒充本机物理鼠标验收。

安装、启用、禁用、卸载及重装流程已验证。最后禁用并卸载本轮 TIP，八处注册树
与基线一致，原预研 TIP 未改动，用户已有的禁用偏好保留；本轮测试任务和进程
均为零。证据为 `registry-final-09-comparison.json` 和 `owned-cleanup-final-09.json`。
本机 `REPRODUCE.md` 保存匹配二进制和新 ownership record 的重跑步骤。

Windows workspace 测试、文档示例、严格 Clippy/rustdoc 和 Rust 1.88 检查通过；
Linux 可移植模块测试、严格 Clippy 和 workspace 编译通过。最后修改的原生库、
安装器和客户端分别补跑了对应检查。公共包通过打包后的独立构建。

本轮 VM 为 96 DPI，未验收不同缩放显示器之间的切换，也没有人为延迟原生
edit grant 的确定性 fixture。已验证持键与预编辑的独立清理，不据此宣称所有
第三方文本控件的编辑锁时序均已覆盖。过程中一次 VM GPU/VMBus 蓝屏发生于新
TIP 与 fixture 安装之前；独立诊断保存在 `environment/blue-screen/diagnosis.md`，
未将其算作文本修复成果，也未修改驱动或系统服务。


### 映射 Terminal 的本机候选栏

普通双机配对在 96 DPI 使用微软拼音。让映射窗口保持前台，由同一测试进程输入 `nihao`、截取组合中的画面，再按 Esc。在 Windows Terminal 和 RichEdit 两个映射里都看到了本机候选栏。分开启动截图进程会短暂改变前台，导致组合提前结束，因此验收同时检查输入前后前台窗口的身份。[Terminal 实拍](../artifacts/mapped-interaction-20261128/product-candidate.png) · [RichEdit 实拍](../artifacts/mapped-interaction-20261128/rich-ime.png)

工作站报告缺少候选栏时，映射窗口使用 192 DPI，源 Terminal 进程已加载的文本服务 DLL 与当前注册路径不同。这两项差异尚未定位为原因。复验要记录源应用持有的文本上下文、本机映射窗口的实际 DPI，以及组合期间候选栏是否可见。[源进程与注册路径](../artifacts/paired-input-20261128/text-registration-01.json)

在 ID4 上，把客户端原生视频子窗口移到实际 192 DPI 的扩展屏工作区。测试提供固定的编辑上下文和插入点，通过微软拼音输入 `nihao`。截图中第一候选“你好”位于插入点下方；按空格提交一次，下一次组词按 Esc 取消，两次均未向应用转发原始字母键。该机最初已注册拼音，但缺少 Windows 简体中文基本输入组件；安装该组件后才收到预编辑。释放测试窗口后，租用显示器恢复到 96 DPI。此项验证覆盖客户端原生候选界面，用户工作站的 Terminal 会话仍需单独核对。[候选栏实拍](../artifacts/mapped-interaction-20261128/id4-candidate/candidate-192-03-candidates.png) · [输入回执](../artifacts/mapped-interaction-20261128/id4-candidate/candidate-192-03-probe.stderr) · [窗口与显示器还原记录](../artifacts/mapped-interaction-20261128/id4-candidate/candidate-192-03-report.json)

同一块 192 DPI 显示器上，再从启动器打开另一台机器的真实双输入框窗口。首次点击输入区后，源端采样显示焦点先为空，组词期间位于根窗口；两个编辑控件在按空格后均为空，组合中的映射画面也没有拍到候选栏。这次操作没有进入可编辑上下文。复测时应先确认被点击的编辑子窗实际获得焦点，再比较候选位置和最终文本。[映射画面](../artifacts/mapped-interaction-20261128/id4-candidate/cross-d7f2c57dff50447baebb03c5781ce003/candidates.png) · [源端四阶段焦点与输入回执](../artifacts/mapped-interaction-20261128/id4-candidate/cross-d7f2c57dff50447baebb03c5781ce003/source-input.json)

正式包 `e13d2d9` 通过启动器映射另一台机器的 Windows Terminal。客户端视频子窗实际为 192 DPI，微软拼音在输入行下方显示候选；按空格选中首项并回车，源标签实收“你好”。再输入 `ni`、按 Esc 后回车，源标签收到空行。同版双机 RichEdit 也有独立截图与源端文本回执。[Terminal 候选栏](../artifacts/mapped-interaction-20261128/id4-terminal/cross-e09aa688b6814f129fa4124806e392bd/candidates.png) · [Terminal 两次收件回执](../artifacts/mapped-interaction-20261128/id4-terminal/cross-e09aa688b6814f129fa4124806e392bd/source-cancelled.json) · [RichEdit 候选栏](../artifacts/mapped-interaction-20261128/id4-candidate/cross-f92fb192d4b043cabf3852c9e66fca3e/candidates.png) · [RichEdit 提交结果](../artifacts/mapped-interaction-20261128/id4-candidate/cross-f92fb192d4b043cabf3852c9e66fca3e/source-committed.json)

另一次先把远端焦点放到测试按钮。客户端点击之前，源窗口仍报告按钮持有焦点；一次物理点击后，源点 `(350, 267)` 命中 RichEdit，键盘焦点也随之移入。提交和取消的回执应取组合结束后的稳定状态。此次按 Esc 后连续读取源控件，最终只有已提交的“你好”，活动组合数为零。[点击前](../artifacts/mapped-interaction-20261128/id4-candidate/cross-82358032a64249a5b91bc25abceea680/source-untouched.json) · [单击后](../artifacts/mapped-interaction-20261128/id4-candidate/cross-82358032a64249a5b91bc25abceea680/source-first.json) · [取消与稳定终态](../artifacts/mapped-interaction-20261128/id4-candidate/cross-82358032a64249a5b91bc25abceea680/cancel-settle.json)
