# 帧率配置与帧传输延迟

测试客户端默认 `--max-fps 60`，可设为 1–240；`--max-fps 0` 不限制。`Show-LabThirdPartyClient.ps1 -MaxFps` 提供同一配置入口。配置在连接时协商，修改后重新连接。协议为 v23，两端需要一起更新。

限制作用于服务器每个窗口的采集，包括主窗口和独立弹出层。它限制不同图像的生产频率，不修改客户端物理显示器或远端虚拟显示器的刷新模式。当前实验 IDD 仍为 120Hz。窗口拖动、大小变化和元数据更新也可以触发本地重绘，因此它不是所有 GUI Present 调用的硬上限。

支持 `GraphicsCaptureSession.MinUpdateInterval` 的 Windows 使用系统采集间隔，无新增应用计时器。间隔取 `10,000,000 / fps` 个 100ns 单位并向下取整，避免 0.1us 舍入导致恰好同频的源漏采。缺少该接口时，采集线程仅在有待处理事件且尚未到期时等待一次截止时间，保留池中的最新帧；最后一次更新即使之后静止也会在期限到达时被处理。静止时不周期唤醒，不补发旧帧。该回退必要的等待由可中断消息等待承担，停止、几何变化和消息派发仍可唤醒线程。

图像合并发生在编码前。已编码的 H.264 参考帧不会被任意丢弃。鼠标、键盘、IME 与音频不进入帧率等待。

## 延迟读数

客户端的 `Frame ~… ms (clock +/-…)` 现在表示**同一源帧的 WGC 合成时间 → 客户端 DXGI 确认的显示刷新时间**。不再用 `Present()` 返回时间代替显示时间。状态文件的 `frame_latency.source_to_display_ms` 是这个读数，`submit_to_display_ms` 单列客户端提交开始后到显示刷新的间隔。

起点来自 WGC `SystemRelativeTime`，微软将其定义为合成器渲染该帧的 QPC 时间。服务器将它映射到本机单调时钟，再通过两端时钟估计换算。终点来自 `DXGI_FRAME_STATISTICS`：记录每次 `GetLastPresentCount()` 与源 `frame_id` 的对应关系，只有显示统计里的 `PresentCount` 精确匹配时才归属到那一帧。`PresentRefreshCount` 必须等于 `SyncRefreshCount`，才直接使用 `SyncQPCTime`；不根据名义刷新率外推时间，以免跨显示器或 VRR 时虚构结果。

这仍然是**软件呈现时间估计**，不包含显示器面板扫描到某个像素以及像素响应。远端使用虚拟 IDD，没有物理屏幕的出光时刻。当前 GPU-PV / IDD 环境中，部分 WGC 时间戳比采集线程已经获取画面的时刻晚约 6ms；这种关系尚未通过独立观测解释，不能把此读数或 `clock +/-` 宣称为物理测量精度。时钟不确定度只覆盖两端时钟换算的模型，不包含 WGC/显示驱动时间戳本身的误差。

当前读数对应主窗口交换链；使用分层窗口的独立弹出层未纳入这个指标。显示反馈在独立线程等待系统合成时钟。无匹配统计时，必要的 `DwmFlush` 也只在此线程执行，返回时间不作为测量终点。Windows 10 缺少合成时钟 API 时使用 `DwmFlush` 回退。只有存在待确认提交才等待；连续 8 次唤醒没有可靠匹配便清除待测队列，等待下一次真实提交。隐藏、断开的桌面或不可靠的显示统计显示 `Frame: unavailable`，不回退为另一个口径的数字。无新增定时器。

每个源帧只确认一次；跳过的呈现编号不会错误归属到最新网络帧。静止图像、HUD 重绘、窗口曝光、缩放或设备重建不会把旧图像年龄算成新的传输延迟。呈现编号允许回绕，待确认记录上限为 256。窗口大小和显示模式变化会作废待确认关联。HUD 反馈不会形成静止画面的无限重绘循环。

旧的“采集线程开始获取 → 客户端提交返回”指标保留为 `submission_latency.capture_to_submit_ms` 和 `frame_painted.submission_latency`，供流水线诊断。`display_feedback` 单独记录实际显示确认。DXGI 只返回最近一次显示统计；没采样到某次统计并不能证明那帧被丢弃，不能把确认样本数量差直接标成跳帧数量。

客户端通过既有输入 ACK 和解码帧 ACK 携带四个时间点：客户端发送、服务器接收、服务器写出响应头、客户端收到响应头。响应头接收时间在解码前记录，服务器驻留时间从 RTT 中扣除。无额外网络探测或定时器。

估计保留最近 32 个样本，选择最近 10 秒内残余 RTT 最小的样本。`clock +/-` 包括半个残余 RTT、时间戳量化和假设的 100ppm 时钟漂移余量。异常时间顺序、过大的 RTT、过期样本或负延迟不显示为零。静止时保留最后一张已测量图像的结果。

参考：[WGC 源帧时间](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime?view=winrt-26100)、[DXGI 显示统计](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ns-dxgi-dxgi_frame_statistics)、[统计有效性限制](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-getframestatistics)。

## 呈现策略

帧率上限和缓冲策略是两个不同配置。当前保持低延迟路径：编码前合并旧图像、解码后保留最新可用图像，H.264 参考链完整解码。尚未新增策略切换开关。

后续可增加低延迟优先、流畅优先两种策略，并显式配置允许的额外等待上限。低延迟优先不主动为凑齐播放节奏等待；流畅优先允许少量缓冲抵消交付抖动。所谓“额外缓冲 0 帧”不代表 GPU 交换链或网络里没有在途数据。60fps 一帧约 16.67ms，额外等待一帧会直接消耗这个延迟预算。交互产品不允许为保留全部帧而无限积压。

应区分编码前合并、解码后主动跳过、网络丢包、显示反馈缺失，而不是把它们合成一个丢帧数字。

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

## 显示反馈验证（2026-10-05）

`examples/presentation_timing.rs` 使用可见但不激活的独立窗口验证产品的反馈观察器：连续提交、交换链缩放、最后一帧静止、重复呈现。最后的源帧 89 在没有后续新图像的情况下获得显示确认；再次呈现同一源帧不增加样本。证据为 `artifacts/presentation-feedback-observer.txt`。确认样本少于提交数量不作为丢帧结论。

新增单元验证覆盖呈现编号回绕、跳过编号、未知编号、同图重绘、待确认队列上限、异常时间、显示等待计入总延迟、显示端不可用时不回退到提交指标。

真实 VM Edge 客户端证据在 `artifacts/third-party-demo/3b531b76f1e046fe9005af9cd35cfd79/client/`。一次静止更新的源帧 3 测得源合成到显示约 16.42ms，提交到显示约 16.17ms；旧采集到提交约 7.41ms。三个数字起点不同，不能直接相加。这是单帧测量，不能代表平均或尾延迟，也不证明已经实现两端刷新相位同步。

最终客户端记录为 `artifacts/third-party-demo/b48821b648d146dc9904a50e4e574006/run.json`。用户实际操作中的 1772 个有效确认样本：源合成到显示中位数 17.77ms、P95 34.04ms，提交到显示中位数 13.22ms。这是未控制负载的现场采样，不能用于证明相对旧版的性能提升。现场还记录一次几何切换等待新图像期间的指针拒绝，随后 viewport_ready 已恢复；这次没有对输入保护逻辑作修改。

验证结果：23 个库测试、107 个客户端测试通过，clippy 与格式检查通过；Windows 11 可见呈现探针确认最终静止帧、重绘去重与缩放恢复。Windows 10 回退代码已编译，未做该系统的实际显示验证。
