# H.264 视频传输验证

2026-10-05：测试客户端默认使用 H.264 固定质量模式（QP 18）传输主窗口。硬件路径已贯通 WGC、GPU 色彩转换、编码、解码和 DirectComposition，见 [GPU 路径实测](video-gpu-pipeline.md)。它允许流量随内容变化，不承诺固定带宽。菜单、提示和其他独立窗口继续使用 LZ4 无损传输。音频仍由独立连接传输 Opus / PCM。

## 数据路径与延迟

远端 WGC 产生新图像后，队列只保留各窗口最新的原始图像。GUI 最多允许两张主窗口图像尚未得到解码确认；确认由网络读取线程直接处理，不排进鼠标键盘队列。额度用完时发送线程等待条件变量，原始图像继续合并，输入确认、独立元数据和辅助窗口仍可发送。附着在待发主图像上的元数据随该图像发送。诊断客户端可以协商不使用额度限制。

发送线程取得额度和最新图像，再执行 BGRA → NV12 → Media Foundation H.264。接收线程完整解码每个访问单元后立即归还额度，再交给 DirectComposition 客户端绘制。UI 可以跳过已解码的旧画面，但不会跳过 H.264 参考帧。过期、乱序或未发送帧的确认会使连接失败；连接关闭会唤醒额度等待者。

硬件路径使用拥有独立存储的 GPU 图像，裁切只改变图像视口；GPU 完成取消预乘和 BGRA → NV12。解码后的 NV12 由着色器直接恢复 BT.709 颜色并重新预乘 alpha。普通不透明图像没有 alpha 数据；圆角等少量透明区域只读回、传输对应的 32×32 alpha 块；大面积透明图像使用完整无损 alpha 平面。CPU 回退继续使用 `yuv` 的运行时 SIMD 分派。

默认通过 WGC 系统采集间隔限制到 60fps，`--max-fps` 可配置；老系统仅在有待采集帧时使用截止时间回退，见 [帧率和延迟读数](frame-pacing.md)。不添加周期补帧或静态重发。编码使用低延迟模式、Baseline profile、无 B 帧；媒体类型的名义 60fps 与采集上限是独立设置。硬件 MFT 的异步事件通过回调唤醒线程，5 秒期限仅用于终止失效的编码器。

优先尝试系统枚举的硬件 MFT，不可用时使用 Microsoft 软件 H.264。硬件运行失败也会重新建立软件编码链。软件编码不可用或图像超过当前 4096×2304 限制时，明确回退 LZ4；客户端会显示 `H.264 unavailable`，详细原因保存在 host 日志。原 Hyper-V VM 实测使用软件编码；后续 App Sandbox GPU VM 已接通 NVIDIA 硬件编码与完整客户端，见 [迁移实测](appsandbox-migration.md)。

客户端现已优先使用 Microsoft H.264 MFT 的 D3D11 解码；初始化或首个 IDR 解码失败时回退软件并记录原因。中途失败会关闭当前流，不把缺少参考图像的 P 帧交给新解码器。`--software-decode` 可强制使用软件解码作兼容性排查或对比。编码和解码后端分别显示在客户端和诊断数据中。

正常硬件路径不再回读和上传整张颜色图像；仍有 GPU 内部复制，以及少量 alpha、客户端状态栏的 CPU/GPU 传输。共享 WGC 表面另通过可复用的 1×1 暂存纹理同步源读取，处理 GPU-PV 静态窗口偶发旧画面；实测依据和限制见 GPU 路径报告。软件回退、无损辅助窗口、诊断截图和本地 IMM 组词叠加仍可显式读回颜色图像。远端 TSF 组词保留正常 GPU 路径。[此前的参数对比](video-gpu-latency.md)记录了仅启用硬件解码、尚未贯通 GPU 图像时的基线。

## 图像与协议完整性

- 每条连接拥有独立编码器和解码器。尺寸或源几何代际变化时，新流从携带 SPS/PPS 的 IDR 开始；奇数尺寸补齐到宏块边界，显示时按原始尺寸裁切。
- 包头带编码代际、连续帧序号、源几何代际、尺寸和时间戳。接收端拒绝缺帧、重复帧、代际回退和格式突变；任何接收/解码失败关闭当前连接，下一次连接从完整首帧开始。
- 首帧必须立即产出，不能依赖后续帧或 drain 才得到静态 APP 画面。逐帧核对输入、输出时间戳，拒绝重排。
- H.264 只承载颜色。非全不透明图像的 alpha 另用 LZ4 精确保留；编码前取消预乘，解码后重新预乘，保留圆角透明度。辅助窗口继续使用完整无损 BGRA。
- 限制图像分配、编码包、JSON 头及 alpha 大小；解码器配置最大尺寸并验证实际输出类型和缓冲布局。不会根据未校验的远端长度无限分配。
- 本轮协议为 `anyremote-app-demo-v22`，旧版本直接拒绝。alpha 头明确区分不透明、完整平面和稀疏块；接收端校验块编号、顺序、边界和解压后长度。协商包含质量参数和待确认主图像上限。诊断客户端仍可以明确选择 LZ4，无须解析 H.264。

颜色使用 BT.709 limited-range NV12，即 8-bit 4:2:0。颜色压缩有损，细小彩色文字的边缘可能变软；alpha 的无损不意味着全部颜色无损。目标码率是编码器配置值，不是严格带宽上限：帧率、关键帧、透明通道和内容复杂度都会影响实际流量。

## 可复现实验

```powershell
cargo build --release --bin anyremote-app-host --bin anyremote-app-client --example video_codec_probe
./target/release/examples/video_codec_probe.exe --software --width 641 --height 361 --frames 10
./target/release/examples/video_codec_probe.exe --width 641 --height 361 --frames 10

# 使用已启动的实验 VM 管理通道与 remote IDD 基线。
./scripts/Start-LabAudioDemo.ps1 -AnimateVideo -BinaryDirectory target/release
./scripts/Test-LabVideoClient.ps1 -Out artifacts/video-new
./scripts/Test-LabWindowDecoration.ps1 -Out artifacts/video-window-new
# ApplicationRecord 是 Start-LabAudioDemo 保存的 audio-demo-*.json。
./scripts/Test-LabAudioClient.ps1 -ApplicationRecord <APP记录> -Out artifacts/video-audio-new
```

GUI 客户端支持 `--video-codec h264|lz4`、`--video-qp 18`、`--video-bitrate 12000000`、`--software-video` 和 `--software-decode`。`--video-in-flight 1..4` 可比较等待解码确认的帧数，默认仍为 2。QP 可设为 16–51，越小越清晰；设为 0 才使用 CBR 和 `--video-bitrate`。固定质量模式不以该码率为上限。界面显示实际编解码器类别、质量模式及从连接开始累计的图像平均码率；`client-status.json` 的 `video` 包含帧数、字节数、平均 fps、每帧编解码耗时和回退状态。码率包含图像包头与 alpha，不包含外层响应 JSON、辅助窗口、音频或传输层开销。`encode_us` 包含颜色转换、编码和 alpha 压缩，不包含编码器首次初始化；`decode_us` 包含解码和颜色恢复，排除网络读取等待。

测试用浏览器页面通过 requestAnimationFrame 产生持续动画，不使用外部网页或网络资源。自动客户端运行在从不激活的宿主隐藏桌面。测试发送窗口消息，不占用宿主鼠标键盘。

## 首轮 CBR 基线

VM 为 Windows build 26300；客户端与 VM 的图像经 Hyper-V socket 传输。下表每项取连续 60 帧以上的计数差，两个模式顺序测试同一动画。它反映这台 VM 和测试内容的吞吐，不是所有 APP 的性能保证。

| 实际主窗口尺寸 | H.264 fps | H.264 Mbps | LZ4 fps | LZ4 Mbps |
| --- | ---: | ---: | ---: | ---: |
| 1600×1000 | 58.56 | 6.66 | 58.14 | 259.33 |
| 3814×1956 | 15.25 | 6.74 | 21.06 | 664.35 |
| 1001×1001 | 61.36 | 5.57 | 59.19 | 152.04 |

大窗口请求为 3840×1956，APP 实际宽度受到工作区与窗口边框限制，故记录 3814。接收计数可能包含布局额外更新，不应把 61.36 fps 理解为显示器实际刷新率。

已通过：真实软件/硬件逐帧编解码与颜色误差检查、奇数尺寸、alpha 精确保留、静态首帧、代际重建、同连接辅助窗口穿插、原始帧模式切换、错误序号和包长度拒绝、双模式右键菜单、10 项窗口/DPI 回归、动画同时播放时的 14 项 Opus/PCM 音频检查，以及 10 项远端输入法与 DPI 组合用例。后者使用真实客户端事务入口和远端 TSF，在静态输入框内核对 DOM 组词、提交、取消和还原后继续输入；本轮未重新运行系统中日韩 IME 的全部按键转换用例。

证据位于 `artifacts/video-20261004/`：`codec-*.json`、`stream-test-03/results.json`、`window-test-01/results.json`、`audio-test-01/results.json` 和 `ime-results.json`。第一轮测试遇到诊断文件原子替换的读共享冲突，已改为共享删除方式读取；第二轮过小视口把动画移出可见区域，静态采集没有新帧，已将奇数尺寸用例改为保持动画可见。两次失败均保留原记录。

## 延迟与质量优化实测

使用 `examples/video-latency-fixture.html?animation` 和 `scripts/Test-LabVideoLatency.ps1` 对比旧版 `7bc9243` 与新版。同一个独立 Edge 实例持续绘制动画，每次提交一个字符都会切换页面中部的黑白区域。测试从客户端真实提交队列入口计时，检查已经提交给 DirectComposition 的图像像素；输入 ACK 和窗口标题都不作为画面成功依据。两组各尺寸各 12 次，使用客户端单进程时钟，不依赖 VM 时钟同步。

| 实际尺寸 | 旧版输入到画面中位数 | 新版 QP 18 中位数 | 新版观测最大值 |
| --- | ---: | ---: | ---: |
| 1600×1000 | 86.0 ms | 56.5 ms | 69.0 ms |
| 3814×1956 | 324.3 ms | 290.8 ms | 330.8 ms |

这是重负载下输入到图像提交的比较，包含测试页较大区域变色；不等同于普通文字输入，也不包括物理按键、系统 IME 选词和显示器扫描时间。测试保存图像证据会增加负载，两版使用相同方法。旧版 1600 首次提交为 853.8 ms，其余为 73.6–127.3 ms；不把这次首次开销算作稳定延迟改善。12 次样本不足以推断长期尾延迟。

独立 4K 色块测试中，NV12 → BGRA 平均耗时从约 21.4 ms 降到 7.9 ms。1600×1000 的中英文字测试图，首帧 RGB 均方误差从 CBR 的 39.0 降到 QP 18 的 34.6；20 帧平均误差为 34.0 和 33.6。质量改善主要在首帧，4:2:0 引起的彩色细字损失仍存在，不能宣称无损文字。

质量与吞吐存在取舍：同一持续动画的新版本 QP 18 在 1600×1000 约 55.5 fps、3814×1956 约 12.0 fps；新版本 CBR 12 Mbps 分别约 59.5 和 15.6 fps。QP 18 的这组输入延迟较低，但 4K 连续动画帧率低于 CBR。固定质量的实际流量也不必总大于 CBR。不能把颜色转换的局部提升当作 4K 整体流畅度已经解决。

新版通过待确认额度、错误确认和关闭唤醒测试；SIMD 的范围、透明度及奇数边缘测试；真实 H.264 包与代际测试；以及 VM 的窗口/DPI、辅助菜单、音频和输入法组合回归。证据在 `artifacts/video-quality-20261004/`：`latency-before-03`、`latency-after-02`、`stream-test-02`、`stream-cbr-02`、`text-*.json`、`window-test-01`、`audio-test-01` 和 `ime-results.json`。早期完整测试暴露整张透明图像临时复制的性能回退，已改为分段缓冲；延迟测试驱动也改为等待鼠标手势释放，避免假定移动事件一定产生一次输入确认。失败记录保留。

以上为历史基线。2026-10-05 已贯通 GPU 图像转换、编码、解码与合成，当前结果见 [GPU 路径实测](video-gpu-pipeline.md)。精确音画同步、自适应码率和 4:4:4 文字质量模式尚未实现。

实现入口：`src/video_codec.rs` 管理 Media Foundation；`src/video_color.rs` 负责像素转换；`src/video_wire.rs` 管理流代际、编码封装与边界；`src/remote_wire.rs` 处理协商与解码确认；`src/host_pipeline.rs` 管理待发送图像与额度。

参考：[Microsoft H.264 encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)、[H.264 decoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder)、[低延迟编码属性](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode)。
