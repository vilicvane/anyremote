# macOS Remote 独立 QUIC 视频／交互实验

这是与正式 workspace、正式线协议隔离的实验入口。Mac 上 Rust host 连接已授权的原生 bridge；Windows eframe 窗口显示独立 JPEG 帧并发送控制消息。目的为验证真实 APP 交互、坐标映射、控制权交接和断连释放。**全帧 JPEG 不代表正式 codec、H.264、码率、延迟或产品性能路线已经完成。** Rust host 不申请屏幕录制或辅助功能权限，也不修改旧 probe 的二进制/TCC 身份。

后续增加独立 `video`（H.264／D3D11）、`decode-check`（无窗口离线验证）和
`measure`（仅收帧及分阶段测量）命令，详见 [视频延迟预研](../../../docs/mac-remote-video-prestudy.md)。

`video` 默认 `--duration 0`，由用户关闭；首次连接失败、断线或视频恢复失败时保留
窗口，以错误提示遮住旧画面。F5／Reconnect 手动开始新连接，撤销旧控制状态，不重放输入；
连接过程不阻塞窗口消息循环。无人值守采样可显式给出 1–3600 秒期限，此模式遇到错误
仍退出。窗口启动时仅交互模式尝试一次置前，系统拒绝时请求任务栏提示，不反复抢焦点。
它只自动 Attach，F6 Claim、F8 Activate、F7 Release；此性能入口
暂不包含 IME，中文继续使用原 JPEG／IMK 窗口。`start-video.ps1` 提供带独立日志的启动入口。
客户端期限独立于 host/native；冻结 Mac build10 仍有两小时上限，F5 无法延长该期限。
CLI 保存的 `.h264` 是单个 AU，依赖帧需要同代前序 AU；不能将任意单个文件当作独立图片。
`gui` 继续专门用于已验收的 JPEG／IMK 输入，不接受 H.264。
新构建使用 `artifacts/mac-remote-video-target`，不得覆盖当前用户正在运行的旧客户端。

## 构建与身份

本目录自带 `[workspace]` 与 lockfile，不依赖 `anyremote-session` 或 `research/`。GUI 只在 Windows 构建；Mac/Unix 构建 host 和 CLI。需当前 Rust stable（清单下限 1.88，实际验收以使用的工具链为准）。从仓库根目录：

```powershell
cargo build --locked --manifest-path experiments/mac-remote/link/Cargo.toml --target-dir artifacts/mac-remote-link-target
cargo test --locked --manifest-path experiments/mac-remote/link/Cargo.toml --target-dir artifacts/mac-remote-link-target
$lab = '.\artifacts\mac-remote-link-target\debug\anyremote-mac-link.exe'
& $lab init --directory artifacts/mac-link-identities
```

`config` 是 `init` 的别名。身份目录必须不存在，父目录必须已存在；不会覆盖已有身份。生成 `server.json` 与 `client.json`，包含不同用途的私钥和证书，同一临时 CA 签发，CA 私钥不保存。使用 rustls 双向证书认证，不使用跳过校验或 TOFU。只将 `server.json` 交给 Mac host，Windows 保留 `client.json`。两份文件均是秘密，不入 Git；Unix 创建权限为目录 0700、文件 0600，Windows 继承目录 ACL，应放在私有实验目录。

Mac 构建命令（输出目录按实验位置替换）：

```sh
cargo build --locked --manifest-path /path/to/link/Cargo.toml --target-dir /path/to/build/link-target
/path/to/build/link-target/debug/anyremote-mac-link host \
  --identity /private/path/server.json \
  --native-base /private/path/bridge \
  --listen 100.x.y.z:59443
```

先按 native bridge 的说明通过 LaunchServices 启动原生 APP，再启动 host。`BASE.control.sock` 和 `BASE.frames.sock` 必须属于同一个 bridge。默认只绑定 `127.0.0.1:59443`；远程测试显式指定本机 Tailnet IP。拒绝 wildcard 地址。`--duration N` 为可选 host 总运行期限，默认 0 表示等 Ctrl+C。不是周期采集计时器。

## Windows 用户验收入口

```powershell
& $lab gui --connect 100.x.y.z:59443 --identity artifacts/mac-link-identities/client.json
```

窗口保持打开。选择原生 allowlist 中的窗口，选择 `window` / `app` / `desktop`，点击 **Attach selected target → Claim control → Activate**。desktop 还需填写 Display ID，输入仍绑定所选窗口的 PID。列表里的 `id` 是 native inventory 的窗口 ID；发给 attach 时转换为 `window_id`。

刷新列表以 PID＋窗口 ID 保留选择；目标不再存在时清空选择，不沿用旧列表索引。GUI 启动时只读加载 Windows 已安装的中文字体，作为比例与等宽字体的回退，不把字体复制进仓库或嵌入程序；本机实际使用 `C:\WINDOWS\Fonts\msyh.ttc`。若没有可读的受支持字体，事件栏会说明字体回退不可用。

**Input route** 明确选择 `Foreground session` 或 `PID experiment`，GUI 默认前者；Claim 发送 `input_route: "session"` 或 `"pid"`，切换选项先 Release，之后须重新点击 Claim。前台会话路由会移动 Mac 的全局鼠标，需要两端互斥控制；native 对正常输入检查当前会话 on-console 和目标 PID 处于前台，对 pointer 还检查命中最上层窗口属于目标 PID。检查失败不会静默改走其他路由。Activate 由 native 在同一 epoch 校验后通过 NSWorkspace 激活目标 APP。

PID 路由保留为显式实验对照：本轮设备上键/文本已有作用，裸 PID mouse 投递即使面对前台 Safari 也未观察到作用，不能将原生投递回执解释为鼠标交互成功。**desktop 只是本轮捕获模式，输入仍限制到选中的 APP，不是完整桌面控制。** CLI 不改写 claim 路由；省略字段使用 native 的默认 `pid`，完整交互脚本应显式填写 `session`。

- 点击视频区域后鼠标/键盘发送至远端。坐标按当前显示 JPEG 的实际宽高计算，携带同一帧的 `mapping_id`，原生层决定 content/source rect 的换算及是否拒绝过期坐标。保持拖动时，离开视频边缘的 UP 坐标钳制到图像边缘。
- 原始键使用已识别的物理 US 键位映射到 Mac 虚拟键码。默认 Ctrl → Cmd；取消复选框后 Ctrl → Control；Alt → Option；Shift → Shift。Windows 系统截获的快捷键、未知键位及完整布局转换不在本实验保证范围内。
- 键盘自动重复使用 `key` 的 `repeat: true`，只允许本次控制权内已经按下的键；普通 down/up 使用 `repeat: false`。失焦/释放后收到的孤立重复事件会忽略，不能凭它重新建立持键。native bridge 还会检查重复目标确实已 held 且不是 modifier，接受后设置 CGEvent autorepeat。重复事件被接受、投递并保留控制权，不代表目标 APP 每次都会插入字符；实际字符变化须结合目标 APP 状态、图像或 AX 证据单独判断。
- 原生 Windows IME 在左侧文本编辑框使用；**Send Text** 只提交已确认的 Unicode 文本，长度须为 1–64 UTF-16 code units。空文本、超限或未持有控制权时按钮禁用并显示原因，不切块。视频的 Text/IME 事件不会再注入第二次；这不是完整 IME 重定向，也不把本机剪贴板内容发送到 Mac。
- **Release** 释放输入但继续看画面；**Switch out to Mac** 携带当前 epoch 请求原生切出；**Disconnect** 关闭链路。应用失焦/关闭释放控制权，重新聚焦不会自动 Claim。输入栏内编辑仍允许用户有意执行 Send Text。
- Claim 使用最近观察到的 `control_generation`。本机撤回、更换目标、会话失效会废除旧 epoch；迟到的 Claim 回复在本地已撤回意图时立即释放。重新 Claim 必须再次点击。重连中的 Disconnect 会取消连接任务，禁止迟到连接重新装回界面。

帧解码在单个后台任务中，另留一个最新帧槽；新图像与元数据同时切换。GUI 与网络控制通道均有固定队列上限；输入入队失败直接断开，依赖 native EOF 释放持键，不能静默丢弃 UP。

Attach、Detach、断连时立即清空已显示的画面和待解码槽，并更新 GUI 本地代次；已经运行的唯一解码任务可完成，但其旧代次结果不能恢复画面。Attach 回执和首帧可独立到达：GUI 暂存一个匹配目标身份的候选帧，在回执后检查采集 `generation` 下限；有效新首帧不会因回执到达而被清空。同一窗口重新 Attach 也拒绝前一采集代次的帧。这里复用现有 native `attach.result.generation`、帧 `generation` 及目标身份元数据，未增加线协议字段或 native API；采集 `generation` 与输入控制的 `control_generation` 含义不同。

## CLI 与脚本

单请求适合 `status` / `list` / `ax` 等检查。短连结束会关闭两根 native socket，不能用多个 `request` 命令保持控制权。

```powershell
& $lab request --connect 100.x.y.z:59443 --identity artifacts/mac-link-identities/client.json --json '{"op":"status"}'
& $lab scenario --connect 100.x.y.z:59443 --identity artifacts/mac-link-identities/client.json --script artifacts/scenario.jsonl --output-dir artifacts/mac-link-run01
```

不传 `--script` 时从 stdin 读取，EOF 结束连接。命令逐条等待回复，等待期间持续接收事件/帧。省略 `id` 自动递增，显式 ID 也必须严格递增。任一原生错误中止场景并关闭链路。默认请求/等待帧超时 15 秒，`--timeout-seconds` 可设 1–120。JSONL 每行至多 64 KiB，增量读取限制内存。

下面把 `1234`、`567` 替换成本轮 `list` 返回的目标 PID、窗口 ID：

```jsonl
{"op":"status"}
{"op":"attach","pid":1234,"window_id":567,"mode":"window"}
{"local":"wait_frame"}
{"op":"claim","control_generation":"${control_generation}","input_route":"session"}
{"op":"activate","epoch":"${epoch}"}
{"op":"text","text":"中文测试","epoch":"${epoch}"}
{"local":"wait_frame","after_seq":"${seq}"}
{"local":"snapshot","name":"after-text"}
{"local":"wait","ms":1000}
{"local":"stats"}
{"op":"release"}
```

占位符只支持完整字符串：`${epoch}`、`${control_generation}`，以及最近一帧的顶层字段如 `${mapping_id}` / `${seq}`。不执行表达式。`wait_frame` 默认接受已有帧；指定 `after_seq` 则等待严格更新的一帧。`snapshot` 保存当前取样的帧，文件名仅允许 1–64 个 ASCII 字母、数字、`-`、`_`。`wait` 最长 120 秒，只用于明确的实验刺激/观测窗口。

输出目录包含 `client-events.jsonl`、第一帧 `first-frame.jpg`、结束时的 `last-frame.jpg`，以及命名快照；拒绝覆盖已有事件日志/快照。`client_stats.received_frames` 统计完整收到并通过传输校验的帧；`observed_frames` 是 CLI 从最新帧槽取出的样本数，允许较少。二者都不是屏幕刷新率、呈现率或端到端延迟证据。CLI 记录的原生 `ok` 也是操作回执，不能单独证明目标 APP 消费了输入，需结合目标状态/图像/原生日志。

## 实验线协议与生命周期

ALPN `anyremote-mac-lab-1`。连接后第一条双向流发送 `{"type":"hello","protocol":"anyremote-mac-lab","version":1}`，host 配对连接两根 native socket 后回复 `link_ready`。只允许一个活跃 native 会话。传输直接透传 native JSON 对象，实验 tag 不进入正式协议。

| 通道 | 格式 / 约束 |
| --- | --- |
| 长寿命双向控制流 | JSONL 请求 `{id,op,...}`，回执 `{id,ok,result/error}`，异步 `{event,...}`；单行 64 KiB |
| 每帧独立单向流 | u32 BE 元数据长度、JSON 元数据、u32 BE payload 长度、JPEG 或单个 Annex B H.264 AU、FIN；一条流仅一帧 |
| native control socket | 同一 JSONL；`keycodeMac`、epoch、control_generation 等字段不改写 |
| native frames socket | 连续同格式帧记录，无 QUIC FIN；metadata 保留 source/content rect、倍率与 mapping ID |

帧 metadata 必须有 `type:frame`、正数 `seq` / `mapping_id`、有效 `width` / `height`。
payload 最多 16 MiB，单边最多 8192，像素最多 32 Mi。GUI 额外验证实际 JPEG 尺寸等于 metadata。
codec 为 `jpeg` 或 `h264`；仅冻结旧 bridge 的精确 JPEG encoding tag 可省略 codec。
H.264 要有 codec generation/sequence、frame_rate `[numerator,denominator]`、100ns PTS/duration、
visible/coded 尺寸和实际 keyframe 标记；IDR 必须携带 SPS/PPS。客户端再交给有状态解码器验证。
JPEG host 最多 3 帧并行发送和 20 MiB 在途预算，另有一个可替换最新槽；250 ms 实时期满淘汰旧帧。
H.264 对齐正式 Windows：编码至交付共用一个许可，host 顺序发送一个 AU，FIN 后等待
QUIC receipt，2 秒期限覆盖打开流、写入和传输确认。内部 `video_delivery` 结果只由 host
写回本轮 native control socket，包含 seq / codec generation / codec sequence；远端客户端
不能伪造它。native 等待期间只替换未编码原图，不能覆盖已编码 AU。该 receipt 不表示解码
或显示成功。需要配套的新 native 构建；旧冻结 H.264 bridge 不具备此编码调度。

H.264 viewer 按流顺序接收，完整 AU 进入唯一的 3 帧 / 20 MiB FIFO，由后台 decoder
直接消费。溢出会废弃整条预测链并等真实 IDR；只有完成解码的 GPU 图像才使用最新槽。
接收空闲不设帧期限，AU 开始后最长 10 秒，包括 FIN；连接生命周期仍由 QUIC 管理。
普通 CLI / measure 的最新帧槽是取样接口，不是 H.264 解码接口。
控制与媒体任务分离且控制 stream 优先，但共享同一 QUIC 拥塞控制，不能宣称输入完全无网络竞争。
JPEG 独立帧可直接丢弃；H.264 丢失由 `media_loss` 事件及 decoder 序号检查触发关键帧恢复，
不能把关键帧请求 ACK 当作已经恢复出图。具体恢复状态、测量口径和设备结果见视频报告。

任一控制/原生流 EOF、QUIC 关闭或转发任务错误，host 取消全部通道、释放两根 native socket。原生 bridge 负责实际松键/松鼠标；host 的 `native_session_disconnected` 日志只证明 socket 关闭请求，应核对 native release 回执。客户端显式关闭会立即关闭 QUIC；网络黑洞由 12 秒 idle timeout 最终触发清理，3 秒 keepalive 用于失联检测与 NAT 状态，不能声称瞬时断网释放。JSON/帧开始后的单条记录期限 10 秒，控制写入 5 秒，GUI 回复期限 10 秒，均为协议/恢复期限。

## 已执行本地验证

最终 Windows `cargo check` / `cargo build` / `cargo test` 通过，**11 项测试全部成功**；格式检查通过。覆盖碎片化帧边界、超限长度、截断 JSON/中文保真、mTLS 接受同组与拒绝异组身份、控制回执、迟到 Claim 不得重新接管、1x/2x 图像坐标，以及本次新增的四项 GUI 检查：先到首帧保留与旧解码结果隔离、同窗重新 Attach/Detach 的迟到帧与回执隔离、列表重排和窗口 ID 复用后的选择身份、系统中文字体字形覆盖。本机字体测试通过无窗口的 egui pass 验证了微软雅黑对比例与等宽字体中的“中文测试”均有字形，没有启动测试 GUI。

WSL Unix `cargo check` / `cargo test` 已通过，7 项测试包含真实 QUIC 关闭后 native 两根 socket 均收到 EOF；Windows 专用 GUI 检查不在 Unix 构建中运行。真实 Mac TCC、目标 APP 输入消费、菜单/弹窗、跨倍率呈现及用户实际 IME/GUI 操作另由设备实验验收，不能由这些单元/回环测试替代。

## 后续 IMK 专项：Windows 原生候选与 Mac marked text

本节新增可选实验入口；上面的左侧 **Send Text** 保留为 1–64 UTF-16 已提交文本对照。原 native bridge build04 不因 IME 改写或重新授权。Mac host 配置 `--ime-socket /private/path/ime.sock` 后，现有 mTLS/QUIC 控制连接的 `ime_*` 请求经独立、本机权限为 0600 的 Unix socket 转发至 IMK 服务；GUI 不直接连接 Mac IMK socket。没有该配置时普通捕获/输入仍可使用，`ime_status` 返回明确不可用错误。

GUI 默认关闭 **Native IME experiment**。Attach → Claim → Activate 后，确认 IME context 的 PID 与附着目标一致且 `available=true`，勾选实验开关，再点击视频中的编辑位置。只有视频焦点、本机窗口焦点、native 控制权、匹配 IMK context 与可用的画内组词锚点矩形同时成立时，才启用视频的 Windows 原生候选界面。**Refresh IME context** 可手动重新读取服务状态。左侧文本框仍使用它自己的本机 IME；不会把其预编辑发送到远端。

egui 0.31 的 `ImeEvent::Preedit(String)` 没有保留 winit 的光标/选择范围或 clause 属性。本实验把预编辑选区固定在 UTF-16 文本末尾、长度为 0，不宣称完整 IME 语义重定向。预编辑经 `ime_begin` / `ime_update` 成为 Mac 目标的 marked text；确认经 `ime_commit`，取消经 `ime_cancel`。无 Preedit 的 Commit 也先建立 Begin；同一 Commit 不再走 CGEvent `text` 或原始键的第二条提交路径。每条文本上限为 4096 UTF-16 code units，不切块。

GUI 同时最多一条 IME 操作等待回执；同一组合的待发送 Preedit 只保留最新值，最多保留 8 个组合事务的终态，Commit 不会被后来的更新或提交覆盖。Begin/Update ACK 的 `next_sequence` 必须匹配；队列溢出、操作拒绝或未知结果会明确停止并断连，依赖 EOF 清理，不自动重发。Windows 可能产生 `Disabled → Commit → Disabled`；实现按本轮事件批次处理，末尾 Disabled 不撤销已确认的 Commit，后续片段使用新 composition ID。

本机 Commit 结束不代表远端事务已结束。其后的 ASCII、Enter、修饰键及对应 UP 经最多 64 条记录的顺序队列等待远端终态；不会直接经 native 键路径超越尚未确认的 IMK Commit。下一段 IME 事件也保留在这些键之后，等待 native key 回执后才进入 IMK 事务；这里的 key 回执仍不等于目标 APP 消费确认。队首 IME Update/Commit 可继续推进当前事务，不会因等待自身终态形成死锁。新 IME 帧收到物理 UP，而相应 DOWN 还未发出时，将 UP 与其实际修饰键快照归入该 DOWN 所在的物理键段末尾、后续 IME 之前；保留 DOWN、重复及其他键，不用丢弃 ASCII 来避免持键。顺序队列满会明确断连，失焦或撤回会清理并记录取消。

视频失焦、缺少可信几何、关闭开关会取消本 GUI 拥有的组合；Begin/Update 仍在途时等其回执，再发送该组合的 Cancel。失焦或撤回发生时，本机虽已确认、但尚未发往服务的 Commit 会明确记录“cancelled / no replay”，不会在新的焦点继续补发。已经发出的 Commit 不重发，也不能声称其结果可撤回。APP 失焦、Release、目标变化和断连仍按原有控制权生命周期清理；host 在会改变目标/控制权的操作及 pointer-down 前等待独立 IMK 取消屏障。上下文代次改变后，旧回执不能恢复组合。视频焦点锁定方向键、Tab、Escape，避免这些输入改为 GUI 焦点导航；IME 处理期间抑制重复原始键，并允许已持键的 UP 清理。

远端代次不足以识别仍在 Windows 运行的旧组词。GUI 在上下文/控制权失效、目标点击或开关变化后至少撤掉一轮视频 IME 输出；若本机仍有组合，则等待 Disabled，再只接受新 Enabled 后的 Preedit/Commit。真实视频/APP 失焦也形成结束边界，重新聚焦仍须新的 Enabled。屏障期间不把旧本机组词绑定到新 context/epoch，也不把其原始键作为普通输入补发。

服务 `candidate_anchor_rect` 与帧 `source_rect` 都须声明 `coordinate_space=quartz_global_points_top_left`，并给出 `candidate_anchor_kind=composition_start` 或 `insertion_point`。位置采用 IMK 的**组词起点锚定**；没有组词时锚定插入点，不声称预编辑末尾的精确 caret。GUI 用已裁剪 JPEG 的源点范围映射到实际视频显示矩形；这已经包含 Mac 倍率与视频缩放，Windows DPI 由 egui-winit 再转换一次。空值、非有限数、无效范围、未知锚点类型或画外锚点不会伪造候选位置。输出同时设置 `IMEOutput.rect` / `cursor_rect` 为映射后的锚点矩形，适配 egui-winit 0.31 实际读取 `rect` 的行为。GUI 明示起点锚定；真实 Windows 候选在 1x/2x 画面上的效果仍需联合设备验收。

本阶段 Windows `cargo build --locked --manifest-path experiments/mac-remote/link/Cargo.toml --target-dir artifacts/mac-remote-link-target` 与同参数 `cargo test -- --nocapture` 已通过；最终状态机版本的 **22 项测试成功**，其中新增 11 项覆盖迟到 Begin/Update 后取消、Disabled/Commit 与续段顺序、上下文切换及断连后的迟回复、更新合并与提交队列边界、未知 Commit 不重放、1x/2x 候选锚点几何映射、Commit 后物理键排队与下一组词完整终态、跨 IME 帧 Shift+A 的完整 DOWN/UP 与 ACK 屏障、失焦时清队列，以及本机 IME 结束/新开始屏障。测试未启动 GUI，不能替代 Windows 原生候选、Mac marked range 和两端失焦的联合设备验收。
