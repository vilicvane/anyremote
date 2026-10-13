# Windows CaptureService 关闭死锁

## 已确认的原因

实验环境为 Windows 26H2 build 26300.9457，CaptureService 与
Windows.Internal.CapturePicker.Desktop 的 PE fixed file version 为
10.0.26100.9278。文件资源中的显示版本字符串与 fixed version 不完全相同，
诊断使用精确模块和匹配 PDB，没有套用别的 Windows 版本符号。

源窗口销毁与客户端停止录制竞争时，系统服务的两条路径形成锁循环：

1. `GraphicsCaptureSession.Close` 发出同步 StopCapture RPC。
2. 服务端 Stop 取得会话 SRW 锁，在持锁状态下取消窗口关闭等待，并等待其回调结束。
3. 已运行的 OnClosedWait 回调经 OnWindowClosed / FireCaptureLostEvent 再进入 Stop，等待同一把 SRW 锁。

两侧的 session 地址、锁地址和 TP_WAIT 地址在配对转储中一致。客户端线程停在
`WindowCapture::drop` 的 `session.Close`，编码线程空闲。这不是缺少 Windows
消息泵，也不是编码器抢占设备导致的同一进程锁死。

run-25 留存三组锁环；本次最小程序在第 8 轮产生第四组，旧三组仍留在服务中。
新一组 RPC TID 10316 / callback TID 4396，session `0x26E551D0278`，
SRW `0x26E551D02E8`，TP_WAIT `0x26E5515F2E0`。关闭窗口的 UI 线程已退出，
客户端 Drop 40 秒没有返回。原始转储、精确符号及逐步分析保存在本机忽略目录
`artifacts/capture-close-20261013/`，不随代码分发。

## 对照实验

所有实验只在 ANYREMOTE-LAB 的交互桌面创建和操作自己的窗口，使用事件同步，
明确选择 WARP，不用 sleep 改变关闭顺序。独立看门狗先保存转储，再终止本轮
探针进程；没有停止或重启 CaptureService。

| 实验 | 结果 |
| --- | --- |
| 窗口存活时停止正式 Capture | 30 次通过 |
| DestroyWindow 返回后立即 Drop 正式 Capture | 第 8 次挂起 |
| 收到公开 item Closed 后 Drop 正式 Capture | 100 次通过，但不是停止屏障的证明 |
| 两个线程同时开始 DestroyWindow 和 Drop | 100 次通过；不表示任意竞争时序安全 |
| 最小原生后端先 session.Close | 第 3 次挂起 |
| 同一原生后端先 pool.Close 再 session.Close | 第 5 次挂起；pool.Close 已返回 |

精确系统实现显示：当前启用的 Capture_BorderRaceBackport 分支为 item 关闭通知
和实际录制分别创建 native session。公开 Closed 来自监视 session，不能证明
录制 session 已停止。frame pool 的 Close 也不提供录制停止的确认。这些对照
排除了把事件等待、调整关闭顺序或任意延迟作为完整修复的做法。

公开 API 没有带取消/期限的 session Close，也没有录制 session 的停止完成事件。
参见 [GraphicsCaptureSession](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession)
和 [GraphicsCaptureItem.Closed](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscaptureitem.closed)。
没有修改 DLL、覆盖内部 feature flag 或通过进程注入干预系统服务。

## host 的处理边界

WGC、GPU 合成和编码现在共同归受监督的媒体子进程所有。主进程仍持有强窗口
身份、APP 目录、输入 controller、连接状态和映射历史。主进程的附件退役与输入
释放不再执行 Capture 的析构，也不等待媒体线程。

私有 IPC 传递有界场景和编码后的 H.264/alpha；不跨进程拷贝原始 BGRA 图像。
子进程的 tracker 身份不具备输入权限。返回图片必须匹配当前 attachment、场景
revision、主进程保留的窗口生命周期、表面顺序及物理几何，主进程才发布新的
mapping。丢弃过期图片会返还发送额度并要求 IDR；静态窗口不会因无新帧超时。

初始化、场景应用（含移除 capture）、native 媒体调用、编码和正常关闭各受
5 秒期限监督。新的场景只替换有界待处理场景，不延长已开始的期限。编码库原有
3 秒 cooperative deadline 保留。发生媒体故障时终止该子进程并锁定本轮 host
的媒体能力，禁止自动重建；状态查询、窗口目录、输入释放和退出仍可使用。
关闭 host 时另用最多 2 秒确认强制终止后的子进程退出；不能确认时明确报告。
Job Object 的 kill-on-close 限制也覆盖主进程异常退出。

这是 host 对系统故障的隔离与有界收尾，**不是 Windows 内部锁循环已被修复的
声明**。终止客户端进程不保证 CaptureService 中的旧资源被释放。因此不能靠
重启媒体 worker 循环重试，也不能把普通 host 重启描述成系统服务已恢复。
未验证其他 Windows 版本是否存在或修复该缺陷。

## 验证入口

- 公共 crate 的 `close_race` example：最小复现与关闭顺序对照，必须配置外部看门狗。
- `scripts/Test-RemoteDebug.ps1`：正常连接、实际像素、输入、缩放、重连与关闭回归。
- `scripts/Test-RemoteWindowFamily.ps1`：菜单、模态弹层、独立窗口与窗口家族状态回归。
- `scripts/Test-RemoteMediaIsolation.ps1`：仅挂起本轮 host 的媒体子进程，检查输入释放、媒体故障、状态响应、禁止重建和进程清理。

验证脚本均限定专用 VM；不会挂起系统 CaptureService 或其他应用进程。

## 本轮验收（2026-10-13）

最终同一构建在 ANYREMOTE-LAB 完成以下检查，证据保存于
`artifacts/capture-close-20261013/`：

- `host-05`：15 项常规远程回归通过，包括实际呈现像素、缩放/尺寸换代、持键
  断连释放、客户端突然退出、同连接窗口切换、源关闭和正常收尾。
- `host-06`：7 项隔离检查通过。校验身份后挂起本轮媒体进程，原生 F24 UP
  和 Left UP 分别在观察时间 39.33 ms、40.06 ms 内到达，Detach 为 69.24 ms；
  5.057 秒收到主动超时 Fault，5.080 秒确认该子进程退出。同一 host/session
  继续响应 Status，输入 lease 为 Available、attachment 为空；后续 Attach
  被拒绝，未重建媒体进程。host/client 均正常退出。
- `host-07`：12 项窗口家族与 focused viewer 检查通过，包括原生菜单、模态
  输入及实际像素、清理映射屏障后的自动恢复、独立窗口和最后窗口关闭。

隔离检查是确定性的自有子进程挂起实验，不能冒充又一次系统死锁复现；真实
系统死锁证据来自上面的最小程序和配对转储。所有端到端检查使用 VM 内 QUIC
回环和软件编解码，不扩展为硬件编码、WAN 或物理鼠标全链路验收。

验收中另外发现并修正了两个集成问题：未消费的相邻 Busy 开始/结束事件使
有界队列溢出，现在只压缩完整且未超时的相邻事件对；父子进程共用 stderr
管道会破坏 JSONL 行，现在由父进程有界读取子进程日志并整行转发。失败轮次
`host-02`、`host-04` 的证据保留，最终构建已通过上述回归。

Windows workspace 全 target 测试、文档示例、严格 Clippy/rustdoc、Rust 1.88
检查及八个公共包的打包/解包构建通过。最终 host 38 项测试、严格 Clippy、
Rust 1.88 全 target 检查和格式检查再次通过。13 个本轮任务已移除，无本轮
进程残留；CaptureService 仍是原 PID 12308，没有重启或修改系统服务。
