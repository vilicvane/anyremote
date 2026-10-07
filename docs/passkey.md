# Windows 系统 Passkey 转发

这里的 Host 是运行 AnyRemote 客户端的电脑，远端是运行 APP 的 VM。
客户端已接入系统 WebAuthn 通道；远端 APP 和浏览器不需要安装扩展。
私钥由 Host 的认证器保管，AnyRemote 传递请求和认证结果。

2026-10-07 已通过 1Password 的真实端到端验收：无扩展的远端 Edge 发起请求，
经 AnyRemote QUIC 通道转发到 Host，由签名客户端调用系统认证器；用户确认
创建、使用均成功，测试页签名验证通过。临时证书清理和 VM 会话恢复均已核验。
正式客户端仍需采用可信代码签名部署。

验收发现，Host 原生调用程序的签名信任会影响 1Password 是否出现在系统
选择器中。2026-10-07 对同一个测试 EXE/DLL、同一普通用户 PowerShell、相同
请求参数进行对照：签名受当前用户信任时显示 1Password，移除该信任后不再显示。
临时证书已由用户终端确认移除。该对照验证了这台 Host 上的选择器行为。

## 签名客户端验收

`New-LabSignedClient.ps1 -Record <已准备的演示记录> -Out <新目录>` 为当前客户端
生成独立签名副本，记录二进制及公开证书的哈希，随后删除临时签名私钥。它不安装
信任证书。副本位于公共文档目录下的独立目录，系统服务可以读取，普通其他用户
不能修改；原构建产物保持不变。证书只用于代码签名，一天后到期。

由用户从开始菜单打开 PowerShell，再运行
`Show-LabSignedClient.ps1 -Record <签名记录> -Frameless -Exchange`。脚本只临时
信任记录中匹配哈希、指纹和主题的证书，关闭并重开证书库确认后，验证客户端签名
再启动。`LabVisibleClient.ps1` 对声明了签名的记录也会检查信任，避免误用未受信任
的启动路径造成提供器再次消失。它不会替未签名的普通演示自动安装证书。

默认验收期为十分钟，可用 `-Minutes` 在 1–20 分钟内指定。等待使用进程退出事件；
关闭客户端或到期后先退出客户端，再移除本次证书，用新证书库句柄和独立 certutil
确认清理，最后恢复 VM 会话。VM 管理不可用不会跳过证书清理。测试期间应保持
PowerShell 打开；若终端被强制结束，重新运行同一命令并添加 `-CleanupOnly`，
从相同用户环境清理。代码签名和证书生命周期是验收脚本职责，不进入产品认证流程。

2026-10-07 已生成新版客户端的签名副本，并用实际 QUIC 会话验证原生及无扩展
Edge 的能力、创建、签名请求往返。自动测试在调用 Host 认证器前明确拒绝请求，
没有创建真实凭据。19:21 用户运行签名客户端后，确认 1Password 已出现在系统
选择器中，但选择保存后出现 Windows Security 的保存失败提示，当时尚未通过真实验收。
证据位于 `artifacts/passkey-signed-client-20261007/relay-validation`，签名记录为
`signed/run.json`。本次还按原实验 manifest 恢复了 VM 停机遗留的会话接管注册及
RDP 策略，再建立新会话；恢复证据为同目录的 `recovery-baseline.json`。

19:34 用户在 Host 独立 Edge 配置中禁用扩展，使用同一测试页直接调用本机系统
认证，也复现保存失败。两次 WebAuthN 事件均在 `PerformPluginUv` 操作中返回
`0x8009000D / NTE_NO_KEY`（密钥不存在），操作类型为 1，即执行插件用户验证；
约三毫秒即失败。用户随后在同一本机 Edge 页选择 Windows Hello，确认创建和使用
均成功。19:40 只读调用 `WebAuthNPluginGetAuthenticatorState` 返回启用状态，
而 `WebAuthNPluginGetUserVerificationPublicKey` 返回同一个 `NTE_NO_KEY`，长度为 0。
因此这次保存失败可在 Host 的 1Password 系统集成中独立复现；Windows Hello 自身
已通过对照。用户在 1Password 的 Autofill 中关闭并重新开启 Show passkey suggestions，
随后本机 Edge 创建、使用均成功。19:44 同一只读公钥查询由 `NTE_NO_KEY` 变为
`S_OK`，返回长度 104；没有输出或保存公钥内容。恢复前后的 API 状态和实际认证
结果共同确认了 1Password 的用户验证密钥关联问题；该状态最初如何形成尚不清楚。
没有重置 Hello、TPM 或修改长期信任。
19:32 签名验收期限结束，用户终端记录证书清理成功（新句柄匹配数 0，独立
certutil 返回 `NTE_NOT_FOUND`）且 VM 会话恢复成功。

证据为同目录的 `native-failure-events-final.json`、`host-edge-failure-events.json`、
`plugin-uv-operation-types.json`、`plugin-uv-key-state.json`、`plugin-uv-key-state-after.json` 和
`signed/trust-lifecycle-*.json`。事件摘录只保留
错误码、操作类型和时间，不记录认证请求、凭据或签名内容。

19:50–19:51 用户通过恢复后的远端会话完成 1Password 创建、使用，并确认签名
验证通过。客户端 trace 中请求 5（create）和 13（get）均完成原生调用，没有
`system_native_error`；调用发生在 Host 控制台会话 6。用户关闭客户端后，生命周期
记录显示 `deadline_expired=false`、`cleanup_confirmed=true`、`postcheck_count=0`、
`postcheck_exit=NTE_NOT_FOUND`、`session_restored=true`，且客户端进程已退出。
这是本机 1Password 系统提供器参与的远端端到端验收，不依赖浏览器扩展或外层
RDP 认证重定向。测试凭据的创建和签名成功由用户实际页面结果确认；日志提供
调用及清理的佐证。记录位于 `artifacts/passkey-signed-client-20261007/acceptance-retry`。

## 工作路径

远端 APP → Windows WebAuthn API → `WebAuthN_Channel` → AnyRemote 会话
provider → 与图像连接配对的 QUIC 辅助流或 Hyper-V Socket → Host Windows WebAuthn API。

`IWRdsProtocolConnection::CreateVirtualChannel` 返回可供 WTS 使用的异步管道
句柄。provider 核对管道的会话 ID 和所有者 SID；管道仅允许当前用户、SYSTEM
和承载 provider 的 Network Service，拒绝网络连接。与客户端的连接仍需当前
图像会话的 token 和 nonce，不接受另一个会话的认证通道。

请求采用微软公开的 MS-RDPEWA 格式。`src/rdpewa.rs` 保留原始
`clientDataJSON`，核对其 SHA-256 与 CTAP 请求中的哈希一致，再转交 Windows。
返回的 authenticator data、签名和 attestation 不重新生成。这里没有引入 mstsc，
图像、声音、输入仍走 AnyRemote 的传输。

代码位于 `crates/virtual-channel`、`src/system_passkey.rs`、`src/rdpewa.rs`
和 `src/passkey.rs`。APP 应用协议为 **v31**，服务端和客户端需一起部署；provider 的原生管道格式未因 QUIC/剪贴板接入改变。
旧 Edge 扩展、native messaging bridge 和 `Test-LabPasskeyRelay.ps1` 只保留为
历史诊断代码，不再是测试客户端的默认入口，也没有自动回退到扩展的逻辑。

## 本轮覆盖范围

| 能力 | 当前实现 |
| --- | --- |
| 系统 WebAuthn 能力查询、创建凭据、获取签名 | 接入 Host Windows API；原生程序和无扩展 Edge 的请求往返已实测 |
| 原始 clientDataJSON、RP、算法、用户 ID、allow/exclude 列表 | 保留并传递；数据和字段数量有边界检查 |
| 用户验证、认证器类型、attestation、resident key、credProtect | 转换成对应 Windows 选项；credProtect 的调用方强制策略仍由远端 Windows 检查返回结果 |
| 取消、超时、断线 | 按取消 ID 关联本次调用；关闭通道或会话时取消 Host 操作；实际认证窗口取消还需手动实测 |
| Windows Hello、已注册到 Windows 的密码管理器 | 使用 Host 系统选择器，具体提供器仍需逐个验收 |
| 只存在于 Host 浏览器扩展中的密码管理器 | 不会自动出现在系统选择器中，需要另一个 Host 后端 |
| PRF/hmac-secret、largeBlob、支付扩展、凭据元数据枚举 | 尚未实现；不支持的请求返回错误，不伪造结果 |
| 自己直接使用 USB/HID CTAP 的 APP、SSH FIDO、智能卡、Windows 登录 | 不属于该系统 API 的覆盖范围 |

因此，“系统入口”意味着调用 Windows WebAuthn 的 APP 无需逐个改造，并不等于
所有凭据协议、WebAuthn 扩展或密码管理器已全部支持。当前测试系统为 Windows 11
build 26300。微软对这套会话 provider 接口的正式支持声明仍是 Windows Server；
普通 Windows 10/11 的版本兼容性需要另行验证。

## 通道生命周期

Windows 会并发打开短暂的能力、元数据、取消和认证通道。管道忙时使用
`WaitNamedPipeW` 等待就绪，设 5 秒失败截止时间；没有周期轮询。对接收前就
关闭的通道，只回收该实例，不关闭整个转发连接。

每个通道使用不重复的 ID 和严格递增的请求序号。已关闭通道的延迟响应被丢弃，
不会交给后续请求。最多保留 16 个活动通道；Close 与后续 Open 的发布有序，
不让短暂并发越过客户端的容量限制。一次只打开一个实际认证事务，其余返回忙。
异步管道 I/O 在取消后先排空，再释放缓冲区和 OVERLAPPED。

认证取消通常由事件触发。Windows 在原生操作尚未开始时可能把取消调用视为
无操作，因此仅在已经收到取消信号后，每 10ms 重试取消，直至原生调用结束。
这是防止取消竞争留下认证窗口所需的例外，不参与画面或输入的调度。

## 自动验证和用户验收

`examples/system_webauthn_probe.rs` 直接调用 Windows API，不依赖浏览器。
`--exercise-get` 和 `--exercise-create` 仅供 Host 启用
`--passkey-capabilities-only` 时使用：该开关在进入认证器之前返回明确拒绝，
自动测试不会创建凭据或批准登录。原生调用使用有效的窗口句柄。

`scripts/Test-LabSystemPasskeyRelay.ps1` 在 Host 隐藏桌面运行客户端，验证
能力查询、原生创建/认证、无扩展 Edge 创建/认证和浏览器预先取消，并检查
Host 日志确认请求确实到达。它会关闭自己启动的隐藏客户端，保留准备好的 VM
会话，便于之后显示正常客户端。不能只凭浏览器的 NotAllowedError 判定成功。

2026-10-05 的 `artifacts/passkey-20261005/system-browser-final/result.json`
记录了原生创建和认证均获得 Host 的预期拒绝码、无扩展 Edge 请求往返成功；
此前同一会话的客户端关闭后重连也已实测。自动验证不是实际签名成功的证明。

2026-10-06 追加真实 QUIC 弱网测试：每方向 60±20 ms、1% 丢包、8 Mbps，
原生 APP 和无扩展 Edge 的能力查询、创建/认证请求均到达 Host 的测试拦截器。
原生三个调用合计约 2.03 秒。代理实测上行丢 12 包、下行丢 28 包，零队列丢包。
配对确认修复后，另以 20±5 ms、0.1% 丢包、20 Mbps 重跑通过。
证据是 `artifacts/network-multiwindow-20261006/passkey60` 与 `passkey-final`。
实际 Windows Hello/密码管理器创建、签名、认证 UI 取消及进行中断线，仍需用户
完成认证器交互；本轮没有把拦截器拒绝当成这些行为已通过。

单元测试覆盖原始签名数据不被改变、CBOR 重复键/尾随数据/错误哈希拒绝、注册
选项和响应、通道重放/关闭、并发管道连接、会话和所有者隔离、大消息双向收发、
未完成 I/O 取消排空，以及认证开始前的取消竞争。客户端 122 项、服务端 98 项、
provider 9 项、虚拟通道 1 项测试通过。

手动验收使用完整 Edge 中的 localhost 测试页：

1. 点击“创建测试 Passkey”，在 **Host** 的系统窗口选择认证器并确认。
2. 页面显示创建成功后，点击“使用测试 Passkey”，再次完成 Host 认证。
3. 页面应显示“签名验证通过”。页面实际核对来源、挑战值、RP 哈希、签名和
   UP/UV 标志；这才是成功认证的验收标准。

页面只在内存中保存公钥，刷新后需重新创建。测试 Passkey 会留在所选认证器中，
可由用户在密码管理器里删除。实际签名、用户取消、认证过程中断线及不同密码
管理器的结果应按实测记录，不能用自动拒绝测试代替。

### 2026-10-06 验收修正

首次人工验收只出现手机/安全密钥。Host 的只读认证器查询确认 Windows Hello
可用，系统已注册 1Password，但当时报告 1Password 已锁定。原测试页只提供
ES256（-7），漏掉 Windows 平台认证器需要兼容的 RS256（-257）；现同时提供
两种算法，并按返回的算法导入公钥、验证签名。转发层不扩展实际 APP 的算法
列表，也不改变它要求的认证器类型。

`node --test tests/passkey-fixture.test.mjs` 使用生成的测试密钥，验证两种算法的
创建/签名，以及签名和挑战值被篡改时的拒绝。它不访问实际认证器，不代替
Windows Hello 和 1Password 的人工创建、签名验收。新版客户端记录操作类型、
认证器筛选、用户验证要求和 HRESULT，不记录用户信息、挑战值或凭据 ID。

同次验收的文字锯齿来自远端会话：用户配置启用字体平滑，但实际 SPI 查询为
关闭。provider 现在在初始连接设置及 `GetClientData` 两处声明字体平滑能力；
仅修改初始连接设置不足以生效。重连实测 `SPI_GETFONTSMOOTHING=1`、
`SPI_GETFONTSMOOTHINGTYPE=2`，原 HKCU 偏好未改动。证据在
`artifacts/passkey-font-20261006`。

随后用户确认 Windows Hello 和 1Password 均已出现，但创建后浏览器报
`NotAllowedError`。Host 两次原生创建成功返回；远端 WebAuthN 事件 1100 则在
`CtapCborDecodeDeviceResponseInfo` 报 CBOR 错误 259，最终 HRESULT 为
`0x8007070C`。原因是成功响应的字段大小写和嵌套层级不符合实际协议：外层
必须为小写 `status`、`response`，提供器类型、UV、resident key 等信息必须在
`deviceInfo` 内。此前按规范摘要表实现，未核对其完整报文示例，自动拒绝测试
也没有覆盖成功返回路径。现在按 MS-RDPEWA 4.4.1.2 / 4.4.2.2 的报文修正。

新增 `system_webauthn_response_probe` 在专用 VM 的远程会话中，直接通过
Windows WebAuthn API 和会话通道送入合成响应，验证系统真实解码器能够接受
ES256/RS256 的创建及签名响应，并核对原始 authenticator data、client data 和
签名未变。四项通过，证据为 `artifacts/passkey-response-20261006/native-result.json`。
探针只接受自身窗口和 `anyremote.test`，不调用真实认证器、不保存凭据；它
验证响应解析，不把合成签名当成真实认证成功。随后用户确认实际操作成功；
远端 Edge 捕获中也出现 `AnyRemote Passkey VERIFIED` 标签。本次没有记录用户
选用的是 Windows Hello 还是 1Password，因此不把两种认证器分别标记为已验收。

2026-10-07 回查 Host 系统事件后，进一步确认上述 21:58 的成功创建和签名经过了
外层 RDP：Host 记录的是 WebAuthN 1050/1052 远程 RPC 调用及成功结果。该结果证明
嵌套转发可以成功，不能作为 Host 本机 Windows Hello 或 1Password 分别通过的证据。
Host 系统选择器的最终认证设备可能是连接 Host 的 RDP 客户端。

同日回到 Host 控制台后，请求仍到达本机 API，但用户只看到手机和安全密钥。
本机直接调用的对照程序也如此；将 resident key 从 required 改为 preferred、将
创建选项结构从 v4 改为 v7 均没有恢复选项。用户随后开启 Windows 的
“Save passkeys to this Windows device”，确认本机选项重新出现。因此这一项已定位
到 Host 的保存偏好，而非 AnyRemote 未转发请求；这里只确认选项恢复，未追加真实签名验收。

1Password 的系统注册及应用内 Show passkey suggestions 均已确认开启，安装包是
MSIX 8.12.38.34，公开能力支持 ES256 和 discoverable credentials。用户解锁后仍
未看到它。`WebAuthNGetAuthenticatorList` 仍报告 locked，但微软对此字段的说明是
凭据缓存可能未更新，不能据此断言它导致创建选项被隐藏。

13:12 使用下述独立 Edge 对照页后，用户确认系统选择器中出现了 1Password，随后取消。
Host 事件确认请求来自 `msedge.exe`，没有经过 AnyRemote；此时认证器查询仍报告
1Password locked，因此不能把这个标志作为创建选项是否可见的判断依据。该对照只
证明本机 Edge 的系统选择器可见，不是创建或签名通过。AnyRemote 原生调用的差异仍待定位。

随后追加了三组人工对照，均由用户取消，均未显示 1Password：当前 v4 调用；
只将创建选项结构升到 v8；v4 下改为 preferred resident key，分别保留和去掉
credProtect。因此上述单项变更均没有解决问题，正式客户端没有因此升级结构版本。
两条调用路径的系统事件都成功枚举到已启用的 1Password；枚举成功仍不等于
选择器会展示它。当前进程为普通权限、非 AppContainer、非受限令牌，所属 Job
也没有 UI 限制。未修改系统设置、提供器注册或证书信任。

16:13 又将 v8、preferred resident key、不带 credProtect 合并进行对照，用户仍未看到
1Password，随后取消。系统记录中，Edge 和这次原生请求的 attachment、resident key、
UV、算法及扩展策略一致；两者均成功枚举已启用的 1Password。上述参数组合也没有
解决选择器差异，不能把任一参数改动标记为修复。

16:30 使用同一个 Rust DLL，在独立 EXE 和 PowerShell 7 进程内运行同一入口；
两者使用相同的 v4 创建参数、preferred resident key、不带 credProtect，且认证线程
均显式初始化 COM MTA。用户确认 PowerShell 中出现 1Password。第一次独立 EXE
的窗口在用户观察前超时，因此该次没有人工结论；16:32 延长观察时间后重测，用户
确认独立 EXE 仍未显示 1Password。两次有效观察均在控制台会话 6，用户随后取消，
没有创建凭据。这将差异缩小到调用进程环境，尚不能单独归因为签名。

系统事件将 PowerShell 识别为 `pwsh.exe` / Microsoft Corporation，而独立 EXE 的
发布者为空，读取文件信息还出现 `NoImpersonateGetInfo / 0x80070005`。读取权限和
签名身份仍需区分；PowerShell 仅作为诊断宿主，不是已接入的产品认证后端。

16:36 将同一未签名 EXE/DLL 复制到系统服务可读的公共临时目录，并核对文件哈希。
读取文件信息的 `0x80070005` 消失，但用户仍未看到 1Password，发布者仍为空。
16:42 再给临时 EXE 添加仅用于本次诊断的自签名，未加入信任；签名校验返回不受信任，
用户仍未看到 1Password。证书只包含代码签名用途，签名后已删除其私钥。这两项
分别排除了目录读取错误，以及仅添加未经信任的签名便能解决问题的假设。

随后用户授权了仅限当前用户、最长四分钟的临时证书信任对照。该对照没有进入
认证阶段，不能计入提供器结果：PowerShell 导入/清理接口先出现 `UI is not allowed`；
清理改用 Windows `certutil` 后，Codex 启动的进程未再读到测试证书；这不足以确认
用户真实信任库已清理，见下述独立终端对照。签名后私钥已执行删除。独立重试中，
`certutil -user -addstore Root` 返回成功，但立即读取同一 SHA-1 返回 `NTE_NOT_FOUND`，
注册表中也没有该证书，独立 SDK SignTool 验证仍为不受信任。交互式 PowerShell
导入同一证书返回 `0x80092004`。这一证书导入异常尚未解释，未扩大到机器信任库，
也未修改信任策略。相关日志为 `trust-diagnostic.json`、`trust-force-diagnostic.json`
及 `caller-interactive-trusted-lifecycle.json`。后续须先获得有效的签名对照，才能判断
是否需要受信任的调用程序签名；现阶段不能把签名要求当成已确认的根因。

17:23–17:25 直接使用 Windows 证书接口追加对照：加入 Root 后，同一句柄能读到
证书，关闭并重开后读不到；显式 `CertControlStore(COMMIT)` 返回成功也不改变结果。
同一公开证书在 CurrentUser My 中则可以关闭后重新读取，随后已移除该控制项。
这说明证书文件可以解析、写入，但还不能解释 Root 的访问差异。

随后用户从 Windows 开始菜单独立打开 PowerShell，运行同一脚本时触发了
`Pre-existing trust; stop`：该进程能读到我们这张测试证书，Codex 工具进程却读不到。
因此此前“证书不存在”的判断只能描述工具进程所见，不能作为系统清理完成的证据。
人工脚本只复用 DER 和指纹均匹配的本次测试证书，记录调用身份，在签名验证
通过后运行原生选择器，并在同一用户终端中删除证书、用新句柄及独立 certutil 复查。

17:42 用户终端的 SDK SignTool 验证返回成功，用户确认原生程序显示 1Password。
随后取消，没有创建凭据；清理返回成功，新 X509Store 句柄的匹配数为 0，独立
certutil 返回 `NTE_NOT_FOUND`，脚本记录 `cleanupConfirmed=true`。
17:45 在同一个用户终端中再次运行完全相同的 EXE/DLL，不安装或修改证书。
此时 SDK 验证明确返回不受信任的证书链，用户确认 1Password 不再显示，随后取消。
两次均为会话 6、相同用户 SID、同一程序路径及文件哈希、v4 / preferred /
无 credProtect；因而该对照验证了本机签名信任对选择器的影响，而非请求参数变化。
用户终端为普通权限的 Microsoft Store PowerShell 7.6.6。

证据为 `certificate-manual-result.json`、`certificate-manual-signature.log`、
`certificate-manual-cleanup.log`、`certificate-manual-postcheck.log`，以及
`certificate-manual-untrusted-result.json` 和对应的签名、选择器结果日志。
WebAuthN 事件在成功展示时仍未填入 ImagePublisher，不能用该事件字段是否为空
单独判断系统选择器可用性。Codex 工具进程与用户终端的 Root 访问差异尚未解释；
后续证书安装和清理必须在实际用户调用环境验证，不能依赖工具进程的一侧结果。
正式客户端未在本轮重新签名或部署，也没有修改 Host 的长期信任策略。

对照还发现一个独立的转发错误：Windows 的 `bPreferResidentKey` 优先于
`bRequireResidentKey`，实际 Edge preferred 请求中两个标志都可以为 true。
原转换顺序会把这种请求加强为 required，现已修正，并用六种标志组合验证优先级及
CTAP 回退，同时检查 credProtect 和原始 client data 保持一致。这个语义修正
不能作为 1Password 选择器问题已修复的证据。

客户端日志现在记录实际调用时的会话协议（控制台 0、RDP 2）、控制台会话 ID、
算法编号和 credProtect 策略。只记录有限的标量，不输出用户、挑战值、凭据 ID 或签名。
诊断证据保存在 `artifacts/passkey-regression-20261007`。

需要排除 AnyRemote 调用代码时，可手动运行：

```powershell
node ./scripts/show-host-passkey-comparison.mjs
```

它在 Host 使用独立 Edge 配置、禁用浏览器扩展，并以 loopback 提供相同测试页；
关闭对照 Edge 后服务退出。点击创建查看提供器后取消即可，不需要保存测试凭据。
这个入口仅用于对照，不是转发后端，也不会自动触发认证。
需要对照实际创建及签名时，加 `--complete`；页面会提示用户手动完成这两步，
localhost 测试凭据会保存在所选认证器中。

`examples/passkey_selector_probe.rs` 则复用 `src/passkey.rs` 的当前原生调用，供手动
比较同一台 Host、同一系统状态下的选择器。默认参数对应转发后的 required resident
key；可加 `--cred-protect 2` 对齐浏览器请求。它使用合成 localhost 数据，查看列表后
取消即可，不记录凭据响应；60 秒取消截止时间仅用于约束手动诊断。

继续检查文字锯齿时，实际 SPI 已为 1/2，但旧 Edge 进程仍输出没有平滑的文字。
WGC 原始 PNG 中，纯文字区域仅有文字和背景两种颜色；编码尚未参与。
广播 `WM_SETTINGCHANGE / SPI_SETFONTSMOOTHING` 后仍如此。保持 profile、恢复
标签页，重启这个旧测试进程后，网页标题区域有 163 种颜色，标签文字 71 种，
地址栏 808 种，原始画面恢复灰阶/子像素过渡。前后页面布局不同，颜色数量用于
判断有无平滑边缘，不作为画质评分。证据在 `artifacts/font-cache-network-20261006`
及 `artifacts/lab-vm/exchange/files/font-*-20261006.png`。

因此连接能力修正需要在 APP 首次绘制前生效；更新客户端或只确认 SPI 值，
不能证明已经运行的 APP 清掉了字体缓存。Chromium 的
[缓存实现](https://raw.githubusercontent.com/chromium/chromium/main/ui/gfx/font_render_params_win.cc)
也注明设置通知向 renderer/GPU 传播的缺口。本轮重启仅用于恢复旧实验进程；
没有在产品连接流程中加入强制重启 APP，也没有修改 Host/guest 用户字体偏好。

恢复旧自测标签页还会重放自动认证，可能在会话接入前打开 guest 原生认证窗口。
自测入口现要求 `selftest=<nonce>&run=once`，且同步移除地址中的启动参数后才
调用认证接口；旧 URL 只进入手动测试页。新增 Node 回归验证旧入口不弹认证、
参数先被消费、结果仍关联 nonce、刷新/恢复后不再自动调用认证器；共 3 项通过。

## 资料

- [MS-RDPEWA 请求](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/3012640f-f57a-45a4-aa87-e2afbad42a68)
- [Windows 认证选项](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/508c6afe-166c-4b4b-8a1f-8604d0d95c10)
- [原生认证响应](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/ef4bafb6-0801-4c17-9238-99e3efdc0798)
- [创建响应完整报文示例](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/64b7cc30-4410-42d3-95a6-64e74631e4fe)
- [签名响应完整报文示例](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/78b04bbb-e512-4fc8-80b7-f60207e0f2ff)
- [CreateVirtualChannel](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-createvirtualchannel)
- [WTSVirtualChannelRead 与动态通道分片](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsvirtualchannelread)
- [Windows WebAuthn 与 Passkey 提供器](https://learn.microsoft.com/en-us/windows/security/identity-protection/hello-for-business/webauthn-apis)
- [插件用户验证公钥查询](https://learn.microsoft.com/en-us/windows/win32/api/webauthnplugin/nf-webauthnplugin-webauthnplugingetuserverificationpublickey)
- [NTE_NO_KEY 错误码](https://learn.microsoft.com/en-us/windows/win32/com/com-error-codes-4)
- [Windows WebAuthn 头文件](https://github.com/microsoft/webauthn/blob/master/webauthn.h)
- [Chromium 关于 ES256 与 RS256 的兼容性说明](https://chromium.googlesource.com/chromium/src/+/main/content/browser/webauth/pub_key_cred_params.md)
- [1Password Windows 系统 Passkey 设置](https://support.1password.com/save-use-passkeys-windows/)
- [WRDS 字体平滑能力](https://learn.microsoft.com/en-us/windows/win32/api/wtsdefs/ns-wtsdefs-wrds_connection_settings_1)
