# macOS NativeBridge 实验程序

NativeBridge 是运行在已有 macOS GUI 登录会话中的长期 AppKit helper，为独立
Rust QUIC 实验链路提供本地控制 IPC、ScreenCaptureKit JPEG／硬件 H.264 帧及两种输入路由。
它是研究工具，不是正式产品后台或通用桌面控制服务。

允许绑定的应用仅为 TextEdit（`com.apple.TextEdit`）、Safari（`com.apple.Safari`）
与 MacFixture（`dev.anyremote.research.MacFixture`）。Native 的 `claim` 在省略
`input_route` 时默认 `pid`，使用 `CGEvent.postToPid`；绑定窗口 ID 不会把它变成
窗口专属的投递 API，目标应用仍决定 responder。

实验 GUI 默认选择 `session`（**Foreground session**），用户显式 Claim 后使用
`CGEvent.post(tap: .cgSessionEventTap)`。它向共享登录会话投递，可移动 Mac 的
全局指针并影响全局键鼠状态。当前按互斥控制前台 APP 的方式使用，不提供系统级
本机输入锁或独立输入会话；设备所有者的物理键鼠仍可能干扰它。

捕获 `window`／`app`／`desktop` 与输入路由分别选择：完整桌面捕获不自动改变路由，
单窗口捕获也不消除 `session` 的全局效果。两种路由仍受允许应用与输入租约约束，
不是任意桌面目标的通用输入接口。窗口坐标映射与 session 落点守卫会核对几何及窗口
叠放顺序，但不进行 AX hit-test 来证明鼠标位置属于某个 UI 控件。

## 构建、身份与权限

首次授权前，在 Apple Silicon Mac 上使用 Command Line Tools 构建：

```bash
bash experiments/mac-remote/bridge/build.sh /path/to/lab/build
```

输出为 `/path/to/lab/build/AnyRemote Mac Bridge.app`，bundle ID 为
`dev.anyremote.research.MacBridge`。编译使用 Swift 5 language mode、显式
`arm64-apple-macos14.0` target，并使用 AppKit、ApplicationServices、ScreenCaptureKit、
CoreImage 和 VideoToolbox。最低部署目标不等于已经在 macOS 14 完成运行兼容性验证。

构建脚本拒绝覆盖已有输出 bundle，对新目录中的 bundle 使用 ad-hoc 签名。它与旧 Mac Probe 是独立身份；
不要为扩展本桥而重建旧 probe。当前已授权的桥构建在本轮设备矩阵中保持冻结，
不要再次运行构建命令覆盖它。相同 bundle ID 不保证重签名后保留 TCC 授权；
此前实验已经出现 System Settings 仍显示启用、但新进程实际无权限的情况。
后续版本需要重新检查运行进程的权限与签名身份，稳定证书签名的升级行为也需另测。

视频实验使用独立构建身份，不替换已授权的 phase3 桥：

```bash
bash experiments/mac-remote/bridge/build.sh /path/to/new-video-build video
```

输出 `AnyRemote Mac Video Lab.app`，bundle ID 为
`dev.anyremote.research.MacVideoLab`。新身份的完整构建、合成自测及解码互通检查完成后，
才冻结该二进制并进行录屏／输入权限授权。仅合成编码自测无需 TCC 或 GUI 启动。

桥显示自己的权限窗口。使用 **Request Screen Capture** 与
**Request Accessibility / Input**，并由设备用户在系统界面允许这个准确的应用。
`status.permissions` 分开报告 `screenCapture`、`accessibility`、`postEvent`。
没有权限时不要把 capture/input 的失败当作目标应用不支持。桥没有安装全局输入监听器，
不依靠 Input Monitoring 识别本机物理按键；本机控制权撤回使用窗口按钮和会话事件。

## 启动

日志父目录和 socket 父目录须已存在。使用权限受限的实验目录、短的绝对 socket base，
以及尚不存在的日志文件；桥拒绝覆盖已有日志或 socket 路径：

```bash
bridge_lab="$HOME/anyremote-lab/bridge"
mkdir -p "$bridge_lab/run" "$bridge_lab/results"
chmod 700 "$bridge_lab" "$bridge_lab/run" "$bridge_lab/results"

open -g -n -W '/path/to/lab/build/AnyRemote Mac Bridge.app' --args \
  --socket-base "$bridge_lab/run/bridge" \
  --log "$bridge_lab/results/bridge-01.jsonl" \
  --duration 7200
```

`--socket-base` 与 `--log` 必须是绝对路径。`--duration` 默认 3600 秒，接受
`[0, 7200]`；`0` 不设置到期计时器，正值到期进入强制退出路径。此期限由主事件循环的计时器触发，不能保证在
系统睡眠或主线程阻塞时按墙钟准点完成。`open -W` 会等待应用结束，可从另一个终端
启动 Rust host。它的退出码不能代替桥日志中的结果。

`-g` 不覆盖应用自身的显式激活逻辑：桥启动时会显示并激活权限窗口。就绪事件为
`bridge_ready`，包含 PID、socket base、权限快照和配置期限。GUI helper 必须位于
被研究用户的图形登录会话中；普通 SSH 进程与该会话不能直接视为等价。

视频选项为 `--codec jpeg|h264 --fps 1..60 --bitrate 100000..200000000`；码率单位为
bits/s。默认 `jpeg`、15 fps；选择 H.264 后默认 30 fps，两者默认码率参数均为 8,000,000 bits/s。JPEG 仍使用 quality 0.8，码率选项只
用于 H.264。SCK 的最短帧间隔不是实际帧率保证，静止内容可以没有新回调。
H.264 的最大关键帧间隔为 120 个编码帧，默认 30 fps／8 Mbps／GOP 120 与正式 Windows host 一致。

## H.264 编码与离线互通实验

H.264 使用 VideoToolbox 的 `RequireHardwareAcceleratedVideoEncoder=true`，不回退软件。
默认 `--h264-mode high-low-latency`，在 session 创建时指定
`EnableLowLatencyRateControl=true`，设置 `RealTime=true`、`AllowFrameReordering=false`
和 `H264_High_AutoLevel`。`--h264-mode constrained-baseline|high` 保留普通模式的受控对照入口，
其中普通模式在本轮 Windows MF 解码器上不能即时输出首帧，不作为默认互通路径。

`hardware_verified` 专指 `UsingHardwareAcceleratedVideoEncoder` 布尔属性成功读回为 true。
实测低延迟模式选中的 `com.apple.videotoolbox.videoencoder.h264.rtvc` 在创建、配置、准备、
首帧输出后均返回 `kVTPropertyNotSupportedErr`（-12900），encoder list 也没有相应硬件标志。
这一精确组合允许继续，记录 `hardware_required=true`、`hardware_verified=false`、
`hardware_evidence=apple_low_latency_contract_and_rtvc_encoder_id`、实际 `encoder_id` 和
`verification_unavailable_reason`；不把属性不可用写成 true。依据是 Apple 对该模式的
硬件编码契约与实际编码器身份，而非成功的布尔读回。明确 false、其他错误、未知 ID 或
未选择低延迟模式仍拒绝；普通模式必须读回 true，证据字段为 `using_hardware_property_readback`。

编码结果按实际 NAL type 5 判断 IDR；每个 IDR 前附 format description 中的 SPS/PPS，
每个 payload 是一个完整 Annex B access unit。没有手改 SPS 或把 force-keyframe 请求当作已恢复。

SCK queue depth 为 3；线上 H.264 使用一份编码及交付信用：上一 AU 收到 host 的交付结果前，
不提交下一次编码。期间只替换一张尚未编码的最新画面，另保留最近源图像供静态画面恢复
（通常与待编码画面共享）。在编码前覆盖待处理图像不会丢参考帧。离线 encoder self-test
默认直接输出，不等待 host；JPEG 仍使用 latest 策略。
测试 M1 编码器拒绝可选 `MaxFrameDelayCount` 的 0 和 1（OSStatus -12900）；实现以
每次仅提交一帧并立即 `VTCompressionSessionCompleteFrames(当前PTS)` 排空来约束在途量，
这个调用在私有编码队列执行，不使用睡眠或等待下一幅源画面凑批。

`request_keyframe` 控制操作记录恢复请求；若没有新 SCK 画面，它对唯一保留的最近图像
重新编码，使用新的单调 `pts_100ns` 和传输 `seq`。返回 `recovery_confirmed=false`，
接收方仍须等到真实 IDR。host 交付失败保持编码代次，并使下次实际编码强制 IDR；没有新捕获时，
每张最新源图像最多自动重播一次。此重播再次失败后，等待新捕获或显式恢复请求，不自行循环。
本地输出被拒绝不会自动重播；真正的 VT／像素准备／Annex B 处理错误使编码器状态失效，
下次提交重建 session 和 codec generation。接收方检测 `codec_sequence` 缺口后请求恢复，
并在收到 IDR 前拒绝依赖缺失参考帧的增量帧。

VT 的 `status=noErr + frameDropped` 是合法的源帧丢弃，允许 sample 为空：记录
`video_frame_dropped`，保留编码 session，不预留交付信用、不满足待定 IDR 请求，也不增加
输出 AU 序号。非零 status，或没有 drop 标志却缺少 ready sample，仍作为处理错误。
当前实现不自动反复提交被丢弃的源；若最后一张静帧被丢弃且之后没有新捕获，保留 latest
只能供显式 `request_keyframe` 恢复，不能保证这张最终状态已经显示。
[Apple 输出回调契约](https://developer.apple.com/documentation/videotoolbox/vtcompressionoutputhandler?language=objc)
与 [WWDC21 低延迟码控说明](https://developer.apple.com/videos/play/wwdc2021/10158/)分别确认合法 drop 和码控可丢帧；
不能由此推定 RTVC 私有算法的具体阈值。

2026-10-14 的隔离诊断中，2648×2158／60 fps／12 Mbps 静态四色图在旧 build10 和
build03 都于第 2 次提交收到合法 drop，排除了交付信用改动造成的回归。仅修正 drop
处理、保留参数与 session 后，120 次提交产生 119 个连续 AU 和 1 次 drop；Windows
119 帧解码、颜色及丢参考帧恢复检查均通过，证据位于
`artifacts/mac-remote-20261014/phase6/vt-drop-diagnostic/continue-60-12m/` 与
`phase6/decode-drop-continuation01/`。这是静态合成验收，不是动态桌面帧率或末帧必达保证。

可见图像在编码缓冲的左上，右／下区域补黑；`coded_width/height` 各为
`max(48, align16(visible))`，与 Windows 公共 video 库的 `StreamDescription.coded_size`
约定相同。`width/height` 和输入映射仍表示可见图像，不能用补齐尺寸映射鼠标。

| 字段 | 视频语义 |
| --- | --- |
| `codec` | `jpeg` 或 `h264`。本地 IPC 的 payload 格式据此选择。 |
| `seq` / `capture_seq` | `seq` 在每个实际输出图像／AU 处递增，包括静帧恢复；`capture_seq` 保留来源 SCK 回调编号，恢复时可以重复。 |
| `codec_generation` / `codec_sequence` | H.264 session 重建时新建正递增代次；每个实际 Annex B AU 分配从 1 开始的连续序号。合法源帧 drop 不占号，输出后传输丢失仍留下可检测的缺口。几何／源代次变化会重建 session。 |
| `encoder_submission_id` | 独立的 VT 原始帧提交编号；用于把 drop 日志与实际产出区分，不作为客户端参考依赖序号。 |
| `is_keyframe` | 实际 AU 含 NAL type 5；不取 force 请求值或仅依赖 sample attachment。 |
| `frame_rate` | `[fps,1]` 的配置值，不是测得的实际交付率。 |
| `pts_100ns` / `duration_100ns` | AU 的单调展示时间与配置帧间隔，100 ns 单位。 |
| `reencoded_latest_image` | 静态恢复重新编码了旧源图像，不能据此统计成一次新捕获。 |
| `hardware_required` / `hardware_verified` / `hardware_evidence` | 要求硬件、布尔属性是否读回 true、实际采用的硬件证据三者分别记录；RTVC 的属性不可用不伪装成读回成功。 |

`timings` 包含 `capture_pts_ns`、`capture_callback_ns`、`encode_start_ns`、`pixel_prepare_start_ns`、
`pixel_prepare_end_ns`、`vt_submit_ns`、`encode_end_ns`。像素准备时点覆盖 buffer 分配及 CI 渲染，
位于 session 配置完成后、VT 提交前；不把它直接解释为 GPU 硬件执行时间。
`timings_clock=mac_mach_absolute_time_ns`；`capture_pts_ns` 由 SDK 明确属于 mach absolute
time 的 SCK `displayTime` 转换，其他时点使用同域 host clock，睡眠不计入此时钟。
`encode_start_ns` 在图像转换／session 初始化前，`encode_end_ns` 在编码完成回调进入时。
静帧恢复保留原捕获时点，另记录本次编码时点。Mac 这些时间不能直接与 Rust host 或 Windows
进程相对时间相减；网络时钟估计也不会自动把独立 native 时钟变成 host 进程时钟。

合成自测直接调用 bundle 内可执行文件；不创建 NSApplication、socket 或录屏对象：

`--codec h264 --delivery-self-test` 另外验证信用状态和真实合成编码：错／重复／旧 peer 回执、
等待 ACK 时原始画面合并、失败后静帧真实 IDR、自动重播上限、显式恢复、连续 clear 保留旧传输占位、重连退休信用。
此测试不依赖网络和 TCC；它不能替代 host 超时及客户端 FIFO 的独立验收。

```bash
'/path/to/new-video-build/AnyRemote Mac Video Lab.app/Contents/MacOS/MacBridge' \
  --encoder-self-test /absolute/new-output-directory \
  --codec h264 --fps 30 --bitrate 8000000 \
  --test-frames 60 --test-width 641 --test-height 359
```

输出目录须不存在、父目录已存在。`--test-frames` 表示 2..600 次提交，尺寸为 48..4096。生成
`manifest.jsonl`、每帧独立的 `frame-NNNN.h264` 和 `encoder.jsonl`。manifest 为线上帧
metadata 加相对 `file` 路径；含四个内部颜色样点、BGRA 期望和有损容差 40，供 Windows
离线硬件解码回读验证方向、颜色及可见裁剪。中间一帧只发 keyframe 请求而不提交新图像，
断言首个实际 IDR 和恢复请求对应的实际 IDR、`submissions = outputs + drops`、输出
`codec_sequence` 连续及传输序号严格递增。合法 drop 计入结果，不忙循环补足输出数。
编码成功不代替 Windows 解码成功。

2026-10-14 的普通 Baseline `phase5/synthetic03/`、Constrained Baseline `synthetic04/`
与普通 High `synthetic-high01/` 均出现 Windows 首帧 `MF_E_TRANSFORM_NEED_MORE_INPUT`。
Constrained Baseline 修正 DXVA profile 兼容性，但不能消除首帧延迟。普通 CB 连续输入至第
9 帧才输出第 1 帧；SPS 没有 bitstream restriction 声明。只改独立诊断样本的 SPS
重排声明可即时解码，这个实验没有进入源码或最终码流。

官方低延迟 High 的 `synthetic-high-ll03/` 则直接生成 `bitstream_restriction_flag=1`、
`max_num_reorder_frames=0`、`max_dec_frame_buffering=8`。未经修改的 60 个 AU 均在 Windows
逐次输入后立即输出，四个颜色样点通过；IDR 为 1、31，包含无新捕获的静帧恢复。
这些结果验证离线编码／解码互通，不代替 SCK、QUIC、窗口呈现或交互延迟验收。

最终 `phase5/build10` 使用同一低延迟配置；后台合成自测如下。耗时为 Mac 同一时钟下
`encode_end_ns - encode_start_ns`，包含像素转换，首帧还包含 session 初始化；下表依
`phase5/timing-summary.json` 排除首帧统计 p50/p95。自测逐帧等待输出且没有按帧率休眠，配置 60 fps
不是已证明实时捕获／交付 60 fps。

| 数据集 | 可见／编码尺寸 | 配置／数量 | 实际 IDR | 首帧编码／解码 | 热态编码 p50 / p95 | 热态解码 p50 / p95 |
| --- | --- | --- | --- | --- | --- | --- |
| `synthetic-small-final01` | 641×359 / 656×368 | 30 fps / 60 | 1、31 | 360.84 / 46.61 ms | 5.78 / 7.87 ms | 0.446 / 0.884 ms |
| `synthetic-1080-ll01` | 1921×1079 / 1936×1088 | 60 fps / 120 | 1、61 | 372.67 / 41.26 ms | 11.76 / 14.48 ms | 0.348 / 0.546 ms |

两组都断言输出 `seq` 递增；静帧恢复的 `capture_seq` 分别保留 30、60，输出 `seq` 为
31、61。Windows `decode-small-final01` 和 `decode-1080-final01` 已分别完成 60/60、120/120
逐输入立即解码及四点颜色验证；主动跳过真实 P 帧后先返回 `MissingKeyframe`，后续 IDR
恢复通过（`recovery_checked=true`）。manifest 保留逐帧时间及硬件证据。Windows 测得的是
本机解码耗时，不能与 Mac 编码时间直接跨时钟相减，也不包含 QUIC 或显示呈现等待。

API 依据：[硬件编码属性](https://developer.apple.com/documentation/videotoolbox/kvtcompressionpropertykey_usinghardwareacceleratedvideoencoder)、
[压缩 session 生命周期](https://developer.apple.com/documentation/videotoolbox/vtcompressionsession-api-collection)、
[SCK displayTime](https://developer.apple.com/documentation/screencapturekit/scstreamframeinfo/displaytime)
及设备 SDK 15.5。Apple 的 [低延迟码率模式](https://developer.apple.com/documentation/videotoolbox/kvtvideoencoderspecification_enablelowlatencyratecontrol)
与 [WWDC21 官方讲解](https://developer.apple.com/videos/play/wwdc2021/10158/)说明其硬件编码与
单帧输入／输出契约。[Chromium 固定版本的实现](https://chromium.googlesource.com/chromium/src/+/e102d7cb9bd8a6b610ca361cd9f07a7d434e9af6/media/gpu/mac/vt_video_encode_accelerator_mac.mm)
也记录 RTVC 两种硬件属性缺失，并按精确 encoder ID 识别；这是交叉依据，不能替代本机属性读回。

## 本地 IPC 与有界队列

桥创建两个 `AF_UNIX/SOCK_STREAM` 端点：

| 路径 | 内容 |
| --- | --- |
| `BASE.control.sock` | 每行一个 JSON 控制请求、回复或事件；请求使用 `id` 关联回复。 |
| `BASE.frames.sock` | `u32be metadata长度`、UTF-8 JSON metadata、`u32be payload长度`、payload bytes，连续重复；codec 由 metadata 指定。 |

进程使用 `umask 077`，日志与 socket 权限为 `0600`；socket 父目录应由启动方设为
`0700`。这是同一用户下的本地 IPC 权限边界，不做应用级身份认证，也不保证同用户的
其他程序无法连接。网络认证与远端客户端身份由独立 Rust host 负责。每种端点最多接受
一个 peer；任一端点断连会关闭另一端、撤回输入、清除排队请求并停止当前捕获，然后才
允许重新连接。重新连接后必须重新 attach 和 claim。

H.264 host 内部回执写入当前 control socket，格式固定为：

```json
{"type":"video_delivery","seq":1,"codec_generation":1,"codec_sequence":1,"delivered":true,"reason":"transport receipt"}
```

它没有 `id`，native 不返回普通控制回复。三个序号必须是正整数，`delivered` 必须是布尔值，
`reason` 最多 4096 UTF-8 bytes。host 在该 AU 的 QUIC `stopped()` 成功或 2 秒交付期限失败后
发送一次结果，并禁止远端客户端伪造此内部消息。native 还核对当前 control peer 的 UUID 与
等待中的完整三元组；错序号、旧连接、重复回执只记日志，不增加信用。同一 peer 内的 clear／
重新 attach／尺寸变化只清除旧源，仍等待已经发出 AU 的回执归还传输占位；旧结果不能恢复旧画面，
下一张使用最新源和新 codec generation。只有 peer 变更／断连会直接退休旧占位。
尚未交给 IPC 的 AU 若在 clear 后被本地输出检查拒绝，按精确 AU 撤销占位，不等待不存在的回执。
帧还带一个不在线上传输的目标 peer UUID；IPC 在同一锁内核对当前 control 身份并取得对应 frames
peer，防止跨断连暂停的旧回调把画面发布到新连接。
回执表示传输接收结果，不能当作解码或用户已看见。没有 host 回执会保持一份等待信用，
不会定时编码；host 负责有界发送期限，连接关闭则立即退休信用。

当前资源限制：

- 控制接收累计缓冲最多 64 KiB；非法 JSON 或超限会断开。回复编码小于 64 KiB，
  超限回复改为错误。发送端应逐条发送小请求，不把这个限制当作允许无界流水线。
- 主线程最多保留 64 条待处理请求；达到上限时关闭 peer。
- 每个控制 peer 最多排队 128 条待写回复；超限会断开。socket 单次阻塞发送设置
  2 秒超时，这不是整个会话或整帧的绝对期限。
- JPEG 帧通道保留一个最新待发送帧；已经开始写出的帧不会被截断替换。H.264 不替换已编码
  AU，正常情况下只有一个 AU 等交付；源切换时允许一张新 AU 在旧写入后等待。若再有待写
  H.264 超过此限，关闭 peer，不静默破坏参考链。metadata 最多 64 KiB，payload 最多 16 MiB。
- SCK 配置 queue depth 为 3，最短帧间隔由 `--fps` 控制（JPEG 默认 1/15 秒、H.264 默认 1/30 秒）。这不是
  交付保证；JPEG 与 H.264 的实验性能需分别测量。

## 控制流程与三种代次

先 `list` 选择允许应用的实际 PID/window ID，再 `attach`。`attach` 的
`mode` 为 `window`、`app` 或显式 `desktop`；窗口模式需要正确 PID 对应的
`window_id`。成功捕获 attachment 才允许这个连接 claim 输入。

`claim.input_route` 接受 `pid` 或 `session`，省略时 native 使用 `pid`；GUI 会明确
发送当前选择，初值为 `session`。路由随租约固定，切换前先用旧路由清理持键／按钮；
`cleanup_pending` 会阻止建立新租约或重新绑定。GUI 改变路由会 release，须重新
显式 Claim，不做自动 fallback。

| 字段 | 语义 |
| --- | --- |
| `control_generation` | 主程序的控制许可代次。`attach`/`status` 和撤回事件报告当前值，`claim` 必须携带客户端实际观察到的当前值；旧排队 claim 不能跨本机撤回重新取得控制。 |
| `epoch` | `claim` 返回的输入租约编号。`activate`、`key`、`text`、`pointer`、`scroll` 以及显式 `switch_out` 必须使用当前编号；claim 本身不激活应用。 |
| `mapping_id` | 当前捕获图像与全局屏幕点的映射编号。pointer/scroll 使用可见图像左上原点的像素 `x/y`，旧映射被拒绝；它不是输入控制权。 |

目标变化、detach、捕获失败、断连和本机撤回会使许可或输入租约失效。会话切回
（此前确实观察到 resign）、系统睡眠、目标退出、本机 **Release Remote Control**
按钮和投递权限丢失会撤回；即使当时没有 epoch 或持键，也发出撤回事件，让主程序
递增 `control_generation`。普通应用焦点变化不自动撤回，屏幕睡眠与锁屏也不直接
等同于用户会话切出。返回会话不会自动 claim 或重放此前按下的键。

`session` 的正常键鼠／文本输入要求 `on_console`、`login_done` 且前台 PID 等于
绑定目标；鼠标 move/down 和 scroll 还要求落点的最前方可见、非桌面、非零 alpha
窗口属于目标 PID。此检查按窗口 bounds 判断，透明区域或点击穿透叠层可能被保守
拒绝，并非精确命中测试。检查与投递不原子，不能据此承诺本机和远端并发输入隔离。
普通失焦会使后续 session 输入被拒绝，但不会自动撤销租约；本机接管使用明确的
Release 或会话返回撤回流程。`activate` 单独显式请求前置应用，claim 不自动激活。

`pointer` 的 owned `up` 可不带有效 mapping，使用最后一次鼠标位置，避免窗口搬移
或映射失效阻止释放；session 的这种 UP 也不受前台和落点守卫阻止。普通 key up
仍属于正常输入，失焦后可用 `release` 清理所有自有持键。其他 pointer/scroll 必须
通过当前 mapping 的几何检查。事件是否进入目标控件仍需实测；`posted: true`
始终配合 `deliveryAck: false`。

`text` 只研究最终 Unicode 文本提交，不实现 marked text、客户端原生候选栏到远端
APP 的 composition bridge。原始键、快捷键、文本提交与滚动各自的限制见
[输入实现说明](input-notes.md)。捕获尺度、裁剪、弹层和映射边界见
[捕获实现说明](capture-notes.md)。这些说明中的实现或 API 可用性不代替设备验收。

`switch_out` 是明确单独的研究命令：在当前捕获 attachment、epoch 及
on-console/login-done 条件满足后，尝试私有 `SACSwitchToLoginWindow`。
返回的 `completionAcknowledged: false` 表示没有确认切出完成，更不代表会自动
解锁或返回用户桌面。它不在 claim、attach 或启动时隐式调用。

## 清理、普通退出与强制退出

`release` 首先撤销 epoch，然后只为本桥记录的键和按钮生成 up。一个记录只有在
对应事件创建并调用原路由的 post 后才移出清理台账；投递不是目标收件确认。若权限
撤回或事件创建失败，`cleanup_pending: true` 会保留未投递记录、原 CGEvent source、
目标与路由，阻止 claim/rebind。权限恢复后可以重试 `release`。

- `pid` 清理要求仍能确认原目标身份；无法确认时保留台账。只有确认原应用实例退出，
  才以 `target_gone_no_delivery: true` 丢弃记录，避免向复用 PID 的新进程投递旧 UP。
- `session` 清理使用全局会话 UP，不要求目标仍存活、仍在前台或旧落点仍可命中。
  即使目标退出，也必须补发这些 UP；权限缺失或创建失败仍保持 pending，不能仅因
  目标退出就清账。它可能影响设备所有者当前的键鼠状态；鼠标 UP 也可能完成一次点击
  或拖放，并不撤销此前的 APP 操作。

**Quit Research Bridge** 先进入 stopping 状态，递增控制代次并尝试 release。
若仍有 `cleanup_pending`，程序与台账保持存在，窗口提示恢复 Input 权限后再次
点击 Quit；这时只接受 `status`/`release` 请求，不继续控制或接收新 claim。
清理不再 pending 后，桥关闭 IPC、移除自己创建的 socket、停止捕获并记录
`bridge_exit`。

`SIGINT`、`SIGTERM` 和配置期限（最多 7200 秒）走强制退出路径。它们仍先尝试
release，但若 cleanup pending，会记录 `exit_cleanup_incomplete` 后继续退出，
不能声称目标按键已经释放。普通 Quit 遇到 pending 时也记录该诊断事件，因此还须
结合后续重试、release 与 `bridge_exit` 判断最终结果。单独看到 `bridge_exit`
不等于全程清理无误。`SIGKILL`、崩溃或系统强制终止不能执行这段收尾，也可能留下
socket 路径；先确认旧进程已退出，再单独处理属于该轮实验的遗留路径。

当前文档描述冻结构建的使用与边界，不宣称真实 APP 输入、跨屏点击、会话交接或
QUIC 端到端体验已经全部通过。验收应保留桥日志、客户端结果和目标 APP 的实际变化，
分别记录已完成与未覆盖的场景。
