# 预研参考

## 源码与历史

Windows 旧预研位于同一远端的 [research/windows-app-remoting 分支](https://github.com/vilicvane/anyremote/tree/research/windows-app-remoting)，本机完整仓库位于 `research/`。正式版 `main` 重新初始化历史，两者独立提交和推送。

macOS 预研位于 [research/macos-app-remoting 分支](https://github.com/vilicvane/anyremote/tree/research/macos-app-remoting)，本机独立克隆位于 `research-macos/`。它从已验证的 [`4f720fb`](https://github.com/vilicvane/anyremote/commit/4f720fb2dc8d51ef0de9e0cdd8617f9e7b424ed3) 分叉，保留源码、报告和所需图形／视频 crates；主仓库不再维护一份重复的 macOS 实验源码。2026-10-23 的目录拆分没有重新运行设备验收。

进入正式开发前的代码基线是 [`d6b2a40`](https://github.com/vilicvane/anyremote/commit/d6b2a40f8837f23efe0ba3009349e36bd5ba00d7)。完整范围和证据边界以 [验证状态](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/validation-status.md) 为入口；实验成功不能直接推广成所有 APP 均兼容。

2026-10-09 的完整桌面及 UAC 恢复补充预研位于本机 `research` 提交 `e5ecd82`。正式版现已在两台 Windows VM 之间完成同一 APP 与普通桌面的往返，返回时复用原窗口。客户端启动、协议版本及各项实测范围见[Windows 客户端接入契约](windows-client-integration.md)。

2026-10-10 新增的 [任务栏缩略图工具栏专项验证](taskbar-thumbnail-toolbar.md) 位于正式仓库的独立 `experiments/thumbbar/`，不依赖预研源码构建。首次发布前采集与点击回传已通过；任意运行中 APP 的完整工具栏快照仍有根本缺口。

2026-10-11 追加 [任务栏进度采集验证](taskbar-progress.md)：两种进度 API 的精确捕获、本机原生显示和快照恢复已验证；无注入 UIA 能读取近似比例，但本轮无法据此区分普通、暂停和错误状态。

同日追加 [任务栏与 Shell 能力总览](taskbar-shell-validation.md)：传统／现代标签、Jump List、托盘、AppID 分组、overlay 与提醒分别验证，提供独立验收入口，并区分实际 Shell、进程内观测和本机镜像的证据范围。

2026-10-13 新增 Android 被控端预研：[技术路线与权限边界](android-capability-options.md)、[Android 16 虚拟机实测](android-remote-prestudy.md)。独立入口位于 `experiments/android-remote/`；覆盖主屏和两个独立显示、输入、任务迁移、缩放、锁屏及普通 APK 权限对照，尚未构成正式 Android 后端。

同日补充 [普通 APK 远程能力实测](android-remote-ordinary-prestudy.md)：实际安装 Remote APK，验证脱离 adbd 的 TCP、整屏／选定任务投屏、无障碍与跨显示输入、中文组词、音频 UID 过滤、权限及会话恢复边界。

另见 [VirtualDevice 系统权限实测](android-virtual-device-prestudy.md)：在隔离虚拟机临时系统层中验证双显示、定向虚拟输入、播放捕获、麦克风注入和锁屏对照，明确普通安装与系统集成之间的权限门槛。

2026-10-14 的 [macOS 视频延迟预研](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-video-prestudy.md) 增加 VideoToolbox 低延迟 H.264、Windows GPU surface 解码与呈现入口、有界 QUIC 媒体发送和丢帧恢复。离线编解码、跨机回放和真实 Safari 交互已有设备证据；用户确认处理系统授权弹窗后不再频繁退回 VIEW ONLY，延迟优化的适用范围仍以报告为准。

macOS 的入口和本机路径均相对 `research-macos/`：

| 内容 | 路径 |
| --- | --- |
| 原生探针、桥接、IME 和 QUIC 测试客户端 | [experiments/mac-remote/](https://github.com/vilicvane/anyremote/tree/research/macos-app-remoting/experiments/mac-remote) |
| 能力与权限边界 | [docs/mac-remote-capabilities.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-capabilities.md) |
| 捕获与输入 | [docs/mac-remote-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-prestudy.md) |
| 锁屏、休眠及会话切回 | [docs/mac-remote-session-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-session-prestudy.md) |
| 虚拟显示器 | [docs/mac-remote-virtual-display-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-virtual-display-prestudy.md) |
| QUIC 交互与控制权 | [docs/mac-remote-interaction-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-interaction-prestudy.md) |
| 原生输入法 | [docs/mac-remote-ime-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-ime-prestudy.md) |
| 视频延迟与恢复 | [docs/mac-remote-video-prestudy.md](https://github.com/vilicvane/anyremote/blob/research/macos-app-remoting/docs/mac-remote-video-prestudy.md) |

以下 Windows 路径相对 `research/`：

| 能力 | 本机源码位置（相对 `research/`） | 预研文档（相对 `research/docs/`） |
| --- | --- | --- |
| 会话接管、远程显示、DPI | `crates/rds-provider/`、`drivers/remote-idd/`、`src/remote_display.rs` | `windows-prestudy.md`、`multi-dpi-session-validation.md` |
| 主窗口、弹层、窗口状态 | `src/window_family.rs`、`src/app_surfaces.rs`、`src/window_placement.rs` | `popup-overlap-validation.md`、`multi-app-acceptance.md` |
| 捕获、编解码、显示和帧延迟 | `src/capture.rs`、`src/gpu_video.rs`、`src/client_compositor.rs`、`src/frame_latency.rs` | `video-gpu-pipeline.md`、`frame-pacing.md` |
| 同一会话 APP / 完整桌面视图 | `src/capture.rs`、`examples/desktop_capture_probe.rs`、`scripts/Test-LabActiveSessionUac.ps1` | `full-session-view.md` |
| 键鼠与跨权限输入 | `src/client_keyboard.rs`、`src/privileged_input.rs`、`src/bin/input_helper.rs` | `privileged-windows.md`、`uac-control.md` |
| 输入法、TSF 与跨权限组词 | `crates/ime-bridge/`、`src/client_ime.rs`、`src/remote_ime.rs` | `ime-redirection.md`、`ime-integrity-validation.md` |
| QUIC 和协议 | `src/quic_transport.rs`、`src/demo_transport.rs`、`src/remote_wire.rs` | `quic-demo.md` |
| 音频、麦克风 | `src/audio_capture.rs`、`src/audio_codec.rs`、`src/microphone.rs` | `microphone.md` |
| 系统 WebAuthn、Passkey | `src/system_passkey.rs`、`src/passkey_stream.rs`、`src/bin/passkey_bridge.rs` | `passkey.md` |
| 剪贴板、文件交换 | `src/clipboard_exchange.rs`、`src/data_transfer.rs`、`src/exchange_stream.rs` | `quic-demo.md` |

## Windows 预研的验收范围

- 2026-10-09 的预研验证了同一会话的桌面与 APP 捕获可同时工作，也验证了取消固定 UAC 提示后原 APP 恢复捕获。正式 Host 会报告输入桌面变化，客户端需在普通桌面恢复后重新取得映射。UAC 安全桌面的视频和输入仍待接入。见[附加通道的安全桌面说明](windows-client-channels.md#安全桌面)。
- 独立 DPI 预研使用两个 Host、两条 QUIC 连接，原生窗口分别在 96、144、192 DPI 下重建字体。正式版由同一连接持有多个 APP 视图。复验时需同时核对两窗口的实际 DPI、字体、呈现画面和分离后的原始位置。见[多 DPI 预研实测](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/multi-dpi-session-validation.md)。
- 当前自定义会话 provider 使用过的同一登录会话，退出 AnyRemote 或回到本机后，仍不能交给普通 RDP 接管。保留原实例的本机与 AnyRemote 往返已验证；用户已接受前述限制。见 `research/docs/rdp-session-handoff-investigation.md`。
- 源端刷新相位同步没有实现；帧率限制和显示反馈测量不能替代它。更底层显示路线属于可选的进一步预研。
- 重度弱网仍存在排队延迟；自适应码率、媒体过期处理和独立控制下行需要在正式实现中补齐。
- 高权限 APP 的 TSF 方案已通过范围受限的实验，完整客户端助手接入仍待实现。多窗口生命周期、原生文件拖放、原锁态恢复等也有明确的后续工作。
- Windows Hello 和 1Password 已经用户完成创建、使用和签名验证。系统插件可见性涉及调用程序的可信代码签名；实验中的临时信任不等于正式部署方案。

## 本机实验数据

2026-10-09 整理工作目录时，原 Git 目录、源码及 `target/` 移入 `research/`，原有索引和提交保持一致。正式版在当前路径重新初始化。

2026-10-23 将 macOS 预研分支独立克隆到 `research-macos/`。历史报告内的源码／构建命令相对该克隆根目录执行；历史 `artifacts/...` 证据仍位于正式仓库根目录的 `artifacts/`，没有复制、改写或提交设备日志、身份文件和旧构建产物。重新运行时应在新克隆中构建，并显式指定本轮输出和身份路径。

`artifacts/` 和 `appsandbox.log` 留在当前根目录并被忽略。实验 VM 的虚拟磁盘、服务和历史记录使用原绝对路径，本次没有迁移虚拟机存储或修改其注册。

预研文档中原来的 `artifacts/...` 链接，在这个本机布局下需从正式版根目录解析。历史报告和旧启动记录保留原文；Windows 旧预研构建产物已移入 `research/target/`，需要运行某轮实验时重新核对并生成启动记录。Git 分支不包含这些本机数据、证书或凭据。

App Sandbox 管理仍可显式选择原配置，例如在正式版根目录执行：

```powershell
$env:ANYREMOTE_LAB_CONFIG = (Resolve-Path ./artifacts/appsandbox-migration/lab-config.json).Path
./research/scripts/Invoke-LabVmRequest.ps1 -Action status
```

此命令只查询状态；旧 Demo 的完整启动流程未作为目录整理的一部分重新验收。
