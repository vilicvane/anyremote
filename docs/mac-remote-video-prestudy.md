# macOS 视频延迟预研

本轮在 2026-10-14 的 M1 Max MacBook Pro 与 Windows 客户端上验证。代码位于
`experiments/mac-remote/bridge` 和 `experiments/mac-remote/link`；这是独立实验入口，
不是正式产品客户端。既有 JPEG／IMK 输入验收见 [IME 预研](mac-remote-ime-prestudy.md)。
当前可用 JPEG 程序及 VNC 连接不因本轮测试被替换或关闭。

## 对照链路与实现

旧链路是 ScreenCaptureKit BGRA → CoreImage 全帧 JPEG quality 0.8 → QUIC →
Windows CPU JPEG 解码 → 纹理上传；SCK 最短间隔 1/15 秒、queueDepth=3。
旧 host 每张图发送后等待 `SendStream::stopped()`，此等待确认传输接收，不证明解码或显示。
因此编码、帧率、网络确认等待和客户端拷贝都有优化空间，不能仅凭体感给各环节归因。

新实验增加 VideoToolbox H.264 Annex B、独立 D3D11 解码／GPU 呈现窗口和分阶段记录。
Windows 使用正式仓库的 `anyremote-windows-graphics`、`anyremote-windows-video`，
没有修改其公共 API，也没有依赖 `research/` 构建。

- Native 只保留正在编码的一帧、最新待编码帧和静帧恢复所需的最新源图像；静止时的
  `request_keyframe` 会重新编码该图像，分配新 PTS 和传输 `seq`，保留原 `capture_seq`
  和捕获时点，不能伪装成新捕获。
- `codec_generation` 区分编码器实例，`codec_sequence` 是该实例的连续 AU 序号。
  每个 IDR 附带 SPS/PPS，并以实际 NAL type 5 判定关键帧，不能仅信请求标记。
- coded 尺寸严格为每边 `max(48, align16(visible))`；可见图像位于左上角，右／下黑色
  padding 不属于窗口内容。坐标映射继续使用 visible 尺寸。
- host 最多 3 条媒体 stream 在途，合计预算 20 MiB；ACK 异步归还预算，不串行阻挡下一帧。
  250 ms 从 host 完整收到 native 帧开始计算，包含等待 stream credit、发送和 ACK；
  它是媒体实时过期期限，不是批处理间隔，也不是捕获到显示的总期限。
  取消后须等发送任务实际退出才归还预算。
- 客户端并发收帧，迟到旧 `seq` 不能覆盖较新图像。控制与媒体使用不同 stream 优先级，
  仍共享一个 QUIC 连接的拥塞控制，不能声称网络上完全互不影响。
- host 超时／重置、待发送帧替换和客户端接收失败生成有界合并的 `media_loss`。
  Viewer 在首帧等待或丢帧后请求 IDR；只有成功解码所需 IDR 才结束恢复，控制 ACK
  不算恢复成功。回环及状态测试覆盖最后静帧丢失后不再有后续帧的通知和恢复期限。
- 解码器在独立 MTA 线程创建、使用和析构，输入／输出分别是一个最新槽。
  正常呈现将 GPU 图像拷到 DXGI flip swapchain，不做 CPU 像素读回。
  离线验收的一次颜色读回仅用于检查编码、色彩和可见裁剪。

## 发现的 Windows 首帧缓冲问题

证据根目录是本机 `artifacts/mac-remote-20261014/phase5/`。失败证据与诊断修改均保留，
诊断生成的 SPS 不进入正式捕获路径。

| 码流／对照 | 设备结果 |
| --- | --- |
| `synthetic03`，VT Baseline | Native 60 AU 和硬件属性检查通过，但 Windows 首帧返回 `MF_E_TRANSFORM_NEED_MORE_INPUT`。SPS `constraint_set1_flag=0`，不满足 Microsoft 文档对 DXVA Baseline 的限定。 |
| `synthetic04`，VT Constrained Baseline | SPS constraint_set0/1 均为 1；首帧仍无输出，证明 profile 兼容性不是该等待的充分原因。 |
| `synthetic-high01`，普通 High | 首帧仍无输出；同样没有 VUI bitstream restriction。 |
| `mf-diagnostic/synthetic0{3,4}-{baseline,icodec}.log` | `ICodecAPI::GetValue` 在额外 SetValue 前已读回 `VT_UI4=1`；显式 SetValue(1u32) 后结果不变，排除低延迟属性未启用的假设。 |
| `mf-diagnostic/synthetic04-stream.log` | 连续输入第 9 AU 时才输出第 1 AU 的 PTS，前 8 次需要更多输入。输出是 DXGI surface；不是这张图完全无法解码。 |
| `decode-aud03`、`decode-eos04` | 仅追加 AUD／EndSequence 均未使首帧即时输出。 |
| `decode-restriction04-r0-b8` 与 `decode-restriction04-r7-b8` | 同一首 AU、其余 VUI 字段相同、buffering=8；仅 num_reorder_frames=0 时即时成功，=7 时仍等待。四色最大通道误差 1。 |

这组差分确认：**本设备的 Microsoft 解码器会依据该 VT 码流的重排声明进入缓冲路径**，
仅设置双方 API 的 low-latency／禁止 B 帧不足以证明即时输出。
不能把它推广为所有 H.264 码流或所有 Windows 驱动的行为。
`restriction-diagnostic.py` 是针对已知样本的因果实验，不是通用 SPS 重写器，不能用于部署。

Apple `MaxFrameDelayCount=0` 和 `=1` 在本机普通硬件编码器返回 -12900。
实验不静默忽略此结果，也不退回软件编码；当前在私有编码队列上只提交一个输入，
调用 `VTCompressionSessionCompleteFrames` 立即完成该输入，防止静帧等下一次捕获。

## 最终编码模式与硬件证据

冻结的 native `phase5/build10/AnyRemote Mac Video Lab.app` 使用公开的
`EnableLowLatencyRateControl=true`、`H264_High_AutoLevel`、`RealTime=true` 和
`AllowFrameReordering=false`；默认 codec 仍是 JPEG，显式选择 H.264 后默认使用这一
`high-low-latency` 模式。普通 High／Constrained Baseline 保留为显式对照，不自动 fallback。
build10 可执行文件 SHA256 为
`a10ed089e447a84ac42d9bd0c2cacb979f569be35d7b3320b4205bc7e8e6c0cd`。

官方低延迟模式产生的原始 `synthetic-high-ll03` SPS 已包含
`bitstream_restriction_flag=1`、`max_num_reorder_frames=0`、`max_dec_frame_buffering=8`。
Windows 首次输入完整 AU 后就输出对应帧，不必等后续 AU；全部 60 AU 都逐次输出且四色
样点通过。最终 build10 沿用此模式，下述两组原始码流也全部通过；没有手改 SPS。
这里的“立即输出”指不等待更多 AU，不表示解码耗时为零。

Mac 硬件证据必须分层解释：

- `RequireHardwareAcceleratedVideoEncoder=true` 成功创建 session，实际 `EncoderID` 为
  `com.apple.videotoolbox.videoencoder.h264.rtvc`。Apple 的
  [WWDC21 官方讲解](https://developer.apple.com/videos/play/wwdc2021/10158/)明确说明该低延迟模式
  使用硬件编码器，并给出 `EnableLowLatencyRateControl` 的选择方式。
- 在创建、配置、prepare 和首次输出后，`UsingHardwareAcceleratedVideoEncoder` 都返回
  -12900（property unsupported）；supported properties 不列此项，`VTCopyVideoEncoderList`
  中匹配的 `Realtime H.264 (RTVC)` 条目也缺少硬件标志。这不是一次成功的布尔属性读回。
- 因此 metadata 保留 `hardware_required=true`、`hardware_verified=false`，并明确
  `hardware_evidence=apple_low_latency_contract_and_rtvc_encoder_id`、`encoder_id` 和
  `verification_unavailable_reason`。`hardware_verified` 在本实验中特指硬件布尔属性是否
  成功读回为 true；false 在这条路径表示未提供读回，不表示已证实软件编码。
- 仅已选低延迟模式、精确 RTVC ID、该属性 unsupported 且没有返回值时允许上述证据路径。
  明确返回 false、其他错误或未知 ID 仍失败；普通模式要求硬件属性读回 true。
  [Chromium 固定版本源码](https://chromium.googlesource.com/chromium/src/+/e102d7cb9bd8a6b610ca361cd9f07a7d434e9af6/media/gpu/mac/vt_video_encode_accelerator_mac.mm)
  对相同属性缺失和 RTVC ID 的处理提供交叉依据，不能伪装成本机硬件属性读回。

## build10 离线验收与耗时

证据均位于 `artifacts/mac-remote-20261014/phase5/`，对应 manifest、每帧原始 Annex B、
`encoder.jsonl`、Windows `decode.jsonl` 和 `timing-summary.json`。

| 原始码流／Windows 检查 | 可见／编码尺寸 | 配置帧率／输出数量 | 结果 |
| --- | --- | --- | --- |
| `synthetic-small-final01` / `decode-small-final01` | 641×359 / 656×368 | 30 fps / 60 | 60/60 逐 AU 输入即输出，四点颜色通过，`recovery_checked=true`。 |
| `synthetic-1080-ll01` / `decode-1080-final01` | 1921×1079 / 1936×1088 | 60 fps / 120 | 120/120 逐 AU 输入即输出，四点颜色通过，`recovery_checked=true`。 |

恢复检查主动跳过真实 P 帧，后续依赖帧明确返回 `MissingKeyframe`，再由带 SPS/PPS 的
实际 IDR 恢复。Mac 自测也覆盖没有新源图像的 keyframe 请求：两组的实际 IDR 分别为
1/31、1/61，恢复输出 `seq` 增至 31、61，但保留此前 `capture_seq` 30、60。

| 数据集 | 首帧编码 | 首帧解码 | 暖态编码 p50 / p95 | 暖态解码 p50 / p95 |
| --- | --- | --- | --- | --- |
| 641×359 | 360.8364 ms | 46.612 ms | 5.7784 / 7.8673 ms | 0.446 / 0.884 ms |
| 1921×1079 | 372.6736 ms | 41.256 ms | 11.7575 / 14.4797 ms | 0.348 / 0.546 ms |

数值依 `timing-summary.json`，暖态只排除首帧。编码耗时为同一 Mac 时钟的
`encode_end_ns - encode_start_ns`，包含 CI 像素转换，首帧还包含 session 初始化；
解码耗时是 Windows 本地调用的测量。它们不包含 QUIC、GPU 呈现或显示器扫描延迟，
不能以跨设备时间戳直接相减来补出端到端延迟。合成测试逐帧等待输出、没有按 fps
休眠；60 fps 是配置值，不是已验证的动态捕获或持续呈现帧率。

Windows 输出记录了硬件 D3D11 设备上的 GPU surface，并请求解码加速；日志仍保留
`hardware_decode_proven=false`。可据此确认 GPU surface 互通与颜色／裁剪结果，
不能仅凭 surface 或加速请求声称已经证明具体物理视频解码引擎在工作。

本轮 link 实验 crate 测试在 Mac 上 25 项、Windows 上 39 项通过。这些测试验证软件
状态与协议逻辑；设备码流、恢复和颜色验收依据上述独立离线记录，不用单元测试数量
代替设备证明。
最终 Windows 测试及构建日志为 `windows-tests-final01.log`、`windows-build-final01.log`；
可执行文件 SHA256 为
`6a67844bae947cb85467db808c5899d99686797c4ab86f7ddaa5d71b9ffdfa7f`。

## 测量定义

Native `timings_clock=mac_mach_absolute_time_ns`；SCK displayTime 转换成同域 ns，
记录 callback、encode start/end。Rust host 和 Windows client 使用各自进程的单调时钟，
**不能直接相减 native、host 和 client 的时间戳**。

`measure` 每秒发送一个诊断 ping，以四时点给出 server-minus-client 偏移上下界；
采用最近 5 秒内较紧的界限估计 host-send 到 client-complete 的范围，不假定上下行对称。
该界限仍假设短时间内时钟漂移可忽略。诊断 ping 不参与帧调度。

Windows 日志记录 decode start/end、GPU copy submit start/end、Present start/end。
`Present` 返回不代表像素已在显示器上可见，GPU 提交返回也不代表 GPU 执行完成。
`measure` 不解码、不显示、不 Claim，只能定位采集／编码／接收阶段；静止内容可能没有
连续 60 个新画面，收到帧数不能代替动态场景刷新率。

## 跨机 QUIC 合成回放

`replay01/summary.json` 与 `measure-replay01/` 记录了独立 59445 端口的测试。
Mac 按 60 fps 节奏发送 120 个预编码 AU，Windows 收到 120/120，共 13,970 字节，
序号无缺口；host 收到／发送／ACK 均为 120，发送重置和 `media_loss` 为 0。
首末帧接收间隔为 1.980 秒；8 秒测量窗口包含后续 idle，不能将其平均约 15 fps
解释为链路刷新率。四色图案压缩后很小，这不是实际桌面带宽压力验收。

| 指标 | p50 | p95 |
| --- | --- | --- |
| host-send → client-complete 下界 | 0.862 ms | 6.182 ms |
| host-send → client-complete 上界 | 7.607 ms | 12.926 ms |
| host 排队 | 0.184 ms | 0.592 ms |
| 客户端单帧接收耗时 | 0.133 ms | 1.323 ms |

8 次诊断 ping RTT 的 p50 为 6.744 ms，最大为 19.362 ms。上界不是实测单向延迟，
下界裁剪为 0 也不代表零延迟。回放中的 native capture／encode 字段是生成码流时
保存的历史时点，不能当作本次 SCK 捕获时延。离线编解码与此回放分别进行，不能相加
各自分位数后称为端到端结果。本轮没有跨机丢帧，未实际触发跨机恢复。

该回放的两个 Mac 进程、59445 端口及 Unix sockets 已清理；新 live01 的 59444、
旧 JPEG 链路及 VNC 保留。清理核对记录位于 `replay01/cleanup.txt` 和
`replay01/windows-preserved.txt`。

## 独立测试入口

构建到新的 `artifacts/mac-remote-video-target`，避免覆盖当前运行的 JPEG 程序：

```powershell
$env:CARGO_TARGET_DIR = "$PWD/artifacts/mac-remote-video-target"
cargo build --locked --manifest-path experiments/mac-remote/link/Cargo.toml
```

离线检查不打开窗口、不连接远端、不请求 TCC：

```powershell
& artifacts/mac-remote-video-target/debug/anyremote-mac-link.exe decode-check `
  --manifest artifacts/<run>/manifest.jsonl --output-dir artifacts/<new-result>
```

现场 `video` 窗口只自动 Attach。用户按 **F6 Claim → F8 Activate** 后可测点击、滚动、
英文物理键；**F7 Release** 或本地失焦释放控制。Ctrl 映射 Command，Windows 键映射
Control。此性能窗口暂不实现 IME，中文输入验收继续使用旧 JPEG／IMK 窗口。
入口脚本是 `experiments/mac-remote/link/start-video.ps1`，需要本轮真实 PID/window ID、
新 host 地址和现有配对 identity。窗口默认 `--duration 0` 保持打开，由用户关闭；
有限期限仅供显式选择的无人值守采样。两个客户端不可同时持有 Mac 全局输入；由用户选择
当前操作哪一个窗口。新 host 使用 59444，旧链路保留 59443。

Mac 新 bundle 使用独立 `dev.anyremote.research.MacVideoLab` 身份，授权前先冻结构建。
它需要用户为准确的应用完成屏幕录制授权；输入体验测试还需要辅助功能授权。
允许通过浏览器内 VNC 操作 Mac 完成本轮设置；不使用全局 Windows 桌面控制。
需要系统密码或 Touch ID 认证时由用户完成。冻结 build10 已通过 VNC 启动。
`live-status01/` 已确认 59444 的 mTLS、host/native 配对和 H.264 60 fps／12 Mbps 配置；
当时 `screenCapture`、`accessibility`、`postEvent` 均为 false，没有把连通或配置成功
计为设备采集验收。用户分别完成两次系统认证后，`live-status04/` 确认三项权限均为
true。辅助功能授权后的原进程 `postEvent` 仍为 false，正常退出并启动同一冻结 bundle
后变为 true；未重新编译或更换签名。

## 真实 Safari 采集与显示

`measure-live01/` 捕获 Safari PID 9215/window 982，逻辑尺寸 1324×1079，Retina 2×
实际可见图像 2648×2158，编码尺寸 2656×2160。20.001 秒内完整接收 47 AU、观察到
45 AU；其中 44 帧集中在开始约 1 秒，最后一帧在第 6.98 秒。这段同时存在授权提示、
窗口遮挡和静止内容，不是持续动态基准，平均 2.25 fps 不代表链路刷新率。

| 同域阶段 | p50 | p95 |
| --- | --- | --- |
| SCK displayTime → callback | 2.087 ms | 4.179 ms |
| callback → encode start | 18.978 ms | 24.232 ms |
| 暖态编码（排除首帧） | 24.604 ms | 26.931 ms |
| 暖态 displayTime → encode end | 45.058 ms | 52.819 ms |
| host 排队 | 0.220 ms | 1.919 ms |

首帧编码为 340.515 ms。`capture_to_encode_start_ms` 的实现是 callback 到 encode
start，含捕获回调处理及排队，不能把它全部归为 SCK 或网络延迟。传输上下界的中位数
分别为 5.881/10.608 ms；ping RTT p50 为 7.331 ms，p95 为 103.477 ms，说明本段存在
尾部波动。后续应在稳定动态场景下比较像素规模，并拆分 CI 转换和 VT 编码耗时。

两帧完整收到后因乱序被丢弃，解释了 received 47 与 observed 45 的差值；不能记为
两个网络丢包。host 对首 AU 的 supersede 发生时该 AU 已被观察，属于发送／ACK 收尾
被取消，不能再累计为接收丢失。`measure` 不解码或请求 IDR，因此此记录只证明实际
捕获和传输，不能证明连续可解码。

随后独立 `video-live01/` 已记录真实帧 `decoded` 和成功的 `present_return`（HRESULT 0、
`cpu_readback=false`）。启动时的媒体丢失／重置触发了 IDR 请求；最后一个静帧源图像
被重编码为实际 IDR（seq 23/codec_sequence 24），成功解码并呈现，提供跨机静帧恢复
证据。此时窗口以 VIEW ONLY 保持打开，由用户通过 F6/F8 开始输入体验验收。
日志的呈现成功仍不替代用户对画面、输入及延迟的观察。

`video-live01/observed-summary01.json` 保存了启动后的有界只读快照：首个 IDR 解码
期间收到明确丢帧通知，结果被失效处理；第一次恢复 IDR 又遇到 250 ms 媒体期限，
第二次成功，之后 6 个 P 帧也成功呈现。这些稀疏 P 帧解码耗时为 0.808–1.126 ms，
客户端收齐到 Present 返回为 2.58–4.57 ms，不能代替持续动态帧率。

现场还发现启动宽限中的明确丢帧仍等到 2 秒才首次请求 IDR，额外等待约 1509 ms。
源码已改为明确丢帧立即发起首次恢复，后续仍保留 1 秒重试间隔、最多 4 次尝试和
原始 8 秒总期限；`recovery-grace-tests01.log` 中 4 项针对性测试通过。
为保留用户正在验收的窗口，未替换或重启 PID 105084；上述设备证据来自修复前构建，
修复尚未重新构建为交互程序并进行设备复验。

## 外部依据

- [Apple 低延迟码率控制](https://developer.apple.com/documentation/videotoolbox/kvtvideoencoderspecification_enablelowlatencyratecontrol)
- [Microsoft H.264 decoder 的属性、码流和 DXVA 限制](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder)
- [Microsoft LowLatencyMode 属性与 H.264 decoder 的 VT_UI4 类型](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode)

这些文档用于解释实验条件；最终可用性和性能仍需具体构建及现场采集验收。
