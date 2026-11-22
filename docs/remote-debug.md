# Windows host 与协议调试客户端

`apps/windows-host` 和 `apps/debug-client` 是正式 workspace 中的第一条远程窗口链路。客户端专用于开发和验收：一个原生窗口同时显示远端画面、窗口列表与操作按钮、输入状态、JSON 命令编辑器及协议日志。标准输出仍逐行提供请求结果、服务端事件、输入状态和视频信息，便于留存证据。它不承担产品桌面、APP 启动器或导航设计。

`crates/anyremote-session` 是内部包（`publish = false`），管理协议、连接身份、附着与控制租约，以及相互认证的 QUIC。Windows host 在原生线程上管理窗口、显示器身份和输入；受监督的媒体子进程持有捕获、GPU 合成和有界编码线程。三个包均不依赖预研目录或 `apps/desktop`。

产品桌面客户端复用此处的认证、视频和输入实现。产品入口见[桌面客户端](../apps/desktop/README.md#连接-windows-remote)，线上消息与调试 JSONL 命令的对应关系见 [Windows 客户端接入契约](windows-client-integration.md)。

2026-10-29 已完成同会话 APP ↔ 单显示器桌面切换及普通桌面 OLE 捕获／安全取消检查点。最终同一 host/client 快照在 `ANYREMOTE-LAB` 通过 `run-11` 八项桌面检查、`ole-product-13/14` 各 20 项原生 OLE 检查，以及 `regression-11` 全部 36 项原有回归，共 84 项。OLE 阶段四轮实际 Claude Opus 5.5 Extra 英文静态审查的收尾未发现剩余阻断缺陷，两项文档／测试建议已采纳。后续独立快照又完成协调器桌面接管／归还，以及 standalone High 助手的本机 UAC 启动、High／Medium 输入和持键断连清理，分别见 [Windows 会话](windows-session.md) 与 [High 输入](windows-input-broker.md)。这些验收仍限定实验 VM、真实 QUIC 回环和软件媒体路径；High 协调器接入、UAC 安全桌面的远端画面／控制、APP scope OLE 等待分别完成，不代表完整 Windows 后端已完成。

## 启动

先在一个新的私有目录生成身份文件，再开两个终端启动 host 和客户端。身份文件包含私钥；两端分别使用自己的文件。目录已存在时生成命令会拒绝覆盖。跨机器使用时通过可信路径传递 client 文件，并按需配置 UDP 连通性。

```powershell
# 仅首次生成。默认目录为 artifacts/debug-identities。
./scripts/Start-RemoteDebug.ps1 -Mode Identity

# 显式授权一个现有 root 与同进程 owner/menu 家族；可重复添加窗口。
./scripts/Start-RemoteDebug.ps1 -Mode Host -Window 123456

# 或显式授权该窗口的进程生命周期内出现的独立顶层窗口。
./scripts/Start-RemoteDebug.ps1 -Mode Host -AppWindow 123456

# 同时显式授权当前登录的桌面视图，允许客户端在 APP 与单显示器间切换。
./scripts/Start-RemoteDebug.ps1 -Mode Host -AppWindow 123456 -Desktop

# 另一个终端：默认连接 127.0.0.1:47990。
./scripts/Start-RemoteDebug.ps1 -Mode Client
```

两端均默认选择硬件路径，初始化失败会报告错误。需要软件路径时，两端明确传入 `-Software`；改动源码后使用 `-Rebuild`。跨机器时 host 的 `-Endpoint` 设为监听地址，client 的 `-Endpoint` 设为实际远端地址。

可选的 standalone [高完整性桌面输入助手](windows-input-broker.md) 使用受保护安装和 host exe 的 `--desktop --input-broker` 入口，当前启动脚本没有 broker 参数。真实 UAC 启动、High／Medium 输入与画面、异步分离及持键断连清理已通过，最终增量静态复审无剩余高／中严重度发现；该配置尚不能与 `--session-control` 组合，也不提供 UAC 安全桌面的远端画面／控制。完整证据与剩余原生检查以助手文档为准。

客户端默认是独立 GUI，不读取 stdin，不会因为缺少终端输入而退出。单击列表中的源窗口即可显示或切换，或向启动脚本传入 `-Attach WINDOW_ID`（exe 参数为 `--attach`），在收到 Welcome 后自动附着。自动化调用显式添加 `-Stdio`（exe 参数为 `--stdio`）：此时除了 GUI 内命令，还逐行读取 stdin；stdin EOF 会关闭客户端。

host 按启动授权动态发现窗口，客户端不能传任意 HWND。`-Window`（exe `--window`）接纳指定 root 及其同进程 owner/menu 后代；`-AppWindow`（exe `--app-window`）额外保留原进程句柄，接纳该进程生命周期中的独立顶层窗口。后者是明确选择的调试策略，不把任意 PID 等同 APP，也不授权其他进程。host `ready` 给出初始 `window_id`，之后通过 `WindowOpened`、`WindowChanged`、`WindowClosed` 更新带 `app_id`、`role` 和 `parent_window_id` 的目录；最后一个已接纳窗口关闭时发送 `AppClosed`。

`-Desktop`（exe `--desktop`）是独立的本机授权，可以单独使用或与窗口、launcher 授权组合。它授予该登录的完整普通权限桌面交互，包括运行对话框、任务栏及 launcher 列表之外的 APP；launcher 限制只约束协议启动命令，不限制用户通过已授权桌面的系统 UI 启动程序。普通 UIPI 边界仍然适用。未指定时 `list-displays` 返回空目录，桌面附着被拒绝；APP 授权不会隐含开放整个桌面。客户端从 host 返回的显示 ID 选择一个显示器，不传 HMONITOR。

窗口关闭后该身份永久失效；断连、分离和重连不会关闭外部应用。窗口模式支持最多四个独立 attachment，各自合成根窗口、菜单及关联弹层。视图共享唯一的输入控制权，选择另一个窗口前先归还旧视图的键鼠及文本。切换到完整桌面时，分离所有窗口映射后再附着到选定显示器。整个过程保留 QUIC 连接、Windows 登录和源 APP 实例。[多窗口时序](windows-client-integration.md#独立-app-窗口)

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

桌面入口使用 `list-displays` 返回的当前 ID；GUI 列表也显示显示器名称和尺寸：

```json
{"id":13,"cmd":"list-displays"}
{"id":14,"cmd":"desktop","display_id":1}
{"id":15,"cmd":"focus"}
{"id":16,"cmd":"attach","window_id":1}
```

窗口视图的 `focus` 请求远端激活；host 只调用一次原生激活，最多等待三秒取得稳定观察，`Activation` 同时返回前台资格和窗口几何。结果为 `Foreground` 时客户端自动发送键盘 reset，收到 accepted `InputResult` 且 `state.keyboard.synchronized=true` 后才可输入。桌面视图不制造窗口激活；客户端等待所选显示器的真实呈现、reset ACK 和更新后的映射才开放输入。该期限不强行中断同步 Windows 调用。`resize` 仅改窗口视图的远端 root 物理客户区，桌面分辨率配置尚不提供；`view` 只改本地显示比例。失焦或需要清理的状态变化会释放远端持键并关闭输入屏障；可以再次 `focus` 或显式 `inputreset`，且仍须等待 reset 确认。Windows 前台资格限制不会被绕过。

桌面 reset-only 批次只要求原活动桌面和显示身份有效，不要求前台 APP 有焦点，因此可随后用真实点击建立焦点。桌面菜单/下拉框保持捕获时，输入仍核验原桌面、强窗口身份、捕获 owner 和外来持键冲突，不因 owner 隐藏或最小化就拒绝已授权的捕获路由；前台原生菜单模式下另核验菜单 owner 关系。已归本控制器所有的键 UP 在桌面模式仅要求原活动桌面可释放，菜单在 DOWN 后结束不会把其 UP 变成新的焦点授权。APP 控制器保留原目标检查。

同一条连接的多窗口验证使用 `open-view`、`select-view` 和 `close-view`。从 `Welcome.connection_id` 读取 `connection`。用 `{"id":20,"cmd":"open-view","connection":1,"window_id":42}` 保留一个 APP，从 `Attached.attachment.id` 读取其 `attachment`。继续打开另一个 APP 后，用 `{"id":22,"cmd":"select-view","connection":1,"attachment":2}` 选择要观察的画面；用 `close-view` 和同样的两个身份字段分离指定窗口。调试窗口呈现选中的一路，Carbon 客户端可同时呈现各路。

在同一个 APP attachment 上可用 `{"id":25,"cmd":"viewport","size":[800,500],"dpi":144}` 复测产品发出的请求。保持客户区尺寸相同，依次使用 96、144、192、96 DPI，每次等待 `viewport_presented` 后再发下一条。核对 `viewport_applied` 中的实测源客户区、`window_dpi`、`monitor_dpi` 和 `mode`。源显示器采用请求的 DPI 时返回 `Adapted`，采用相邻档位时返回 `Adjusted`，保留原缩放时返回 `Preserved`。源 APP 的 DPI 感知模式决定其窗口报告值。当前 attachment 的实际呈现达到 `min_mapping_id` 后才开放新布局输入；等待状态可见 `state.viewport_pending`。[APP 映射窗口协议](windows-client-integration.md#app-映射窗口的尺寸与手势)

画面子窗口转发原始 WM_KEY/WM_SYSKEY 信息、鼠标按钮、移动与滚轮；显示客户区坐标按像素中心映射到实际捕获图像。每帧和 `Mapping` 使用类型化 `mapping`：`Window` 包含 `window_id`、`geometry` 和按前到后排列的 `surfaces`；`Desktop` 包含 `display_id`、拓扑 `revision`、物理 `bounds` 和 DPI。窗口映射用于选择实际输入目标，阻止点击穿过禁用 owner 或遮挡层；桌面映射使用显示器的物理屏幕坐标，允许标题栏等非客户区交互及普通权限 APP 间切换。`Attached` 的 `attachment.target` 与 `view` 同样使用 `Window` / `Desktop` 变体。JSON 编辑器、日志及本地控件的键盘事件留在本地，画面内的 Tab 仍按原始按键转发。独立调试窗口的本地显示尺寸由交换链处理。产品映射窗口打开、调整大小或跨到另一缩放比例的显示器时，会另外向源端发送客户区物理尺寸与 DPI。纯协议输入也可通过以下命令发送；`point` 是当前显示图像中的物理像素，并非客户区或屏幕坐标。

窗口视图点击远端客户区时，首次点击会等待远端激活、reset ACK 和更新后的图像映射；输入状态栏显示等待、就绪或暂停。等待中的手势有界，五秒内未就绪、失焦、分离、断连或画面布局改变会取消。窗口视图包含的远端标题栏与边框不属于客户区，原生悬停和按下在本地过滤；桌面视图允许这些非客户区操作。已按下按钮在画面外松开时仍发送释放。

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
- 显示器具有独立强身份。显示拓扑变化退休旧显示 ID 和桌面 attachment，先清理输入，再广播新的目录；旧映射不能重绑定到新显示器，客户端需重新选择。零显示器是可恢复的空目录；原生观测或几何错误退休旧身份，后续成功观察产生新身份，仅 ID/revision 耗尽永久关闭 tracker。当前只呈现一个显示器，不合并多个显示器为一幅桌面。
- 父进程掌握显示强身份；媒体子进程使用无生命周期 ID、不能授权输入的 `DisplayObservation`，不在 WGC 线程增加显示通知 HWND。显示读取失败仅退休对应 scene，并保留原始诊断。捕获启动或帧读取失败后若重新观察确认拓扑改变或不可读取，也作为 scene 失效；原生事实未变时仍是媒体故障。编码完成后的观察错误保留类型并归还编码 credit；编码器/包错误仍会终止受监督的子进程。这里不声称 Windows WGC 内部没有辅助窗口。
- 原生输入清理成功后才释放控制租约。失败时保留清理状态并阻止接管。客户端失焦和重连不会重放断线前的持键；物理 UP 后才允许新 DOWN。
- 控制和输入使用独立的可靠双向流。每帧视频使用可单独取消的单向流，视频发送按连接限制并发，各窗口共享该 QUIC 连接的拥塞控制。
- 服务端保留最新原始图像，编码后不任意丢弃 P 帧。客户端编码队列容量为三；丢帧或解码错误后等待新 IDR 并请求恢复。透明度使用独立无损 R8 plane，在线上选择原始数据或 LZ4，解析前检查长度。
- 编码任务绑定其提交时的像素与窗口快照，完成后再次检查附着和几何；失效的编码结果不发布，下一帧要求 IDR。分离不等待编码线程，退出时先清理输入再等待线程结束。编码的三秒期限是协作式取消；同步驱动调用和共享 D3D11 设备争用仍不能保证硬性时间上限。
- 一个 family 复用一个 `KeyboardReceiver` 和按钮所有权。`set_targets` 增加成员保留 epoch；删除成员先释放全部输入并失同步，清理失败保留旧 scope。`InputState` 只有清理 `Complete` 才提供 `resume_after_mapping`。host 主动请求关键帧；保持本地焦点的 viewer 先等实际呈现的映射严格大于该上界且有 enabled foreground surface，再 reset 新 epoch，并等待 ACK 与映射屏障。无本地焦点的 stdio 流程显式恢复输入。
- 合成使用共享 D3D11 设备、透明画布和预乘 alpha，不做 CPU 合成读回。目录最多 256 个窗口，每 family 最多 64 个输入目标、16 个可见 surface；最近 64 条映射只保存元数据。画布每轴最多 16384 像素、BGRA 最多 256 MiB。
- 窗口、网络命令与捕获正常通过事件唤醒原生线程。遇到不完整窗口观察时，每 10 ms 重试、总计最多一秒；期间释放输入并拒绝新的注入，仍允许释放操作。持续失败会报告 fault 并退休附件。超时用于握手、网络存活、受阻传输和恢复，不用于批处理输入。突然终止客户端时，host 最迟在 QUIC 的 30 秒存活期限后进入断连清理；正常 disconnect 主动关闭连接。

桌面输入已接入 OLE message-only 捕获：在 DOWN 前保留实际命中窗口的进程、线程、原桌面与私有标记，捕获仅沿已接受手势的精确线程派生，不扩张公开窗口枚举或 APP 成员权限。原 source HWND 消失后，仍须处理其活线程的捕获义务。未持有按钮时，原生菜单／下拉框的普通窗口捕获有独立路由，不能误当作无捕获的命中点。

清理通过 `SendMessageCallbackW` 发送 `WM_CANCELMODE`，只有确认该原生处理完成后，才可能向仍有效的原 capture 投递一次语义 Escape；超时不授权 fallback。每条 Escape 消息分别复查接收者，成功取消后不为凑齐 UP 而投递到失效窗口，也不注入全局物理 Escape。实际捕获结束、已发出的 mode 义务完成后才释放自有鼠标按钮；拒绝取消的源保持隔离。原发送线程和后续发出取消的恢复线程须继续泵消息，以 `release_all`／`recover_pending` 返回 `Ok` 作为可观察的完成标准。保留 tracker 可使用清理事件；tracker 已销毁时须泵后重新观察。进程退出不保证原生输入已清理，投递成功也不代表应用已消费 Escape。

普通 APP 视图仍遵守原显式窗口 scope，尚不接纳该内部 OLE 窗口；捕获转交其他接收者后也不会自动重放取消。`--desktop` 的完整普通桌面授权不等于所有第三方 APP 都会接受取消。桌面拓扑变化的端到端验收仍待执行。远端 TSF 已有独立 APP 视图入口，桌面视图的文本请求明确返回不可用；客户端原生候选界面的覆盖见[远端文本](remote-text.md)。并行视图、显示缩放和授权音频见[接入契约](windows-client-integration.md)。安全桌面画面／控制与带宽自适应仍待完成。普通桌面的 standalone High 输入已通过核心原生检查点，当前状态见 [高完整性输入助手](windows-input-broker.md)；High OLE、High APP 独立视图及 High 文本不由普通桌面 OLE 结果覆盖。Job 管理的跨进程 APP 归属和会话部署入口见 [Windows 会话与 APP](windows-session.md)，协调模式按受保护的配置启动已安装的 High 助手。输入 ACK 表示控制器已处理原生注入及状态，不能代替任意应用已经消费消息的回执。下述 CaptureService 源关闭死锁仍未修复；成功验收不消除该原生系统风险。

## 验收入口

普通测试不操作用户桌面：

```powershell
cargo test -p anyremote-session -p anyremote-windows-host -p anyremote-debug-client
cargo build -p anyremote-windows-host -p anyremote-debug-client --locked
```

完整输入与实际显示验收仅在 `ANYREMOTE-LAB` 活动桌面执行，使用两个新建的自有 fixture 窗口。把本轮两份 exe 和脚本放到 VM，再在已登录用户的交互会话中运行：

```powershell
./Test-RemoteDebug.ps1 -BinaryDirectory C:/AnyRemoteLab/remote-debug/run-new -EvidenceDirectory C:/AnyRemoteLab/remote-debug/run-new/evidence

# 动态菜单、模态框、独立顶层窗口与 APP 生命周期。
./Test-RemoteWindowFamily.ps1 -BinaryDirectory C:/AnyRemoteLab/window-family/run-new -EvidenceDirectory C:/AnyRemoteLab/window-family/run-new/evidence

# 额外以自有 viewer WndProc 点击建立焦点，验证关闭弹层后的自动恢复。
./Test-RemoteWindowFamily.ps1 -BinaryDirectory C:/AnyRemoteLab/window-family/run-ui -EvidenceDirectory C:/AnyRemoteLab/window-family/run-ui/evidence -ViewerFocus
```

证据目录必须不存在。脚本以 `--stdio` 启动客户端并生成本轮独立身份，检查原生 F24 DOWN/UP、QUIC 画面和真实显示像素、物理坐标、奇数尺寸变更、持键断连与重连、客户端突然退出、源关闭和进程清理。还会校验进程身份后向视频子窗口投递鼠标消息，覆盖首次聚焦点击、标题栏悬停后点击及画面外松开；这证明 WndProc 到远端输入路径，真实系统鼠标点击另行验收，不能把两者混为同一项证据。使用软件编解码路径。`--fixture` 限定实验 VM，不关闭任何外部窗口；手动调试时 client 可传 `--no-activate`，避免同桌面验收抢走源窗口前台。

fixture 初始两个窗口共享显式进程授权，各自保留 F24 黑白像素区域。F8 打开原生菜单，F9 打开禁用 owner 的模态窗口，F10 新建独立顶层窗口，F11 只关闭当前窗口，Esc 关闭模态窗口。其独立 UI 线程运行原生菜单循环，host 输入线程可继续处理网络命令；日志记录原生输入、绘制和窗口/菜单生命周期。窗口家族脚本检查菜单真实选项、模态客户区精确点击与实际显示像素，以及关闭原窗口后兄弟窗口存活、最后窗口触发 `AppClosed`。`-ViewerFocus` 不在弹层关闭后调用 Focus/Inputreset，而检查清理映射上界、实际呈现、新 epoch 与 ACK 的恢复顺序。

桌面往返入口是 `Test-RemoteApps.ps1 -AppFixture -Desktop`，须连接已用 `--desktop` 启动且配置了本轮 fixture launcher 的 host。它检查同连接 APP → 桌面 → 原 APP、同登录/APP PID、独立 attachment、显示映射、F24 解码与实际呈现像素、标题栏按钮所有权及切换清理。仅在 `ANYREMOTE-LAB` 的回环端点增加 `-LocalFixtureEvidence`，才读取本轮 APP 原生日志并自动核验 Shift UP、F8 菜单、F7 下拉框、F6 无焦点 reset、F5 隐藏捕获窗口和 F4 隐藏 owner 菜单。F4 分开发送 Esc/Enter DOWN 与 UP，先证明菜单已在 DOWN 后结束且隐藏 owner 仍为前台，再检查 UP 的原生回执和同步 ACK。其他环境仍需独立取得原生回执。切换后远端清理发送 UP，本地仍需收到实际 UP 才解除发送端的持键屏障；脚本显式模拟该本地释放。桌面像素探针先将真实指针停到采样区外，保持原有像素断言。具体参数见 [Windows 会话验收](windows-session.md#验收)。

OLE 验收入口只允许在专用 `ANYREMOTE-LAB` 的交互登录中运行，创建独立 fixture、host 和 client 进程：

```powershell
./scripts/Test-RemoteOle.ps1 -BinaryDirectory ./target/debug -EvidenceDirectory C:/AnyRemoteLab/ole-new-run
./scripts/Test-RemoteOle.ps1 -BinaryDirectory ./target/debug -EvidenceDirectory C:/AnyRemoteLab/ole-child-new-run -ChildThreadSource
```

证据目录必须不存在。fixture 仅使用注册的内存文本 Drop target，不读写系统剪贴板或用户文件；正常 UP 必须实际产生一次 Drop，后续取消则必须为零 Drop／GetData。它记录 `QueryContinueDrag` 在物理左键仍 DOWN 时选择 CANCEL、目标离开、外层 `DoDragDrop` 返回及实际鼠标 UP 的顺序。捕获结束后，清理 UP 可能先改变异步按键状态，再由外层函数完成返回，所以外层返回时的按键状态只保留为时序证据。脚本同时检查切换、断连、失焦、源 HWND 销毁后的组合按键、F24 恢复以及忽略 Escape 时的持续隔离。最后一个负例用 fixture 私有取消命令收尾，该命令不计产品取消成功。`-ChildThreadSource` 将可见根窗口和实际命中子窗口放在不同 UI 线程，核对各自 HWND／PID／线程及原生捕获归属。

两种源模式各有 20 项检查。普通 message-only capture 在 `WM_CANCELMODE` 中延迟约 300 ms 后释放，必须在原生 mode 完成后才收到清理 UP，且经过 F24／状态屏障仍为零 Escape。真实 OLE 的延迟例另验证 mode 完成、Escape、CANCEL 和鼠标 UP 的顺序。成功取消正例要求语义 Escape DOWN 恰一次、UP 零或一次，并同时满足物理左键仍 DOWN 时明确选择 CANCEL、零 Drop／GetData、恰一次鼠标 UP、F24 恢复后物理 Escape 已释放。它不要求向已经结束的捕获补发 UP；忽略 Escape 而保持活捕获的负例仍严格要求一次 DOWN／UP，且自动重试及重复请求不重放取消。

Host 在同一清理入口合并原生输入和文本服务结果，以事件唤醒为主，附加 10 ms／固定 1 s 的有限补偿重试。预算不因请求或事件延长；到期仍保留隔离，后续实际变化可完成清理。客户端保留等待中的视图选择，待旧租约及已知文本代际清理完成后继续；不同流上晚到的文本事件不会把已经移交的旧租约误判为未释放。

## 桌面 OLE 验证记录（2026-10-29）

最终快照的 host SHA256 为 `7582E51965E9C078F0A1683947D0B03BA64062AC534EEB2A4B89C35AE3262A49`，client 为 `10369E2F0872461EA1A7384A253FFAFFE02EFE42D9546376BDB9D251B30122D7`。以下四组使用同一二进制；完整归档哈希和清理结果保存在 `artifacts/windows-desktop-20261029/final-7582e519-acceptance.json`，持久记录见 [项目记录 58](../.agents/project-memory/58.md)。

| 证据目录 | 通过项数 | 范围 |
| --- | ---: | --- |
| `run-11` | 8 | APP／桌面往返、F8 菜单、F7 下拉框、F6 无焦点、F5 隐藏捕获、F4 隐藏菜单 UP |
| `ole-product-13` | 20 | 普通源、延迟取消、清理与输入恢复 |
| `ole-product-14` | 20 | 实际源子窗口与可见根分属不同 UI 线程，源销毁后的活捕获与恢复 |
| `regression-11` | 36 | 基线 15、窗口家族／焦点 13、媒体隔离 8 |

桌面组原生 Shift DOWN／UP 各两次、F24 各十次；两个 OLE 组各有左键 10／10、右键 1／1、Escape 8／8、F24 9／9，只有正常释放控制例发生一次 Drop。全部取消正例后续 F24 屏障均证明捕获清空、无物理持键、无额外 Drop／GetData。所有精确任务结果已保存并移除，最终 `08:04:42.424Z` 核对本轮进程及所选登录内 AnyRemote host/client 均为零。每个失败尝试也保留原始档案：

- `ole-product-08` 用旧同步超时二进制，在 mode 延迟期间未获得原生完成回执，却已送达 Escape；该对照推动异步完成确认，未将应急收尾当作成功。
- `ole-product-10` 已安全取消且无物理 Escape 持键，但未观察到语义 UP；原始失败保留，正例判据按上述捕获生命周期修正，负例仍保持完整消息对及无重放要求。
- `regression-09` 在基线九项通过后被 Windows 拒绝程序激活。测试仅在首次未聚焦 viewer 检查之后的 resize／新客户端切换点启用既有的自有 viewer 点击路径，仍核对真实远端 DOWN／UP、呈现几何、前台和同步所有权。初始未聚焦与持键重连检查未改变；`regression-11` 使用限定后的脚本通过。中间 `regression-10` 的全局 fallback 版本及旧汇总另存，未覆盖原证据。

本阶段实际执行四轮 `claude-opus-5-5 --effort xhigh` 英文静态审查，记录在 `claude-review/ole-initial`、`ole-followup`、`ole-callback-final`、`ole-route-closure`。第四轮未找到所供路由及唤醒修复的具体缺陷；其两项非阻断建议已采纳：明确以清理返回 `Ok` 判断泵消息义务完成，并独立断言 source-precaution 回调确实唤醒 tracker 事件。审查未执行原生测试；完整依赖另经独立源码复核。

本地 control 48 项单测加一项集成测试、host 75 项、Windows client 72 项和 Linux client 71 项及严格 Clippy 已通过；host 的两个私有 subprocess 入口为 ignored，不算通过项。Rust 1.88、最终 doctest、严格 rustdoc 和 input/control 联合打包验证通过，打包源文件 40 项与清单匹配。最终 control 包 SHA256 为 `383233D777DD5322E753CCB08382FF71161FD6E42548955DDF81D81355436F23`，命令与归档证据在 `checks/ole-delivery-validation.json`；未发布包。冻结运行二进制后只修改文档和测试，未更改运行逻辑。

## 桌面往返验证记录（2026-10-29）

- `artifacts/windows-desktop-20261029/run-04/evidence/` 的 worker 与 APP 结果均为通过，七项检查覆盖 launcher/APP 归属、实际 APP 像素、APP→桌面→原 APP、断线重连保持 APP、重连后的实际像素和正常 `CloseApp` / `AppExited`。切换保持同一 QUIC 连接、Windows 登录、APP PID 和窗口强身份，attachment 各自换代。
- 主显示器为 1920×1080；桌面 F24 黑白变化同时经过解码采样和独立 WGC viewer 采样，标题栏按下/释放的按钮所有权检查通过。fixture 原生日志记录 Shift DOWN/UP 各两次、F24 DOWN/UP 各六次。host 退出码和任务结果均为 0，无清理错误。
- `run-02` 保留了测试未补本地 Shift UP 的失败，`run-03` 保留了桌面采样落入固定色板的失败。脚本改为补本地释放并采样客户区 y=75 的黑白区域，未放宽产品的持键屏障或像素断言。
- 合并视图资源后的 `run-05` 重跑七项 APP/桌面检查通过，原生 Shift DOWN/UP 各两次、F24 DOWN/UP 各六次，host 和任务退出结果均为 0，无清理错误。`regression-03` 通过原有基线 15 项、窗口家族/焦点 13 项、媒体隔离 8 项，共 36 项；此前 `regression-01` 的旧 `Attached.window` 字段及 `regression-02` 的 connected 早于 RemoteAllowed 的脚本竞态均保留失败记录，修正字段和授权等待后通过，未放宽断言。
- 四轮实际 Claude `claude-opus-5-5`、`xhigh` 英文审查保存在 `claude-review/`、其 `followup/`、`final/`、`ownership-review/` 子目录。已采纳匹配资源类型合并、桌面捕获/无焦点 reset、显示通知隔离与恢复，以及隐藏菜单结束后的 owned UP 和捕获启动/完成时的拓扑错误分类；第四轮确认这些源代码修复，无新阻断缺陷。独立核对后，帧读取失败也采用仅在失败时重新观察拓扑的同一分类，未变拓扑仍保留媒体故障。审查为静态阅读，不代替原生验收。
- `run-08` 已到达并通过原生 F8/F7/F6/F5/F4 扩展步骤，随后因脚本把 WM_KEYUP 的通用 `VK_SHIFT=16` 错当成左 Shift 的 160 而失败；原生日志实际有两组 scan code 0x2a 的 Shift DOWN/UP。`run-09` 在桌面 F24 初始采样被指针遮挡，保留失败像素和原生按键记录。脚本已按通用 VK 加扫描码核对 Shift，并统一调用 `Park-DesktopProbe` 避开采样区；F4 同步检查也已加强，未放宽像素或输入断言。
- 最终重建后的 `run-10` 已通过八项检查，包括 F8 原生菜单、F7 下拉框、F6 无焦点 reset、F5 隐藏捕获，以及加强后的 F4 隐藏菜单 Esc/Enter 分离 DOWN/UP。F4 证明菜单在 DOWN 后结束、隐藏 owner 仍为前台，随后 UP 获同步 ACK 且实际原生 UP 在 fixture 恢复前到达。切换保持连接 1、APP 1、PID 9664、窗口 112，attachment 为 2→3→4；worker 于 05:48:06.137Z 至 05:48:44.432Z 运行，host 退出码和任务结果均为 0、无清理错误，精确任务已移除。18 个导出文件已校验，归档 SHA256 为 `E0EA086EBC87ADF675C4D27BB77EA5B48D15E505300D0A72B8748177016D64AD`。`run-10/native-controls-verification.json` 独立核对 Shift 2 组、F24 10 组原生 DOWN/UP 和 F4 的菜单返回后原生 UP/同步 ACK。
- `regression-04` 在基线 15 项和窗口家族前六项通过后失败：模态点击发生于 reset ACK 之后、fresh presented mapping 之前，被输入屏障拒绝。`Family-Frame` 已改为实际呈现采样，菜单/模态输入额外等待 synchronized 且非 arming；产品二进制未变。失败归档 SHA256 为 `E15152BF670513A91177C121427FEA4D676EDD95BFD9A05D5D85C69DD1F41A36`，无清理错误且精确任务已移除。
- `regression-05` 在窗口家族前 11 项通过后，兄弟窗口关闭引发输入状态恢复，脚本未等恢复完成便发送下一次 F11，整轮失败。`Wait-FamilyInput` 现用于每次 `Tap-FamilyKey` 的新 DOWN 前，等待实际呈现和 synchronized 且非 arming；不强制 focus/reset、不重放被拒绝输入，也不改变产品或二进制。失败归档 SHA256 为 `A334AB49A7108DBF5E5748A699D7FCDE239DF488E663A320E54B33702EC91937`，20 个文件已校验，精确任务已移除。
- 最终 `regression-06` 通过基线 15 项、窗口家族/焦点 13 项、媒体隔离 8 项，共 36 项；各阶段退出码 0，无强制终止或清理错误。worker 于 `05:58:23.323Z` 至 `05:59:10.623Z` 运行，host/client 二进制哈希与 `run-10` 一致。归档 SHA256 为 `08D51D7C2AE3B5473D7F9D3E52D87E7609055FA2C596580B3F29AD01B03E90CA`，27 个导出文件已核对；精确任务结果 0 且已移除，`06:01:33Z` 检查来宾所有登录中的 AnyRemote 进程为零。此结果完成本次切换检查点的原生与回归验证，历史失败证据保留。
- `ole-probe-01/findings.txt` 记录当时的独立原生探针：message-only 捕获不属于桌面顶层枚举，`WM_CANCELMODE` 未在观测期限内结束拖放。probe 专有的源取消标志加 owned UP 得到 `DRAGDROP_S_CANCEL`、effect 0、未调用 `GetData`；该私有取消能力不可用于任意第三方 APP，因此不证明通用安全取消。该历史探针不是产品控制器的端到端调用；后续正式 OLE 实现、验收与保留边界见上节。
- 本次为已登录来宾 console 内的独立 host/client、真实 QUIC 回环及显式软件路径。未覆盖协调器 `-Desktop` 接管/归还、跨机器 WAN、硬件编解码、显示拓扑变化的完整链路或 UAC，不把此记录作为整个 Windows 后端已完成的结论。

后续独立的协调器桌面检查点已通过启动失败 Recover、provider／IDD 桌面接管、持键归还和 host Stop 后原 APP 保留，见 [Windows 会话验收](windows-session.md#验收)；这不改变本节 console 运行的原始范围。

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

激活结果直接携带最新窗口几何；首次 DOWN 等待包含该版本的新画面映射，不依赖独立 `WindowChanged` 消息与错误的到达顺序。激活期间保留有界按钮顺序并合并连续移动；若已拥有按钮的 UP 被暂时无法发送的移动或新 DOWN 阻挡，则取消待发手势并立即释放，避免在等待前台或画面时继续持键。

协议回复使用非零 `RequestId`，主动通知使用独立变体。`InputResult` 同时报告本次输入结果、可取得的操作后键鼠状态，以及是否进行了清理；`InputState` 只更新状态，不确认键盘批次。`Detached` 和 `AttachmentRetired` 都区分视图已经退休与原生输入清理是否完成，清理待完成时不能继续取得控制权。回复通道由操作来源决定，与错误码无关。

### 状态所有权重构与关闭故障（同日）

客户端的可移植 `ClientCore` 统一处理 UI/JSON 命令、请求关联和目标切换，
`input_state` 使用明确的激活、reset、点击确认与映射等待状态，`video_view`
保留 Windows 解码和呈现。host 的 `ActiveAttachment` 管理输入所有权，
`WindowStream` 管理捕获、几何绑定和映射，独立且有界的编码线程处理视频。
这些边界留在内部模块；本轮没有新增公共 crate 或改变公共 crate API。

Windows workspace 的全 target 测试、文档示例、严格 Clippy/rustdoc 和 Rust 1.88
检查通过；Linux 的 session/client 测试及可移植检查通过。client 的最后一次
输入 epoch 修正另通过 Windows 27 项单元测试、2 项集成测试，以及 Linux
26 项单元测试、2 项集成测试。host 有 8 项、session 有 21 项测试。

VM 的 `run-10`、`run-11` 完整 15 项检查通过；`run-12..19` 八轮切换后关窗通过；
`run-20..22` 三轮通过时间戳确认 Capture 释放与正在进行的编码真实重叠，
host/client 均正常退出。这些成功记录不能代替下面尚未解决的关闭故障。

`live-07/` 已重新启动本机客户端到 VM 的软件路径，确认 QUIC 连接、帧呈现，
以及现场交互产生的原生鼠标回执和 A→B→A 附着切换。客户端保持运行供手动
验收；这次启动检查不重复声称完成全部自动化像素和生命周期验收。

`run-08` 在源窗口关闭后卡住；保留其原始二进制重跑的 `run-23`、`run-25`
复现同一故障，`run-24` 则完整通过。`run-25` 同时保存 host 和 CaptureService
的小型转储，并按转储中的 GUID/age 加载匹配的微软符号。已确认：

- host 原生线程在 `WindowCapture::drop → GraphicsCaptureSession::Close →
  StopCapture` 的同步 RPC 中等待；编码线程空闲。
- CaptureService 的 `BaseDesktopCaptureSession::Stop` 持有实例的 SRW 锁，
  在取消注册时等待对应的线程池回调结束。
- 该 `OnClosedWait → OnWindowClosed → FireCaptureLostEvent → Stop` 回调
  正等待同一实例的同一把锁。精确 DLL 反汇编、线程上下文中的对象/锁地址及
  `TP_WAIT` 地址确认了服务内部等待环。

实验 VM build 为 `26300.9457`，转储与 PE 固定版本信息中的 CaptureService/
CapturePicker DLL 版本为 `10.0.26100.9278`（文件的显示版本字符串较旧）。
这是已定位但未修复的 Windows CaptureService 死锁。仅延迟 Close、增加日志或
等待一次窗口状态检查不能保证排除源关闭与主动停止之间的竞态；没有将后续
成功运行当成修复。host 目前仍可能因此阻塞原生线程与正常退出，不能宣称本轮
生命周期验收全部通过。故障诊断及两端转储保存在忽略目录
`artifacts/remote-debug-20261013/run-23/`、`run-25/`；没有重启或修改系统服务。

本轮保留模块与协议重构，CaptureService 死锁作为独立未解决问题跟进，不将
捕获进程隔离纳入此次实现。后续需制作只包含源关闭与停止捕获的最小复现，
检查受支持 Windows 稳定版本上的表现，并验证关闭事件与服务清理的真实顺序。
在得到证据前，`Capture::is_closed()` 不视为服务清理屏障；若需要系统组件
卡住时仍保持 host 响应，则另行设计捕获进程的故障隔离与回收边界。

### 窗口家族实现与验收（同日）

本轮增加公开的原生 discovery 与显式输入 scope；APP 目录及授权仍保留在 host
私有 `family::Catalog`。root、owned 弹层和原生菜单共享一个 attachment、GPU
合成视频流及键鼠所有权；独立顶层窗口使用同一 APP 身份、通过列表选择切换。
`--window` 不因为同 PID 接纳独立窗口，`--app-window` 明确保留进程生命周期授权。

窗口家族 VM `run-05` 完成 9 项检查，两端退出码均为 0：原生菜单及实际菜单项
点击、同 attachment 的模态显示和客户区 `(60,60)` 输入、F24 解码/实际呈现像素、
Esc 恢复 owner、F10 独立窗口、原窗口关闭后兄弟存活，以及最后窗口的 `AppClosed`。
旧远程回归 `run-06` 的 15 项检查通过；独立 input-scope `run-03` 的范围、释放与
隔离恢复检查通过，鼠标 DOWN/UP 各 4 次，最终所有权归零。

最终 Windows workspace 全 target 测试、文档示例、严格 Clippy/rustdoc、Rust 1.88
检查通过；client 为 41 项单测与 2 项集成测试，host 为 16 项，session 为 25 项。
Linux client 为 40 项单测与 2 项集成测试、session 为 25 项，workspace 严格 Clippy
通过。控制库与 input 的联合打包及解包后的独立构建通过。

自动恢复屏障要求 `InputState.resume_after_mapping` 仅在清理 Complete
时提供；host 请求新关键帧，focused viewer 必须实际呈现超过上界的 enabled
foreground surface 才发送 reset，随后继续等待 ACK 与映射。最终 `run-07` 的
`-ViewerFocus` 原生 WndProc 场景共 12 项检查通过，两端退出码 0；菜单与模态框
关闭后均验证超过清理上界的实际呈现，再自动 reset，无显式 Focus/Inputreset。
本轮完整日志保存在忽略目录 `artifacts/window-family-20261013/`。
同一最终二进制的 `run-08` 再次通过原有 15 项回归；强杀客户端的退出码为 -1，
其余进程正常退出，断连持键释放与重新连接通过。
本轮八个实验任务已移除，确认没有本轮测试进程残留；日志与失败轮次均保留。

上述验收使用专属 VM、自有窗口、显式软件路径。WndProc 消息投递与远端原生
输入回执不冒充本机物理鼠标覆盖。原先记录的 CaptureService 关闭死锁仍未修复，
成功运行不改变该结论；没有重启系统服务或放宽输入安全检查。

### CaptureService 故障隔离与验收（同日后续）

最小复现和匹配符号的配对转储确认系统服务内部的源关闭/StopCapture 锁循环。
等待 item Closed 或先关闭 frame pool 都不能提供可靠的停止屏障。完整原因、
对照实验及边界见 [CaptureService 关闭死锁](capture-service-deadlock.md)。

host 现在把 WGC、GPU 合成和编码放入同一个受监督子进程，输入、目录和映射
权限留在主进程。超时后终止媒体进程并保留故障状态，禁止自动重建，主进程
仍可释放键鼠、响应状态、断开会话和退出。此处解决系统故障拖死 host 的问题，
不宣称修复 Windows 服务内部死锁，也不保证终止客户端能清除服务中的锁环。

专用隔离验收入口：

```powershell
./Test-RemoteMediaIsolation.ps1 -BinaryDirectory C:/AnyRemoteLab/media-isolation/run-new -EvidenceDirectory C:/AnyRemoteLab/media-isolation/run-new/evidence
```

脚本验证精确进程身份后只挂起本轮媒体子进程，不操作系统服务。最终构建的
`host-06` 通过全部 7 项检查，原生键盘/鼠标释放约 39/40 ms，约 5 秒主动报告
故障并确认子进程退出；后续状态查询和正常退出通过，没有媒体子进程重建。
同一构建的 `host-05` 常规 15 项、`host-07 -ViewerFocus` 家族 12 项全部通过。
host 最终 38 项单测、严格 Clippy、Rust 1.88 和格式检查通过；本轮 workspace
检查与公共包验证详见上述诊断文档。

证据保存在 `artifacts/capture-close-20261013/`，含失败轮次、转储和最终验收。
本轮 13 个任务已移除，无本轮进程残留，系统 CaptureService 未重启。以上仍
限定 VM、软件路径与消息投递验收；没有增加跨机器或物理鼠标覆盖的声明。

### 远端文本协议（2026-10-23）

调试客户端增加 `text-open`、`text-snapshot`、`text-apply` 和 `text-close` JSONL
调用。host 的 `--text-service` 接入显式安装的远端 TIP，提供原生上下文、组词、
一次性 Unicode 提交、几何绑定和异步清理结果。键盘 ACK 与文本结果独立，
切换窗口会等待键鼠及文本的联合清理；默认诊断不输出正文。

Windows 桌面映射现通过本机输入法接入这套 APP 文本协议。TIP 部署、调试验收入口、原生终态语义及分阶段验证记录见 [Windows 远端文本](remote-text.md)。
