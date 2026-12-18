# Windows 客户端附加通道边界

本文记录内部协议 v4 的 Windows 附加通道和双机验收范围。部署、视图生命周期与输入恢复流程见 [Windows 客户端接入契约](windows-client-integration.md)。

控制和输入使用两个已鉴权的双向流。视频与音频共用服务端单向流接收器，按帧头分发。剪贴板与文件使用独立的双向交换流。`Welcome` 中的 `app_audio`、`microphone` 与 `clipboard_exchange` 标识本机配置，实际操作仍需等对应请求的授权及就绪结果。线上类型见 [protocol.rs](../crates/anyremote-session/src/protocol.rs)、[audio.rs](../crates/anyremote-session/src/audio.rs) 和 [exchange.rs](../crates/anyremote-session/src/exchange.rs)。

| 能力 | 正式代码已提供 | 尚未接入 |
| --- | --- | --- |
| APP 音频／麦克风 | 授权 APP 进程树采集、Opus／PCM 下行和 WASAPI 播放已通过双 VM 信号隔离验证。客户端通信输入经用户显式授权，可传入指定虚拟麦克风。关麦、分离、断线均通过双机回读 | 长期音画同步与真实设备通话质量 |
| 剪贴板／文件 | 选中的 attachment 可以显式 Push／Pull 文本、无损透明图像（`"PNG"` + `CF_DIBV5`／`CF_DIB`）及普通文件／嵌套文件夹，逐文件核对 SHA-256，并支持资源管理器映射窗口拖放直投 | 任意非资源管理器应用的 OLE 虚拟流拖放、富文本 |
| WebAuthn／Passkey | 会话提供器经准入与 Session／SID 校验桥接 `WebAuthN_Channel` 命名管道，Host 通过 `ARPK` QUIC 双向流转发至客户端，经 PSL 域名校验与带远端证书指纹的显式同意弹窗调用本机 Windows WebAuthn，支持跨并发通道 GUID 取消与 `credProtect` | 仅浏览器扩展内的密码管理器、直接 USB/HID CTAP、SSH FIDO、智能卡 |
| 输入桌面 | 只读检测当前登录的桌面变化，退休原视图、音频和输入，清理完成后发出对应 revision 的 Ready | UAC 安全桌面的视频、凭据界面及输入 |

## 音频

[公共库说明](../crates/anyremote-windows-audio/README.md) 和 [实现](../crates/anyremote-windows-audio/src/lib.rs) 是可复用基础：`Source` 选择进程树、默认通信麦克风或指定采集端点；`Capture` 固定在线程上持有 MTA，`run` 等待原生数据／取消／进程退出／设备变化，包保留设备位置、QPC、时间戳有效性和不连续标记。PCM 为 48 kHz、双声道 i16。`run` 返回后仍需释放采集对象，不能把停止读取当作设备已停。

本轮私有接入已实现 APP／连接绑定、麦克风显式启停及世代、有界队列、过期处理和原线程退出确认。系统通信处理保留 Windows 和设备提供的语音效果，实际 AEC 及通话质量需要按设备验证。设备变化后，用户需要重新开启麦克风。

2026-11-22，VIEW2 上两个独立进程同时播放 1 kHz 和 1.7 kHz 的标记音，仅授权 1 kHz 窗口。UI2 通过认证 QUIC 接收 PCM，经 WASAPI 播放并独立回读客户端进程声音。Host 未配置虚拟麦克风时，开启请求返回不可用，APP 声音仍可播放。

早期测试中，窗口变化会提前结束音频，`cross-vm-04` 验证了 Host 的修正。使用配套 v4 重跑时，控制记录包含 `Welcome.version=4`、`InputDesktopReady.revision=2` 和一次 `AppAudioStarted`。连续移动授权窗口 50 次，客户端收到 51 条窗口变化，保持同一音频代次。四秒回读的 191,520 帧中，190,080 帧含授权标记，邻居标记为零。结束时客户端已向 WASAPI 写入 538,620 帧。原始记录在 `artifacts/desktop-audio-20261122/cross-vm-v4-client.jsonl` 和同目录的 `cross-vm-v4-marker.log`。

开发期间的 `cross-vm-03` 混用了不同版本，客户端收到陌生的 InputDesktopReady 后断开。v4 将版本绑定到 TLS ALPN，旧版会在开流前被拒绝。

v4 的 APP 下行在 `Welcome.app_audio_opus10` 中公布 Opus 能力。客户端在 `StartAppAudio` 请求该格式，Host 在 `AppAudioStarted` 确认相同格式后客户端才开始播放。未公布或未请求 Opus 时使用原有 PCM 格式。Opus 使用 48 kHz 双声道、10 ms、128 kbit/s 定码率，每个 `ARO1` 单向流携带 160 字节编码数据。相同时间的双声道 PCM 为 1,920 字节；两者都另有元数据和 QUIC 开销。麦克风上行仍使用 `ARA1`、48 kHz 双声道 s16le，每包最多 20 ms。单独分发 Windows Host 或调试客户端时，应随二进制附带 [libopus 及其 Rust 绑定的许可证](../apps/windows-audio-render/THIRD-PARTY.txt)。桌面安装包将其放在 `licenses/opus.txt`。

两种格式都保留原生 QPC、设备位置及间断标记。发送方按采集顺序开流、写入并结束载荷，再独立等待确认。音频最多 12 包在途，视频另有 4 个名额。麦克风包的发送期限为采集后 100 ms，下行包为 120 ms。Opus 分片的有效期从第一批采样到达开始计算，撤权会取消排队和在途的对应代次，丢包后解码器重置并继续最新声音。

2026-11-23，在 VIEW2 的两个独立进程同时播放 1 kHz 与 1.7 kHz 合成音，只授权前者。UI2 用独立 WASAPI 进程回环观测四秒，新旧配对均保持 v4。表中计数为检测到对应频率的采样帧数。

| Host 与客户端 | 协商结果 | 总帧数 | 授权 1 kHz | 未授权 1.7 kHz |
| --- | --- | ---: | ---: | ---: |
| 新 Host ＋新客户端 | Opus，10 ms | 191,520 | 189,600 | 0 |
| 新 Host ＋旧客户端 | PCM | 191,520 | 190,080 | 0 |
| 旧 Host ＋新客户端 | PCM | 190,560 | 185,760 | 0 |

新版由 `2ff7570` 加静态运行库修正 `6604c9c` 冻结，在未安装 VC Redistributable 的 UI2 上启动并播放。旧 Host 和旧客户端的 SHA-256 分别以 `347f6b26cb2d` 和 `5a1d7a51f376` 开头。完整哈希、协商记录、WASAPI 已写入帧数和进程回环结果保存在 `artifacts/desktop-opus-20261122/{new-to-new,new-to-old,old-to-new}`。这里验证了正式客户端 SDK 和独立进程声音隔离，未测量跨公网延迟或长期音画同步。

`StartAppAudio` 要求本机显式 `--allow-app-audio` 和当前 attachment，客户端不指定 PID。实际源为该独立根窗口进程及 Windows 定义的子进程树，并非所有同 `app_id` 的无亲缘进程。Host 核验根进程与自己的登录会话及 AuthenticationId，并保留原生进程／窗口身份；公开 API 不提供逐后代 token 过滤，不能把根检查描述为整树同登录证明。停止后等 WASAPI 对象释放和原采集线程退出才发布 `AppAudioStopped`。

若窗口目录正在更新，Host 为每个连接保留一个原始启动请求，最多等 2 秒。目录稳定后，Host 再次核对同一个授权窗口、会话及桌面，才开始采集。等待期间若选中的目标被切走、窗口关闭或授权被撤销，原请求就结束。客户端依据原请求的 `AppAudioStarted` 或 `Error` 处理结果；回到之前的窗口时须使用新的请求。已启动的旧采集仍须正常停止并收到 `AppAudioStopped`，新目标才能启动。

同一份 Carbon（SHA-256 前缀 `D5D75B40`）在旧 Host（`AC141767`）上从 A 切到 B 再切回 A，最后一次设备回读的 143,040 帧均无 A 的 1 kHz 标记。换用 Host `04d5d46`（`9C33BEA8`）后，切回 A 的 143,520 帧中有 141,600 帧检测到 A 的声音。另在约 0.57 秒内连续选择 B、A、B，三次均被接受，最终回读有 141,600 帧为 B 的 1.7 kHz 标记。六段回读中，相邻进程的标记帧数均为零。两台 VM 的逐段选择、进程身份和 WASAPI 回执见 `artifacts/desktop-audio-switch-20261123/d5d75b4-9c33bea-verified/summary.json`。

`RequestMicrophone` 仅向本机通过 `--virtual-microphone-endpoint <ID>` 配置的精确 render endpoint 输出；没有配置即 `Unavailable`，端点 ID 不是网络参数，也不自动选择默认扬声器。该端点由操作者明确选择为虚拟麦克风入口，MMDevice 的 render 类型本身不证明设备是虚拟设备。成功打开后才发布 `MicrophoneStarted`；客户端随后按 attachment／generation 发送 PCM。唯一 selected APP、原生前台及 Default 输入桌面必须仍匹配，旧代次、重放、失焦、切换和撤权不续传。`StopMicrophone` 与自动撤权立即停收并清队列，原 renderer 线程退出后才发布 `MicrophoneStopped`。源包分片、时钟、路由拒绝及原生线程退出均有独立测试。

可借鉴 [预研麦克风](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/microphone.md)、[QUIC 验证](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/quic-demo.md) 以及 `research/src/audio_capture.rs`、`audio_codec.rs`、`microphone.rs`。已有进程树隔离、确定音频信号、Opus／QUIC 数据和虚拟设备入口证据；部分数据测试没有实际扬声器播放，不能据此宣布真实通话、AEC、长期同步或设备热切换全部通过。正式 crate 的取消／进程生命周期测试也不是完整音频通道验收。

在两台安装 VB-Audio Virtual Cable 3.3.1.7 的专用测试 VM 中，UI2 将 1 kHz 合成音送入虚拟线，核对 Windows 默认通信输入后，经正式 v4 客户端和 Host 转发到 VIEW2 明确选择的虚拟端点。VIEW2 的独立进程从配对录音端点读取 PCM。三组开启期均收到标记音。显式关麦、从窗口分离、断线后，各读三秒，分别为 144,480、144,096 和 143,520 帧，标记均为零。同时 UI2 仍读到 136,320、132,480 和 131,040 个标记帧。原始控制事件、采样帧和对照分别在 `artifacts/desktop-audio-20261122/mic-stop`、`mic-detach` 和 `mic-disconnect`。此测试使用虚拟设备和合成信号，真人麦克风效果和通话质量需要单独验收。

早期发送方会并发开流，Host 收到 1,725 包时有 303 包的序号落后，被作为旧包丢弃。按采集顺序开流后，晚旧包丢弃数归零。随后用独立 QUIC 夹具逐包增加 60 ms 回程延迟，实测平滑 RTT 为 61 ms。以每 10 ms 一包连续生成 480 包，4 包在途时接收端收到 352 包，8 包在途时收到并确认全部 480 包。固定延迟升到 82 ms 后，8 与 12 包在途的接收端都收到 480 包，在原有 100 ms 期限内收到确认的分别为 11 与 473 包。ACK 超时可以发生在接收端已消费 PCM 之后。

同一测试还在双 VM 的真实设备上复验。两侧同时记录标记音，剔除前两秒，只统计接下来的连续四秒。未加延迟的正式客户端和 Host 两端均测得 192,000 个标记帧。在跨机中继回程固定增加 60 ms 的情况下，诊断构建实测 RTT 中位数约 79 ms。4、8 和 12 个在途包的 VIEW2 回读分别为 89,280、174,240 和 192,000 个标记帧，每轮总计 192,000 帧。12 包方案的 UI2 输入同样是 192,000 个标记帧。两侧稳态窗口均未出现设备时钟跳跃或 WASAPI 数据间断。该轮 Host 连续收到 1,725 包，缺号及倒序均为零，客户端采集队列没有溢出。12 包上限与最长 120 ms 发送期限相匹配。

原始对照在本机 `artifacts/desktop-audio-20261122/` 的 `quality-{diagnostic,ordered-formal,credit-four,credit-eight,credit-twelve}`、`credit-loopback.log` 和 `credit-loopback-82.log`。双机延迟实验使用带聚合计数的诊断构建，另有 8 个在途包的正式客户端对照 `quality-credit-eight-release`。设备采样只保存计数与能量，没有保存音频内容。

## 剪贴板与文件

Host 通过本机 `--allow-clipboard-exchange` 授权显式 Push／Pull。每次交换绑定当前选中的 attachment 和操作 ID，使用文本或普通文件清单、逐项 SHA-256 及独立流 FIN。取消后关闭该流。APP 的输入法事务继续走原生 `InputCommand::Text`。双机产品验收记录在本机 `artifacts/desktop-mode-20261122/clipboard-carbon-proof.json`。实现见 [windows-exchange](../apps/windows-exchange/src/lib.rs) 和 [exchange.rs](../crates/anyremote-session/src/exchange.rs)。

正式验收需确认：显式发送／接收意图与会话范围、支持的格式、传输 ID 与取消、文件数／大小／队列边界、内容完整性、临时文件所有权及清理。接收方不能信任来源路径；应限制接收名称、拒绝路径穿越／设备名／ADS／重名，以独立临时目录完成校验后发布，避免覆盖已有文件。完成确认与“已经粘贴到 APP”是不同结果。目录、虚拟文件、图片／富文本和原生 OLE drop target 各需单独契约，不能静默降级成普通文件或文本。

可借鉴 [QUIC 交换记录](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/quic-demo.md) 及 `research/src/clipboard_exchange.rs`、`data_transfer.rs`、`exchange_stream.rs`。旧实验是显式触发的文本／普通文件交换，不自动监视剪贴板；有内容校验、半块断线、取消后同流复用和临时目录清理证据。原生剪贴板对照使用隔离窗口站及 VM，没有读取用户主机剪贴板。旧实验中“拖入客户端”是文件传输入口，不证明向任意远端 APP 完成了原生拖放。

Carbon 的操作面板和原生映射共用同一传输名额。在 UI2 的 Windows 资源管理器中，将普通文件拖到当前选中的映射后，客户端显示需确认的目标窗口和文件。在对话框点“发送”，VIEW2 从实际 CF_HDROP 读到一份文件，SHA-256 与 UI2 原件一致。再次拖入另一份文件并点“取消”，VIEW2 的剪贴板序号和上一文件的摘要均保持原值。两份原件均仍在 UI2。用例通过时客户端构建为 `a9f9dee`，证据为 `artifacts/desktop-mode-20261122/drag-transfer-proof.json`。文件在剪贴板中供用户粘贴。

## WebAuthn／Passkey

[公共库](../crates/anyremote-windows-webauthn/README.md) 已提供 `CreateRequest`／`GetRequest`、`prepare`、一次性 `Operation::execute(owner_hwnd)` 和取消句柄。它保留原始 `clientDataJSON`，调用 Windows 的认证器选择界面，返回原始认证数据；私钥留在认证器中。这是可信原生调用 API，不是浏览器的 RP／origin 安全边界。

正式转发必须补齐请求来源认证、RP／origin／嵌入策略、与本次会话和操作 ID 的绑定、明确的用户授权以及 RP 侧结果验证。不能重写已参与签名的 clientData，也不能静默丢弃不支持的扩展或认证要求。操作在独立 worker 上运行，owner HWND 保持存活；取消可能输给完成，取消返回不保证认证 UI 已关闭，创建也可能已经持久化凭据。未知结果不得在重连后重试。

正式 provider 在 `CreateVirtualChannel` 收到精确的动态 `WebAuthN_Channel` 时，可以记录固定事件 `Connection.WebAuthNChannel.RequestObserved.MetadataV1` 和已有会话状态，随后返回 `E_NOTIMPL`。该记录能证明系统提出了打开通道的请求。浏览器、RP 和用户同意需要各自的证据。验收时需由协调器在专用 VM 中加载对应 provider DLL，查看该次运行的 `logs/provider-events-<PID>.jsonl`。独立启动 Host 不会加载这个 provider，日志缺项也无法证明系统从未请求。内部政策包已提供有界请求解析、授权匹配和拒绝回复。正式通道和认证转发仍待实现。[provider 观测逻辑](../apps/windows-session-provider/src/channel_observation.rs) · [内部政策包](../apps/windows-passkey/README.md) · [MS-RDPEWA 传输规范](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/208970f6-5bea-4124-8ec0-38f0c317d9b1)

可借鉴 [预研 Passkey 报告](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/passkey.md)、`research/src/system_passkey.rs`、`rdpewa.rs`、`passkey_stream.rs` 和 `research/crates/virtual-channel/`。旧实验包含用户完成的 Windows Hello、签名客户端经系统选择器调用 1Password、远端无扩展 Edge 创建／使用及签名验证；签名信任影响了该机器的提供器可见性。它不证明当前正式 crate／客户端已完成转发，不授权复用临时证书或旧凭据。仅浏览器扩展中的密码管理器、直接 USB/HID CTAP、SSH FIDO、智能卡和 Windows 登录不属于该系统 API 路径。

2026-11-23，在 ID4 的正式协调会话中，普通用户进行一次平台认证器可用性查询，Windows 返回 `S_OK`，可用性为 false。已加载的 provider 在同一次会话收到一个新的 `WebAuthN_Channel` 回调。回调时登录与会话标识匹配，协调器仍在运行。四个原 APP 均保留。此回调只给出通道名和会话状态，无法据此识别调用应用、认证网站或用户意图。该版本返回 `E_NOTIMPL`，本次查询未启动认证器。逐项核对的本机记录见 `artifacts/window-state-20261123/id4-mode-actor-01/evidence-audit.json`。

## 安全桌面

正式 [输入库](../crates/anyremote-windows-control/src/desktop.rs) 只准入 `WinSta0\Default`，并检查当前活动输入桌面；[High 助手](../apps/windows-input-broker/src/peer.rs) 同样拒绝其他桌面或无法读取的安全桌面。用户完成本机 UAC 以启动 High 助手，并不授予网络客户端安全桌面的画面或输入。当前没有 SYSTEM 安全桌面 agent，也没有在 UAC、凭据提示、锁屏或 SAS 上工作的线上契约。

Host 订阅桌面切换事件，使用只读查询区分 Default、Winlogon、其他桌面、未知与会话撤权。无法读取时报告 Unknown。每次切换都推进 revision，即使读取时已回到 Default 也会退休旧 attachment。客户端收到同一 revision 的 DefaultActive 和 InputDesktopReady，再核对原连接、登录授权、源窗口及所有旧映射的退休。重新请求映射后需实际呈现新帧，再建立新的键鼠 epoch。屏幕提示属于 UAC 还是锁屏，单凭桌面名称无法判断。

可借鉴 [同会话 APP／桌面预研](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/full-session-view.md)、[UAC 记录](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/uac-control.md)、`research/examples/desktop_capture_probe.rs` 和 `research/scripts/Test-LabActiveSessionUac.ps1`。旧实测由目标会话的 SYSTEM 助手捕获真实 UAC 并取消固定只读目标，随后同一 APP 捕获对象恢复新帧；没有证明连续安全桌面网络视频、客户端自动切换、凭据输入型 UAC、锁屏登录或 SAS。旧脚本带有会话及提权前提，不能直接重放到用户桌面。

以上历史源码只按模块参考，不作为正式仓库的跨路径构建依赖；旧产物和凭据不进入产品发布。每个新增通道落地时，应分别记录公共库能力、host／客户端接线和原生验收，保留取消、权限撤销与断连的失败证据。
