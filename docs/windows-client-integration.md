# Windows 客户端接入契约

当前内部协议为 v2，Host 与客户端需成对更新。在原有认证、目录、画面、键鼠与 APP 文本基础上，v2 传递目标窗口的实际 DPI，支持绑定已呈现画面的原生非客户区命中查询。公共 crates 的 API 保持既有版本。产品桌面入口已接入认证、实时窗口目录与单个 APP 映射。可操作的启动方式见[桌面客户端说明](../apps/desktop/README.md#连接-windows-remote)。

线上类型以 [protocol.rs](../crates/anyremote-session/src/protocol.rs)、[validation.rs](../crates/anyremote-session/src/protocol/validation.rs)、[media.rs](../crates/anyremote-session/src/media.rs) 和 [transport.rs](../crates/anyremote-session/src/transport.rs) 为准。`anyremote-session` 是 `publish = false` 的内部协议包；[公共 crates](crates.md) 提供原生能力和状态模型，不等于 host 已接入其全部能力。

## 可选择的受控环境配置

| 配置 | 本机启动条件与客户端可用范围 | 限制及已有证据 |
| --- | --- | --- |
| 当前登录的 Medium host | 明确授权窗口／APP launcher；加 `--desktop` 后可选普通桌面显示器 | APP 生命周期、APP↔单显示器切换、键鼠、普通桌面 OLE 与软件视频已有原生验收。普通 UIPI 边界仍适用 |
| 当前登录的 Medium host＋High 助手 | 同一管理员登录的普通终端启动 `--desktop --input-broker INSTALLED_EXE`，本机用户完成真实 UAC | High／Medium 目标、跨窗口持键、异步分离、持键断连清理已验收。整个 desktop attachment 由 High 控制；APP attachment 仍走 Medium。协调模式的 helper 路径由受保护配置给出，不能同时另传命令行 broker 路径 |
| 正式协调会话 | 本机选择已登录、Active／Unlocked 的会话，安装 provider／可信 IDD，用 `Start-WindowsSession.ps1` 明确接管；可带 `-Desktop` | 同一 build04 的 Medium03／High03 已分别通过九项 APP／桌面检查、持键归还、正式 Stop 后 APP 保留。High03 还验证了延迟超过45秒的真实 UAC、InputPrepared→远端 Activate、唯一 High owner 与组合清理；High04 另覆盖提权前端口占用失败的正式 Recover，其余取消／异常恢复独立验证 |
| APP 文本附加配置 | host 配置已安装且已为目标用户启用的 `--text-service ABSOLUTE_DLL_PATH` | 普通权限 APP 的 TSF 组词、Unicode 提交与清理已有原生验收；安装工具目前限制实验 VM。桌面 TextOpen 明确返回 Unavailable，High 文本未接入 |

`--desktop` 授权整个普通桌面的交互，包括任务栏、运行对话框与 launcher 列表外的 APP；launcher 白名单只限制协议 `LaunchApp`。High 助手的本机 UAC 同意不代表客户端可以看到或操纵 UAC 安全桌面。所有配置当前只允许一个活动 attachment，可有多个连接查询状态，不提供并行交互视图。

当前没有 `GetCapabilities`、音频／剪贴板／文件／Passkey 请求或通道，也没有网络 Resume／选择任意登录用户／提交 Windows 密码的命令。`Welcome` 只发布协议版本及会话／连接身份。客户端按本机部署配置开放功能，并处理既有类型化拒绝；不得把空显示器目录解释为永久不支持桌面，也不得把一次 Unavailable 当作永久能力发现。后续能力发现需要单独设计，本文不预设消息形状。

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

1. QUIC 双向 TLS，ALPN 为 `anyremote-session-2`，校验服务名 `anyremote-session`、CA 及证书用途；双方持不同私钥。`Link.peer_id` 是证书 SHA-256 指纹，不是 Windows 登录身份。
2. 客户端打开两条可靠双向流，各自先写四字节标签：control 为 `41 52 01 00`，input 为 `41 52 01 01`。服务端拒绝重复标签及错误版本；不为每个 APP 建新连接。
3. 两条流后续都是大端 `u32` JSON 字节长度＋UTF-8 JSON，长度上限 128 KiB。没有换行分隔，也没有 debug-client 的 `event/reply/wire_id` 外壳。保持每条流的长期 reader；取消部分读写后必须退休连接，不能用新 read 继续解释残帧。
4. 接收 `ServerEvent::Welcome { version: 2, session_id, connection_id }`。查询 `WindowsSessionStatus`，确认 `RemoteAllowed` 后才允许启动 APP、附着、激活或输入。目录与只读 Status 可在撤权后继续查询。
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

入口用 `ListWindows` 的首个快照建立候选列表，按 `window_id` 合入 `WindowOpened` 和 `WindowChanged`，收到 `WindowClosed` 时删除对应项。独立且可见或已最小化的窗口可供选择。应用标签可晚于窗口到达。当前目录只发布窗口元数据，未附着窗口的图像、应用图标与任务栏进度仍待源端接入。

### APP 映射窗口的尺寸与手势

打开窗口、完成本地尺寸调整或收到 `WM_DPICHANGED` 时，客户端发 `SetWindowViewport { attachment, size, dpi }`。其中 `size` 是本地物理客户区，`dpi` 是本地窗口实际采用的显示缩放。客户端在同一 attachment 上最多保留一个在途请求和一个最新尺寸意图。

`WindowViewport.mode` 为 `Adapted` 时，受控远程显示器已采用请求的缩放，支持逐显示器 DPI 的源应用可以按该密度重排和绘制。`Adjusted` 表示源端采用相邻的显示缩放档位，`Preserved` 表示保留源显示配置。这两种情况下，Host 按实际源显示器 DPI 与客户端 DPI 之比换算客户区尺寸，客户端保持自己的 DPI。三种结果均回报源 HWND 的 `window_dpi`、所在显示器的 `monitor_dpi` 和实测的源客户区 `size`。应用可以限制窗口大小，DPI-unaware 窗口可以始终报告 96。[Windows 窗口 DPI 语义](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getdpiforwindow)

等到新画面已经呈现、attachment 和根窗口均匹配且 `mapping_id >= min_mapping_id`，才恢复远端输入及候选框定位。只变 DPI、物理客户区不变时也要经过这一步。调试客户端可以在同一 attachment 上依次发送 `{"id":20,"cmd":"viewport","size":[800,500],"dpi":144}` 等请求，验证不同密度。源端 PMv2 窗口的真实 DPI 通知、字体和捕获像素可独立核验。[预研验收方法](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/multi-dpi-session-validation.md)

`WindowHitTest` 的请求和回复都携带 attachment、mapping_id、window_id 与图像像素坐标。仅附着的独立根窗口可以回答。Host 在窗口线程之外执行有超时的原生命中查询，答复前重验授权和画面绑定。只有同一次真实左键按下仍有效时，客户端才可将 Caption 或已确认的边角交给本机系统移动／缩放。客户区标签、按钮等继续走远端输入。同一窗口内部自行调用 `SetWindowPos` 或从 HTCLIENT 事后进入系统移动，目前沿原始输入处理。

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

`InputState` 推送不能确认某个 keyboard sequence；只有匹配请求的 InputResult 可推进该批次。`resume_after_mapping` 只在已确认清理后允许有限恢复，先呈现严格更新的匹配画面，再建立新 epoch；不能做 reset 重试循环。

调试客户端提供 `{"id":15,"cmd":"release"}`，将调用者 ID 关联到既有线上 Release 的实际结果，不新增 wire 操作。与 Detach 不同，它保留视图；Pending 后的推送是清理进展，不是第二个请求回复。`held-release-02` 与收紧原生 receipt 边界的 `held-release-03` 已验证 High 持键／鼠标释放、真实 Pending→Complete／Available，以及同一视图后续输入。reset 保留尚未物理抬起的旧键阻塞；先消费旧 UP，再发送新 DOWN，不能仅凭 synchronized=true 绕过该保护。

重连区分网络 `session_id`、Windows `session_identity/generation/revision`、connection、APP／window／display、attachment、keyboard epoch、text generation。相同 host session 中，原 APP 可继续存活，但连接／attachment 重新分配并重新确认 Windows 授权；host session 改变后清空旧目录与自动重附着目标。没有任何重连路径允许回放未知结果的文本提交。当前 host 重启也不恢复之前启动 APP 的目录／Job 关联。

ReturnLocal 的 Returning 不是完成证明，LocalOnly 是网络可见授权状态；正式部署还需要本机协调器 Return／Stop／Recover 的 provider Close、console 恢复和进程退出证明。不要把客户端收到一个回复替代这些本机收束检查。High standalone 的剩余 High OLE／启动取消原生验收见 [当前边界](windows-input-broker.md#诊断与当前验证)。

## APP 文本

文本走 input 流，共用当前授权、attachment 和同步 keyboard epoch，但使用独立 TextResult。Open 指向已授权 APP family 中的实际获焦窗口，取得 host 分配的 generation 后才可 Snapshot／Apply／Close。UTF-16 文本模型的 context epoch、composition／transaction ID 和连续 serial 均不同于 keyboard epoch，不能复用编号语义。

客户端可接本机输入法和候选 UI，向 APP 发送组词或一次性 insert；默认日志使用 `diagnostic()`，不得记录周边正文、preedit 或提交内容。敏感字段由原生能力与拒绝状态决定，TSF 拒绝不能被呈现为编辑成功，也不授予额外目标权限。TextContext 的 caret 是物理屏幕坐标，必须与同窗口、同版本的实际 surface mapping 匹配后才用于候选定位，不能把未绑定的旧 caret 画到新画面。

Close 可以在输入已失效时清理精确的旧 generation；未知 Apply 结果不得重放。APP 主动结束组词与客户端 Cancel 有不同终态，不能删除 APP 后来保留／修改的正文。完整操作示例与部署见 [远端文本](remote-text.md)。当前 desktop attachment 没有该路由，不能用任意 window ID 绕过 APP 授权。

## 已实现、已接线与已验收

| 能力 | 公共库／host 接线 | 原生证据及边界 |
| --- | --- | --- |
| APP／桌面、普通键鼠与 OLE | control/input/capture/video 库＋host 完整路由 | [remote-debug](remote-debug.md) 的桌面与 OLE 检查点；APP scope OLE、拓扑变化完整链路仍未覆盖 |
| 协调会话／APP Job | windows-session 库＋coordinator/provider/IDD／host | [windows-session](windows-session.md#验收) 的接管、归还、恢复与 APP 保留；特定 9711 VM 需实验绕行，不当作系统修复 |
| High 桌面 | 私有 broker，无新公共 API／线上消息 | [windows-input-broker](windows-input-broker.md) 的 High／Medium 输入、持键断连／Release／失焦、独立 peer/framing 负例及协调 High03；各轮是独立快照，不覆盖安全桌面／全部权限负例 |
| APP 文本 | text/windows-text 库＋TIP／host／协议 | [remote-text](remote-text.md#本轮验证记录2026-10-23) 的实际编辑、组词与清理；不推广到桌面／High 或所有第三方编辑器 |
| 视频 | graphics/capture/video 库＋真实 host 传输与 client 呈现 | 本阶段主要为软件编码、VM 内 QUIC 回环；库的硬件测试不能替代产品跨机／硬件全链路验收 |
| 音频 | windows-audio 采集库；host 未接线 | 既有设备初始化／取消／进程退出检查不证明音频编解码、传输、播放或同步；当前无音频 wire 契约 |
| Passkey | windows-webauthn 原生绑定；host 未接线 | 预研真实认证不等于正式转发验收；RP／origin 信任、通道与产品身份策略仍属于后续工作 |
| 剪贴板／文件 | 当前无 host／session 接口 | 没有可据以接入的正式传输契约 |

跨客户端可复用的现有验证入口包括 [协议／传输测试](../crates/anyremote-session/tests/)、[客户端状态测试](../apps/debug-client/src/core/)、[普通远程验收脚本](remote-debug.md#验收入口) 与各阶段原生记录。静态测试、包能力、VM 原生检查和真实跨机验收分别计数，不合并为一个“后端全部通过”。

## 后续就绪门槛

基础客户端现在可以并行接入以上已有契约；普通与 High 协调模式的准入、交互、归还和停止清理已有同一构建的原生基线。扩大为统一 Windows 后端的交付承诺前，已另通过提权前端口占用失败的正式 Recover；仍需完成其余异常恢复与启动取消专项检查，并在一个明确支持的部署环境用同一交付快照完成跨机 APP→桌面→APP、实际画面／键鼠／APP 文本、断线与本机归还。软件媒体可作为显式配置，不需要先实现所有硬件或 WAN 优化。

桌面文本和基本音频是“日常完整桌面可用”的独立门槛；安全桌面需要独立实现及权限／恢复验证。剪贴板、文件、Passkey、并行视图、显示配置和带宽自适应可各自推进，不阻塞已有客户端契约的实现。后续若需新增能力发现或线上消息，应单独评审其协议范围，不能在客户端里假造当前 host 不存在的 API。
