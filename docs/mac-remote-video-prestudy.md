# macOS 视频延迟预研

本轮在 2026-10-14 的 M1 Max MacBook Pro 与 Windows 客户端上验证。代码位于
`experiments/mac-remote/bridge` 和 `experiments/mac-remote/link`；这是独立实验入口，
不是正式产品客户端。既有 JPEG／IMK 输入验收见 [IME 预研](mac-remote-ime-prestudy.md)。
当前可用 JPEG 程序及 VNC 连接不因本轮测试被替换或关闭。

本文保留 phase5 的实现与失败证据；当前 phase6 的交付许可、顺序接收和解码队列
见[与正式 Windows 链路对齐](#与正式-windows-链路对齐的实现)。下述 phase5
的多 stream 在途、250 ms 期限和压缩帧 latest 槽已不适用于当前 H.264 路径。

## phase5 对照链路与实现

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
上述 `video-live01` 设备证据来自修复前构建，保留作为原始记录。

## 隔夜断线调查与测试入口恢复

2026-10-14 早晨用户反馈没有看到 H.264 窗口、连接已断。`video-live01/video.jsonl`
末尾记录 `closed by peer: host shutdown (code 0)`，随后 `viewer_stopped`；Windows
H.264 进程已退出，旧 JPEG GUI 仍在。Mac host 于约 01:15 以 `--duration 7200`
启动，约 03:15 到期主动关闭；native build10 又于约 03:42 自己到期。两处期限均为
实验启动参数／程序限制，不能解释为网络随机断线或编解码崩溃。

旧窗口创建后调用了 `SetWindowPos(SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOZORDER)`，
因此并非漏掉显示调用，但没有主动置前。原记录有 218 次 `present_return`，没有实际
窗口矩形、可见性或前台状态证据，不能据此断言用户当时看到了窗口，也不能确定是遮挡
还是位置问题。原 `--duration 0` 只取消客户端采样期限，连接错误仍会使窗口销毁。

本轮 `live02` 复用原路径、原 SHA-256 的冻结 build10，避免不必要的签名变化；
`live-status05` 确认 `screenCapture`、`accessibility`、`postEvent` 均为 true。
Safari PID 9215/window 982 仍有效。59444 host 改用 `--duration 0`。
**冻结 build10 仍只接受 1–7200 秒**：本轮 native 于 08:47:48 启动，约 10:47:48
到期；客户端重连不能延长它。后续无期限 native 需要源码改动及新签名构建，不能把
host/client 的零期限描述成整条链路已经常驻。原 VNC 会话和旧 JPEG 窗口继续保留。

恢复后 `measure-live02` 的 8 秒只读采样成功 Attach，完整收到并观察到 24 个 H.264 AU，
`failure=null`，确认本轮采集和传输已恢复。此采样没有解码、呈现、输入，也没有持续
动态刺激，不能由 24 帧推导刷新率或用户体感改善。

旧 JPEG native 也在 7200 秒到期后正常退出。为了保留对比入口，已从原 `phase3/build`
冻结 bundle 恢复到 `phase4/jpeg-restore01`，复用原 `phase4/build/link-target` host 和
现有 IMK PID 12319，59443 host 同样不设总期限。`jpeg-restored-status01` 确认三项
TCC 权限有效、native/IME 均已配对；旧 Windows GUI PID 98680 保留，用户可在其中
重新 Connect。未代替用户 Claim/Activate，因此该状态快照的 IMK context 不可用，
不能把 socket 配对当成新一次中文输入验收。旧 native 的本轮期限约为 10:51:59。

Windows 窗口现与连接生命周期分离：零期限交互模式使用可取消的异步连接，错误时
关闭旧会话、清空持键／映射／ownership，并以不透明错误界面遮住旧画面。F5 或按钮
手动重连，只重新 Attach，不自动 Claim/Activate 或重放输入；新连接呈现首帧后才
移除遮罩。启动时只尝试一次置前，系统拒绝则请求任务栏提示；有限采样不请求置前。
没有新增定时重连或后台抢控制。

`video-live02` 的 PID 114328 已使用修复后的交互构建启动，SHA-256 为
`59f4e4c1c8b43e7021dc8c6912bdcc72acb18d59ec342a206c5db09680538b40`。
启动诊断显示 visible=true、iconic=false、矩形 `[441,441,1561,1201]`、DPI 192；
本次前台请求被系统拒绝，已请求任务栏闪烁。`observed-summary01.json` 在 08:56 的
快照记录 2 次成功 Present、没有断线事件，证明链路恢复；实际窗口查找、输入、延迟
和 F5 重连交互仍由用户验收，不能用呈现日志替代。

随后用户确认找到窗口，英文输入、滚动和拖动正常，并反馈“相比 JPEG 要好一点，
但是不算很理想”。动态操作后，attempt 1 于 119.094 秒触发 `IDR recovery expired`
错误；窗口仍可见、在前台、错误遮罩可见。用户随后手动发起 attempt 2，126.550 秒
重新连接成功，初始 `input_owned=false`，随后继续操作。该记录补充了真实错误保留
和重连证据，也说明本轮尚未通过动态画面持续恢复验收。

生命周期改动的完整 Windows 测试／构建先通过 45 项测试。审查随后修正有限采样的
无帧成功退出：期限到达必须已有一次 `S_OK` Present，否则返回明确错误，用户主动
Close 不受影响。最终 36 项 lib 测试通过，另 12 项 framing/transport 测试此前通过，
格式与 diff 检查通过。为保留用户正在测试的窗口，PID 114328 未替换；它包含生命周期
和启动恢复修复，不包含最后仅影响正时长采样的无帧退出修复。

## 用户动态操作中的恢复失败

`video-live02` 最后一个成功画面 seq 594/codec 571 于 111.018 秒呈现。随后完整收到的
seq 595/codec 572 因 seq 596 已先发布而被接收层丢弃；111.087–119.094 秒间没有
任何 `decoded` 记录，只有 95 条 `MissingKeyframe`。`decoded` 日志写在解码结果的
代次判定之前，因此这次不能解释为“解码成功的 IDR 被代次检查否决”。

| 请求时点（秒） | 控制 ACK（秒） | 完整帧被迟到丢弃（秒） | 被丢弃 seq / 已发布 seq | AU 字节 |
| --- | --- | --- | --- | --- |
| 111.087180 | 111.092792 | 111.158087 | 599 / 600 | 75,309 |
| 112.087224 | 112.103757 | 112.188566 | 620 / 621 | 88,298 |
| 113.087912 | 113.094097 | 113.171560 | 639 / 640 | 91,764 |
| 114.088205 | 114.103269 | 114.183985 | 652 / 653 | 93,292 |

上述时点均为同一 viewer 的本地 elapsed time。4 次请求均有及时控制 ACK，native
也记录收到请求；对应媒体在 host 上均发送并得到传输 ACK。接收层丢弃发生在完整
收到之后，不能把这 4 帧算作网络未送达。大小和请求后 71–101 ms 的时序高度符合
恢复关键帧，但现有 late-discard／host 日志未保留 `is_keyframe` 或 Annex B 内容，
**它们的 IDR 身份仍是推断**。

当前 `client::receive_media` 对 JPEG/H.264 共用“后到的旧 seq 丢弃”和 watch 最新帧槽；
H.264 的依赖关系会将一次乱序变为持续不可解码。优先方向是为 H.264 保留有界的
码流顺序、关键帧／参考帧依赖，并给真正丢失和恢复设置明确期限；只对完成解码的
画面合并呈现。不能通过简单增加重试次数／恢复总期限掩盖同一丢弃条件。

`video-live02/performance-snapshot02.jsonl` 固定了用户本轮操作记录：1068 个成功 Present，
其中 9 帧标记 `reencoded_latest_image`，单独排除，剩余 1059 帧全部为 2648×2158
可见图像／2656×2160 编码尺寸（约 571 万可见像素）。以下是这些已呈现新采集帧的
同域分段统计，不包括未呈现帧，也不代表输入到屏幕的端到端延迟。

| 分段 | p50 | p95 |
| --- | --- | --- |
| Mac capture PTS → callback | 0.976 ms | 2.276 ms |
| Mac callback → encode start | 0.322 ms | 22.434 ms |
| Mac 像素准备／CI 转换／VT 编码 | 24.541 ms | 27.415 ms |
| Mac capture PTS → encode end | 26.872 ms | 49.096 ms |
| host 排队 | 0.285 ms | 0.933 ms |
| client 收齐 → decode start | 0.251 ms | 0.848 ms |
| client 解码 | 0.507 ms | 0.636 ms |
| client 收齐 → Present 返回 | 2.103 ms | 3.210 ms |

`encode_start_ns` 在 Core Image render 和 VT 调用之前，24.541 ms 不能归为纯硬件编码。
当前已测分段的主要耗时在 Mac 像素准备／编码，尾部还有捕获回调到编码开始的等待；
下一步需要将 CI 转换与 VT 分开计时，并对照 Retina 原像素和缩放后的采集成本。
viewer 仅在每次连接启动时测 3 次 ping，不能据此证明整个动态操作段的网络延迟稳定。
各阶段分位数不可相加，Present 返回也不是物理屏幕显示时点。

可重复分析入口为同目录 `analyze-performance02.cjs`，结果为 `performance-summary02.json`。
冷样本按每次连接／codec generation 的首次成功解码或 codec_sequence=1 区分；本次
两次首次成功解码均落在已单列的重编码静帧中，不能据此测 native 首次编码成本。
按成功输入注入回执分组（间隔超过 1 秒分组，并保留 250 ms 响应尾段），得到 513 个
已呈现新采集帧：Mac capture PTS→encode end 的 p50/p95 为 **34.256/51.069 ms**，
其中 callback→encode start 为 9.085/23.533 ms；client 收齐→Present 返回为
1.969/2.901 ms。这一分组只说明操作时段，回执不证明 APP 消费或画面持续变化，
所以不以其平均帧率宣称持续动态能力。

后续 attempt 2 于 viewer elapsed 241.152 秒再次因 IDR 恢复超时断开，窗口仍保留。
本次共 1068 个 Present 和两次恢复超时；不能把“用户操作正常”记为长时间稳定性通过。
当前客户端支持 F5 恢复入口，但媒体接收顺序问题尚未修复；本轮仅完成诊断与生命周期
改动，没有替换用户测试中的连接来掩盖故障。

## 与正式 Windows 链路对齐的实现

本轮对照的是正式 `apps/windows-host`、`apps/debug-client` 和
`crates/anyremote-session`，不是历史 Windows Demo。默认对齐的是队列、依赖关系和
生命周期语义；不把 Windows Media Foundation 的具体 encoder 属性机械复制给 VideoToolbox。

| 环节 | 正式 Windows 已有规则 | Mac 本轮实现 |
| --- | --- | --- |
| 编码调度 | encoding / sending 共用一个 credit；等待发送完成期间仅替换原始 capture | 原生 encoder 等待当前 AU 的交付结果；只替换未编码图像 |
| 传输 | 一个在途 AU，FIN 后等待 QUIC receipt；发送期限 2 秒 | 按同一规则发送 H.264，结果回到当前 native socket 会话 |
| 接收、解码 | 有界 FIFO；满后丢弃整条依赖链并等 IDR | 单一 3 AU / 20 MiB FIFO 直接供解码线程消费 |
| 恢复 | 请求 ACK 不等于恢复；实际 IDR 解码成功才建立参考链 | 保留真实 NAL 校验、代次隔离与恢复确认 |
| 丢帧位置 | 编码前可合并原图；已编码 P 帧不能任意覆盖 | 解码后的 GPU 图像可以只呈现最新一张 |

Windows 实现依据：`apps/windows-host/src/media_stream.rs` 的 `Delivery` 状态、
`apps/windows-host/src/network.rs` 的 `MediaSent`、
`crates/anyremote-session/src/transport.rs` 的单 credit，以及
`apps/debug-client/src/frame_queue.rs` 的容量 3 FIFO。

保留的差异有具体原因：Mac 的 RTVC High low-latency profile 已验证单帧立即输出，
因此不改成 Windows encoder 使用的 Baseline；JPEG 的每帧独立性允许继续使用原先
并行传输／最新帧规则；Mac 的独立实验使用后台解码线程和解码后最新图像槽，避免
同步解码占用窗口消息线程；8 秒恢复期限和有限重试用于使实验明确失败，不是为了
等待更多帧。正式 Windows 当前没有相同的总恢复期限。

可能回用于 Windows 的方向是后台解码与解码后合并呈现，以及关键帧恢复的总期限／
失败状态。前者是否改善正式客户端需要测量 UI 排队和 Present 阻塞，不能用 Mac
的结果代替 Windows 验收。编码前单 credit、压缩后有序 FIFO 已经是 Windows 的
现状，不能把本次 Mac 修复作为 Windows 的新优化建议。本会话不修改正式 Windows
实现，也不代替用户向其他会话派发任务。

本节是实现对齐依据；新构建和设备验收结果记录在后续段落，不能沿用 `live02`
旧构建的性能数字作为改动后的结果。

### phase6 固定构建与离线验收

`phase6/build04` 的原生程序已加入单 AU 编码／交付许可。它将许可绑定到本机
control peer UUID 和 AU 三元组；同连接的捕获尺寸变化保留旧 AU 在途占位，直到
对应回执到达。旧会话的输出不能发布到新 peer；本地输出被拒绝时只撤销该 AU
的预约。发送失败可对静止源补发一次真实 IDR，后续失败等待新捕获或显式恢复请求，
不无限重播。编码处理错误则废弃 VT session，由新 generation 重建。

原生默认 H.264 参数已对齐为 30 fps、8 Mbps、GOP 120；RTVC High low-latency
配置保留。`--duration 0` 不创建到期计时器。新增 `pixel_prepare_start_ns`、
`pixel_prepare_end_ns` 和 `vt_submit_ns`，用于将像素准备与 VT 输出等待分开。
这些是同一 Mach 时钟域的 CPU 调用边界，不等于 GPU 硬件执行计时。

客户端只有一个压缩帧 FIFO，直接由后台 decoder 消费；没有 UI 中转的 latest
压缩帧槽。溢出、向前序号缺口使参考链失效，旧帧／重复帧不破坏新链。
丢帧通知与“较新的 IDR 已经覆盖损失”的检查在同一锁内完成，避免迟到通知
清除刚恢复的输出。首帧宽限仍保留，明确丢失仍立即进入恢复。
本地接收失败在接受下一条 AU 前同步失效旧链；UI 随后收到
`source=client_receive_applied` 的通知只更新恢复状态，不再次清除已经排队、正在
解码或已发布的新 IDR。远端控制消息不能使用这个保留标记绕过失效处理。

本轮证据位于 `artifacts/mac-remote-20261014/phase6/`：

- Windows 完整测试 **58 项通过**（46 lib、6 framing、6 transport），构建、格式与
  diff 检查通过：`windows-tests-final02.log`、`windows-build-final02.log`。
- Mac Rust 完整测试 **38 项通过**（26 lib、6 framing、6 transport）：
  `mac-tests-final02.log`。包含真实 QUIC 的大 AU 阻塞、等待 ACK、控制独立响应、
  慢 IDR 不被后续 P 帧越过、已知／未知头截断后的新 IDR 恢复和通知来源伪造。
- 固定 build04 的 `delivery-self-test04.log`：**13 项检查、7 个交付 VT 帧通过**，
  包括延迟／重复／错误 peer 回执、连续 clear 时等待旧回执、输出回调内 clear
  再拒绝输出、静态恢复和有界重播。
- `synthetic-small04`：120 帧、641×359 可见尺寸、656×368 编码尺寸，首帧及显式恢复
  IDR 位于序号 1、61。`decode-small04/decode.jsonl` 验证 Windows 全部解码、
  色块采样和缺 P 帧后恢复通过。
- `synthetic-retina04`：2648×2158 可见尺寸、2656×2160 编码尺寸，120 次提交产生
  119 个连续 AU、1 次正常 drop；IDR 位于输出序号 1、60。`decode-retina04/decode.jsonl`
  验证全部解码、色块采样和恢复通过；这些测试均不测端到端输入时延。

Mac 构建仍有既有 `CaptureEngine` Sendable 提示（Swift 5 编译模式），以及 Rust
非 Windows 构建未使用 viewer queue 方法的提示；均未阻止构建或测试，不能把这些
提示描述为 Swift 严格并发检查已通过。

固定 native SHA-256：`5924ef2d407dd1ffba9976197e6ef2ec53602a2ad9200463cb82c38131482631`。
本轮 host 使用新端口 59445，原有 JPEG 59443 与旧 Windows 测试窗口保留。
live01 显式使用 60 fps / 12 Mbps 以与 phase5/live02 的采集条件相同；这是对比实验
参数覆盖，不是默认设置变更。09:54 重启固定 build04 后，`status-restarted04`
记录新进程 screenCapture、accessibility、postEvent 全部为 true；
`live01/native04-restarted.jsonl` 保留本轮原生日志。权限生效不等于桌面或输入验收。

### RTVC 正常丢帧与编码故障的区分

补做 2648×2158、60 fps / 12 Mbps 的静态四色图自测时，build03 在第二次提交
报告 `VideoToolbox dropped an encoded frame`。未修改的 phase5/build10 也同样失败。
隔离诊断进一步记录到 EncodeFrame 返回 status=0、flags=1，随后输出回调
status=0、flags=2（FrameDropped）、sample=nil；这符合 Apple 的正常丢帧契约，
不是 OSStatus 编码失败。原实现将它与无标志的缺失／未就绪 sample 合并处理，
因此错误地进入恢复；build03 的故障重建逻辑还会不必要地重建 VT session。

单变量对照中，60 fps / 12 Mbps 与 30 fps / 6 Mbps 均在第二次提交丢帧，
60 fps / 24 Mbps 与 30 fps / 12 Mbps 各 6 次提交均产出。此结果显示触发条件
随码率／帧率配置变化，不能据此推定硬件 60 fps 极限或 Apple 内部码控阈值；
首个 AU 只有约 1.1 KiB，也不能解释为首帧耗尽了所有字节预算。

`vt-drop-diagnostic/continue-60-12m` 保留同一个 VT session，按实际输出分配 AU
序号：120 次提交、1 次正常 drop、119 个连续 AU，包含后续 P 帧；IDR 输出序号
为 1、60。`decode-drop-continuation01/decode.jsonl` 在 Windows 验证全部 119 帧
解码、色块采样与缺帧恢复通过。这是静态合成源的证据，不代表动态桌面丢帧规律。

正常 drop 不能占用媒体交付许可、制造线上 AU 序号缺口或满足待处理的 IDR 请求。
它也不保证静止前最后一次源变化已显示：若之后没有新 capture，仍需后续源帧或
显式恢复请求；不能通过无界重试隐藏此边界。

### phase6 首轮动态链路验证

`fixture-video01` 使用固定 build04、Windows 构建 `6DBA37D19159E3B87D30E34134DABDE0FDA2D0D34FFC321FEEC6BD39430CE70A`，
捕获 1400×1016 的 AppKit Canvas（1408×1024 编码尺寸）。viewer 运行 70 秒；
首个成功 Present 后启动 fixture 的 60 秒、30 Hz 动画。host 编码上限仍为
60 fps / 12 Mbps，不能将 fixture 的刺激频率记为实测 60 fps 能力。

本轮 1659 个 AU 全部按序发送并获得 QUIC ACK，native 的 1659 个交付许可均有
成功回执；没有 VT drop、发送 reset 或 transport media_loss。Windows 解码 1633 帧、
成功 Present 1597 帧，最终 `viewer_stopped.error=null`，只建立了一次连接。

但出现一次客户端 FIFO 恢复：解码到 codec_sequence=1323 后，1324–1349 共
26 个 AU 未解码，1350 为实际 IDR 并恢复成功。3 条队列通知都属于同一个
recovery_revision=2，不能计作 3 次故障。第一条通知已被后续“等待 IDR”原因覆盖，
累计丢弃 4 帧与 3 槽满后的失效规则一致。原始日志没有写入完成时间，暂不能
把约 1 秒停顿归为调度、GPU 或同步日志阻塞；因此本轮不算无停顿稳定性通过。

1596 个已呈现的新捕获热帧，同域分段 p50 / p95：

| 分段 | p50 | p95 |
| --- | --- | --- |
| Mac 像素准备 | 1.894 ms | 3.700 ms |
| VT 提交到输出回调 | 15.848 ms | 18.759 ms |
| 捕获回调到编码开始 | 9.155 ms | 27.442 ms |
| Mac capture PTS 到编码结束 | 28.627 ms | 47.797 ms |
| Windows 收齐到 Present 返回 | 1.937 ms | 3.291 ms |

本次尺寸小于 phase5 Safari，不能直接据此宣称改动降低了同一工作负载的延迟。
统计不含未呈现帧；Present 返回不是物理显示时点，各分段分位数不能相加。

第二轮 `fixture-video02` 保持同一 native／host，只在 Windows 同步日志处增加
锁等待和写入耗时观测。150 秒内运行两段 60 秒动画，共收到且交付 3643 AU，
解码 3637、Present 3636；一次 FIFO 恢复跳过 6 AU。共记录 38 次超过 10 ms 的
日志调用，其中 4 次超过 100 ms。

这轮直接观测到阻塞链：传输 seq=4326 的 decoded 日志从客户端 96.422756 秒
到 96.623966 秒持续执行同步序列化／File 写入，耗时 **201.207 ms**；
96.567 秒队列失效通知已产生，但该通知还要等待同一日志锁 **57.022 ms**。
期间 decoder 尚未发布输出和读取下一 AU，最终实际 IDR 恢复。这证明同步日志
路径足以触发本轮队列恢复，不是网络丢帧；不能把写入调用的经过时间解释为纯磁盘
硬件耗时，也不能追溯断言首轮未记录 I/O 完成时间的 1 秒停顿只有同一原因。

第三轮先将每条 JSON 与换行在内存中序列化后，再获取文件锁整条 `write_all`，
缩短锁持有和文件调用路径。不改变媒体 FIFO、协议期限，不引入批量等待或
异步日志队列；每条记录仍完整同步写入，错误继续传播。`journal_stall` 保留
10 ms 观测阈值，分别记录内存序列化、锁等待、`write_all` 调用和原记录总耗时；
总耗时不含诊断记录自身，写入调用时间不等于物理磁盘耗时。

固定 Windows 构建 SHA-256：`e687c61a48f954cf5eabd77f435b56325ca57920b135e6717544193a59b6950b`。
`windows-tests-journal-buffered01.log` 的 5 项定向检查通过，包括并发 Unicode／换行
记录完整性、写入失败传播以及诊断不递归／不重复原内容；构建成功。

但同条件 `fixture-video03` 的 150 秒、两段 60 秒动画复测仍有明显阻塞：
3684 AU 全部按序交付，解码 3650、Present 3648；两次恢复分别跳过 5、29 AU。
32 条超过 10 ms 的日志观测中，最长单次 `write_all` 为 **1005.704 ms**，
相关日志等待同一锁最长 **885.312 ms**；这些慢记录的内存序列化最长仅
114 μs。没有 transport reset、media_loss 或动画期间 VT drop。

因此整条写入只能减少常见开销，不能隔离同步文件写入长尾；该构建不作为最终
稳定性通过。对照中的已呈现热帧，Windows 收齐到 Present 返回的 p50 / p95
从 2.855 / 3.418 ms 变为 1.065 / 1.519 ms，但此统计排除了被恢复跳过的画面，
不能用它掩盖仍存在的约 1 秒停顿。证据和同条件范围见
`fixture-video03/comparison02-03.json`。

### 将证据日志写入移出媒体线程

最终实现保留逐条内存序列化，使用一个专用写线程。待写记录有 128 条、8 MiB
双重上限，两者均包含正在写入的一条记录；这些上限用于吸收短期文件写入停顿，
不是视频缓存容量或批处理大小。写线程收到记录即被唤醒，不使用轮询或定时 flush。
解码和 UI 只入队，不等待磁盘；记录按入队顺序整条写出。

满队列、写入或最终 flush 失败会留下持续错误并唤醒 UI，不静默丢弃日志。
实验暂停媒体与输入并保留明确的 `LOGGING FAILED` 窗口，要求重启这个测试窗口；
F5 不能把损坏的证据会话伪装成正常网络重连。有限时长测试返回失败。
正常结束先停止 decoder，再排空所有已接受记录、flush 和 join，完成前不报告
日志收尾成功。这是实验的证据完整性策略，不是正式产品日志的已确定策略。

后台 `journal_stall` 将调用方入队成本、队列等待、文件写入分别记录；
其记录总耗时包含后台等待，不能继续解释为 decoder／UI 被同步阻塞的时间。
普通 File 写入／flush 完成也不等于物理持久化或实际屏幕可见时点。

该版本 Windows SHA-256：`660477483ecab14c381ad4c9d693d99cd760e18be808c58a0b1cfb2fb19635ed`。
完整 Windows 测试 **64 项通过**（52 lib、6 framing、6 transport），包含慢 writer
期间非阻塞入队、条数／字节容量包含正在写的记录、写入／flush 错误主动唤醒、
最后持有者释放和并发完整性；格式、构建、diff 检查及独立代码审查通过。
`windows-tests-journal-async01.log` 和 `windows-build-journal-async01.log` 保留结果。
文件系统写入本身没有强制取消能力，结束排空仍须等待正在执行的调用返回；
有界日志内存不能被描述为有硬性退出期限。

`fixture-video04` 使用同一 native／host、1400×1016 可见尺寸、60 fps / 12 Mbps
上限、两段 60 秒的 30 Hz 动画和 150 秒 viewer 期限。**3687 个 AU 全部顺序接收、
解码、成功 Present，并有对应的 host ACK／native 交付回执**；交付许可峰值仍为 1。
没有 FIFO 恢复、解码序号缺口、恢复 IDR 请求、transport media_loss／reset 或
动画期间 VT drop。`process-exit.json` 的退出码为 0，包含日志排空与收尾成功。

同一轮后台文件写入仍出现 **602.623 ms** 和 **1338.713 ms** 两次长停顿；
各自期间 decoder 继续完成 16、37 帧，Present 成功 17、38 次，没有触发恢复。
对应调用方入队成本为 113、68 μs。114 条 `journal_stall` 包含后续记录的排队等待，
不能称为 114 次 UI／decoder 阻塞；也没有采集日志队列峰值，不能臆测其数值。
这组证据确认本轮将长文件调用与媒体处理隔离，而不是把文件系统本身变快。

同条件已呈现热帧的 Windows 收齐到 Present 返回，p50 / p95 / p99 为
**1.044 / 1.285 / 1.589 ms**，前一同步整条写入版为 1.065 / 1.519 / 32.558 ms。
这仅描述客户端一段处理时间；Mac capture 到编码结束仍为 27.124 / 45.697 ms
（p50 / p95），不能相加分位数或宣称这是输入到物理显示的总延迟。
完整对照见 `fixture-video04/comparison03-04.json` 和 `SUMMARY.md`。

10:36 已用相同冻结客户端重新打开 Safari PID 9215/window 982，入口
`phase6/Start H264.cmd`，本轮记录在 `phase6/manual/video-20261014-103623-978`。
Windows PID 105944，三端 duration 均为 0；已确认原 2648×2158 Retina 内容成功
解码／Present，初始为 VIEW ONLY，不自动 Claim／Activate。
用户可用 F6 → F8 后测试英文输入、滚动和拖动；本窗口不包含 JPEG／IMK 的中文
输入法路径。150 秒 Canvas 稳定性结果不能替代这个较大 Safari 窗口的输入手感验收。

### Safari 交互时频繁退回 VIEW ONLY

用户反馈可能更跟手，但经常刚开始操作就退回 VIEW ONLY。对
`manual/video-20261014-103623-978` 的 6134 条完整日志快照，8 轮 claim 中有
7 轮遇到 `Session point is covered by another app or a non-target overlay`；
18 次拒绝各触发一次客户端 release，其中 11 次属于同轮重复释放。
另一轮是正常 Windows 失焦释放，并补发所持 key 58 的 UP。

VNC 截图确认实际 Mac 桌面中央有系统弹窗：AnyRemote Mac Video Lab 请求绕过
系统窗口选择器、直接访问屏幕和音频。窗口信息显示它属于 UserNotificationCenter
PID 15771/window 1666，layer=8，矩形 (734,222)–(994,586)，位于 Safari window 982
之上；前台 APP 仍是 Safari PID 9215。几个失败前最后成功的鼠标位置与其边界吻合。
失败请求没有记录坐标，因此不能精确还原每一条被拒绝的动作。

这是单 APP 捕获与会话输入的可见性差异：视频仍展示未遮挡的 Safari 内容，输入
却投递到真实桌面。既有 `InputSession.topVisibleWindow` 正确阻止事件进入其他
应用／系统覆盖层；不能为消除 VIEW ONLY 而跳过此保护。屏幕录制 preflight=true
也不足以证明没有待处理的系统确认。证据截图和窗口快照位于 `phase6/input-ownership01/`，
输入时序见原手动运行目录的 `input-rejections-summary.json`。

用户授权后，已通过浏览器 VNC 点击 Allow。后续桌面截图 `allow-css.png` 确认
提示消失；2026-10-14 11:03:16（上海）的 CGWindowList 新采样确认 window 1666
及 UserNotificationCenter 的在屏窗口均已消失，Safari 的 PID、窗口和矩形未变。
原 build04/native PID 23321、host PID 22649、Windows viewer PID 105944 保留运行，
没有为此修改输入保护、重编译或重启。窗口快照和时间说明见
`phase6/input-ownership01/after-allow-evidence.md`。

随后用户反馈“操作正常，没有再变 VIEW ONLY”。基线之后的 2427 条完整日志中，
epoch 9 持有控制约 26.164 秒：pointer 成功 1548 次（包含 407 次 drag、8 对 down/up），
scroll 成功 322 次；旧弹窗矩形内有 495 次坐标输入成功，零输入拒绝、零
`native rejected input` 释放。只有一条 `local focus/capture/queue lost` 本地释放，
native 补发 key 58 的 UP 后清理完成；当前日志未细分该本地释放原因。
新增解码和 Present 各 270 次，没有媒体丢失、恢复请求或断连事件。
本段没有 activate 成功回复，也没有英文字符按键序列，因此不将本轮扩展为新的
英文输入验收。完整统计见 `phase6/input-ownership01/after-allow-input-summary.json`。

本轮还暴露实验 UI 的可观测性问题：拒绝原因短暂写入标题后，会被每次 poll 的
通用 VIEW ONLY 覆盖。后续应持续显示退出控制的原因，并按输入 epoch 关联 pending
响应，避免同轮重复释放或旧回复影响新控制。正式 Windows 对真实输入落点拒绝
同样会清理输入，不应将“忽略遮挡继续控制”作为对齐方向。

### 可交给 Windows 会话的性能验证

正式 Windows 的帧日志已按
首帧／关键帧／每 60 帧采样（`apps/debug-client/src/video_view.rs`），输出路径也
不同；不能直接宣称存在同一个未缓冲 File 问题。可交由 Windows 会话重点验证
以下两处，尚未修改正式 Windows 源码：

- `apps/debug-client/src/client.rs::emit` 同步更新控制台、序列化 stdout 并 flush；
  `viewer_ui.rs::log` 用同步 `SendMessageW` 更新编辑控件。先记录这些调用耗时与
  卡顿的关联，证实阻塞后再考虑有界输出线程和减少重复 UI 更新。现有控制台
  128 Ki UTF-16 容量限制只限制存储量，不保证每次调用延迟。
- `client.rs` 在 UI 处理视频时直接进入 `video_view.rs` 的解码流程，解码等待
  上限为 2 秒。Mac 实验已经将解码放在独立线程，保留有界压缩帧 FIFO，仅让
  已解码 GPU 图像使用最新槽。Windows 可沿用这个边界并分别观测 Present；
  现有 `Present(0)` 不能证明不会阻塞。逐帧递增的状态计数也使文本变化检查
  每帧触发，应一起检查它的 UI 成本。

## 外部依据

- [Apple 低延迟码率控制](https://developer.apple.com/documentation/videotoolbox/kvtvideoencoderspecification_enablelowlatencyratecontrol)
- [Apple VT 压缩回调的状态、丢帧标志与空 sample 语义](https://developer.apple.com/documentation/videotoolbox/vtcompressionoutputhandler?language=objc)
- [Microsoft H.264 decoder 的属性、码流和 DXVA 限制](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder)
- [Microsoft LowLatencyMode 属性与 H.264 decoder 的 VT_UI4 类型](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode)

这些文档用于解释实验条件；最终可用性和性能仍需具体构建及现场采集验收。
