# NativeBridge 捕获桥：实现约定与待验证项

日期：2026-10-13。此文件描述新 NativeBridge 的实验实现与查证资料；不是设备验收报告。`CaptureEngine.swift` 不修改旧 probe 的源码、签名或授权身份。本文件首次落盘时尚未在 Mac 编译或运行；编译与设备结果由执行方另行记录。

## 当前最小接口

- `inventory()`：主线程异步枚举，只返回 TextEdit、Safari、MacFixture 的 SCK 窗口，包含 `id/pid/title/rect` 等字段；失败记录错误并返回空数组。
- `attach(pid:windowID:displayID:mode:)`：先检查上述 bundle allowlist。`window` 必须有正确 PID 对应的显式 window ID，使用 desktop-independent window filter；`app` 使用指定显示器上的 `includingApplications` filter，14.2+ 加 `includeMenuBar`；只有显式 `mode=desktop` 才构造完整桌面 filter。未给 display ID 时，优先选择指定窗口重叠最多的显示器，否则主显示器。
- `detach()`：停止捕获、取消合并中的配置更新、移除 AX/显示通知，使映射失效。持有者销毁 engine 前必须调用并等待此方法。
- `snapshot()`：线程安全的当前配置与最近有效映射快照；`mapping_ready=false` 时不得发送依赖画面坐标的输入。
- `mapPoint(mappingID:x:y:)`：主线程调用；`x/y` 是**已裁剪 JPEG 的像素坐标**，左上原点。成功结果是 Quartz 全局屏幕点坐标。浏览器先将 CSS 坐标乘以 JPEG 尺寸与显示尺寸的比例；不要把 DPR 或固定 2x 再混入此接口。

`frame`、`log` 回调可能在串行 capture queue 上发生，接收端必须线程安全。JPEG 回调必须尽快交给有界 latest-frame writer，不能同步等待网络或 UI。`mappingChanged` 合并后派发到主线程；这是失效/可用性变化提示，接收端应再读 `snapshot()`。编码、裁剪都在同一串行队列执行，不为每帧创建 Task。

`mapPoint` 只转换位置，不表示已经获得输入控制权，也不证明该点当前属于目标 App。输入模块仍需处理自己的 ownership/lease、按键释放、窗口激活、模式约束与 session 状态。此文件没有接管或仲裁实现。

## 四种几何不要混用

| 字段 | 单位与用途 |
|---|---|
| `source_rect` | 当前 JPEG 对应的 Quartz 全局点范围；窗口模式来自指定 `SCWindow.frame`，app/desktop 模式来自所选显示器范围并按有效裁剪换算 |
| `filter_content_rect` / `point_pixel_scale` | 建立或更新 filter 时读取的内容点范围与点到像素倍率；用于配置输出分辨率，并非逐帧真值 |
| `buffer_width/height` | `CVPixelBuffer` 的实际像素尺寸；必须符合本轮已提交配置才接受 |
| `content_rect` | SCK frame attachment 原值，保留四个原始数值；不可直接当 JPEG 像素矩形 |
| `pixel_crop_rect` | `content_rect * scale_factor` 后得到的输出像素区域，与 surface 求交后用于裁剪 |
| `width/height` | 实际裁剪 JPEG 的像素尺寸；输入坐标使用这两个值 |
| `scale_factor/content_scale` | 保留附件倍率。前者将内容矩形换成输出像素；后者表达内容为适配输出而做的缩放 |
| `screen_rect_attachment/bounding_rect_attachment` | 存在时原样记录辅助诊断；当前不猜它们与任意窗口家族的关系 |

Apple 的 WWDC22 演示解释如何用三项内容元数据还原源尺寸；Chromium 当前 SCK parser 更明确地先将 `contentRect` 四项乘 `scaleFactor` 得 `visibleRect`，再除 `contentScale` 得源像素尺寸。原始点内容尺寸因此是 `contentRect.size / contentScale`。桥据此验证无阴影、无子窗的 window stream 与所选窗口点尺寸相符；超出 2 点容差则拒绝该帧，记录数据用于定位，不退回固定倍率猜测。[Apple WWDC22](https://developer.apple.com/videos/play/wwdc2022/10155/)、[Chromium parser](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/content/browser/media/capture/screen_capture_kit_device_mac.mm)

CIImage 裁剪使用左下原点，SCK/输入端的画面坐标使用左上原点，因此实现将像素 crop 的 Y 转为 `bufferHeight - crop.maxY`，并将裁剪结果平移到零原点。这个方向必须用真实图像中上、下目标分别点击验证。

窗口大小、位置、最小化、销毁、新窗口/焦点变化由公共 AX 通知触发；显示重配由 `NSApplication.didChangeScreenParametersNotification` 触发。收到事件立即清除有效 mapping，合并异步重查 SCK 并调用 `updateContentFilter` 与 `updateConfiguration`。配置期间不交付帧；前一配置仍在编码的帧在交付前再检查 revision。新的 crop、倍率或 source rect 产生新的 `mapping_id`，旧 ID 严格拒绝。没有按固定周期重新枚举窗口。

输入前还通过 `CGWindowListCopyWindowInfo(.optionIncludingWindow, id)` 核对 window ID、PID 与当前窗口 frame；显示模式则核对 display bounds、active 状态与实际 mode 像素尺寸。该复查弥补通知延迟的一部分风险，但读取几何与注入事件不是原子事务，不能声称消除了移动瞬间的所有竞争。

## 当前捕获与弹层边界

配置为 BGRA、queueDepth 3、最短帧间隔 1/15 秒、无合成鼠标指针、`.best` capture resolution。尺寸使用 `ceil(filter.contentRect.size * filter.pointPixelScale)`，不读取 `NSScreen.main.backingScaleFactor` 猜倍率。`minimumFrameInterval` 不是 15 fps 交付保证；完整帧 JPEG quality 0.8 是临时链路，CPU、带宽和延迟不能代表产品视频编码表现。

window 模式显式关闭阴影、允许窗口移出原显示器 clipping bounds，并在 14.2+ 关闭 `includeChildWindows`。这让首轮单窗坐标映射保持明确；sheet、popover、右键菜单等应先用 app 模式测覆盖，再独立扩展窗口家族几何。app 模式选择的是**一个显示器上的 App 内容**，没有把该 App 跨多个显示器的所有窗口自动拼到一个画面。全局菜单栏的可见内容还依赖前台应用，不能由 `includeMenuBar=true` 推导它一定属于目标后台 App。

SCK 的 `SCWindow` 暴露 owningApplication、windowID、frame、windowLayer 等，没有在此桥中使用的通用父窗 ID。`includeChildWindows` 是 macOS 14.2+ 公共属性；当前官方属性页没有承诺所有第三方 popup/sheet 实现都属于该集合。2022 演示里单窗不包含 popup/child 的描述早于这一属性，不能不加版本边界地当成新版结论。`SCScreenshotConfiguration.includeChildWindows` 是另一个截图接口，其说明也不能替代 stream 实测。[SCWindow](https://developer.apple.com/documentation/screencapturekit/scwindow)、[includeChildWindows](https://developer.apple.com/documentation/screencapturekit/scstreamconfiguration/includechildwindows)、[includeMenuBar](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/includemenubar)

## SDK 与编译边界

已知设备工具链为 CLT SDK 15.5 / Swift 6.1.2；本桥要求 Swift 5 language mode、显式 `-target arm64-apple-macosx14.0`。API 按 Apple 官方 availability 核对：

| 最低 macOS | 本桥用到的公共 API |
|---|---|
| 12.3 | SCStream/filter 基础接口、frame `contentRect/contentScale/scaleFactor/status` |
| 13.1 | frame `screenRect` |
| 14.0 | filter `contentRect/pointPixelScale`、frame `boundingRect`、`captureResolution`、`preservesAspectRatio`、`ignoreShadowsSingleWindow/ignoreGlobalClipSingleWindow` |
| 14.2 | `includeMenuBar/includeChildWindows`；源码使用 availability guard |

这些 availability 支持“SDK 15.5 应有声明”的判断，不等于本地 Windows 上已读取该 SDK 或已经编译通过。当前也不声称 macOS 14 运行验收；设备实际系统是 macOS 27.0.1。主线程 API 使用 `@MainActor`，`NSLock` 保护 frame queue 与主线程间的小块状态；本轮按 Swift 5 编译，不能直接宣称 Swift 6 strict concurrency 已通过。

首轮设备检查应记录：编译日志；所有 allowlist 模式开始/停止；每种倍率上的 frame 元数据和 JPEG；上下角目标点击；窗口搬移前后旧 mapping 拒绝；resize/display change 后新 mapping 恢复；弹层和菜单出现时的画面及 App 归属；退出后停止所有 helper。附件不符合假设时应保留日志再修正几何，不能只凭画面“看起来正常”验收。

## 后续 H.264 / VideoToolbox 桥建议（未实现）

原生 helper 可直接将 SCK 的 `CVPixelBuffer` 送入 `VTCompressionSessionEncodeFrame`，Rust 端只收编码后 bytes 与类型化元数据，再负责 QUIC。SCK buffer 与编码器是否发生内部复制仍需测量；Apple 明确指出使用非 VT pool 分配的像素 buffer 可能增加复制，不能把该路线直接称作零拷贝。[VTCompressionSessionCreate](https://developer.apple.com/documentation/videotoolbox/vtcompressionsessioncreate(allocator:width:height:codectype:encoderspecification:imagebufferattributes:compresseddataallocator:outputcallback:refcon:compressionsessionout:))

初始 SDR H.264 可设 `RealTime=true`、`AllowFrameReordering=false`，编码器 specification 要求硬件加速则失败必须显式上报，并读取 `UsingHardwareAcceleratedVideoEncoder` 验证实际选中硬件。`EnableLowLatencyRateControl` 11.3+ 可另做可选实验；它会限定 High profile、无 B 帧/前瞻并采用无限 GOP，不适合只设置后不说明恢复策略。[RealTime](https://developer.apple.com/documentation/videotoolbox/kvtcompressionpropertykey_realtime)、[AllowFrameReordering](https://developer.apple.com/documentation/videotoolbox/kvtcompressionpropertykey_allowframereordering)、[硬件要求](https://developer.apple.com/documentation/videotoolbox/kvtvideoencoderspecification_requirehardwareacceleratedvideoencoder)、[硬件状态](https://developer.apple.com/documentation/videotoolbox/kvtcompressionpropertykey_usinghardwareacceleratedvideoencoder)、[低延迟模式](https://developer.apple.com/documentation/videotoolbox/kvtvideoencoderspecification_enablelowlatencyratecontrol)

建议 native/Rust IPC 保持两个有界通道：控制请求（attach/update/stop/request-keyframe）与编码媒体。每条媒体包含 stream/generation、frame sequence、CMTime 的 value/timescale、几何 mapping ID、sync 标记、payload 长度；codec config 消息包含像素尺寸、色彩信息、SPS/PPS 和 NAL length 字段大小。AVCC 长度前缀与 Annex B 起始码只能选定一种并明确标识，不能让接收端猜。参数集由 `CMVideoFormatDescriptionGetH264ParameterSetAtIndex` 获取；`CMBlockBufferCopyDataBytes` 可以安全处理非连续压缩存储。[参数集接口](https://developer.apple.com/documentation/coremedia/cmvideoformatdescriptiongeth264parametersetatindex(_:parametersetindex:parametersetpointerout:parametersetsizeout:parametersetcountout:nalunitheaderlengthout:))、[压缩 buffer 复制](https://developer.apple.com/documentation/coremedia/cmblockbuffercopydatabytes(_:atoffset:datalength:destination:))

编码输出 callback 可能异步跨线程；提交帧后不可修改输入像素，VT 会按需要持有 image buffer。停止时停止新提交并处理待编码帧；尺寸变更先建立新 encoder/config generation，再发送可独立解码的 sync frame。keyframe 请求不是成功保证，必须检查实际输出 sync 标记。队列拥塞优先在编码前丢原始帧，不能随意丢弃已经编码的参考帧后继续假设后续 P 帧可解码。[EncodeFrame](https://developer.apple.com/documentation/videotoolbox/vtcompressionsessionencodeframe(_:imagebuffer:presentationtimestamp:duration:frameproperties:sourceframerefcon:infoflagsout:))、[ForceKeyFrame](https://developer.apple.com/documentation/videotoolbox/kvtencodeframeoptionkey_forcekeyframe)、[NotSync](https://developer.apple.com/documentation/coremedia/kcmsampleattachmentkey_notsync)、[CompleteFrames](https://developer.apple.com/documentation/videotoolbox/vtcompressionsessioncompleteframes(_:untilpresentationtimestamp:))

其他一手参考：[Apple 捕获示例与配置更新](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-in-macos)、[frame attachments](https://developer.apple.com/documentation/screencapturekit/scstreamframeinfo)、[filter contentRect](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/contentrect)、[pointPixelScale](https://developer.apple.com/documentation/screencapturekit/sccontentfilter/pointpixelscale)、[captureResolution](https://developer.apple.com/documentation/screencapturekit/scstreamconfiguration/captureresolution)、[ignoreGlobalClipSingleWindow](https://developer.apple.com/documentation/screencapturekit/scstreamconfiguration/ignoreglobalclipsinglewindow)。以上资料访问日期均为 2026-10-13。
