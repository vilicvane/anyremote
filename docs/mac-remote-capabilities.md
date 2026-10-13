# macOS Remote 技术路线与证据边界

资料核对日期：2026-10-13。本文整理公开文档和开源实现中的技术依据，不记录设备实验通过结果，也不代表正式版已经实现 macOS 被控端。

## 目标与研究范围

AnyRemote 的目标是从不同平台的客户端控制不同 Remote 上的 APP 或完整桌面，并将它们融合到同一客户端工作环境中。macOS Remote 指被控端为 Mac；客户端可以是 Windows、macOS 或 Linux，不以 Apple 自带的 Mac 到 Mac 屏幕共享为产品边界。

用户接受技术限制下的本机与远端互斥控制。理想行为是用户能在两端切换，继续操作同一登录会话中的原 APP 实例和文档；客户端的 APP 视图与完整桌面视图也应复用该会话。并行、隔离的多用户控制属于可进一步探索的能力，不是首轮成立的前提。

首轮优先研究会话身份、显示归属、捕获连续性和控制权交接。原有 Windows 预研见 [预研参考](research-reference.md)；Windows provider、remote IDD 和安全桌面的结论不能直接作为 macOS 证据。

## 必须分别验证的状态

| 状态 | 要回答的问题 |
| --- | --- |
| 已登录且本机活动的会话 | 是否能捕获、控制原 APP，断连重连后是否仍为原实例？ |
| 普通锁屏 | 锁定后捕获什么内容、输入能到达哪里、解锁是否恢复原流？ |
| 原用户会话切出 console | 原进程是否继续绘图，捕获与注入是否仍属于原会话，本机接回能否停止远端控制？ |
| 隐私遮罩或物理屏幕置黑 | 本机旁观者看不到什么，本机输入是否被限制；不能据此推定会话已安全锁定。 |
| 无显示器或 MacBook 合盖 | WindowServer、显示列表、图形加速、系统睡眠和网络是否保持可用？ |
| 注销、重启和 FileVault 解锁前 | 哪些服务已运行，是否需要新的登录会话，如何重新启动被控端？ |

普通锁屏、切出会话、显示睡眠和整机睡眠是不同状态。重启或注销后的应用恢复也不等同于保留原进程实例。

## 公开接口与官方语义

### 屏幕、APP 与窗口捕获

ScreenCaptureKit 提供 `SCShareableContent`、`SCContentFilter` 和 `SCStream`，可选择显示器、运行中的 APP 和窗口，获得带元数据的媒体样本。Apple 示例使用 `SCContentFilter(desktopIndependentWindow:)` 选择单窗口，也展示显示器内容筛选、音频采集以及运行中更新流配置。

这些接口支持建立捕获原型，但没有单凭 API 名称证明完整 APP 远程交互。主窗口、独立弹窗、全局菜单栏、文件对话框、全屏、Spaces、最小化和遮挡应分别记录；单窗口捕获成功不等同于所有关联界面都可见、可交互。

来源：[ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit)、[Apple macOS 捕获示例](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-in-macos)。访问日期：2026-10-13。

### 同一登录会话与活动状态

Apple 的 Fast User Switching 文档说明：切出的登录会话保留进程，进程可继续运行和向屏幕缓冲绘图；该会话不再接收物理键鼠输入，应用检查显示器时可能表现为显示器睡眠。应用也可能自行降低后台工作量。因此，保留进程有官方语义依据，持续实时绘图和第三方捕获仍需逐项实测。

`SessionGetInfo` 可获得登录会话标识；`CGSessionCopyCurrentDictionary` 提供当前图形会话信息，包括用户、是否位于 console、登录是否完成。用户 ID 与登录会话 ID 不相同，不能仅凭用户名判定回到了同一会话。该编程文档为归档资料，需在目标系统确认实际行为。

来源：[Supporting Fast User Switching](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPMultipleUsers/Concepts/FastUserSwitching.html)、[Window Server Session Properties](https://developer.apple.com/documentation/coregraphics/window-server-session-properties)。访问日期：2026-10-13。

### 显示配置与捕获权限

Quartz Display Services 公开提供显示器枚举、模式配置、镜像、显示捕获和释放等能力。本文尚未核实到公开的任意虚拟显示器创建接口；这表示当前证据范围，不是第三方实现不可行的结论。

ScreenCaptureKit 要求用户授予相应捕获权限。Apple 另公开列出 `com.apple.developer.persistent-content-capture`，用于需要持续屏幕捕获的 VNC 类应用。存在该 entitlement 不等同于已经取得授权，也不能据此推定其允许跨会话捕获、绕过锁屏或控制登录界面。

来源：[Quartz Display Services](https://developer.apple.com/documentation/coregraphics/quartz-display-services)、[Persistent Content Capture](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.persistent-content-capture)。访问日期：2026-10-13。

## 私有接口与开源实现证据

### 切出原会话：Chromium curtain 路线

Chromium 的 macOS curtain 实现保留原用户会话中的 host 进程，将会话从本机 console 切出，并监听本机会话重新激活；本机接回时断开远端连接。它先安装切回通知处理，再进行切换，提供了互斥控制及本机恢复的具体实现参考。

其 `base::mac::SwitchToLoginWindow()` 动态加载私有 `login.framework`，查找并调用 `SACSwitchToLoginWindow`。因此，这个实现的自动会话切换步骤不是已文档化的公开 API。

源码还保留以下限制：无物理显示器时切换可能静默失败；当前 curtain 进程模型拒绝登录屏幕连接，以免登录期间连接断开导致本机未受遮挡；会话信息异常时拒绝继续。这些是 Chromium 的实现策略和历史问题记录，需要针对目标系统复验，不能直接判定为 macOS 永久限制。

来源：[Chromium curtain_mode_mac.cc](https://github.com/chromium/chromium/blob/main/remoting/host/curtain_mode_mac.cc)、[Chromium login_util.cc](https://github.com/chromium/chromium/blob/main/base/mac/login_util.cc)。访问日期：2026-10-13；链接指向可变的 `main`。

### 虚拟显示器：DeskPad 路线

DeskPad 的私有头文件声明 `CGVirtualDisplayDescriptor`、`CGVirtualDisplay`、`CGVirtualDisplaySettings` 和 `CGVirtualDisplayMode`。实际代码创建显示描述、设置尺寸和标识，实例化显示器，再应用 HiDPI 与分辨率模式。这提供了可重现实验的入口。

这组接口按私有 API 路线评估。创建虚拟显示器本身不创建独立用户会话，也不自动实现本机隐私遮挡。需要观察创建者所属会话、显示归属、窗口移动、销毁后的恢复、进程崩溃及系统升级行为。所查看的 DeskPad 捕获代码使用 `CGDisplayStream`；新探针应独立验证 ScreenCaptureKit，不能把旧捕获路径的结果直接移植为新路径证据。

来源：[DeskPad CGVirtualDisplayPrivate.h](https://github.com/Stengo/DeskPad/blob/main/DeskPad/CGVirtualDisplayPrivate.h)、[DeskPad ScreenViewController.swift](https://github.com/Stengo/DeskPad/blob/main/DeskPad/Frontend/Screen/ScreenViewController.swift)。访问日期：2026-10-13；链接指向可变的 `main`。

## Apple 系统产品能力

Apple 自带高性能 Screen Sharing 支持一个或两个虚拟显示器；以本机当前登录用户连接时，会将物理显示器置黑，并限制本机同时使用。官方说明该模式适用于 Apple silicon 和 macOS 14 及以后版本，单台 Mac 同时只能存在一个高性能屏幕共享会话。

Apple Remote Desktop 另提供 curtain／锁屏控制，允许管理员控制时遮住本机用户视图。这些产品行为证明 macOS 系统具备相应的会话和显示组合能力，但不证明第三方可以通过同等公开接口或跨平台协议直接使用。可将其作为对照实验；对其依赖和互操作需要单独建立证据。

来源：[Screen sharing type options on Mac](https://support.apple.com/en-euro/guide/mac-help/mchl1883115d/27/mac/27)、[Control or observe one client computer with Remote Desktop](https://support.apple.com/en-by/guide/remote-desktop/apd2450a787/mac)。访问日期：2026-10-13。

## 重启、网络与 MacBook 合盖

Apple silicon 上的 macOS 26 及以后版本支持在开启 Remote Login、启动阶段网络可用时，通过 SSH 密码认证解锁 FileVault。Apple 的 OpenSSH 手册说明：数据卷解锁前，普通 SSH 配置和账户配置不可用；密码认证解锁后会短暂断开，待挂载数据卷和启动其余服务后，正常 SSH 服务才可用。

因此，不能沿用“FileVault 重启后一定需要现场首次解锁”的旧结论，也不能把当前已登录后的 SSH 公钥或 Tailscale 可达性视为解锁前可达性。应独立验证网络、密码认证交互与服务恢复，不改变用户的加密配置来省略该边界。

来源：[Apple Intro to FileVault](https://support.apple.com/en-gb/guide/deployment/dep82064ec40/web)、[Apple OpenSSH apple_ssh_and_filevault.7](https://github.com/apple-oss-distributions/OpenSSH/blob/main/apple_ssh_and_filevault.7)。访问日期：2026-10-13。

Apple 对 MacBook 合盖使用外接显示器的说明包含接电、外接键鼠以及附件授权条件。合盖、无外屏、断电和睡眠应分别测试；不能用有外屏的合盖结果替代无头验收，也不能把防止空闲睡眠等同于已解决合盖运行。

来源：[Apple 外接显示器排障](https://support.apple.com/en-nz/102501)、[Apple 附件连接授权](https://support.apple.com/en-gb/102282)。访问日期：2026-10-13。

## 最小实验顺序与判定依据

1. 在同一个已登录 GUI 会话启动探针与测试 APP，记录 PID、进程启动时间、登录会话 ID、窗口 ID、显示器 ID 和坐标比例。用持续变化的测试画面核实新帧，不能把最后一张静止帧当作捕获仍正常。
2. 验证桌面／单窗口捕获、遮挡、最小化、APP 切换和关联弹层；断开重连后核对原进程与原文档，记录流停止和恢复过程。
3. 用户在场时分别测试普通锁屏、切至登录窗口和切到另一账户。记录会话、显示列表、流错误及帧状态；本机接回时核对输入释放和远端控制停止。
4. 隔离测试私有虚拟显示器的创建、分辨率切换、窗口迁移、销毁和异常退出。确认实验显示器消失、原窗口可从本机继续操作后，才能认定恢复成功。
5. 最后安排外屏拔除、合盖、睡眠恢复和重启。需要认证或本机观察的步骤提前协调，形成逐状态的成功、失败及未测记录。

输入法保留客户端原生候选界面的目标不变；组合文本、插入点位置、提交／取消、快捷键、持键和断连释放应作为专项验证，本文不从捕获或会话能力推导 IME 兼容结论。音频、剪贴板、文件交换和各客户端渲染也需要独立验收。
