# Android 普通 APK 远程能力补充实测

2026-10-13。本轮在 Android 16 / API 36 AOSP Emulator 上验证普通 APK 的 MediaProjection、AccessibilityService、真实 InputMethodService 和播放音频捕获，补充 [shell / scrcpy 实测](android-remote-prestudy.md)。技术路线全景仍见 [能力与权限边界](android-capability-options.md)，本文只记录本轮新增证据。

已经形成普通 APP UID 下的画面、节点操作、坐标手势、中文组词和按 UID 过滤音频的成功样本。单 APP 授权并不构成包名隔离；普通 APK 创建 Presentation 也没有建立可启动任意 Activity 的独立 APP 会话。AnyRemote 正式版仍未实现 Android 后端。

主体行为验收截止下述 `R2/` 请求 **74**，包括旋转修复后的重测、单 APP 音频以及安全锁／无安全锁屏灭对照；文末另记录连接归属修复的独立复测。设备重启后的无人值守恢复仍未验收。

## 环境、实现与证据索引

- 镜像为 `Android/sdk_phone64_x86_64/emu64x:16/BE2A.250530.026.D1/13818094:userdebug/test-keys`，不是 OEM 真机；本轮不能代表 API 37 新 SDK 或其他版本行为。
- 控制 APK 为 `dev.anyremote.research.remote`，UID **10152**，minSdk 33 / targetSdk 36；包信息没有 SYSTEM 标志。Alpha / Beta fixture 的 UID 分别为 **10150 / 10151**。
- 安装、切换实验状态和收集 dump 使用了实验室 ADB 能力；Projection 与无障碍经过真实系统授权 UI，IME 经两次系统确认启用后由 shell `ime set` 选中，没有把服务运行 UID 提升为 shell。实际普通链路从 APK 主动连接 `10.0.2.2:28200`，不经 ADB forward / reverse。
- 本轮是 PNG 请求、JSON 命令及 PCM 的局域实验传输，没有接入 QUIC、视频编码、正式客户端、候选窗或可分发的远控产品。
- 独立实现入口为 [remote-app/README.md](../experiments/android-remote/remote-app/README.md)、[A11Y.md](../experiments/android-remote/remote-app/A11Y.md)、[host-lab.mjs](../experiments/android-remote/host-lab.mjs)；音频复核使用 [Analyze-Audio.mjs](../experiments/android-remote/Analyze-Audio.mjs)。
- 旋转修复后的 APK SHA-256 为 `B042B386D9B59CE79FCAF0F03F016F7C3DEBBBC845BD96AD5E93ABAE859EC9BA`。早期结果来自修复前版本；当前构建目录已更新为文末的连接归属修复版，不应混成同一构建验收。

下文采用三个目录缩写，全部指向被 Git 忽略的本机证据，源码仓库本身不携带这些文件。

| 缩写 | 精确目录 | 内容 |
| --- | --- | --- |
| `E/` | [evidence/ordinary-round/](../artifacts/android-remote-20261013/evidence/ordinary-round/) | 权限、fixture 日志、系统 dump、音频分析及异常证据 |
| `R1/` | [ordinary-runs/2026-10-13T09-02-20.703Z/](../artifacts/android-remote-20261013/ordinary-runs/2026-10-13T09-02-20.703Z/) | 整屏、节点、IME、七段完整 PCM、同屏手势取消 |
| `R2/` | [ordinary-runs/2026-10-13T09-16-33.966Z/](../artifacts/android-remote-20261013/ordinary-runs/2026-10-13T09-16-33.966Z/) | 断连、停 adbd、安全窗口、单 APP、跨显示输入；之后继续追加复测 |

| 验收主题 | 直接证据入口 |
| --- | --- |
| 身份、授权与停 adbd | `E/remote-package.txt`、`fullscreen-consent.xml`、`a11y-consent.xml`、`default-ime.txt`、`adbd-proof.sh`、`adbd-stopped-state.txt` |
| 普通网络控制 | `R2/host-events.jsonl` 请求 3–8；`E/without-adbd-state.json`、`without-adbd-node-after.json` |
| 画面、安全与 token | `R2/host-events.jsonl` 请求 11–29、`00005-15.png` 至 `00009-29.png`；`E/single-app-activities.txt` |
| 中文组合与选区 | `R1/host-events.jsonl` 请求 23–30；`E/native-ime-alpha.jsonl` 第 403–430 行 |
| 跨显示与焦点 | `R2/host-events.jsonl` 请求 30–45；`E/multidisplay-alpha.jsonl`、`multidisplay-beta.jsonl`、`multidisplay-ime.txt` |
| 音频 | `R1/audio-{31,32,33,34,35,36,38}.pcm`、对应 host 事件；`E/audio-analysis.json`、`pre-rotation-fix-alpha.jsonl`、`pre-rotation-fix-beta.jsonl` |
| 旋转、单 APP 音频与锁态 | `E/rotation-crash.txt`、`rotation-retest.json`、`single-app-audio-analysis.json`、`locked-policy.txt`、`locked-projection.txt`、`nonsecure-screenoff-policy.txt`；`R2` 请求 46–74 |
| 普通 VD / Companion | `E/presentation-alpha.jsonl` 第 322–336 行、`presentation-windows.txt`、`presentation-activities.txt`；`companion-alpha.jsonl` 第 347–356 行 |
| shell 断连残留 | `E/held-after-disconnect-input.txt`、`reconnect-logcat.txt`、`reconnect-alpha.jsonl`、`reconnect-released-input.txt` |
| 结束与恢复 | `E/final-{remote,alpha,beta}.jsonl`、`cleanup-projection.txt`、`cleanup-ime.txt`、`cleanup-accessibility.txt`、`cleanup-window-policy.txt`、`cleanup-forwards.txt` |

host 事件带连接代次和请求 ID；fixture 日志带 UID、PID、task、display、Activity instance。它们是顺序采集，不能当作原子快照；重启后 elapsedRealtime、PID 和 display 编号重新开始，必须与连接代次、时间及实例一起读。

## 结果矩阵

| 项目 | 实测结果 | 已确认的边界 |
| --- | --- | --- |
| 普通 TCP、停 adbd 后点击与截图 | 通过 | UID 10152，计数 1→2，后续取得新帧；安装与授权准备仍由实验室完成 |
| 整屏与系统选择单 APP 捕获 | 通过 | 两种授权都实际产生画面；尚非持续视频性能验收 |
| 单 APP 中跨包跳转 | 通过 | Alpha task 29 跳 Beta、打开 DocumentsUI 都进入捕获；不按包名过滤 |
| 选定 task 被无关 Settings 遮蔽 | 已确认限制 | visibility=false，输出新时间戳黑帧，没有串出 Settings |
| 同一 MP 再 createVirtualDisplay | 被拒绝 | SecurityException 后原会话 onStop；后续需要新授权 |
| 主屏 FLAG_SECURE | 已确认限制 | APP 内容黑屏，系统栏仍可见；无障碍节点点击仍令计数增长 |
| 中文组词、提交、结束组合、选区与删除 | fixture 通过 | 真实 IME 的目标 composing spans 有证据；无障碍 InputConnection 不是完整组词 API |
| 无障碍同屏／跨屏手势 | 两种行为均有证据 | 同屏后续手势取消前序；display 3 / 4 的重叠手势均完成 |
| 切换显示后的 IME | 等待绑定后通过 | 立即发送存在旧 editor；包名断言阻止错投，不是任意 display 独立 IME |
| 音频 UID、源策略与 usage | 七段完整 PCM 通过 | UID 匹配不能覆盖源策略；voice usage 显式请求被拒绝 |
| 单 APP 授权下的双 UID 音频 | 通过 | 第八段完整 PCM 同时有 440 / 880 Hz，选定 task 此时不可见、画面黑色 |
| 修复后连续横竖屏 | 五个采样点通过 | 同一 PID 3892，尺寸交替且时间戳前进；不等于压力测试 |
| PIN 安全锁定 | Projection 停止 | 网络仍在线，后续捕获要求新授权 |
| 无安全锁的屏灭／唤醒 | 保留授权后恢复 | 屏灭时旧黑帧且无目标节点；唤醒后新帧及点击恢复 |
| 普通 Presentation 与 Activity 启动 | 前者通过，后者拒绝 | flags=11 能 attach / draw，但四种 Activity 启动均 SecurityException |
| Companion app streaming 入口 | 权限门槛确认 | feature / role 存在不代表普通 APK 已获资格，associate 被权限检查拒绝 |

## 普通传输及捕获边界

`R1/host-events.jsonl` 的 hello、networkConnected 与后续服务事件均为 UID 10152。`E/forwards-before.txt`、`reverses-before.txt` 为空；停 adbd 脚本留下 `stopping`，主机 ADB 查询返回 `error: device offline`。

该期间 `R2` 请求 5 通过无障碍点击 `native-counter`，其操作前节点为 `NATIVE COUNTER: 1`，请求 8 的节点已为 `NATIVE COUNTER: 2`。请求 4 帧时间戳为 `5472939552088`，请求 7 为 `5486939751661`，PNG 哈希也改变。

**请求 6 紧跟点击，仍返回与请求 4 相同的缓存帧。** 这次真实样本说明，`capture` 成功不等于目标状态已进入新画面；结论使用请求 7 的新时间戳及请求 8 的节点结果，而不使用请求 6。

整屏捕获在 `R1` 有系统授权结果、projectionStarted 和 720×1280 图片。单 APP 捕获则在 `R2` 新授权后记录 Alpha task 29；`user-choice` 字段本身只表示调用了选择器，必须结合选择结果与画面判断范围。

| 单 APP 阶段 | 图片 / 请求 | 观察 |
| --- | --- | --- |
| 选择 Alpha | `00006-22.png` / 22 | Alpha MainActivity，task 29 |
| Alpha 打开 Beta | `00007-25.png` / 25 | Beta MainActivity，图片内仍为 task 29 |
| Beta 打开系统文件选择器 | `00008-28.png` / 28 | DocumentsUI 可见，未重新授予 Projection |
| 切到无关 Settings | `00009-29.png` / 29 | 全黑，timestamp 从 `112862164822` 前进至 `123979478024` |

最后一阶段有 `projectionVisibility=false`，并有当前 editor 转到 `com.android.settings` 的事件。黑帧不是重复使用上一张 DocumentsUI 图片，但也不能据此断言不可见期间持续按固定帧率更新。这个授权样本应描述为选定 task 的内容捕获，不能描述为“只会看到 Alpha 包”。

`R2` 请求 18 在已工作的 MP 上再次 `createVirtualDisplay`，结果内部为 `rejected=true`、`SecurityException`，随后 `projectionOnStop` / `projectionStopped`。外层 `ok=true` 仅表示拒绝探针执行完成。请求 19 的 token 尝试随后被实验 APP 以 `Fresh MediaProjection consent required` 拒绝，**不构成另一轮系统 token 重用验收**。

后续重新完整授权，再以请求 65 复用 resultData：`getMediaProjection` 返回后，在 `createVirtualDisplay` 阶段明确被系统 SecurityException 拒绝，原 Projection 随即 onStop。此时才有独立的 token 重用拒绝证据；再次正常授权才能继续下面的屏灭对照。

安全窗口对照在主屏进行：启用自有 fixture 的 FLAG_SECURE 后，`00005-15.png` 的 APP 区域黑色、系统状态栏和导航栏仍在；请求 14 的节点点击成功，请求 16 读到 count 从 1 变为 2。说明本样本的捕获禁止与无障碍节点操作是不同边界，不是安全内容已被捕获，也不能推广到密码／支付／认证界面。

## 输入、取消及 IME

节点操作覆盖真实 Button 和 EditText；Canvas 区域没有相应语义节点，使用坐标手势进行对照。`R1` 请求 6 设置“节点中文”，请求 10 通过无障碍 InputConnection 提交“提交”，目标记录为“节点中文提交”。

API 36 无障碍 InputConnection 的 compose 请求返回实验实现明确的 unsupported；这是公开 API 面的缺项，不能据此否定普通 APK 的 IME 路线。启用真正的 InputMethodService 后，`R1` 请求 24–30 得到如下目标 EditText 证据：

| 操作 | 目标文本 | composing span / selection |
| --- | --- | --- |
| compose“你” | 你 | composing `[0,1)` |
| compose“你好” | 你好 | composing `[0,2)`，替换当前组合 |
| commit“你好” | 你好 | composing `-1,-1` |
| compose“世界” | 你好世界 | composing `[2,4)` |
| finishComposingText | 你好世界 | composing `-1,-1`，文本保留 |
| setSelection(1,2) | 你好世界 | selection `[1,2)` |
| deleteSurroundingText(1,1) | 好界 | selection `[0,1)`，删除选区两侧各一字 |

这些结果由 fixture 的 InputConnectionWrapper 调用后状态、TextWatcher 和 selection 回调共同确认，不能只看调用布尔值。最初请求 14–21 时 IME 尚未实际创建／选中，全部失败；后续绑定就绪后的成功序列才是验收样本。当前只有合成中文组合指令，没有实现本机原生候选界面或词库。

同屏手势在 `R1` 请求 41、42、43 连续发送：前两个收到 `gestureCancelled`，最后一个 `gestureCompleted`。`R2` 请求 2 的 5 秒手势在 TCP 断开并重连后仍完成，回调经新连接送达；**网络断开不会自动取消已经交给 Android 的这段手势**。

跨显示样本先由 shell 创建并启动 fixture；普通无障碍服务随后控制已有 display 3 / 4。这不能倒推普通 APK 也能独立创建可运行第三方 APP 的显示。

`R2` 请求 33 在 display 3 发 3000 ms 手势，请求 34 在 display 4 发 100 ms 手势；两者均完成。fixture 的 DOWN/UP eventTime 分别为 `[276440,279440]` 和 `[276465,276565]` ms，两侧计数均从 1 增为 2。该样本没有跨显示互相取消，不代表所有多指、物理触摸与服务手势组合都已覆盖。

IME 仍跟随当前 editor 绑定：Alpha display 3 已有“甲组词”；点击 Beta display 4 后立即发请求 38、39，服务仍绑定 Alpha，`current_editor_package_mismatch` 阻止写错目标。请求 40 确认 Beta 和新 editorGeneration 后，请求 41、42 才写入“乙组词”并提交“乙提交”。

`imeDisplayId=0` 是 IME 自身窗口所在显示，不是输入目标 display。现有成功结果是焦点切换后的串行编辑，尚未证明三个显示分别持有独立组合会话。本轮 `a11y-back` 也是全局 Back；不要把它当作带 displayId 的返回键 API。

另有 shell 路线的反例：scrcpy 发送 DOWN 与 SHIFT_DOWN 后退出，`held-after-disconnect-input.txt` 仍有触摸状态；重连首个 DOWN 被 InputDispatcher 以 `pointers already down` 拒绝，随后 UP 完成旧点击。证据没有证明所有按键均自动释放；正式输入协议必须明确取消、补发 UP 与重连状态，不能依赖 socket 生命周期。

## 音频过滤与定量对照

Alpha 产生 440 Hz，Beta 产生 880 Hz；fixture 源日志记录 48 kHz 单声道、峰值 8191、播放状态与 capture policy。APP 在 pause / stop 后仍播放，是本实验主动构造的音源条件，不是第三方 APP 后台播放保证。

`R1` 七段 PCM 均为 3 秒、144000 samples、288000 bytes、30 个连续分块，最终总量与文件吻合，分析器 `transport.complete=true`。分析取中央 1 秒、Hann 窗、按正弦峰值归一化；不是主观听感或只读取完成回包。

| 请求 / 文件 | 捕获 UID 与源条件 | 440 Hz dBFS | 880 Hz dBFS |
| --- | --- | ---: | ---: |
| 31 | Alpha + Beta，MEDIA，ALLOW_CAPTURE_BY_ALL | -12.04 | -12.04 |
| 32 | 只匹配 Alpha，音源条件同上 | -12.04 | -165.85 |
| 33 | 只匹配 Beta，音源条件同上 | -164.65 | -12.04 |
| 34 | 匹配两者；Alpha 改为 ALLOW_CAPTURE_BY_SYSTEM | -166.09 | -12.04 |
| 35 | 匹配两者；Alpha 改为 ALLOW_CAPTURE_BY_NONE | -171.56 | -12.04 |
| 36 | 匹配两者及 MEDIA；Alpha 改为 VOICE_COMMUNICATION、策略 ALL | -173.14 | -12.04 |
| 38 | Alpha 恢复 MEDIA + ALL，仅匹配 Alpha | -12.04 | -164.84 |

请求 37 显式把捕获 usage 设为 VOICE_COMMUNICATION=2，返回 `UnsupportedOperationException: could not register audio policy`，没有完整 PCM。请求 38 的阳性对照恢复了 440 Hz，避免把源停播或整条捕获失效误认为策略过滤成功。

表中极低数值是这份合成 PCM 在精确频点的 DFT 残余，不能宣传为设备具有 150 dB 的音频隔离规格。880 Hz 也是 440 Hz 的谐波，因此使用了两个单独 UID 的对照；这些数据没有测试真实通话、DRM、麦克风回传、蓝牙或系统通话音频。

上述七段来自整屏 Projection 阶段。另在修复后的单 APP 授权中，`R2/audio-61.pcm` 为完整 3 秒、144000 frames / 288000 bytes，440 / 880 Hz 分别为 **-12.04225 / -12.04224 dBFS**，见 `E/single-app-audio-analysis.json`。

该段只选择 Alpha task 的画面，但捕获规则同时匹配 Alpha / Beta；其他 task 前台时 visibility=false，请求 62 返回黑帧，两个音源仍均被录入。因此该样本中单 APP **画面选择没有自动把音频限定为同包**；音频须另按 UID／usage／源策略判断。没有测试真实通话、音频在 Projection 已停止后的延续或不同 Android 用户之间捕获。

## 旋转修复、锁屏与停止恢复

首版在 resize 期间于 `projection-imag` 线程发生 SIGSEGV，栈顶为 memmove，见 `E/rotation-crash.txt`。修复将旧 ImageReader 的 close 排到读取图像的同一 Handler，避免 close 与图像平面复制并发；这属于实验实现的资源生命周期缺陷，不能当作 Android 不支持旋转。

修复后 `E/rotation-retest.json` 记录请求 50、52、55、58、60，尺寸依次为 720×1280、1280×720、720×1280、1280×720、720×1280；PID 始终为 3892，帧时间戳逐次前进。切换期间有短暂 `frameAvailable=false`，随后恢复；这是五个采样点的成功复测，不是无丢帧、无停顿或长时稳定性保证。

| 状态 | 系统与服务证据 | 捕获／输入结果 |
| --- | --- | --- |
| 配置实验 PIN 后锁定并屏灭 | `locked-policy.txt`：showing=true、secure=true、screen OFF、inputRestricted=true；`locked-projection.txt` 为 null | onStop；请求 63 active=false，64 要求新授权；网络仍 UID 10152 / PID 3892 在线 |
| 清除 PIN、无安全锁后重新授权，再屏灭 | `nonsecure-screenoff-policy.txt`：showing=false、secure=false、screen OFF；请求 67 active=true | 请求 68 / 70 时间戳同为 `644114550560`、哈希相同；69 找不到目标窗口 |
| 唤醒，同一授权 | 请求 71 时间戳前进至 `682829240962` | 72 节点点击成功；`final-alpha.jsonl` 第 856 行记录 count=1 |
| 主机正常停止 | 请求 73、74；stop reason=host_command | Projection active=false，网络保持同一 PID 在线 |

屏灭时连接和 Projection 对象仍在，不代表画面继续更新或 APP 可在屏灭状态受控。安全锁 onStop 与无安全锁缓存帧停滞是两种不同结果；不要用前一轮 shell 虚拟显示可继续操作的结论替代普通 APK 主屏路线。

普通 APK 轮次结束后已保存三份 final 日志并停止实验。清理快照确认 Projection=null、默认输入法恢复 LatinIME、实验无障碍服务列表清空、keyguard secure=false，ADB forward 列表为空；这只是本轮恢复记录，不表示其他系统权限路线的研究已经完成。

## 普通独立显示与系统权限对照

普通 UID 10150 请求 flags=9 时创建 display 22，但 Presentation 添加失败；flags=11 时创建 display 23，实际含 FLAG_PRESENTATION，留下 `presentationAttached`、`presentationFirstDraw` 和 `presentationShown`。这证明普通应用可以在该配置渲染自己的 Presentation 窗口。

同一调用者随后在 display 23 启动 Alpha EmbeddedActivity、Alpha MainActivity、Beta EmbeddedActivity、Beta MainActivity，四次均为 `SecurityException`。自有窗口已呈现并没有让本轮 Activity 启动成功；不能把 createVirtualDisplay + Presentation + launchDisplayId 三个 API 拼成任意 APP 独立会话的成功结论。

Companion 探针记录自身非系统应用、feature 存在、APP_STREAMING role available=true / held=false。Manifest 已声明的 `REQUEST_COMPANION_PROFILE_APP_STREAMING` 和 `CREATE_VIRTUAL_DEVICE` 均未获授予；`associate` 明确因缺少前者被拒绝。这里只验证普通 APK 的入口门槛；另一个独立 APK 的系统权限正例见 [VirtualDevice 实测](android-virtual-device-prestudy.md)。

## 追加：连接归属修复与复测

审查发现旧实现的异步截图、音频及手势完成回包使用当前连接；主机重启后重用请求 ID 时可能混入旧请求结果。现将请求绑定读取时的连接输出队列，每个 socket 使用新 UUID；服务观察事件与请求回包分别记录来源。旧请求在断线后可完成 Android 操作，但结果只留在本地证据，不进入新连接。

修复 APK SHA-256 为 `254DFAA651ABB7F542BE21B1335A092CD548B42FDDF146874CBF7CA549E959E7`。独立复测目录为 [ordinary-runs/2026-10-13T09-59-42.972Z/](../artifacts/android-remote-20261013/ordinary-runs/2026-10-13T09-59-42.972Z/)，不是前述 R1 / R2。Projection 再经系统 UI 授权，无障碍服务由实验 shell 重新启用；新 APK 仍以 UID 10152 / PID 2040 运行。

请求 1 / 2 验证状态及截图；请求 3 提交 20 秒手势后主动断开 TCP。新连接 UUID 从 `84ad8a31-eb46-40ec-872f-05d882bda4ab` 变为 `4dec986f-feb6-4834-9d79-7dd582c8b466`，PID 不变、Projection 仍在。新连接在 elapsedRealtime=202467 ms 建立，旧手势在 209666 ms 完成；`E/transport-retest-remote.jsonl` 将其记为原连接的 request 3、`transportQueued:false`，新连接 host 日志没有收到该完成事件。请求 4 的正常响应来自新连接，5 正常停止投影。

JVM 边界检查覆盖延迟 response/frame/audio/gesture、请求 ID 重用、队列溢出和并发 retire；Android 本轮具体复测了手势跨连接完成，未重复整套音频与旋转矩阵。音频分析器另增加起始命令唯一性、连接归属和乱序校验，原八段 PCM 重新通过；连同 660 Hz 分析扩展共 27 项自检通过。复测后 Projection=null，无障碍列表恢复为空，Remote APP 和 host 已停止。

## 待补验收与实现范围

- **重启及后台恢复**：实验中重启后重新进入 APP 并获得新授权，尚未验收设备重启、进程被杀后无人值守恢复；短时保活不能证明厂商后台兼容。
- **输入与媒体完整性**：还需多指／真实物理输入并发、独立组合会话、断连释放、停止与重连的异步归属以及更长时间媒体验收。
- **真实手机与 OEM**：尚未覆盖实体触摸共存、厂商后台与耗电策略、性能／温升、硬件编码、兼容性及分发授权流程。
- **其他权限路线**：系统／Companion 另有双显示、输入及虚拟音频正例；Shizuku 集成、定制 ROM 量产、修改捕获策略的 root、容器及 API 37 能力未在本轮实现或验收。
- **本地认证及正式产品**：Passkey／生物识别／支付等本地认证仍未测试；正式传输、候选窗、后台恢复、输入释放协议、长期运行与弱网行为仍未实现验收。

本轮可复用的是独立实验 APK、fixture、host 探针与证据分析方法。已通过的普通权限 API 样本可用于后续设计；实验室开关、短时成功、源码能力和 OEM 量产可用性应继续分别记录。
