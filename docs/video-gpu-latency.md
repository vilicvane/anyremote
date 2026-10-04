# GPU 视频与延迟实测

这是 2026-10-04 的历史基线。2026-10-05 的完整 GPU 颜色路径、稀疏 alpha 与最新验证见 [GPU 图像传输与延迟验证](video-gpu-pipeline.md)。

2026-10-04，App Sandbox GPU VM + NVIDIA H.264 MFT，客户端为主机原生 Windows 程序。结论是：加码率不能替代缩短图像处理路径。默认保留 QP 18、最多两帧等待解码确认；客户端新增 D3D11 解码和显式软件解码选项。没有添加采样或呈现计时器。

## RustDesk 源码参考

调研固定到以下提交，避免把随后变化的实现当作本轮依据；没有引入 RustDesk、FFmpeg 或 NVENC SDK 依赖。

- [RustDesk video_service.rs，e5bc204](https://github.com/rustdesk/rustdesk/blob/e5bc204fe4dacc4db9c3cdb1f1338813986c89e7/src/server/video_service.rs)：采集根据编码器的 `input_texture()` 选择纹理输出。这个边界能避免采集后先读回整张 CPU 图像。
- [hwcodec GPU 编码，febec27](https://github.com/rustdesk-org/hwcodec/blob/febec27e1b40bb9fbbae02e9c59b71ac824b9fe1/cpp/ffmpeg_vram/ffmpeg_vram_encode.cpp)：D3D11 纹理在 GPU 上转换为 NV12，再交给编码器。
- [hwcodec GPU 解码接口](https://github.com/rustdesk-org/hwcodec/blob/febec27e1b40bb9fbbae02e9c59b71ac824b9fe1/src/vram/decode.rs)：返回纹理及尺寸，让后续绘制继续使用 GPU 图像。
- [hwcodec 编码配置](https://github.com/rustdesk-org/hwcodec/blob/febec27e1b40bb9fbbae02e9c59b71ac824b9fe1/cpp/common/util.cpp)：无 B 帧、低延迟标记，并按后端设置 NVENC delay=0、QSV async_depth=1 等选项。速度预设与码率是不同的参数。我们的 MFT 路径已有低延迟、无 B 帧和 QualityVsSpeed=0 请求，不能直接照搬 FFmpeg 的参数名称。
- [RustDesk video_qos.rs](https://github.com/rustdesk/rustdesk/blob/e5bc204fe4dacc4db9c3cdb1f1338813986c89e7/src/server/video_qos.rs)：把观测延迟与基准 RTT 比较，再调节码率及帧率。值得保留的是反馈思路；其周期性控制方式没有加入本项目。本项目继续用图像事件和解码确认唤醒处理。

对本项目最有价值的后续方向是贯通 GPU 纹理接口。单 APP 还有精确 alpha、独立弹出层、本地输入法叠加和 DPI 裁切，必须一并保留；不能只把桌面视频路径移植过来就认为完成。

## 本轮实现

按 [Microsoft D3D11 解码文档](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation) 为 H.264 MFT 提供受多线程保护的 D3D11 设备、DXGI device manager，并维持低延迟逐帧输出。确认输出是 `IMFDXGIBuffer` 后才报告 D3D11 后端。

初始化失败或首个 IDR 解码失败可重新建立软件解码器，回放同一个完整 IDR。已有参考链之后的失败会关闭流，防止把 P 帧送入空解码器。设备管理器随解码器持有；尺寸、几何代际变化时重新建立解码器。首帧立即输出、时间戳、NV12 布局、透明度和包边界校验继续生效。

客户端增加 `--software-decode` 和 `--video-in-flight 1..4`；状态记录 `decoder_backend`、`decoder_fallback` 和帧额度。界面分别标出编码和解码后端。当前硬件解码仍回读 NV12、在 CPU 上转换 BGRA 后上传绘制，因此没有宣称零拷贝。

## 参数对比

同一个专用 Edge 实例运行本地动画页面，逐次提交字符切换中央黑白区域。每项、每尺寸 16 次，测量从真实客户端输入队列入口到匹配像素提交给 DirectComposition，排除物理按键、系统 IME 转换、显示器扫描。所有操作在主机隐藏桌面完成；测试期间没有并行编译。

最终测试保存所提交图像中央九个像素及坐标，避免每帧写约 30 MB 的 4K 图像。它仍核对实际 BGRA，不以输入 ACK、标题或帧时间戳代替图像。诊断队列仍有界，丢失证据立即使测试失败。全图诊断选项保留给其他测试。

| 配置 | 1600×1000 中位数 | 3814×1956 中位数 | 持续动画 4K fps | 4K 实际 Mbps |
| --- | ---: | ---: | ---: | ---: |
| QP 18，软件解码 | 69.0 ms | 166.5 ms | 27.0 | 8.4 |
| QP 18，D3D11 解码 | 71.9 ms | 161.7 ms | 28.2 | 8.7 |
| QP 16，D3D11 解码 | 72.6 ms | 166.1 ms | 25.2 | 8.5 |
| CBR 12 Mbps，D3D11 解码 | 72.2 ms | 158.0 ms | 27.1 | 14.4 |
| CBR 24 Mbps，D3D11 解码 | 73.0 ms | 166.8 ms | 26.5 | 14.7 |
| CBR 48 Mbps，D3D11 解码 | 73.0 ms | 150.8 ms | 27.3 | 16.0 |

重复 QP 18 后，软件解码为 68.9 / 164.0 ms，D3D11 为 72.2 / 146.9 ms。同一个硬件解码配置自身的 4K 中位数相差约 15 ms，不能据此宣称 48 Mbps 有稳定的延迟优势。吞吐单独测量连续至少 60 帧；实际码率受内容、关键帧和 alpha 影响，配置值不是严格带宽上限。

独立色块编解码测试中，排除首帧后，4K 解码加 NV12 回读平均约 14.1 → 10.1 ms；1600×1000 则是 3.1 → 6.5 ms。硬件路径有同步和回读开销，小图像并不占优。它为后续纹理直通提供基础，本轮整体收益有限。

把等待解码确认的帧数从 2 减到 1，4K 吞吐从约 28.2 降到 15.5 fps；小窗口输入延迟也变差。它限制了编码、解码的重叠，故没有修改默认上限。额度只约束尚未确认的帧，原始采集仍只保留最新图像，不积累无限队列。

1600×1000 中英文字图横向移动 30 帧的 RGB 平均均方误差：QP 18 为 33.56，QP 16 为 33.14，CBR 12 / 24 / 48 Mbps 为 33.09 / 32.56 / 32.50。QP 16 数据量约增加 11%，编码耗时约 2.0 ms、基本不变。加码率可以改善量化损失，但 H.264 NV12 的 4:2:0 彩色细字损失仍在。

## 证据与复现

证据根目录为 `artifacts/video-gpu-20261004/`：

- `latency-final-*`：完整参数对比及 QP 18 两组重复，各尺寸 16 次。
- `stream-clean-*`：持续动画、奇数尺寸和独立右键菜单；`stream-hw-one` / `stream-sw-one` 为一帧额度对比。
- `probe-clean-*.json`：真实硬件与软件解码、立即首帧、连续帧颜色和奇数尺寸。
- `text-*.json` / PNG：质量测试原始数据和首帧图像。
- `window-test`：10 项窗口状态与 DPI 回归。
- `ime-test`：10 项真实客户端、远端 TSF 与 96/144/192 DPI 组合用例；`audio-test`：14 项 Opus/PCM、静音和切换无积压检查。
- `final-stream`：新版最终二进制的三种尺寸与右键菜单回归；`restoration.json`：实验后窗口、DPI 和输入释放的恢复结果。

12 项库测试、103 项客户端测试与本轮目标的 Clippy 检查通过。硬件首帧、奇数尺寸、alpha、流代际和显式软件解码已实测；没有通过破坏显卡或强制移除设备来验证驱动故障。

早期 `latency-*` 全图诊断曾因异步图片队列满而失败；第一版九点诊断仍占用了全图额度，也出现一次失败。最终九点证据直接进入有界记录队列，不持有整张图像，完整矩阵无证据丢失。失败记录保留，没有与最终矩阵混合汇总。

```powershell
cargo build --release --bin anyremote-app-client --example video_codec_probe
./target/release/examples/video_codec_probe.exe --width 3814 --height 1956 --frames 60 --qp 18
./target/release/examples/video_codec_probe.exe --width 3814 --height 1956 --frames 60 --qp 18 --software-decode

# 先以专用 video-latency-fixture.html?animation 窗口启动远端 APP host。
./scripts/Test-LabVideoLatency.ps1 -Binary target/release/anyremote-app-client.exe -Out artifacts/new-latency -Samples 16 -ClientArguments '--video-qp 18'
./scripts/Test-LabVideoClient.ps1 -Binary target/release/anyremote-app-client.exe -Out artifacts/new-stream -Codecs h264 -VideoQp 18 -VideoInFlight 2
```

下一阶段应让 WGC 纹理直接进入 GPU 色彩转换和编码，让客户端解码纹理直接进入合成器。当前 4K 的回读、CPU 转换、上传及呈现仍占据明显时间；仅调整码率不会消除这些开销。
