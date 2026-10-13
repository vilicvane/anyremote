# Windows host 与协议调试客户端

`apps/windows-host` 和 `apps/debug-client` 是正式 workspace 中的第一条远程窗口链路。客户端专用于开发和验收：一个原生窗口同时显示远端画面、窗口列表与操作按钮、输入状态、JSON 命令编辑器及协议日志。标准输出仍逐行提供请求结果、服务端事件、输入状态和视频信息，便于留存证据。它不承担产品桌面、APP 启动器或导航设计。

`crates/anyremote-session` 是内部包（`publish = false`），管理协议、连接身份、附着与控制租约，以及相互认证的 QUIC。Windows host 将已有控制、捕获、图形和视频 crate 接到同一个原生线程上。三个包均不依赖预研目录或 `apps/desktop`。

## 启动

先在一个新的私有目录生成身份文件，再开两个终端启动 host 和客户端。身份文件包含私钥；两端分别使用自己的文件。目录已存在时生成命令会拒绝覆盖。跨机器使用时通过可信路径传递 client 文件，并按需配置 UDP 连通性。

```powershell
# 仅首次生成。默认目录为 artifacts/debug-identities。
./scripts/Start-RemoteDebug.ps1 -Mode Identity

# 显式授权一个现有窗口的十进制 HWND；可重复添加窗口。
./scripts/Start-RemoteDebug.ps1 -Mode Host -Window 123456

# 另一个终端：默认连接 127.0.0.1:47990。
./scripts/Start-RemoteDebug.ps1 -Mode Client
```

两端均默认选择硬件路径，初始化失败会报告错误。需要软件路径时，两端明确传入 `-Software`；改动源码后使用 `-Rebuild`。跨机器时 host 的 `-Endpoint` 设为监听地址，client 的 `-Endpoint` 设为实际远端地址。

客户端默认是独立 GUI，不读取 stdin，不会因为缺少终端输入而退出。单击列表中的源窗口即可显示或切换，或向启动脚本传入 `-Attach WINDOW_ID`（exe 参数为 `--attach`），在收到 Welcome 后自动附着。自动化调用显式添加 `-Stdio`（exe 参数为 `--stdio`）：此时除了 GUI 内命令，还逐行读取 stdin；stdin EOF 会关闭客户端。

host 只接纳启动时明确授权的窗口，客户端不能传任意 HWND。host `ready` 事件提供允许访问的 `window_id`。窗口关闭后该身份永久失效；断连、分离和重连不会关闭外部应用。当前 host 同时呈现一个附着窗口，调试客户端在切换时自动顺序执行 detach 和 attach；会话模型保留多视图的发展空间。

## 协议调用与画面交互

连接建立后，在同一窗口的 JSON 编辑器输入命令并发送；使用 `--stdio` 时也可逐行写入 stdin。`window_id` 换成 `list` 返回的值。每条命令提供非零 `id`，结果通过同一 ID 关联，另有独立的协议 `wire_id`。需要顺序语义时等待相应回复再发下一条。工具栏与编辑器使用同一套协议请求，日志区不抢走画面的焦点。

```json
{"id":1,"cmd":"list"}
{"id":2,"cmd":"attach","window_id":1}
{"id":3,"cmd":"focus"}
{"id":4,"cmd":"state"}
{"id":5,"cmd":"resize","size":[641,361]}
{"id":6,"cmd":"view","size":[900,600]}
{"id":7,"cmd":"keyframe"}
{"id":8,"cmd":"sample","points":[[100,100]]}
{"id":9,"cmd":"sample-presented","points":[[100,100]]}
{"id":10,"cmd":"disconnect"}
{"id":11,"cmd":"reconnect"}
{"id":12,"cmd":"quit"}
```

`focus` 请求远端激活，并自动发送键盘 reset；收到 `Active` 和同步成功的 `InputAck` 后才可输入。`resize` 改远端物理客户区，`view` 只改本地显示比例。几何变化或失焦会释放远端持键并关闭输入屏障；可以再次 `focus` 或显式 `inputreset`，且仍须等待 reset ACK。Windows 前台资格限制不会被绕过。

画面子窗口转发原始 WM_KEY/WM_SYSKEY 信息、鼠标按钮、移动与滚轮；显示客户区坐标按像素中心映射到实际图像。JSON 编辑器、日志及本地控件的键盘事件留在本地，画面内的 Tab 仍按原始按键转发。窗口缩放由本地交换链处理。纯协议输入也可通过以下命令发送；`point` 是当前显示图像中的物理像素，并非客户区或屏幕坐标。

点击远端客户区时，首次点击会等待远端激活、reset ACK 和更新后的图像映射；输入状态栏显示等待、就绪或暂停。等待中的手势有界，五秒内未就绪、失焦、分离、断连或画面布局改变会取消。图像包含的远端标题栏与边框不属于客户区，原生悬停和按下在本地过滤，避免无意触发远端输入失同步；已按下按钮在画面外松开时仍发送释放。

```json
{"id":20,"cmd":"inputreset"}
{"id":21,"cmd":"key","message":256,"virtual_key":135,"lparam":1}
{"id":22,"cmd":"key","message":257,"virtual_key":135,"lparam":3221225473}
{"id":23,"cmd":"pointer","point":[100,100]}
{"id":24,"cmd":"button","point":[100,100],"button":"left","down":true}
{"id":25,"cmd":"button","point":[100,100],"button":"left","down":false}
{"id":26,"cmd":"wheel","point":[100,100],"delta":120}
```

`sample` 读取当前解码图像；`sample-presented` 按需用 WGC 捕获客户端窗口，验证实际显示像素，返回采样坐标及所绑定的帧头。后者采样期间固定显示帧，具有五秒期限；它是验收功能，不是视频路径中的持续读回。

所有 stdout 行都以 `event` 区分：`reply` 是命令结果，`server` 是主动事件，`frame` 是实际呈现记录，`state` 是本地诊断，`sample` 是像素结果，`error` 是失败。host 的诊断在 stderr，stdout 的 `ready` 可供自动化发现临时端口。完整命令和字段说明见 [debug-client README](../apps/debug-client/README.md)。

## 状态与传输边界

- 会话、连接、窗口生命周期、附着、图像映射、视频代际和输入 epoch 各自管理不同状态。重连保留同一 host 的源窗口，生成新的连接与附着；host 重启后不自动复用旧窗口 ID。
- 原生输入清理成功后才释放控制租约。失败时保留清理状态并阻止接管。客户端失焦和重连不会重放断线前的持键；物理 UP 后才允许新 DOWN。
- 控制和输入使用独立可靠双向流；每帧视频使用可单独取消的单向流，同一链路只有一个发送中的帧。底层共享 QUIC 拥塞控制，无每 APP 独立连接。
- 服务端保留最新原始图像，编码后不任意丢弃 P 帧。客户端编码队列容量为三；丢帧或解码错误后等待新 IDR 并请求恢复。透明度使用独立无损 R8 plane，在线上选择原始数据或 LZ4，解析前检查长度。
- 窗口、网络命令与捕获通过事件唤醒原生线程。超时只用于握手、网络存活、受阻传输和恢复，不用于批处理输入。突然终止客户端时，host 最迟在 QUIC 的 30 秒存活期限后进入断连清理；正常 disconnect 主动关闭连接。

本阶段尚不提供音频、IME、UAC/安全桌面、APP 家族发现、完整桌面切换、带宽自适应或部署服务。输入 ACK 表示控制器已处理原生注入及状态，不能代替任意应用已经消费消息的回执。

## 验收入口

普通测试不操作用户桌面：

```powershell
cargo test -p anyremote-session -p anyremote-windows-host -p anyremote-debug-client
cargo build -p anyremote-windows-host -p anyremote-debug-client --locked
```

完整输入与实际显示验收仅在 `ANYREMOTE-LAB` 活动桌面执行，使用两个新建的自有 fixture 窗口。把本轮两份 exe 和脚本放到 VM，再在已登录用户的交互会话中运行：

```powershell
./Test-RemoteDebug.ps1 -BinaryDirectory C:/AnyRemoteLab/remote-debug/run-new -EvidenceDirectory C:/AnyRemoteLab/remote-debug/run-new/evidence
```

证据目录必须不存在。脚本以 `--stdio` 启动客户端并生成本轮独立身份，检查原生 F24 DOWN/UP、QUIC 画面和真实显示像素、物理坐标、奇数尺寸变更、持键断连与重连、客户端突然退出、源关闭和进程清理。还会校验进程身份后向视频子窗口投递鼠标消息，覆盖首次聚焦点击、标题栏悬停后点击及画面外松开；这证明 WndProc 到远端输入路径，真实系统鼠标点击另行验收，不能把两者混为同一项证据。使用软件编解码路径。`--fixture` 限定实验 VM，不关闭任何外部窗口；手动调试时 client 可传 `--no-activate`，避免同桌面验收抢走源窗口前台。

## 验证记录（2026-10-13）

- Windows workspace 全 target 测试、文档示例、严格 Clippy/rustdoc、Rust 1.88 检查及八个公共包解包后的构建通过。新增内部会话与 host/client 共 20 项测试覆盖认证失败、通道独立性、取消/超时、长度限制、清理门控、原始输入信息、坐标与 IDR 恢复。
- Linux 的 session 与 debug-client 可移植测试、workspace 全 target 严格 Clippy 通过；CI 已加入这两组测试。
- `ANYREMOTE-LAB` 最终 `run-03` 完整通过：F24 的原生 DOWN/UP、黑白实际显示像素、709×503 本地显示缩放、精确客户区 `(60,60)` 点击、641×361 远端尺寸及视频换代、持键和鼠标按钮断连联合释放、同窗口重连及持键屏障、强杀客户端后的释放、同连接切换两个窗口、源关闭和正常退出。
- 最终软件路径证据保存在忽略目录 `artifacts/remote-debug-20261013/run-03/`。主动强杀的第一个客户端退出码为 -1，其余 host/client 为 0；实验任务已移除，无本轮测试进程残留。`run-01` 在 resize 后未重新 reset 的测试脚本被正确拒绝，该记录保留，脚本已修正。
- 这轮验证使用同 VM 中的独立 host/client 进程和真实 QUIC 回环。尚未把结果推广为跨机器 WAN、硬件编解码全链路或完整产品客户端的验收。
- 单窗口版本在 `artifacts/remote-debug-20261013/run-04/` 完成 12 项端到端检查，包含全部原有检查，以及视频子窗口 WndProc 的首次聚焦点击、标题栏悬停后继续点击、画面外 UP 释放。任务已移除，无测试进程残留；这些消息投递检查不冒充本机真实鼠标验收。
- 最终输入修复在 `run-05/` 重跑上述 12 项检查全部通过，任务和进程已清理。控制库独立原生验收 `artifacts/windows-control-20261013/run-08/` 通过后台首次 DOWN、对应 UP、外部捕获与过期几何拒绝、旧序号及失败清理检查。
- `live-05/` 使用本机客户端到 VM 的 QUIC 连接，向经 PID、窗口身份和命中测试校验的本机视频区域发送真实系统鼠标点击。远端程序激活被拒绝后，客户端等待最新坐标版本，再通过 `BeginClick` 送达第一次 DOWN 和对应 UP；VM 原生消息坐标为 `(71,65)`，本机画面显示 `Clicks: 1` 及 released。右侧 JSON 编辑器发送的原始 F24 DOWN/UP 也有远端原生回执，WGC 检查本机实际呈现像素为白色。日志和前后截图保存在该忽略目录，验收实例保持运行供手动操作。
- `run-06/` 的 15 项端到端检查通过，新增真实 LISTBOX 行消息驱动的 A→B→A 切换、持 F23 切换后的远端 UP、重复选择保持同一 attachment、同连接唯一 attachment、目标身份和黑白实际显示像素检查；任务和测试进程已清理。`live-06/` 另用本机系统鼠标点击列表完成来回切换，并确认断线重连恢复到最后完成切换的窗口，保留新版客户端供手动操作。

单窗口版本同时记录发送请求和返回事件。默认启动无需单独的 JSONL 控制台；`-Stdio` / `--stdio` 专供自动化读取 stdin，`--attach ID` 可预选远端窗口。原生首次点击有五秒握手期限和有界手势队列，失焦、换目标或图像布局变化会取消待发送的手势。

单击 `Remote windows` 列表中的目标即可切换，`Attach / switch` 按钮和 JSON `attach` 命令使用相同流程：先解除旧目标并确认其输入清理完成，再附着新目标。快速连续选择只保留最后一个待切换目标；切换期间不向旧画面发送输入，状态栏显示当前窗口及待切换目标。

程序激活被 Windows 拒绝时，只能由用户真实 DOWN 触发 `BeginClick` 回退：新 epoch、经身份/坐标/遮挡检查的真实 DOWN 与按钮所有权在控制库内协调。后续真实 UP 不等待新画面即可释放。纯 focus、悬停和滚轮不会制造点击；键盘仍要求远端实际成为前台。此路径与普通前台 reset 的约束分开，不能将 DOWN 接受误报为应用已激活。

激活拒绝会先通过控制流报告最新窗口几何；首次 DOWN 等待包含该版本的新画面映射。激活期间保留有界按钮顺序并合并连续移动；若已拥有按钮的 UP 被暂时无法发送的移动或新 DOWN 阻挡，则取消待发手势并立即释放，避免在等待前台或画面时继续持键。
