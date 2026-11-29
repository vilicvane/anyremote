# Windows 客户端接入契约

当前源码使用内部协议 v4，Host 与客户端需成对更新。客户端可以接入已授权的 APP／桌面、键鼠和 APP 文本，以及多窗口、窗口资产、应用音频和显式剪贴板交换。目标窗口 DPI、非客户区命中及输入都与实际呈现的画面关联。可操作的启动方式见[桌面客户端说明](../apps/desktop/README.md#连接-windows-remote)。

线上类型以 [protocol.rs](../crates/anyremote-session/src/protocol.rs)、[validation.rs](../crates/anyremote-session/src/protocol/validation.rs)、[media.rs](../crates/anyremote-session/src/media.rs) 和 [transport.rs](../crates/anyremote-session/src/transport.rs) 为准。`anyremote-session` 是 `publish = false` 的内部协议包；[公共 crates](crates.md) 提供原生能力和状态模型，不等于 host 已接入其全部能力。

## 可选择的受控环境配置

| 配置 | 本机启动条件与客户端可用范围 | 限制及已有证据 |
| --- | --- | --- |
| 当前登录的 Medium host | 明确授权窗口／APP launcher；加 `--desktop` 后可选普通桌面显示器 | APP 生命周期、APP↔单显示器切换、键鼠、普通桌面 OLE 与软件视频已有原生验收。普通 UIPI 边界仍适用 |
| 当前登录的 Medium host＋High 助手 | 同一管理员登录的普通终端启动 `--desktop --input-broker INSTALLED_EXE`，本机用户完成真实 UAC | High／Medium 目标、跨窗口持键、异步分离、持键断连清理已验收。整个 desktop attachment 由 High 控制；APP attachment 仍走 Medium。协调模式的 helper 路径由受保护配置给出，不能同时另传命令行 broker 路径 |
| 正式协调会话 | 本机选择已登录、Active／Unlocked 的会话，安装 provider／可信 IDD，用 `Start-WindowsSession.ps1` 明确接管；可带 `-Desktop` | 同一 build04 的 Medium03／High03 已分别通过九项 APP／桌面检查、持键归还、正式 Stop 后 APP 保留。High03 还验证了延迟超过45秒的真实 UAC、InputPrepared→远端 Activate、唯一 High owner 与组合清理；High04 另覆盖提权前端口占用失败的正式 Recover，其余取消／异常恢复独立验证 |
| APP 文本附加配置 | host 配置已安装且已为目标用户启用的 `--text-service ABSOLUTE_DLL_PATH` | 普通权限 APP 的 TSF 组词、Unicode 提交与清理已有原生验收；安装工具目前限制实验 VM。桌面 TextOpen 明确返回 Unavailable，High 文本未接入 |

`--desktop` 授权整个普通桌面的交互，包括任务栏、运行对话框与 launcher 列表外的 APP。协议启动使用本机给出的预设项、已安装应用搜索或完整路径授权。High 助手在普通桌面处理已授权的高权限输入。一个 Windows 会话最多同时保留四个独立 APP 视图，整桌面视图独占显示映射。所有视图共用唯一的键鼠和文本控制权。

`Welcome` 发布协议版本、会话和连接身份，以及本机的 `app_audio`、`microphone`、`clipboard_exchange` 配置。对应的设备或交换操作仍须取得各自的终结回复。客户端可以依据本机配置呈现入口，并依据运行中的授权、设备状态和实际回复更新可用性。音频、交换、系统 Passkey 与安全桌面的进度见[附加通道说明](windows-client-channels.md)。

独立 Host 和正式协调会话的启动脚本均接受 `-AllowAppAudio`、`-AllowClipboardExchange` 和 `-VirtualMicrophoneEndpoint <本机端点 ID>`。三个授权分别生效，默认均关闭。

## 最短可运行入口

在已明确授权的 Windows 测试登录中，从仓库根目录构建并生成一组新身份。下列 host 会开放该登录的整个普通桌面；首次联调使用回环和显式软件路径。

```powershell
cargo build --locked -p anyremote-windows-host -p anyremote-debug-client
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
$integrationIdentity = Join-Path $PWD ('artifacts/client-integration-' + [Guid]::NewGuid().ToString('N'))
./target/debug/anyremote-windows-host.exe --init-identities $integrationIdentity
if ($LASTEXITCODE -ne 0) { throw 'Identity creation failed' }
Write-Host "Identity directory: $integrationIdentity"
./target/debug/anyremote-windows-host.exe `
  --listen 127.0.0.1:47990 `
  --identity (Join-Path $integrationIdentity 'server.json') `
  --desktop --software
```

保持 host 运行，在第二个普通终端将刚输出的目录作为 `-IdentityDirectory` 的值：

```powershell
./scripts/Start-RemoteDebug.ps1 -Mode Client `
  -IdentityDirectory 'C:\ABSOLUTE\PATH\TO\client-integration-NEW_ID' -Software
```

在客户端 JSON 编辑器中逐条发送，并等待各步结果；示例 `display_id` 必须替换为本轮 `Displays` 返回的 ID：

```json
{"id":1,"cmd":"list-displays"}
{"id":2,"cmd":"desktop","display_id":1}
{"id":3,"cmd":"focus"}
{"id":4,"cmd":"state"}
```

等待本地 `state.synchronized=true` 且 `state.arming=false`，再使用 viewer 输入。`state` 同时发出服务端 Status 查询，本地诊断与服务端快照不能互相替代。正常退出使用客户端 `quit`，随后在 host 终端输入 `quit`；等待退出和清理结果。

APP 联调在 host 启动时增加 `--launchers ABSOLUTE_JSON_PATH`，文件格式与正常关闭语义见 [APP 配置](windows-session.md#app-的配置与生命周期)。配置中的已有绝对可执行路径由本机选择；客户端只发 launcher ID。若只需现有窗口，可使用 `--window HWND` 或 `--app-window HWND`，两者授权范围不同，见 [host README](../apps/windows-host/README.md)。示例 HWND 只能用于本机启动授权，线上请求使用 host 返回的 window ID。

High 配置按 [助手构建／安装／启动](windows-input-broker.md) 执行，不能直接运行用户可替换目录中的 helper；`Start-RemoteDebug.ps1 -Mode Host` 尚无 broker 参数。协调会话按 [会话安装和完整入口](windows-session.md#安装和完整会话入口) 准备受保护的组件、身份、凭据和驱动，用 `Start-WindowsSession.ps1`／`Invoke-WindowsSession.ps1` 管理 Start、Return、Stop、Recover；这些本机动作不由 QUIC 客户端代办。

跨机时 host 监听指定接口，client 连接实际地址，部署方单独配置 UDP 连通性。只通过可信路径交付该 client 的身份文件，server 私钥留在 host；Windows 身份文件继承所在目录 ACL，应使用私有目录。当前没有自动配对／发现／NAT 中继／凭据吊销管理。回环验收不构成跨机或 WAN 验收。

## 建链与消息

Rust 客户端可直接使用 `Identity::load`、`connect`、`Link`、`read_message`、`write_message`、`MediaReceiver`。读写任务需要调用方的 Tokio runtime。实现其它语言适配器时遵循同一现有字节格式：

1. QUIC 双向 TLS，ALPN 为 `anyremote-session-4`，校验服务名 `anyremote-session`、CA 及证书用途。双方持不同私钥，`Link.peer_id` 为证书 SHA-256 指纹。
2. 客户端打开两条可靠双向流，各自先写四字节标签：control 为 `41 52 01 00`，input 为 `41 52 01 01`。服务端拒绝重复标签及错误版本；不为每个 APP 建新连接。
3. 两条流后续都是大端 `u32` JSON 字节长度＋UTF-8 JSON，长度上限 128 KiB。没有换行分隔，也没有 debug-client 的 `event/reply/wire_id` 外壳。保持每条流的长期 reader；取消部分读写后必须退休连接，不能用新 read 继续解释残帧。
4. 接收 `ServerEvent::Welcome` 并核对 `version: 4`、`session_id` 和 `connection_id`。开始映射前需同时取得当前连接的 `WindowsSessionInfo.state == RemoteAllowed`、`InputDesktopChanged { state: DefaultActive, revision }` 和相同 revision 的 `InputDesktopReady`。目录、状态查询和本机归还可在桌面恢复期间进行。
5. 分别持续接收 control、input 和视频；控制／输入是独立流，跨流不保证先后顺序。入站事件使用 `validate()` 后再更新状态；出站请求也应验证。

ControlRequest 的实际 JSON 示例：

```json
{"id":1,"command":"WindowsSessionStatus"}
{"id":2,"command":"ListLaunchers"}
{"id":3,"command":"ListApps"}
{"id":4,"command":"ListWindows"}
{"id":5,"command":"ListDisplays"}
{"id":6,"command":{"LaunchApp":{"launcher_id":"editor"}}}
{"id":7,"command":{"Attach":{"window_id":42}}}
{"id":8,"command":{"AttachDesktop":{"display_id":1}}}
```

最后两个附着例子是不同选择，不能并发请求以绕过旧 attachment 清理。ID 均为示意值。`RequestId` 是非零 `u64`，客户端在整个连接中分配递增 ID，关联每个请求的唯一终结回复；无请求关联的推送不是 ACK。JSON 的 `u64/i64` 标识、时间和序列应无损保存在 Rust 或等价整数类型中，不经过 JavaScript `Number` 的精度截断。

| 请求 | 终结回复／后续事实 |
| --- | --- |
| ListLaunchers | Launchers；launcher 配置在 host 启动时加载，没有后续变更推送 |
| ReadLauncherIcon | LauncherIcon，含同一请求 ID、启动器 ID 和可选位图 |
| SearchApplications | ApplicationSearchResults，含同一请求 ID、应用列表和截断标记 |
| LaunchExecutable | AppLaunched，按本次启动的 app_id 关联后续窗口 |
| ListApps／ListWindows／ListDisplays | Apps／Windows／Displays；目录后续还会收到变更推送 |
| LaunchApp／CloseApp | AppLaunched／AppCloseRequested；窗口可晚于启动出现，只有 AppExited 表示受管理 Job 已空 |
| Attach／AttachDesktop | Attached，含本轮 attachment 与 ViewInfo；不代表已获得输入权 |
| Activate／Resize／RequestKeyframe | Activation／Resized／KeyframeRequested；Activate 可能 NotForeground，不能伪报成功 |
| SetWindowViewport | WindowViewport 回报源客户区实测尺寸、窗口和显示器 DPI、显示适配结果以及可接受的新画面起始 ID |
| WindowHitTest | WindowHitTest；按请求 ID、attachment、画面映射、窗口和位置匹配原生结果 |
| Detach | Detached，逻辑视图已退休，但 cleanup 可能 Pending |
| Status | Status，含整个 host 会话的 attachments 与全局租约；按每项 attachment.connection_id 与 Welcome.connection_id 判断归属。用于核对当前事实，不是清理重试命令 |
| ReturnLocal | LocalReturnRequested，仅确认接受请求；WindowsSessionChanged 发布后续授权／清理状态 |
| 键鼠 InputRequest | InputResult；拒绝也有终结回复，状态可能缺失，不能更新另一个 attachment |
| Text InputRequest | TextResult；不能把它当成键盘批次 ACK |

失败判断依据 `Failure.code`、InputOutcome、CleanupResult 与相应身份，诊断 `message` 只用于展示。跨流通知可能先于其请求回复到达；即使旧视图已移除，也要保留其已知清理事务，直到得到匹配终态。

打开已有窗口时，如果 Host 在读目录或窗口几何期间遇到并发变化，会为原来的 `Attach` 请求等待下一次完整的目录观察，最多一秒。客户端继续等待同一请求的 `Attached` 或 `Error`。Host 在创建输入控制器和媒体视图之前重新核实窗口身份、所属应用以及会话和桌面授权。窗口已关闭或被替换、授权结束、等待超时都会终结该请求。新的窗口打开请求按抵达顺序处理，等待中的窗口与已打开的窗口共用四个视图名额。

UI2／VIEW2 的两端均运行 `c6052b6` 时，先拖宽并分离一扇窗，再单击第二扇窗，在桌面稳定时可以打开。若在第一扇窗还原后让一个无关的测试窗口连续创建、关闭约 423 毫秒，分离后约 32 毫秒单击第二扇窗，客户端只发起了一次打开，收到 `window changed during observation`，没有首帧。两扇原窗仍然存在，全程为 96 DPI。[旧版双机对照](../artifacts/desktop-open-existing-20261127/oldpulse01-results.json) · [点击与打开请求](../artifacts/desktop-open-existing-20261127/oldpulse01-handoff-portrait.json)

两端换用 `8bdf82f` 后，在同一组 96 DPI 窗口上重复对照。桌面稳定时，分离后 53 毫秒单击第二扇窗，271 毫秒看到首帧。在相同的短时目录变化期间，分离后 52 毫秒单击，Host 为连接 2 的原请求 162 等待了一次目录稳定，随后打开原窗口 3。客户端只发出一次打开请求，870 毫秒后呈现了映射 4 的首帧。两个窗口的画面颜色均与各自源窗口匹配，分离后两个原窗口的位置恢复，剩余映射为零。[稳定桌面](../artifacts/desktop-open-existing-20261127/formal01-results.json) · [目录变化、首帧与源窗口核对](../artifacts/desktop-open-existing-20261127/formalpulse01-results.json)

同版 Host 的 8 项开窗回归覆盖目录变化、同一窗口移动、关闭与替换、撤权与断连、排队顺序及创建资源后的失败。Windows 本地完整测试共 1117 项通过、26 项按原配置忽略。全部 15 项本地工作流检查通过，包括最低 Rust 版本 1.88 和 11 个公共 crate 打包。[开窗回归与旧版反例](../artifacts/attach-observation-20261127/source-validation-01.json) · [同版完整检查](../artifacts/terminal-hit-20261127/local-validation-8bdf82f.json)

UI2／VIEW2 两轮共四次打开，均呈现了各自映射的首帧。工作站空闲、客户端正常退出后，A9457 归还旧会话，确认连接数为零，旧 Host 正常退出并完成清理。随后 `8bdf82f` 在原端口 49331 启动，实读的运行文件与双机验收版本一致。六个原源进程的 PID 和创建时间均保留。[四次双机开窗](../artifacts/desktop-open-existing-20261127/acceptance-8bdf82f-01/two-machine-acceptance.json) · [旧会话归还](../artifacts/terminal-hit-20261127/workstation-8bdf82f/Return.json) · [新会话启动](../artifacts/terminal-hit-20261127/workstation-8bdf82f/Start.json) · [运行文件与端口核对](../artifacts/terminal-hit-20261127/workstation-8bdf82f/active-readback.json)

工作站用原配对单击 PID 11880 和 11124 的原窗口，两次都建立了一个映射并呈现首帧。源窗口从 96 DPI 切到 192 DPI，客户区分别为 1774×1369 和 1768×1362，两幅画面均能看见上下输入框和按钮。分离后两个原 HWND、外框位置和 884×681 客户区均恢复，DPI 回到 96。私有桌面的测试点击后，焦点仍停在根窗口，测试程序因此没有发送 F23。恢复常驻后，客户端用原配置自动连接 `remote 1`，显示 13 个窗口条目，包括六扇原测试窗，两个启动预设均在。Host 确认测试连接已释放，当前仅有常驻连接。[工作站画面、焦点与分离读数](../artifacts/desktop-open-existing-20261127/workstation/workstation-smoke.json) · [常驻客户端目录](../artifacts/desktop-open-existing-20261127/workstation/workstation-directory.json) · [Host 连接与六个源进程](../artifacts/terminal-hit-20261127/workstation-8bdf82f/resident-readback.json)

在同版 UI2／VIEW2 的 96 DPI 测试中，通过前台映射依次点击 RichEdit 和 EDIT 控件，各按一次 F23。源窗口的焦点分别落入对应控件，按下和抬起计数从 0/0 增至 1/1、2/2，两次松手后均无按键滞留，映射正常分离。[源焦点、按键计数与分离回执](../artifacts/desktop-open-existing-20261127/workstation/vm-native-input.json)

入口用 `ListWindows` 的首个快照建立候选列表，按 `window_id` 合入 `WindowOpened` 和 `WindowChanged`，收到 `WindowClosed` 时删除对应项。独立且可见或已最小化的窗口可供选择。应用标签可晚于窗口到达。目录含窗口元数据，位图和进度通过 `ReadWindowAsset` 按需读取。`WindowAttention { window_id }` 是 Shell 针对当前目录窗口给出的单次提醒提示，历史次数和持续时间未知。

开启 `--desktop` 的 Host 会在普通输入桌面就绪后列出同一 Windows 用户、登录和会话中已打开的普通应用窗口，包括已最小化的窗口。自动发现只纳入 Host 能核实身份的窗口，目标进程的完整性级别须低于 High 且不高于 Host。点选窗口即可通过 `Attach` 建立映射。任务栏、桌面背景、隐藏窗口和被 DWM 隐去的窗口不作候选，菜单与所属弹窗跟随其已纳入的窗口。锁定或切换输入桌面会收回这批自动发现的窗口，普通桌面再次就绪后重新观察。

显式选定的窗口和本次启动的 Job 保留各自的授权与应用 ID。其他独立窗口按窗口生命周期各自分配目录身份，同一进程的两个独立窗口也可以分别映射。`ListApps` 和 `CloseApp` 仍只管理本 Host 启动的应用。分离一个外部窗口会保留远端程序。目录上限为 256 个窗口，包含所属弹窗。显式授权先占用名额，余下容量优先保留已映射的窗口和上次列出的窗口，每组根窗口及其所属窗口一起纳入。

整桌面连接的 `ListWindows` 返回同一桌面授权期间最近一次成功发布的目录快照。窗口正变化时，客户端仍可用这份快照填充首屏。切换桌面后，若新目录尚未就绪，Host 先返回空列表，随后为新目录的每个窗口发送 `WindowOpened`。实际建立映射时会重新核实目录和窗口身份。

前台切换会让之前的输入坐标需要重新核实。只要源窗口的身份、可见性、所属窗口和桌面授权仍有效，已有映射就应继续存在。双机复现时，`78c39ac` 在启动另一个短命程序后错误地移除了两个映射。两扇源窗口一直存在，控制连接和桌面授权代次也相同。Host 重新列出了相同的应用和窗口编号，但此前发出的 `WindowClosed` 已让客户端关闭映射。原生跟踪确认这批窗口的输入版本同时改变，窗口身份、归属、可见性和样式均相同。[协议事件](../artifacts/desktop-window-discovery-20261126/wire-proof.log) · [原生对照](../artifacts/desktop-window-discovery-20261126/native-wire-proof.log)

UI2 客户端连接 VIEW2 上的 `b189846` 发布包，连续四次启动同一个短命程序，两路映射均保留了原来的编号和源 HWND。另一轮中，隐藏一个源窗口后，只撤下了对应映射。在留下的编辑器里点击输入框并按 F23，远端控件获得焦点，按下和抬起次数各增加一次，原文保持完整。[四次窗口身份对照](../artifacts/desktop-window-discovery-20261126/release-stability.json) · [保留窗口的输入验证](../artifacts/desktop-window-discovery-20261126/release-sibling-input.json)

A9457 在工作站零映射且正常断开后切到同一发布包。原配对、原端口的 `ListWindows` 在升级前返回 0 项，升级后返回 14 个独立窗口，其中 5 个已最小化。六个原进程的 PID 和创建时间跨切换保持一致，每个进程均有一个窗口出现在新目录中。此时 `ListApps` 为 0，新 Host 尚未启动任何托管应用。GitHub 工作流保持停用，本地针对该提交执行了 Windows、Linux 和最低 Rust 版本检查。[升级前](../artifacts/windows-a9457-presets-20261126/readback/before.json) · [升级后](../artifacts/windows-a9457-presets-20261126/readback/after-b189846.json) · [进程及启动回执](../artifacts/windows-a9457-presets-20261126/start-b189846.json) · [本地检查](../artifacts/desktop-window-catalog-20261126/local-validation-b189846.json)

工作站首页依次点选 text-a、text-b、text-a、text-b，四次均启动了独立进程，取得首帧并在正常关闭后退出。点选两个升级前已存在的文本窗口也能在约半秒内看到画面。分离这两个映射后，六个原进程及其窗口均保留。另一个原文本窗口（本次会话的窗口 21）在首帧前退役，目录行和源进程均仍存在。[四次预设启动](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-bc61dc8c2134400ab74c80b32651c77b/receipt.json) · [三个既有窗口的逐项结果](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-affa9e688643418a9835c19572854f1c/receipt.json)

### 启动前的应用图标

每次连接先读取 `ListLaunchers`。只有该连接的 `Launchers.launcher_icons` 为 `true` 时，才按需发送 `{"id":10,"command":{"ReadLauncherIcon":{"launcher_id":"editor"}}}`。缺少此字段的 v4 Host 继续使用客户端占位图。目录只带名称和 ID，读取图标无需启动应用或打开窗口。

Host 从本机配置的可执行文件读取内嵌图标。有资源时，`LauncherIcon.image` 使用与窗口图标相同的 `WindowBitmap`，上限为 48×48、逐行紧密排列的 straight RGBA8，线上以 base64 编码。没有可用资源时 `image` 为 `null`。启动器 ID 不存在时返回同一请求的 `Error(UnknownLauncher)`。同一 Host 的启动器图标和窗口资产共用八个读取名额。客户端按连接、请求 ID 和启动器 ID 匹配回复；两台主机上的同名 ID 可以有不同图标。

### 搜索已安装应用和按路径启动

每台 Host 可以单独开启以下两项权限。客户端从该连接的 `Launchers` 回执读取能力，缺少的字段按 `false` 处理。已有的预设启动项仍由 `ListLaunchers` 列出。

| 本机 Host 选项 | 客户端能力字段 | 操作 |
| --- | --- | --- |
| `--allow-app-search` | `app_search` | 用 `SearchApplications { query }` 搜索远端应用名称或可执行文件名。每项含 `id` 和 `label`，可用该 ID 读取图标或发送 `LaunchApp`。 |
| `--allow-launch-by-path` | `launch_by_path` | 用 `LaunchExecutable { path }` 发送远端本地固定磁盘上的完整 .exe 路径。支持空格、中文和文件名中的单引号。整段作为一个文件名，参数列表为空。 |

PowerShell 启动入口的对应开关是 `-AllowAppSearch` 和 `-AllowLaunchByPath`。Host 启动时为当前远端用户读取经典程序的 App Paths 注册和开始菜单快捷方式。搜索文本限 128 个 UTF-8 字节，每次最多返回 32 项；`truncated` 表示建目录时读取不全，或本次匹配多于返回数量。新安装的程序在下次构建目录时可见。多远端客户端应在每个结果上保留连接身份，按用户选中的远端发送启动请求。

两种启动均返回 `AppLaunched.app.app_id`。按路径启动时 `launcher_id` 为 `null`。等待同一会话出现该 `app_id` 的独立窗口再建立映射。若单实例程序把请求转交给已运行的进程，本次受管进程可以先退出，旧窗口仍归原进程。仅提供打包应用激活入口的程序，以及需要命令行参数或提权的快捷方式，均在本轮经典程序搜索的范围以外。Windows 对商店应用提供按应用模型 ID 激活的独立接口。[Microsoft 应用注册](https://learn.microsoft.com/en-us/windows/win32/shell/app-registration) · [打包应用激活](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-iapplicationactivationmanager-activateapplication)

工作站的 `remote 1`（A9457）在原端口、配对和 Windows 登录中升级到 Host `516c983`。从归还旧会话到启动新版 Host，六个源进程都保留了相同的 PID 和创建时间。用原配对连接新版 Host，实测应用搜索、按路径启动和启动前图标三项能力均已开启，目录中仍有原预设启动项 `v4-text-a` 和 `v4-text-b`。[归还回执](../artifacts/windows-a9457-launch-ca9ceb3/phase-current-Return-124212.json) · [启动回执](../artifacts/windows-a9457-launch-ca9ceb3/phase-new-Start-124331.json) · [配对连接读回](../artifacts/windows-a9457-launch-ca9ceb3/verified.json)

A9457 的开始菜单用 `%windir%\system32\charmap.exe` 指向「字符映射表」。在远端尚无该进程时，按名称搜索得到 `Character Map`，再用结果中的 ID 读到 48×48 图标。这两步均可在用户决定启动前完成。[原始快捷方式](../artifacts/windows-a9457-launch-ca9ceb3/charmap-before.json) · [搜索及图标读回](../artifacts/windows-a9457-launch-ca9ceb3/verified.json)

工作站随后用原保存配置，在私有桌面运行发布版客户端。按名称启动时映射到 A9457 新建的应用 1（PID 16040），按完整路径 `C:\Windows\System32\charmap.exe` 启动时映射到应用 2（PID 8100）。两次均显示源窗口首帧，从客户端正常关闭后，对应远端进程均已退出。工作站恢复常驻客户端后，Host 日志记录到新的唯一在线连接。[工作站两次启动与关闭回执](../artifacts/desktop-launch-flow-20261126/workstation-qa/run-3cc434fa52004ed7b6b4768cbce9b3e6/receipt.json) · [Host 重连记录](../artifacts/windows-a9457-launch-ca9ceb3/workstation-reconnect.json)

### APP 映射窗口的尺寸与手势

客户端从 `3e6c1e2` 起可协商 `Welcome.mapped_pointer_gestures`。按下、移动和松开使用同一手势 ID、有符号的源坐标，以及每个事件发生时指针下的映射和像素。移出所有可用映射时落点为空。源窗口的捕获和落点窗口的身份分别记录。Host 在能持续约束原生接收方之前保持该能力关闭。原生对照覆盖了鼠标静止时目标窗口变化、目标在悬停时取数，以及松手前的实际捕获交接。[跨窗口行为与可运行的原生对照](windows-mapped-window-drag.md)

在 UI2 的 AnyRemote Windows 客户端（`3e6c1e2`）通过现有输入路径映射 VIEW2 的原生编辑框，实际拖选第 3 到第 10 个字符。源控件通过 `EM_GETSEL` 返回选区 `[2, 10)`，本地松手后鼠标捕获为空。测试恢复了原选区并核对正文。此回执覆盖普通配对中的单窗口拖选，跨窗口投放仍待两端验证。[双机拖选回执](../artifacts/mapped-pointer-20261127/ordinary-selection-0c55d04059e84ce7bdbf7a86ac19ad12.json)

同一普通配对上的客户端 `ea4c2fc` 映射自绘标题栏测试窗，通过首帧后实际拖动。本地映射和源 HWND 均向右移动 72、向下移动 24 个物理像素，源端进入和退出系统移动循环各一次，松手后左键已释放。随后关闭映射并恢复源窗位置。[双机外框回读](../artifacts/mapped-pointer-20261127/ordinary-root.json) · [现存应用原生拖放与授权边界](windows-mapped-window-drag.md#已打开的-windows-资源管理器)

#### 同窗拖放的双机回归

在 VIEW2 的临时目录放一个普通文件和一个子文件夹。以详细信息视图打开目录，在 UI2 通过 AnyRemote 映射这扇资源管理器窗口。从文件名拖到上一行的子文件夹后松手，全程处于原映射内。应从远端文件系统确认它只移动一次，内容与源一致，再核对远端左键和鼠标捕获都已释放。把测试文件移回，在同一映射里立即再做一次。可在源桌面直接拖动同一文件作对照。

`8bdf82f` 两端正式包复现了卡住。源窗口内的实际拖动距离为 28 个物理像素。客户端已抬起左键并解除本地捕获。远端指针仍在原 Explorer 根窗内，OLE 辅助窗口持有捕获，左键仍按下。Host 日志确认一次移动被拒绝，后续清理同样失败。关闭本地映射后远端仍保持该状态。实验机在原测试落点释放按钮后，直接在远端走同一路径，文件正常移入目标且捕获清零。[原发行包两端回读](../artifacts/mapped-pointer-20261127/paired-explorer-stuck-e21262c027b8443da7e014410c998989.json) · [关闭映射和源机直接操作](../artifacts/mapped-pointer-20261127/paired-explorer-controls-e21262c027b8443da7e014410c998989.json)

同版客户端仅增加诊断输出后再次复现。Host 已接受按下和两次移动，拒绝接下来的移动时，回复仍有一个按键未释放，清理为 Pending。稍后真实松键到达客户端，此时旧输入代次已经结束，这次松键未再发往 Host。测试分别检查文件是否到达目标和是否释放按键。清理完成本身不足以证明投放成功。[脱敏的输入请求及回执顺序](../artifacts/mapped-pointer-20261127/paired-ole-input-8bdf82f.txt) · [诊断版复现](../artifacts/mapped-pointer-20261127/explorer-pair-0b43f9d2641942558a54202dfb1a1490.json)

工作站配对的 A9457 还出现过一次 Terminal 拖放未结束。旧 Host `8bdf82f` 的映射数已归零，读回的租约仍为 `Releasing { attachment: 5 }`。打开原有文本窗时，Host 明确报告原生鼠标捕获在授权窗口之外。在源登录中观察到左键仍按下，Windows 的 DataExchangeHost 持有捕获。指针停在同一像素时，其下方的 Terminal 顶层窗口已经发生过变化。经操作者明确选择，在原落点只发一次松键；系统接受后，原线程与前台的捕获均清零，原左键抬起，随后两次 Status 均为 Available。此次观察没有数据目标的投放回执。这个现场恢复步骤需要操作者决定落点，不作为断线时的自动恢复行为。[旧租约](../artifacts/mapped-pointer-20261127/workstation-afeb-lease.json) · [原窗被拒时的错误](../artifacts/mapped-pointer-20261127/workstation-afeb-oldhost/workstation-smoke.json) · [松键前后的源端状态](../artifacts/held-text-motion-20261128/switch-4569a7a/readback/authorized-release.json) · [松键后的租约](../artifacts/mapped-pointer-20261127/workstation-lease-after-release.json)

工作站沿用原配对在空闲时切换至 Host `4569a7a`，六个原有源进程保留。在 192 DPI 的 Terminal 映射中，操作者把第一个标签拖向第二个标签右侧，报告中途看不到位置反馈。事后抽查的两扇 Terminal 窗口各有一个可见标签。两端左键均已抬起，源端鼠标捕获已清零。最后一个被拒的移动到达时，原映射已失去控制权。启动带控制台的诊断程序会短暂改变前台，记录不足以判断这笔拖动是否拆出了新窗口。[升级回执](../artifacts/held-text-motion-20261128/switch-4569a7a/readback/active.json) · [源窗口和标签读回](../artifacts/held-text-motion-20261128/switch-4569a7a/readback/new-stall-strip-01.json) · [最后的移动](../artifacts/held-text-motion-20261128/switch-4569a7a/readback/new-stall-01.json)

**同窗标签换序的回归步骤。** 在一扇测试 Terminal 中建立 A、B 两个可辨认的标签。按住 A，移动到 B 的中点，停留，再移至 B 宽度的 72%，再次停留，最后松开。分别记录两次仍按住时的源桌面标签栏和客户端已呈现的标签栏，核对被拖标签的位置、旁边标签是否让位。松手后读取原窗口中的标签顺序、两端外框、源端按键和捕获，再点击另一标签。另测快速拖放，以及终点刚越过 B 右边缘的路径。按住时的反馈和最终换序各自判定。

在 96 DPI 的 UI2／VIEW2 上，客户端视频与源客户区一比一。慢拖至 B 的 72% 后，A、B 在同一个根窗内换序。按住期间源桌面显示随指针移动的标签，映射中只看到旁边的标签让位。对同一源 HWND 同时开两路原始 Windows Graphics Capture，分别关闭和开启 `IncludeSecondaryWindows`，两路各收到 32 帧；指针位于第二标签中心时，两路均缺少浮动标签。原线程及前台线程均由不可见的系统窗口持有捕获，取样时标签栏上方未发现相交的可见顶层窗口。[两端过程画面](../artifacts/mapped-pointer-20261127/tab-visual-client-inner-57316d368507/phases.png) · [两路原始捕获与原生状态](../artifacts/held-text-motion-20261128/tab-strip-wgc-01/inner-02/rows.jsonl)

快拖至第二标签右缘外 3 像素时，另一次失败出现在指针到达第二标签中点后。客户端已松手，24 秒后源端仍保持左键和系统捕获。原测试 HWND 仍有效，Host 在更新同组窗口的输入范围时报告原生捕获超出范围，随后结束了映射。测试人员等原测试窗回到指针下方后完成释放，原窗口仍可重新映射。此例和工作站事后已无捕获的现场分别记录。[客户端按键与窗口](../artifacts/mapped-pointer-20261127/tab-visual-client-past-bf5e264299c6/client/state.csv) · [同期源端状态](../artifacts/mapped-pointer-20261127/tab-visual-client-past-bf5e264299c6/source/state.csv) · [Host 原始错误](../artifacts/held-text-motion-20261128/tab-strip-wgc-01/bf5-host.log)

另一轮原生同窗换序，针对同一根窗口分别开启和关闭 WGC 的光标捕获。两路各取得 33 和 34 帧。按住时，桌面上的浮动标签在两路窗口画面中都缺失。这个开关不能补回它。单窗口映射仍有旁边标签的让位和松手后的次序，原因排查可以直接比对同一时刻的三张图。[桌面及两路窗口画面对照](../artifacts/held-text-motion-20261128/tab-strip-wgc-01/cursor-05/compare.png)

同一组辅助窗口消失时，Host 会重新检查原窗口是否仍持有这一笔左键拖动。后续移动和松手照常核对目的地。若 Windows 仍在清理旧输入，映射继续显示实际画面，待清理结束才允许接管下一笔输入。另一个窗口接收投放、拖出标签创建新窗和应用间传递数据各有自己的结果，不能用一次同窗换序推断。

UI2／VIEW2 使用同一发行版 `476fbc4` 做了三次换序：源窗口弹出标签提示后快拖到第二个标签宽度的 72%、快拖至它右缘外 3 像素、慢拖到 72%。三次都把第一个标签移到了第二个标签右侧，原 Terminal 窗口和两端外框保持原位，松手后源端左键和捕获清零。第一轮随即点击另一标签，选中项也正确更新。这三个落点的结果仅适用于此次测试窗口。[两端动作回读](../artifacts/held-text-motion-20261128/switch-476fbc4/two-machine.json)

另用 Windows 桌面窗口管理器（DWM）把同一 Terminal 窗口的实时缩略图显示到第二块测试屏。按住时在两个落点各取一帧：源桌面均有浮动标签，缩略图只显示相邻标签让位。松手后两边都更新为同一次序。使用完整桌面映射重复这条路径，客户端能呈现两个落点的原生拖影。单窗口映射继续呈现实际收到的窗口像素。Windows 允许源应用和投放目标自定义拖影，目前尚未找到能从单窗取得这层原生画面的通用方法。[窗口缩略图和源桌面对照](../artifacts/mapped-pointer-20261127/tab-visual-source-inner-78d115dfb76e/thumb-compare.png) · [完整桌面映射对照](../artifacts/held-text-motion-20261128/tab-strip-display-01/0eeff6fabeca/paired.png) · [Windows 拖放反馈接口](https://learn.microsoft.com/en-us/windows/apps/develop/data/drag-and-drop)

**工作站切换及复验。** 稍后的一笔真实拖放在零映射时仍持有左键。Esc 未确认结束拖放。改用无控制台观察程序后，连续 17 次看到同一 Terminal 在前台且位于原落点。经操作者授权在该点松手一次，随后 16 次读回均为左键抬起、捕获清零。松手前后同一 Terminal 进程都列出七个单标签窗口，其中六个窗口和标签身份均相同，余下一个窗口及其标签身份均已更换。现有数据只能确认总数和身份变化，无法确认最后一个标签的内容。[松手前的状态](../artifacts/held-text-motion-20261128/switch-476fbc4/readback/no-console-eecd396fbef142919f2e240b.txt) · [一次原地松手](../artifacts/held-text-motion-20261128/switch-476fbc4/readback/once-up-ac43ef617e3f46bc904a7e44.txt) · [升级后按窗口核对标签](../artifacts/held-text-motion-20261128/switch-476fbc4/readback/tab-survey-caae04dbb7b84115923c2738.txt)

同一提交通过 15 项本地工作流检查后，A9457 在原配对空闲时正常归还旧会话，停止、清理并启动通过上述双机验证的新版。实读运行程序与发行包一致，六个原进程的 PID 和创建时间均保留。工作站两次打开同一原有文本窗口，均呈现 1768×1362 首帧与原控件，两次分离后窗口都留在目录。紧接分离重新打开时有一次提示上次操作仍在清理，在同一行重试后出图。最终目录在线、附件为零、输入可用。GitHub 工作流按约定保持停用，Opus 源码审查因余额不足未取得意见。[本地检查](../artifacts/held-text-motion-20261128/switch-476fbc4/local-checks.json) · [新服务及原进程](../artifacts/held-text-motion-20261128/switch-476fbc4/readback/active.json) · [工作站两次开窗](../artifacts/mapped-pointer-20261127/workstation-476fbc4/workstation-smoke.json) · [最终输入状态](../artifacts/mapped-pointer-20261127/workstation-476fbc4/final-lease.json) · [审查请求](../artifacts/terminal-hit-20261127/review-held-476fbc4/review-receipt.json)

**标签换位后的键盘回归。** 在两个测试标签中分别运行记录按键的程序。先让 B 收到 `k`，再将 A 拖到 B 右侧。松手后的第一个请求直接发送物理键 L，中间没有再次点击、激活或重置键盘。核对 A 收到小写 `l`、B 没有收到，再发送 M、点击正文、输入 N、数字、退格和回车。最后切回 B 打一个字母，确认下一次输入也进入正确标签。各标签应记录实际键名、字符码和修饰键，Host 的输入确认只能证明该请求被接受。

在独立 ID4 的正式 Host `476fbc4` 上，三轮完成同窗换位。松手后的焦点属于原 Terminal，左键已抬起、捕获为空。快拖后，A 实收 `l`、`m`、`n`、`1`、退格和回车，B 先收到 `k`，切回后收到 `b`。此检查通过来宾本地配对发送物理键。客户端本地输入法另有中英文布局对照。[运行步骤及断言](../artifacts/terminal-post-drop-20261128/README.md) · [停留后松手](../artifacts/terminal-post-drop-20261128/run-5ccd126a40e8/verified.json) · [快拖后切换标签](../artifacts/terminal-post-drop-20261128/run-b130c44f75f8/verified.json) · [真实客户端连续输入五阶段](windows-mapped-window-drag.md#换序后的键盘输入)

另一次快拖后，原窗只剩 B，前台换了窗口。B 收到了紧邻松手的 L，稍后向原映射发送 M 时，Host 报告该映射已经失去输入权。对照实验绕过 AnyRemote，直接在同一台机器把 A 拖到 B 宽度的 72%。一次原窗换序成功，第一个 L 仍由 B 收到，随后的 M 进入 A；另一次极短的原生手势中，A 移到了新的前台窗口，B 留在原窗。两次都已释放左键和捕获。诊断时应核实松手后的实际窗口、选中标签和每个键的接收者。[旧映射失去输入权](../artifacts/terminal-post-drop-20261128/run-e77f5d30bd03/results/events.jsonl) · [原生同窗换位](../artifacts/terminal-post-drop-20261128/run-dfff1ad2b55c/native-result.json) · [原生拆窗](../artifacts/terminal-post-drop-20261128/run-99eeb4443d39/native-result.json)

#### 拖出原窗再返回

两机使用 `ad6249d` Host 时，UI2 从 Terminal 的 B 标签按下，横拖到映射左侧 70 像素，再回到原窗 x=48 松手。Host 在第 54 笔移动确认越界，将远端指针留在上次送到 Windows 的位置。回窗后的移动正常到达；原根 HWND 1966224 上的顺序从 A/B 变为 B/A，前台仍属原根，源端左键已抬且无鼠标捕获。这个路径要求原按下绑定的同窗系统拖放仍有效。原生窗口移动、缩放继续使用各自的捕获路径。[客户端物理轨迹](../artifacts/mapped-drag-exit-20261129/de-term-cf5-return/local-outcome.json) · [Host 越界记录](../artifacts/drag-outside-20261129/paired-return-host.log) · [源端标签顺序和鼠标状态](../artifacts/drag-outside-20261129/paired-return.json)

若用户直接在映射外松手，最后一个窗内像素可能仍会接收 Copy。Host 保留原权限，`supports_source_landing` 继续关闭。ID4 在自建 XAML 的有效投放区得到以下结果：

| 操作 | 源应用与 Windows 的实际结果 |
| --- | --- |
| 向当前系统拖放的捕获 HWND 发 `WM_CANCELMODE` | 调用成功返回，左键和捕获仍在。随后实验在原有效位置松手，应用收到一次 Drop/Copy。 |
| 让 Host 自有的后台控件请求鼠标捕获 | 控件读到自己的 HWND，源线程和前台线程仍报告原系统捕获。释放自有捕获后，原有效位置仍可完成 Copy。 |
| 在有效位置按住 Esc，跨过物理松手再抬 Esc | XAML 返回 None，实际没有 Drop。Terminal 的鼠标捕获也在松手前消失，但 B 已拆成另一个前台根窗；核实新窗属于本次测试后，实验单独归还了仍按着的左键。 |
| 指针不动，在两个同意参加测试的拒收窗口间改变遮挡 | 第一扇失去悬停，第二扇收到 Enter；移开第二扇后第一扇再获 Enter。两窗始终拒收且均未读取拖动内容。 |

以上对照分别记录投放结果、原生捕获与物理按键。源应用可提供与本次操作绑定的取消及完成回执；对任意已打开应用，公开的 `CoreDragDropManager` 没有按捕获 HWND 取消第三方当前操作的接口。系统键盘事件按键盘焦点路由，鼠标捕获读数不能将 Esc 绑定到这一次操作。[原生试验记录](../artifacts/drag-outside-20261129/native/) · [CoreDragDropManager](https://learn.microsoft.com/en-us/uwp/api/windows.applicationmodel.datatransfer.dragdrop.core.coredragdropmanager) · [键盘焦点与输入](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-keyboard-input)

普通桌面目录为每个独立根窗分配自己的 `app_id`。从 Host `7614350` 起，`WindowInfo.process_start_time` 可携带已保留进程句柄的创建 FILETIME；客户端在同一次连接中与 PID 一起使用，识别同一进程后来创建的其他根窗。该字段可缺省。每扇新窗仍须出现在授权目录并通过独立的 Attach。

ID4 开启普通整桌面发现后，原 Terminal 根 1966224 留下 A，新根 3867678 带走 B。两根的 PID 和创建时间相同，目录 `app_id` 分别为 3 和 7。UI2 的 `e4b05b7` 客户端自动映射新根并呈现 B 的首帧。另一款测试编辑器在没有任何映射时新建第 3 窗，客户端保持 Terminal 映射；映射编辑器第 1 窗并在编辑区按 Ctrl+N 后，第 4 窗自动呈现，已有的第 2、3 窗保持收起。[源端拆出的两个根](../artifacts/drag-outside-20261129/paired-tearout.json) · [编辑器各窗的进程寿命](../artifacts/drag-outside-20261129/paired-editor-roots.json) · [客户端拆窗验收](../artifacts/mapped-drag-exit-20261129/follow-term-after.json) · [编辑器新窗验收](../artifacts/mapped-drag-exit-20261129/follow-editor-warm-ctrl-n.json)

只映射 B 并拖走它的最后一个标签时，Terminal 会销毁 B 的原窗口，然后在同一进程另开一窗。旧客户端 `e4b05b7` 在这段间隔漏接了新窗。专机用同源诊断 Host 重现时，目录修订 93 只移除了窗 16，Host 依次发送附件 1 的 `SourceClosed`、`WindowClosed(16)` 和 `AppClosed(6)`。客户端随后发出的第 71 号目录查询已成功返回，当时新 B 仍未出现。修订 116 才新增窗 231，进程寿命与旧窗一致。因此，单扇映射自然退役和一次目录快照均不足以证明源进程结束。[按入队顺序记录的事件](../artifacts/drag-outside-20261129/follow-trace-01/replacement.jsonl) · [新窗口及原生鼠标状态](../artifacts/drag-outside-20261129/follow-trace-01/native.json)

在两台专机换回原样发行包（Host `7614350`、客户端 `a16e9ec`）后，同样的操作使原 B 窗口 1836082 消失，新 B 窗口 2032634 成为前台。两者的 PID 和创建时间一致。客户端自动映射目录窗 289，呈现 1113 × 627 画面，A 和已有编辑器窗口仍收起。松手后源端左键已抬，两个 Terminal 窗口均无鼠标捕获。[源端窗口与标签](../artifacts/drag-outside-20261129/paired-final-replacement.json) · [客户端目录与映射](../artifacts/mapped-drag-exit-20261129/de-final-single-state.json) · [新 B 的实际画面](../artifacts/mapped-drag-exit-20261129/de-final-single-picture/before.png)

同一对发行包也验证了主动停止跟随。映射编辑器第 1 窗后，Ctrl+N 新建的第 6 窗出现；启动器在前台时，源端新建的第 7 窗在后台映射。用户关闭所有编辑器映射后再新建第 8 窗，客户端列出了它并保持收起。[编辑器源窗](../artifacts/drag-outside-20261129/paired-final-editors.json) · [后台映射](../artifacts/mapped-drag-exit-20261129/de-final-background-state.json) · [关闭后的目录](../artifacts/mapped-drag-exit-20261129/de-final-after-close-state.json)

这对发行包在窗外直接松手的用例仍失败。UI2 在宽 1113 像素的窗口内按下 B，在 x=1190 松手，本地左键与捕获都已释放。Host 将第 262 笔移动停在最后一个源内点 (1903,219)，ID4 此时仍按着左键，DataExchangeHost 仍有捕获。专机核实前台及该点都属于同一测试窗口后，原位归还了一次左键；Terminal 随后拆出了新 B。该操作属于实验收尾。单窗模式下完成标签换序，请先将鼠标移回源标签栏，再松手。[本地松手坐标](../artifacts/mapped-drag-exit-20261129/de-final-terminal-outside-drag/local-outcome.json) · [Host 越界记录](../artifacts/drag-outside-20261129/paired-final-host.log) · [源端未释放的捕获](../artifacts/drag-outside-20261129/paired-outside-up.json) · [单次收尾](../artifacts/drag-outside-20261129/paired-outside-recovery.log)

A9457 空闲后归还旧会话，旧 Host 正常退出。Host `7614350` 使用原配对、原启动项和原硬件编码模式接管原端口。工作站 `a16e9ec` 在后台自动建立新服务的第一个连接，原 Terminal 进程和 Session 0 转发均保留。Host 的 15 项本地等价检查全部通过，Windows 共 1186 项通过，26 项沿用原有忽略；GitHub 工作流保持停用。两项源码改动均尝试了独立审查，服务因余额不足返回 HTTP 403，未产生评审意见。[本地检查](../artifacts/drag-outside-20261129/local-7614350.json) · [原配对接管](../artifacts/drag-outside-20261129/switch-7614350/start.json) · [远端重连](../artifacts/drag-outside-20261129/switch-7614350/reconnected.json) · [工作站后台启动](../artifacts/mapped-drag-exit-20261129/workstation-updated.json)

#### 窗外松手能否交给一个空桌面

Windows 同一次交互登录只有一个输入桌面。切换到新建的空 Win32 桌面会改变整次登录的输入目标。ID4 在原应用继续运行、鼠标仍按住的情况下，分别记录了切换前、空桌面激活后和返回 Default 后的源程序状态。下表中的 Copy 与 None 均来自测试应用自己的投放回调。[Windows 桌面对象](https://learn.microsoft.com/en-us/windows/win32/winstation/desktops)

| 普通用户会话中的试验 | 实际结果 |
| --- | --- |
| XAML 在可以接收 Copy 的位置暂停，切到空桌面再返回，全程零次鼠标松手 | 第一次对照中，切换后原捕获消失，应用返回 None，随后回到 Default 的编辑框可点击并实际收到数字 6。在另一次开始时仍持有原系统捕获的对照中，自有测试窗刚归还前台，切换后旧 XAML 接收区收到了 Drop，源返回 Copy。此时实验尚未切回，也没有发送 UP。清空前台桌面无法保证旧投放被取消。[None 的时序](../artifacts/drag-release-desktop-20261129/xaml-switch-only02.jsonl) · [编辑框的直接回读](../artifacts/drag-release-desktop-20261129/xaml-after-switch-only.log) · [实际发生 Copy 的时序](../artifacts/drag-release-desktop-20261129/coop-cleanup08.jsonl) |
| Terminal 已把 B 拖到 A 上并进入原生拖放，执行相同的桌面切换 | 返回 Default 后左键和捕获归零，原标签里的子进程收到测试键。只观察到原根 132226，未产生独立的 B 窗口。另行拖向正文时没有确认系统接管，该轮不足以判断正文停点的拆窗行为。[Terminal 分阶段读数](../artifacts/drag-release-desktop-20261129/term-switch-only01.jsonl) |
| 保持 Default 桌面，让另一扇自有窗口取得前台并捕获鼠标，随后在原 XAML 的测试接收区归还左键 | 普通前台申请被拒。增加源程序对唯一 QA 进程的显式前台授权后，前台和前台队列捕获都变成自有窗 394398，原线程仍报告系统拖放窗 5374808。实际 UP 后，原接收区收到 Drop，源返回 Copy，自有窗记录到的 `WM_LBUTTONUP` 数为零。随后原应用可再次点击并输入。[前台申请被拒](../artifacts/drag-release-desktop-20261129/xaml-foreground06.jsonl) · [取得前台后的实际投放](../artifacts/drag-release-desktop-20261129/coop-examine09.jsonl) |

在已核查的公共接口中，OLE 将继续、投放或取消交给源程序的 `IDropSource::QueryContinueDrag`。WinRT 的 `CoreDragDropManager` 提供目标请求等接口，未提供让外部 Host 凭捕获 HWND 结束这一笔操作的入口。将新应用从启动时放入专用桌面是另一个可验证的部署模式；现有窗口不支持用 `SetThreadDesktop` 迁移。专用桌面上仍需验证系统拖放服务、实际投放对象及源应用的拆窗结果。这次未更改工作站或发布新的输入能力。ID4 已恢复 Default，左键和捕获归零。[OLE 拖放循环](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop) · [WinRT 管理器](https://learn.microsoft.com/en-us/uwp/api/windows.applicationmodel.datatransfer.dragdrop.core.coredragdropmanager) · [线程与桌面](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddesktop) · [专机归还记录](../artifacts/drag-release-desktop-20261129/clean.json)

#### 标签在远端窗口外松手的对照

ID4 在普通登录桌面上运行双标签 Terminal。测试窗固定在 Terminal 左侧，用普通 OLE 目标立即答复拒收，全程未读取拖放内容。系统接管 B 的拖动后，指针从原外框左缘 x=226 越到 x=151，在该目标上发出一次原生左键抬起。目标在松手前记录到 `Enter None`，整笔记录为 `Enter None / Over None / Leave`。松手后的第一次采样仍看得到原捕获，约 370 ms 后捕获归零。原根只剩 A，同一进程新建的根只含 B；在新 B 正文点击并输入一次数字 6，只有 B 的子进程收到了它。[源窗口、物理坐标与按键回读](../artifacts/terminal-refusal-baseline-20261129/trial.jsonl) · [固定接收窗日志](../artifacts/terminal-refusal-baseline-20261129/stationary.log)

这个回归用例需要分别核对落点所在的远端窗口、源应用拆出的标签、鼠标释放和新窗口收键。单窗口映射之外的本地空白没有对应的远端窗口。OLE 的进入回调返回当前目标愿意接受的效果，WinRT 的 deferral 支持异步完成本次处理。两种接口均未承诺把屏幕落点保留给该目标直到松手。单窗口模式继续保留原有的投放范围。[OLE 拖放循环](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop) · [WinRT 拖放 deferral](https://learn.microsoft.com/en-us/uwp/api/windows.ui.xaml.drageventargs.getdeferral?view=winrt-28000)

在 UI2 打开 ID4 的完整远程桌面后，松手点可以对应到所选显示器上真实可见的像素。旧 Host `7614350` 收到的拖动停在 Terminal 内 (715,132)，当时源端左键仍按着，Windows 拖放服务仍捕获鼠标。测试人员后来在专机手动归还了那笔输入。首个候选 `0470315` 的一次双机操作到达原外框右侧 3 像素处 (1332,313) 后仍卡住，客户端当时已经在 (1500,331) 松手。两笔都保留为失败记录。[旧版源端读数](../artifacts/terminal-refusal-baseline-20261129/desktop-released.jsonl) · [候选源端读数](../artifacts/terminal-refusal-baseline-20261129/candidate-released.jsonl) · [候选客户端轨迹](../artifacts/drag-release-desktop-20261129/paired-display-newhost-drag01/result.json)

完整桌面的 Host 会沿用这一次已按下的左键，在源程序把拖放交给 Windows 后，按用户实际看到的显示器逐点核对位置。松手必须对应最后送达的指针位置。显式归还输入不会替用户投放。双机实测中，`6033b1a` 在重新登录后的首次拖动和末次移动距松手仅 2 毫秒的快速拖动中，都把 B 拆到了远端桌面，新 B 收到数字 6，A 没有收到。另一款 XAML 应用在自己的接收区收到一次 Copy，在远端壁纸上松手得到 None。[冷登录后的收键](../artifacts/terminal-refusal-baseline-20261129/read-cold-key.jsonl) · [快速松手后的收键](../artifacts/terminal-refusal-baseline-20261129/read-quick-key.jsonl) · [XAML 的两次结果](../artifacts/terminal-refusal-baseline-20261129/rel-xaml-none.log)

预览面板收起、同一像素露出正文时，旧 Host 还要求该处属于原预览窗，明确拒绝了松手请求 244。`b40879b` 对移动和松手分别核实当前落点。双机回归同时覆盖原地松手、继续移动再松手、壁纸上的无目标松手，以及 Terminal 拆窗后继续收键。此前 `0470315` 缺少首条拒绝原因，无法判定为同一个故障。[拒绝日志](../artifacts/terminal-refusal-baseline-20261129/rel-preview-rejected.log) · [双机逐项验收](windows-mapped-window-drag.md#完整桌面里的窗外松手) · [冻结源码与发行包检查](../artifacts/drag-outside-20261129/local-b40879b.json)

A9457 在工作站零映射、旧 Host 确认输入已归还后切到同一发行包。新 Host 使用原配对和端点，保留了原 Terminal 进程、两个授权预设和硬件编码配置。新客户端在后台建立了新 Host 的第一条连接。实际拖放、拆窗和收键在专用双机上验收。[远端启动](../artifacts/drag-outside-20261129/switch-b40879b/start.json) · [重连与原进程寿命](../artifacts/drag-outside-20261129/switch-b40879b/active-01.json)

#### 窗口状态

Host 在 `Welcome.window_mode_control` 中声明是否支持窗口状态控制。客户端从目录中独立窗口的 `WindowInfo.mode` 读取普通、最大化或最小化状态。已显示的活动映射在普通窗口和最大化之间切换时，客户端先用本地还原位置或显示器工作区计算目标客户区，向 Host 请求对应视口。首幅满足本次视口应答的画面呈现后，客户端才调整本地外框，并核对实际客户区与 DPI。反映远端状态不会向源端再次发送最大化或还原。

客户端 `f80125d` 与 Host `3f14530` 在两台使用 RTX 5090 的测试机上跑了同一扇双标签 Terminal。4K、200% 缩放，普通客户区为 2214×1249。旧版在还原后把最大化旧帧缩成 2214×1190，顶部余 29 像素。新版的还原客户区和视频区域尺寸一致，四次屏幕取样均显示正确的标题栏和正文首行字高。连续双击能来回切换。双击后等待 30 毫秒便关闭本地映射，关闭时外框仍处于最大化。原窗口继续列在目录中，重新映射可收到其画面。[双机回执](../artifacts/restore-from-max-20261128/acceptance.json) · [旧版还原后取样](../artifacts/restore-from-max-20261128/mrt-oldoddpixel-p50.png) · [新版还原后取样](../artifacts/restore-from-max-20261128/mrt-newoddpixel-p0.png)

2026-11-28 在 RTX 5090 的 ID4 和 UI2 上复验了 Windows Terminal 双击标题栏还原。Host 为 `3f14530`。在 96 DPI 普通桌面，源窗口从最大化的 1920×1032 恢复为 1113×627。换成正式 IDD 的 3840×2160 桌面后，同一个源窗口在 192 DPI 下从 3840×2064 恢复为 2226×1254。两轮的原生 `IsZoomed` 和 `GetWindowPlacement.showCmd` 都从最大化转为普通。用户工作站配对的 A9457 另做了事后只读采样，当时的源窗口也是普通状态，客户区 2214×1250，192 DPI。[普通和 4K 源端状态变化](../artifacts/a9457-window-restore-20261128/id4/managed-baseline.json) · [A9457 现场读数](../artifacts/a9457-window-restore-20261128/mode-01.json)

4K 诊断轮把源窗口恢复为 2220×1252。客户端收到普通窗口状态后提交这一尺寸，Host 的 `WindowViewport` 回报实测 2220×1252 和首个匹配映射 12，客户端随后呈现了映射 12。窗口外框和视频曾短暂不同步。双击后第 62 毫秒，本地客户区已高 1252 像素，仍按最大化宽高比显示的旧画面仅高 1193 像素；第 316 毫秒，新画面填满客户区。排查类似报告时，对齐同一附件的源端状态、新客户区、`min_mapping_id` 和首次实际呈现，分别记录外框与视频内容更新的时点。[源窗口尺寸和模式](../artifacts/a9457-window-restore-20261128/id4/managed-trace-01.json) · [请求、应答与呈现](../artifacts/restore-from-max-20261128/trace-round1.txt) · [双击后视频区域的逐次测量](../artifacts/restore-from-max-20261128/mrt-tr-dbl01.json)

用户操作当前选中的映射时，客户端可发送 `SetWindowMode { attachment, generation, action }`，同一个映射的 `generation` 从正整数开始，逐次递增。`Restore` 遵循 Windows 记住的还原状态，例如最大化后再最小化的窗口可以回到最大化。`ShowNormal` 明确要求回到普通窗口。Host 在原生操作返回并复核源窗口状态后发送 `WindowModeResult`，携带原请求、映射、代次和实测状态。最小化可以在没有新画面时完成。窗口重新可见后，客户端按下文的尺寸流程等待新画面，再接收用户输入。

UI2 的 Carbon `516daca` 与 VIEW2 的 Host `4729393` 已对同一窗口实测双向状态变化。点击本地标题栏最大化、最小化，再执行 Windows 的系统还原命令，两端均回到最大化。再点击还原，两端各自回到原先的普通窗口位置。源端主动最大化时，本机的其他前台应用保留焦点，再次选择该映射才显示最大化。两段后台观察分别持续 13.7 秒和 32.1 秒，本机映射获得前台的 WinEvent 计数均为零。两次恢复后点击画面首行，源窗口分别收到一对按下和松开。记录见 `artifacts/desktop-mode-20261122/show-mode-c774-uia2.json`。

`WindowInfo.frame` 是 v4 的可选字段。无法判断外框或使用旧 Host 时字段可以缺省，客户端应将其视为未知。对可辨识的独立窗口，`system_caption` 表示源窗口使用系统标题栏，`can_minimize`、`can_maximize` 和 `can_resize` 分别报告原生样式是否提供相应能力。自绘标题栏可能保留 `WS_CAPTION` 样式，Host 会同时测量实际客户区。已打开的映射也需处理 `WindowChanged`，例如源 APP 可以在尺寸不变时去掉最大化按钮。Windows 支持用 `SWP_FRAMECHANGED` 应用这样的样式修改。[Windows 外框变更](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)

在 VIEW2 与 UI2 的双机验收中，同一映射经历标准标题栏、自绘可调窗口、自绘固定窗口再回到标准标题栏。每一步的源客户区、本地客户区和视频区域实测一致。四次点击画面的最上方都在源窗口的第 0 行各产生一次按下和抬起，后台窗口保留原前台。客户端为 `53894c3`，记录在本机 `artifacts/desktop-mode-20261122/dynamic-frame-53894c3-pass.json`。

源 APP 可以在一次普通客户区按下后自行调用 Windows 的系统移动命令。Windows 私有桌面对照表明，拖动整窗和拖出标签页都可以由同一 HWND 进入相同的移动循环，直到松键时 APP 才创建标签窗口。因此源 APP 持有完整的按下、移动和松键。客户端仅在源端确认位置变化后移动本地外框。

`WindowChanged.root_translation.caption_drag` 可选，缺省为 `false`。当按下位置的原生子窗口声明这一点属于标题栏，Host 会在发送按下前复核该落点。随后同一根窗必须持有鼠标捕获、在 Windows 系统移动循环内沿本次已发送的鼠标轨迹发生等尺寸平移，且左键仍按下，客户端才可能收到 `true`。客户端可以按本机抓点摆放映射窗口，输入坐标继续按原按下点换算，直到用户真实松键。松键后的末帧沿用原有的位置回执。源窗口已经贴边、整笔操作均没有位移时，这个提示也会缺席。

ID4 的 Terminal 在空白拖动条上返回标题栏命中，在标签的 XAML 控件上返回客户区命中。独立私有桌面的两个测试窗口都将子窗的标题栏按下转给根窗，进入相同的系统移动循环并平移 24×16。收到松键后，其中一个才创建新标签窗口。仅凭移动期间的这些观察无法决定应用会怎样处理投放。[Terminal 逐点读数](../artifacts/terminal-hit-test-20261127/native-01/points-03.json) · [私有桌面按下至松键对照](../artifacts/paired-input-20261128/child-caption-proof-02/result.json)

UI2 和 VIEW2 均运行 `56a647b` 时，从 Terminal 空白标题栏向左拖 270 像素，源窗到了工作区左边缘，本地映射也只走了 78 像素。松键后点击另一个标签成功。双端诊断记录了同一笔按下，Host 在左键仍按下时发出 12 次 `caption_drag=true`，客户端收到并匹配到了这笔拖动。当前 Host 协商的是 `PointerRoute::Source` 使用的输入路径，这一版客户端在该路径上忽略了开始本地跟随的返回值。[正式包两端位移](../artifacts/mapped-interaction-20261128/caption-edge-56a647b.json) · [Host 原生命中与通知](../artifacts/mapped-interaction-20261128/caption-trace-host.log) · [客户端收到的通知](../artifacts/mapped-interaction-20261128/caption-trace-client.log)

另一次在工作区内部测量了 165 个连续鼠标位置。使用 `be27c5c` 的两端一起向右拖动并折回，鼠标仍按下且继续向右 120、向下 48 像素，两端窗口却都停在起点。Host 在请求 179 上报告 `pointer geometry is stale`，后面两条排队的移动随即失去原拖动的授权。此用例同时核对松键后的源窗口终点、本地终点和按键释放状态。[三段路径与两端终点](../artifacts/mapped-interaction-20261128/terminal-pace-be27c5c.json) · [第一次拒绝](../artifacts/mapped-interaction-20261128/pace-be27-source.err)

固定源窗起点后，诊断版在同一路径上记录到第一次拒绝。画面保留了按下时的窗口位置，输入修订为 815。远端实际接管移窗后，首个成功移动的修订为 829。窗口折回时，实测内外框、布局、窗口身份及前台均与画面一致，位置修订已从 2 前进到 75。控制器原先要求画面晚于首个成功移动，把按下时的画面也拒绝了。控制器现在记住实际送出按下时的位置和布局修订；再次到达该位置时，从首个成功的原生平移起核对后续事件，并在提交前复查鼠标捕获。若移动曾交给其他接收方，这笔按下的起点就不能再用于折返。[返回起点时的原始读数](../artifacts/mapped-interaction-20261128/fold-client-1.err)

UI2 和 VIEW2 换用 `6634b89` 正式包后，连续三次沿同一条 165 点轨迹拖动，每次两端都走到起点右侧 120、下方 48 像素，松键后均释放捕获。三轮本地窗口的抓点与鼠标之间的横向误差 P95 分别为 2、3、3 像素，纵向均为 1 像素。同轨迹直接拖原生 Terminal 时为横向 2、纵向 1 像素。向左越界 270 像素时，远端走到工作区边缘的 78 像素处，本地走完全程；松键后在同一标题栏再向左拖 90 像素，远端留在边缘，本地又走了 90 像素。随后可以点击另一标签。两次标签换序前后，五段英文输入均由选中的远端标签收到。[三轮位移和边界验收](../artifacts/drag-surface-20261128/paired-6634b89.json) · [原生轨迹对照](../artifacts/mapped-interaction-20261128/terminal-identical-native.json) · [标签和输入回执](../artifacts/mapped-interaction-20261128/caption-terminal-6634b89.json)

工作站的原配对也已切至 `6634b89`。切换前，最后一个连接的断开通知曾显示租约正在归还。只读状态查询随后确认租约已可用、附件数为零；旧 Host 正常退出，原会话完成恢复。新 Host 沿用原端点，七个既有进程的 PID 和创建时间在切换前后一致。工作站从新目录匹配回同一扇 Terminal，Host 核实了前台 HWND 8062380，客户端呈现出 2200×1247 的硬件画面。该工作站验证覆盖原配对、窗口身份、激活和显示；连续拖动、标签换序和输入的测量来自上面的双机测试。[同提交本地 Rust 检查](../artifacts/drag-surface-20261128/local-validation-6634b89.json) · [旧会话归还](../artifacts/drag-surface-20261128/switch-6634b89/readback/Return.json) · [新 Host 对应的源窗](../artifacts/drag-surface-20261128/switch-6634b89/readback/connection-windows-01.json) · [工作站实际呈现](../artifacts/mapped-interaction-20261128/workstation-6634b89/presented.txt)

v4 按每次按下的位置协商此行为。Host 同时检查屏幕落点和根窗口客户区内可见、已启用的直接子窗。控件覆盖的像素交给源 APP 接收原始输入。在已激活的独立根窗客户区，或命中该根 GUI 线程的子控件时，Host 可在 `WindowHitTest` 中提供 `supports_root_drag`。客户端用请求 ID 绑定原始左键和后续移动。Host 在拖动期间核实 Windows 正在该根 HWND 上运行系统移动循环、源窗口布局一致、输入租约有效，再给对应画面的 `Mapping.root_drag` 填入该 ID。客户端在匹配画面呈现后按两端原始位置和当前比例同步外框。弹层、失焦或 DPI 改变都会结束跟随。缺少观察字段时沿用普通客户区输入。原生对照记录在本机 `artifacts/desktop-window-drag-20261123/out.txt`。

Windows 可以先接受移动，再更新窗口位置。Host 照常送出松键。若松键前系统移动循环仍属于原窗口，而鼠标捕获属于原窗口或暂时为空，Host 可在一秒内继续确认最后一次已送达的移动。它会核对原窗口的身份、前台状态、布局和实际位移，并在原生外框和新画面都到达这次移动的终点时标记该帧。如果 Windows 限制了拖动距离，松键前已经实测的位置仍可随匹配画面送达。新一次点击或输入清理会结束这次确认。

支持源端缩放的客户端可以在已绑定的左键按下请求上附加 `observe_root_resize: true`。Windows 给同一根窗运行系统缩放循环后，Host 按实际的外框、客户区、DPI 和未移动的对边确认尺寸变化，给对应的 `Mapping.root_resize` 填入命中请求 ID。这个字段与平移标记互斥。拖回原尺寸也能得到确认。向外拖动时，只有原生循环和鼠标捕获都归同一根窗，带标记的移动才能越出旧客户区。松键立即释放；松键前已量得的最后一个尺寸还可随几何完全匹配的新帧送达。未选择缩放的客户端继续按原平移协议工作。

在 ID4 的 Windows Terminal 1.24.11911.0 上，两个标签、加号及正文的屏幕落点查询均返回根 HWND；该根在这些点都报告标题栏。实际点击标签 A 改变选中项，横拖将 A、B 调换且根窗口原位不动，拖出单标签则创建新的顶层 HWND。空白拖动条的真实手势使原窗平移了 100×80 像素。客户区首行确实可以调整高度；向下三像素，同一行在 XAML 内容区不能调高，在拖动条上却可以，窗口上边随原生操作改变 19 像素。Host `89c0665` 在同一来源的编码帧上把两个标签、加号和正文均报为标题栏。原生操作与旧版协议记录分别见本机 `artifacts/terminal-hit-test-20261127/native-01/` 和 `baseline-01/wire.json`。

UI2 的正式客户端 `c461198` 映射 ID4 上 Host `d2142f2` 的同一扇 Terminal。在源窗口处于前台、左键已松开且没有鼠标捕获时，八项拖动对照通过。空白标题栏把两端窗口同时移动了 44×22 像素。距顶边三像素处，标签上方的内容区保持原大小，空白拖动条则能调高或调低。按住上边缘再拖回起点时，源客户区高度经历了 608、627、646、665 像素，两端最终均恢复各自按下时的外框。回执见 `artifacts/terminal-hit-test-20261127/client/clean04-real-ui2-physical.json`。

同一 Host 的标签点击已能改变远端选中项。另一次横拖标签时，本地映射保持原位，但远端标签没有换位。断开后，Windows 的 DataExchangeHost 仍持有拖放捕获，左键仍为按下状态，Host 退出码为 1。实验操作者在原测试标签上原位松开左键才恢复。该次断开的证据见 `artifacts/terminal-hit-test-20261127/candidate02-cleanup-evidence-index.json`。

在同一台 ID4 上直接拖动测试标签 B 时，源窗口报告 B 被抓取，系统拖放窗口接手捕获。松键后源窗口报告拖放完成，标签顺序从 B、A 变为 A、B；原窗口位置不变，左键已松开，捕获已解除。这次操作只经过 Windows 本机输入。事件记录见 `artifacts/terminal-hit-20261127/native-drag-signals-02/events.jsonl`。

对已绑定的左键拖动，Host 最多保留 64 条尚未写入的移动，每条有一秒期限。命中应答中的 `supports_ordered_release` 表示该次按下支持按序松手。客户端先交付最后一笔位移，再交付真实松手；Host 在移动完成后核对最终落点。根窗拖动或缩放沿用系统捕获。应用内拖内容时，已确认原应用开始拖放、Windows 接手该次捕获且指针与目的地均在原窗内，就可以继续移动；如果应用没有报告投放目标，只有最后一条移动确已交给本次系统接收方、指针仍停在该像素、命中仍归原窗口线程时，才会提交用户的真实松手。应用自行决定换序、拆出新窗口或取消。来源、捕获、落点或时限发生变化时，Host 会报告实际的拒绝和清理状态。原生输入一旦尝试写入便不重发。

11 月 28 日 A9457 的单标签现场，连接 10 的一组移动恢复后继续，随后从请求 298 开始的四条移动超时。工作站已松手，来宾仍由 Windows 拖放服务捕获鼠标。旧日志没有记录该次等待缺少哪条原生事件。经用户确认，在原 Terminal 重新成为前台且仍处于原光标位置时，只投递了一次松手；接下来两次读取均已松键且捕获为空。随后另一扇 Terminal 根窗成为前台，原根仍在。修订后的私有桌面回归分别验证了实际 Windows 钩子事件的先后次序，以及四条待发移动之后的松手只提交一次。在 UI2→ID4 上，首个候选 `0343bc6` 已把单标签拖动的 170 像素和松手请求 52 送到 Host，仍因等待投放目标而超时。原窗内同一物理像素的一次原生松手解除了按键和捕获，S 标签随即成为另一扇根窗。后续实测单独记录。[现场松手回执](../artifacts/a9457-cold-resume-20261128/drag-authorized-original-release-01.json)

同一 UI2 客户端换用 ID4 的 `3f14530` Host，再把 S 横拖 170 像素。源端记录了拖放开始、进入目标、离开目标、解除系统捕获及拖放完成。松手后，原 HWND 263142 消失，新 HWND 394270 保留唯一的 S 标签并获得前台。两端都已松开左键，原窗口映射关闭，客户端没有向新窗口续发按键。窗口内没有可接收内容的目标时，Windows 仍需要收到这一次物理松手才能决定结果。Host 只在该次拖放已把最后一步移动送到原窗内同一屏幕像素、原窗口和系统捕获仍匹配时走这条路径。[双机源端快照](../artifacts/a9457-cold-resume-20261128/id4-0343bc6/source-bounded-01.json) · [原生事件次序](../artifacts/a9457-cold-resume-20261128/id4-0343bc6/test2-source-events-mid.csv) · [Windows 拖放事件约定](https://learn.microsoft.com/en-us/windows/win32/winauto/ui-automation-support-for-drag-and-drop#source-only-style)

仍在这一对专机上，拖动已选中的 A 越过 B，标签列表从 A、B 变成 B、A，源窗口四边保持原位。客户端在松手后 0.020 毫秒开始输入，A 的读键进程完整读到 `q a 4 9 退格 2 回车`，结果为 `qa42`。左右两个方向直接拖未选中的标签也能换位，三次松手后原窗口的左键和捕获均已释放。此项验证使用两端的美式键盘布局。在源端原有的中文输入模式下，直接在 Terminal 本机键入同一串物理键，读键结果也会受输入法转换影响。[换位后的标签与输入](../artifacts/drag-release-0343bc6/ab-us-reordered.json) · [向左拖未选中标签](../artifacts/drag-release-0343bc6/ab-inactive-left.json) · [向右拖未选中标签](../artifacts/drag-release-0343bc6/ab-inactive-right.json)

单击另一页后立即打字曾有独立的漏键问题。请求 38 的字母按下已获确认，随后无按钮的悬停请求 39 引用了换页前的画面。Host 在投递鼠标移动前拒绝了它，键盘仍同步，并接受了请求 42 的抬键。客户端对悬停的拒绝发出 Release，把尚未完成的打字清掉了。客户端 `83d882e` 会比对 Host 已确认的持键。用它与 Host `3f14530` 的两个发行包重新配对测试，第一次拖动将 A、B 换成 B、A，反向拖动恢复原次序，两次窗口都保持原位。点击另一个标签后立即打字、反向拖动后立即打字、再点击换页后立即打字，三个独立的读键回执均得到 `qa42`。此前一版客户端另有两次只选中标签而没有换位，源端均未报告拖放开始；当时未逐笔记录远端位移，无法还原这两次没有起拖的原因。[旧客户端的逐请求回执](../artifacts/drag-release-0343bc6/v2-click-a.log) · [双发行包验收](../artifacts/drag-release-0343bc6/paired-release.json) · [冻结源码本地检查](../artifacts/a9457-cold-resume-20261128/local-validation-83d882e.json)

工作站正常关闭本地映射后，A9457 在原配对和端口上换用该 Host。旧连接 10 归还了输入，旧进程正常退出。新版后台客户端自动建立连接 1。原 Terminal 的两个 HWND、进程寿命和前台窗口在切换前后一致，Session 0 转发进程保持原寿命。工作站保持零映射，双机手势验收在 ID4 和 UI2 上完成；验收后两台测试机均已正常关机。[A9457 新 Host 回执](../artifacts/a9457-cold-resume-20261128/idle-switch-3f14530/start.json) · [切换前](../artifacts/a9457-cold-resume-20261128/idle-switch-3f14530/source-before.json) · [切换后](../artifacts/a9457-cold-resume-20261128/idle-switch-3f14530/source-after.json)

客户端 `c461198` 连接 Host `bef36d5` 时，两次快速拖动标题栏都让源窗口最终移动了 44×22 像素。本地映射一次仍在原位，另一次只移动了 7×3 像素。两次松键后紧接着点击标签都成功了。另两次分步拖动中，源窗口在松键前返回了起点，其中一次记录到请求 76 正在等待窗口状态稳定。两端实测位置见 `artifacts/terminal-hit-test-20261127/client/candidate04-gestures-summary.json`。在同一映射里，用 Terminal 命令面板的“向前移动标签页”和“向后移动标签页”能交换标签并恢复顺序。

在 ID4 上单独核验取消操作时，Terminal 已经报告原标签被抓取，Windows 已接手捕获。原窗口收到并处理 `WM_CANCELMODE` 后 800 毫秒，标签仍被抓取，捕获和按键状态都还在。实验在原标签上正常松键后，捕获解除，标签顺序和窗口位置保持原样。原始记录见 `artifacts/terminal-hit-20261127/native-source-cancel-01/events.jsonl`。

另一轮在同一测试窗口按住 Esc 约半秒。左键仍按下时，Terminal 就报告了拖放完成，把标签 A 分离到了一个新窗口。实验操作者在原窗口 B 已重新获得焦点、捕获已解除时原位松开左键，并确认按键已释放。因此，Host 的断线清理不能用 Esc 来保证取消系统拖放。原始记录见 `artifacts/terminal-hit-20261127/native-escape-hold-01/source-validation.json`。

Host 在松键前测得根窗口的最后一次平移或缩放后，可把这次按下的标记附在匹配的末帧上。源窗口的位置、尺寸、布局和输入授权仍须与测量一致。客户端收到并呈现该帧后，即使左键已松开也能补上最后一段移动。

**快拖越过源窗口边缘。** 普通鼠标移动可能止于客户区边缘。`4569a7a` 让 Host 从输入库取得本次成功提交给 Windows 的物理坐标，用它核对同一次按下所移动的根窗口。只有实测外框到达相应位置，Host 才确认这次末段平移。点击后进入系统拖放的操作继续遵循原有的捕获及目标校验。这个坐标不包含拖拽内容或投放结果。[输入库的坐标回执](../crates/anyremote-windows-control/src/input.rs) · [末段位移回归](../apps/windows-host/src/runtime/source_drag/terminal_translation_tests.rs)

UI2 和 VIEW2 在同一居中 Terminal 窗口的标题栏向左 44、向上 22 个物理像素，只发送一次移动便松手。旧 Host 的源窗实际向左 44、向上 21，本地外框停在原位；相同客户端换用 `4569a7a` 后，源窗和本地外框都向左 44、向上 21。向左下的对照中两端同移 44×22。两次都释放了左键和捕获，下次点击均选中另一标签。另有一次旧版在首个移动提交前报告落点越过其他表面，该轮日志不足以确定是哪个表面触发了拒绝。[旧版向外对照](../artifacts/mapped-pointer-20261127/term-repeat-e933cb820418.json) · [修正后的双向对照](../artifacts/mapped-pointer-20261127/centered-4569a7a.json) · [首段被拒的独立记录](../artifacts/mapped-pointer-20261127/term-repeat-ca06333613a3.json)

同一对 VM 运行 `4f5c860` 两端正式包时，分步拖窗、快速松手和已经移动后快速松手三项未通过。最后一项的远端请求 119 在调用系统鼠标输入之前因位置已经改变而被拒绝，源窗口回到了起点，本地映射停在偏移 29×14 像素处。同一版本在原生标题栏移动期间断线的对照通过。客户端保持左键按下 40 秒，确认远端已自行松键、解除捕获并退出移动循环后，本机才松开。这次断线发生在窗口平移期间。拖窗与断线记录分别见 `artifacts/terminal-hit-test-20261127/client/candidate05-ordinary-summary.json` 和 `artifacts/terminal-hit-test-20261127/client-drop/9405ffbeb8404b3485237b5fc9cb8f24/result.json`。

在两端同用 `395e904` 的正式包时，三次标题栏拖动都让源窗口平移了 44×22 像素，并在松手后解除捕获。普通拖动时本地映射也移动了 44×22 像素。快速松手时本地停在原位，移动到一半再快速松手时本地只移动了 29×14 像素。两次快放后都还能单击另一标签。分步矩形、按键与映射记录见 `artifacts/terminal-hit-test-20261127/client-395e904-01/pair06-summary.json`。

在同版两端增加诊断记录后，两次快速松手都收到真实的松键确认。Host 在约 32 和 28 毫秒后分别为映射 25 和 63 标记了正确的最终位置，客户端也呈现了对应视频。此时一次没有按键的鼠标移动仍引用旧画面，Host 拒绝了这次移动。客户端随即释放了整次输入，把尚待更新的本地窗口位置也清除了。把下次单击从松手后约 109 毫秒推迟到 1261 毫秒，两端仍得到同样的结果。[Host 松手与最终位置记录](../artifacts/terminal-hit-test-20261127/candidate-07-trace/live-02/host.stderr.log) · [客户端逐次输入](../artifacts/terminal-hit-test-20261127/client-395e904-trace-02/both-inputs.json)

对系统接管的同窗标签拖放，ID4 单独使用 `3db32b7` 的公共输入库做了对照。两组都用独立线程接收 Windows 事件。A 组送出第一步移动后，Windows 接管了捕获；第二步等了八秒仍未送出，最终由实验操作者在原标签上原位松键。B 组仅增加原窗口子树的六个 UI Automation 拖放事件订阅。应用随即发出了开始拖动和进入目标的原生通知，12 步移动均送达，一次正常松手使两个标签在原窗口内换位，左键和捕获均已释放。这组试验由独立程序安装订阅。对照记录见 `artifacts/terminal-hit-20261127/controller-native-01/observer-ab-01/result-validation-01.json`。

`ab83d7b` 将这项订阅放入公共输入库。ID4 在原 A 组的同一个 Terminal 窗口上重新运行，测试程序只监听 WinEvent。12 次公共接口移动均返回 `Applied`，一次正常松手后，原来的两个标签从 A、B 换为 B、A，标签身份与窗口位置均保留，左键松开且鼠标捕获已解除。第一次运行在测试窗口尚未取得前台时退出，尚未创建输入控制器。选中该测试窗口后才开始本次手势。此记录覆盖正常松手；系统拖放中途断线时的取消仍需分别验证。[公共接口与原生事件](../artifacts/terminal-hit-20261127/controller-native-01/production-interest-01/attempt-02/events.jsonl)

在两端同用 `5f599be` 正式包时，从 UI2 拖动 ID4 的 Terminal 标签，能在同一扇窗中将 A、B 拖成 B、A，再拖回原顺序。两端窗口的四条边均保持原位，两次手势结束后鼠标都已松开，直接点击也能切换选中的标签。同场普通标题栏拖动一次回到起点，另一次两端都走完了 44×22 像素。两次快速松手时源窗口走完了这段距离，本地分别停在原位和 29×14 像素处。延迟下一次点击的另一轮未产生净位移。[首轮对照](../artifacts/terminal-hit-test-20261127/client-5f599be-09/pair09-summary.json) · [反向换位](../artifacts/terminal-hit-test-20261127/client-5f599be-09/pair09round2-reorder-36fd0c5a79614e0e837a1237dccdbe33-comparison.json)

同版诊断包在命中请求 71 上复现了快放时本地窗口停在原位的问题。Windows 接受了移动 73。Host 准备发送松键 74 时，原窗口已进入系统移动循环并持有捕获，实测外框仍在起点。松键成功后，映射 77 的源窗口已平移 44×22 像素，但缺少拖窗标记。客户端在命中后 118 毫秒呈现了这帧，下一次点击发生在 159 毫秒处。同场请求 36 在松键前已量到终点，映射 38 带上标记，两端都移动了完整距离。[Host 移动、松键与原生矩形](../artifacts/terminal-hit-test-20261127/candidate-09/live-02/host.stderr.log) · [两端矩形对照](../artifacts/terminal-hit-test-20261127/client-5f599be-trace-10/run10-caption-quick-5b5768d0f6934e21bec6d46b2f161933-comparison.json)

两端换用 `230da4a` 正式包后，16 次手势有 13 次符合预期。打开映射前，ID4 的另一扇测试窗在前台。目标窗取得前台后第一次拖标题栏，源端进入移动循环，平移 7×3 像素后回到起点；同一目标重新映射后则走完了 44×22 像素。松手后很快点击、延迟约 1.25 秒再点击两组快放，分别各有一次两端一致、一次仅源端到达终点。四次后续点击均到达。拖到半程再松手两次通过，标签双向换位和五个顶边对照也通过。[首条拖动](../artifacts/terminal-hit-test-20261127/client-release-run11/formal11a-caption-68b28b46c30441dc9962e59d40c52357-comparison.json) · [延迟点击的快放](../artifacts/terminal-hit-test-20261127/client-release-run11/formal11a-caption-quick-late-27111b36218f46bbafbddaab319d7099-comparison.json) · [全部手势与两端收尾](../artifacts/terminal-hit-20261127/paired-230da4a/run11-failure-01.json)

两端均启用诊断记录时，三次从另一扇窗口切回后的首拖、五次快放均通过。八次松手前，Host 都已看到原窗口处于系统移动循环，外框也已到达终点。换回原样的 `230da4a` Host，诊断客户端捕获到两种不同结果。请求 146 的按下和两步移动都已被接受，客户端尚未发松键或 Release，远端左键已松开，后续移动成为悬停。请求 362 的按下、移动、松键都成功，源窗口平移 44×22 像素，客户端呈现的终点映射 703 没有拖窗标记；约 1.25 秒后点击另一标签成功。普通 Host 日志未记录这次松手时系统移动循环的状态。[双侧诊断对照](../artifacts/terminal-hit-20261127/run12-results/run12-results.json) · [提前松键的输入记录](../artifacts/terminal-hit-test-20261127/client-formalhost-trace-13/fast13a-input.jsonl) · [快放两端外框](../artifacts/terminal-hit-test-20261127/client-formalhost-trace-13/fast13c-caption-quick-late-d3b32699f9c7481f9256056b7a41d338-comparison.json)

窗口目录刷新后，Host 会为每个映射保留该轮确认的根窗口快照，用于松开已按下的鼠标键。原实现为选中的窗口和后台映射各自多读了一次根窗口。在隐藏测试窗上分别让这两处读取返回 `StateChanged`，两次都使当前选中窗口失去输入控制。复用目录中的根窗口快照后，两组均保留了输入控制；正常归还会话仍会撤销控制并关闭映射。该实验记录的是 Host 的状态转换，未注入鼠标输入。[受控故障与对照](../artifacts/terminal-hit-20261127/previous-snapshot-probe-01/injected-result.json)

UI2 使用原样客户端、ID4 使用内存记录版 Host 时，在两次失败的手势上找到了各自的原因。命中 195 的拖动已成功送入两步移动，随后上述第二次读取失败，Host 在左键仍按下时主动发起清理。命中 110 的快放中，原窗口在松键请求 114 到达时已进入系统移动循环，鼠标捕获暂时为空，外框还在起点。旧 Host 因此放弃了已经送入的移动 113 的终点。源窗口后来平移 44×22 像素，本地窗口留在原位。[Host 原生读数与输入清理](../artifacts/terminal-hit-test-20261127/candidate-13/final/host.stderr.log) · [两端实际外框](../artifacts/terminal-hit-test-20261127/client-formalviewer-inmemory-14/gestures.json)

两端换用 `12061aa` 正式包后，16 次手势有 14 次通过。五次完成快放的手势中，两端都平移了 44×22 像素，松手后独立点击标签都成功。标签向右换位后再向左拖回，两个窗口的外框保持原位。拖动不同的顶边位置时，源窗口和映射窗口的高度变化一致。仍有两次拖窗提前松键。一次已走了八步，本地窗口没有开始移动，测试程序随后松键并结束了这次手势；另一次从旁边的窗口切回后，十二步移动全部走完，两端窗口都留在起点。两次均在本地仍按着左键时观察到源端已松开。正常分离后，原窗口、两个标签及其顺序均保留。[全部手势](../artifacts/terminal-hit-test-20261127/client-formal-release-15/gestures.json) · [分离后的源窗口](../artifacts/terminal-hit-test-20261127/client-formal-release-15/source-preserved.json)

同一提交的 Host 加入内存记录后，一次拖到中段再快速松手的手势中，映射只走了 29×14 像素，源窗口走完了 44×22 像素。Host 已成功送入最后一步移动和松键，并保存了待确认的终点。紧接着，枚举桌面窗口时有新事件到达，本轮目录没有生成，Host 却清除了原窗口的输入状态，终点随之失效。客户端在约 127 毫秒后才点击另一标签。Host 现在只在原窗口、前台、授权和手势仍可独立确认时保留该状态，等待下次目录刷新。等待沿用原有的一秒上限，恢复后仍需将实测终点与画面匹配。[原生输入与目录刷新记录](../artifacts/terminal-hit-test-20261127/candidate-15/final/host.stderr.log) · [双机终点对照](../artifacts/terminal-hit-test-20261127/client-12061aa-inmemory-16/gestures.json)

只在取消输入时记录数据的另一轮实验也重现了提前松键。第一次从旁边的窗口切回后，四次拖动均通过。第二次切回后的首拖中，客户端一直按着左键走完十二步；Host 在命中 217 的左键仍按下时遇到同一种目录读取冲突，主动取消手势，操作系统确认写入了一次左键抬起。两端窗口都留在起点。[Host 取消与操作系统回执](../artifacts/terminal-hit-test-20261127/candidate-16/final/host.stderr.log) · [两端动作记录](../artifacts/terminal-hit-test-20261127/client-12061aa-cancellation-17/gestures.json)

UI2 和 ID4 换用 `c6052b6` 正式包后，16 项 Terminal 手势全部通过。两次都先把旁边的窗口切到前台，再从客户端打开原窗口。两次首拖和六次快速松手，两端窗口均向右移 44、向下移 22 像素；六次松手后再点另一标签都成功。把标签向右拖动换位再向左拖回，两端外框保持原位。拖动顶边的不同位置时，源窗口和映射窗口的高度变化一致，依次为 +57、−38、拖回原高度和 −40 像素；旁边标签区域的同高度落点保持原尺寸。关闭本地映射后，原窗口和两个标签均保留，左键已松开。系统接管标签拖放期间突然断线的取消行为仍待验证。[16 项手势及两端实测外框](../artifacts/terminal-hit-test-20261127/client-formal-release-18/gestures.json) · [分离后的源窗口](../artifacts/terminal-hit-test-20261127/client-formal-release-18/source-preserved.json)

同一提交在本地完成了 Rust 工作流的 15 项检查。Windows 默认并发全量测试通过 1109 项，26 项按原配置忽略；最低 Rust 版本、Ubuntu 测试、严格 Clippy、文档和公共 crate 打包均通过。GitHub 工作流保持停用。英文 Opus 源码审查请求因余额不足返回 403，未取得审查意见。工作站原配对断开并归还输入后，A9457 正常停止 `89c0665`、清理会话并启动这次通过双机验证的 Host。六个原进程的创建时间和 PID 全部保留，新服务继续使用原端口和启动预设。[本地检查](../artifacts/terminal-hit-20261127/local-validation-c6052b6.json) · [双机独立复核](../artifacts/terminal-hit-20261127/paired-c6052b6/run18-acceptance-02.json) · [运行版本和端口](../artifacts/terminal-hit-20261127/workstation-c6052b6/active-readback.json) · [审查请求](../artifacts/terminal-hit-20261127/review-held-c6052b6/review-receipt.json)

升级后的工作站通过原配对列出 13 扇窗口，其中包括原有的六扇测试窗。第一次打开 PID 11880 时看到了 1774×1369 的画面、两个输入框和按钮。关闭本地映射后，该窗口仍在目录。接着第一次打开 PID 11124 时，客户端收到 `window changed during observation`，这次没有建立映射。该条错误同时用于几处读取窗口状态的路径，当前日志无法再细分。[工作站首轮结果](../artifacts/terminal-hit-test-20261127/client-formal-release-18/workstation-smoke-initial.json) · [常驻客户端目录](../artifacts/terminal-hit-test-20261127/client-formal-release-18/workstation-directory.json)

在普通用户权限的两台 Windows VM 上，Carbon `467ff1d` 映射了 Host `70ad6d5` 授权的同一个 500×300 客户区。鼠标在自绘移动区域分六步拖动，每步 12×4 像素。源窗口和本地映射都移动了 72×24 像素，源窗口在松键时退出系统移动循环一次。随后在标签区域执行相同手势，源窗口收到一次按下、六次移动、一次松键，创建了一个独立标签窗口。此过程中两个原窗口的位置都保持固定。源窗口计数与客户端逐步实测矩形见 `artifacts/desktop-window-drag-20261123/paired-01.json`。第三方 APP 的自绘标题栏和标签逻辑仍需逐项实测。

打开窗口、完成本地尺寸调整或收到 `WM_DPICHANGED` 时，客户端发 `SetWindowViewport { attachment, size, dpi }`。其中 `size` 是本地物理客户区，`dpi` 是本地窗口实际采用的显示缩放。客户端在同一 attachment 上最多保留一个在途请求和一个最新尺寸意图。

在保留源显示配置的普通桌面上，固定窗口的自然尺寸随客户端显示器的 DPI 换算。UI2 通过 Windows 显示设置将副屏设为 125%，主屏保持 100%。同一映射横跨两屏再移回，VIEW2 的源窗口始终为 96 DPI、528×325 像素，本地客户区和视频子窗口依次同为 528×325、660×406、528×325 像素。三个阶段点击画面首行和最右列，源 APP 每次各收到一次按下和松开，坐标分别为 y=0、x=527。结束后两块屏幕均已恢复为 100%。数据来自 Carbon `61491bb`，见 `artifacts/desktop-mode-20261122/fixed-natural-cross-dpi-61491bb-pass.json`。

`WindowViewport.mode` 为 `Adapted` 时，受控远程显示器已采用请求的缩放，支持逐显示器 DPI 的源应用可以按该密度重排和绘制。`Adjusted` 表示源端采用相邻的显示缩放档位，`Preserved` 表示保留源显示配置。这两种情况下，Host 按实际源显示器 DPI 与客户端 DPI 之比换算客户区尺寸，客户端保持自己的 DPI。三种结果均回报源 HWND 的 `window_dpi`、所在显示器的 `monitor_dpi` 和实测的源客户区 `size`。应用可以限制窗口大小，DPI-unaware 窗口可以始终报告 96。[Windows 窗口 DPI 语义](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getdpiforwindow)

等到新画面已经呈现、attachment 和根窗口均匹配且 `mapping_id >= min_mapping_id`，才恢复远端输入及候选框定位。只变 DPI、物理客户区不变时也要经过这一步。调试客户端可以在同一 attachment 上依次发送 `{"id":20,"cmd":"viewport","size":[800,500],"dpi":144}` 等请求，验证不同密度。源端 PMv2 窗口的真实 DPI 通知、字体和捕获像素可独立核验。[预研验收方法](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/multi-dpi-session-validation.md)

`WindowHitTest` 的请求和回复都携带 attachment、mapping_id、window_id 与图像像素坐标。仅附着的独立根窗口可以回答。Host 在窗口线程之外执行有超时的原生命中查询，答复前重验授权和画面绑定。只有同一次真实左键按下仍有效时，客户端才可将 Caption 或已确认的边角交给本机系统移动／缩放。客户区标签、按钮等继续走远端输入。源 APP 从 HTCLIENT 进入系统移动后，已协商根窗口拖动的客户端可以按上文规则跟随。单独调用 `SetWindowPos` 不足以启动跟随。

### WinRT 原生拖影与后台首点

独立窗口映射可以合成 Windows 提供的透明拖影。Host 将按下手势、源窗口、系统鼠标捕获和当前唯一的拖影窗口绑定，媒体进程按 HWND 采集原生透明像素并裁到映射范围。应用自行画在窗口里的反馈照常进入窗口视频。可单独采集的其他系统拖影仍需要各自的来源证明。[拖影来源与适用范围](windows-mapped-window-drag.md)

双色 XAML 示例没有报告标准的无障碍拖动开始事件。ID4 记录到，源窗口的子控件先捕获鼠标，在 Host 送出实际位移后结束捕获，随后 Windows 拖放服务接手。旧候选 `539f6b1` 能显示这笔拖动。从后台首点开始时，最后一步移动被接受，普通松键却因缺少落点证明被拒绝，源端左键仍然按着。实验操作者在原像素松开一次后，应用才收到投放。[首点的发送与回执](../artifacts/drag-visual-release-20261129/xaml-cold-wire-02.log) · [源端原位对照](../artifacts/drag-visual-host-20261129/paired-539f6b1/release-baseline.json)

用 `cf0cef0` 的两端发行包重做后台首点，源应用收到一次 Drop 和成功完成通知，原窗前台、左键抬起，两条输入队列均已解除捕获。鼠标在两处停点之间移动了 (+170,+15) 像素，UI2 映射里的双色拖影也移动了 (+170,+15)。松手后的第一个采样在 15 毫秒时恢复底色，之后连续 861 毫秒没有回闪。重复拖动时，另一进程在鼠标旁画青色块。源桌面在 13 个位置共采到 32 个青色样本，客户端检查的 66 帧均未出现青色，原应用正常完成第二次投放。[首点画面](../artifacts/drag-visual-release-20261129/cf-xaml-cold.json) · [重复拖动](../artifacts/drag-visual-release-20261129/cf-xaml-mark.json) · [外窗像素检查](../artifacts/drag-visual-release-20261129/cf-xaml-mark-foreign.json)

同一轮测试中，Terminal 标签拖过正文时，指针水平移动 185 像素，映射里的原生标签也移动 185 像素。在标签栏内把 B 拖到 A 左边后，源端顺序从 A/B 变为 B/A，原窗口保持打开。在空白栏松手拆出标签时，客户端在松手后 16 毫秒仍显示上一帧，64 毫秒时拖影消失，此后 811 毫秒没有回闪。三次 Terminal 和三次 XAML 操作在源端均测到左键抬起、鼠标捕获清零。[两机回执](../artifacts/drag-visual-host-20261129/paired-cf0cef0/receipt.json) · [拆出后的源窗口](../artifacts/drag-visual-host-20261129/paired-cf0cef0/native-tear-out.json)

两端验收通过后，A9457 与工作站都已换用 `cf0cef0`。新 Host 沿用原配对、硬件编码策略和两个文本启动项。工作站后台客户端自动建立了新 Host 的第一个连接。远端新建的 Terminal 有 `PowerShell 1`、`PowerShell 2` 两个标签，Host 的 `ListWindows` 将它列为标题 `PowerShell 2` 的可见独立窗口。[Host 启动](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/start.json) · [原配对重连](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/user-reconnected.json) · [标签顺序](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/fresh-terminal.json) · [目录回读](../artifacts/drag-visual-host-20261129/idle-switch-cf0cef0/catalog.json)

### 单窗口拖动中的位置与修饰键

同一个 Terminal 根窗口在远端工作区中央和右下角各做了双机换序。源窗在右下角时，外框距工作区右边和下边各 8 像素。单独平移本地映射后，两个方向的换序仍由原根完成。另一次从映射顶部拖出 64 像素，再回到标签栏松手，源端从 B/A 换为 A/B，远端光标落到原根客户区的 (450,25)，左键和两端捕获均已释放。直接在映射外松手仍有独立的失败记录。[四笔位置对照](../artifacts/app-source-position-20261129/paired-local-layout.json) · [窗外松手现场](windows-mapped-window-drag.md#拖出映射窗口后的真实落点)

`d67ec31` 的 `WindowHitTest.preserves_drag_modifiers` 随每次命中回复协商，省略时取 false。支持它的两端在同一次源窗口按下期间按实际顺序传送普通 Ctrl、Shift 的按下和抬起。修饰键已经按住、或根窗口已最大化时，应用仍可以接收内容拖放；客户端保持映射窗口自身的几何位置。键盘输入和最终松手各自核对当前授权。[按键识别](../crates/anyremote-session/src/protocol.rs) · [积压移动期间的按键和松手回归](../apps/windows-host/src/runtime/source_drag/deferred/modifier_tests.rs)

两端发行包在一款 XAML 应用上分别测了拖动中按 Ctrl、按住 Ctrl 后开始拖动，以及窗口最大化后的拖动。三次均在有效接收区换成 Shift 再松手。应用的 `Drop` 回调三次都读到 Shift，并且每次只完成一次 Copy。最大化窗口实测客户区为 1920×1009，松手后根窗保持原尺寸，远端左键和修饰键均已抬起，源线程与前台线程均已释放鼠标捕获。[第一次投放](../artifacts/app-source-position-20261129/xaml-inflight-01.log) · [先按修饰键](../artifacts/app-source-position-20261129/xaml-preheld-01.log) · [最大化后的投放与输入状态](../artifacts/app-source-position-20261129/xaml-max-up.json)

同一个 Terminal 的 B 标签先被拖到 A 左侧，随后点击 A 并输入数字 6，再拖动 A 并依次按 Ctrl 和 Shift。源窗口恢复 A/B 顺序，只有 A 收到数字 6；原根位置不变，松手后左右 Ctrl 和 Shift 均已抬起。[源端标签与收键](../artifacts/app-source-position-20261129/tabs-modterm-chord.jsonl) · [松手后的原生输入状态](../artifacts/app-source-position-20261129/term-chord-up.json)

### 已运行的窗口和新建工作区

在 ID4 的普通登录中，Host 测试程序按组摆放两扇已经运行的外部窗口。互换 Windows Terminal 与 XAML 窗口的相对层序后，同一屏幕像素分别命中两扇不同的根窗口，前台没有变化，两窗也能恢复原位置。窗口之间的空隙实际命中 Windows Shell 的桌面窗口。另一次在两张 Shell 虚拟桌面之间移动窗口，公开的 `IVirtualDesktopManager` 成功移入、移回调用程序自己的窗口，对这两扇外部窗口都返回了 `E_ACCESSDENIED`。[实际摆放与还原](../artifacts/app-source-position-20261129/existing-layout-01.txt) · [Shell 操作结果](../artifacts/app-source-position-20261129/shell-virtual-existing.txt)

为区分“哪个窗口在前”和“哪个应用真正收到投放”，另用三个独立测试进程。两个接收窗重叠，源窗口在按下前就已就位。交换接收窗顺序，先后在相同的 (1010,412) 松手。隔离桌面一组通过 `STARTUPINFO.lpDesktop` 从创建起绑定源、接收窗和驱动，直到手势完成后才切回原登录桌面。

| 远端环境 | 原生拖放结果 | 窗口媒体 |
| --- | --- | --- |
| 普通登录桌面，WinRT/XAML | 两次均为 Copy，各由当时在前的接收窗收到一次，另一窗零次。 | 窗口采集首帧包含灰色拖动块的 23751 个原色像素及正文底色。[原生投放和 WGC](../artifacts/app-source-position-20261129/workspace-04.log) |
| 新建 Win32 桌面，经典 OLE | 两个接收窗随层序各收到一次 Copy。在空白处实际松手前，源仍持有捕获；松手后返回 None、捕获解除，源控件随即收到了下一次点击。 | WGC 返回的窗口尺寸为零；按实测的 900×450 建帧池后，创建捕获会话返回 `0x8007139F`。[投放、空白与媒体记录](../artifacts/app-source-position-20261129/workspace-06.log) |
| 同样的新建桌面，WinRT/XAML | 两次指向真实接收窗及一次指向空白时，应用都在物理左键仍按着时就完成为 None。两个接收窗均未收到 Drop。 | 相同的捕获会话错误。实验后已回到原桌面。[松手前后分开采样](../artifacts/app-source-position-20261129/workspace-07.log) |

正式协调器在选中的活动登录下将受管进程启动到 `WinSta0\Default`。当前协议和已核对的 Windows 接口中，没有找到能让 Host 将第三方正在进行的一笔原生拖放限定为“只有这些已映射根可接收”的入口。在同一登录下，另一个窗口可在鼠标静止时出现在落点并成为目标。单独预排窗口或分配登录不能为客户端的空白处提供这个保证。当前单窗口 Host 保留回到源窗完成拖动的路径。[协调器启动实现](../crates/anyremote-windows-session/src/process.rs) · [OLE 窗口注册](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-registerdragdrop) · [WinRT 当前视图的拖放管理](https://learn.microsoft.com/en-us/uwp/api/windows.applicationmodel.datatransfer.dragdrop.core.coredragdropmanager)

## 独立 APP 窗口

通过 `Attach { window_id }` 打开每个独立窗口，保存回复的 attachment ID。`Attached.selected` 表示它是否持有当前输入选择。继续打开其他 APP 将新增独立的捕获、编码和映射，单个窗口可以独立请求关键帧或关闭。服务端和客户端均按 attachment 路由媒体。客户端须为每个打开的窗口保存独立解码状态、呈现映射、恢复期限和有界队列。

`SelectView { attachment }` 成功时返回带原请求 ID 的 `ViewSelected`。如果旧窗口的输入法正在正常关闭，Host 会保留这次选择，等旧窗口的文本和键鼠都完成清理。客户端只发送一次选择，收到匹配的 `ViewSelected` 后再请求激活新窗口。原生清理失败或等待超过 5 秒时，Host 返回 `Error`；稍后到达的清理完成通知不会重新执行该选择。用户在等待期间明确选择另一个窗口（包括选回原窗口），会使前一个请求结束。

文字清理结束时，如果窗口目录刚发生变化，原请求在同一截止时间内等待下一次完整目录。首次读取被打断、以及刚读完就收到新窗口事件，两种情况都要重新核对原窗口和目标窗口的身份、所属应用及会话授权。窗口已经关闭或授权撤回时，请求以错误结束。

新选中视图需要新键盘 epoch 和实际呈现的匹配图像。未选中窗口仍可以持续显示。若新目标在原生绑定时消失，`ViewSelectionChanged` 可以报告空选择。关闭选中窗口后，客户端可明确选择另一个已打开窗口。

每个映射窗口独立遵守自己的 `SetWindowViewport` 请求。请求未确认时保留已显示的画面。确认后，只呈现同一 attachment、同一根窗口且 `mapping_id >= min_mapping_id` 的新帧。切到其他窗口再切回时仍遵守这个下限。仅在后台打开、从未请求调整尺寸的映射可以直接显示源画面。关闭映射会取消该窗口正在进行的解码。

从选中窗口到提交尺寸调整之间，Windows 或用户仍可能移动源窗口。如果 Host 能确认它是同一个可见窗口，但无法确认新的位置由本次操作造成，就保留窗口的实际位置和尺寸。如果此时尚未请求调整显示器缩放，本次也保留当前 DPI。Host 等到该窗口的新帧后，才用实测客户区返回 `WindowViewport.size`。客户端用这份回执和对应画面换算输入坐标。分离时保留外部选择的位置，已经调整过的专用显示器缩放仍按原有租约归还。

A9457 的 `b189846` 曾在首次适配 192 DPI 时将此情况作为错误并退役映射。相同请求在窗口 21 的原生尺寸写入前失败，在窗口 37 得到 1768×1362 的新画面。事后只读核对显示，两者均为 96 DPI、900×720 的普通窗口，处于同一个工作区，顶边分别为 906 和 100。此次旧版协议日志只记录了归属检查失败。[原始请求与回执](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-71c6cec18194417181a08e05176a47c8/native-diagnostic.log) · [同一窗口身份的原生对照](../artifacts/desktop-launch-flow-20261126/text-launch-qa/source-21-37-precheck.json)

同一台工作站保留原配对升级到 `89c0665` 后，两扇原窗均收到首帧。靠近下边的那扇窗口从 96 切到 192 DPI 时仍在同一设备，Windows 报告的工作区变了，窗口顶边从 906 移到 635，左边仍为 605。Host 保留这个结果，按实测 1774×1369 的客户区确认了第 1 个映射画面。另一扇原窗在新目录中的编号由 37 变为 39。分别关闭本地映射后，两扇窗口的位置、还原位置及 96 DPI 均与打开前一致，原有六个进程都保留。[本次原生状态变化](../artifacts/viewport-preserved-20261126/workstation-89c0665/first-placement-diagnostics.json) · [工作站首帧和分离回执](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-1abcf76e7eec4e39a5bca82fa5a890e5/receipt.json)

原窗口 21 的第一处输入框上边线已在 192 DPI 下复验通过。工作站的视频子窗口填满 1774×1369 客户区，与源客户区同尺寸。读取源图前，客户端连续两次在相同的七列采样。两次都在与源图相同的第 24、25 行（从 0 计）测到边线，上下相邻行均为白底。源端两行的灰度分别为 160 和 105，客户端两行的 RGB 中位数分别为 (161,160,163) 和 (107,107,109)。此前的检查只计入三个颜色通道完全相等的灰色像素，因此漏计了这条边线。关闭映射后，原窗口的摆放已恢复。[逐行像素对照](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-e601024c0860476caf64b0e46bb46290/receipt.bands.json) · [原始采样与归还回执](../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-e601024c0860476caf64b0e46bb46290/receipt.json)

UI2 和 VIEW2 上的普通显示器验收另行检查了用户操作。只往右拖宽时，源客户区和本地视频同时从 884×681 扩至 1308×681，两输入框与底部按钮在新增区域可见，点击按钮到达源端。正常关闭映射会还原原来的位置；在源端另行移动过窗口时，关闭后保留新位置。这个 Host 的本地工作流检查覆盖 Windows、Ubuntu、最低支持的 Rust 版本及公共 crate 打包。对冻结提交发起的英文 Opus 5.5 审查因账户余额不足返回 403，没有获得审查意见。[右边缘像素和点击](../artifacts/desktop-first-frame-20261126/right-edge-pixels-369.json) · [摆放与分离对照](../artifacts/desktop-first-frame-20261126/host89c0665-client369-summary.json) · [本地检查索引](../artifacts/viewport-preserved-20261126/local-validation-89c0665.json) · [审查调用回执](../artifacts/viewport-preserved-20261126/review-89c0665/review-receipt.json)

在 Windows 私有桌面的两个原生映射窗口上，向 A 确认下限 40 后选中 B，再向后台的 A 交付迟到的第 11 号画面。旧版 `92335a7` 将它呈现为红色。修复版 `b12a572` 的 A 保留绿色，收到第 40 号画面才变为黄色。再次快速切回 A、再切到 B 后，A 仍跳过第 12 号画面，呈现第 41 号画面。两轮都读取了各 HWND 的 DXGI 呈现次数和交换链像素，B 持续独立更新。控制消息和帧在进程内送达，视频使用真实的 Media Foundation H.264 编解码。新旧版本对照在 `artifacts/desktop-late-frame-20261123/parked-ab/comparison-b12a572.json`。

双机验收若发现后台窗口变暗，可以保持选中状态，对照同一次呈现的解码图和交换链，再读取相同桌面坐标的像素。此次 UI2 上用于比较的两个点均命中视频子窗口，也都落在上方辅助窗口的阴影内。只移动辅助窗口就能消除并复现屏幕色差，六次呈现的解码图和交换链颜色一致。[采样条件与数值](../.agents/project-memory/62.md)

UI2 的 Carbon `784d7d9` 与 VIEW2 的 Host `a872a97` 已完成后台标题栏首击验收。点击前，A 在两端均为前台，B 是普通窗口。点击一次 B 的最大化按钮后，B 在两端均成为前台并最大化，客户区均为 1920×1009。A 在两端各自保留原位置和 518×290 客户区。窗口状态回读在 `artifacts/desktop-mode-20261122/parked-native-max-ac14-0c47.json`。同名 Host 日志记录了对 B 的激活尝试，客户端日志记录了新画面的呈现。此次双机日志没有逐项记录本次选择请求 ID 和输入法清理事件；正常收尾与失败时的请求归属另由 Host 回归覆盖。

同一 Carbon 连接旧 Host `e98f418` 时，旧窗口的文本租约仍在清理，Host 明确拒绝了这次选择。本地 B 短暂最大化，点击后 46 毫秒已恢复普通状态。源 B 始终是普通窗口，源前台仍是 A。新 Host `a872a97` 成功切换时，两个应用保留各自的任务栏 AppUserModelID。同一 Host 配 Carbon `61491bb` 的双窗口对照中，分别从本地和源端最小化 A，B 的 HWND、布局和任务栏分组均保持原样。两次恢复 A 后，输入的字符都只进入 A。[拒绝后回滚](../artifacts/desktop-mode-20261122/parked-native-max-3742-0c47-rejected-rollback.json) · [双窗口隔离](../artifacts/desktop-mode-20261122/show-mode-peer-ac14-b6ab.json)

客户端向每个选中的 attachment 发送 `SetWindowViewport`。普通桌面保留源显示配置，Host 换算客户区并在新的捕获上返回 `Preserved` 和 `min_mapping_id`。协调器授予专用 IDD 时，Host 按源设备和显示器容器 ID 分配显示路径。同一输出上已有映射时，Host 为另一个窗口选择空闲路径，必要时增加一条，最多四条。切换选中窗口会保留后台窗口的路径及缩放。分离时先恢复各自的缩放、窗口位置和尺寸，再收回新增的空闲输出。外部窗口已占用的输出会保留。增减输出会触发 Windows 切换桌面布局，其他窗口可能恢复成之前使用该布局时的尺寸。固定两条路径的对照见[窗口尺寸与显示拓扑实测](windows-session.md#app-视图与源显示器-dpi)。进入完整桌面前逐个分离 APP 视图，源 APP 保留。

VIEW2 与 UI2 的配套开发包已实际切换 235×400 竖窗和 640×254 横窗，两者各自收到新的映射下限。分别向两个客户端窗口键入 7 和 9，源端对应的编辑框各自收到一个字符。关闭竖窗映射后，横窗继续接收输入，源窗口与文字均保留。本机原始记录在 `artifacts/desktop-mode-20261122/` 的 `new-multi-{select,pixel}.json`、`pair-input.jsonl` 和 `pair-after-close.json`。

四窗口复验在同一开发版连接打开四个原生映射。四个源编辑框从空白切换到各自的字形后，客户端四个采样区的着墨像素从零分别变为 379、307、276、140。重新选择时仍为同四个 HWND，逐一关闭映射后，源端四个 HWND、窗口位置和客户区尺寸与初始值一致。原始记录为同目录的 `quad-{initial,pixels,returned}.json` 和 `quad-{reselected,close}.jsonl`。这轮使用同一显示 DPI。

ID4 另在正式协调会话内用一条 v4 连接映射两个原生 APP，分别更改两个显示输出的 DPI。窗口可同时保持 192/144 DPI，字体按各自 DPI 重绘，分离后原位恢复。首次跨 DPI 时仍须按 `WindowViewport.size` 使用实测客户区。见[正式双窗口验收与首次尺寸偏差](windows-session.md#app-视图与源显示器-dpi)和[原 Windows 预研实测](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/multi-dpi-session-validation.md)。

### 拖宽窗口后的缺画复验

用原生双输入框测试窗口做对照。先把远端窗口放在工作区内，从本地映射的左边和右边分别拖到同一宽度。再让远端窗口靠近显示器边缘，重复相同操作。每轮记录源窗口、两个输入框及按钮的屏幕坐标，同时记录本地客户区和视频子窗口的矩形。多屏时对照每一块显示器的真实边界，屏幕之间可能有空隙。

松手后在本地视频中读取输入框右边线和按钮内侧的像素。先采本地，再读取源控件的绘制结果，避免取样本身触发源窗口重绘。拖动途中露出的本地背景、达到新尺寸后视频内仍然缺失的控件，分别记录。复验结束后关闭映射，核对源窗口回到原位置和尺寸。

旧 Host `5dad15b` 配客户端 `b12a572` 时，把同一双输入框窗口拉到 1308×761。右边线位于源端 x=1648 或 x=2453 时，两个输入框在客户端都有边线。再把右边线放到 x=3193，越过最后一块屏幕的右界 x=2944，两条边线都消失了。源按钮的一条水平扫描线原本是灰色，客户端在 x=2938 仍为灰，x=2946 已变为白色，一直持续到按钮右端。这几处都在本地视频子窗口内。松手两秒后缺画仍在。[同一源窗口的屏内、跨屏和越界对照](../artifacts/desktop-resize-clip-20261124/text-right-edge-pre.json)

在 ID4 的两块 4K 受管显示器上，对同一窗口保持 192 DPI、2615×1522。把窗口从屏内移到最右侧显示器边缘后，源窗口右端超过虚拟桌面 807 像素。源程序仍能画出两条输入框右边线和按钮，客户端收到符合本次尺寸确认的 H.264 帧后，三个控件右端的采样点全部变白。将窗口移回屏内后，三处边线均恢复。[受管显示器的源端绘制与解码像素](../artifacts/desktop-resize-clip-20261124/id4-02/report.json)

Host `e2bdc67` 在主屏工作区能容纳请求时保留 1308×761，将客户区左上角从 (1208,256) 调整到 (604,256)。两条输入框边线及灰色按钮都完整。在新展开的区域点击按钮后，远端焦点从第二个输入框移到该按钮。关闭映射后，同一源窗口恢复到原位置和尺寸。另在 1024×720 的副屏工作区请求相同尺寸，Host 返回实测的 1008×681 客户区，客户端按比例呈现。[双机复验](../artifacts/desktop-resize-clip-20261124/text-edge-e2bdc67.json)

在 ID4 的同一虚拟显示器上，以已配置的 192 DPI 启动独立普通 Host `e2bdc67` 和双输入框窗口。依次请求 1768×1362、2264×1495、2615×1522、1868×1522，四次均收到匹配的新解码帧。最大尺寸时外框右下角恰为工作区右下角 (7680,2064)，两个输入框和按钮的右边线均可见。关闭映射后，测试窗口恢复原有位置和 1768×1362 客户区。[192 DPI 修复前后对照](../artifacts/desktop-resize-clip-20261124/id4-05/comparison.json)

实体机 Win+R 入口连接 A9457 的旧 Host 时，192 DPI 的双输入框客户区为 2628×1362，源客户区从物理 x=1562 开始。远端屏幕右界为 3840，用户截图和本机视频子窗口都恰好从 x=2278（3840−1562）开始变白。保持原映射和客户区尺寸，将同一远端窗口左移 363 像素后，按钮灰面和右边线立即重现。两次使用 WGC 定向读取同一本机视频子窗口，期间该窗口被其他应用遮挡。[源窗口移动回执](../artifacts/windows-a9457-viewport-e2bdc67/Translate.json) · [实体机像素对照](../artifacts/desktop-resize-clip-20261124/resident-source-move-ab.json)

A9457 随后在原端口和配对上启动受管 Host `e2bdc67`，实体机 Win+R 入口运行客户端 `b12a572`。旧源窗口保留在远端桌面，新会话通过原 launcher 授权启动两个同款实例。在其中一个实例上把源外框左上角设为原现场的 (1549,465)，再从实体机将同一映射的客户区由 1768×1362 拉到 2628×1362。Host 自动将原点改到 (1186,465)，完整保留请求的客户区和 192 DPI。在该映射的新画面上读到两个输入框与按钮的右边线，原裁口以右也有完整的按钮灰面。[实体机验收截图](../artifacts/desktop-resize-clip-20261124/resident-fixed-a-from-original-position-20261123151512-0.png) · [逐点检查](../artifacts/desktop-resize-clip-20261124/resident-fixed-a-from-original-position-20261123151512.json)

### 映射前读取图标、缩略图和进度

使用当前连接目录返回的独立根窗口 ID，通过 control 发送 `{"id":9,"command":{"ReadWindowAsset":{"window_id":42,"kind":"Thumbnail"}}}`。调试客户端对应 `{"id":9,"cmd":"asset","window_id":42,"kind":"Thumbnail"}`。读取期间可以继续使用现有映射和输入。每个请求只接受同一连接、同一 request ID、window ID 和资产类型的终结回复。断连、撤权或目录窗口关闭后丢弃旧缓存、请求及迟到结果。

| kind | WindowAsset 回复 |
| --- | --- |
| Icon | 源窗口图标，最大 48×48。窗口图标缺失时可以使用已验证的同一进程映像图标。 |
| Thumbnail | 该 HWND 的 WGC 首帧等比缩小至 192×108 以内。最小化、隐藏、授权变化或未取得可用帧时可能没有预览。 |
| TaskbarProgress | 配合发布的源窗口返回系统调用成功后的状态和可选的 completed/total。已知无进度为 `state: "None"`，缺少可信来源为 `Unavailable("TaskbarProgress")`。 |

位图为逐行紧密排列的 straight RGBA8，线上 `rgba` 字段为标准 base64。SDK 返回解码后的字节。检查大小及尺寸后再缓存。Host 整体最多并行处理八个读取，其中一个可为缩略图。繁忙或原生错误通过同请求的 `Error` 返回。任务栏变化通知 `WindowAssetChanged` 只携带 window ID、kind，客户端可以重新读取。预览按需获取，缩略图请求无需激活窗口或取得输入 lease。完整契约见[窗口资产类型](../crates/anyremote-session/src/protocol/assets.rs)。

对于目录已公布的独立窗口，Host 收到源端 Shell 的重绘提示后会发送 `WindowAssetChanged(Icon)`。客户端重新读取图标，并将结果用于窗口目录和同一映射的本地 HWND。在 UI2／VIEW2 上，用 `24bfbcb` Host 替换再恢复源 HICON，目录中的 48×48 PNG 和本地 `WM_GETICON` 像素摘要均随之改变并各自回到初值，客户端前台 HWND 保持原值。原始结果在 `artifacts/desktop-mode-20261122/6f4c-816d-dynamic-icon.json`。

同一窗口发出重绘提示时，Host 核实一次源窗口状态，再通知当时已收到该目录项的客户端。如果读取期间 Windows 恰好更新了窗口状态，Host 会保留这次提示，等下一次成功观察目录后重新核实。客户端无需轮询图标。窗口关闭、所属 APP 或原生 owner 变更、桌面切换或撤权都会作废旧提示。后来才取得该目录项的客户端按首次展示流程读取当前图标。

在 UI2／VIEW2 上，Host `5dad15b`（`2C9F319F`）与客户端 `570B7078` 使用同一个源窗口，替换大小两枚图标后立即禁用窗口，恢复两枚图标后立即重新启用。源端 Shell 观察器在每个阶段各记录一次 `HSHELL_REDRAW`，随后的三秒内均无补发。客户端目录行连续可见 2,094 帧，期间没有滚动或重开。该行的 48×48 PNG 和同一映射窗口的 HICON 像素都先变为新图，再回到初值。仅替换大图标的对照中，源端没有发出重绘提示，目录一直保留原图。记录分别在 `artifacts/desktop-mode-20261122/icon-overlap-2c9f319ff84b.json` 和 `icon-overlap-2c9f319ff84b-large-only.json`。

私有桌面的 Host 测试单独验证了读窗口时返回一次 `StateChanged` 的路径。目录恢复后，两个原订阅者各收到一次图标通知，晚订阅者收到零次。双机记录只观测了源端 Shell 及客户端像素，无法判定当次 Host 是否遇到这个错误。

## 视频与输入建立

每帧视频使用独立服务端单向流，线上为 `ARV1`、四个大端 `u32` 长度（JSON header／H.264／原始 alpha／线上 alpha）、一个 alpha 编码字节，然后依次为三个载荷。alpha 编码为 0 无平面、1 原始 R8、2 LZ4 block；H.264 为 Annex B access unit。`MediaReceiver` 组合有界解析、开始收帧后的期限和 EOF 检查；单独使用 `media::read_frame` 时，调用方仍须补上期限及尾部 EOF 检查。不用 JSON/base64 包装像素。

`VideoHeader` 绑定 attachment、stream、generation、sequence、mapping_id、尺寸及时间。`ViewMapping::Window` 包含按输入层序排列的 surfaces；`Desktop` 包含 display ID、revision、bounds 和 DPI。捕获时间与呈现时间各有含义，重新呈现旧像素不会变成新的捕获事实。尺寸、长度、代际、序列、IDR 与 alpha 都要验证；丢帧／解码失败／队列溢出后等待 IDR 并发 RequestKeyframe，不继续解码依赖已丢参考帧的 P 帧。收发、解码和呈现队列均需有界。

输入坐标使用**实际已呈现**图像的物理像素及该图像的 mapping_id，不使用目录中的“最新几何”重建旧画面的点击。APP 命中需遵守顶层 surface 顺序及 enabled 客户区；可见非客户区和禁用窗口会遮挡下层目标。desktop 映射允许标题栏与任务栏。只有 host 将坐标转换为原生目标，客户端不提交 HWND／HMONITOR。

APP 输入通常经历：附着并呈现匹配帧→Activate→检查同一请求的 Activation 几何／前台结果→发送新 epoch 的 KeyboardReset→匹配 InputResult ACK→呈现满足屏障的新画面→开放键鼠。首次真实点击可走 BeginClick，它本身包含真实 DOWN 和新 epoch，不能再补一个 reset 或重复 DOWN；在取得该 DOWN 所有权后仍须发送对应普通 UP。焦点、悬停或滚轮不得制造初始点击。具体拒绝／取消路径以 [InputState](../apps/debug-client/src/input_state.rs) 与 [core/focus_tests.rs](../apps/debug-client/src/core/focus_tests.rs) 为参考。

desktop 不调用窗口 Activate：先呈现对应显示器的有效帧，发送 reset，取得同一批次／epoch 的 ACK，再呈现更晚且匹配的映射。`InputState` 的本地 synchronized 与呈现屏障均通过才可发新输入；单独收到 ACK 或调用 DXGI Present 成功不能代替实际像素验收。

输入流的形状如下，数值必须来自当前 attachment／sender／呈现状态：

```json
{"id":9,"attachment":3,"command":{"Keyboard":{"sequence":1,"events":[{"KeyboardReset":{"epoch":1}}]}}}
{"id":10,"attachment":3,"command":{"PointerMove":{"epoch":1,"mapping_id":54,"point":[100,75]}}}
{"id":11,"attachment":3,"command":"Release"}
```

RawKey／KeyIdentity 保留 virtual key、scan code、extended、system、repeat 和 repeat_count，不能用最终字符替代原始键事件。`anyremote-input::Keyboard` 是可复用 sender 模型；debug-client 的 `ClientCore`／`InputState`／`VideoView` 是私有应用模块，目前没有公开的“完整客户端 SDK”。产品接入应按状态所有者复用或整合，不把 debug JSON 命令当作新的网络协议。

## 清理、切换与重连

| 触发 | 客户端行为与完成屏障 |
| --- | --- |
| 本地 viewer 失焦 | 立即失效未发送意图并请求 Release；重新获焦须新 reset／画面屏障。失焦时已物理按住的键在本地 UP 前不得重新合成为远端 DOWN |
| 显式 Release | 保留 attachment，失效输入 epoch。匹配 InputResult.cleanup=Complete 可直接证明本次输入清理完成，不保证另有 InputState 推送；Pending 才需要等待该 attachment 后续清理进展。结合当前全局租约、必要时 Status，以及已知文本终态，确认可重新控制后再建立新输入握手 |
| 切换 APP／桌面 | 停旧意图、Detach 旧 attachment；等待输入／文本清理及控制租约可用，再 Attach 新目标。保持连接、登录和 APP 本身 |
| Detached.Pending | 视图已逻辑退休，不能据此创建替代控制器。后续完成可能只发布 Lease，不保证另有 InputState；结合匹配文本清理与全局租约确认可控制。Status 可核对最终目录／租约，不发送重复 Release 制造通过 |
| TextCleanupInProgress | 原生文本仍在正常异步收尾；保留对应 generation，等待 TextState Complete 与租约归还。CleanupPending 表示失败／未知，停止自动切换并显示状态 |
| 窗口／显示器退休 | 丢弃旧图像和新输入意图，处理 AttachmentRetired／目录变化；新生命周期 ID 不能继承旧权限或旧 mapping |
| 正常 disconnect | 主动关闭 QUIC，host 清理自有输入；连接结束不等于已确认原生清理完成。新连接查 Status／Lease，不能根据旧进程退出推断 Available |
| 网络丢失 | 不重放未确认键鼠或文本。现有 QUIC 使用 30 秒空闲失效检测和 10 秒 keepalive，异常断线清理不是零延迟承诺 |
| Windows 撤权／ReturnLocal | 立即禁用意图、恢复与自动重附着；WindowsSessionChanged 的新状态不能被迟到 ACK 覆盖。网络无 Resume，需新的本机授权 |
| 输入桌面变化 | 每次新 revision 都丢弃旧画面、键鼠 epoch、文本和声音授权。看到 DefaultActive 后，等待相同 revision 的 InputDesktopReady、所有旧视图退休，并复核同一连接、登录授权代次及窗口或显示器身份。重新附着需要新画面及新输入握手。Winlogon 只能说明桌面名称，具体提示类型未知 |

`InputState` 推送不能确认某个 keyboard sequence；只有匹配请求的 InputResult 可推进该批次。`resume_after_mapping` 只在已确认清理后允许有限恢复，先呈现严格更新的匹配画面，再建立新 epoch；不能做 reset 重试循环。

调试客户端提供 `{"id":15,"cmd":"release"}`，将调用者 ID 关联到既有线上 Release 的实际结果，不新增 wire 操作。与 Detach 不同，它保留视图；Pending 后的推送是清理进展，不是第二个请求回复。`held-release-02` 与收紧原生 receipt 边界的 `held-release-03` 已验证 High 持键／鼠标释放、真实 Pending→Complete／Available，以及同一视图后续输入。reset 保留尚未物理抬起的旧键阻塞；先消费旧 UP，再发送新 DOWN，不能仅凭 synchronized=true 绕过该保护。

重连区分网络 `session_id`、Windows `session_identity/generation/revision`、connection、APP／window／display、attachment、keyboard epoch、text generation。相同 host session 中，原 APP 可继续存活，但连接／attachment 重新分配并重新确认 Windows 授权；host session 改变后清空旧目录与自动重附着目标。没有任何重连路径允许回放未知结果的文本提交。当前 host 重启也不恢复之前启动 APP 的目录／Job 关联。

ReturnLocal 的 Returning 不是完成证明，LocalOnly 是网络可见授权状态；正式部署还需要本机协调器 Return／Stop／Recover 的 provider Close、console 恢复和进程退出证明。不要把客户端收到一个回复替代这些本机收束检查。High standalone 的剩余 High OLE／启动取消原生验收见 [当前边界](windows-input-broker.md#诊断与当前验证)。

## APP 文本

文本走 input 流，共用当前授权、attachment 和同步 keyboard epoch，但使用独立 TextResult。Open 指向已授权 APP family 中的实际获焦窗口，取得 host 分配的 generation 后才可 Snapshot／Apply／Close。UTF-16 文本模型的 context epoch、composition／transaction ID 和连续 serial 均不同于 keyboard epoch，不能复用编号语义。

若 Host 确认按住鼠标时的一次移动尚未送给 Windows，后到的 Open、Snapshot 或 Apply 会按到达顺序等待，并在执行时通过正常的文本授权检查。等待队列为一条文本操作及其 Close 单独留位，也保留最后一次松手的位置。若没有更早的文本操作或松手在等待，Close 可立即清理指定代次。超出容量的文字请求收到独立的 TextResult，原有鼠标请求仍按同一截止时间处理。双机回归覆盖了快拖中关闭输入法、普通鼠标选区和实际拼音组词提交。[拖拽的双机验收与剩余问题](windows-mapped-window-drag.md#实现顺序和验收) · [Host 排队回归](../apps/windows-host/src/runtime/source_drag/deferred/text_tests.rs)

客户端可接本机输入法和候选 UI，向 APP 发送组词或一次性 insert；默认日志使用 `diagnostic()`，不得记录周边正文、preedit 或提交内容。敏感字段由原生能力与拒绝状态决定，TSF 拒绝不能被呈现为编辑成功，也不授予额外目标权限。TextContext 的 caret 是物理屏幕坐标，必须与同窗口、同版本的实际 surface mapping 匹配后才用于候选定位，不能把未绑定的旧 caret 画到新画面。

Close 可以在输入已失效时清理精确的旧 generation；未知 Apply 结果不得重放。APP 主动结束组词与客户端 Cancel 有不同终态，不能删除 APP 后来保留／修改的正文。完整操作示例与部署见 [远端文本](remote-text.md)。当前 desktop attachment 没有该路由，不能用任意 window ID 绕过 APP 授权。

## 已实现、已接线与已验收

| 能力 | 公共库／host 接线 | 原生证据及边界 |
| --- | --- | --- |
| APP／桌面、普通键鼠与 OLE | control/input/capture/video 库＋host 完整路由 | [remote-debug](remote-debug.md) 的桌面与 OLE 检查点；APP scope OLE、拓扑变化完整链路仍未覆盖 |
| 协调会话／APP Job | windows-session 库＋coordinator/provider/IDD／host | [windows-session](windows-session.md#验收) 的接管、归还、恢复与 APP 保留；特定 9711 VM 需实验绕行，不当作系统修复 |
| High 桌面 | 私有 broker，无新公共 API／线上消息 | [windows-input-broker](windows-input-broker.md) 的 High／Medium 输入、持键断连／Release／失焦、独立 peer/framing 负例及协调 High03；各轮是独立快照，不覆盖安全桌面／全部权限负例 |
| APP 文本 | text/windows-text 库＋TIP／host／协议 | [remote-text](remote-text.md#本轮验证记录2026-10-23) 的实际编辑、组词与清理；不推广到桌面／High 或所有第三方编辑器 |
| 视频 | graphics/capture/video 库＋真实 host 传输与 client 呈现 | VIEW2 与 UI2 验证了软件编码的横、竖两路映射。A9457 与工作站验证了 RTX 5090 硬件 H.264 编码至窗口呈现。公网链路质量另行验收。 |
| 音频 | APP 进程树通过协商后的 Opus 或 PCM 下行，客户端使用 WASAPI 播放。显式配置的虚拟麦克风入口接受单独授权的 PCM 上行 | 双机回读确认新旧 v4 互通、应用音频隔离、虚拟麦克风信号及关麦、分离和断线静音。固定延迟下的收发包数和采样对照见[音频验收](windows-client-channels.md#音频) |
| Passkey | Windows 原生绑定与内部请求校验。已在正式协调会话观察到系统可用性查询触发 provider 动态通道回调 | 通道收发、每次认证的调用来源核验、用户同意及认证往返仍待验收 |
| 剪贴板／文件 | 本地开关授权的显式 Push／Pull，绑定选中 attachment 与独立交换流 | 双 VM 的 Unicode 文本与普通文件往返、散列校验及取消已有证据。直接向远端 APP 原生拖放另行验收 |

跨客户端可复用的现有验证入口包括 [协议／传输测试](../crates/anyremote-session/tests/)、[客户端状态测试](../apps/debug-client/src/core/)、[普通远程验收脚本](remote-debug.md#验收入口) 与各阶段原生记录。静态测试、包能力、VM 原生检查和真实跨机验收分别计数，不合并为一个“后端全部通过”。

在 A9457 的 GPU 分区测试中，客机的 D3D11 默认硬件设备已能用 RTX 5090 绘图，Host 的媒体进程仍报告找不到 H.264 硬件编码器。客机缺少 NVIDIA Media Foundation 编码器注册。核对客机驱动 DLL 的签名、版本及摘要后，在客机恢复注册，产品的 `roundtrip hardware` 随即选中 NVIDIA H.264 Encoder MFT 并解码出预期像素。保持 Host 的硬件必需模式，从工作站启动两个文本应用，两个映射窗口均呈现了 1772 × 1422 的首帧。[客机绘图](../artifacts/remote-heading-20261128/a9457-default.json) · [注册前](../artifacts/remote-heading-20261128/codec-hardware-before.json) · [注册后](../artifacts/remote-heading-20261128/codec-hardware-after.json) · [映射回执](../artifacts/remote-heading-20261128/native-c424e47f/receipt.json) · [呈现记录](../artifacts/remote-heading-20261128/native-c424e47f/native-diagnostic.log)

## 后续就绪门槛

Windows 产品客户端已在 VIEW2 与 UI2 之间验证 APP→桌面→同一 APP、微软拼音的组词／提交／取消，以及关闭本地映射后源窗口和文本保留。专用测试登录主动切换普通输入桌面时，客户端退休四个映射，回到 Default 后恢复四个新映射，各自显示对应源窗口的文字并保持用户原前台。原始记录为 `artifacts/desktop-mode-20261122/v4-secure-frames.json`。普通与 High 协调模式另有归还与停止清理专项验收。异常断连、启动取消与本机归还仍需同一部署快照的组合验收。

在 VIEW2 的普通用户登录触发真实 UAC 后，系统启动 consent.exe，普通权限 Host 报告活动桌面未知。UI2 的四个本地映射全部收起。Windows 约 123 秒后返回 ERROR_CANCELLED，目标程序未启动。回到 Default 后四个映射重新建立，四个源进程、根窗口和编辑框 HWND 均保留，UI2 原有前台未变。记录见 `artifacts/desktop-mode-20261122/v4-actual-consent-proof.json`。

完整桌面文本／IME、高权限 APP 组词、系统 Passkey 转发及 UAC 画面的接入条件见[附加通道说明](windows-client-channels.md)。
