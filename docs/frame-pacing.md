# 帧率配置与帧传输延迟

测试客户端默认 `--max-fps 60`，可设为 1–240；`--max-fps 0` 不限制。`Show-LabThirdPartyClient.ps1 -MaxFps` 提供同一配置入口。配置在连接时协商，修改后重新连接。协议为 v23，两端需要一起更新。

限制作用于服务器每个窗口的采集，包括主窗口和独立弹出层。它限制不同图像的生产频率，不修改客户端物理显示器或远端虚拟显示器的刷新模式。当前实验 IDD 仍为 120Hz。窗口拖动、大小变化和元数据更新也可以触发本地重绘，因此它不是所有 GUI Present 调用的硬上限。

支持 `GraphicsCaptureSession.MinUpdateInterval` 的 Windows 使用系统采集间隔，无新增应用计时器。间隔取 `10,000,000 / fps` 个 100ns 单位并向下取整，避免 0.1us 舍入导致恰好同频的源漏采。缺少该接口时，采集线程仅在有待处理事件且尚未到期时等待一次截止时间，保留池中的最新帧；最后一次更新即使之后静止也会在期限到达时被处理。静止时不周期唤醒，不补发旧帧。该回退必要的等待由可中断消息等待承担，停止、几何变化和消息派发仍可唤醒线程。

图像合并发生在编码前。已编码的 H.264 参考帧不会被任意丢弃。鼠标、键盘、IME 与音频不进入帧率等待。

## 延迟读数

客户端的 `Frame ~… ms (+/-…, to submit)` 是最近实际呈现帧从 **服务器开始获取该帧到客户端 DirectComposition 提交完成** 的估计。它包含获取帧及 GPU 复制、排队、颜色处理、编码、传输、解码和客户端提交，**不包含源画面在 WGC 交付前的等待、输入到 APP 绘制的时间、显示器扫描和像素响应**。不能直接与 input-to-photon 比较。

实测当前 GPU-PV / 远程 IDD 环境的部分 WGC 时间戳换算后比采集线程已获取画面的时刻还晚约 6ms。因此读数使用 `capture_started_us` 这个可直接观测的起点，不把负值归零；原始时间戳及换算后的 `wgc_timestamp_us` 保留在诊断中，尚未断言这种时间戳关系的底层原因。

客户端通过既有输入 ACK 和解码帧 ACK 携带四个时间点：客户端发送、服务器接收、服务器写出响应头、客户端收到响应头。响应头接收时间在解码前记录，服务器驻留时间从 RTT 中扣除。无额外网络探测或定时器。

估计保留最近 32 个样本，选择最近 10 秒内残余 RTT 最小的样本。显示的不确定度包括半个残余 RTT、时间戳量化和明确假设的 100ppm 时钟漂移余量；不代表独立测量的绝对误差上界。异常时间顺序、过大的 RTT、过期样本或负延迟不显示为伪造的零。还没有校准的帧显示 measuring。

每帧只记录首次成功提交，同一图像因鼠标、窗口曝光或状态栏重绘不会增加延迟。状态文件 `frame_latency` 和 `frame_painted` 日志含帧编号、延迟、时钟 RTT、样本年龄和不确定度。静止时保留最后一张已测量图像的结果。

## Windows API 的边界

| API | 能提供的控制 |
| --- | --- |
| [WGC MinUpdateInterval](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.minupdateinterval) | 采集更新间隔；不是某个客户端 VBlank 对应的绝对截止时间 |
| [IddCxAdapterDisplayConfigUpdate / IDDCX_DISPLAYCONFIGPATH](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_displayconfigpath) | 为远程 IDD 选择支持的刷新率、分辨率、DPI；不是逐帧相位控制 |
| [IDDCX_METADATA.PresentDisplayQPCTime](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_metadata) | OS 给出的目标呈现时刻，驱动读取该值 |
| [IddCxSwapChainFinishedProcessingFrame](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/nf-iddcx-iddcxswapchainfinishedprocessingframe) | 通知处理命令已提交，允许桌面继续；文档不保证借此精确触发下一次第三方 APP 渲染 |
| [DXGI waitable swapchain](https://learn.microsoft.com/en-us/windows/uwp/gaming/reduce-latency-with-dxgi-1-3-swap-chains) | 客户端控制呈现队列，事件通知可以接受下一帧 |
| [DXGI_FRAME_STATISTICS](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ns-dxgi-dxgi_frame_statistics) | 本地呈现和刷新时间统计，可用于后续预测显示截止时间 |

这次完成帧率协商及延迟测量，没有实现两台机器 VBlank 相位锁定，也没有把虚拟显示器从 120Hz 改为 60Hz。控制采集间隔不能保证第三方 APP 按我们指定的绝对时刻完成绘制。

## 成熟实现参考

- [Sunshine Windows 采集](https://github.com/LizardByte/Sunshine/blob/master/src/platform/windows/display_base.cpp)按请求帧率安排采集，并处理 59.94Hz / 60fps 等差异；使用捕获时间戳确定采集节奏。
- [Moonlight Qt pacer](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/streaming/video/ffmpeg-renderers/pacer/pacer.cpp)使用本地 VSync，结合有限缓冲和旧帧丢弃安排呈现。[维护者说明](https://github.com/moonlight-stream/moonlight-qt/issues/795)明确指出两端 VBlank 不完全同步。
- [RDP 帧确认](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdprfx/24364aa2-9a7f-4d86-bcfb-67f5a6c19064)让服务器按客户端处理能力节流，建议允许多个在途帧，不逐帧等待网络往返。

这些公开资料能证明帧率协调、客户端呈现节奏控制及背压；不能据此宣称它们持续锁定了两台机器的刷新相位。

## 2026-10-05 验证

证据在 `artifacts/frame-pacing-20261005/`，远端 IDD 保持 120Hz，NVIDIA 硬件 H.264 编码、D3D11 解码、QP 18。每档测试 1600×1000、2560×1440、1001×1001，各观察至少 300 帧，并打开和关闭右键菜单。

| 配置上限 | 三种尺寸实测范围 |
| --- | --- |
| 30fps | 28.53–28.81fps |
| 60fps | 58.36–59.41fps |
| 120fps | 98.77–101.82fps |
| 不限制 | 120.10–120.91fps |

配置表示上限，不承诺固定输出速率。120fps 限制下未达到不限制时的吞吐，原生最小更新间隔的调度仍有改善空间；没有通过把请求值改高来掩盖。略高于 120 的短窗口统计可能受端点时间及交付批次影响，不代表物理刷新率改变。`rate-summary.json` 汇总实际结果。每档三个尺寸及菜单共 16 项通过，连接均未回退软件编解码。

原生静态 EDIT 测试每个尺寸 16 次，共 32 次真实输入/像素匹配全部通过，最后一次更新没有依赖后续动画或补帧。1600×1000、2560×1440 输入到提交的中位数为 27.16ms、26.59ms；这 32 次对应帧的获取到提交平均值为 9.14ms、9.66ms。两者包含的阶段不同，不作为彼此的替代指标。

首次时间戳试验记录在 `fps60/`：WGC 换算时间晚于获取时刻，读数拒绝显示负值。改用实际获取起点后重新测试通过。另一次 `fps60-final/` 的 1600 尺寸通过，但 4K 客户端尺寸请求被约束为 2884×1780，脚本按原期待尺寸超时；后续显式选用上述三个尺寸，未把该失败当成 4K 通过证据。

209 项单元测试、库/二进制/examples 的 Clippy、Rust 格式检查和修改脚本语法检查通过。旧版 Windows 缺少 MinUpdateInterval 的回退有截止时间、消息唤醒及最后帧策略测试，尚未在旧系统实测。

结束后清理了专用测试浏览器和原生窗口，恢复测试会话，并为原用户 Edge PID 1828 / HWND 66406 打开新的 60fps 客户端。确认 DPI/窗口几何就绪、GPU 解码、输入无丢弃或拒绝、音频 ready。隐藏桌面实验曾出现音频设备失效，可见客户端未复现；本次没有修改音频实现。
