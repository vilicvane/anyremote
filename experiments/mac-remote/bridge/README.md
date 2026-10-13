# macOS NativeBridge 实验程序

NativeBridge 是运行在已有 macOS GUI 登录会话中的长期 AppKit helper，为独立
Rust QUIC 实验链路提供本地控制 IPC、ScreenCaptureKit JPEG 帧及两种输入路由。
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
`arm64-apple-macos14.0` target，并使用 AppKit、ApplicationServices、ScreenCaptureKit
和 CoreImage。最低部署目标不等于已经在 macOS 14 完成运行兼容性验证。

构建脚本会覆盖输出 bundle 并重新 ad-hoc 签名。它与旧 Mac Probe 是独立身份；
不要为扩展本桥而重建旧 probe。当前已授权的桥构建在本轮设备矩阵中保持冻结，
不要再次运行构建命令覆盖它。相同 bundle ID 不保证重签名后保留 TCC 授权；
此前实验已经出现 System Settings 仍显示启用、但新进程实际无权限的情况。
后续版本需要重新检查运行进程的权限与签名身份，稳定证书签名的升级行为也需另测。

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
`(0, 7200]`；到期进入强制退出路径。此期限由主事件循环的计时器触发，不能保证在
系统睡眠或主线程阻塞时按墙钟准点完成。`open -W` 会等待应用结束，可从另一个终端
启动 Rust host。它的退出码不能代替桥日志中的结果。

`-g` 不覆盖应用自身的显式激活逻辑：桥启动时会显示并激活权限窗口。就绪事件为
`bridge_ready`，包含 PID、socket base、权限快照和配置期限。GUI helper 必须位于
被研究用户的图形登录会话中；普通 SSH 进程与该会话不能直接视为等价。

## 本地 IPC 与有界队列

桥创建两个 `AF_UNIX/SOCK_STREAM` 端点：

| 路径 | 内容 |
| --- | --- |
| `BASE.control.sock` | 每行一个 JSON 控制请求、回复或事件；请求使用 `id` 关联回复。 |
| `BASE.frames.sock` | `u32be metadata长度`、UTF-8 JSON metadata、`u32be JPEG长度`、JPEG bytes，连续重复。 |

进程使用 `umask 077`，日志与 socket 权限为 `0600`；socket 父目录应由启动方设为
`0700`。这是同一用户下的本地 IPC 权限边界，不做应用级身份认证，也不保证同用户的
其他程序无法连接。网络认证与远端客户端身份由独立 Rust host 负责。每种端点最多接受
一个 peer；任一端点断连会关闭另一端、撤回输入、清除排队请求并停止当前捕获，然后才
允许重新连接。重新连接后必须重新 attach 和 claim。

当前资源限制：

- 控制接收累计缓冲最多 64 KiB；非法 JSON 或超限会断开。回复编码小于 64 KiB，
  超限回复改为错误。发送端应逐条发送小请求，不把这个限制当作允许无界流水线。
- 主线程最多保留 64 条待处理请求；达到上限时关闭 peer。
- 每个控制 peer 最多排队 128 条待写回复；超限会断开。socket 单次阻塞发送设置
  2 秒超时，这不是整个会话或整帧的绝对期限。
- 帧通道只保留一个最新待发送帧；已经开始写出的帧不会被截断替换，因此可同时有
  一帧在写、一帧等待。metadata 最多 64 KiB，JPEG 最多 16 MiB。
- SCK 配置 queue depth 为 3，最短帧间隔为 1/15 秒。这不是 15 fps 交付保证；
  全帧 JPEG quality 0.8 是验证链路，不能代表产品视频编码的性能。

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
| `mapping_id` | 当前捕获图像与全局屏幕点的映射编号。pointer/scroll 使用裁剪后 JPEG 左上原点的像素 `x/y`，旧映射被拒绝；它不是输入控制权。 |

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
