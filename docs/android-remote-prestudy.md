# Android 远程显示与输入预研实测

2026-10-13。本轮在 Android 16 AOSP Emulator 上验证 shell / scrcpy 路线，并用真实普通 APP UID 对照虚拟显示权限。结果属于独立实验，AnyRemote 正式版尚未实现 Android 被控端；路线与未实测的其他方案见 [Android 远程能力与技术路线](android-capability-options.md)。

已确认两个独立虚拟显示可以与主屏同时传输画面，按 display 路由输入；非空 APP 状态可以随同一 task resize、迁移及返回。主要限制也已出现：主屏独立键盘焦点并未保留，安全窗口在非安全显示上同时隐藏画面和拒绝输入，普通 UID 创建显示不等于可以在其中启动 Activity。

## 环境与证据口径

- AVD：`AnyRemote_Android16_AOSP`，ADB serial `emulator-5580`，Android 16 / API 36，x86_64，`userdebug/test-keys`，SELinux Enforcing。镜像 fingerprint 为 `Android/sdk_phone64_x86_64/emu64x:16/BE2A.250530.026.D1/13818094:userdebug/test-keys`。
- 主屏 720×1280、320 dpi。图形后端为 Google SwiftShader；视频编码器为 `c2.android.avc.encoder`。这不是 GPU 硬件编码、真机功耗或低延迟性能验收。
- scrcpy 固定 **v5.0.1**。Node 探针直接连接 server 的视频与控制 socket，经 ADB forward 传输 H.264 和输入；没有使用 AnyRemote QUIC、正式客户端或产品协议。
- 两个 fixture 包名为 `dev.anyremote.research.alpha`、`dev.anyremote.research.beta`，UID 分别为 10150、10151；targetSdk 36。普通权限探针从 APK 的 `ProbeActivity` 内调用系统 API，ADB 仅启动其入口。主实验 server 使用 shell UID 2000；另有明确标识的 `su 0` 对照。
- 基线：[`guest-baseline.json`](../artifacts/android-remote-20261013/evidence/guest-baseline.json)、[`renderer.txt`](../artifacts/android-remote-20261013/evidence/renderer.txt)。实验代码：[`experiments/android-remote/`](../experiments/android-remote/)。

本轮证据根目录为 [`artifacts/android-remote-20261013/runs/2026-10-13T08-12-25.147Z/`](../artifacts/android-remote-20261013/runs/2026-10-13T08-12-25.147Z/)，下文用 `R/` 表示。本文的行为验收截止 `after-destroy-close/`。`events.jsonl` 保存控制命令及编码 session；各快照目录保存 `activity.txt`、`display.txt`、`window.txt`、`input.txt`、`power.txt`、累计 fixture 事件及部分解码图片。

这些文件是顺序采集，**不是同一时刻的原子快照**。早期 `concurrent-input` 可能尚未包含异步文字事件尾部，应对照后续累计日志。早期 `streams.json` 的旧尺寸、单张 PNG 或已有编码包计数，不能独立证明最新 session 已完成捕获；本文用后续 session、Activity 状态、事件及图片交叉判断。普通探针日志中的 `launchError` 与设备实际 task 列表优先于目录名称。

## 结果矩阵

| 项目 | 本轮结果 | 证据与范围 |
| --- | --- | --- |
| 主屏镜像 + 双虚拟显示 | 通过 | display 0、6、7 同时存在视频流；独立分辨率，不代表三个 Android 用户/数据沙箱 |
| 跨显示触摸重叠 | 通过，范围有限 | 三屏短手势有重叠，均正常 UP/CLICK；该段未见跨屏 CANCEL，不含长拖动、多指或压力测试 |
| 双虚拟屏文字路由 | 通过 | `ALPHA`、`BETA` 到正确显示与实例；主屏 `MAIN` 未完成文本输入 |
| 三屏独立键盘 / IME | 未通过完整验收 | 主屏无独立焦点，`NOT_FOCUSABLE`；两个 VD 的文字成功不等于三屏键盘/IME 隔离 |
| resize 与主屏往返 | fixture 通过 | task 14、PID 2266 不变，`STATE42` 与 count 保留；Activity UUID 改变，存在配置重建 |
| `FLAG_SECURE` | 已确认限制 | 非安全 VD 黑屏并 `DROP_INPUT`；在主屏正常关闭自有 fixture 的 secure 后恢复 |
| `su 0` 对安全窗口注入 | 仍被拒绝 | 明确 root 身份的触摸同样被 InputDispatcher 丢弃；未修改系统策略 |
| 主屏 power-off | Beta 通过 | 物理显示设备状态 OFF，display 7 继续点击；不等同于系统睡眠 |
| PIN keyguard 锁定 | Beta 通过 | 主屏 secure keyguard showing/inputRestricted，Beta 原实例继续计数；此时 Alpha 已 secure，不能作为锁屏失败样本 |
| 跨 APP 与系统文件选择器 | 通过 | Beta 与 DocumentsUI 可进入 Alpha 所在 display 6；VD 不构成包名隔离 |
| 普通 UID 创建 VD | 部分通过 | private / public own-content 成功；trusted 被拒；请求 OWN_FOCUS 但实际未保留该 flag |
| 普通 UID 在自建 VD 启动 Activity | 本轮均拒绝 | 自家 Main、另包 Main、另包 allowEmbedded Activity 均 SecurityException，未建立可运行 APP 的成功样本 |
| 关闭后保留内容 | 通过 | `vd_destroy_content=false`：task 14 移回主屏并保留状态，Beta 继续运行 |
| 关闭后销毁内容 | 通过 | `vd_destroy_content=true`：Alpha Activity finishing 销毁，Beta 继续运行；Recent task 条目仍可保留 |
| 持键 / 持触摸断开释放 | 尚未验收 | 发送 DOWN 后断开；没有完整 UP/CANCEL 及重连无残留状态证明 |

## 显示、输入与本机共存

`R/events.jsonl` 与 `alpha-server.log`、`beta-server.log` 记录：主屏镜像 `display_id=0`；Alpha 新建 display 6，900×700 / 160 dpi；Beta 新建 display 7，800×600 / 160 dpi。两者使用 `flex_display=true`、`vd_destroy_content=false`、`vd_system_decorations=false`。音频关闭，视频上限配置 15 fps / 2 Mbps，不能据此声称实测达到了固定帧率或延迟指标。

`R/concurrent-input/display.txt` 中虚拟设备具有 `TRUSTED`、`OWN_DISPLAY_GROUP`、`ALWAYS_UNLOCKED`、`OWN_FOCUS`，没有 `SECURE`。这些是设备 dump 的实际标志；scrcpy 的请求代码见 [v5.0.1 NewDisplayCapture](https://github.com/Genymobile/scrcpy/blob/v5.0.1/server/src/main/java/com/genymobile/scrcpy/video/NewDisplayCapture.java)。显示级输入路由见 [v5.0.1 Controller](https://github.com/Genymobile/scrcpy/blob/v5.0.1/server/src/main/java/com/genymobile/scrcpy/control/Controller.java)。

初次输入目标如下；后面的 Back 实验会结束前两个 MainActivity，因此不要跨阶段误认成同一实例。

| 目标 | display / task / PID | Activity instance 前缀 |
| --- | --- | --- |
| Alpha MainActivity | 6 / 11 / 2266 | `b92deb63` |
| Beta MainActivity | 7 / 12 / 2274 | `55a73be9` |
| Alpha SecondActivity，本机同 APP | 0 / 13 / 2266 | `0646f0ef` |

按 fixture 收到的 `eventTime`，Alpha 手势区间为 `[1743829,1743874]` ms，Beta 为 `[1743868,1743878]` ms，主屏为 `[1743873,1743877]` ms。双虚拟屏重叠 6 ms，三屏重叠 1 ms，三个目标各自收到 DOWN/UP 与 CLICK；该段无 `ACTION_CANCEL`。证据为 `R/before-resize-back/alpha-events.jsonl` 第 43–59 行、`beta-events.jsonl` 第 32–39 行。文字最终分别为 Alpha 第 78 行的 `ALPHA`、Beta 第 58 行的 `BETA`；`input-restored/` 及后续累计日志补齐了早期快照缺失的尾部。

这是经主屏镜像控制 socket 发送到 display 0 的输入，不是人在模拟器窗口内操作的物理输入。证明三个显示目标可共存并短时交叠，不证明真实手机用户与所有输入设备都完全互不影响。

初次文字之后发出的 keycode 4 导致两侧 root MainActivity pause/stop/destroy，`finishing=true`。随后重新启动得到 Alpha task 14、Beta task 15。这一退出来自 Back，不是安全窗口或捕获故障。

### 主屏焦点边界

`R/main-keyboard/` 对主屏发送 `MAIN` 后，没有对应成功的 text 事件；不能称为三屏键盘独立。该阶段虚拟屏 Alpha 也仍处于 secure 状态，发送给它的 `-VIRTUAL` 不是正常文字路由对照。

更早的 `R/concurrent-input/input.txt` 第 1495–1506 行已经显示：display 6、7 各有 focused window，而 display 0 的焦点请求为 `NOT_FOCUSABLE`；第 1587 行主屏 SecondActivity 仍有可触摸区域。它仍为 RESUMED、可见，并收到点击；失去 windowFocus / topResumed 不等于停止运行。

`R/per-display-focus-config.txt` 实测为 `false`。主屏没有 `OWN_FOCUS`，虚拟屏成为顶层后，主屏不能像两个自带 OWN_FOCUS 的 VD 那样保留独立窗口焦点。固定 Android 16 源码链如下：

- [InputMonitor.java:278](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/wm/InputMonitor.java#278)：窗口 focusable 还要求显示 `hasOwnFocus()` 或 `isOnTop()`。
- [DisplayContent.java:6601](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/wm/DisplayContent.java#6601)：独立焦点来自全局 per-display focus 配置或 `FLAG_OWN_FOCUS`。
- [ActivityRecord.java:3351](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/wm/ActivityRecord.java#3351)：每进程仅一个焦点的兼容限制仅对 targetSdk < 29 生效，本轮 targetSdk 36 不属于该条件。
- [ActivityTaskSupervisor.java:2336](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/wm/ActivityTaskSupervisor.java#2336)：全局 top-resumed Activity 随顶层聚焦 task 变化，应与各屏 RESUMED 生命周期区分。

因此当前问题应记为显示焦点策略限制，不能写成“同 UID / 同进程的两个 Activity 必然冲突”。客户端原生输入法、Android IME、组合文本、键盘布局和失焦释放均未完成验收。

## resize、状态与 task 迁移

fixture 主动在 `onSaveInstanceState` 保存 count、text、secure，并在重建时恢复；结果不能直接推广到不保存状态的第三方 APP。

| 阶段 | display / 配置 | task / PID | instance 前缀 | count / text |
| --- | --- | --- | --- | --- |
| `before-resize-back` | 6，700×900 / 160 dpi | 14 / 2266 | `4d568424` | 1 / `STATE42` |
| `after-resize-back` | 6，1000×650 / 160 dpi | 14 / 2266 | `64f9355c` | 1 / `STATE42` |
| `task-on-main` | 0，720×1280 / 320 dpi | 14 / 2266 | `0264ec88` | 1 / `STATE42` |
| `task-back-virtual` | 6，1000×650 / 160 dpi | 14 / 2266 | `161cc4f2` | 1 / `STATE42` |

`R/after-resize-back/alpha-events.jsonl` 第 146–152 行、`task-on-main/alpha-events.jsonl` 第 158–164 行、`task-back-virtual/alpha-events.jsonl` 第 173–179 行依次记录保存、`changingConfigurations=true` 的旧对象销毁、`restored=true` 的新对象创建。编码 session 也从 700×900 切到 1000×650。结论是同 task / 进程及显式保存状态延续，**不是 Java Activity 对象或所有资源保持不变**。

## 安全窗口、屏幕电源与锁屏

### FLAG_SECURE 与恢复对照

`R/secure-on/alpha-events.jsonl` 第 187 行记录 display 6 的 Alpha `secure.enabled=true`；同目录 `alpha.h264.png` 为黑图，`input.txt` 中目标带 `DROP_INPUT | SENSITIVE_FOR_PRIVACY`。

**`secure-off/` 的名称表示“尝试关闭”，不表示已关闭。** 其中累计 Alpha 日志仍停在第 187 行，没有 `enabled=false`：因为触摸被 DROP_INPUT 拒绝，APP 根本没有收到关闭开关的操作。`R/secure-input-dispatcher.txt` 和 `root-secure-input/input-logcat.txt` 有 display 6 的 MOTION、KEY 丢弃日志。不能将随后持续黑屏归因为新会话损坏，也不能用该 Alpha 样本判定熄屏或锁屏导致输入失败。

恢复路径是将自有 fixture 的 task 14 移回具有 SECURE 能力的主屏，正常点击 APP 自己的开关。`R/secure-cleared-on-main/alpha-events.jsonl` 第 211 行明确为 display 0、`enabled=false`；再移回 display 6，`secure-restored-virtual/` 第 217 行恢复 `STATE42`，第 229 行计数变为 2，视频恢复可见。这不是跳过安全策略，而是由 APP 在正常可操作显示上取消自己的 FLAG_SECURE。

另以 Beta 开启 secure 后做 root 对照：`R/root-secure-input/caller.txt` 明确为 UID 0、SELinux `u:r:su:s0`；`input-logcat.txt` 第 167–168 行仍拒绝 display 7 的触摸。该次 Beta 没有新增 click。`root-control-restored/beta-events.jsonl` 第 102–110 行记录移回主屏并 `enabled=false`，随后返回原 display 7；后续关闭实验又能正常计数。此结果只说明本轮 `su 0` 注入仍遵守现有框架策略，不代表所有 root / 定制系统实现都等价。

固定 Android 16 对应源码：

- [LayerSnapshotBuilder.cpp:1198](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-16.0.0_r1/services/surfaceflinger/FrontEnd/LayerSnapshotBuilder.cpp#1198)：`!displayInfo.isSecure && snapshot.isSecure` 时添加 DROP_INPUT。
- [同文件 :1167](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-16.0.0_r1/services/surfaceflinger/FrontEnd/LayerSnapshotBuilder.cpp#1167)：secure 层或父层隐私属性添加 SENSITIVE_FOR_PRIVACY；不能把该标志单独视为拒绝原因。
- [InputDispatcher.cpp:7149](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-16.0.0_r1/services/inputflinger/dispatcher/InputDispatcher.cpp#7149)：DROP_INPUT 执行拒绝并记录日志；按键与触摸分别从 [2364](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-16.0.0_r1/services/inputflinger/dispatcher/InputDispatcher.cpp#2364)、[5390](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-16.0.0_r1/services/inputflinger/dispatcher/InputDispatcher.cpp#5390) 调用。

本轮 trusted VD 不是 secure VD；没有尝试改变或绕过第三方应用的安全标记。

### power-off 与真实 PIN keyguard

`R/physical-off/display.txt` 第 61 行物理显示设备 `mState=OFF`，两个 VD 仍为 ON。此时 Beta display 7、task 15、instance `1ba0a634` 收到 DOWN/UP，count 从 0 到 1（`beta-events.jsonl` 第 73–76 行）。`power.txt` 仍为全局 Awake，说明屏幕电源关闭和整个系统睡眠不是同一状态。

随后设置临时 PIN 并触发真实 keyguard 锁定。`R/keyguard-locked/window.txt` 第 47–65 行记录 `showing=true`、`secure=true`、`mInputRestricted=true`、`mTrusted=false`，且主屏为 OFF；该目录 Beta 日志第 77–79 行仍在相同 task / instance 收到点击，count 从 1 到 2，解码图片也显示 2。证明本轮 ALWAYS_UNLOCKED 虚拟显示在主屏 PIN 锁定时仍可运行与接受输入，不证明能够控制锁屏背后的主屏 APP、完成认证或绕过用户 lockdown。Alpha 当时的拒绝源自已开启的 FLAG_SECURE，不作为此测试的失败证据。

## 跨 APP 与系统 UI

`R/cross-app/alpha-events.jsonl` 第 232 行从 Alpha 发起另包启动；Beta 第 81 行在 **display 6、task 14、PID 2274** 创建新的 `162e16a6` 实例，原 display 7 的 Beta task 15 仍存在。Back 后，`cross-app-back/` 记录此新 Beta finishing 销毁，Alpha 原 `8039fe16` 对象恢复 resume。

`R/system-picker/alpha-events.jsonl` 第 244 行启动文件选择器；`window.txt` 第 759 行起的 `com.android.documentsui.picker.PickActivity` 位于 display 6、task 14，图片显示真实系统文件选择器。取消后 APP 收到 activityResult 并恢复。

因此“为一个 APP 新建 VD”不是仅允许该包的沙箱。跨 APP Activity 与系统 UI 可以进入同一远端显示 / task；OWN_CONTENT_ONLY 限制默认镜像来源，不提供 APP 包名白名单或数据隔离。文件传输、选择结果桥接及认证窗口尚未验收。

## 普通 APP UID 对照

以下调用来自 Alpha `ProbeActivity` UID 10150，目标显示使用其 ImageReader Surface，不携带 MediaProjection 授权。证据为 `R/ordinary-probe/alpha-events.jsonl` 第 260–274 行与 `ordinary-cooperative/alpha-events.jsonl` 第 275–276 行。

| 请求的 VirtualDisplay flags | 结果 | 实际显示标志 / 拒绝原因 |
| --- | --- | --- |
| `0` | 创建 display 13 并释放 | `Display.FLAG_PRIVATE`，actualDisplayFlags=4 |
| `PUBLIC | OWN_CONTENT_ONLY`，9 | 创建 display 14 并释放 | actualDisplayFlags=0 |
| 上述 + `TRUSTED`，1033 | 拒绝 | 缺少 `ADD_TRUSTED_DISPLAY` |
| 上述基础 + `OWN_FOCUS`，16393 | 创建 display 15 并释放 | actualDisplayFlags=0，OWN_FOCUS 未兑现 |
| 基础 + `TRUSTED | OWN_FOCUS`，17417 | 拒绝 | 缺少 `ADD_TRUSTED_DISPLAY` |

随后以 flags=9 创建并保留 display 16；`ordinary-cooperative/display.txt` 第 186 行显示 owner 为 Alpha UID 10150。四次 Activity 启动均为 SecurityException：Beta Main、Beta Embedded、**Alpha 自家的 Main**、再次 Beta Embedded。Embedded 声明 `allowEmbedded=true`，仍未成功。没有 `launchRequested` 成功事件，也没有目标 Activity 在 display 16 的事件；activity dump 中该显示没有 task。紧跟其后的全局 ResumedActivity 摘要不属于 display 16。

因此本轮仅证明普通 UID 能创建某些显示 / Surface 组合；没有证明其能够在显示上启动自有或第三方 Activity，也没有否定自绘内容、Presentation 或其他经过设计的合作 APP 路线。`canHostTasks=false` 不能单独当作拒绝原因，因为成功运行 APP 的 scrcpy VD dump 也出现此字段。启动策略需结合 [Android 16 ActivityTaskSupervisor 的显示权限检查](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/wm/ActivityTaskSupervisor.java) 与目标 flags、调用者是否已在显示中等条件继续验证。

## 关闭策略与持键边界

保留关闭前，Alpha task 14 在 display 6，count=2、text=`STATE42`。关闭配置 `vd_destroy_content=false` 后，display 6 被移除，task 14 迁回主屏；`R/after-preserve-close/alpha-events.jsonl` 第 284–290 行记录配置重建，新的 `b92d1d29` 恢复相同 count/text。Beta display 7 的 `ad7d9374` 实例继续点击，count 从 2 到 3。`streams.json` 中 Alpha closed、退出码 0，而 Beta 继续产生视频。

然后创建 display 18，使用 `vd_destroy_content=true`，将同一 Alpha task 14 启动到该显示；`before-destroy-close/` 记录 `a211eced` 恢复 count=2/text=`STATE42`，点击后 count=3。关闭后 `after-destroy-close/alpha-events.jsonl` 第 307–311 行记录 pause/stop/destroy，`finishing=true`、`changingConfigurations=false`；运行中的 Alpha MainActivity 已结束，不能因 Recent task 14 的历史条目仍存在而称为存活。Beta 仍是 `ad7d9374`，再次点击到 count=4，视频流继续。

控制 socket 随主动 stop 关闭产生 `captureEnded: Socket closed`，这些阶段 server 退出码为 0，应与意外传输故障区分。它们是指定显示的正常关闭策略验证，不等于网络中断后自动重连 / 恢复。

持键测试先发送 Alpha 触摸 DOWN 和 SHIFT_LEFT DOWN，约 16 秒后关闭会话。`before-preserve-close/alpha-events.jsonl` 第 278、280 行证明 DOWN 到达；后续累计 APP 日志没有对应 UP/CANCEL，且 Activity 因迁移而重建。`after-preserve-close/input.txt` 第 1505–1506 行仍有 display 6 的空 TouchState；第 1635 行后的 DOWN 是 **RecentQueue 历史记录**，不能误认为仍在待处理队列，后面的 PendingEvent / InboundQueue 为空。现有证据既不能确认按键持续卡住，也不能保证完整释放，必须保留“尚未验收”。下一步应以重连后的实际键盘 / 手势状态及明确取消语义验证。

## 清理与采证工具复核

主实验收尾证据在 `R/cleanup/`：`policy.txt` 记录 `showing=false`、`secure=false`，`trust.txt` 为 `deviceLocked=0`；临时 PIN 已撤销，`lockscreen-disabled.txt` 恢复原值 `true`。`identity.txt` 为 shell UID 2000，SELinux 仍 Enforcing。`display.txt` 已无本轮虚拟显示，`processes.txt` 无 scrcpy server，`forwards.txt` 为空。本轮显示、服务与转发已清理；不据此声称一般异常断开或持键释放已经验收。

采证工具随后修复了按整个 stream 的旧计数判断新帧就绪的问题，改为等待**当前 session 已写入 config 与 keyframe**；同时增加启动失败回滚、重复证据 Label 拒绝、ADB / 解码等 native 命令失败检测。单独的工具复核记录位于 [`runs/2026-10-13T08-33-23.495Z/`](../artifacts/android-remote-20261013/runs/2026-10-13T08-33-23.495Z/)：

- `events.jsonl` 记录 `new_display=invalid` 按预期启动失败；失败后检查 streams 为空，未遗留该次 forward 或 server。
- 随后正常建立 verification display 21。`validation-fixed/streams.json` 的最新 session 同时为 `configWritten=true`、`keyframeWritten=true`；`verification.h264` 解码成功，`verification.h264.png` 已视觉确认可见。
- `final.json` 记录 verification closed、退出码 0；finish 后检查仅剩 display 0，未遗留本轮 forward 或 server。

这次复核验证采证与资源收尾工具，不增加新的 Android 功能结论，也不把第一轮早期快照改写成原子采证结果。

## 仍需验证的边界

- 真机和 OEM：量产 user build 的 shell 权限、显示 flags、系统 UI、后台限制、真实锁屏 / 屏灭、硬件编码与功耗；本轮 userdebug 模拟器不代表这些组合。
- 其他权限路线：MediaProjection、Accessibility、Shizuku 自启 / 重启授权、Companion VirtualDevice 及系统预装集成均未进行设备实测；普通 UID 探针不等于 MediaProjection 测试。
- 输入与会话：主屏独立焦点策略、完整键盘与 IME、多指长手势、持键失焦 / 断连 / 重连、server 异常退出、重启与重新授权。
- 状态兼容：不处理配置重建或保存状态不足的第三方 APP，多窗口 / 多 task 策略、跨 APP 返回栈、受保护视频、Keystore / Passkey / 生物认证。
- 媒体与产品：音频分流 / 麦克风、低延迟统计、弱网、QUIC、多客户端权限与仲裁、文件 / 剪贴板、正式客户端验收入口。

这些结论为技术可能性和限制提供本轮证据，不将单个 fixture 的成功升级为任意 Android APP 的兼容承诺。
