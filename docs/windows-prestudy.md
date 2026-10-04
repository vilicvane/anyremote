# Windows APP 远程交互：第一轮实测

更新：2026-10-02。项目约束是 Windows 主机和客户端、Rust 验证、单 APP 及相关窗口、无显示器/锁屏可用、解锁后继续操作同一实例的原生窗口，尽可能支持 UAC secure desktop。

RDP 兼容性验收以最终产品保留用户使用 RDP 的能力为目标，可采用明确的交接或交替使用方式，不要求两种连接同时控制会话。后续需验证两种连接的切换、断开和恢复，以及原 APP 实例与状态的连续性；当前 listener 实验尚未覆盖这些行为。

## 当前判断

**本机已验证 WGC 在锁屏和 UAC 提示期间持续取得测试 APP 的新画面，解锁后仍是可直接操作的同一原生实例。** 普通桌面还通过了遮挡、调整大小和真实键盘输入；最小化、隐藏停止交付新帧，恢复后原捕捉 session 继续出帧。

随后已用临时 SYSTEM 助手验证真实 UAC 像素捕获、鼠标展开详情、Escape 取消，以及自动批准固定诊断程序后实际以高完整性运行。锁屏输入已完成完整补测：三组普通 SendInput 的返回值为 2、0、0，均未抵达原 APP；锁屏前后四组均成功。因此在本机，仅靠普通用户进程的全局输入路径不满足要求，下一项重点应是会话交互方式。无显示器、凭据输入型 UAC、其他类型 APP 以及网络传输也尚未验证；本轮结果不能推及所有 Windows 主机或所有应用。

用户进一步明确希望尽量避免 RDP，优先普通 Windows 10/11。**v11 已在 Windows 11 Pro build 26300 验证自定义 provider + remote IDD 接管原会话，传输原 APP 画面和输入，断开后接回 console。** 从真实锁屏状态发起也通过，原 Session/PID/HWND 保持不变。使用 Windows 的会话基础设施，没有使用 RDP 传输或修改系统二进制。下面的 v10 记录保留为历史，最新证据见 [v11 会话接管](#v11-远程会话接管与最小客户端2026-10-02)。另一路普通虚拟屏已验证同一 APP 的原生高 DPI 重绘与位置恢复。[DPI 与恢复](window-placement-dpi.md#v10-自动缩放与恢复事务2026-10-02)

客机 UAC 取消和固定目标批准也已通过；实验期间没有人手或 Hyper-V 输入代为完成提示。2026-10-01 首批实验已收尾：客机策略、服务配置及临时注册清理已核验，VM 于 **10:19:12 UTC** 确认状态为 Saved，控制器于 **10:19:35 UTC** 退出。之后已恢复 VM，用于后续会话与客户端实验。[首批最终状态](../artifacts/lab-validation-20261001-01/status.json)

“采集一个 HWND”也不足以代表一个 APP：独立弹窗需要单独 surface，显式传送父子/owner 关系、位置、尺寸和生命周期。`IncludeSecondaryWindows` 在本机生效，但会裁掉主窗口边界之外的弹窗部分，无法单独承担完整 APP 界面传输。

## 单 APP 音频首轮验证（2026-10-04）

音频先按“远端 APP 播放、客户端收听”处理。进程树采集、无声卡 VM 的虚拟播放设备和 Edge Web Audio 已实测；现已接入 GUI 测试客户端，完成实时声音和静音的端到端验证。**精确音画同步、长期时钟漂移和自动设备恢复尚未完成**，不能把能播放等同于这些能力已通过。

### 捕获边界

首选 `ActivateAudioInterfaceAsync` 的 `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`，明确指定目标 PID 并包含其子进程。它采集该进程树提交的声音，不依赖选定物理输出设备，也不需要捕获整个桌面的混音。OBS 的 Application Audio Capture 使用相同的官方激活方式。[微软样例](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/) · [OBS 实现](https://github.com/obsproject/obs-studio/blob/master/plugins/win-wasapi/win-wasapi.cpp)

这里的隔离单位是**进程树**，不是 HWND。多个 Edge 窗口/标签页共用浏览器及音频服务进程时，不能承诺只传一个窗口的声音。产品需要公开这个范围；要求严格独立声音时，可以为远程应用建立独立进程实例/浏览器 profile，或探索应用自身提供的音频分流。不能为了补采而静默退回全系统混音。通过启动器拉起 APP 时，也应解析实际承载窗口的进程，不能直接把启动器 PID 当作音频目标。

微软声明接口最低为 build 20348；普通 Windows 10 22H2 属于 19045 分支，因此“文档写 Windows 10”不能作为普通 Windows 10 兼容证据。Windows 11 可优先走该接口；Windows 10 需要另外验证专用虚拟设备、APP 输出路由或专用会话混音，且明确隔离范围。[API 要求](https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ne-audioclientactivationparams-audioclient_activation_type) · [Windows 10 build 信息](https://learn.microsoft.com/en-us/windows/release-health/release-information)

### 实现与实测

`src/audio_capture.rs` 和 `examples/audio_probe.rs` 使用 MTA 异步激活、WASAPI event callback、48 kHz / 双声道 / PCM16，记录每包帧数、flags 和 QPC 时间。固定格式是实验约定，后续需要协商。每次就绪事件排空可用包；先复制并释放系统 buffer，再交给实验文件输出。绑定目标进程句柄，退出时排空已到包并停止，不追随复用 PID。激活、实验和测试设备等待只有失败/结束期限，没有周期轮询或固定 sleep。播放探针使用共享模式，不改设备或用户音量。

通过 `scripts/Test-ProcessAudio.ps1`，两个进程同时播放 440 Hz 与 880 Hz，只采集指定目标，并分析频率分量。测试使用命名事件等两端音频设备都就绪后，再在 capture 已启动时放行。`-ChildProcess` 的目标父进程自身不播放，只有其子进程发声。脚本会关闭自己创建的测试进程。

证据根目录：`artifacts/audio-20261004/`。

| 场景 | 结果 |
| --- | --- |
| 主机直接进程、子进程 | `isolation-02/result.json`、`child-01/result.json` 均通过；目标约 640/574 PCM 幅度，880 Hz 分量约低 68 dB。这是本轮测试信号的频谱结果，不是普遍串音指标 |
| 无声卡 VM | 音频服务运行、播放端点为零。采集成功启动，但测试音播放返回 `0x80070490`，见 `vm-no-endpoint-02.json`。采到的 PCM 峰值仅 1，不能当作有声音；本轮未把转换后的 PCM 要求为每个采样严格等于零 |
| 增加虚拟端点 | 使用官方 VB-CABLE Pack45 实验包，SHA-256 `B950E39F01AF1D04EA623C8F6D8EB9B6EA5C477C637295FABF20631C85116BFB`。安装程序签名有效，驱动 catalog 为 Microsoft Windows Hardware Compatibility Publisher；VM 内安装后端点立即出现，无需为本轮实验重启。见 `vm-endpoint-install.json` |
| VM 自建 remote IDD 会话 | Session 2 中的原生直接进程和子进程检查通过；880 Hz 分量约低 70 dB，见 `vm-with-endpoint-03.json`。音频经过虚拟播放设备与进程采集 API，没有使用 RDP 音频通道 |
| 真实 Edge | `vm-edge-02.json` 选定浏览器 PID 7732；Web Audio 产生的 440 Hz 信号被采到，峰值 657。完整 PCM 的 440 Hz 分量约 163、880 Hz 约 0.035，见 `edge-spectrum.json`；采样文件为 `edge-capture.wav`。文件通过 VM 管理通道取回，不是实时音频传输 |
| 同一 Edge 进程打开两路 APP 页面 | `vm-final.json` 中 PID 9844 同时打开 440/880 Hz 页面，采集结果包含两种频率，分量均约 164，见 `edge-two-spectrum.json`。证实进程树采集不能按页面窗口排除另一段声音；可通过 `scripts/Test-LabBrowserAudio.ps1 -TwoWindows` 复验 |

最终版本另跑子进程隔离与 Edge 两路声音验证通过，工作区 208 项测试执行及全部目标 Clippy 检查通过。实验结束移除 VM 的 `ROOT\MEDIA\0000` 和本次新增的 `oem3.inf`，PnP 返回成功、INF 已不存在；再次从普通用户 Session 2 枚举，播放端点恢复为空，没有测试进程残留。见 `vm-driver-cleanup.json`、`vm-restored-endpoints.json`。没有更改主机音频设备、默认输出或音量，也没有重启 VM；浏览器测试只关闭自己新建的专用实例。

测试通常得到每包 480 帧，也就是 10 ms 音频；这是本轮音频引擎交付粒度，不是程序用定时器主动等待。`device_position` 在本轮 process loopback 中一直为零，不能据此建立时间线。正式协议应维护自己的采样序号，并保留 QPC 与时间戳有效性标记。[捕获 buffer 的时间戳与 flags](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)

保留失败记录：初版 Rust 激活参数中的 `PROPVARIANT` 自动释放了借用的 blob，导致堆错误；已改为显式借用生命周期，随回调保留底层参数。VM 第一轮子进程实验有部分声音但启动过慢，超出实验窗口；加入 renderer-ready 事件后通过。等待双方的脚本又遇到 STA 不支持 `WaitAll`，已改为在同一失败期限内等待各个手动复位事件。首次以启动器为目标的 Edge 实验只有静音，改为实际浏览器 PID 后成功；尚未断言该负例的所有进程归属原因。

### 传输、播放与后续验收

`src/audio_stream.rs`、`src/audio_wire.rs` 已实现 PCM 实时基线，48 kHz / 双声道 / PCM16 带宽为 1.536 Mbit/s，不含协议头。音频使用独立 socket 与采集、网络写入、接收、播放线程，复用已经登记的 Hyper-V service，不等待视频编码或绘制。视觉 hello 携带每次新建的 GUID，服务端确认已接入后客户端才创建第二条连接；双方再次校验 token 和 GUID，并把音频生命周期绑定到该视觉连接。旧音频连接不能接到另一个视觉连接上。缺少配对、认证不匹配、异常格式均有明确错误；只读诊断客户端可以不请求音频。

每包携带累计采样位置、QPC、WASAPI flags，格式与进程/HWND 在流开始声明。连接本身构成新的流代际；乱序、过大或截断数据被拒绝。发送和播放队列各以 100 ms 为硬上限，超限丢弃最旧完整包；这不是预缓冲等待，收到可播放数据就提交设备。传输停滞期限为 500 ms。原生 stop event、socket shutdown、目标进程退出和 WASAPI 就绪事件负责唤醒，没有周期轮询或固定播放计时器。音频通道单独关闭也会停止源采集，视觉断开则关闭并 join 全部音频线程。

客户端 `Mute / Unmute` 只改变本地播放。静音切换清空软件队列，并通过事件停止、重置设备 buffer；静音期间继续接收但丢弃采样，取消静音只播放新到的数据。音频失败显示状态，图像和输入仍可继续。当前使用连接时的默认播放设备；设备失效会停止音频并报告，重新打开客户端可重新选设备，尚未自动重建。

`artifacts/audio-20261004/client-e2e-03/results.json`：脚本在从未激活的主机测试桌面点击客户端中完整 Edge 的播放按钮，再用进程回采核对该客户端的实际 WASAPI 输出。正常播放与恢复播放峰值均为 657；静音和取消静音后不点击播放的峰值分别为 1、2（静音转换噪声底）。四项通过，本次快照没有队列丢帧或源采样序号断续；这是短时功能检查，没有宣称完成物理扬声器延迟测量。客户端关闭后进程及音频线程退出，随后重新连接及 10 项窗口/DPI 回归通过，见 `window-regression/results.json`。

初次通过 VM 管理任务延后触发浏览器播放，任务启动超出回采时间窗，只录到静音；已保留 `client-e2e-01` 负例，改用真正客户端输入后通过。另一次重连发生音频配对超时，已加入主通道接入确认，不用延时重试规避。演示重新安装了 VM 内已验证签名的 VB-CABLE，当前保留供试听；主机的设备、默认输出和音量未修改。此驱动仍只是实验依赖。

最终交付构建再次通过四项声音检查，见 `client-e2e-final-02/results.json`（有声峰值 658/657，静音 1/2，无输入拒绝、音频队列丢帧或源序号断续）。此前 `client-e2e-final` 的窗口适配请求遇到 window-agent message failed，紧接的点击因源窗口尺寸变化被拒绝，录到静音；不能把它归为音频采集失败。测试已明确等待本次 viewport 请求成功应用，失败不当作可点击就绪，没有加入固定延时。工作区 216 项测试执行与全部目标 Clippy 通过。

### Opus 接入与真实客户端验证（2026-10-04）

现已实现 PCM / Opus 5 ms / Opus 10 ms 在线切换，默认 Opus 5 ms。使用 libopus 1.6.1、48 kHz 双声道、128 kbps CBR、`OPUS_APPLICATION_RESTRICTED_LOWDELAY`。选择短帧和关闭 VBR 是为了先得到可复现的带宽与延迟基线，不代表音乐质量或网络适应性已经最优。原生库通过 Rust 绑定静态链接，版本在 Cargo.lock 锁定，许可在 `third-party/opus/`。[Opus encoder API](https://opus-codec.org/docs/opus_api-1.5/group__opus__encoder.html)

客户端新增模式按钮（Opus 5 ms → Opus 10 ms → PCM 循环），左侧显示实际接收字节/经过时间计算的平均 kbps，以及软件队列和设备 padding 合计的缓冲时长。kbps 包含音频数据包头，不包含底层 Hyper-V 开销、格式公告和控制消息；缓冲值不是端到端延迟。统计由音频采样到达驱动，每累积一秒采样更新 UI，没有周期定时器，也不影响采样提交时机。详细 JSON 另有 payload kbps、分包后 kbps、编码前瞻量、丢帧和流代际。

主协议升为 v19、音频 framing 升为 v2。模式控制携带严格递增的 request revision，并合并尚未处理的选择；服务器给每次重建编码器分配新 generation 并先声明格式。客户端在选择变化时立即清除软件/设备缓冲，丢弃旧配置音频直到对应格式确认，随后创建新解码器。静音期间仍解码以保持 Opus 状态，但不排入播放队列。源采样断续或发送队列丢包也重建代际；收到未声明代际、乱序/缺失采样、格式不符或不受支持的包长会停止音频，不继续沿用错误解码状态。

WASAPI 数据块可以跨多个编码帧或不足一帧。`audio_codec.rs` 仅累积到所选帧长就立即编码，不用固定 sleep 等待；配置切换/断续丢弃不足一帧的旧余量。128 kbps 的低延迟模式查询到 lookahead 120 个采样，即 2.5 ms，仍需另外计算采集、成帧、网络与设备缓冲，不能宣称端到端只有 2.5 ms。

可复现入口：`cargo run --release --example audio_codec_probe`。`artifacts/audio-20261004/opus-codec-cost.json` 记录 5 秒确定性双声道测试音的本机 Release 测量：

| 模式 | 音频载荷 | 含数据包头 | 每 10 ms 输入编码耗时 p95 | 每包解码耗时 p95 | lookahead |
|---|---:|---:|---:|---:|---:|
| PCM | 1,536 kbps | 1,568 kbps | <1 μs | <1 μs | 0 |
| Opus 5 ms | 128 kbps | 192 kbps | 219 μs | 30 μs | 2.5 ms |
| Opus 10 ms | 128 kbps | 160 kbps | 156 μs | 46 μs | 2.5 ms |

这些是编解码功能与计算成本结果，没有经过 VM、网络和音频设备。单元验证覆盖不规则采样边界、时间戳/采样序号、固定码率、补偿 lookahead 后的测试音 SNR、格式/时长不符、截断/过大包、重复配置、快速配置合并和静音队列清理。工作区 224 项测试执行通过，随后新增的 framing 边界测试与 9 项音频相关测试通过，全部目标 Clippy 通过。静态链接的 Windows host/client 已构建到 `target/opus-client/release/`。

`Test-LabAudioClient.ps1` 已在真实 VM Edge → Hyper-V socket → 未激活的主机测试桌面 → WASAPI 输出回采链路完成 14 项检查，见 `artifacts/audio-20261004/opus-e2e-03/results.json`。Opus 5 ms、10 ms、PCM 各自的播放、静音、取消静音不补播、重新播放均通过；静音期间连续切换七次，最终模式/revision 保持正确，恢复后的静音与新声音检查也通过。全过程快照没有音频队列丢帧、源断续或输入拒绝。最后配置为 Opus 10 ms / revision 10 / generation 11，载荷 128 kbps、含数据包头 160 kbps，按经过时间计算的实际带宽约 159.75 kbps。10 项窗口、边框、最大化/最小化/还原和 96/144/192 DPI 回归也通过，见 `opus-window-01/results.json`。测试关闭后进程正常退出，VM 会话恢复、按键全部释放，测试专用浏览器关闭；用户已有浏览器实例和标签保留。

保留两个未通过的前序记录：`opus-e2e-01` 沿用 PCM 静音峰值 ≤2 的判据，Opus 恢复后的峰值为 3；该录音 RMS 约 0.694、440 Hz 分量约 0.00114，而有声分量约 318，未发现测试音补播。判据改为同时约束峰值 ≤8（低于 −72 dBFS）、RMS ≤2 和 440 Hz 分量 <0.1；有声则要求峰值和测试音分量均 >100。`opus-e2e-02` 在第七项后出现一次输入确认超时而断开，音频当时无丢帧或格式错误；随后重连、窗口回归和完整 14 项复跑通过，但超时根因尚未确认，不能据此宣称稳定性问题已解决。新版通过记录属于 Opus 的端到端功能验证，仍不是物理扬声器延迟、音乐质量或长时间同步的验收。

客户端已采用 WASAPI 共享模式事件驱动播放。下一步需要检查 `IAudioClient3` 提供的设备周期再决定缓冲，并处理长期运行的两端时钟偏差与重采样；设备切换/失效的通知与自动重建也尚待实现。防抖、抖动缓冲和低水位应服务于已测量的抖动，不添加无依据的固定等待。[低延迟音频 API](https://learn.microsoft.com/en-us/windows-hardware/drivers/audio/low-latency-audio)

无实体声卡时需要给 APP 一个可用的播放端点，这与进程音频捕获是两项能力。VB-CABLE 只用于验证；产品可评估自有虚拟音频驱动或正式授权组件，不能把实验安装包当作可直接随产品分发的依赖。[SysVAD 官方样例](https://learn.microsoft.com/en-us/samples/microsoft/windows-driver-samples/sysvad-virtual-audio-device-driver-sample/) · [VB-CABLE 官方下载](https://vb-audio.com/Cable/) · [许可说明](https://vb-audio.com/Services/licensing.htm)

仍需验证：Opus 的实际音乐质量、音画同步/漂移、慢网络与丢包、设备热插拔、APP 改输出设备、锁屏/UAC/会话切换、RDP 交接后设备变化、独占模式及受保护内容。单 APP 输出和客户端麦克风回传是不同方向，本轮没有采集麦克风。后续每阶段仍需提供测试客户端可观察的结果，例如换设备后的自动恢复，而不仅提供探针报告。

## 环境和证据

- Rust/Cargo 已更新至 1.98.1，MSVC x64 工具链实际完成编译与链接。
- Windows build 26300，Session 1，console/active，`Default` 桌面，中完整性、未提权、无 UIAccess。
- 新版 `doctor` 的 `WTSSessionInfoEx.SessionFlags` 为 1，映射为 unlocked；此查询与 input desktop 的访问结果分开记录。
- `artifacts/console-20261001-01/`、`artifacts/console-20261001-02/`：两轮完整采集实验，每阶段约 2 秒。
- `artifacts/watch-smoke-20261001/`：3 秒观察模式自检，3 个观察段共 69 帧，前后测试实例 PID 相同。
- `artifacts/doctor-default-20261001.json`、`artifacts/session-smoke-20261001.jsonl`：真实桌面的会话与观察证据。
- `artifacts/encoders-20261001.json`：硬件 MFT 枚举结果。
- `artifacts/console-input-20261001-03/`：用户配合后的真实输入与采集实验。
- `artifacts/lock-20261001-01/`：75 秒人工锁屏/解锁观察。
- `artifacts/uac-20261001-01/`、`artifacts/uac-trigger-20261001.json`：UAC 观察及触发/取消记录。
- `artifacts/encode-20261001-01/`：硬件 H.264 码流、逐样本边界与实际解码报告。
- `artifacts/uac-cancel-20261001-02/`：SYSTEM 助手的真实安全桌面截图、详情展开及取消。
- `artifacts/uac-approve-20261001-03/`：严格绑定固定目标的批准输入、高完整性诊断结果及清理证据。
- `artifacts/lock-input-20261001-01/`：带唯一标记的锁屏输入尝试、解锁后的同实例恢复和逐帧证据。
- `artifacts/lock-input-20261001-02/`：连续锁定约 41.4 秒的完整三组输入补测、同实例恢复与派生结论。
- `artifacts/lab-validation-20261001-01/`：Windows 11 Pro 客机的 RDS 加载与策略 A/B、UAC 取消/批准、最终清理和 VM Saved 证据；入口为 `status.json`、`rds-policy-assessment.json`。

以上路径均相对仓库根目录。采集实验仅使用自建 Win32/GDI fixture，不能推及 Chromium、Electron、DirectComposition、独占全屏、受保护视频或任意商业 APP。

## 捕捉结果

下表为第二轮原始计数。新帧指源 QPC 时间戳不早于阶段开始；“不同 tick”还要求从像素中成功解码带校验的计数。

| 阶段 | 新帧数 / 约 2 秒 | 不同画面 tick | 观察 |
|---|---:|---:|---|
| 正常主窗 | 48 | 43 | 618×389，持续更新 |
| 显示弹窗，仅采主窗 | 50 | 43 | 主窗中未混入红色弹窗 |
| 弹窗单独采集 | 44 | 不适用 | 258×179，取得完整红色弹窗 |
| 主窗开启 secondary windows | 52 | 43 | 混入红色弹窗，边界外部分被裁切 |
| 绿色无 owner 窗口遮挡 | 65 | 43 | 主窗持续更新，未采到绿色遮挡物 |
| 移除遮挡 | 73 | 43 | 持续更新；交付帧数可大于内容变化次数 |
| 改变尺寸 | 50 | 43 | 变为 778×469 |
| 最小化 | 0 | 0 | APP tick +45、主窗绘制回调 +45，但无新采集帧 |
| 恢复 | 45 | 41 | 原捕捉对象继续出帧 |
| 隐藏 | 0 | 0 | APP tick +42、主窗绘制回调 +0 |
| 再显示 | 48 | 43 | 原捕捉对象继续出帧 |

第一轮得到相同的状态结论；全部阶段没有 WGC API 错误或 `Closed` 事件。阶段切换后排队的两张旧帧被时间戳过滤，因此最小化/隐藏的零帧结果没有被旧图像污染。

主窗口 GPU staging → CPU BGRA 读回的 p95 在第二轮约 2.35–4.29 ms。该值仅包含成功取得一帧时的 API/读回耗时，排除了等待下一帧、编码、网络和客户端呈现；这是 debug 构建的小窗口实验，不能作为产品帧率或端到端延迟指标。fixture 的 WM_TIMER 实际更新频率也低于理想 30 Hz。

用于遮挡的窗口没有 owner，但刻意与主窗使用相同 PID。这证明仅凭 PID 收集所有顶层窗口会将同进程的无关窗口纳入 APP surface；生产实现还需显式的窗口归属策略。此轮未覆盖跨进程菜单、对话框或其他 APP 的真实遮挡。

## 输入结果

前两轮自动实验中 Windows 未允许探针把测试窗口切换到前台，因此跳过了输入。第三轮在用户配合期间，开始和结束各 5 次 F24 **全部成功**：10 次均由 `SendInput` 插入按下/释放两个事件，目标 HWND、实际键值、输入计数和采集图像中的校验计数同时吻合。输入注入到 CPU 图像确认耗时 10.86–26.69 ms，平均 14.97 ms；未包含网络、编码或显示延迟。

`--focus-wait-seconds 30` 支持在前台切换被拒绝时等待手动点击测试窗口。测试不使用 `PostMessage(WM_KEYDOWN)` 代替真实输入；fixture 的 `WM_APP` 控制消息只用于改变实验状态。正常 `ShowWindow`/`SetForegroundWindow` 请求不保证成功，系统限制后台进程抢前台。

这提示协议必须明确区分“客户端请求激活”“主机已激活”“输入已应用”；收到数据包不能直接回复为输入成功。普通桌面的输入通过也不能证明能控制更高完整性进程或 secure desktop。[SetForegroundWindow 文档](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow)、[SendInput 文档](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)

## 锁屏、无显示器、原生实例和 UAC

用户已分别确认并完成锁屏/解锁和 UAC 提示取消实验。观察工具分别保留进程存活、绘制回调、新内容帧、输入抵达四类证据。

| 场景 | 需要验证的事实 | 当前状态 |
|---|---|---|
| 普通 console 锁屏/解锁 | WTS 锁状态、input desktop、APP 计数、WGC 新内容与恢复 | 持续采集及解锁后同实例操作通过；完整补测三组普通 SendInput 均未抵达 APP |
| 无物理显示器 | 活动显示输出、WGC 创建及持续更新、编码器是否仍可用 | 未拔屏，也未安装虚拟显示驱动 |
| console ↔ RDP ↔ console | 每一步的 Session ID、PID、原生 HWND、状态和捕获恢复 | 未转换 |
| UAC 提示出现/取消 | Default APP 是否继续更新，secure desktop 可见性与输入权限 | 原 APP 采集持续；普通进程打不开输入桌面；SYSTEM 助手已捕获提示并取消 |
| SYSTEM helper 操作 UAC | 正确会话、桌面、token，实际捕捉与用户授权输入 | 同会话 Winlogon 上双 4K DXGI 截图、详情点击 3/3、Escape 2/2、Yes 点击 3/3 均已核对；固定目标实际 elevated/high IL 运行并以 0 退出 |

锁屏实验中，排除锁定/解锁交界的混合观察段后，14 个完整锁定段共测量 14.033 秒，取得 **321 帧、296 个不同有效画面 tick**，计数从 462 推进至 781。完整的 `observation-0033` 段同时满足 WTS locked 与 `OpenInputDesktop=ACCESS_DENIED`，仍取得 23 帧、21 个不同 tick。整个观察过程没有捕捉错误、Closed 或重建。

首次采样到锁定/解锁的时间为 08:13:24.008 / 08:13:39.932（UTC+8）；状态约每 250ms 采样，不是精确切换时刻。多数锁定段仍能打开名为 `Default` 的输入桌面，不能将整个锁定区间描述成持续处于不可访问的安全桌面。拒绝访问本身也不能确定目标桌面的名称。

锁屏前后 **PID 27516、HWND 19665134** 保持不变。用户解锁后在原窗口点击两次，原实例输入计数从 0 增至 2，画面也反映计数变化。这验证了原生实例续用；未证明锁屏期间可向它注入通用键鼠输入。

随后首轮锁屏输入实验保持 **PID 59812、HWND 93524400**，基线和恢复阶段共四组 F24 均匹配事件标记与新像素。锁定阶段一组 SendInput 返回 2/2，但无目标回执或像素，解锁后也没有延迟抵达。发送前后 WTS locked、input desktop 为 Default、前台为 LockApp。用户确认 Windows Hello 导致首次约 3.8 秒后自动解锁；旧探针进入恢复阶段后没有在第二段约 51.1 秒锁定期间追加试次，因此只算一次有效锁定尝试。全程采集 2144 帧、无捕捉错误，进程正常退出。详见 [锁屏输入实验](lock-input.md)，不能将返回成功等同于原 APP 可控，也不能由一次尝试排除其他输入路线。

修正提示及重复锁定处理后，第二轮连续锁定 **41.398 秒**，三组锁屏尝试全部执行：第一组在 Default/LockApp 前台返回 2/2，目标无回执；后两组输入桌面访问被拒绝，返回 0/2、错误码 5。三组均无延迟抵达，解锁后原 **PID 48112、HWND 67506516** 的两组输入及像素确认成功。全程 1295 帧、无捕捉 API 错误，锁态帧中取得 881 个不同有效 tick；部分像素标记未能解码，独立事件日志支持输入未投递的判断。证据及限制见 [锁屏输入实验](lock-input.md)。

UAC 实验请求以管理员身份运行本项目只读 `doctor`，用户约 13 秒后取消，因此没有启动提权后的诊断进程。在 11 个完整的“输入桌面拒绝访问、WTS 未锁定”观察段内，测量 11.030 秒、取得 **251 帧**，各段有效 tick 数之和为 233。取消前后仍为 PID 23620、HWND 143000664；无捕捉错误或重建。这区分了 UAC 桌面切换与用户会话锁定，也验证普通 APP 的采集连续性；并未取得 UAC 提示的像素或控制它。

微软 WGC 概览没有承诺所有环境的锁屏 Default 桌面或零活动显示输出持续生成新内容。桌面隔离文档明确只有活动/input desktop 接收输入，但这不能单独推出非活动桌面 WGC 停止；当前实测也说明必须将采集与输入分开判断。[WGC 概览](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)、[Desktops](https://learn.microsoft.com/en-us/windows/win32/winstation/desktops)

UAC 的捕获、取消和固定目标批准已验证，普通锁屏输入路径的限制也已通过完整补测确认；传输层因不确定性较低而后置。**RDP 接管或重连已有会话、保留原 APP，是已有能力，不再单独安排实验来证明它。** 它涉及把会话的交互连接交给远端，不能等同于普通进程向仍被锁住的原窗口调用 SendInput。需要区别“物理控制台显示锁屏”和“APP 所在会话在远端可交互”。`tsdiscon` 明确断开后重连原会话可保留应用与数据，`WTSConnectSessionW` 提供已有会话之间的连接能力。[tsdiscon](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/tsdiscon)、[WTSConnectSessionW](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw)

只读预检查见 `artifacts/rdp-preflight-20261001.json`：注册表 EditionID 为 Professional，build 26300.9457，RDP 未禁用，要求用户身份验证，TermService 正在运行。没有更改配置、探测远端连通性或连接 RDP。配置就绪不等于防火墙可达、凭据可用或原会话能够续接。

后续预研重点是非 RDP 主机如何获得所需的会话交互能力，包括锁定桌面的控件操作、虚拟显示/隐私模式，以及公开的自定义会话协议接口。WTSConnectSessionW 的会话连接接口本身不等于可直接接入任意自定义媒体/输入通道，尚不能据此宣布有现成替代方案。先核查系统接口及现有实现；之后只针对选定实现与自研采集、输入的集成不确定性安排实测，客户端展示和通用 RDP 能力不列为当前验证目标。

IDD 是微软支持的远程显示/虚拟显示器路线，可作为无显示输出时的候选。它解决显示设备与图像输出，不自行解决解锁、输入桌面或 UAC 权限；因此本轮没有把安装虚拟显示器当作锁屏方案。[Indirect display driver overview](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/indirect-display-driver-model-overview)

UAC 不能按普通 APP popup 处理。DXGI `DuplicateOutput` 对 secure desktop 明确要求 LocalSystem；UI Automation 文档也说明访问 UAC desktop 的 system IL UI 需要该桌面中的 SYSTEM/system IL 进程，UIAccess 本身不足。以上分别是捕捉和 UIA 的权限边界，不是所有捕获/输入 API 的成功保证。[DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput)、[UIA security](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)

如果继续自建宿主，合理的待验证分层是服务负责生命周期/权限协调、用户会话 agent 负责 APP 窗口、独立受限 helper 负责 secure desktop。服务位于 Session 0，不能直接等同于目标用户的交互 GUI 进程。[Interactive services](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services)

## 非 RDP 路线：2026-10-01 补充调研

本节最初基于微软接口文档、产品官方行为说明和开源实现。后续已在专用 Windows 11 Pro 客机验证自定义 provider 的真实 StartListen 回调及 UAC 操作，结果见下文；文档和源码推断仍与实测分开，未安装输入或显示驱动。

### 优先候选：自定义协议接入 Windows 会话管理

微软 Azure 组织的 [Remote Desktop Services Protocol Sample](https://github.com/Azure/Remote-Desktop-Services-Protocol-Sample/tree/0b5a0bae1cc1c2a667b5962bd7847d5181ae375f) 明确说明，开发者提供远端输入/输出设备及网络协议，示例不使用 RDP 协议本身。这条路线继续依赖 Windows 的 RDS/TermService 会话底座；它允许自研客户端、媒体与输入协议，不是 RDP 的虚拟通道扩展。该仓库是较早的架构样例，不能当作完整可用产品。[接口概览](https://learn.microsoft.com/en-us/windows/win32/termserv/custom-remote-desktop-protocols)

```mermaid
flowchart LR
    C[自研客户端与网络协议] <--> P[自研 Rust 协议 provider]
    P <--> S[Windows 会话管理]
    S --> A[拟续接的原 APP 会话]
    P <--> D[远程键鼠设备与 remote IDD]
    D <--> A
    A --> W[单 APP WGC / 编码链路]
    W --> C
```

图中是拟议集成结构，尚未验证各组件完整闭环。目标体验是本机停留在 Windows 登录界面，认证后的远端接管原 APP 会话，之后本机认证接回同一实例。这与要求 APP 所在会话的 WTS 状态始终为 locked 不同：会话接管后远端需要可交互。后续必须同时记录 console 与 APP 会话，不能仅以物理屏幕显示锁屏图像或一个 WTS 字段判断成功。

**普通 Windows 客户端不能只凭旧文档排除。** 旧 `IWRdsProtocolConnection` 页面写客户端不支持、Server 2012 起支持；但官方样例明确讨论 Windows 10 Client SKU 的单活动会话，较新的 `IWRdsProtocolConnection2` 则明确列出客户端最低版本 26100。后者继承原接口，增加序列化凭据支持。本机 build 26300 高于该版本；这构成继续验证客户端路线的依据，尚不足以保证 Pro 的完整部署兼容性，也不能推及全部 Windows 10/11 版本。[旧接口及调用顺序](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nn-wtsprotocol-iwrdsprotocolconnection)、[较新接口的客户端要求](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nn-wtsprotocol-iwrdsprotocolconnection2)

这条路线提供了此前普通 SendInput 缺少的**会话与设备接入上下文**：

- `AuthenticateClientToSession` 和会话仲裁接口参与选择既有会话；文档描述重连已有会话时，再次执行 `NotifySessionId → GetInputHandles → GetVideoHandle → ConnectNotify`。仲裁枚举的参数说明针对用户已断开的会话，不能将它解释为任意接管活动 console 的保证；原 console 双向接回仍需验证。[连接与重连顺序](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nn-wtsprotocol-iwrdsprotocolconnection)、[仲裁枚举语义](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-sessionarbitrationenumeration)
- `GetInputHandles` 是 Windows 调用 provider、由 provider 返回键鼠设备句柄。它不是 APP 向 Windows 索取“任意会话输入句柄”的函数；实际设备后端仍需实现，不能把任意虚拟 HID 自动视为兼容。[GetInputHandles](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-getinputhandles)
- 显示侧由 provider 提供硬件 ID，Windows 远程会话栈创建 remote IDD 设备，再调用 `OnDriverLoad(SessionId, DriverHandle)`。remote IDD 必须由该系统栈创建设备节点；普通 console 虚拟显示器不能通过加一个标志接管其他会话。[OnDriverLoad](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdswddmiddprops-ondriverload)、[remote IDD 约束](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx1.4-updates-for-remote-idds)

已固定并保存样例提交 `0b5a0bae1cc1c2a667b5962bd7847d5181ae375f` 的关键源码，目录为 `artifacts/research-sources/rds-provider-0b5a0bae/`。源码中的关键缺口很具体：

| 样例部分 | 实际内容 | 对验证的影响 |
|---|---|---|
| 原会话选择/仲裁 | `AuthenticateClientToSession`、`SessionArbitrationEnumeration` 返回 E_NOTIMPL；后者交回默认仲裁 | 没有给出指定原 console 会话与本机接回的完整实现 |
| Session ID 通知 | `NotifySessionId` 直接返回 S_OK，没有保存会话号 | 需要实现会话身份跟踪及重连更新 |
| 键鼠设备 | `GetInputHandles` 标为 TODO，只将局部指针设为 NULL，没有写入输出值 | 未实现输入路径，不能用返回 S_OK 当作设备就绪 |
| 显示驱动 | `GetHardwareId` 返回示例占位驱动名，`OnDriverLoad` 为空 | 需要真实 remote IDD 与图像交换链 |
| 构建配置 | 四个配置均设置 `RegisterOutput=true` | 默认构建可能注册 COM；纯编译检查必须显式关闭注册 |

源码定位：[会话及输入占位实现](https://github.com/Azure/Remote-Desktop-Services-Protocol-Sample/blob/0b5a0bae1cc1c2a667b5962bd7847d5181ae375f/Sample/TestProtocol_Ext/WRdsProtocolConnection.cpp#L113)、[显示占位实现](https://github.com/Azure/Remote-Desktop-Services-Protocol-Sample/blob/0b5a0bae1cc1c2a667b5962bd7847d5181ae375f/Sample/TestProtocol_Ext/WRdsProtocolConnection.cpp#L284)、[项目注册配置](https://github.com/Azure/Remote-Desktop-Services-Protocol-Sample/blob/0b5a0bae1cc1c2a667b5962bd7847d5181ae375f/Sample/TestProtocol_Ext/TestProtocol_Ext.vcxproj#L115)。未构建、注册或运行该样例。

Rust 用户态验证有现成绑定基础：本项目已启用的 `windows 0.62.2 / Win32_System_RemoteDesktop` 提供 `IWRdsProtocolManager/Listener/Connection` 及实现 trait。这个本地源码检查只证明可以编写对应 COM 对象，不证明 Windows 已接受自定义 provider；WDK 设备后端、较新接口绑定和运行时兼容性须分别检查。

### 局部候选：在仍被锁定的原桌面操作控件

**UI Automation（UIA）有明确的锁定会话使用依据，但只能作为部分操作的补充。** 微软的 `winapp ui` 文档明确将 Invoke、SetValue、Toggle/Selection/ExpandCollapse、按模式滚动等操作列为适用于锁定会话；坐标点击、拖拽、悬停及 SendInput 类命令需要交互桌面。原 APP 可留在原会话/Default 桌面，helper 通过已验证的 HWND 找到控件，直接请求控件执行行为，无须让它获得全局键鼠焦点。[微软 UI Automation 工具文档](https://learn.microsoft.com/en-us/windows/apps/dev-tools/winapp-cli/ui-automation)、[ElementFromHandle](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomation-elementfromhandle)

这条路线适合按钮、表单、选择框等支持标准控件模式的操作。限制是 APP/provider 的覆盖范围：自绘画布、自由拖拽、依赖 Raw Input 的交互或某些富文本编辑器不能直接套用。微软文档特别列出 WPF RichTextBox、WinUI RichEditBox 缺少可写 Value 模式的情况。读取到控件树不等于可以完整操作；每种操作须按实际暴露的模式验收，失败时不能在锁定状态下悄悄回退到全局键鼠。

客户端仍可显示 WGC 画面，但主机需把操作映射到目标控件及其动作，协议增加控件身份、支持动作和操作结果。不能把 `SetValue` 当成逐键输入，也不能把 `Invoke` 当成任意鼠标手势。锁屏时按全局屏幕坐标查控件可能命中锁屏界面，应从目标 HWND 的 UIA 子树查找并关联 APP surface。菜单、弹窗和重建后的控件身份也需单独处理。这些是拟议实现要求，尚未做成通用客户端。

第二个候选是 **APP 提供的对象模型、IPC、插件或浏览器自动化接口**。它们可直接驱动原实例并由 WGC 显示结果，但需要逐 APP 适配。微软也将程序对象模型列为 UIA/SendInput 之外的操作途径，例如 Word 的 Application 对象；具体能否绑定现有实例、是否触发模态 UI、锁定时是否继续工作，仍取决于该 APP。[微软关于输入模拟与对象模型的说明](https://devblogs.microsoft.com/oldnewthing/20250319-00/?p=110979)

### 为什么换权限或换输入 API 还不够

| 机制 | 已查明的接口边界 | 当前判断 |
|---|---|---|
| SYSTEM / UIAccess | 可改变访问权限或部分 UIPI 限制；UIAccess 不直接覆盖 system IL 的 UAC UI | 尚无向任意非活动桌面 APP 定向投递键鼠的保证；UAC 助手成功不能直接外推 |
| SetThreadDesktop | 修改调用线程关联的 desktop；已有窗口/hook 的线程不能随意更换 | 适合部署 helper，不能搬迁已有 APP 的 HWND，也不自动使该桌面成为 input desktop |
| AttachThreadInput / SetFocus | 不能跨 desktop 附加输入队列；焦点受队列/桌面限制 | 没有建立第二条独立键鼠输入通道的契约 |
| SendMessage / PostMessage | 按 HWND 调用或排队消息，仍受 UIPI/桌面约束 | 可用于已知控件协议；不是完整键鼠模拟，不能保证键盘 hook、按键状态或 Raw Input 一致 |
| VHF / 虚拟 HID | 创建虚拟硬件并提交报告；所查配置/提交接口没有目标 HWND、HDESK 或 SessionId | 可改善硬件输入兼容性；未找到保留 locked 状态并定向原 APP 的能力依据 |
| InputInjector | 提供 brokered 输入，可覆盖某些高权限 APP | 高权限访问与后台桌面路由是不同问题；未提供任意 session/desktop 目标 |
| 触控/笔注入 | 在进程所在会话的桌面上合成指针事件 | 没有非活动桌面的通用交互保证，也不补齐键盘 |
| IDD / 虚拟显示器 | 创建显示输出并提供 DirectX 图像 surface | 是无物理显示器的候选，不自行解决锁屏输入；remote-session IDD 的协议栈要求也不能忽略 |

对应一手资料：[UIA 安全](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)、[SetThreadDesktop](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddesktop)、[AttachThreadInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-attachthreadinput)、[PostMessage 的输入语义限制](https://devblogs.microsoft.com/oldnewthing/20250319-00/?p=110979)、[VHF_CONFIG](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/vhf/ns-vhf-_vhf_config)、[VhfReadReportSubmit](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/vhf/nf-vhf-vhfreadreportsubmit)、[InputInjector](https://learn.microsoft.com/en-us/windows/uwp/ui-input/input-injection)、[InjectTouchInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-injecttouchinput)、[IDD](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/indirect-display-driver-model-overview)、[remote IDD 前提](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx1.4-updates)。表中“未找到保证”不是所有私有接口或驱动方案均不可能的证明。

另外，`SwitchDesktop` 的公开行为是让目标桌面可见并接收输入，不能把它称为“原生锁屏保持不变，同时偷偷激活后台桌面”的接口。新建隐藏 desktop 也不自动提供独立可交互会话。[SwitchDesktop](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-switchdesktop)

### 已有产品的隐私模式改变了什么

Parsec 官方说明，Privacy Mode 使用虚拟显示器并禁用物理显示器，最后一名远程用户断开后才锁屏。AnyDesk 官方说明其隐私模式隐藏显示并屏蔽本地输入，但在 UAC、Ctrl+Alt+Del、锁屏、切换用户等情形下遮屏/输入屏蔽可能失效。这些产品给出了“不用 RDP 且本地看不到操作”的先例，没有证明“Windows 一直真正锁定且任意后台 APP 可控”。[Parsec Privacy Mode](https://support.parsec.app/hc/en-us/articles/32361381211284-Privacy-Mode)、[AnyDesk Screen Privacy](https://support.anydesk.com/screen-privacy)

如果将来接受这种体验，自研候选是原 console 会话保持可交互、APP 继续用原 PID/HWND、IDD 提供显示输出、物理屏幕关闭并限制本地输入。本机接回、断连恢复、UAC 与多显示器拓扑都是该路线自己的验收项；黑屏或 `BlockInput` 不等价于 Windows 登录认证边界。`BlockInput` 官方明确允许实施阻止的线程继续 SendInput，并在该线程退出或 Ctrl+Alt+Del 时恢复输入。[BlockInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-blockinput)

Power Automate 的 PiP 也不能直接作为通用反例：其 child-session 模式依赖 RDP；同用户会话的 virtual-desktop 模式则明确不支持物理键鼠、截图和基于图像的操作，推荐 UIA/selector。它支持控件级自动化这条方向，没有替我们解决任意 APP 的完整界面交互。[Power Automate PiP](https://learn.microsoft.com/en-us/power-automate/desktop-flows/run-desktop-flows-pip)

### 源码交叉检查

RustDesk 固定到提交 `fada664df7a294d1d1a9ca3e7cd3637069122f17`。普通进程可经 IPC 将输入交给特权 helper；输入链路中的 Map/Legacy/Translate 路径调用 `try_change_desktop`，最终通过 OpenInputDesktop/SetThreadDesktop 跟随当时的 input desktop。Enigo/rdev 随后构造 INPUT 并调用 SendInput。检查的链路没有把原 APP HWND 或旧 Default HDESK 作为输入目标；它支持研究锁屏/UAC 桌面控制，不能当作锁定期间操控原 APP 的正证据。[IPC 分流](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/src/server/portable_service.rs#L1507)、[输入前桌面检查](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/src/server/input_service.rs#L2200)、[选择当前输入桌面](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/src/platform/windows.cc#L276)、[Enigo 输入注入](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/libs/enigo/src/win/win_impl.rs#L23)

RustDesk 的虚拟显示隐私模式会创建/启用虚拟显示、设为主屏、禁用物理输出，并启用本地输入 hook；这条调用链没有 LockWorkStation。另一种模式使用置顶覆盖窗口并从捕获中排除覆盖层，按注入标记区分远端与本地输入，保留 Ctrl+P 退出。它们实现的是本地画面与操作隔离，未建立 Windows 凭据锁定边界。[虚拟显示隐私模式](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/src/privacy_mode/win_virtual_display.rs#L459)、[本地输入 hook](https://github.com/rustdesk/rustdesk/blob/fada664df7a294d1d1a9ca3e7cd3637069122f17/src/privacy_mode/win_input.rs#L190)、[固定版本覆盖窗口](https://github.com/rustdesk-org/RustDeskTempTopMostWindow/blob/ecd8d6a139eee76845ea66423fb739af450fda90/WindowInjection/dllmain.cpp#L339)。快照位于 `artifacts/research-sources/rustdesk-fada664df7a294d1d1a9ca3e7cd3637069122f17/`，未编译、安装或运行。

Sunshine 固定到提交 `03fb771731b97f181ca62b2499830106b6975341`，其中 libvirtualhid 子模块为 `b54a7c2fc17c8c9e091f7be059f1588c59998160`。键盘事件从 Sunshine 的 `keyboard_update` 进入 libvirtualhid；驱动路径将键转换为 HID 报告，兼容路径构造 INPUT 后调用 SendInput。兼容路径失败后使用 OpenInputDesktop/SetThreadDesktop 跟随当前输入桌面再重试。检查的键鼠链路没有按原 APP HWND/HDESK 定向后台输入的实现，不能从“支持虚拟 HID/锁屏控制”推出目标 APP 在锁定中可交互。

源码定位：[Sunshine 输入转发](https://github.com/LizardByte/Sunshine/blob/03fb771731b97f181ca62b2499830106b6975341/src/platform/virtualhid_input.cpp#L841)、[Windows 桌面同步与 SendInput](https://github.com/LizardByte/libvirtualhid/blob/b54a7c2fc17c8c9e091f7be059f1588c59998160/src/platform/windows/windows_backend.cpp#L109)、[驱动键盘报告](https://github.com/LizardByte/libvirtualhid/blob/b54a7c2fc17c8c9e091f7be059f1588c59998160/src/platform/windows/windows_backend.cpp#L2049)。只读源码快照位于 `artifacts/research-sources/sunshine-03fb7717/`，没有构建或安装第三方组件。

### v10 阶段的验证计划

优先推进自定义协议 provider，按普通 Windows 10/11 主机的要求设立以下门槛：

1. **监听和未认证连接接入已验证，继续实现设备后端。** v10 已获得真实 OnConnected/OnReady 成功结果及 Session ID，当前明确停在 GetInputHandles。下一步实现符合该接口契约的输入设备和 remote IDD，并补认证；Session ID 不等于用户会话已经可交互。
2. **真实会话输入与采集。** 在明确的 Session ID 内让测试 APP 收到成对输入，取得 APP 事件与 WGC 像素确认；验证输入属于已接入的会话，并核验显示设备确实由远程会话栈创建。认证、会话选择和设备生命周期必须有实际实现。
3. **原实例来回接管。** 将本机已打开的 fixture 纳入同一认证用户的接管流程，核对 Session ID、PID/创建时间、HWND 与业务状态。检查本机 Windows 登录界面、远端可交互状态、断连恢复及本机认证接回；随后复测 UAC 和真实 APP。

若后续受客户端版本或设备接口阻塞，再按具体原因决定替代方向，不能因为 DLL 注册成功就宣布解决，也不能因为旧文档表写 Server 就提前放弃。涉及组件注册、驱动安装或会话切换，应先准备可审查实现和恢复步骤；宿主机 UAC 须事先确认操作时机，已授权 VM 批次中的客机实验按其确认范围自主执行。

UIA 可作为并行的局部兼容性研究：保留原 APP HWND/进程，在真正锁定期间调用标准 Button/Edit/CheckBox 的 Invoke/SetValue/Toggle，同时用 APP 业务状态、独立语义操作标记和 WGC 像素三方确认。真实键鼠计数继续单独记录，不能把 UIA 的成功改记为 SendInput 成功。提供进程级超时隔离与同 PID/HWND 恢复检查，并保留自绘画布、拖拽或缺少 Value 模式的负例。

本轮没有创建新的锁屏实验，也没有将原要求改为隐私模式。通用会话接管路线与有限控件自动化各有明确边界，均尚未记作本机验证通过。

### v10 远程会话连接序列（2026-10-02）

本节记录当时的阶段结果；下面的 v11 已继续完成会话接管、出图、输入和正常断开恢复。

在无网卡的 ANYREMOTE-LAB、Windows 11 Pro build 26300 中，新增 Rust `lab-connection` feature 和 `scripts/Invoke-LabConnectionSequence.ps1`，让自定义 provider 实际调用系统 listener callback。它通过受保护命名事件触发一次连接，没有 RDP 客户端或网络传输实现；因此这轮验证的是 Windows 会话扩展接入能力。

最终日志来自真正的 TermService 宿主 PID **4860**，DLL SHA256 为 `94F73CDA0EA67CA0922389FBB02DCF1468C66FC621B7A23155F82C8FCC2B1E8B`。证据根目录为 `artifacts/dual-path-20261002/`。

| 实际到达阶段 | 结果与边界 |
| --- | --- |
| `StartListen` → `OnConnected` → `OnReady` | 系统接受连接对象；后两项返回成功。未提供用户凭据 |
| `GetLicenseConnection` / 能力协商 | Windows 返回 16 字节的 `ERROR_ALERT / STATUS_VALID_CLIENT`，随后调用 `OnProtocolComplete(1)` |
| `AuthenticateClientToSession` | 返回 E_NOTIMPL，交给系统默认处理；没有认证用户或选择原 console 会话 |
| `NotifySessionId(3)` | Windows 分配连接建立阶段的 Session 3；原测试 APP 仍属于 console Session 2 |
| `GetInputHandles` | 到达明确缺口：尚未实现键鼠设备，输出句柄清零并返回 E_NOTIMPL，连接结束 |
| remote IDD | 已声明启用 WDDM IDD 接口，尚无自己的 remote IDD 驱动或图像输出，不能记作显示路径通过 |

许可处理仅识别并校验系统发来的上述状态通知；没有生成许可证、伪造授权响应或实现完整许可交换。其他消息、长度不符及错误状态均明确拒绝。该状态流在微软协议文档中有描述，但本次结果仅代表当前 Windows 客机实际返回的状态。[许可消息流程](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpele/32851b14-da8a-4a72-9fd4-41209bddd6e8)

中间失败记录也全部保留：`connection-v10-first` 的跨线程 COM 封送返回 `0x80040155`；核验 listener callback 实际属于 MTA 后，改为在同一 MTA 中持有和调用接口，其他 apartment 明确拒绝。`connection-v10-mta` 返回 `0x80070519`，原因是嵌套的 `WRDS_LISTENER_SETTINGS` 版本字段未填写；按固定版本的微软样例补齐后进入 OnReady。后续 `settings`、`license-object`、`capabilities` 三轮逐步到达尚未实现的许可接口，最终 `valid-client` 进入输入设备请求。外层 wrapper 的 `success` 仅表示实验及清理脚本成功，连接结论以回调日志为准。

设备后端仍是下一项实质工作。`GetInputHandles` 要求 provider 提供符合 Windows 远程输入契约的键鼠设备句柄，不能以普通 SendInput 或任意 HID 句柄代替；remote IDD 也必须由远程会话栈创建设备节点，不能直接复用普通控制台软件显示器。[输入句柄要求](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-getinputhandles) · [remote IDD 要求](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx1.4-updates-for-remote-idds)

实验只临时修改客机：运行时禁用 RDP-Tcp、允许全局远程连接；结束后恢复为全局拒绝=1、RDP-Tcp 启用=1，恢复原 DLL，撤销 COM/listener 注册，核实已观察的服务宿主均卸载实验 DLL。最终 Session 3 已退出，console Session 2 仍 Active，两项相关服务 Running。主机 TermService 和显示配置未改动。检查依据为 `connection-v10-valid-client/result.json`、对应 wrapper 和 `dual-path-v10/cleanup.json`。

新增路径由事件唤醒，只有触发、连接终止及实验回收的失败期限，没有固定等待后才推进的步骤。默认构建仍是被动探针。默认 provider 的 4 项测试、启用 feature 的 7 项测试及对应 Clippy 通过；COM 测试与上述真实系统回调证据分别保存。

### v11 远程会话接管与最小客户端（2026-10-02）

后续 **v12 已接通客户端 DPI 同步**：同一会话内真实 96/144/192 DPI 切换、APP 原生字体重建、WGC 新像素、输入和正常断开后的精确窗口恢复均通过。当前客户端默认跟随本机 DPI；下面的固定 1280×720 / 96 DPI 是 v11 历史配置。[v12 实现与完整证据](window-placement-dpi.md#v12-客户端同步远程会话-dpi2026-10-02)

**核心路径已通过实机验证。** 固定的 Windows 11 Pro build 26300 客机使用自定义 RDS provider 和自建 remote IDD，把原 console Session 2 接到 `AnyRemoteProbe#0`；本机 console 变成另一条未登录的连接。原生 fixture PID 7124、HWND 458834 在接管、交互和接回过程中保持不变。APP 画面与输入继续使用我们自己的 Hyper-V Socket 协议，没有 mstsc、RDP 图形/输入通道或系统 DLL 补丁。

| 验证项 | 实际结果与证据 |
| --- | --- |
| 原会话接管 | `EnhancedReconnect.Selected(2)` → `NotifySessionId(2)` → `Display1.OnDriverLoad(2)` → `LogonNotify(2)`；见 [首轮 provider 日志](../artifacts/session-demo-v11/guest-evidence/connection-v10-v11-enhanced-01/provider-events-8092.jsonl) |
| remote IDD | Windows 创建 `SWD\REMOTEDISPLAYENUM\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_0002`，PnP 状态 OK；1280×720、96 DPI。驱动收到真实 DWM swapchain 并读回帧；单 APP 客户端继续从 WGC 取目标窗口 |
| 图像与输入 | 客户端实际收到原窗口的 800×500 图像；点击编辑区后提交 `Remote session 中文`，随后原始 Ctrl+A 的四个 DOWN/UP 事件加 `R` 将全部文字替换为 `R`。见 [文字传输](../artifacts/app-demo-20261001-08/exercise-20261002T013248132Z-6599f04d/exercise.json)、[原始 Ctrl+A](../artifacts/app-demo-20261001-08/exercise-20261002T013323015Z-30f6e680/exercise.json) |
| 从锁屏接入 | 接入前 `WTSSessionInfoEx` 明确 `locked=true`，console=Session 2；认证接管后原 Session 2 为 `AnyRemoteProbe#0`、unlocked，console=Session 3。见 [锁屏前态](../artifacts/session-demo-v11/locked-console.json)、[接管后态](../artifacts/session-demo-v11/after-locked-connect.json) |
| 锁屏接入后的真实点击 | 经客户端窗口消息入口触发 Clear，经正常传输和 SendInput 到原 APP；fixture 记录按下、释放各一次，click_count=1，文字为空。见 [APP 回执](../artifacts/session-demo-v11/locked-client-click-result.json)。这是程序驱动 GUI 的验证，并非真人新一轮 IME 选词 |
| 关闭客户端 | 本机 watcher 等待客户端进程退出，发出停止事件；provider 断开、runner 用 WTSConnectSession 接回 console，移除自己的注册并还原客机策略/DLL。两轮 GUI 关闭均无恢复错误。见 [正常连接恢复](../artifacts/session-demo-v11/connection-v10-demo-20261002-013830-04d360c422c7/restoration.json)、[锁屏连接恢复](../artifacts/session-demo-v11/connection-v10-demo-20261002-014234-391e5a5521ff/restoration.json)、[原实例最终状态](../artifacts/session-demo-v11/after-locked-disconnect.json) |

这里的机制是先验证凭据，再让 Windows 接管并解锁远程会话；不是向仍处于 Winlogon 的原桌面强行投递普通输入。`WTSClientProtocolType` 在本次自定义 provider 中仍返回 0，不能用它单独判定 console/remote。判定同时使用 WinStation 名称、active console ID、provider 回调和会话专属显示设备。

**最小客户端入口：**在本仓库 PowerShell 7 执行 `./scripts/Start-LabSessionClient.ps1`。它依赖当前已准备好的实验 VM、控制器、测试凭据和 APP helper，默认窗口标题 `AnyRemote - Remote Session`，内容区 800×500、100%。`Watch-LabSessionClient.ps1` 负责关闭后的恢复；也可用 `Stop-LabSessionClient.ps1 -RunName <launch.json 中的 run>` 显式结束。每次 launch.json、客户端 trace、恢复结果保存在 `artifacts/session-demo-v11/<run>/`。控制器回应、登录就绪、客户端退出、断开均用事件/进程等待；一小时是实验回收期限，不是输入或渲染延迟。

为避免前一轮两小时任务即将到期影响人工体验，最后另起了一组演示 APP/helper，**PID 8620、HWND 1508152**，从此组自己的 console 基线接管。不能把它和前面的 PID 7124 称为跨批次同一实例。当前人工演示见 [启动记录](../artifacts/session-demo-v11/connection-v10-demo-20261002-015108-feab44f9e2e8/launch.json)、[接管状态](../artifacts/session-demo-v11/user-demo-connected.json)。原验证实例未被替换或强制结束，仍按原实验任务期限退出。

#### 实现与关键修正

- `IWRdsWddmIddProps1` 是本机 SDK 中实际可用的路径：回调传设备实例字符串。旧 `IWRdsWddmIddProps` 需要系统打开旧设备接口；即使驱动已经完成初始化，也曾以 disconnect reason 18 结束。切到 Props1 后开始稳定出帧。reason 18 是 driver-interface failure，不是 DWM crash。
- UMDF 2.25 / IddCx 1.4 驱动使用 remote 和 smallest-mode 标记，调用 `IddCxAdapterDisplayConfigUpdate` 提交初始显示布局。无 EDID 的模式回调仍需完整提供。`UmdfExtensions=IddCx0102` 与所用 INF/框架匹配；驱动包为 0.11.0.4。源代码见 `drivers/remote-idd/`，Microsoft 样例衍生部分保留 MS-PL 和版权声明。
- `GetInputHandles` 返回 S_OK 和三个 NULL，在当前客机允许继续建立会话。输入由会话内普通用户 helper 执行 SendInput。这是“未声明协议输入设备”的实测结果，不是把 HWND/HID/SendInput 伪装成设备句柄，也不等于安全桌面的输入后端已完成。
- 普通新会话自动登录仍停在密码页；手工把原会话接向预登录 Session 3 返回 access denied。最终使用官方增强快速重连：Windows `LogonUserW` 校验测试账号，再验证 token SID，与固定测试账号一致才声明 enhanced reconnect；只接受系统返回的唯一已有会话。SID 字符串按接口要求用 LocalAlloc 分配。
- 测试凭据只保存在 VM 内的 ACL 保护目录，以 DPAPI LocalMachine 加密；仅 SYSTEM、管理员及 TermService 所需读取权限。临时 RSA 传递私钥已删除。没有在源码、命令参数、日志或网络中保存明文密码。该固定测试账号流程不构成产品认证协议。
- provider 日志改为保留服务身份打开的文件句柄，解决 Windows 在 RPC impersonation 回调中无法重新打开日志的问题；否则“缺少 Close 日志”会被误当成 Windows 没有调用 Close。

默认 provider 仍是被动探针；带 `lab-connection` feature 的行为同时受 VM 名称和受保护事件限制。最终 feature 版本 8 项测试及 Clippy `-D warnings` 通过；客户端 73 项测试及 Clippy 通过。驱动 C++ `/W4 /WX` 编译、Inf2Cat 与签名检查通过，VM 保持 Secure Boot 开启且没有启用 testsigning；实验签名证书只加入 VM 信任存储。最终 provider SHA-256 为 `E6F1F5B54B46CD6D0AD330939C04B57D4CFBD73EFC7167840BC2B507FE3D5DB6`。

#### 尚未覆盖的产品边界

只验证了这个 Windows 11 Pro build 和自建 Win32 APP；微软旧接口文档的 Server 支持范围没有因此变成 Windows 10/11 的官方兼容承诺。没有验证普通稳定版 Windows 10/11、冷启动未登录、物理无显示器、任意第三方 APP、真实跨机器网络或硬件编码。

本轮断开策略会把已认证的会话接回可交互 console：即使开始时锁屏，结束后也没有恢复原锁态。正式产品必须设计并验证本机重新认证、原锁态恢复、用户主动登录抢回、异常退出和断电恢复；不能把现有正常收尾称为完整安全策略。UAC 助手尚未接入这个 remote IDD 会话；之前独立 UAC 实验不替代本轮验收。动态远程分辨率/DPI、remote IDD 与客户端 viewport 的联动也仍未接入。

实验只更改 VM：连接期间暂禁用 RDP-Tcp listener、启用全局会话接入，结束恢复原配置。产品与用户 RDP 的交替使用尚需专门验收，当前不能把实验 wrapper 当作共存实现。宿主机 TermService、显示器模式和系统 DPI 没有改动。

官方接口依据：[增强快速重连属性](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-queryproperty)、[会话仲裁](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nn-wtsprotocol-iwrdsenhancedfastreconnectarbitrator)、[remote IDD](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx1.4-updates-for-remote-idds)、[WTSConnectSession](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw)。成功与失败的原始日志均保存在 `artifacts/session-demo-v11/guest-evidence/`。

### Rust 加载探针：2026-10-01

已实现一个只观察生命周期的 COM DLL `anyremote_rds_provider.dll`，固定 CLSID 为 `{81FF33AE-3817-461E-A535-2925BF119456}`。它提供 Factory、Manager、Listener，记录 Windows 调用入口；不实现 connection，也不调用 OnConnected。这个阶段只回答 Windows 能否加载我们的扩展并启动 listener，真实会话接管和输入必须留给后续有设备后端的验证。

`crates/rds-provider/src/lib.rs` 使用 SDK 的 vtable 类型实现 ABI，显式处理空指针、失败输出清零、引用释放和 panic 边界。Listener 保留 callback 引用，StopListen 或销毁时释放；DLL 同时统计活跃对象及 LockServer，便于核实何时可卸载。日志固定写入 DLL 相邻的 `logs/provider-events-{pid}.jsonl`，仅含回调名、对象编号、PID、时间和必要数值；每进程限制 4096 条/1 MiB，不读取或记录凭据。DllMain 只保存模块句柄，日志 IO 在后续回调中发生。

初版完成了两轮独立 DLL 检查。以下保留第二轮历史构建证据，路径为 `artifacts/rds-provider-smoke-20261001-02/`；该版 `GetSettings(level 1)` 尚返回 `E_NOTIMPL`：

- 子进程 PID 50864，自然退出 0，外层观察耗时约 25 ms；这不是远程交互性能指标。
- 30 项跨 DLL COM 接口检查通过，包括错误接口/聚合拒绝、输出清零、对象身份、callback 保留与释放、锁计数和最终可卸载状态。
- 写出并解析 19 条 provider 日志，核对 PID 及 Initialize/CreateListener/StartListen/StopListen/Uninitialize 等预期事件。
- 本轮是自有宿主模拟 TermService 回调；`termservice_loading_tested=false`。没有注册 COM、重启服务或创建会话。
- DLL SHA-256：`6f3225628797c31b1c0b971c938ad3ea68e96ba3bd8dcb04210c085165b591bc`。
- 工作区 20 项测试、Clippy `-D warnings` 及 DLL/二进制构建通过。

第二轮 VM 系统实验中，新 TermService 宿主 PID 4568 在注册项完整存在的观察窗口内调用了 `GetSettings(level 1)`，随后释放 listener，未观察到 `StartListen`。这证明系统已到达设置查询；旧版 `E_NOTIMPL` 当时是需要消除的变量。新版 S_OK 及下述策略 A/B 已完成，不能将旧返回值视为唯一阻断原因。

新版 `GetSettings(level 1)` 返回 `S_OK`，设置外层级别为 1、`MaxProtocolListenerConnectionCount=1`，并交付有效的 self-relative 安全描述符。其受保护 DACL 明确只允许 SYSTEM 和 Administrators；没有把空描述符或空 DACL 当作未经确认的默认值。转换 API 分配的原缓冲区以 `LocalFree` 释放，复制后的输出用 `CoTaskMemAlloc` 分配，由调用方以 `CoTaskMemFree` 释放，listener 销毁不回收这份输出。不支持的级别返回 `E_INVALIDARG` 并清零输出；新增 `Listener.GetSettings.Result` 日志记录原始 HRESULT。[安全描述符转换与释放](https://learn.microsoft.com/en-us/windows/win32/api/sddl/nf-sddl-convertstringsecuritydescriptortosecuritydescriptorw)、[COM 输出内存所有权规则](https://learn.microsoft.com/en-us/windows/win32/com/memory-management-rules)

新版的本地验证证据在 `artifacts/rds-settings-smoke-20261001T090747Z-b9450ab3/summary.json`：

- 子进程 PID 52296，自然退出 0；43 项跨 DLL 检查和 24 条 provider 日志核验通过。新增检查覆盖描述符有效性、self-relative/受保护标志、非空 DACL 的两条授权、重复调用独立分配，以及 listener 释放后输出仍有效。
- 工作区 21 项测试、Clippy `-D warnings`、格式检查及 DLL/二进制构建通过。
- DLL SHA-256：`525e3a24094512fbbdd503be01394fe19e5a8605202fe82d4ae08fa4c1bbe4d9`。
- 这仍是隔离子进程内的原生 COM ABI 检查，`termservice_loading_tested=false`。其中的 `StartListen` 由自有宿主调用，不能记作新版 DLL 已被真实 TermService 接受；本次本地验证没有注册 COM、重启服务或创建连接/会话。

Rust 生成的导出表会使 MSVC 对两个标准 COM 入口产生 LNK4104，涉及未使用的 import library。该 crate 的 `build.rs` 只为 MSVC cdylib 限定忽略此编号；仍以 COM/GetProcAddress 动态加载，其他编译和链接告警保持启用。[微软 LNK4104 说明](https://learn.microsoft.com/en-us/cpp/error-messages/tool-errors/linker-tools-warning-lnk4104)

系统加载工具 `scripts/Invoke-RdsProviderProbe.ps1` 已在专用客机执行：在受保护 ProgramData 目录暂存指定哈希的 DLL，创建独立 CLSID 和 `WinStations\AnyRemoteProbe`，重启 TermService，观察 60 秒，撤销两项注册，再次重启并检查已观测宿主是否卸载 DLL。它拒绝覆盖已有键，本身不修改 RDP-Tcp；下面的策略 A/B 由独立、已授权的客机脚本临时设置并恢复策略。重启会影响服务及依赖，因此仍要求原生 console 和其他活动连接检查，主机 TermService 实验未执行。

本机 TermService 使用 NetworkService 且启用服务 SID。暂存目录给 `NT SERVICE\TermService` 读取执行权限，仅日志子目录允许写入，DLL 本身由 SYSTEM/Administrators 控制。脚本保留受保护原件、manifest 和恢复入口；正常错误进入 finally 清理，强制终止脚本后可能需要手动恢复。模块枚举失败或 DLL 仍加载时保留文件并报告未确认，不以删除文件代替卸载证明。

实际系统实验的成功标准是 **TermService 宿主 PID 的真实回调日志**。加载 DLL、创建 listener、开始监听分别记作独立阶段；未看到回调不能直接宣布 Windows Pro 不支持，需要继续排查注册、COM 加载和策略。官方 WTSCreateListener 只针对 RDP，不能用来冒充自定义协议的动态激活接口。[WTSCreateListener](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtscreatelistenerw)、[自定义协议启动流程](https://learn.microsoft.com/en-us/windows/win32/termserv/start-sequence)

恢复工具已通过 PowerShell AST、原生互操作声明的纯编译和缺少确认开关时的拒绝检查。`scripts/Test-RdsProviderRecovery.ps1` 的 **21 项替身测试通过**，覆盖 Stopped 恢复、依赖恢复、快速自动重启、Start 竞态、原进程退出证明、恢复模式和依赖服务配置恢复；这些测试没有调用真实服务、注册表或 WTS。真实系统结果另按下述客机证据判断。

服务等待逻辑修正了一个实测竞态：发出停止请求后，旧 PID 的 Uninitialize 与新 PID 的首个回调仅相隔约 58 ms，轮询未观察到 Stopped。这不是服务停止区间的精确测量，也不能据此排除崩溃或确定重启原因。现在既可接受确实观察到 Stopped，也可在持有的旧进程句柄已确认退出、服务已经 Running 且 PID 不同的情况下确认替换；不会只凭 PID 变化认定重启成功，已启动时也不重复 Start。manifest 使用原子替换，恢复前校验文件所有者、写权限及输出路径。`artifacts/rds-provider-system-plan-20261001-01.json` 保留的是早期主机执行计划及当时文件哈希；该主机计划未执行，不代表后续 VM 实验状态。

输入设备调研仍有一个独立缺口：`GetInputHandles` 要求设备 HANDLE，文档未给出可直接复用的自定义后端。Kbdclass/Mouclass 的 READ 契约会向系统输入线程交付 KEYBOARD_INPUT_DATA/MOUSE_INPUT_DATA，并要求等待、取消和清理；这提供了驱动探针方向，但不能证明实现这些请求就足以接入 RDS。下一阶段须记录系统实际设备请求，再核验目标会话 APP 的输入回执；VHFHANDLE、普通 HWND 或全局 SendInput 都不能直接视为该设备句柄的替代。[GetInputHandles](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-getinputhandles)、[Kbdclass READ](https://learn.microsoft.com/en-us/previous-versions/ff542213(v=vs.85))、[Mouclass READ](https://learn.microsoft.com/en-us/previous-versions/ff542215(v=vs.85))

### 转移到 Hyper-V 实验机：2026-10-01

本批实验已完成，主机 TermService 未改动。专用 `AnyRemote-Win11Pro-Lab` 的 VM ID 为 `027e6e7d-f556-4fe7-8f75-f117f18c4428`，配置为 Generation 2、4 vCPU、**4 GiB 固定内存**、128 GiB 动态 VHDX、Secure Boot、vTPM、无网络适配器。客机实测为 Windows 11 Pro / SKU 48 / build 26300，原生 **Session 2、active console、WTS protocol 0**。[最终状态](../artifacts/lab-validation-20261001-01/status.json)、[Doctor](../artifacts/lab-validation-20261001-01/vm-doctor.json)

安装使用微软提供的 build 26300.9457 英文 x64 ISO，SHA-256 为 `bd4307df32bc8af33b39ccecb1174aeb345386630f89a2b86c7a4e36b55ea650`；Doctor 本身不提供补丁版本号。主机 BCDBoot 遇到 `c0000035` collision 后，转至 guest WinPE 创建启动文件并成功进入 Windows；[修复日志](../artifacts/lab-validation-20261001-01/vm-boot-repair.txt)和[部署结果](../artifacts/lab-validation-20261001-01/vm-deployment.json)保留。早期 `lab-setup-plan-20261001-01.json` 是准备时的快照，不能代替当前执行状态。

**真实 Windows 11 Pro 已调用自定义 provider 的 StartListen。** 先前 [RDS 04](../artifacts/lab-validation-20261001-01/rds04-collected.json) 已正常完成 60 秒观察：TermService PID `2804 → 2732 → 8584`，`GetSettings` 返回 S_OK，但没有 StartListen；每次重启后 `UmRdpService` 的 Start=3 / delayed=false 和 Running 状态恢复，注册撤销、重启清理及 DLL 卸载均确认。这排除了仅凭一次异常退出解释未进入监听的情况，随后进行了以下策略对照。

A/B 使用**同一 DLL、同一 runner、同一客机**，每轮正常观察约 60 秒。DLL SHA-256 为 `525e3a24094512fbbdd503be01394fe19e5a8605202fe82d4ae08fa4c1bbe4d9`，runner 为 `12aef09fa18d6d073618fb3db5e6e4da25aba15c83ab8d7e302a642145620362`。RDP-Tcp 的 `fEnableWinStation` 两轮均为 0，只改变全局 `fDenyTSConnections`。[独立复核的 A/B 结论](../artifacts/lab-validation-20261001-01/rds-policy-assessment.json)、[完整原始证据](../artifacts/lab-validation-20261001-01/rds-policy-evidence/listener-policy-a29b8b4e41474e94a86ae966bcdaa711/)

| 条件 | 新 TermService PID | GetSettings | 真实回调 |
| --- | ---: | --- | --- |
| A：全局拒绝=1，RDP-Tcp 启用=0 | 6692 | S_OK | 没有 StartListen，随后释放 listener |
| B：全局拒绝=0，RDP-Tcp 启用=0 | 1580 | S_OK | StartListen **10:12:41.897 UTC**，StopListen **10:13:42.687 UTC**，间隔 **60.790 秒** |

B 的正式观察窗口为 10:12:42.306–10:13:42.647 UTC，整个观察窗口位于 StartListen 与 StopListen 之间；切换时旧 PID 7312 的短暂 Start/Stop 不用于代替新 PID 的完整窗口。**本次受控 A/B 显示，全局远程连接设置是当前 build 下该 listener 的启动条件**；这不是所有 Windows 版本的官方契约。DLL 仍是被动探针，没有网络监听、OnConnected、连接认证、会话接管、输入设备或显示驱动。期间的独立快照没有 TCP/3389 listener，但不是持续端口监控，也不能证明所有传输均未开放。

两轮均无执行或清理错误，注册撤销和已观察宿主的 DLL 卸载已核验。全局拒绝恢复为 **1**，RDP-Tcp 启用值恢复为 **1**，额外策略项保持不存在。导出的 [A/B ZIP](../artifacts/lab-validation-20261001-01/rds-policy-evidence.zip) SHA-256 为 `67da5080d123bbfa9f196fee33e68e2e642d5c9a4059a4a89da3844da33affb3`。

早期失败保留用于解释实验改进：RDS 01 的 PowerShell `File.Replace` 空路径绑定错误使观察提前结束，现已改用真正的 null；RDS 02 的快速服务替换被旧等待逻辑误判超时，现以真实 Stopped 或“旧进程句柄确认退出＋新 PID Running”验收，并恢复依赖服务。两轮 callbacks、结果和 observer 均已完整导出；RDS 02 的 `GetSettings=E_NOTIMPL` 与新版 S_OK 分开记录，不能用旧失败否定后续 A/B 的正向回调。

客机 [UAC 取消 02](../artifacts/lab-validation-20261001-01/uac02-result.json)和[批准 03](../artifacts/lab-validation-20261001-01/uac03-result.json)均通过，`helper_control_verified`、`outcome_verified` 为 true。取消端实际观测原生 1223；批准端 PID **5044** 与独立诊断一致，记录 elevated/full/high IL、Session 2 / Default / protocol 0，退出码 0。初始取消截图使用 GDI 回退，展开及批准截图使用 DXGI。活跃目标 UAC 期间未使用人手或 Hyper-V 输入。首次 UAC 的前台未就绪竞态已由有界只读观测修复，11 项 UAC 二进制测试通过；详情、截图及清理见 [UAC 实验](uac-control.md)。

宿主机管理共实际使用 **7 次 UAC**；第七次在用户确认时机后，于 09:29:12 UTC 启动修复后的 controller，run ID `0b1fd00f-3142-4b5c-abdc-cc8f04aa52a2`、PID 63232。它已在本批完成真实客机读取、部署和证据导出。旧版持久 PSDirect 请求挂起会结束整个控制器；新版将每条 guest 请求放在独立进程、新会话内，超时只终止该 worker 并返回 unknown，不自动重试。7 项隔离回归证明超时后仍可处理下一条模拟 UI 请求和新 guest 请求。请求仍串行，未变成并发 UI 通道；清理不能确认时只停用后续 guest worker。[控制器回归](../artifacts/controller-isolation-20261001-01/result.json)

长时间客机实验由固定 Interactive 计划任务承载，管理/RDS/UAC 编排使用 Highest，fixture 和 UAC 发起器使用 Limited；不依赖普通 Start-Process 在 PSDirect 会话结束后继续存活。`Start-LabUacTask.ps1` 已部署并用于上述两轮，限定专用账户、固定脚本/哈希及 ACL，无自动触发或重试，六分钟上限，结果核验后删除确切任务。PowerShell Direct 管理及基础控制台不冒充待测协议，VMConnect Enhanced Session 使用 RDP，未用于本轮会话证据。[PowerShell Direct](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/powershell-direct)、[Enhanced Session](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/enhanced-session-mode)

主机虚拟键盘仅用于已授权的客机状态建立和正常账户登录，不能作为 AnyRemote 输入成功的证据。专用凭据独立于真实用户账户，首次 AutoLogon 已清理；脚本只在所启动的进程使用 ExecutionPolicy Bypass。缩略图本次比 RGB565 预期多 4 字节，偏移 4 的诊断转换可读，但未找到官方布局契约，仍保留原始数据，不将其计为 AnyRemote 采集实现。

[10:17:33 UTC 的最终客机检查](../artifacts/lab-validation-20261001-01/final-guest-cleanup.json)确认 TermService/UmRdpService 均 Manual/Running，Um Start=3、DelayedAutoStart 不存在（默认 false）；COM/listener 注册不存在，provider 模块、UAC 服务和进程为空，策略测试任务已移除，仅保留初始化的 Doctor/Fixture/RdsProbe Ready 任务。UAC 策略保持 **1/5/1**，全局拒绝/RDP-Tcp 启用恢复 **1/1**，Session 2 仍 Active，快照无 TCP/3389 listener。服务恢复的 **21 项替身测试**与这些真实清理证据分别记录。

VM 已于 **10:19:12 UTC 确认状态为 Saved**，释放 4 GiB 运行内存并保留现场，未删除 VM 或磁盘。控制器于 **10:19:35 UTC** 正常 quit，自有 PID 63232/63356 均已退出。[VM 最终状态](../artifacts/lab-validation-20261001-01/vm-final-status.json)、[批次最终状态](../artifacts/lab-validation-20261001-01/status.json)

后续只需围绕剩余门槛设计新批次：实现认证和连接、原会话选择、输入/显示设备后端，再以同 PID/HWND、APP 回执和像素确认验证锁屏远程交互及本机接回。无显示器和凭据输入型 UAC 仍单独验收；VM 的虚拟显卡结果不能代替物理 GPU/显示拓扑。部署脚本拒绝覆盖现有文件，恢复后先检查已部署状态，不能直接重跑初始化。

## 单 APP 客户端 v2：鼠标、文本和 IME 验证（2026-10-01）

自研 Windows 客户端与客机 APP host 已通过 Hyper-V Socket 打通单窗口 WGC 画面、鼠标移动/点击、按键和 Unicode 文本。目标换为带原生多行 EDIT 的 `anyremote-text-fixture`，保留 Windows 默认文字与 IME 处理。该批次运行在已解锁的 Default 桌面，使用原生 `SendInput`；Hyper-V Socket 只承担这台无网卡实验机与主机之间的通道，未验证互联网传输或锁屏 APP 输入。

### 自动验证：Unicode 文本实际进入原生 EDIT

[exercise-04](../artifacts/app-demo-20261001-02/exercise-04/exercise.json) 共发送 **19 个事件**：1 次点击、2 次鼠标移动、15 个 UTF-16 文本单元和 1 次 Backspace，全部得到接受回执。仅凭回执不足以证明 APP 收到输入；随后独立读取的 [fixture 状态](../artifacts/app-demo-20261001-02/fixture-after-exercise-exact.json) 确认原生 EDIT 的实际内容为 **`AnyRemote 中文输入`**，UTF-16 数组完全一致，`change_count=16`，选区起止均为 14。期间目标保持 PID **1100**、主窗 HWND **394018**、EDIT HWND **262966**；WGC 客户区为 **744×481**。测试包含删除最后一个汉字再重新输入，最终内容和编辑计数同时吻合。

鼠标从 EDIT 移至按钮区域再返回时，客机回传的标准指针形状出现 **I-beam → Arrow → I-beam**。原生插入光标由父窗口客户区坐标 `(19,79)` 移至 `(196,79)`，尺寸为 1×25；最终状态也记录了对应 EDIT 插入位置。这里验证的是客机指针/插入光标元数据及传输结果，不能据此宣布本地 IME 候选框已经正确显示。此次脚本没有点击 Clear 按钮，`click_count=0`，也没有验证拖拽选区。

早期 [exercise-03](../artifacts/app-demo-20261001-02/exercise-03/exercise.json) 的点击被拒绝：命中窗口仍是旧蓝色 fixture（PID 10000、HWND 590564），日志中的 `foreground_request=false`。停止该旧测试窗口后，[状态快照](../artifacts/app-demo-20261001-02/old-fixture-stop.json) 确认文本窗口位于前台，随后 exercise-04 通过。这证明了当前遮挡检查能拒绝错误目标，以及前台文本窗口可操作；**一般后台 APP 的激活与遮挡处理尚未解决**，不能把移除实验遮挡当作通用激活方案。

### 本地中文 IME：用户已完成真实操作确认

上述自动测试明确记录 **`local_ime_exercised=false`**：脚本直接发送 Unicode 单元，没有在客户端键入拼音、选择候选或触发真实输入法组合。随后用户在客户端实际使用中文输入法并确认可用。[用户确认时的客户端状态](../artifacts/app-demo-20261001-02/viewer-status-user-confirmed.json) 记录 **12 次组合开始、11 次提交、26 个已提交 UTF-16 单元**，`composing=false`，`input_rejected=0`、`input_dropped=0`，目标仍是 PID 1100 / HWND 394018。由此可以把本次本地中文 IME 基本操作记为通过；这项结论来自用户实际操作及 IMM32 提交记录，不能归到先前自动 Unicode 脚本名下。该状态文件不保存提交文本，26 个单元也不能单独证明每个字符的内容。

客户端已接入 IMM32 的组合开始、提交和结束消息；组合期间将导航键留给本地输入法，提交后再将结果发给远端。候选框位置按远端插入光标、客户端画面留边和缩放换算为本地客户区坐标；远端未提供插入光标时退回最近点击位置。完整结果会移除默认处理中的结果标志，避免重复提交；独立 `WM_IME_CHAR` 路径曾误吞连续相同字符，现已修复并增加回归检查。这些实现和回归检查解释了当前路径；用户本次确认不覆盖全部输入法、DPI/缩放组合或自绘编辑器。[微软结果消息示例](https://github.com/microsoft/Windows-classic-samples/blob/main/Samples/Win7Samples/winui/input/tsf/tsfapps/tsfpad-step1/TextInputCtrl.cpp)、[候选框坐标](https://learn.microsoft.com/en-us/windows/win32/api/imm/ns-imm-candidateform)

当前范围还有以下限制：

- IME 提交在本地整体入队，但在线路上仍按 UTF-16 单元分批发送；队列事件有两秒期限，长提交、慢连接或中途失焦可能只送达一部分，没有完整提交的事务保证。
- 指针只传标准系统形状；自定义形状及隐藏/缺失指针在客户端降级为箭头。离开客户端会丢弃尚未发送的移动，但不会把客机指针移出原控件，因此远端悬停状态可能持续。
- v2 支持移动、完整左键点击和受限按键；分开的按下/释放与拖拽证据见下方 v3。右键、滚轮和组合快捷键仍未覆盖。原生 EDIT 的插入光标可观测，不代表所有自绘编辑器都暴露相同信息。
- 静态 APP 暂无新 WGC 帧时，客户端保留上一幅图像并依赖有效响应确认连接存活；锁屏、UAC 等明确暂停状态仍清空图像和输入资格。此行为没有扩大锁屏输入权限。

## 单 APP 客户端 v3：重绘、按压与取消（2026-10-01）

用户指出画面闪烁、Clear 按钮缺少按压效果。v3 分别修改了客户端绘制和鼠标事件生命周期：APP 图像、背景和状态栏先绘制到离屏位图，再一次 `BitBlt` 呈现；只有图像变化才刷新整幅客户区，状态变化只刷新底栏，并将“正在传输”和“等待静态窗口新帧”合为稳定的显示状态。局部绘制不会把尚未显示的新图像标记为已呈现，避免状态栏刷新与新帧并发时漏画。**这些修改已完成构建和代码检查，用户随后确认闪烁和按钮按压反馈两个问题都已消失。** 视觉验收来自用户实际操作，独立于下面的自动截图与状态检查。

鼠标现在发送独立的 `LeftDown`、`Move`、`LeftUp`，客户端在按下/释放边界结束当前事件批次，防止一次请求把完整按压状态合并掉。客机先排空输入前已有的 WGC 帧，再注入该批输入并取后续画面，避免把新产生的按压帧当成旧帧丢弃。客户端保留释放和取消的队列空间；失焦、失去捕获、断连或目标身份/尺寸失效时进入取消流程。主机只清理自己成功注入的按下状态，在目标原生控件仍持有鼠标捕获时先请求 `WM_CANCELMODE`，再配对释放，避免清理时意外执行按钮操作。安全桌面期间延后清理并阻止新连接接管；到期仍未清理会记录 pending/error 并报错。这部分是实现边界，本轮实际取消试验均在已解锁 Default 桌面。

### 原生按钮按住、释放和取消的独立证据

本批目标为 PID **7428**、主窗 HWND **721644**、原生 Clear 按钮 HWND **328502**，客户区仍为 **744×481**。fixture 保留默认 Win32 控件行为，只增加名义间隔 20ms 的 `BM_GETSTATE` 观察，记录 pressed/focus/hot、捕获窗口、左键状态和按压状态转换。WM_TIMER 实际调度间隔可能更长，以下持续时间是采样观察值，不是精确输入延迟。

| 场景 | 协议及独立 APP 结果 | 证据 |
| --- | --- | --- |
| 按住 Clear 后释放 | 5 个事件全部接受；按住期间 25 次样本为 pressed，最长观察持续 784ms；释放后文字清空、`click_count=1`，pressed/left-button-down 均 false，capture=0 | [按压脚本结果](../artifacts/app-demo-20261001-03/exercise-20261001T124500635Z-377722e4/exercise.json)、[fixture 状态](../artifacts/app-demo-20261001-03/fixture-after-press.json) |
| 按下、移出按钮、显式取消 | `LeftDown → Move → CancelPointer` 全部接受；`click_count` 保持 1，pressed/left-button-down 均 false，capture=0 | [取消脚本结果](../artifacts/app-demo-20261001-03/exercise-20261001T124729182Z-66ef2e41/exercise.json)、[fixture 状态](../artifacts/app-demo-20261001-03/fixture-after-cancel.json) |
| 按住按钮后断开连接 | 脚本只发送 `LeftDown`；连接结束后 `click_count` 仍为 1，pressed/left-button-down 均 false，capture=0，证明本次断连清理未误触发 Clear | [断连脚本结果](../artifacts/app-demo-20261001-03/exercise-20261001T124804898Z-8f12a706/exercise.json)、[fixture 状态](../artifacts/app-demo-20261001-03/fixture-after-disconnect.json) |
| 无额外停顿的点击和 EDIT 拖拽 | 10 个事件全部接受；Clear 的 `click_count` 从 1 增至 2，输入 `Drag` 后按下并移动，原生选区最终为 `[0,4]`；结束时按键与捕获均已释放 | [点击/拖拽脚本结果](../artifacts/app-demo-20261001-03/exercise-20261001T124917793Z-ad88a9b4/exercise.json)、[fixture 状态](../artifacts/app-demo-20261001-03/fixture-after-quick-drag.json) |

第一项的 [按下帧](../artifacts/app-demo-20261001-03/exercise-20261001T124500635Z-377722e4/event-004.png) 显示原生按钮按压外观，文字 `A` 仍在、Clear clicks 为 0；[释放帧](../artifacts/app-demo-20261001-03/exercise-20261001T124500635Z-377722e4/event-005.png) 显示按钮恢复、文本清空且点击数为 1。它与独立 `BM_GETSTATE` 记录一致，证明这次实际捕获到了持续按住状态。最后一项 `pause_ms=0` 只表示脚本不额外等待，各事件仍等待请求/响应；不能据此报告零延迟点击或拖拽性能。

持续按压试验使用先前 3A host；显式取消、断连和点击/拖拽使用[最终 host 构建](../artifacts/app-demo-20261001-03/host-launch-final.json)，SHA-256 为 `661FCC695F1115CDEA6BA0157F92DCABA55FE85CF1F0D94A233013678C6D42D8`。对应 [v3 客户端构建](../artifacts/app-demo-20261001-03/client-launch-20261001T124917793Z-ad88a9b4.json) SHA-256 为 `3012EBAAFF09763C0771FA5298C27194415CFA861ADFA9254A1288B934154DC3`。本轮工作区 **76 项测试、格式检查、Clippy `-D warnings` 均通过**。所有上述脚本仍记录 `local_ime_exercised=false`；真人 IME 的正向证据来自上一节的独立操作，v3 鼠标结果不重复计作输入法验收。

## 单 APP 客户端 v4：字体匹配与本地组词绘制（2026-10-01）

用户要求保留自己的输入法候选栏，改善正文附近的组词字体。v4 把字体信息加入画面响应，客户端通过 `ImmSetCompositionFontW` 设置组合字体，并在既有离屏画面上绘制组词文字、选词状态、下划线及插入光标。`WM_IME_SETCONTEXT` 只清除 `ISC_SHOWUICOMPOSITIONWINDOW`，原生候选 UI 标志仍交给 Windows；候选栏的位置继续跟随本地组词插入点。[组合字体 API](https://learn.microsoft.com/en-us/windows/win32/api/imm/nf-imm-immsetcompositionfontw)、[自绘组合窗口约定](https://learn.microsoft.com/en-us/windows/win32/intl/wm-ime-setcontext)

远端通过 UI Automation 查询当前输入位置的字体名、点数、字重、斜体及前景/背景色，再将点数转换为远端物理像素 EM。查询在独立 MTA 线程执行，连接和事务超时均设为 100ms；焦点或原生 caret 位置改变会使缓存失效。提供器缺失、混合格式、密码控件或查询失效时返回未知，客户端明确记录近似回退。没有从外部进程解引用 `HFONT`，也没有把 caret 行高当作字体 EM。[UIA 字体属性及单位](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-textattribute-ids)

客机仍使用 v3 原 APP：PID **7428**、HWND **721644**。只读采样器不发送输入，第二次响应已获取 **Segoe UI、18.666666 像素 EM、weight 400、非斜体、黑字白底**。客户端在原尺寸下取整为 19 像素，与 fixture 创建字体时的 `lfHeight=-19` 相符；caret 高度为 25 像素，是另一项指标。点数由 UIA 提供器近似，因此这里不声称获得了字体的完整原始参数。[实际字体响应](../artifacts/app-demo-20261001-04/text-style-probe-live/text-style-probe.json)

组词读取区分 IMM 返回的字节数、UTF-16 位置及 clause 数组；处理属性/光标更新、同一消息中的提交与下一段组词，防止拆开代理对。提交、取消、失焦、断连或改变远端目标时清除本地文字层；点击同一窗口的新位置也会取消旧组合。新绘制仍进入 v3 双缓冲，不另建闪烁的覆盖窗口。

离屏预览已检查 1.0 和 1.5 倍缩放，所选字体均为 Segoe UI，没有字体替换。它只证明绘制与测量路径，不计为实际 IME 或候选栏验收。[预览图](../artifacts/app-demo-20261001-04/ime-style-preview/ime-style-preview.png)、[预览测量结果](../artifacts/app-demo-20261001-04/ime-style-preview/ime-style-preview.json)

用户随后实际使用新版输入法并反馈“好像没有问题”，同时指出 Ctrl+A 不能用。确认时已记录 9 次 IME 提交、43 个 UTF-16 单元，输入拒绝与丢弃均为 0；`ImmSetCompositionFontW` 成功，读回为 Segoe UI、`lfHeight=-18`、weight 400，与当时画面缩放后的字号一致。此处的外观验收来自用户操作；离屏预览和提交计数各自只提供对应部分的证据。[用户确认状态](../artifacts/app-demo-20261001-04/viewer-status-user-confirmed.json)、[实验状态](../artifacts/app-demo-20261001-04/status.json) 工作区格式、Clippy 和 102 次测试执行通过；其中共享模块在不同二进制中会重复执行。最终字体诊断字段调整后另通过 36 项客户端测试及全目标 Clippy。

当前仍有明确边界：基线由本地字体度量估算；字体缺失或应用不提供格式时只能近似；组词层按单行裁切，不负责远端正文的换行与后续文字重排，也尚未覆盖复杂脚本的完整 shaping。Ctrl/Shift 编辑快捷键尚未包含在 v4，继续按用户反馈处理。

### Edge 输入法位置补测（2026-10-03）

用户确认窗口最大化、最小化、还原正常后，报告反复点击输入框时，拼音与候选栏出现在不同位置。截图中的插入光标位于正文行尾，但客户端状态为 `caret=null`，组合锚点为 `(624,457)`。源码确认这是旧回退逻辑使用了最后一次点击坐标。点击空白处与文字实际插入位置并不相同；这一原因不依赖用户是否通过 RDP 使用主机。本轮没有修改 RDP 或主机显示设置。

同一 Edge 窗口的 `GetGUIThreadInfo` 不提供原生 caret HWND，但 `AccessibleObjectFromWindow(OBJID_CARET)` 返回可见的 MSAA caret。独立探针读取物理屏幕矩形 `(640,244,1,58)`，减去 APP 客户区原点 `(70,28)` 后为 `(570,216,1,58)`，与行尾一致。[IAccessible::accLocation 的物理坐标约定](https://learn.microsoft.com/en-us/windows/win32/api/oleacc/nf-oleacc-iaccessible-acclocation) · [Chromium caret 实现](https://chromium.googlesource.com/chromium/src/+/c3772d7f288270cfb7ae671aa773f1fe68fed93a/ui/accessibility/platform/ax_system_caret_win.cc)

现在保留原生 caret 读取，并在已有辅助功能工作线程中补充 MSAA 路径。查询与结果应用校验焦点、选定窗口身份、物理客户区、DPI 和请求代际；隐藏、越界及过期结果不会作为新位置。字体查询失败不影响独立读取到的 caret。客户端移除了点击坐标回退；组合期间暂时缺少元数据时，保留已知位置和字体，新的有效 caret 仍会更新位置，以支持一次组合内提交后继续组词。布局改变、失焦、取消和结束会清除组合缓存。候选栏继续由本机输入法显示，没有新增计时器或轮询。

UIA 字体校验还修正了 Chromium 的窗口结构差异：它的原生焦点在顶层 HWND，而 UIA 文本元素由该窗口的 `Chrome_RenderWidgetHostHWND` 子窗口承载。现在核验该 HWND 属于选定 APP，而非要求二者完全相同；仍拒绝其他 APP 或其他顶层窗口。实测得到 Segoe UI 的 22/33/44 像素 EM，分别对应 96/144/192 DPI。

证据在 `artifacts/ime-caret-20261003/`。`caret-before.json` 为独立接口读取；`caret-second/report.json` 验证三处点击及 Home/End；`dpi-first/report.json` 验证三个 DPI 的真实 caret 与字体；`gui-complete/ime-report.json` 的 11 项检查覆盖普通/最大化/还原下的三个点击位置，以及组合期间新的行首/行尾位置继续更新。GUI 自动检查在主机隐藏桌面运行，不切换用户桌面，使用合成的组合开始/结束通知，未自动操作用户的系统候选栏。因此真实 IME 组词、候选栏最终外观及 RDP 重连后动态 DPI 变化仍需手动确认。全量 383 次测试执行通过；组合缓存最终调整后另通过客户端 75 项测试及 Clippy。正常断连、原窗口与 DPI 恢复见 `restoration.json`。

缺少原生和 MSAA caret 的 APP 仍只有固定位置回退，状态明确记录 `fallback_no_caret`；这不是任意自绘输入控件的兼容性承诺。首轮探针错误假定点击文本左下方也一定把光标移到行尾，实际 Edge 按横坐标定位到行内；首轮 GUI 检查又把最大化后的标题栏高度当成普通高度。保留这两次失败记录，修正断言后验证实际位置，未修改 APP 行为来满足错误预期。

## 原始键盘事件与状态管理（v6，2026-10-01）

用户要求尽量保留原始输入，提高通用性。GUI 的键盘主路径改为转发窗口收到的 `WM_KEYDOWN/UP`、`WM_SYSKEYDOWN/UP` 信息：扫描码、E0 扩展位、左右修饰键、虚拟键、初次/重复按下和重复次数。远端优先使用 `KEYEVENTF_SCANCODE`，由 Windows 和目标 APP 解释组合。普通物理按键不再同时发送 `WM_CHAR` 文本；本机 IME 仍保留候选栏和组词，提交后发送 Unicode。这里的原始信息指窗口键盘事件，尚不是 Raw Input/HID 设备数据；Pause 的 E1 序列在窗口消息里不完整，采用明确的 VK 回退。[窗口按键信息](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-keydown)、[扫描码注入](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-keybdinput)

状态协议采用以下约束：

- 每个连接独立持有输入状态。建立连接后先清理并确认一个新的 epoch；每次失焦、目标变化、进入本机组词或队列失效也会结束旧 epoch。
- 服务端只记录实际注入成功的 DOWN。重复按下不增加持有次数；无对应 DOWN 的 UP 不能释放其他来源的键。旧 epoch 事件无权改变当前状态。
- 每次响应返回处理该请求后仍持有的键。客户端按发出这一批时的预期状态核对，不能拿后来排队的状态比较较早的回执。
- 队列溢出、过期、拒绝或状态不一致时清理并重新确认，既有按住状态不会被自动重建；用户要先松开，再重新按下。被阻挡与重置清除的事件单独计数。
- 断连、读超时、焦点变化、协议错误和部分注入失败会释放本连接的按键。安全桌面期间不跨桌面注入清理事件；未完成清理时阻止后续输入和新连接。

初次 DOWN 的冲突检查使用目标线程布局，将扫描码映射为客机 VK，再读取该键是否已按住。重新聚焦时，客户端只记录已有按键作为暂时阻挡，并单向清除已确认松开的旧记录；不会通过焦点快照合成新的远端 DOWN。`SendInput` 不会自动重置键盘状态，因此这些约束需要程序显式维护。[SendInput 的状态与顺序约定](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)

另一个独立原因来自演示 APP：旧的普通多行 EDIT 直接接收 Hyper-V 原生 Ctrl+A 后，`NativeCheck` 的选区仍为 `[11,11]`。演示 APP 已加入自身的标准“全选”命令，更新后同样的原生对照得到 `[0,11]`；远程协议不识别这个命令。[旧 EDIT 对照](../artifacts/app-demo-20261001-06/native-ctrl-a-baseline.json)、[更新后的原生对照](../artifacts/app-demo-20261001-06/native-ctrl-a-updated-fixture-focused.json) 更新后的 fixture 为 PID **4608**、HWND **459568**，字体与几何保持一致，验证前文本恢复为空白。

端到端验证同时检查协议回执、原生 EDIT 的状态，以及在同一客机会话运行的独立 `GetAsyncKeyState` 观察器。后者只观察修饰键与实验用的 A/B/W，未采集文档或剪贴板文字，名义采样间隔 20ms，实际调度可能更慢。

| 操作 | 实际结果 |
|---|---|
| 原始左 Ctrl + A DOWN/UP | `Shortcut 中文` 的 11 个 UTF-16 单元全部选中，选区 `[0,11]`，正文未变。 |
| Ctrl+End 后 Shift+Left | 选区 `[10,11]`，正文未变。 |
| W 初次 DOWN、repeat_count=3、UP | 正文恰为四个 `w`；重复期间只持有一份 W 状态。 |
| 右 Ctrl DOWN/UP | 独立观察器记录 VK_RCONTROL=163 的按住与释放，区别于左 Ctrl=162。 |
| 左 Ctrl DOWN 后直接关闭连接 | 最后回执仍记录 Ctrl 按住；观察器随后记录释放，持有期间约 1.255 秒，退出后无残留键。 |
| 左 Ctrl DOWN 后保持连接但停止请求 | 服务端约 5 秒读超时并关闭流；独立观察器记录约 5.102 秒的实际持键区间，释放发生在测试客户端稍后主动丢弃 socket 之前。 |
| Reset2 后按住新右 Ctrl，再送 epoch1 的 A DOWN | 旧事件明确拒绝，回复仍为 epoch2、右 Ctrl 按住；断开后右 Ctrl 清理完成，正文保持为空。 |

[全选的原生选区](../artifacts/app-demo-20261001-06/after-select-all.json)、[Shift 选区](../artifacts/app-demo-20261001-06/after-shift-left.json)、[重复输入](../artifacts/app-demo-20261001-06/after-repeat.json)、[按住断连](../artifacts/app-demo-20261001-06/exercise-20261001T135436904Z-944bc8e0/exercise.json)、[超时脚本](../artifacts/app-demo-20261001-06/keyboard-timeout-observed.json)、[独立按键变化 1](../artifacts/app-demo-20261001-06/key-observation-1.jsonl)、[独立按键变化 2](../artifacts/app-demo-20261001-06/key-observation-2.jsonl)、[旧 epoch 拒绝](../artifacts/app-demo-20261001-06/exercise-20261001T140000512Z-1a6fbdbf/exercise.json)。最后一份脚本的 `success=false` 表示它按通用规则在预期拒绝处停止；此负向验证以最后一项 `accepted=false` 和保留的新 epoch 持键状态为判定依据。

工作区格式、Clippy `-D warnings` 和 **151 次测试执行**通过（共用模块在不同 binary/example 中重复执行）。最终客户端 SHA-256 为 `F0CB4834A64589837864831415CB025301131D55DFE407967D2E07891817C844`，host 为 `1EB65EC3954C1A8D89E61FC3D20594FF712FEC7277554571FD39E2310ABA3918`。最初的全选试验使用客户端 F586 构建；其后只修正 exercise 对最后一张图像与最后一次响应的记录区别，输入路径相同。临时键盘观察任务已停止并删除；演示 APP 与 host 继续运行。

用户随后明确确认普通文字、Ctrl+A、Shift 选择、中文 IME 提交，以及切走再切回窗口“这些操作都正常”。[确认时状态](../artifacts/app-demo-20261001-06/viewer-status-user-confirmed.json) 记录 182 个接受事件、5 次 IME 提交与 13 个 UTF-16 单元；拒绝、丢弃、被阻挡的 DOWN 和 reset 清除的排队事件均为 0，当前客户端/服务端都无持键并已同步。这是独立于 headless 脚本的实际 GUI 验证。用户另指出 IME 选词到画面更新仍有延迟，继续单独测量和改进该路径。

此方案仍有系统边界：Windows 的全局输入状态无法区分远程按住期间本机又按了同一个键；远端进程被强杀不等同于正常断连清理。普通窗口收不到的系统保留键、SAS 和非键盘消息型媒体命令也不在已证明范围内。按扫描码输入使用远端键盘布局；本轮没有实现布局与 CapsLock/NumLock 等切换状态的跨端同步。

## 事件驱动与完整字形延迟（v7，2026-10-01）

用户反馈 IME 选词后远端文字出现较慢，随后先建立可重复的整段文字基准，再改动调度路径。v6 原二进制、协议源码和依赖锁文件已保存在 `artifacts/app-demo-20261001-07/baseline-v6/`；基准使用同一个原生 EDIT 实例（PID **4608**、HWND **459568**）、744×481 客户区和 96 DPI。原有 `hello` 及选区 `[5,5]` 已由控制器备份，测量工具只在专用实验窗口操作，恢复由控制器负责。

v7 的输入和画面使用独立消息：`Ack` 只确认对应序号的输入及持键状态，`Update` 主动推送图像和光标等元数据；图像的序号不能代替输入确认。WGC `FrameArrived` 唤醒捕获线程，Windows 窗口/桌面事件唤醒上下文检查，客户端以条件变量等待输入、以窗口消息通知绘制。移除了固定帧间隔、非鼠标输入后的固定等待，以及 UI 周期刷新。最新未发送图像可以合并，输入回执保持有序；静态窗口没有新帧时仍保留已显示内容。

连续 Unicode 单元经一次完整的桌面、进程、焦点和修饰键检查后，以一次 SendInput 提交相邻 DOWN/UP 对。部分注入只接受完整的单元对，未配对 DOWN 单独保留到清理成功；后续输入不自动重放。持有按键或鼠标时客户端每秒发送存活请求，服务端在 5 秒无请求后释放连接拥有的输入；空闲连接不靠周期心跳推进。ACK 超时、实验总时限等必要截止时间仍存在。“事件驱动”不表示取消这些故障处理时限。

基准每次先通过原始 Ctrl+A/Backspace 清空并核对空白像素，再在一个请求中发送 `Shortcut 中文` 的 **11 个 UTF-16 单元**。结束点是客户端收全第一张与完整文字模板一致的 BGRA 帧，使用 ROI `(19,79)-(140,104)`、忽略插入光标；仅收到 ACK、帧号变化或部分文字重绘都不算成功。计时使用客户端同一单调时钟，结束时间先于离线像素匹配和 PNG 保存；没有跨主客机时钟或 WGC 源时间戳相减。v7 接收服务端主动帧，不发送空请求轮询。

| 构建 | 成功样本 | 最小值 | 中位数 | p95 | 最大值 |
| --- | ---: | ---: | ---: | ---: | ---: |
| v6 原基线 | 30 | 156.20 ms | 160.19 ms | 174.86 ms | 188.83 ms |
| v7 最终 host | 30 | 31.14 ms | 34.63 ms | 47.24 ms | 47.29 ms |

[v6 逐次结果](../artifacts/app-demo-20261001-07/latency-v6/latency.json)、[v7 逐次结果](../artifacts/app-demo-20261001-07/latency-v7-final/latency.json)。v7 客机内部的注入处理耗时中位数为 **1.027 ms**，捕获读回与裁切为 **6.067 ms**；这些阶段只在客机自己的单调时钟内计算，不能据此把剩余时间全部归因于网络。[阶段记录](../artifacts/app-demo-20261001-07/latency-v7-final/stage-summary.json)

此结果覆盖整段 Unicode 发送到收到完整字形像素，**没有自动操作真实输入法候选栏，也没有测量 GUI 排队、实际绘制或显示器扫描输出**。本机 Hyper-V、原始 BGRA、小型原生 EDIT 的结果不能代表公网和通用 APP。fixture 仍会在文字变化时写自身诊断状态，这部分开销包含在上述整条路径中；v6 原 host 的诊断 IO 也作为原基线保留，因此数值反映这一轮整体改动，并非单独移除某一个定时器的收益。

GUI 诊断工具通过有源 PID/HWND 校验的本地诊断入口调用客户端真实 `queue_text`，用同一连接的原始键盘事件清空，每轮观察完成后结束图像记录。首轮在文字尚未完整的两帧之后丢失了第三张诊断图像，因此没有给出有效延迟；随后将诊断改为后台写原始 BGRA，状态快照单独合并，避免 PNG 编码挤占证据队列。工具按提交至首个完整图像之间的证据丢失量判定：该区间内缺失 trace 或图像会拒绝结论，区间外丢失不会否定已经完整记录的测量。

最终 GUI **10 轮全部通过**，从 `queue_text` 入口到完整字形图像所在的完整 APP 视口 BitBlt 返回，最小 **35.142 ms**、中位数 **38.941 ms**、p95/最大 **55.936 ms**。本地排队耗时为 0.044–0.076 ms，收帧到完成该帧绘制为 0.976–1.414 ms；每轮都验证完整字形并有零丢失的区间证据。清空后的空白帧也逐轮验证，最后停止本轮诊断捕获。[GUI 汇总与逐次时间](../artifacts/app-demo-20261001-07/latency-gui-final/latency.json)、[客户端原始 trace](../artifacts/app-demo-20261001-07/viewer-20261001T150311272Z-795f0eba/client-trace.jsonl)

这批 GUI 验证自动提交 Unicode，没有生成真人 IME 组词或选词；对应 IME 提交计数为 0。其终点是完成整张视口复制的 Win32 调用返回，未测量显示器扫描或光子延迟。输入到首个完整图像的内容判定仍是同一个模板，不能用 ACK 时延替代。报告中位数与 p95 使用排序样本的 nearest-rank 取值，小样本 p95 等于最大值。

最终 v7 host 另做了持键存活截止时间的回归：Ctrl 按下后保持连接但不再发送请求，即使仍收到主动 `Update`，约 **5005.52 ms** 后 socket 已被服务端关闭，早于测试端主动丢弃连接。[最终超时记录](../artifacts/app-demo-20261001-07/keyboard-timeout-final.json) 这份记录证明输入请求的存活检测没有被主动图像误续期。独立原生观察器同时记录左 Ctrl 按住约 **5.006 秒**后回到无按键状态，观察采样名义间隔为 20 ms，不能把该采样间隔当作精确释放耗时。[最终按键观察](../artifacts/app-demo-20261001-07/key-observation-final.jsonl)

另外确认了窗口越界与捕获的区别：APP 可被 WGC 完整捕获，但屏外像素不能直接通过系统鼠标点击。v7 在真实越界 Clear 点击时最小平移窗口，操作后在断连中恢复原位置；日志记录 `placement_adjusted` 与 `placement_restore: true`，恢复后外框重新为 `(522,129)-(1282,649)`，PID/HWND 保持不变。后续实验再次将窗口放回可操作区域。[点击与恢复证据](../artifacts/app-demo-20261001-07/offscreen-click-v7.json)、[恢复后几何及再次适配](../artifacts/app-demo-20261001-07/geometry-restored-then-fit.json)。这不代表任意 APP 尺寸与 DPI 可自由设置，方案及边界另见 [位置与 DPI 研究](window-placement-dpi.md)。

## 多窗口接入与 4K 顿挫调查（v16，2026-10-03）

演示已切换到 Release v16，独立窗口流已在真实 Edge Browser 中验证。隐藏桌面中的实际 GUI 客户端通过三点菜单选择“新建标签页”，核对远端标题变化，再打开跨进程的文件对话框、点击并用 Esc 关闭，最后核对持键清空并同步。独立菜单的像素检查覆盖了超出主窗口的部分；已有原生窗口测试覆盖本地承载窗口随主窗移动和独立关闭。子菜单的完整行为、任意第三方 APP 和最终流畅度仍不能据此宣称全部可用。[GUI 验证](../artifacts/full-edge-20261003/v16-isolated-gui/gui-tests.json)

自动脚本还观察到两种交界：Ctrl+O 打开模态窗口后发往根窗口的 Ctrl UP 可能被拒绝，随后所有权重置释放按键；对话框隐藏后立即点击主窗时，远端主窗可能尚未恢复 enabled，首击被拒绝。这些检查没有留下持键，但输入切换体验仍需改进。隐藏桌面脚本发送按键前必须通过实际客户端点击建立本地焦点，不能仅发送 WM_KEYDOWN 就认为用户已聚焦。

窗口发现由 WinEvent 的生命周期、位置、前台和菜单事件触发；每个可见辅助 HWND 单独使用 WGC。范围是选定 APP 的同进程窗口，以及明确归属于根窗口的跨进程窗口，最多 32 个。无明确 owner 关系的跨进程辅助窗口尚无自动归属规则。协议传输生命周期 ID、几何代次、相对物理坐标、前后顺序及激活属性；客户端用原生 owned popup 承载完整画面，不裁到主窗范围内。每窗分别合并最新待发送图像，输入 ACK 保留有序。

输入继续发送原始扫描码、按钮转换与 IME 文本，附带目标及几何代次；关闭、调整尺寸或 HWND 复用会撤销旧图像的输入资格。菜单保留 owner 的键盘焦点，模态对话框有独立输入上下文。关闭弹窗时只请求停止捕获，输入线程不等待该窗口的 GPU 读回；断连先释放输入，再等待工作线程退出。根窗口客户端区的裁切规则仍保留，传统非客户区菜单栏、右键和滚轮完整输入不在本轮新增支持范围内。

采样没有新增周期定时器：WGC `FrameArrived` 唤醒线程，最多取帧池中两个缓冲的最新一帧，丢弃旧帧后读回；输入处理、捕获和发送各在线程中进行。静态画面不主动轮询，客户端收到图像后以窗口消息触发绘制。必要的输入存活和失败截止时间与采样无关。

直接读取当前 v15 客户端日志，按图像尺寸分组，并只使用每张图像第一次绘制的时间：

| 图像尺寸 | 图像数 | 捕获工作段中位数 / p95 | 接收到首次绘制中位数 / p95 |
|---|---:|---:|---:|
| 1600×1000 | 37 | 21.15 / 26.10 ms | 2.76 / 3.97 ms |
| 3840×2064 | 401 | 104.93 / 131.98 ms | 26.63 / 29.67 ms |

4K 的发送队列等待中位数只有 0.030 ms。捕获工作段包含几何检查、GPU 读回和 CPU 裁切，不能全部归因于 GPU。输入 RTT 也不能替代画面延迟。数据来自用户操作，不是固定动画吞吐基准，未计入主机 RDP 到用户显示器这一段。[按尺寸统计](../artifacts/full-edge-20261003/live-v15-timing-by-size.json)

旧路径先 `Vec::resize(..., 0)` 清零整帧，再逐行覆盖全部像素。同一 VM 内 3840×2064 合成缓冲的 CPU 微基准，Debug 原路径中位数 78.864 ms，取消清零后 10.443 ms；Release 分别为 13.171 ms 和 10.487 ms。这解释了一处明显的可避免开销，不能代替端到端对比。[VM 复制基准](../artifacts/full-edge-20261003/guest-readback-copy.json)、[基准源码](../examples/readback_copy_bench.rs)

v16 已取消重复清零、在无需裁切时复用像素缓冲，并让客户端 GDI 位图/DC 随窗口尺寸复用。新增帧获取、GPU copy 提交、Map 等待、CPU 复制、裁切和绘制时长记录，并保留过期画面检查。隐藏桌面 GUI 操作的 71 张 1600×1000 根窗口图像，捕获工作段中位数 9.544 ms、p95 34.525 ms。最大化的 3840×1911 只有 6 张样本，中位数 36.972 ms、p95 129.214 ms；样本太少，尺寸和操作也不同，不能作为与 v15 的严格对照或流畅度承诺。[分阶段记录](../artifacts/full-edge-20261003/live-v16-capture-stages.json)

传输新增逐帧独立的 LZ4 无损压缩，不划算时发送原始 BGRA。独立块允许合并旧图像，不产生参考帧依赖；解码分配受验证尺寸和 64 MiB 单帧上限约束。`--raw-frames` 可用于对照。本机 Release 对实际 1600×1000 静态 Edge 图像的内存基准：6,400,000 字节变为 94,436 字节（含帧头），编码/解码中位数约 0.861/2.035 ms，逐字节还原通过。这不是视频压缩效果或网络延迟结论。[压缩结果](../artifacts/full-edge-20261003/codec-benchmark-1600.json)

后续优先验证 WGC texture → GPU 颜色转换 → 低延迟 H.264 → GPU 解码呈现，并比较文字边缘与颜色质量。Media Foundation 低延迟模式要求避免重排引入的样本延迟；D3D11 解码可通过 DXGI device manager 对接呈现。实际驱动参数、像素格式、队列深度和帧率仍需实测。[低延迟参数](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode)、[D3D11 解码接口](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation)

当前 VM 会话 2 的硬件 H.264 MFT 枚举成功，条目数为 0；显示设备是 Microsoft Hyper-V Video。这不排除其他编码 API，但不能假设主机 NVIDIA 编码器已提供给 VM。此前主机合成 H.264 实验见下一节，尚未接入 APP 实时链路。[VM 编码器清单](../artifacts/full-edge-20261003/guest-encoder-inventory.json)

演示脚本现在记录并校验与服务端配套的 Release 客户端路径和哈希，避免协议版本误配。产物目录是 `target/checkpoint-v16/release`；构建同时包含 host、client 和 window-agent DLL。完整测试、Clippy、格式检查已通过；本轮未自动提交或推送。

本轮发现断连后的清理停滞：旧连接记录输入已释放、窗口恢复交由会话控制器负责之后，没有返回接受下一个连接，新客户端停在连接中。尚未定位到具体 join 或 WinRT 调用，不能直接归因于捕获线程。再次独立核对 VM 无持键后，重启实验 host，并更新演示的恢复记录；新客户端已收到图像、视口匹配、按键同步且没有输入拒绝。重连清理问题仍未修复。[停滞现场线程状态](../artifacts/full-edge-20261003/v16-teardown-stall.json)

## 通用鼠标、透明弹窗与模态交接（v17，2026-10-03）

右键菜单缺失的首要原因是旧客户端只发送左键，未把右键交给远端。v17 补齐统一的五按钮、双向滚轮和按钮组合输入；窗口发现仍按原生进程/owner 关系处理，没有增加 Edge 专用菜单坐标或类名分支。客户端的每个辅助窗口改用 `UpdateLayeredWindow` 保留 WGC 的预乘 BGRA 透明度，因此透明边缘不再被当作黑色不透明矩形。合法的黑色像素保留，不使用色键去黑。[UpdateLayeredWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-updatelayeredwindow)

基础状态规则：

- 第一个按钮 DOWN 建立带唯一编号的手势，其余按钮在同一手势内独立按下和释放。服务端只拥有实际被 SendInput 接受的 DOWN；UP 失败保留所有权并继续尝试其他按钮。旧手势不能释放新手势。对已经取消的同一手势，迟到的 UP 幂等成功。
- 移动仍可合并，但按钮变化和滚轮是顺序屏障；水平/垂直方向和有符号原始滚轮 delta 直接传送，不换算为“滚几行”，也不等待凑够 120。布局失效可以丢弃新 DOWN，不能丢弃释放。
- 键盘所有权属于连接中的 APP 窗口集合。Ctrl+O 禁用原窗口、对话框取得焦点、Esc 销毁对话框及激活暂时为空的过程中保留待释放按键；新 DOWN 仍验证活窗口、enabled、前台和焦点。切换到无关 APP 或安全桌面继续触发原有保护。客户端窗口间焦点交接不自动补造 DOWN。
- 主窗口也传输原生 enabled 状态。模态窗口消失不等于原窗口已经恢复可交互；客户端在禁用期间不提交新的指针定位输入。原生状态事件驱动恢复，不添加固定等待。
- 客户端在发送首个 DOWN 前，用该事件的客户区坐标建立完整手势；不再把 `GetCursorPos` 成功作为后续 UP 能否找到手势的前提。IME 预编辑绘制到透明辅助窗口时，只把实际填充的文字背景区域恢复为不透明。
- 窗口恢复同时校验可见性。实验中曾出现原几何恢复成功而窗口隐藏的情况；恢复过程现在显式恢复连接前的可见状态，恢复脚本也检查五个鼠标按钮全部释放。

验证使用同一 Edge PID 8504 / HWND 5440778。自动输入只发生在 VM 或未切换到前台的隔离桌面，未占用主机鼠标键盘。

| 验证 | 结果与证据 |
| --- | --- |
| 实际 GUI 的左/右/中键和组合 | 浏览器 DOM 收到 trusted DOWN/UP；左右同时按住、先释放左键后右键的 buttons 状态与服务端一致。`artifacts/full-edge-20261003/v17-native-input-c/native-input-tests.json` |
| 两个侧键 | Edge 实际后退到原测试页、再前进到回执页；浏览器在 DOM 之前消费侧键，故用导航结果验收。证据同上 |
| 横向、纵向与小于一格的滚轮 | ±30、±120 分别经过实际客户端窗口消息与远端 SendInput；核对浏览器 trusted wheel 方向及 delta。证据同上 |
| 右键菜单、跨进程文件对话框 | 协议探针和实际 GUI 均验证创建、独立出图、Esc 关闭；GUI 最终记录无输入拒绝。`artifacts/input-foundations-20261003/menu-protocol-v17d/report.json`、`artifacts/full-edge-20261003/v17-remote-final/gui-tests.json` |
| 原生透明呈现 | 隐藏桌面测试实际调用 UpdateLayeredWindow；像素测试覆盖透明、半透明、纯黑、缩放及 IME 后清除。真实菜单记录透明像素与局部 alpha，实际 GUI 的辅助窗口记录 `alpha:true`，无呈现错误 |
| remote IDD、DPI、4K | 两轮 192 DPI 的右键菜单 → 文件对话框 → 4K 最大化 → 1600×1000 还原及重新连接通过。`artifacts/input-foundations-20261003/remote-cycle-1/`、`remote-cycle-2/` |
| 菜单仍存在时断开 | 实际 GUI 在菜单 ready 时关闭，下一客户端立即重新连接并收到图像。`remote-before-close-menu-final.json`、`remote-final-reconnect/report.json` |
| 回到本机 | 同一 Edge 实例恢复原位置、988×692 客户区、96 DPI、可见且 enabled；五个鼠标按钮及修饰键均释放。`restoration-final.json` |

本轮全量测试共 402 次执行通过（共享模块在不同目标重复运行），Clippy 无警告，Release 构建通过。原生测试 helper 和 HTML 回执页保存在 `scripts/LabIsolatedClient.ps1`、`scripts/Test-LabClientInput.ps1`、`tests/fixtures/input-receipt.html`。脚本读取状态文件事件，不以 sleep 等待页面或 ACK。

v16 的单次断连清理停滞仍未定位。本轮新增 transport / auxiliary capture / root capture 清理阶段记录，console 与 remote IDD 的复测全部完成清理，但这不足以宣布偶发停滞已修复。当前验证范围是该 Windows 11 Pro VM 和 Edge；任意第三方 APP、复杂窗口归属、透明边缘实际命中形状和 GPU 驱动故障隔离仍需扩展覆盖。媒体路径继续使用逐帧无损压缩，尚未接入实时 H.264 编解码。

## 编码与传输

本机枚举到 3 个 H.264 硬件 MFT 条目：1 个 NVIDIA、2 个 Intel Quick Sync，后两项友好名和 CLSID 相同。枚举条目数不等于不同物理编码设备数，也不能证明输出 profile、4:4:4、低延迟参数或 GPU texture 输入可用。

随后实际使用 **NVIDIA H.264 Encoder MFT** 完成了 320×240、NV12 4:2:0、Baseline、30fps 时间戳、目标 1Mbps 的编码。提交 60 帧，获得 60 个 H.264 样本，共 261,744 字节并完成 drain；首个访问单元包含 AUD/SPS/PPS/IDR。Microsoft H.264 解码器在关闭硬件加速的系统内存路径还原 60 帧，得到 60 个不同的活跃亮度区哈希。

这验证了该硬件 MFT 的实际编码和码流可解码性，没有软件编码回退。仅第一个 NVIDIA 候选实际运行，Intel 条目未测。动画哈希证明图像发生变化，不是原图逐像素比对，也不证明文字清晰度、颜色准确或帧顺序完全正确。此次合成帧按 NeedInput 请求批量提交，总耗时 538ms、首输出约 4ms；这些值不是实时编码或端到端延迟基准。WGC 图像尚未接入该编码器。

媒体协议第一候选仍是 WebRTC：视频通过 RTP/SRTP，窗口生命周期、位置、尺寸和控制确认通过可靠有序 DataChannel；鼠标移动可考虑无序、限制重传或丢弃过期位置，按键/按钮释放与窗口生命周期必须可靠，并在断连时清理输入状态。每个输入带 surface ID、surface generation 和序号，避免 HWND/窗口重建后把旧输入发给新窗口。

| 路线 | 已提供的能力 | 本项目仍需实现或集成 |
|---|---|---|
| WebRTC | 安全媒体、DataChannel、ICE/STUN/TURN 连通性机制、媒体拥塞控制要求 | 信令、身份认证、TURN 部署、窗口和输入语义；打通 Rust 库的反馈/发包节奏与编码器码率调整 |
| QUIC streams + DATAGRAM | 安全连接、可靠字节流及流控、不重传但受拥塞控制的数据报 | 媒体分片/重组、过期帧处理、关键帧恢复、码率调整、穿透和中继、窗口与输入语义 |
| RDP RemoteApp/RAIL | 远程窗口到本地窗口的映射、启动、位置/尺寸、移动缩放等语义，依赖底层 RDP 的输入与图形传输 | 兼容的 RDP 服务端与会话/图形通道集成，以及符合“原实例接回”的会话策略 |

QUIC 的不同流可独立交付，单条可靠流内仍需等待缺失字节；DATAGRAM 不重传，也不等于不受拥塞控制。基础 QUIC 没有附带 WebRTC 的 ICE/TURN 流程。RAIL 是依附于 RDP 的远程 APP 窗口协议，不是可单独替代 WGC 或编码器的接口。工程上先用 WebRTC 验证自建链路，保留 QUIC 作为原生客户端的比较项；RAIL 可参考窗口语义，复用它则需独立评估完整 RDP 路线。目前没有三者的实测时延排名。[RFC 8835](https://www.rfc-editor.org/rfc/rfc8835.html)、[RFC 9000](https://www.rfc-editor.org/rfc/rfc9000.html)、[RFC 9221](https://www.rfc-editor.org/rfc/rfc9221.html)、[MS-RDPERP overview](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/485e6f6d-2401-4a9c-9330-46454f0c5aba)

这里是待实现的协议方案，尚未跑通 WebRTC 或比较实际网络性能。下一条可执行链路应为 WGC → H.264 编码 → WebRTC → Windows Edge 解码呈现 → DataChannel 回传 fixture 输入；浏览器仅作为互通验证端，不约束最终客户端形态。

Rust 候选核对到 `webrtc 0.21.0` 和 `str0m 0.24.0`。前者有异步 peer、发送已编码 sample、DataChannel 接口；编码仍由调用方完成。0.21 的 GCC/pacer 需要显式启用，官方说明尚无真实浏览器 CI，因此必须固定版本并实测 Edge；不能从 RFC 或库宣传直接推导互通成功。`str0m` 提供更直接的 Sans-I/O 事件循环控制，但网络与 TURN 集成工作更多。[webrtc API](https://docs.rs/webrtc/0.21.0/webrtc/)、[0.21 发布说明](https://webrtc.rs/blog/2026/09/19/announcing-webrtc-v0.21.0.html)、[str0m API](https://docs.rs/str0m/0.24.0/str0m/)

远程桌面中的文本锐度还需比较 H.264 4:2:0、4:4:4 或文字/图像分层；第一条链路先以固定尺寸、SDR、8-bit、4:2:0 验证正确性，不提前承诺最终画质。

## 计时与验证边界

锁屏日志用 QPC 起点和相对接收时间重算时，发现部分 WGC 源时间戳比估算的接收时刻晚数毫秒。随后 UAC 日志直接在 `TryGetNextFrame` 返回后读取 QPC，最小 signed age 仍为 **−5.735 ms**。原因未定位，因此当前源时间戳只作阶段筛选和辅助证据，不用于精确时延结论；状态交界段也从锁屏/UAC统计中排除。这个毫秒级偏移无法解释持续十余秒推进的图像计数。

普通 APP 探针的构建、两个黑/白帧及损坏 marker 的回归测试、Clippy 全目标检查已通过。已目视检查主窗合入弹窗的裁切图像与锁屏期间的 APP 图像。所有测试 fixture 在观察结束后退出。随后另经用户明确授权运行了临时 SYSTEM 服务及 Winlogon 助手；该轮服务、进程和 ProgramData 目录已清理，结果与后续验证见 [UAC 控制实验](uac-control.md)。未安装虚拟显示驱动；UAC 策略未改，客机连接配置对照已恢复原值，主机 RDP 配置未改。
