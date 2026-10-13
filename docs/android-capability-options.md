# Android 远程能力与技术路线

资料核验：2026-10-13。研究对象为 Android **被控端**，同时覆盖单 APP 与整机操作；暂不以分发渠道或无人值守等产品条件排除路线。

本文的证据来自官方文档、固定版本 AOSP 源码及工具维护者资料，均不代表本轮实测通过。本轮实验基线为 Android 16 / API 36 AOSP Emulator；API 37 新文档单列，量产设备覆盖尚未确认。AnyRemote 正式版也尚未据此实现 Android 后端。

## 路线地图

“单 APP”有三个不同含义：只捕获当前 APP 的画面、把已有 task 移到独立显示、创建新的 APP 实例。三者不能互相替代；独立显示通常仍共享同一 Android 用户、应用数据和部分系统服务。

| 路线 | 画面与输入 | 独立显示 / APP 运行 | 权限与分发前提 |
| --- | --- | --- | --- |
| 普通 APK：MediaProjection + Accessibility | 可捕获整屏；Android 14 QPR2 起支持用户选择单 APP。无障碍提供节点操作、全局动作与手势，不能视作完整原始输入注入。[单 APP 捕获][app-sharing]、[无障碍][accessibility] | 投屏的 VirtualDisplay 是捕获输出，不自动产生与手机前台独立的 APP。普通 `DisplayManager` 的自有内容显示是另一候选，但任意第三方 Activity 的启动有限制，见下文。 | 用户逐次授予投屏会话；启用无障碍。目标 API 34+ 要声明并运行 mediaProjection 前台服务。[投屏要求][projection]；Google Play 对无障碍用途有申报、披露和同意要求，普通远控用途不能自动声明为辅助残障工具。[分发规则][play-accessibility] |
| shell / ADB / scrcpy；Shizuku 作为授权承载 | scrcpy 有整屏镜像、显示选择、SDK 输入及 HID 路线，通常无需 root；前提是调试授权及 ROM 允许相应 shell 权限。[项目][scrcpy] | scrcpy 已提供 `--new-display`、指定启动 APP、关闭时销毁或迁回主屏、动态 resize。其实现使用系统接口和受限 flags，不能按普通 APK 权限推导。[显示文档][scrcpy-display]、[源码][scrcpy-source] | ADB 需要用户开启并授权调试。Shizuku 将代码运行或 Binder 调用委托给 shell/root 身份，权限仍由启动身份与 ROM 决定；非 root 启动需在重启后重新激活，不是给 APK 永久系统权限。[Shizuku API][shizuku] |
| 系统集成 / Companion VirtualDevice | 官方提供虚拟显示、虚拟输入和 APP 音频路由，可把远端麦克风用于被串流 APP。[官方架构][companion] | Android 13 起支持在与主屏分离的显示启动或迁移 APP；可管理关联输入与显示。仍须处理目标 APP 拒绝远程显示、跨 APP 跳转及生命周期。 | `COMPANION_DEVICE_APP_STREAMING` 当前官方路线要求 OEM 预装 priv-app、审核、用户关联授权，再取得 `CREATE_VIRTUAL_DEVICE`。公开的 VirtualDevice 查询 API 不等于拥有创建和控制权限。[官方前提][companion] |
| root / custom ROM | 可研究特权守护进程、输入设备及系统捕获接口；修改 framework / SELinux / 音频策略能进一步改变边界。 | 可定制 trusted display、task 管理、焦点和保活策略，但每项都需要具体实现与验证；root 本身不等于已经解决这些功能。 | 用户设备须支持所选提权或系统安装方式；普通 APK 分发无法授予这些权限。系统签名、Linux UID、SELinux 和服务端权限检查需分别核对。[权限差异][shizuku] |
| 虚拟 Android / 容器 | 在自有 guest 中选择上述普通、shell 或系统路线，再串流 guest 画面与输入。 | 可以拥有与手机完全分离的 Android 环境；不是直接延续手机内已有 APP 实例、登录态或硬件身份。Emulator 适合 API / 生命周期基线；Waydroid 是 Linux 容器路线。[AVD][avd]、[Waydroid][waydroid] | 需维护 Android 镜像、更新、应用安装及宿主资源。guest root 与物理手机 root 是不同权限域；镜像生态、ABI、硬件和应用兼容性需另验。 |

### 普通 APK 的独立显示边界

`createVirtualDisplay`、`OWN_CONTENT_ONLY` 与 `setLaunchDisplayId` 都有公开 API；这足以保留“自有/配合 APP 在独立显示运行”的研究方向，但不能拼接成“普通 APK 可任意后台运行第三方 APP”的结论。[DisplayManager][display]

在固定 Android 16 AOSP 提交 `99b01a65cc4c104933788b3143285ab6bae65827` 中，Activity 启动检查先判断 **trusted**，再判断 **public/private**：无特权豁免时，untrusted display 要求目标 Activity 允许嵌入，并要求调用方有 `ACTIVITY_EMBEDDING` 或其 UID 已在该显示中；public 标志不会跳过这一层。创建 trusted display 则另有 `ADD_TRUSTED_DISPLAY` 权限检查。普通 APK 的完整组合、首个 Activity 如何进入显示及目标 APP 配合程度，仍需独立探针验证。[ActivityTaskSupervisor][launch-source]、[DisplayManagerService][display-source]

## 会话体验与系统边界

| 路线 | 锁屏、屏灭与后台 | 音频 | IME 与本地认证 |
| --- | --- | --- | --- |
| 普通 APK | API 36 所在的 Android 15 QPR1+ 范围，设备锁屏会停止 MediaProjection；进程被杀、用户撤销或另一投屏也会结束会话。前台服务不免除这些规则。屏幕电源状态、keyguard 与进程存活要分别记录。[投屏][projection] | Android 10+ AudioPlaybackCapture 需投屏同意和 `RECORD_AUDIO`，限同用户配置文件、允许的 usage 与目标捕获策略；可按 UID 筛选。单 APP 视频不自动保证同范围音频；没有据此获得任意 APP 麦克风替换能力。[音频捕获][audio-capture] | 可研究文本节点操作、API 33+ AccessibilityInputConnection；它们受当前编辑目标和焦点约束。不能据此宣称已有客户端原生候选窗桥接。认证仍由 Android / 目标 APP 完成。[编辑接口][a11y-ime] |
| shell / scrcpy / Shizuku | scrcpy 文档支持物理屏灭时镜像；这不等同于绕过 keyguard 或重启后自动恢复。独立显示存活、主屏锁定及调试服务死亡需按版本 / ROM 验证。[项目][scrcpy] | scrcpy Android 11+ 有音频转发；`output` 是设备输出，`playback` / 复制播放受 APP 捕获策略影响。不能用整机有声证明两个 APP 已分轨；麦克风采集也不等于远端麦克风注入。[工具音频][scrcpy-audio] | SDK 文本注入有限；UHID 经 Android 键盘布局与 IME，显示 IME 策略可配置。客户端提交 Unicode、Android IME 和客户端完整组合输入是三项不同能力。调试权限不提供生物认证替身。[键盘][scrcpy-keyboard] |
| 系统 / Companion | 支持关联输入的 VirtualDevice 可有独立锁态；用户 lockdown 必须锁所有显示。Android 16 CDD 已删除 Android 13 的强制 idle-timeout / 超时断开条款，不能照搬旧要求。长期驻留仍取决于系统集成与连接策略。[Android 16 CDD][cdd] | 官方设计包含串流 APP 的音频捕获、远端麦克风替换；具体多 APP 隔离、音频焦点和音效链仍需验证。[官方架构][companion] | 虚拟键盘解决输入设备连接，不自动解决客户端 IME。CDD 禁止 virtual-device 认证 UI，且虚拟设备解锁状态不能用作 Keystore 用户认证。[Android 16 CDD][cdd] |
| root / custom ROM | 可修改电源、keyguard、后台和显示策略；必须区分系统改造与仅获 root 的结果。 | 可研究系统音频策略 / HAL 接入；不能由 root 推导已具有稳定的逐 APP 分轨、回声消除或双向音频。 | 可定制 InputMethod / 系统桥接。root 不意味着能导出硬件 Keystore 私钥或伪造其硬件执行的认证条件。[Keystore][keystore] |
| 虚拟 Android / 容器 | guest 的锁屏、进程生命周期与宿主窗口状态分离；可控制 guest 运行条件，但仍需处理 guest 内 APP 生命周期。 | 音频后端及路由在 guest / 宿主两层验证；模拟器软件链路不能代表真机音频 HAL。 | 可安装 guest IME、接入虚拟键盘；真实手机的 Passkey、生物识别、NFC、相机及 TEE 不会因镜像 APP 而自动继承，须验证设备或服务桥接方案。 |

共同边界：`FLAG_SECURE` 与普通黑屏要区分。非 secure virtual display 会隐藏安全窗口；创建 secure display 需要系统保留权限，而且 **trusted 不等于 secure**。Companion 还要遵守目标 APP 的远程显示及敏感内容规则。画面可见、输入送达、认证完成必须各有证据。[安全显示][display]、[Android 16 CDD][cdd]

## 新 SDK 路线：与 API 36 分开

- **API 37 自有内容投屏**：`MediaProjectionConfig.Builder.setOwnAppContentProvided` 与 `AppContentProjectionService` 允许 APP 为系统选择器提供自身内容。它要求提供方配合和用户选择，不是任意第三方 APP 的截获/独立运行授权；设备支持与量产覆盖待确认。[API 文档][projection37]
- **ComputerControl**：当前 `VirtualDeviceManager` 文档新增设备扩展库 / 预装平台应用、ASSISTANT role、`ACCESS_COMPUTER_CONTROL`、agent 与目标应用名单及逐 APP 同意等条件。列为新 SDK / 系统生态候选，不能视为本机 API 36 已有的通用远控入口，也不能仅凭类名存在判断可创建 virtual device。[当前文档][computer-control]

## 剩余验证问题

1. **身份与三显示并存**：以实际 UID、权限、flags 为前提，能否让 display 0 与两个独立显示同时运行、分别持续出帧？普通 APK、shell 与 root 结果分别记录，不能混用。
2. **真实输入归属**：从 scrcpy / 原型控制链路送入触摸、键盘、鼠标，能否只改变目标显示？与本机操作交叠时是否抢焦点、取消手势或改变 IME？`adb shell input` 只能作辅助诊断，不能代替该验收。无障碍的 `dispatchGesture` 明确会取消进行中的用户/服务手势。[API 约束][accessibility]
3. **实例连续性**：迁移 task、关闭显示的 preserve / destroy、resize 与断连重建后，task、Activity 实例、编辑状态分别如何变化？同 PID 或同 task ID 不能证明没有 Activity 重建。
4. **APP 与系统跳转**：链接、文件选择器、分享、权限提示、登录和多窗口 APP 是否停留在预期显示？普通 APK 的单 APP 捕获在这些切换中隐藏或泄露什么？目标不允许嵌入/远程显示时如何呈现失败？
5. **锁屏与恢复**：分别验证仅屏灭、普通 keyguard、lockdown、重启、服务退出、投屏撤销；区分会话停止、安全内容隐藏与编码器无帧，记录恢复是否重新要求用户授权。
6. **音频与编辑**：两 APP 同时播放能否隔离，手机与远端能否同时听，麦克风如何路由？中文组合、候选、删除、选区、快捷键和失焦时状态是否正确？本地认证能否返回原 APP / task 并继续流程？
7. **真机差异**：AOSP x86_64 Emulator 只能回答对应镜像的机制问题。OEM shell 权限、后台回收、锁屏定制、ARM APP / 游戏、硬件编码吞吐与热量、DRM、TEE / 生物识别和真实网络必须在代表性物理设备另验。

[projection]: https://developer.android.com/media/grow/media-projection
[app-sharing]: https://developer.android.com/about/versions/14/features/app-screen-sharing
[accessibility]: https://developer.android.com/reference/android/accessibilityservice/AccessibilityService
[play-accessibility]: https://support.google.com/googleplay/android-developer/answer/10964491
[display]: https://developer.android.com/reference/android/hardware/display/DisplayManager
[launch-source]: https://android.googlesource.com/platform/frameworks/base/+/99b01a65cc4c104933788b3143285ab6bae65827/services/core/java/com/android/server/wm/ActivityTaskSupervisor.java#1277
[display-source]: https://android.googlesource.com/platform/frameworks/base/+/99b01a65cc4c104933788b3143285ab6bae65827/services/core/java/com/android/server/display/DisplayManagerService.java#1928
[scrcpy]: https://github.com/Genymobile/scrcpy
[scrcpy-display]: https://github.com/Genymobile/scrcpy/blob/master/doc/virtual-display.md
[scrcpy-source]: https://github.com/Genymobile/scrcpy/blob/master/server/src/main/java/com/genymobile/scrcpy/video/NewDisplayCapture.java
[scrcpy-audio]: https://github.com/Genymobile/scrcpy/blob/master/doc/audio.md
[scrcpy-keyboard]: https://github.com/Genymobile/scrcpy/blob/master/doc/keyboard.md
[shizuku]: https://github.com/RikkaApps/Shizuku-API
[companion]: https://source.android.com/docs/core/permissions/app-streaming
[cdd]: https://source.android.com/docs/compatibility/16/android-16-cdd#9_11_keys_and_credentials
[audio-capture]: https://developer.android.com/media/platform/av-capture
[a11y-ime]: https://developer.android.com/reference/android/accessibilityservice/InputMethod.AccessibilityInputConnection
[keystore]: https://developer.android.com/privacy-and-security/keystore
[avd]: https://developer.android.com/studio/run/managing-avds
[waydroid]: https://docs.waydro.id/
[projection37]: https://developer.android.com/reference/android/media/projection/MediaProjectionConfig.Builder#setOwnAppContentProvided(boolean)
[computer-control]: https://developer.android.com/reference/android/companion/virtual/VirtualDeviceManager
