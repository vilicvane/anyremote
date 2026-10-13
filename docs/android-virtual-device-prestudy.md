# Android VirtualDevice 特权路线实测

2026-10-13。本轮在 Android 16 AOSP Emulator 上运行独立的 `VirtualDeviceManager` / `VirtualAudioDevice` 实验 APK，验证取得系统资格与权限后的显示、输入和音频能力。它补充 [shell / scrcpy 实测](android-remote-prestudy.md) 与 [普通 APK 实测](android-remote-ordinary-prestudy.md)，没有构成 AnyRemote 正式 Android 后端。

当前证据已确认：同一 VirtualDevice 可以创建两个显示并分别接收虚拟触摸、键盘；VirtualAudioDevice 可捕获目标 UID 的播放音频，并将合成麦克风信号送到目标 AudioRecord。音频不是按 Activity 或窗口分离：同 UID 在两个显示上运行时，绑定无播放 Activity 的显示也能捕获另一显示的声音；本轮特权路由下源策略 NONE 也未阻止录入。单独授予 always-unlocked 能力后，两个显示在主屏 PIN keyguard 锁定及熄屏期间继续响应。持触点关闭则会产生 UP，实际触发过一次按钮点击，不能把资源关闭当作取消操作。

## 环境与证据口径

- AVD 为 `AnyRemote_Android16_AOSP`，ADB serial `emulator-5580`，Android 16 / API 36，x86_64，`userdebug/test-keys`；与前两轮同一隔离研究 VM。图形为 SwiftShader 软件渲染，不代表 OEM 真机、硬件编码、功耗或延迟验收。
- 实验 APK：`dev.anyremote.research.virtualdevice`，UID **10153**，target/min SDK 36。目标 Alpha / Beta UID 分别为 10150 / 10151。
- 显示、键盘、音频与锁态主要样本来自 APK SHA-256 `60DEF68BDA9F95B532AE0AFE164282DC5204FAAF40A9D67E19CA2B314525E761`；最后显式 CANCEL 复测使用修复版 `2F14083EA703E0D38D9B67E04549D04E3910116F56BE3E23046FE91BC74DFD46`。
- 实验代码与复现入口：[`virtual-device-lab/`](../experiments/android-remote/virtual-device-lab/README.md)、[`LabAudio.java`](../experiments/android-remote/virtual-device-lab/src/dev/anyremote/research/virtualdevice/LabAudio.java)、[`MicActivity.java`](../experiments/android-remote/fixture/src/dev/anyremote/research/fixture/MicActivity.java)。Java 使用 SDK 36 编译；SystemApi 通过反射调用，反射本身不授予权限。
- 本轮证据根目录为 [`artifacts/android-remote-20261013/evidence/virtual-device-round/`](../artifacts/android-remote-20261013/evidence/virtual-device-round/)，以下记为 `V/`。设备和 fixture 日志均为累计文件，应按 PID、instance、wallTime、displayId 选择本阶段，不能将早期普通 APK / scrcpy 的同号 display 事件混入。
- ADB 负责启动实验命令和提取私有证据。实际 SystemApi 从 APK 内执行，事件记录 `uid=10153`、`binderCallingUid=10153`；这不是 root / shell UID 直接执行相同 API 的正例。
- 本 APK 没有建立独立网络传输实验。普通 Remote APK 已验证的脱离 adbd TCP 结果不能直接作为本路线的网络验收。

## 结果矩阵

| 项目 | 本轮结果 | 证据范围 |
| --- | --- | --- |
| 普通安装时取得 VirtualDevice 权限 | 拒绝 | 同一 APK 普通安装时六项权限均为 `-1`，APP_STREAMING role 未持有 |
| Android 16 全局 role qualification bypass | 对此角色无效 | 实际 `Package does not qualify`；AOSP 16 行为类明确不允许此角色 bypass |
| 系统特权安装与角色授权 | 通过 | SYSTEM / UPDATED_SYSTEM_APP / PRIVILEGED；role 与私有 allowlist 分别授予权限 |
| APK UID 内创建 VirtualDevice | 通过 | UID 10153 / Binder calling UID 10153；association 1；VirtualDevice 1 |
| 同一 VirtualDevice 两个独立显示 | 通过 | display 2、3，各 800×600 / 160 dpi，主屏继续存在 |
| 每显示虚拟触摸及键盘 | 通过 | Alpha 收到 input device 15/16；Beta 收到 17/18；分别 click=1、文本 `a` / `b` |
| 双屏完整 IME / 本机独立焦点 | 本轮未验收 | 不能从短按和拉丁字符推导这些能力 |
| always-unlocked 与主屏 PIN 锁定、熄屏 | 通过，fixture 范围 | lockState=1；display 12/13 在 secure/showing/SCREEN_STATE_OFF 时 count 从 1 增至 2 |
| 持触摸、Shift 关闭后的释放 | 已确认异步清理及误点击风险 | 1 秒、4 秒快照无残留设备；目标收到关闭产生的触摸 UP 并触发 click；重建后 B 键无 Shift 残留 |
| 显式触摸取消后关闭 | 通过，单触点 fixture | ACTION_CANCEL 配合 TOOL_TYPE_PALM 后目标收到 CANCEL，保存计数仍为 0 |
| 按不同 UID 捕获播放音频 | 通过，合成音范围 | Alpha 440 Hz 被捕获，另一显示 Beta 880 Hz 正在播放但未在稳态分析窗测得有效 880 Hz |
| 同 UID 多显示音频隔离 | 不成立，已有反例 | AudioActivity 在 display 8，捕获绑定 display 9，同样得到 Alpha 440 Hz |
| VirtualAudio 捕获策略 ALL / SYSTEM / NONE | 四段对照均录入 | ALL→SYSTEM→NONE→ALL 均约 −12.04225 dBFS；不同于普通 MediaProjection 的捕获规则 |
| 注入 API 接受合成 PCM | 通过 | 首次写入 902,408 帧；不等于目标麦克风实际收到 |
| 目标 AudioRecord 收到注入音频 | 通过，合成音范围 | VD 内真实授权后收到 476,544 帧，稳态 660 Hz 约 −12.04223 dBFS；含启动瞬态 |
| 默认设备录音授权覆盖自定义音频 VD | 不覆盖 | 物理设备 `pm grant` 已授权，VD 内检查仍拒绝；需针对该 VirtualDevice 请求 |
| OEM 可部署性 / 普通 APK 可获同等权限 | 未证明 | 本轮使用 userdebug、系统镜像写入、私有权限 allowlist 和调试策略 |
| 最终特权环境恢复 | 通过 | 重启回正常 AVD 后系统路径不存在、应用回普通 flags、角色/关联清空、hidden API 未设置、verity 开启、ADB 回 shell UID |

## 系统资格与权限从哪里来

[`V/ordinary-entry-events.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/ordinary-entry-events.jsonl) 中，普通安装 APK 的 UID 仍是 10153；`CREATE_VIRTUAL_DEVICE`、`ADD_TRUSTED_DISPLAY`、`ADD_ALWAYS_UNLOCKED_DISPLAY`、`REQUEST_COMPANION_PROFILE_APP_STREAMING`、`MODIFY_AUDIO_ROUTING`、`RECORD_AUDIO` 均未授权，role 为 false。后续成功不能归为普通应用权限突破。

对 `COMPANION_DEVICE_APP_STREAMING` 设置全局 bypass 后，角色添加及相应关联仍失败。[`V/role-qualification-failure-logcat.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/role-qualification-failure-logcat.txt) 第 1743–1744 行保存 `Package does not qualify for the role`。

固定 Android 16 源码给出了原因：

1. [`CompanionDeviceAppStreamingRoleBehavior.shouldAllowBypassingQualification`](https://android.googlesource.com/platform/packages/modules/Permission/+/refs/tags/android-16.0.0_r1/PermissionController/role-controller/java/com/android/role/controller/behavior/v33/CompanionDeviceAppStreamingRoleBehavior.java#53) 返回 `!SdkLevel.isAtLeastB()`；Android 16 不允许此角色 bypass。
2. [`Role.isBypassingQualification`](https://android.googlesource.com/platform/packages/modules/Permission/+/refs/tags/android-16.0.0_r1/PermissionController/role-controller/java/com/android/role/controller/model/Role.java#633) 同时要求角色允许和全局 bypass。未满足后，最低资格检查仍要求 [`ApplicationInfo.FLAG_SYSTEM`](https://android.googlesource.com/platform/packages/modules/Permission/+/refs/tags/android-16.0.0_r1/PermissionController/role-controller/java/com/android/role/controller/model/Role.java#821)。旧版 CTS 中通过全局 bypass 获得该角色的说明不能直接套到 Android 16。

本轮随后重启同一 AVD，启用 `-writable-system`，通过 root/remount 为隔离实验写入：

- `/system/priv-app/AnyRemoteVirtualDeviceLab/` 内的专用 APK；
- `/system/etc/permissions/privapp-permissions-anyremote-lab.xml`，仅允许 `MODIFY_AUDIO_ROUTING` 和 `REQUEST_COMPANION_PROFILE_APP_STREAMING`，副本见 [`V/privapp-permissions-anyremote-lab.xml`](../artifacts/android-remote-20261013/evidence/virtual-device-round/privapp-permissions-anyremote-lab.xml)。

此外临时放宽 hidden API 调试策略以调用非公开 SDK 接口；原值见 [`V/hidden-api-before.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/hidden-api-before.txt)，为未设置（`null`）。APK 没有平台签名、system 共享 UID，也没有在自身代码中更改角色、系统文件或设备管理策略。

[`V/system-package.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/system-package.txt) 同时保存活动包和隐藏系统基础包：活动 APK 的 `codePath` 仍在 `/data/app`，但 flags 明确为 `SYSTEM`、`UPDATED_SYSTEM_APP`，private flags 含 `PRIVILEGED`；基础包路径为 `/system/priv-app/AnyRemoteVirtualDeviceLab`。因此不能仅凭 `/data/app` 路径将其误判为普通 APK。

| 权限 | 本轮授权来源 | Android 16 保护级别 |
| --- | --- | --- |
| CREATE_VIRTUAL_DEVICE | APP_STREAMING role，dump 为 `GRANTED_BY_ROLE` | internal / role |
| ADD_TRUSTED_DISPLAY | APP_STREAMING role | signature / role |
| ADD_ALWAYS_UNLOCKED_DISPLAY | APP_STREAMING role | signature / role |
| RECORD_AUDIO，lab 自身 | APP_STREAMING role，仍受设备上下文影响 | dangerous / appop |
| MODIFY_AUDIO_ROUTING | 本 APK 的 priv-app allowlist | signature / privileged / role |
| REQUEST_COMPANION_PROFILE_APP_STREAMING | 本 APK 的 priv-app allowlist | signature / privileged |

APP_STREAMING role 的 [`virtual_device` 权限集](https://android.googlesource.com/platform/packages/modules/Permission/+/refs/tags/android-16.0.0_r1/PermissionController/res/xml/roles.xml#95) 不含 `MODIFY_AUDIO_ROUTING`；不能认为获得该角色就自动获得音频策略权限。其余角色附带权限见 [`roles.xml`](https://android.googlesource.com/platform/packages/modules/Permission/+/refs/tags/android-16.0.0_r1/PermissionController/res/xml/roles.xml#1235)。同分区 priv-app 与 allowlist 规则见 [AOSP 官方文档](https://source.android.com/docs/core/permissions/perms-allowlist)。

`V/associations-granted.txt` 虽这样命名，其内容仍为空关联快照，不能作为已授权证据。实际关联见 [`V/associations-live.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/associations-live.txt)：ID 1、包名为实验 APK；[`V/device-live.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/device-live.txt) 与 [`V/events-pre-mic.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/events-pre-mic.jsonl) 也记录以 association 1 成功创建。

## 双显示与实际输入到达

`V/events-pre-mic.jsonl` 第 43–60 行记录 UID 10153 创建 VirtualDevice 1、display 2 / 3、各自触摸屏和键盘，再通过 `launchPendingIntent` 启动目标；两个启动回调 result 均为 0。`V/device-live.txt` 的系统侧对象与 input descriptor 与之匹配。

| 目标 | display / task / PID | 触摸设备 / 键盘设备 | 目标实际结果 |
| --- | --- | --- | --- |
| Alpha MainActivity | 2 / 42 / 3347 | 15 / 16 | DOWN、UP、click=1；keycode 29 DOWN/UP；文本 `a` |
| Beta MainActivity | 3 / 43 / 3351 | 17 / 18 | DOWN、UP、click=1；keycode 30 DOWN/UP；文本 `b` |

目标证据为 [`V/input-alpha.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/input-alpha.jsonl) 第 861–884 行与 [`V/input-beta.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/input-beta.jsonl) 第 330–351 行，不能只使用 `touchCallReturned` / `keyCallReturned` 判断成功。Alpha 首次画面见 [`V/initial-alpha.png`](../artifacts/android-remote-20261013/evidence/virtual-device-round/initial-alpha.png)。两屏 tap 为顺序短手势，本轮没有跨屏同时长手势或断连残留验收。

创建请求 flags 为 17419，实际 `Display.getFlags()` 为 3208；请求的 VirtualDisplay flags 与返回的 Display flags 是不同枚举，不能直接按数值比较。两显示属于同一个 display group，尺寸均为 800×600 / 160 dpi；它们不是两个 Android 用户或应用数据沙箱。初始参数为 `lockState=0`；后面单独验证 `lockState=1`，不能混淆两阶段。此路线未重新验收 `FLAG_SECURE` 内容。

### 主屏锁定及熄屏

[`V/final-events.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/final-events.jsonl) 第 281 行创建 VirtualDevice 6，`lockState=1`，其显示为 12 / 13。锁定前 Alpha / Beta 各自 count=1；[`V/always-unlocked-locked-policy.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/always-unlocked-locked-policy.txt) 第 44–60 行为 `showing=true`、`secure=true`、`SCREEN_STATE_OFF`、`INTERACTIVE_STATE_SLEEP`，内部 KeyguardStateMonitor 的 `mInputRestricted=true`。

此时再次对两个显示点击，目标均收到 DOWN/UP 并增至 count=2：[`V/final-alpha.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/final-alpha.jsonl) 第 931、937 行和 [`V/final-beta.jsonl`](../artifacts/android-remote-20261013/evidence/virtual-device-round/final-beta.jsonl) 的 display 13 记录。Alpha 的 task 50 / instance `24a4767e` 保持，Beta 的 task 51 / instance `47613f4e` 保持；[`V/locked-fresh-alpha.png`](../artifacts/android-remote-20261013/evidence/virtual-device-round/locked-fresh-alpha.png) 保存计数结果。截图命令使用最新缓存帧，`lastFrameElapsedRealtimeMs` 必须与点击和帧计数一起看，文件名本身不保证生成时刻有新的画面内容。

这证明已获 always-unlocked 权限的实验设备可以在本 VM 主屏安全锁定时继续工作；不代表普通 VD 默认具备该能力，也不代表所有 OEM、所有省电状态或后台长期运行都已经验收。

## 播放捕获与 UID 边界

第一项音频实验绑定 display 4：先开启捕获，再让 Alpha 的 440 Hz 与另一显示 display 5 的 Beta 880 Hz 开始播放。数据格式固定为 48 kHz、mono、PCM16LE。

- `V/events-pre-mic.jsonl` 第 119 行：捕获开始于 elapsed 131092 ms，设置 20 秒；第 130–133 行的播放配置 UID 为 10150。
- 第 134 行：完成时记录 392,192 帧、784,384 字节，完整样本 RMS 约 0.176523，peak 8191，耗时 20,140 ms。
- [`V/audio-capture-routing.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/audio-capture-routing.txt) 记录 `match UID 10150` 的 AudioMix；同一快照中 Beta UID 10151 的 AudioTrack 正在播放。
- [`PCM`](../artifacts/android-remote-20261013/evidence/virtual-device-round/virtual-audio-capture-alpha-media.pcm) 与 [`分析 JSON`](../artifacts/android-remote-20261013/evidence/virtual-device-round/virtual-audio-capture-alpha-media.pcm.analysis.json)：中间 1 秒 Hann 窗 RMS 0.17675532，440 Hz 为约 −12.04225 dBFS；880 Hz 仅约 −162.79 dBFS，处于本合成样本的数值残差水平。

**20 秒是实验墙钟上限，PCM 只有 8.1707 秒。** 目标音源在捕获启动约 11.6 秒后才进入并播放；没有音频路由时 helper 的非阻塞 read 返回 0，不向文件填零。不能把文件样本数当成连续 20 秒音频，也不能将差额直接解释为实时链路丢包。这里没有网络传输、编解码或时延测量。

同 UID 对照更进一步：[`V/same-uid-activities.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/same-uid-activities.txt) 保存 Alpha 的 AudioActivity 在 display 8 / task 48，而 MainActivity 在 display 9 / task 47，两者同属 UID 10150、PID 3347。`V/final-events.jsonl` 第 194、206 行明确捕获绑定 display 9，仍得到 [`virtual-audio-capture-same-uid-two-displays.pcm`](../artifacts/android-remote-20261013/evidence/virtual-device-round/virtual-audio-capture-same-uid-two-displays.pcm)：507,904 帧，即 10.5813 秒；任务墙钟耗时 12.058 秒。使用仓库 [`Analyze-Audio.mjs`](../experiments/android-remote/Analyze-Audio.mjs) 默认中间 1 秒 Hann 窗复核，RMS 0.17675532，440 Hz 约 −12.04225 dBFS；完整分析存于 [`V/audio-analysis.json`](../artifacts/android-remote-20261013/evidence/virtual-device-round/audio-analysis.json)。

这符合 [`VirtualAudioSession`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/core/java/android/companion/virtual/audio/VirtualAudioSession.java#310) 的实现：目标显示提供运行应用 UID 集，播放和注入的 AudioMix 都使用 `RULE_MATCH_UID`。选择 display 并不把同 UID 的其他 Activity 声音隔开。本对照证明同一 VirtualDevice 内两个显示上的反例；尚未推广到多个独立 VirtualDevice、应用显式音频设备选择或不同 Android 用户。

另外三个源码边界直接影响后续实验：

1. [`VirtualDeviceInternal`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/core/java/android/companion/virtual/VirtualDeviceInternal.java#469) 每个 VirtualDevice 缓存一个 VirtualAudioDevice。切换绑定显示前应关闭旧对象；本 helper 串行运行音频任务，没有验收同一设备的多个独立捕获端点。
2. [`GenericWindowPolicyController`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/companion/java/com/android/server/companion/virtual/GenericWindowPolicyController.java#280) 注册 listener 不回放现有 UID；[`VirtualAudioController`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/companion/java/com/android/server/companion/virtual/audio/VirtualAudioController.java#131) 在已有播放时还会推迟路由变化。因此先启动音频任务，再使目标 UID 进入显示，或明确验证一次离开/重新进入事件。
3. 不能从 `allowPrivilegedPlaybackCapture(false)` 推导本路线遵守 MediaProjection 的捕获策略。追加实测与底层条件如下。

### 追加：源策略对照

追加证据位于 [`virtual-device-followup/`](../artifacts/android-remote-20261013/evidence/virtual-device-followup/)，下文记为 `F/`；与前轮同一镜像、临时系统权限配置，但已重启，association 为 2，lab PID 2217。每次创建空显示，先初始化音频路由，再启动 Alpha MEDIA 音源；每项任务墙钟上限 8 秒，实际收到约 7.6 秒 PCM。每段独立关闭并重建资源。

| 音源 AudioAttributes 策略 | 实际 PCM frames | 中央 1 秒 440 Hz | 中央 RMS |
| --- | ---: | ---: | ---: |
| ALL，初始阳性 | 365568 | −12.04225 dBFS | 0.17675532 |
| SYSTEM | 363520 | −12.04225 dBFS | 0.17675532 |
| NONE | 363520 | −12.04225 dBFS | 0.17675532 |
| ALL，恢复阳性 | 364544 | −12.04225 dBFS | 0.17675532 |

`F/final-alpha.jsonl` 第 973、980、987、994 行分别记录 track policy=1/2/3/1，应用级 policy=ALL；最严格 track 设置真实生效，系统播放配置也分别记录 flags `0x800`、`0xC00`、`0x1C00`、`0x800`。PCM 位于 `F/app-files/virtual-audio-capture-policy-*.pcm`，统计见 `F/audio-analysis.json`。因此 NONE 结果不能解释为漏传参数或旧音源没有被替换。

源码条件与结果一致：[VirtualAudioSession 的捕获 mix](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/core/java/android/companion/virtual/audio/VirtualAudioSession.java#310) 只有 `LOOP_BACK`，而 [AudioPolicyMix](https://android.googlesource.com/platform/frameworks/av/+/android-16.0.0_r1/services/audiopolicy/common/managerdefinitions/src/AudioPolicyMix.cpp#431) 对 `NO_SYSTEM_CAPTURE`、`NO_MEDIA_PROJECTION` 与允许 usage 的过滤在 `is_mix_loopback_render(...)` 条件内；[普通投屏](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/media/java/android/media/AudioPlaybackCaptureConfiguration.java#131) 使用的组合是 `LOOP_BACK | RENDER`。[allowPrivilegedPlaybackCapture(false)](https://android.googlesource.com/platform/frameworks/base/+/android-16.0.0_r1/media/java/android/media/audiopolicy/AudioMixingRule.java#572) 只影响后者。本轮结论限于此系统权限音频路由和合成 MEDIA 源，不能推广为普通 APK、真实通话、DRM 或任意受保护音源都可获取。

## 远端麦克风与按设备授权

首次注入使用 VirtualDevice 3 / display 6。`V/events-pre-mic.jsonl` 第 158、169 行显示 660 Hz 合成 PCM 被注入接口接受，共 902,408 帧、耗时 20,022 ms、无 API 异常；但目标 MicActivity 的 RECORD_AUDIO 检查拒绝，故这一项只是写入端正例，不能证明 AudioRecord 收到声音。

[`V/mic-permission-before.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/mic-permission-before.txt) 保留授权状态诊断。主屏 `pm grant` 授权与 VD 内拒绝并不矛盾：实验 VirtualDevice 配置 `POLICY_TYPE_AUDIO=CUSTOM`，系统 dump 同时显示 `hasCustomAudioInputSupport=true`。

- [`PermissionManager.DEVICE_AWARE_PERMISSIONS`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/core/java/android/permission/PermissionManager.java#250) 包含 CAMERA 和 RECORD_AUDIO。
- [`resolveDeviceIdForPermissionCheck`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/core/java/android/permission/PermissionManager.java#2052) 在远端支持自定义音频输入时保留 VirtualDevice ID；只有不支持时才回落默认设备。持久权限以 persistent device ID 保存，不能把 `displayId`、输入设备 ID 和 VirtualDevice ID 混用。
- Android 16 [`pm grant`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/services/core/java/com/android/server/pm/PackageManagerShellCommand.java#2650) 没有 `--device` 参数，使用默认 Context 授权。
- [`Activity.requestPermissions`](https://android.googlesource.com/platform/frameworks/base/+/refs/tags/android-16.0.0_r1/core/java/android/app/Activity.java#5706) 的两参数调用自动传当前 `getDeviceId()`。MicActivity 新增 `request-permission` 命令，只请求并记录结果，授权后需独立发送 `mic-start`。

真实 VD 权限对话框截图见 [`V/mic-consent-alpha.png`](../artifacts/android-remote-20261013/evidence/virtual-device-round/mic-consent-alpha.png)。后续在 VirtualDevice 5 / display 10 请求权限，`V/final-alpha.jsonl` 第 917–919 行记录 `before=-1`，虚拟触摸点击对话框后 `grantResults=[0]`、`recordPermission=0`、`deviceId=5`。随后独立发出录音命令，并非授权回调偷偷启动。

| 对照 | 实际接收样本 | 中间 1 秒分析 | 结论 |
| --- | --- | --- | --- |
| 660 Hz 注入后录音 | 476,544 帧 / 9.928 秒，953,088 字节 | RMS 0.17675570；660 Hz −12.04223 dBFS | AudioRecord 实际收到预期合成音 |
| 注入结束后再录音 | 287,684 帧 / 5.9934 秒，575,368 字节 | RMS 0.70671935；660 Hz −66.85229 dBFS | 未出现注入时的强 660 Hz，但输入不是静音 |

接收文件为 [`V/mic-granted660.pcm`](../artifacts/android-remote-20261013/evidence/virtual-device-round/mic-granted660.pcm)、[`V/mic-no-injection.pcm`](../artifacts/android-remote-20261013/evidence/virtual-device-round/mic-no-injection.pcm)，统计见 `V/audio-analysis.json`；实际 AudioRecord start/completed 在 `V/final-alpha.jsonl` 第 920–923 行。注入任务本身接受 743,688 帧、运行 16.026 秒，与接收侧 10.027 秒录音区间不同，不能直接比较二者帧数判断丢失率。

正例整段只有两个满幅/削顶样本，位于约 5.6875 ms、7.9583 ms；稳态分析窗没有削顶。负例整段有 1,756 个此类样本，且前两个位置完全相同。这提示录音启动阶段可能短暂取到了虚拟音频路由生效前的模拟器输入，但当前证据没有逐样本路由切换时间，不能定论。

Android 16 的 [Goldfish 音频输入源码](https://android.googlesource.com/device/generic/goldfish/+/refs/tags/android-16.0.0_r1/hals/audio/device_port_source.cpp#439) 包含合成输入：`simulate_input` 为 true 时生成满幅 300 Hz；TinyALSA 创建失败时回退为满幅 220 Hz。它提供了无注入时仍出现周期信号的合理解释候选；本轮未保存命中具体 fallback 分支的 HAL 日志，不把候选解释当作已证实原因。模拟器无主机音频不保证 AudioRecord 返回零，也不能据此宣称静音、无缝切换、无失真、真实麦克风音质、AEC 或低延迟通过。

## 清理与剩余验收

本 helper 每项音频任务有 1–20 秒上限，使用非阻塞读写；结束由 worker 关闭 VirtualAudioDevice。父设备关闭前等待音频释放，再关闭虚拟键盘、触摸屏、显示和 VirtualDevice。

首轮关闭后立即取得的 `V/held-close-input.txt` 仍列旧输入设备，因此追加 `F/closed-after1s-input.txt`、`closed-after4s-input.txt`：EventHub / InputReader 不再列 AnyRemote，PendingEvent / InboundQueue / CommandQueue 均为空，VirtualDevice 活跃列表也为空。系统历史队列有自动产生的 SHIFT_UP(metaState=0) 与 DeviceReset。该次注入尚遇到 splash，未当作目标收过 DOWN 的成功样本；重建显示 4/5 后，目标 Alpha 点击计数=1，Beta 的 B DOWN/UP 均 metaState=0、文本为小写 `b`，见 `F/final-{alpha,beta}.jsonl`。

随后新建 association 3，等目标窗口真正显示后再测，见 `F/ready-held-initial-alpha.png`。Alpha display 14 / task 66 / device 23 在 elapsedRealtime=248698 ms 实际收到 DOWN；Beta display 15 / device 26 收到 SHIFT_DOWN、metaState=65。保持按下后执行 close，**Alpha 收到 ACTION_UP=1，并触发 click，count=1**，随后 Activity 销毁，见 `F/ready-closed-alpha.jsonl`；不是 CANCEL。关闭后 1 秒设备已从输入状态消失，见 `F/ready-closed-after1s-input.txt`。重建 display 16/17 后又得到正常触摸与小写 `b`，没有 Shift 残留，但这不能抹去旧窗口被触发的点击。

显式取消探针最初因固定使用 FINGER 而被 Builder 拒绝：Android 16 要求 `ACTION_CANCEL` 与 `TOOL_TYPE_PALM=5` 同时出现。修复后在 display 18 / task 71 的已就绪窗口，目标先收到 DOWN，再于 476217 ms 收到 ACTION_CANCEL=3；close 后 saveInstanceState 仍为 count=0，未产生 click。证据为 `F/cancel-final-alpha.jsonl`、`cancel-final-events.jsonl` 及 `cancel-closed-input.txt`。本次是单触点与受控 close 对照，不是所有异常退出、进程崩溃、多指或网络断开的恢复保证。正式实现需要显式取消语义，不能以析构或关闭设备替代。

最终环境恢复通过另一组重启后的证据确认。直接删除系统路径曾因只读失败；启用 verity 时也遇到 overlay teardown busy。本轮实际恢复方法是停止使用 `-writable-system` 的模拟器会话，正常重启同一 AVD，使临时修改的系统镜像不再使用；**不是声称失败的 rm 已成功**。

| 恢复项 | 最终证据 |
| --- | --- |
| 专用系统 APK 与 allowlist 路径不存在 | [`cleanup-system-paths.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-system-paths.txt) |
| APK 回普通安装 flags，无 SYSTEM / PRIVILEGED；角色权限不再授予，RECORD_AUDIO=false | [`cleanup-package.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-package.txt) |
| CDM association 与 APP_STREAMING role 列表为空 | [`cleanup-associations.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-associations.txt)、[`cleanup-role.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-role.txt) |
| hidden API 配置恢复未设置，verity 开启 | [`cleanup-hidden-api.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-hidden-api.txt)、[`cleanup-verity.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-verity.txt) |
| adbd 回 shell UID 2000 | [`cleanup-adbd-identity.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-adbd-identity.txt) |
| 无活跃 VirtualDevice | [`cleanup-virtualdevice.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-virtualdevice.txt) |
| 主屏退出安全锁定，showing=false、secure=false、屏幕 ON | [`cleanup-window-policy.txt`](../artifacts/android-remote-20261013/evidence/virtual-device-round/cleanup-window-policy.txt) |

追加轮次结束也撤销 association 2/3、APP_STREAMING role 与 hidden API 配置，回到不带 `-writable-system` 的正常启动。首次立即退出模拟器后的复核仍发现 hidden API 值为 1、角色权限尚在；重新撤销、等待并 sync 后，通过正常 guest reboot 再验收，确认 hidden API=null、role/association 为空、系统资格和权限已移除。追加后的最终恢复快照位于 `F/cleanup-*`，同时确认默认输入法 LatinIME、无障碍列表为空、Projection=null。保留普通 UID 失败样本、特权成功样本及 PCM；最终干净环境不能反向补足尚未测试的网络异常释放语义。

尚未由本轮回答：OEM 是否向第三方开放该角色或等价部署、量产系统的授权与升级方式、同 UID 跨独立 VirtualDevice 的音频行为、真实通话/DRM 等源、麦克风端到端时延/回声处理、弱网与非受控退出，以及此路线自身脱离 ADB 的网络控制和媒体传输。
