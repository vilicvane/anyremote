# Windows 客户端附加通道边界

本文记录内部协议 v4 的 Windows 附加通道和双机验收范围。部署、视图生命周期与输入恢复流程见 [Windows 客户端接入契约](windows-client-integration.md)。

控制和输入使用两个已鉴权的双向流。视频与音频共用服务端单向流接收器，按帧头分发。剪贴板与文件使用独立的双向交换流。`Welcome` 中的 `app_audio`、`microphone` 与 `clipboard_exchange` 标识本机配置，实际操作仍需等对应请求的授权及就绪结果。线上类型见 [protocol.rs](../crates/anyremote-session/src/protocol.rs)、[audio.rs](../crates/anyremote-session/src/audio.rs) 和 [exchange.rs](../crates/anyremote-session/src/exchange.rs)。

| 能力 | 正式代码已提供 | 尚未接入 |
| --- | --- | --- |
| APP 音频／麦克风 | 授权 APP 进程树采集、QUIC PCM 下行和 WASAPI 播放已通过双 VM 信号隔离验证。麦克风按用户操作和指定远端虚拟设备接入 | 双向虚拟麦克风的实际声音、长期音画同步、通话质量仍待验收 |
| 剪贴板／文件 | 选中的 attachment 可以显式 Push／Pull 文本与普通文件，逐文件核对 SHA-256。VIEW2 与 UI2 已完成产品交换 | 直接拖放到远端 APP、虚拟文件、富文本 |
| WebAuthn／Passkey | Windows 原生请求与取消、内部请求校验，以及正式 provider 对指定动态通道的只读观测 | 正式协调会话的系统来源实测、用户同意及端到端认证 |
| 输入桌面 | 只读检测当前登录的桌面变化，退休原视图、音频和输入，清理完成后发出对应 revision 的 Ready | UAC 安全桌面的视频、凭据界面及输入 |

## 音频

[公共库说明](../crates/anyremote-windows-audio/README.md) 和 [实现](../crates/anyremote-windows-audio/src/lib.rs) 是可复用基础：`Source` 选择进程树、默认通信麦克风或指定采集端点；`Capture` 固定在线程上持有 MTA，`run` 等待原生数据／取消／进程退出／设备变化，包保留设备位置、QPC、时间戳有效性和不连续标记。PCM 为 48 kHz、双声道 i16。`run` 返回后仍需释放采集对象，不能把停止读取当作设备已停。

本轮私有接入已实现 APP／连接绑定、麦克风显式启停及世代、有界队列、过期处理和原线程退出确认。系统通信处理保留 Windows 和设备提供的语音效果，实际 AEC 及通话质量需要按设备验证。设备变化后，用户需要重新开启麦克风。

2026-11-22，VIEW2 上两个独立进程同时播放 1 kHz 和 1.7 kHz 的标记音，仅授权 1 kHz 窗口。UI2 通过认证 QUIC 接收 PCM，经 WASAPI 播放并回读客户端进程声音。首次稳定运行 `cross-vm-02` 的四秒回读共 191,520 帧，190,080 帧含授权标记，邻居标记为零。未配置虚拟麦克风时，开启请求返回不可用，APP 声音仍可播放。

早期测试中，窗口变化期间音频曾提前结束。Host 修正授权复查后，`cross-vm-04` 对授权窗口连续移动 50 次。客户端收到 58 次窗口变化，始终使用同一音频代次。四秒回读共 191,040 帧，187,200 帧含授权标记，邻居标记为零。以上使用配套开发包。中间一次 `cross-vm-03` 混用了不同开发版本，客户端遇到陌生的 InputDesktopReady 后断开。最终 v4 将协议版本绑定到 TLS ALPN，旧版会在开流前被拒绝。原始记录在本机 `artifacts/desktop-audio-20261122/`。

随后在 VIEW2／UI2 上用 v4 配对重验。控制记录包含 `Welcome.version=4`、`InputDesktopReady.revision=2` 和一次 `AppAudioStarted`。客户端记录了 51 条窗口变化，四秒进程回读的 191,520 帧中，190,080 帧含 1 kHz 授权标记，1.7 kHz 邻居标记为零。控制记录和音频计数分别见同目录的 `cross-vm-v4-client.jsonl` 和 `cross-vm-v4-marker.log`。

传输格式为 48 kHz 双声道 s16le，每包最多 20 ms，保留原生 QPC、设备位置及间断标记。音频使用 `ARA1` 独立单向流，由同一个媒体接收入口分发音频和视频。下行包从采集回调起只有 120 ms 发送期限，撤权同时中止已排队和仍在发送的旧代次数据。

`StartAppAudio` 要求本机显式 `--allow-app-audio` 和当前 attachment，客户端不指定 PID。实际源为该独立根窗口进程及 Windows 定义的子进程树，并非所有同 `app_id` 的无亲缘进程。Host 核验根进程与自己的登录会话及 AuthenticationId，并保留原生进程／窗口身份；公开 API 不提供逐后代 token 过滤，不能把根检查描述为整树同登录证明。停止后等 WASAPI 对象释放和原采集线程退出才发布 `AppAudioStopped`。

`RequestMicrophone` 仅向本机通过 `--virtual-microphone-endpoint <ID>` 配置的精确 render endpoint 输出；没有配置即 `Unavailable`，端点 ID 不是网络参数，也不自动选择默认扬声器。该端点由操作者明确选择为虚拟麦克风入口，MMDevice 的 render 类型本身不证明设备是虚拟设备。成功打开后才发布 `MicrophoneStarted`；客户端随后按 attachment／generation 发送 PCM。唯一 selected APP、原生前台及 Default 输入桌面必须仍匹配，旧代次、重放、失焦、切换和撤权不续传。`StopMicrophone` 与自动撤权立即停收并清队列，原 renderer 线程退出后才发布 `MicrophoneStopped`。本轮已通过源包分片、时钟、路由拒绝及真实线程退出门槛测试，另通过自身测试进程的真实 WASAPI 打开／取消；下行播放另有上文的双 VM 进程隔离实测。上行路径仍待在已配置的虚拟麦克风上回读声音。

可借鉴 [预研麦克风](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/microphone.md)、[QUIC 验证](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/quic-demo.md) 以及 `research/src/audio_capture.rs`、`audio_codec.rs`、`microphone.rs`。已有进程树隔离、确定音频信号、Opus／QUIC 数据和虚拟设备入口证据；部分数据测试没有实际扬声器播放，不能据此宣布真实通话、AEC、长期同步或设备热切换全部通过。正式 crate 的取消／进程生命周期测试也不是完整音频通道验收。

客户端可按当前固定 PCM 契约接入设备选择、授权 UI 和有界播放队列；真人麦克风仍须客户端明确授权，且等服务端精确路由已打开后才发送。编解码协商和虚拟麦克风端到端验收不属于目前已验证的范围。

## 剪贴板与文件

Host 通过本机 `--allow-clipboard-exchange` 授权显式 Push／Pull。每次交换绑定当前选中的 attachment 和操作 ID，使用文本或普通文件清单、逐项 SHA-256 及独立流 FIN。取消后关闭该流。APP 的输入法事务继续走原生 `InputCommand::Text`。双机产品验收记录在本机 `artifacts/desktop-mode-20261122/clipboard-carbon-proof.json`。实现见 [windows-exchange](../apps/windows-exchange/src/lib.rs) 和 [exchange.rs](../crates/anyremote-session/src/exchange.rs)。

正式验收需确认：显式发送／接收意图与会话范围、支持的格式、传输 ID 与取消、文件数／大小／队列边界、内容完整性、临时文件所有权及清理。接收方不能信任来源路径；应限制接收名称、拒绝路径穿越／设备名／ADS／重名，以独立临时目录完成校验后发布，避免覆盖已有文件。完成确认与“已经粘贴到 APP”是不同结果。目录、虚拟文件、图片／富文本和原生 OLE drop target 各需单独契约，不能静默降级成普通文件或文本。

可借鉴 [QUIC 交换记录](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/quic-demo.md) 及 `research/src/clipboard_exchange.rs`、`data_transfer.rs`、`exchange_stream.rs`。旧实验是显式触发的文本／普通文件交换，不自动监视剪贴板；有内容校验、半块断线、取消后同流复用和临时目录清理证据。原生剪贴板对照使用隔离窗口站及 VM，没有读取用户主机剪贴板。旧实验中“拖入客户端”是文件传输入口，不证明向任意远端 APP 完成了原生拖放。

客户端可先实现格式选择、传输列表、取消和错误展示；不要提前安装全局剪贴板监听，或把已授权一个 APP 解释为获准读取整个登录会话的剪贴板。

## WebAuthn／Passkey

[公共库](../crates/anyremote-windows-webauthn/README.md) 已提供 `CreateRequest`／`GetRequest`、`prepare`、一次性 `Operation::execute(owner_hwnd)` 和取消句柄。它保留原始 `clientDataJSON`，调用 Windows 的认证器选择界面，返回原始认证数据；私钥留在认证器中。这是可信原生调用 API，不是浏览器的 RP／origin 安全边界。

正式转发必须补齐请求来源认证、RP／origin／嵌入策略、与本次会话和操作 ID 的绑定、明确的用户授权以及 RP 侧结果验证。不能重写已参与签名的 clientData，也不能静默丢弃不支持的扩展或认证要求。操作在独立 worker 上运行，owner HWND 保持存活；取消可能输给完成，取消返回不保证认证 UI 已关闭，创建也可能已经持久化凭据。未知结果不得在重连后重试。

正式 provider 在 `CreateVirtualChannel` 收到精确的动态 `WebAuthN_Channel` 时，可以记录固定事件 `Connection.WebAuthNChannel.RequestObserved.MetadataV1` 和已有会话状态，随后返回 `E_NOTIMPL`。该记录能证明系统提出了打开通道的请求。浏览器、RP 和用户同意需要各自的证据。验收时需由协调器在专用 VM 中加载对应 provider DLL，查看该次运行的 `logs/provider-events-<PID>.jsonl`。独立启动 Host 不会加载这个 provider，日志缺项也无法证明系统从未请求。内部政策包已提供有界请求解析、授权匹配和拒绝回复。正式通道和认证转发仍待实现。[provider 观测逻辑](../apps/windows-session-provider/src/channel_observation.rs) · [内部政策包](../apps/windows-passkey/README.md) · [MS-RDPEWA 传输规范](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/208970f6-5bea-4124-8ec0-38f0c317d9b1)

可借鉴 [预研 Passkey 报告](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/passkey.md)、`research/src/system_passkey.rs`、`rdpewa.rs`、`passkey_stream.rs` 和 `research/crates/virtual-channel/`。旧实验包含用户完成的 Windows Hello、签名客户端经系统选择器调用 1Password、远端无扩展 Edge 创建／使用及签名验证；签名信任影响了该机器的提供器可见性。它不证明当前正式 crate／客户端已完成转发，不授权复用临时证书或旧凭据。仅浏览器扩展中的密码管理器、直接 USB/HID CTAP、SSH FIDO、智能卡和 Windows 登录不属于该系统 API 路径。

客户端可先完成明确的认证请求／取消／结果 UI 和本机原生适配；产品签名、请求信任与远程路由仍须落实，不能以“系统选择器存在”推导特定密码管理器可用。

## 安全桌面

正式 [输入库](../crates/anyremote-windows-control/src/desktop.rs) 只准入 `WinSta0\Default`，并检查当前活动输入桌面；[High 助手](../apps/windows-input-broker/src/peer.rs) 同样拒绝其他桌面或无法读取的安全桌面。用户完成本机 UAC 以启动 High 助手，并不授予网络客户端安全桌面的画面或输入。当前没有 SYSTEM 安全桌面 agent，也没有在 UAC、凭据提示、锁屏或 SAS 上工作的线上契约。

Host 订阅桌面切换事件，使用只读查询区分 Default、Winlogon、其他桌面、未知与会话撤权。无法读取时报告 Unknown。每次切换都推进 revision，即使读取时已回到 Default 也会退休旧 attachment。客户端收到同一 revision 的 DefaultActive 和 InputDesktopReady，再核对原连接、登录授权、源窗口及所有旧映射的退休。重新请求映射后需实际呈现新帧，再建立新的键鼠 epoch。屏幕提示属于 UAC 还是锁屏，单凭桌面名称无法判断。

可借鉴 [同会话 APP／桌面预研](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/full-session-view.md)、[UAC 记录](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/uac-control.md)、`research/examples/desktop_capture_probe.rs` 和 `research/scripts/Test-LabActiveSessionUac.ps1`。旧实测由目标会话的 SYSTEM 助手捕获真实 UAC 并取消固定只读目标，随后同一 APP 捕获对象恢复新帧；没有证明连续安全桌面网络视频、客户端自动切换、凭据输入型 UAC、锁屏登录或 SAS。旧脚本带有会话及提权前提，不能直接重放到用户桌面。

以上历史源码只按模块参考，不作为正式仓库的跨路径构建依赖；旧产物和凭据不进入产品发布。每个新增通道落地时，应分别记录公共库能力、host／客户端接线和原生验收，保留取消、权限撤销与断连的失败证据。
