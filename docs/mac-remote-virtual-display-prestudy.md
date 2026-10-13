# macOS Remote 虚拟显示器设备预研

日期：2026-10-13。状态：完成 `display-lifecycle01`、`display-move02` 与 `display-crash01`。在本机以私有 `CGVirtualDisplay` 创建一个非主屏、非镜像的 1280 × 720、1× 显示器；正常释放有进程内生命周期与显示列表恢复记录，对自有 helper 的 SIGKILL 后则以独立进程确认显示状态恢复。同一 fixture 进程与 Canvas 窗口可移入该屏，并在移除后继续捕获。当前 probe 没有适配内容尺寸变化：1× 窗口只占固定 2× 输出缓冲的左上四分之一，其余为黑底。

本文只记载这台设备的有界实验，不是正式 macOS 后端、独立虚拟登录会话或生产部署验收。首轮捕获／输入和完整环境见 [首轮设备预研](mac-remote-prestudy.md)；锁屏及切出会话的证据见 [会话设备预研](mac-remote-session-prestudy.md)。会话切出时系统提供的显示器与本 helper 创建的显示器须按 ID、时间和所属实验区分，不能合并解释。

## 设备与实验范围

沿用首轮 MacBook Pro `MacBookPro18,2`，Apple M1 Max／32 GB；系统原始记录为 macOS `27.0.1`、build `26A434`，CLT SDK `15.5`。物理主屏 ID `1` 的逻辑模式为 `1728 × 1117`，模式像素为 `3456 × 2234`，backing scale 为 `2`。SDK、运行系统和声明的最低部署版本是不同维度，本轮不验证 macOS 14 兼容性。

独立 helper 位于 [`experiments/mac-remote/virtual-display/`](../experiments/mac-remote/virtual-display/README.md)，以 Objective-C／AppKit 构建、ad-hoc 签名，通过 Launch Services `open` 启动。bundle ID 为 `dev.anyremote.research.VirtualDisplayProbe`。它不请求捕获、辅助功能或输入权限，不调用系统显示配置接口改变主屏、镜像或已有屏幕分辨率，也不移动第三方窗口。显示器附加／移除仍会触发系统布局处理，因此不能承诺所有 APP 的窗口位置保持不变。

已有授权的 capture/input probe 没有因这轮实验重建。fixture 单独增加了仅控制自身 Canvas 的 `move-to-display`／`restore-frame`，校验目标为在线、活动、非主屏，并保存原 frame；屏幕参数变化、有限期限或退出会触发恢复。独立命令发送器先校验目标 PID 的 fixture bundle 身份，发送日志本身不作为交付确认。

两次移动实验均使用 fixture PID `7638`、Text `673`、Canvas `674`。进程与窗口 ID 相同，不代表跨不同实验的初始位置相同：`display-move02` 的 Canvas 原位置为 `(560,434)`，`display-crash01` 为 `(653,150)`。尺寸都为 `700 × 508` points。

## 私有 ABI 与有界生命周期

私有类及调用顺序参考 DeskPad 上游固定提交 [`c3349f0e237e000cb4826fb3ea1cdd1c44949461`](https://github.com/Stengo/DeskPad/blob/c3349f0e237e000cb4826fb3ea1cdd1c44949461/DeskPad/CGVirtualDisplayPrivate.h)。helper 在调用前逐项检查 runtime 类、selector、参数及返回类型；不接受未识别签名，也不自动猜测备用 selector。

`display-preflight01` 拦截了一个实际差异：DeskPad 对 `initWithWidth:height:refreshRate:` 的宽高声明为 `NSUInteger`，arm64 编码 `Q,Q,d`；这台系统返回 `I,I,d`。本轮按实测把两个参数改为 `unsigned int`，其余检查保持不变。随后创建实验的 16 个 ABI 检查全部通过。签名匹配只支持本次调用约定，不证明私有 API 在其他系统版本上的语义稳定性。

每轮只请求一个 `1280 × 720`、1×、60 Hz 模式。`--duration` 是正常清理的请求期限，主队列调度可能延后；另在 `main` 安装 `SIGALRM`，于 `ceil(duration + 10)` 秒执行直接写日志 FD 的静态紧急记录并 `_exit(70)`。正常路径先释放强引用，再分别检查弱引用清空、显示器 ID 消失和原屏记录恢复。对象已经 dealloc 不等于 WindowServer 已移除显示器。

## 正常创建与释放

下表时长均为日志中同一设备 `uptime_seconds` 的观测差值，不是性能承诺。创建耗时从 `create_requested` 至 `virtual_display_ready`；释放耗时从 `release_requested` 起算。

| 实验 | helper PID／display ID | 创建至 ready | 至弱引用清空 | 至显示器移除且 baseline 恢复 | 最终状态 |
| --- | --- | --- | --- | --- | --- |
| `display-lifecycle01` | `7576`／`6` | `422.271 ms` | `0.913 ms` | `56.540 ms` | `cleanup_verified`、exit `0`。 |
| `display-move02` | `7731`／`7` | `401.556 ms` | `1.879 ms` | `48.709 ms` | `cleanup_verified`、exit `0`。 |

两次新屏均实际记录为在线、active、非 builtin、非 main、非镜像；全局 Core Graphics bounds 为 `(-1280,0,1280,720)`，mode 的逻辑和像素宽高均为 `1280 × 720`，报告刷新率为 `60 Hz`。该模式属性不等于测得了 60 fps 呈现。

每轮 helper 的 9 份含 `snapshot` 的记录中，物理 display `1` 的完整记录均与 baseline 相等，`main_display_id` 始终为 `1`；最终只剩 display `1`。完整下载的 `display-move02/session.jsonl` 有 132 份显示快照，没有记录物理屏属性变化，其中 43 份含 `[1,7]`、89 份仅含 `[1]`。此处的 baseline 一致只覆盖采样到的 ID、active／main／mirror、bounds、mode 等字段，不代表每项系统设置都经过检查。

两次 `deallocation_observed` 中仍分别列有 display `6`／`7`；后续 `cleanup_verified` 才确认其消失。因此报告中的清理结论来自后续显示列表，不能缩写成“引用释放就已清理”。请求 10 秒和 35 秒的两轮，实际从 start 至 stop request 分别为 `10.621 s`、`36.863 s`；没有触发硬截止。

## 同一窗口的移入与返回

`display-move02` 在 `uptime = 9957.556470` 记录 `canvas_moved_to_display`：目标和实际 display 均为 `7`，`move_verified: true`，Canvas `674` 从 `(560,434,700,508)`、2× 移到 `(-990,488,700,508)`、1×。日志明确使用 Cocoa 左下原点的屏幕 points，不能直接与 Core Graphics 左上原点的显示器 bounds 混用。

移除 display `7` 后，AppKit 先在 `9990.414796` 的 `window_screen_changed` 报告同一 Canvas 已回到 display `1`、2×、原 frame；fixture 随后在 `9990.416532` 才收到并记录 `display_layout_changed`，调用自己的恢复代码，在 `9990.431715` 记录 `exact_previous_frame_restored: true`。因此本次系统已经先行安置了窗口，fixture 再确认并设置保存的 frame；不能把实际回位全部归因于 fixture 的恢复逻辑。

这次布局通知中 `NSScreen` 已只列 display `1`，同条记录的 `CGDisplayIsOnline(7)` 仍为 true，属于两处状态观测没有原子一致性的实际证据。最终判断使用 helper 后续在线列表和窗口的实际 screen／frame，不依赖这条中间状态。

## 跨越创建、移动与移除的采集

`display-move02/across` 的 probe PID `7720` 始终捕获 fixture PID `7638`、window `674`，没有重建流。共 `1,763` 个 complete 帧、`366` 次相邻采样 hash 变化，全部 status `0`，帧序号连续、PTS 严格递增，无 `stream_error`，exit `0`。首末 PTS 跨 `60.418 s`，按 complete 间隔算约 `29.164 Hz`；重复完整缓冲不等于新的应用画面或端到端呈现帧率。

下表按 callback 的单调时间分段，右边界不包含在该段；changed 在整条流上比较相邻 hash，因此跨段第一帧若变化，计入后段。恢复边界使用 fixture 明确的恢复确认，包含系统先行回位过程的最后几帧可能仍归在前段。

| 阶段 | callback 时间区间 | 帧序号 | complete | changed |
| --- | --- | --- | --- | --- |
| 虚拟屏 ready 前 | `[9951.574546,9954.027023)` | `1–65` | `65` | `41` |
| ready 后、移动前 | `[9954.027023,9957.556470)` | `66–169` | `104` | `53` |
| 虚拟屏上动画运行 | `[9957.556470,9981.549178)` | `170–873` | `704` | `267` |
| 动画停止后、恢复确认前 | `[9981.549178,9990.431715)` | `874–1133` | `260` | `3` |
| 恢复确认后 | `[9990.431715,10012.014133)` | `1134–1763` | `630` | `2` |

最长相邻 PTS 间隔为 `278.913 ms`，发生在创建期间的帧 `62→63`；移动边界 `169→170` 为 `33.326 ms`，恢复确认边界 `1133→1134` 为 `98.607 ms`。这排除了本轮整段停流，但不能宣称无短暂停顿。fixture 动画实际记录 `457` 次刺激更新，持续约 `30.133 s`，目标频率 30 Hz 不是实测更新频率；动画结束后仍有 5 次 hash 变化，日志没有逐帧保存画面，不能将这些变化全部归因于某个具体绘制动作。

另外两条独立短流也指向原 Canvas：

| 流 | probe PID | complete／changed | 解释 |
| --- | --- | --- | --- |
| `on-virtual` | `7744` | `94 / 32` | 1× 虚拟屏上的动态内容，首末 PTS 跨 `3.179 s`。 |
| `after-removal` | `7763` | `95 / 0` | 动画早已停止；本轮静态画面的采样 hash 一致，且与 across 最后一帧相同。不能用它证明移除后动画更新。 |

hash 只采样固定像素网格。changed 支持采样内容发生变化，未变化不证明所有像素一致；这些实验不包含编码、网络、客户端渲染或端到端延迟。

## 1× 像素与倍率适配的实际局限

三个流的配置和全部帧缓冲均为 `1400 × 1016`。probe 源码直接按窗口 points 乘以 2 配置输出，没有根据当前 backing scale／内容矩形更新。已查看 `on-virtual/first-frame-7744.png`：真实 `700 × 508` 的 1× Canvas 只占输出左上四分之一，其余为黑底，窗口身份和动态刺激内容可辨认。

因此当前设备证据支持“窗口在独立虚拟屏上仍可取得变化像素，并跨屏幕移除保留采集流”，不支持“分辨率和 Retina 自动适配已经完成”。尚未验证 2× 虚拟屏、可变输出分辨率、内容矩形随迁移更新、客户端缩放及输入坐标映射。此处的黑底是实测输出布局，不能当成已经缩放到 2× 的画面。

## 强制退出后的外部清理证据

`display-crash01` 创建 helper PID `7966`、display `11`，实际模式同样为非主屏、非镜像的 `1280 × 720`、1×。Canvas `674` 在 `10258.551650` 确认移入 display `11`；本轮保存的原 frame 是 `(653,150,700,508)`。脚本验证目标进程命令路径后对这个自有 helper 发出 SIGKILL，操作记录为 `kill.json`。

被杀 helper 的日志停在创建后的显示快照，没有 `release_requested`、`deallocation_observed`、`cleanup_verified` 或正常 `exit`；不能将这些缺失记录解释为正常清理成功。清理结论依靠独立证据：

- 会话观察器在 `10264.180617` 记录在线列表从 `[1,11]` 变为 `[1]`。完整下载的 132 份显示快照中，15 份含 `[1,11]`、117 份只含 `[1]`，物理 display `1` 的记录始终不变。
- 后启动的 `after-crash` inspect-only PID `7992` 在 `10267.374545` 记录仅剩 display `1`，整个 snapshot 与 PID `7966` 的创建前 baseline 完全相等；自身 exit `0`，未创建新显示器。
- 同一 fixture PID `7638`、Canvas `674` 在 `10264.188730` 已由 AppKit 报告回到 display `1`、2×、原 frame；随后 `10264.191960` 的 fixture 恢复确认再次得到 `exact_previous_frame_restored: true`。这里也存在系统先行回位，不能独占归因为自定义恢复代码。
- 既有 `across` 流 PID `7981` 共 `465 / 461` complete／changed；按恢复确认分段，之前 `148 / 146`，之后 `317 / 315`，全部 status `0`、固定 `1400 × 1016`，无 stream error。最大相邻 PTS 间隔为 `87.733 ms`。
- 恢复后的新流 PID `7995` 再捕获原 Canvas，得到 `95 / 94` complete／changed、status 全为 `0`、无 stream error、exit `0`。该轮动画仍在运行，因而补足了正常移除实验中 `after-removal` 只验证静态内容的边界。

`kill.json` 的 Python `time.monotonic()` 数值为 `0.087984125`，与 AppKit 日志约 `10264` 的 uptime 不在同一原点；本文没有拿它计算 SIGKILL 到显示移除或窗口恢复的延迟。上述结果仅证明这次强制退出后的外部状态，不能推导所有崩溃形态和 WindowServer 故障都能恢复。

## 限定控制的负例

`display-crash01/reject-main` 的发送器 PID `7962` 只确认通知已发送、exit `0`，`deliveryAck` 仍为 false；fixture 实际在 `10254.896710` 记录拒绝 display `1`，原因为目标必须在线、活动、非主屏且存在于 `NSScreen`，没有对应移动成功事件。

`reject-nonfixture` 的发送器 PID `7964` 拒绝目标 PID `1`，记录 `Target PID is not the live fixture` 并 exit `1`，没有 `command_posted`。两例分别验证 fixture 侧目标显示校验和 sender 侧 APP 身份限制，不是系统级安全隔离验收。

## 本轮收尾

`phase2-finish/displays` 的独立 inspect-only PID `8032` 再次确认只有 active、builtin、main 的 display `1`。fixture PID `7638` 收到退出通知，并在 `uptime = 10345.329732` 写出 `fixture_exit`。完整 crash 观察器在 `10373.753432` 正常记录 `observer_stopped`，原 security session `100014` 仍在 console；其锁定状态提示为 false。该提示自身的语义边界见会话预研文档。

主任务于 `2026-10-13 11:15:33 UTC` 的最终进程检查未发现实验 APP 或本轮 `caffeinate`；SSH master 已关闭。临时显示器、fixture 和测试进程已收尾，证据文件保留。`phase2-finish/identity.txt` 记录了实际二进制／源码哈希；原授权 probe 的 CDHash 仍为 `bb62a2317b48ce7a9f6c7e1f1dd912e9604c6c73`。这些收尾证据不替代上文对正常释放和强杀后外部验证的区分。

## 本地证据索引

以下路径相对仓库根目录，日志和图像仅保存在本机 `artifacts/`，不进入产品提交。fixture 已退出，最终日志已下载并冻结；以上统计严格按各轮流的时间区间与 display ID 筛选，未混入会话切出产生的其他显示器。

| 路径 | 用途 |
| --- | --- |
| `artifacts/mac-remote-20261013/results/display-lifecycle01/` | display `6` 正常生命周期。 |
| `artifacts/mac-remote-20261013/results/display-move02/display/` | display `7` 创建、释放、baseline 对照。 |
| `artifacts/mac-remote-20261013/results/display-move02/{across,on-virtual,after-removal}/` | 三条流的逐帧 JSONL 和首帧 PNG。 |
| `artifacts/mac-remote-20261013/results/display-move02/session.jsonl` | 独立显示／会话状态观察。 |
| `artifacts/mac-remote-20261013/results/display-crash01/` | display `11` 的 SIGKILL、外部 inspect、恢复捕获及两个负例。 |
| `artifacts/mac-remote-20261013/results/phase2-finish/` | 最终显示状态、fixture 退出命令、身份哈希及进程清理检查。 |
| `artifacts/mac-remote-20261013/results/fixture-display/fixture-events-27FC6983-6B09-4DB7-B6BE-DE304CD55846.jsonl` | fixture PID `7638` 的移动、backing、动画和恢复确认。 |
| `artifacts/mac-remote-20261013/run-display-crash01.sh` | 自有 helper 进程身份检查、信号和后续外部验证顺序。 |

本轮提供了继续研究独立显示空间的设备依据；私有 API 的分发与版本策略、动态像素／坐标适配、真实第三方 APP、长期运行、显示设备变化和客户端融合仍需分别设计和验收。
