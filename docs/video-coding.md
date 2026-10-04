# H.264 视频传输验证

2026-10-04：测试客户端默认使用 H.264 传输主窗口，目标码率为 12 Mbps。菜单、提示和其他独立窗口继续使用 LZ4 无损传输。音频仍由独立连接传输 Opus / PCM。

## 数据路径与延迟

远端 WGC 产生新图像后，现有队列只保留各窗口最新的原始图像。发送线程从队列取出图像，再执行 BGRA → NV12 → Media Foundation H.264。接收线程完整解码每个访问单元，再交给现有 DirectComposition 客户端绘制。UI 可以跳过已解码的旧画面，但不会跳过 H.264 参考帧。

没有添加固定采样周期、补帧计时器或人为等待。编码使用低延迟模式、Baseline profile、无 B 帧、CBR 目标码率；名义帧率 30 只用于媒体类型和默认帧时长，不限制事件到达频率。硬件 MFT 的异步事件通过回调唤醒线程，5 秒期限仅用于终止失效的编码器。

优先尝试系统枚举的硬件 MFT，不可用时使用 Microsoft 软件 H.264。硬件运行失败也会重新建立软件编码链。软件编码不可用或图像超过当前 4096×2304 限制时，明确回退 LZ4；客户端会显示 `H.264 unavailable`，详细原因保存在 host 日志。当前 VM 实测使用软件编码；宿主 NVIDIA 硬件编码已单独完成真实编解码回验。

当前仍有 WGC 的 GPU → CPU 读回、CPU 色彩转换和软件解码。接入硬件编码器不等于零拷贝。尤其 VM 未暴露硬件编码器时，4K 的软件编码成本依然明显。

## 图像与协议完整性

- 每条连接拥有独立编码器和解码器。尺寸或源几何代际变化时，新流从携带 SPS/PPS 的 IDR 开始；奇数尺寸补齐到宏块边界，显示时按原始尺寸裁切。
- 包头带编码代际、连续帧序号、源几何代际、尺寸和时间戳。接收端拒绝缺帧、重复帧、代际回退和格式突变；任何接收/解码失败关闭当前连接，下一次连接从完整首帧开始。
- 首帧必须立即产出，不能依赖后续帧或 drain 才得到静态 APP 画面。逐帧核对输入、输出时间戳，拒绝重排。
- H.264 只承载颜色。非全不透明图像的 alpha 另用 LZ4 精确保留；编码前取消预乘，解码后重新预乘，保留圆角透明度。辅助窗口继续使用完整无损 BGRA。
- 限制图像分配、编码包、JSON 头及 alpha 大小；解码器配置最大尺寸并验证实际输出类型和缓冲布局。不会根据未校验的远端长度无限分配。
- 本轮协议为 `anyremote-app-demo-v20`，旧版本直接拒绝。诊断客户端仍可以明确选择 LZ4，无须解析 H.264。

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

GUI 客户端支持 `--video-codec h264|lz4`、`--video-bitrate 12000000` 和 `--software-video`。界面显示实际编码器类别及从连接开始累计的图像平均码率；`client-status.json` 的 `video` 包含帧数、字节数、平均 fps、每帧编解码耗时和回退状态。码率包含图像包头与 alpha，不包含外层响应 JSON、辅助窗口、音频或传输层开销。`encode_us` 包含颜色转换、编码和 alpha 压缩，不包含编码器首次初始化；`decode_us` 包含解码和颜色恢复，排除网络读取等待。

测试用浏览器页面通过 requestAnimationFrame 产生持续动画，不使用外部网页或网络资源。自动客户端运行在从不激活的宿主隐藏桌面。测试发送窗口消息，不占用宿主鼠标键盘。

## 结果

VM 为 Windows build 26300；客户端与 VM 的图像经 Hyper-V socket 传输。下表每项取连续 60 帧以上的计数差，两个模式顺序测试同一动画。它反映这台 VM 和测试内容的吞吐，不是所有 APP 的性能保证。

| 实际主窗口尺寸 | H.264 fps | H.264 Mbps | LZ4 fps | LZ4 Mbps |
| --- | ---: | ---: | ---: | ---: |
| 1600×1000 | 58.56 | 6.66 | 58.14 | 259.33 |
| 3814×1956 | 15.25 | 6.74 | 21.06 | 664.35 |
| 1001×1001 | 61.36 | 5.57 | 59.19 | 152.04 |

大窗口请求为 3840×1956，APP 实际宽度受到工作区与窗口边框限制，故记录 3814。接收计数可能包含布局额外更新，不应把 61.36 fps 理解为显示器实际刷新率。

已通过：真实软件/硬件逐帧编解码与颜色误差检查、奇数尺寸、alpha 精确保留、静态首帧、代际重建、同连接辅助窗口穿插、原始帧模式切换、错误序号和包长度拒绝、双模式右键菜单、10 项窗口/DPI 回归、动画同时播放时的 14 项 Opus/PCM 音频检查，以及 10 项远端输入法与 DPI 组合用例。后者使用真实客户端事务入口和远端 TSF，在静态输入框内核对 DOM 组词、提交、取消和还原后继续输入；本轮未重新运行系统中日韩 IME 的全部按键转换用例。

证据位于 `artifacts/video-20261004/`：`codec-*.json`、`stream-test-03/results.json`、`window-test-01/results.json`、`audio-test-01/results.json` 和 `ime-results.json`。第一轮测试遇到诊断文件原子替换的读共享冲突，已改为共享删除方式读取；第二轮过小视口把动画移出可见区域，静态采集没有新帧，已将奇数尺寸用例改为保持动画可见。两次失败均保留原记录。

4K 结果表明软件编码仍是实际限制。下一步的性能工作应测 GPU 图像转换、硬件编码和硬件解码的完整路径，避免把“压缩成功”当作“所有尺寸都更流畅”。精确音画同步、自适应码率和 4:4:4 文字质量模式尚未实现。

实现入口：`src/video_codec.rs` 管理 Media Foundation 与像素转换；`src/video_wire.rs` 管理流代际、编码封装与边界；`src/remote_wire.rs` 处理协商；host 的响应发送线程和 client 的读取线程负责接入。

参考：[Microsoft H.264 encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)、[H.264 decoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder)、[低延迟编码属性](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode)。
