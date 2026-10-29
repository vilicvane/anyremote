# Windows 高完整性桌面输入助手

`apps/windows-input-broker` 是 `publish = false` 的应用内部组件。它让普通 Medium host 在显式本机授权后，将整个桌面 attachment 的原生键鼠控制交给同一管理员登录的 High 助手；网络、APP 目录、捕获和媒体仍留在 Medium host。bootstrap 启动链已通过真实 UAC、身份／对象安全检查、零绑定正常退出及 Hello 前取消验收。`high-input-03` 已验证 High／Medium 目标间的实际键鼠、画面变化、跨窗口持键和异步分离；`held-cleanup-04` 已验证持键断连后的原生释放及新连接确认租约可用，另有 13 项原生 peer／framing 检查通过。最终增量 Claude 复审未发现阻断、高或中严重度问题。本检查点仍是 standalone 普通桌面能力，High OLE 等剩余边界见文末。

## 范围与身份

独立 host 入口同时指定 `--desktop --input-broker INSTALLED_EXE`。协调入口使用 `Start-WindowsSession.ps1 -Desktop -InputBroker INSTALLED_EXE`，将路径写入受保护的私有会话配置；带 `--session-control` 的 host 不再接受另一个命令行 broker 路径。省略 High 选项时使用原有 Medium 控制路径。助手控制普通 `WinSta0\Default` 桌面中的完整桌面 attachment，包括其中的 Medium 目标，不按每次命中的权限临时切换注入进程。APP attachment 仍由 Medium host 管理；High APP 窗口家族、High 文本／TSF、UAC／安全桌面和 SYSTEM 目标仍不支持。协调启动与清理已在 build04 的 High03 完成联合原生验收，包含延迟 UAC、持键归还与停止后 APP 保留；失败恢复和取消仍按专项分别记录。

host 与助手互相保留实际进程句柄，校验 PID、创建时间、映像、会话和 token，并通过原生双向 `TokenLinkedToken` 关系证明它们属于同一 UAC 登录对。Medium 与 High 的 AuthenticationId 可以不同，不能用 LUID 相等替代关联 token 证明。另一账户的管理员凭据、新登录、UIAccess、AppContainer 或带 restricting SID 的 token 均不接纳。OS 返回的 linked token 只读取事实，不用于模拟身份或启动进程。

安装文件及祖先目录必须位于受保护的本地固定磁盘路径；拒绝可被普通用户替换的目录、重解析点和不受支持的路径别名。启动时保留安装身份并与实际原生进程映像核对。助手没有网络监听、任意命令执行或通用 Win32 RPC。私有命名管道只接受经保留身份校验的本机对端，单帧上限 64 KiB。

## 构建与安装

从仓库根目录构建配套版本，并记录选定助手的 SHA256：

```powershell
cargo build --locked -p anyremote-windows-host -p anyremote-windows-input-broker -p anyremote-debug-client
Get-FileHash ./target/debug/anyremote-windows-input-broker.exe -Algorithm SHA256
```

在本机管理员 PowerShell 7.2 或更新版本中安装。将下面的 hash 占位符替换为已核对的本次构建 hash，选择尚不存在的目标目录：

```powershell
./scripts/Install-WindowsInputBroker.ps1 `
  -Executable ./target/debug/anyremote-windows-input-broker.exe `
  -ExpectedSha256 '<本次构建的 64 位十六进制 SHA256>' `
  -Destination "$env:ProgramFiles\AnyRemote\InputBroker-20261029"
```

安装器锁定源文件、核对 hash，以保护 ACL 创建新目录和文件，再核对复制结果并写入 `installation.json`。普通用户只获得读取／执行权限；已有安装不会被接纳或覆盖。升级使用新的目录。该命令只安装文件，不启动助手、不注册服务或网络端点。

## 从普通终端启动

回到同一管理员账户的普通 Medium 终端。先生成一组新的私有调试身份；已有目录不会被覆盖：

```powershell
./scripts/Start-RemoteDebug.ps1 -Mode Identity -IdentityDirectory artifacts/high-input-identities

./target/debug/anyremote-windows-host.exe `
  --listen 127.0.0.1:47990 `
  --identity artifacts/high-input-identities/server.json `
  --desktop `
  --input-broker "$env:ProgramFiles\AnyRemote\InputBroker-20261029\anyremote-windows-input-broker.exe" `
  --software `
  --log-directory artifacts/high-input-host-logs
```

host 通过本机 `runas` 请求启动已安装助手，用户完成 UAC 后才继续核验对端及握手；成功前不开启远端网络入口。`Start-RemoteDebug.ps1 -Mode Host` 尚无 broker 参数，因此这里直接调用 exe。不要把 host 本身以管理员运行，也不要直接运行构建目录中的未安装助手。身份文件含私钥，应留在私有目录。

另一个普通终端启动调试客户端：

```powershell
./scripts/Start-RemoteDebug.ps1 -Mode Client -IdentityDirectory artifacts/high-input-identities -Software
```

客户端沿用现有 GUI 显示器列表与 JSON 编辑器。下面的命令可在 GUI 编辑器逐条发送；若要从终端 stdin 发送，在上述客户端启动命令中另加 `-Stdio`。该模式仍须保持 viewer 实际呈现画面。先 `list-displays`，将实际返回的当前 ID 填入 `desktop`，再 `focus`：

```json
{"id":1,"cmd":"list-displays"}
{"id":2,"cmd":"desktop","display_id":1}
{"id":3,"cmd":"focus"}
```

示例中的 `1` 不是固定显示器身份。输入仍须经过实际画面呈现、映射和 reset ACK 屏障。可在 host 终端输入 `quit` 或按 Ctrl+C 请求正常关闭；不要用结束进程代替清理验收。普通 APP／桌面操作与基础回归入口见 [远程调试](remote-debug.md)。

## 协调会话启动

协调入口先等待安装与 TermService 重载真正完成，再由 S 在原 Active／Unlocked console 上启动 Medium H。H 预先绑定监听地址，但尚不服务网络；端口冲突因此发生在 UAC 和输入 owner 创建之前。真实 UAC 同意后，H 认证 High bootstrap B 并报告 InputPrepared，B 此时没有输入 actor。S 在 provider／IDD 接管和远端连接 epoch 已确认后，落盘单向 activation intent 与受保护的 admission 记录，再发送一次 Activate。H 在真正写入 StartOwner 前重新检查 S、撤权、同一连接 epoch 和截止时间，然后完成原三记录、无 Job C 身份核验和 Hello。

安装等待为300秒，本机 consent／准备、provider 接管和 Ready 分别使用明确期限。H 的 Activate 上限为开始连接 bootstrap 前的 GetTickCount64 加140秒；B 在认证 H 后才开始155秒停驻期限，S 再取更短的剩余预算。活动通知和墙钟变化不会延长期限。InputPrepared 只给用户 signal 权限，Activate 只给 wait 权限。S 在受保护 run 根目录预先创建 `input-preparation.json`，始终通过拒绝 DELETE sharing 的原始句柄读取；H 只能写入既有文件，不能替换文件或修改 ACL。时间回执仍是不可信输入，只用于期限约束，不代替原生事件、精确进程或会话授权。

provider 在收到 Connect 之前仅等待该请求或 listener／manager 结束、Revoke、原始 S 进程退出，不再另设早于本机 UAC 准备预算的计时器。S 在准备期间同时监听 provider Failed／Done，并在记录接管意图前和实际发送前复核；意图一旦落盘就不因后续竞态撤回。OnConnected 之后的登录确认45秒和实际 Close 等待30秒保持独立。旧版本若已记录 Connect 意图却没有 Close 证明，不能根据进程消失或日志缺失补写 Complete；行政退注册也不替代原生 Close。

启动监督一直保留 S、B/C 和事件句柄，Hello 可能开始发送前就把通信任务及 owner 放入可收束的 slot。Runtime 完成全部初始化才取走它；所有 Runtime 退出先撤权再执行输入／文本／High 终结清理。失败的 H 在确认清理后保留 Control，等待 S 把 Cleaned 落盘并发送 Stop。S 等待合并 Cleaned 后才关闭 provider；未知 H 退出、未知 owner 创建或缺失终结证据仍为 Pending。私有配置和 journal 新字段必填，旧运行记录不自动迁移。

上述启动与正常归还契约已有 High03 联合原生证据，见下文；恢复／取消负例仍独立计数。`session-ancestry-01` 仅验证了真实 scheduled SYSTEM→公开 Session::launch Medium H→runas B→无 Job C 及正常退出；没有 provider、Hello 或输入，不能代替联合验收。

## 状态归属与清理

Medium host 验证远端授权、attachment、输入 epoch 和实际呈现映射，再发送有序的私有操作。High 助手保留自己的 `WindowTracker`、`DisplayTracker` 和唯一 `DesktopInputController`，独立验证真实显示器事实及原生目标。两侧 tracker ID 只用于各自关联，不能互相当作 Windows 身份。

一次只允许一个原生操作在途，未发送请求有界。Bind 成功后，host 还须重新验证授权和显示身份，才提交公共 attachment。请求保留原 RequestId／连接路由，终结回复只尝试一次；投递失败、超时或 EOF 后不重放输入、不自动重启助手，也不回退到 Medium 注入。无法确认操作结果时明确拒绝并省略未知状态，后续清理继续保持 Pending。

助手 supervisor 的生命周期长于视图。分离、断线或 APP ↔ 桌面切换先退休原控制器；只有得到真实清理完成才可开放下一控制器，即使旧账本当前为空或公共租约已显示 Available，也不能绕过退休。普通 release 可以在完成后保留绑定；在途操作期间的撤销保守地退休绑定。原生按键所有权仍唯一归属控制库，会话状态不复制另一份账本。

助手的原生线程持续泵消息并保留未完成的释放／取消义务。父进程退出或 IPC 断开触发撤销，不以 Drop、进程退出、消息投递成功或等待期限冒充清理完成；助手在 Pending 时可以继续独立存活。它不加入 kill-on-close Job，也不由 host 在清理超时后强杀。

正常 host Stop 同时等待输入／文本清理、经验证的助手 `Stopped` 终结通知，以及被保留的精确助手进程实际退出。没有建立过桌面绑定时也必须经过这个终结屏障。broker 的初始关闭观察预算为五秒；需要文本清理时整体预算为八秒。standalone 到期返回未确认结果；协调模式到期后继续保留同一个 Runtime、文本与 broker 证明通道，依靠原生事件接收迟到证明，不重置重试预算。只有全部清理完成才通知 Cleaned，并继续等待协调器 Stop；仅收到 `Stopped`、但原始 C 句柄仍存活不能完成。期限不能中断任意 APP 的原生处理。UAC 同意由本机用户决定；普通 bootstrap／owner 准备各有十五秒绝对期限，协调模式 B 的额外155秒停驻期限如上所述，不随 Ready 或每条消息重新计时。host 的 Hello／HelloAck 五秒上限还受剩余启动期限约束，普通操作和助手写出期限为五秒；这些期限用于故障处理，不用于积攒输入。

## 私有模块与复盘边界

| 模块 | 状态与职责 |
| --- | --- |
| host `broker_launch.rs` | 已安装映像、UAC、bootstrap／owner 身份链、原 bootstrap 退出屏障及跨 HelloAck 的启动撤销 |
| host `input_broker.rs` | 长期 supervisor、单操作关联、状态归约、终结／进程退出屏障 |
| host `runtime/high_input.rs` | 公共请求路由、待完成 Bind、回复及视图提交前复查 |
| host `attachment.rs` 与 `runtime/cleanup.rs` | 本地／broker 输入所有者、跨视图清理与关闭顺序 |
| helper `bootstrap.rs`、`protocol.rs`、`peer.rs`、`transport.rs` | 三条封闭启动消息、原输入协议、原生身份及不同 purpose 的有界本机通道 |
| helper `startup.rs`、`startup/` 与 `actor.rs` | 显式 bootstrap／owner 模式、一次固定同映像创建、Hello 前准入，以及原生控制器／消息泵／清理 |

共享的是私有协议源码和显式转换，不给 `anyremote-input` 增加序列化约束，不把提权策略放入公共控制库。状态归约与 IO 分开，以检查未知结果、重复／过期通知、队列溢出和退出屏障；本阶段不新增公共 API 或兼容层。

## 诊断与当前验证

host 的 `--log-directory` 保留结构化 stderr 事件：`input_broker_authenticated` 只在 HelloAck 与实际双端身份完全一致后记录；`input_broker_stopped` 只在终结通知验证后记录；`input_broker_shutdown_complete` 还要求精确助手进程已退出。事件关联进程强身份、notice／operation 序号和绑定清理阶段，不记录输入载荷。助手受保护日志另记录实际命名管道安全描述符、已成功写出的 HelloAck 与 Stopped，以及建立绑定和完成操作的计数。

截至 2026-10-29，本地最终聚合为 host 138 项单元测试、1 项启动集成测试和 helper 35 项测试通过；两个内部子进程入口保持 ignored。Rust 1.88 全 target 检查、两应用严格 Clippy 和工作区格式检查通过。最终检查与源码／产物对应关系见 `artifacts/windows-input-broker-20261029/bootstrap-final-source-build.json`；这不是已发布版本。该冻结快照的三个 SHA256 为：

| 产物 | SHA256 |
| --- | --- |
| `anyremote-windows-host.exe` | `D661EA62CA415F4743F21AC67C58E724C155ED4B2049BAA6F270C3E80C6768ED` |
| `anyremote-windows-input-broker.exe` | `BA8A43A287A8CF094DB8BF49E94D36B9A00480406968144B798F4194B004ADED` |
| `anyremote-debug-client.exe` | `022C0BE4C94A05F8CF60C7A52C63CC4E4B40709DF621C683DD41D73D4C42ED3E` |

实际 Claude 设计与实现英文审查已完成。实现审查未发现新的阻断级启动问题，但指出显式 Release 回复可能采用早于同一 drain 最新清理结果的快照；该 M1 已修复并纳入上述聚合检查。包含 M1、诊断修正和严格 bootstrap 日志判据的最终增量复审首轮遭遇 HTTP 429／配额限制，输入、输出 token 均为零，不构成实际审查结果。22:40（Asia/Shanghai）后唯一重试使用实际 `claude-opus-5-5`／firstParty、xhigh 完成，未发现 blocking／high／medium 问题；结果位于 `claude-review/bootstrap-final-delta/attempt-02/result.json`，SHA256 `48EE1054ADFAD5E32876884428D406EF1010C29261C880A260A8EBFE806CA59E`。复审的冻结输入早于后续握手／取消实测，其 pending 描述不能覆盖后来的实际证据；源码复审也不替代 native 验收。

当前启动链为 Medium H → 真实 runas High bootstrap B → 一次受保护同映像 owner C。B 始终不创建输入 actor，只接受 `StartOwner`、发送 `OwnerCreated` 并验证 `OwnerAdopted`。H 独立保留并核验 C 的映像、linked token／登录和原生无 Job 状态，完成 adoption 后观察原 B 句柄实际 exit 0，再等待 C Ready、核验最终管道 PID 并执行原 Hello。C 只依赖原 H／Revoke／固定准备期限，在 Hello 前复核无 Job。H 的安装 lease 和启动撤销 guard 保留至 HelloAck 与 supervisor 安装完成；B／C 的 Revoke 句柄只读。bootstrap 线上仍只有三条记录；协调器 InputPrepared 是独立事件。没有递归创建、降级注入或强杀路径。

该设计保留了先前反例的边界：无 Job 的 Explorer Medium worker 仍可能通过 runas 得到有 Job 的 High B；GUI、manifest 和 Shell 创建回调均未消除该现象。随后固定同映像 breakaway 与 Medium 独立查询探针通过，但任何直接 Job flags 或创建成功都不替代最终 C 的实际无 Job 检查。Job 的完整来源仍未由这些对照证明。

`handshake-06`（run `0208ba1a04f647ab87d80686c3afa21e`）已整体通过，`export/result.json` 与 `native-security.json` 均为 `passed=true`。它记录真实 UAC、H/B/C 身份链、B 实际退出先于 HelloAck 1、C 无 Job、双向 linked token／同一 WTS 登录、事件权限及 Medium mandatory label；零 Bind／零完成操作的 Stopped 3 后 H/C 均正常退出 0。管道策略来自 C 保留的 server handle 的原生描述符回执，外部只读 probe 不另连该单实例管道；错误 client/server 的原生负例仍是独立验收。成功归档 SHA256 为 `1EE23C701D091E9CD5EAE1153BCBEB3391981A828272D07325D846F3558248EA`，不含 TLS 私钥。

前一轮 `handshake-05` 的 mandatory-label 诊断失败已定位：原始描述符中确实有 Medium／No-Write-Up 的 ML ACE，但 `ConvertSecurityDescriptorToStringSecurityDescriptorW` 使用 `OWNER|GROUP|DACL|SACL`（`0x0F`）会在输出字符串时过滤该标签。独立本地原生对照同时检查 raw ACE、查询结果和转换结果，确认改用 `OWNER|GROUP|DACL|LABEL`（`0x17`）可保留 ML。修正仅改变产品诊断转换 flags 和探针读法，未改变对象创建 SDDL、原始权限或断言；`handshake-06` 使用修正后的冻结产物复验通过。原失败归档不改写为成功。

`startup-cancellation-01`（run `580950fa19014ea0b4180946ac542937`）也已通过。独立 ignored driver 按路径导入实际 `broker_launch`，在其返回后、发送任何 Hello 前丢弃实际 `ConnectedBroker`；原 Revoke 从未触发变为已触发，保留的 C 句柄观察到预期启动错误 exit 1，H 正常 exit 0。C 只有一个 pipe-created 记录，没有 HelloAck／Stopped；未创建 actor 的依据是实际源码的 Hello 准入与 driver 没有 Hello 写入，日志缺失只是佐证。归档 SHA256 为 `22AC9EB25A2D1FD9EA1E186F2A6209660678E9E8818BCD3DF350F9FB42A0885F`。此结果只覆盖 launch 返回／B 已退出后的取消窗口，**不覆盖 pending-UAC future drop 或 Hello 已开始后的取消**。

`high-input-01` 已建立一个真实 QUIC Desktop attachment 和同步呈现映射，但在第一条原生点击前读取 High fixture 的 `response-0002.json` 遭遇 `Get-Content` sharing violation；`samples`／`trials` 为空，整轮 `passed=false`。原 writer 已正确使用临时文件、flush、关闭写句柄后原子发布，不是半写 JSON。确定性本地复现保留 rename 的 DELETE 句柄，证实旧 reader 会失败，而 `FileShare.Read | FileShare.Delete` 一次读取成功；修正 reader 已通过 128 条并发发布 JSON、禁止覆盖及双发布者单赢家检查，仍须新的实机输入验收。

该失败运行的 H/C 已完成真实清理、Stopped 和实际 exit 0；两个 fixture 随后由各自精确 supervisor 正常关闭且 exit 0，独立收束归档 SHA256 `725CEFE9523F823D4D8FDFA6E344AD94DE228F46DB196F0772D09ECB4090B483`，明确保留 `acceptance_passed=false`。该次清理成功不证明其输入试验通过。

随后的 `high-input-02`（run `c51529992ed34f05b5411eef64359c81`）已取得 High→Medium→High 的真实指针／前台、精确 F24 DOWN/UP 和新增 decoded／presented 黑白像素证据。同一 attachment／epoch 的 Shift 持有跨越 High→Medium 前台切换，随后 Medium 收到 UP，最终物理状态为空。但整轮仍 `passed=false`：验收脚本要求 Detached 同步 Complete，实际回复为 Pending，尚未等待异步收束便报错；正在修正该判据。后续 H/C 的 Stopped 33、cleanup_complete 和实际 exit 0 不替代原客户端 detach 验收。归档 SHA256 `62FFA450A5B62BD073F45CD2DEE8516A279B396F21EEFF9ADBC402B2277123DC` 保持失败状态，所测目标实际收到输入与完整阶段验收是两个不同结论。

`high-input-03`（run `f8c7a69eb2d14988a3978deb303dca64`）使用相同冻结产品二进制和修正后的内外层验收脚本，整体 `passed=true`。High→Medium→High 的鼠标、六对 F24 及六组 decoded／presented 黑白像素通过；同一 attachment／epoch 的 Shift 在 High 按下、跨前台后在 Medium 释放。保留实际 Detached.Pending，随后收到新的 Lease Available，再用一次只读 Status 确认 attachments 为空且租约 Available；没有用重复 Release、重观测或重新绑定制造完成。唯一绑定退休后，Stopped 33 记录 29 次完成操作，client、H9424、C10456 和两个 fixture 均正常退出 0。归档 SHA256 `DF5BE82FE4487683363E600E8BA0BE80D80AA90F3EBEF665BFB2C3FAFF2CD990`，87 项允许列表文件不含 TLS 私钥。

`held-cleanup-01` 在断连前的持键检查失败；后续保留原断言的 `held-cleanup-02` 诊断回放明确了失败字段：同一 High fixture 已收到 Shift／左键 DOWN，High Full-token 观察者读到按下，而 Medium 观察者的两项 `GetAsyncKeyState` 均返回零；两边的 Default 桌面、前台／capture HWND 与窗口几何一致。返回零可能表示读取受限，不能当作物理释放证明，也不能据此单独确定 Windows 内部是哪项权限条件。两轮仍是失败，之后客户端 quit 带来的正常 UP／清理不算断连验收。第二轮诊断归档为 `76AA2C7ACB4AF5B61E8F4340E2F4A44E98360CDE500C2D9E30F74315B9E04388`，另存 fixture 正常退出归档 `59516FC50F9FF3813EFC0B555CA2D9B5DFC27588F26688F021F1BABEC0F88B7C`。

`held-cleanup-03` 已通过真实 DOWN 校准，并在请求 Disconnect 后观察到原生 UP、同一 High observer 状态清空；整轮仍失败在日志判据，尚未执行新客户端的 Status 检查。现有 debug-client 在 QUIC 主动 close 后才 abort／join 媒体任务，后者可能先输出一条 `media / id:0 / closed`，再输出匹配请求的 `disconnected / requested`；锁定 Quinn 中裸 `closed` 来自 LocallyClosed。旧判据拒绝了所有 error。原证据缺少 stdin 写入 QPC，不追认完成；归档 `065252615A52A64B86B3433C360DF69C5EB72042EC5A94516D60029A3A78576E` 与 fixture 正常退出归档 `40B082C9CE5E02FE3A39F298D85A3414E1C7EFEF9E3416A795F94FE306700DBD` 均保留。

独立 `negative-02`（run `a52dd72412c4465a81b2220e03dffaff`）的 13 项原生 peer／framing 检查（1 控制、12 负例）已整体通过，H6124／B9952／C4968 均正常退出 0。内容包括正确对端控制、错误 client／预期 server PID、重复实例、Medium 额外实例、零／过长帧、部分头／载荷 EOF、非法 JSON／字段／版本／零操作号。它使用与产品逐字节一致的私有模块快照，没有 actor、control、网络或输入 dispatcher；诊断 B 等待 C 退出，不替代产品 bootstrap 屏障或真实输入验收。51 项允许列表证据归档 SHA256 `59C30300C61A060FBBB84F6D53072D0DA1CA30355B4A57F09E62C17B3E6758A2`，不含私钥。

前一轮 `negative-01` 的重复实例确实被拒绝，但测试错误地只接受 Access Denied；实际返回 Pipe Busy。本机 max1／max2 与 FIRST 开／关的原生对照证明容量限制与 FIRST 规则同时存在，不能推断单一规则或错误优先级。新断言仅接纳明确 exclusive-create 阶段的错误 5／231，并要求数值一致和原实例随后接收认证控制帧；Medium 额外实例仍严格要求错误 5。旧整轮失败保留，归档 `F2EFC6FDA992B532A04A2924CCB6A9E79F2E42192854266240D593D5EFD05E04`；未改产品管道策略。

2026-10-30（Asia/Shanghai）的 `held-cleanup-04`（run `f632493d0abf4d2781c92c34fd4099b6`）在同一冻结产品上整体通过。真实 controller ACK、原生 DOWN 与同一精确 High Full observer 的按下快照构成正向校准；仅发送实际 Disconnect 后，得到原生 Shift／Left UP 和该 observer 的释放快照。独立 Medium 观察者继续核对窗口／几何，零按键值不作释放证明。完整日志证明边界内只有两条 DOWN，没有 Release、额外 UP、reset、失焦事件或重绑。新 Medium 客户端以新 connection 连接同一 host session，实际 Status 确认空 attachment／Available。原客户端、观察客户端、H10440／C6176 和两个 fixture 均正常 exit0；Stopped13、8完成操作、唯一绑定退休。56文件归档 SHA256 `1ADAEB6E2353D8CE7EF803ECD40338E4041F6F4CFBD6182068545CA51A523F86`，不含私钥。新脚本保存实际 stdin 写入边界，仅允许该边界至匹配 requested 回执间至多一条精确本地媒体关闭通知；本成功运行实际没有这条通知，旧 held03 保持失败。

`held-release-02`（run `b9c96b4b6cda4a709dd77b23a64ca357`）于 2026-10-30（Asia/Shanghai）整体通过。host／helper 沿用上述冻结二进制，debug-client 增加关联请求 ID 的 `release` 命令，debug exe SHA256 `61C9E82E8ECF669AACAEF0E45575D6C6F5FCCD5F3445E040B94E37AF102702F2`。单次 Release 的原始结果为 Rejected/CleanupPending，随后实际 InputState Complete、Lease Available 和同 attachment Status 成立；同一 Full High observer 观察 Shift／Left 的原生 UP 与物理清空。唯一 reset／呈现屏障后先消费旧 UP，再完成实际 F24 DOWN／UP；旧 UP 没有重发到服务端。同一连接／attachment／helper binding 保持，最后正常 Detach、空 Status 与 Available，Stopped17 记录12次操作、唯一绑定退休；client、H2076／C5044 和两个 fixture 正常 exit0。59文件允许列表归档 SHA256 `7E7C7A9ECBA9C5A6B5919FF3625C32E25F2830CD598274F8C81FDED5A68CA315`，不含私钥。

实际 Claude Release 复审指出旧 run02 没有紧邻 Release 的新事件标记，Shift UP 相对 write 的时间只能推断。独立 v3 的 `held-release-03`（run `8eca59fe36df40eebb3601650aafaf91`）在同一冻结后端上重新通过：真实 Shift DOWN count5、Left DOWN count7，紧邻 SendRelease 的新 mark7；两项 UP 为8／9。Release id16／wire22 原始 Pending→Complete／Available，同一 attachment／连接在 epoch6 后消费旧 UP 并完成 F24 pair。client、H10880／C5064 和两 fixture 正常 exit0。59文件归档 SHA256 `516E9DCC99983BB34B9D2E44DC7E40CDA8A0DBE23714990B1BF8E67348147D17`，独立审计 `66BEB481D769E269F7AD2DABD57FA0774C99BD5604420F95F26ED33C53F979BF`。原生事件没有时间戳，新 mark 不消除读取快照到 stdin write 之间的短窗口，因此不声称严格 post-write 时间证明。

此前 `held-release-01` 在新 F24 被客户端正确忽略处失败：脚本尚未消费旧 Shift UP，reset 按设计保留 physical held-key blocker。修正后的独立 v2 模板调整动作顺序，未放宽 Accepted 或原生事件要求；旧轮及超时保留 fixture 的记录保持失败，后续独立普通窗口关闭只负责收尾。原生 Release 的立即 Complete 分支、High OLE，以及 pending-UAC／Hello 已开始后的取消仍待独立覆盖。上述 13 项检查也不覆盖其他登录、Low／AppContainer、产品 Hello nonce 或状态化操作序号的原生负例。既有 [普通桌面 OLE 验收](remote-debug.md#桌面-ole-验证记录2026-10-29) 和 [协调器接管／归还验收](windows-session.md#验收) 不替代这些剩余证明，也不能将固定 fixture 的结果扩展为任意 High APP、High TSF 或安全桌面支持。当前生命周期、传输和状态归约已有独立模块，后续能力仍需独立实现与验收。

`held-focus-01`（run `ab6c5cc97ee342d183690125b12a953b`）在同一冻结后端上完成真实客户端失焦验收。客户端自身 State 按钮把焦点从 viewer surface 移走，实际 focus=false 后唯一原生 id0 Release wire23 得到 Pending，再收到 Complete／Available；同一 High Full observer 记录校准后的物理清空，fixture 收到 Shift／Left UP。同 attachment1／connection1 在 reset epoch6、旧 UP 本地消费后完成真实 F24 DOWN／UP。H6216／C7240、client 与两个 fixture 均正常 exit0，Stopped17、12操作、唯一 binding 退休。62文件允许列表归档 SHA256 `C228A91EC940FB169BD6DBCA5F6F4EAD735416BF97FACA19762DABDF6605F8A5`，root 独立核对原始日志／观察／退出与全部 hashes 的审计 SHA256 `0D84C92F4C6ADCC22F6EEBB97914F23083B77818C0015E81CE0D9AB03B139820`。前后 GUI-thread 快照证明实际 focus 变化，但不排除按钮处理内部短暂 capture 变化；本结果不扩展为协调 High、安全桌面或任意 High APP 支持。

实验期间 AppSandbox daemon 40180 曾意外退出，用户确认未手动关闭，根因仍未知。只读追踪确认旧启动脚本仅终止另一个经身份核验的 GUI，随后才创建 40180；消失前所查测试调用也没有终止该 daemon。已知 VM 画面从 12:11:59Z 成功到 12:23:24Z 连接失败，这只是失联观察区间，不是精确退出时间。旧进程没有保留退出码或当时的 Job／祖先 Job 证据，现有日志不能排除所有外部触发者。来源与置信边界保存在 `artifacts/windows-input-broker-20261029/host-daemon-loss/daemon-investigation.json`。`ShouldTerminateOnLastHandleClosed=true` 只解释 daemon 退出后实验 VM 消失的后果；恢复原 VM 和新增退出码监督均不等于根因已修复。

2026-10-30 的协调 `Medium03`／`High03` 使用同一冻结 build04，五应用347项测试、严格 Clippy、Rust1.88 与 fmt通过。两轮各自完成九项真实 APP／桌面检查、持Shift归还、正式 Return／Stop、同一原生 APP／token／双窗口跨停止保留，再以两次普通 WM_CLOSE 正常退出；provider实际 Close、原始协调进程exit0、卸载和原console恢复齐全。High03 的本机真实 UAC 提示被刻意延迟，provider 同一 guest 时钟从 Controller.Waiting 到 OnConnected.Begin 相隔112.404秒，覆盖旧45秒超时；H4544→B5952→唯一无Job C8856、绑定的 InputPrepared／Activate、HelloAck、Stopped 和实际 C 退出均有证据。产品未提供 C／H 独立 exit-code，不能额外声称其 exit0。Medium03归档 `B70FA1C67E6082B17E361FE382E5033C7EA8648751B383754615B66D09C7E627`，High03归档 `82211D66B6568CFC96E1554676C10FC1A005E55D7A061254AA1149D1471BCCCF`；均为原VM、软件媒体与QUIC回环，测试目标仍是Medium fixture，不替代协调模式对High目标、High OLE或跨机验收。

旧High02保留失败：真实consent前provider45秒超时，后续Connect没有原生Close，journal保持Pending；行政卸载和下一轮观察旧TermService进程实际退出均不补造Close。修正preConnect为事件驱动，不改OnConnected后45秒及Close30秒。实际Claude Opus5.5/xhigh的设计、实现、清理与preConnect增量审查完成，最后两轮无blocking／high／medium；后续可改进更早Revoke与post-persist故障注入测试，worker未启动或服务异常退出的未知结果仍保守Pending，不扩大现有公共API。

同一build04的 `High04`／run `E76580FF-A3C3-4116-A8F0-DD0B5804D997` 已完成独立端口冲突负例：固定SYSTEM fixture独占UDP回环47990，H12372实际bind返回10048；失败发生在runas／InputPrepared／providerConnect之前，没有创建High owner。保留的原S1668句柄观察exit1，原journal为Pending、agent_cleaned=true、provider_requested=false、provider_done=false，准备文件为空。保持端口占用期间执行一次正式Recover，原run进入Complete、console_restored=true，provider两字段仍false；这一路从未请求Connect，不需要伪造Close。正式卸载和原登录核对后，holder8404仅经其受保护event正常释放，原句柄exit0。50文件允许列表归档 `7BB87F2A3A654311BEFC93AFF668D4DB044ECF10FB4A5EDE40693A8612DA7D34`；原Start始终保留失败。这仅覆盖早期bind失败恢复，不扩展为pending-UAC取消、Hello后的启动失败或运行中的High恢复。
