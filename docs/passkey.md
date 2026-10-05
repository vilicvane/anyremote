# Passkey 转发

这里的 Host 指运行 AnyRemote 客户端的物理电脑，远端指运行 APP 的 VM。
目标是让远端 APP 使用 Host 上的认证器和密码管理器，私钥仍由原认证器保管。

## 系统级入口是产品主线

AnyRemote 面向普通远程 APP。产品的 Passkey 入口应接在 Windows 系统层，
不要求每个 APP、浏览器或浏览器配置安装扩展。原先先接 Edge 扩展，只验证了
浏览器代理和 Host 认证后端，不能作为通用远程 APP 的实现。

当前优先路线为：

远端 APP → Windows WebAuthn API → Windows 自动打开 `WebAuthN_Channel`
→ AnyRemote 会话 provider → 认证转发通道 → Host Windows WebAuthn API。

使用微软公开的 MS-RDPEWA 请求格式，复用系统的 WebAuthn 调度；不引入 mstsc，
也不把现有图像、输入或网络传输切换成 RDP。该格式同时传递 CTAP 请求、
`clientDataJSON`、事务 ID 和 Windows 认证选项，适合保留请求的原始语义。
Host 必须保留收到的 clientDataJSON 字节，不应重建并改变被签名数据。

2026-10-05 在现有 Windows 11 实验 VM 中验证了**系统入口**：原生 Rust 程序
只调用 WebAuthn API，就自动触发 provider 的 `CreateVirtualChannel`，端点为
`WebAuthN_Channel`。不运行扩展、不手动打开 WTS 通道，也会发生该回调。
当前 provider 仍返回 `E_NOTIMPL`，所以这里只证明 Windows 会分派到我们；
系统请求收发、Host 能力返回和真实注册/认证尚未完成。不能把回调成功写成转发成功。

原生验证程序为 `examples/system_webauthn_probe.rs`，仅查询 API 版本和认证器
可用性，不创建、枚举或使用凭据。`--open-channel` 是额外的手动 WTS 诊断选项；
主验证脚本不会使用它。可复现命令：

```powershell
cargo build --release --example system_webauthn_probe --target-dir target/gpu-pipeline
cargo build --release -p anyremote-rds-provider --features lab-connection --target-dir target/system-webauthn
$env:ANYREMOTE_LAB_CONFIG = Join-Path $PWD 'artifacts/appsandbox-migration/lab-config.json'
./scripts/Test-LabSystemWebAuthn.ps1 `
  -ProviderPath target/system-webauthn/release/anyremote_rds_provider.dll `
  -ProbePath target/gpu-pipeline/release/examples/system_webauthn_probe.exe `
  -Out artifacts/passkey-system-native-check
```

脚本先记录 console/Host 查询，再进入实验会话，只比较原生调用前后新增的通道
回调，最后恢复原会话、provider DLL 和 DPI。输出目录必须全新。它需要已运行的
VM 管理通道和原生测试窗口。证据保存在输出目录的 `result.json`、原生探针结果、
`native-channel-callbacks.json` 和 `restoration.json`。

本次 `artifacts/passkey-20261005/system-native-entry-v3/result.json` 记录了两次
原生调用引发的通道回调，`forwarding_complete=false`，恢复验证通过。Host 原生
能力为 true，VM 为 false；后者尚未获得 Host 的结果。provider 的 9 个单元测试通过。

兼容性必须按实际系统接口确认：

| APP 使用的入口 | 实现方向和验证状态 |
| --- | --- |
| Windows WebAuthn API，包括调用它的原生 APP 和浏览器 | 系统主线；已证明原生调用自动进入 provider，未完成请求往返 |
| 自己直接操作 USB/HID 的 CTAP/FIDO 客户端 | 不经过上述 API，需要独立的设备/CTAP 重定向评估 |
| SSH FIDO、智能卡、Windows 登录凭据 | 不是该 WebAuthn 接口的覆盖范围，不能据此承诺支持 |
| Host 的 Windows Hello 或已注册到 Windows 的密码管理器 | 由 Host 原生选择器处理；各提供器仍需实测 |
| 仅存在于 Host 浏览器扩展里的密码管理器 | 不会自动出现在 Windows 选择器中，需要另一种 Host 后端 |

这些边界是验收矩阵，不改变“系统集成优先、APP 无须改造”的目标。微软对
`IWRdsProtocolConnection` 的正式支持范围仍是 Windows Server；本轮是在普通
Windows 11 上的实测，不能外推为所有 Windows 10/11 版本均获官方支持。

下一阶段必须先补通虚拟通道的句柄、消息边界、关闭和取消，再转发能力查询，
随后用原生程序及未装扩展的浏览器验证注册/签名。还需覆盖并发 APP、提升权限
的 APP、会话隔离、认证中断线/重连、取消竞争，以及 Windows 10/11 和不同
认证器。真实认证的验收依据是 RP、挑战、签名和 UV/UP 标志，不只是弹窗出现。

## 已实现的浏览器诊断路径

VM Edge → `webAuthenticationProxy` 扩展 → native messaging → 当前 Windows
会话的命名管道 → 第四条 Hyper-V Socket → Host 客户端 → Windows WebAuthn。

这是 Chromium 为远程桌面提供的正式扩展接口，不修改网站的 JavaScript。
扩展会在获得连接后接管整个浏览器配置中的 WebAuthn；断开后 detach，恢复
浏览器本地行为。测试使用独立的 Edge 配置，没有安装到用户原有的浏览器配置。

客户端不会强制选择 Windows Hello。网站没有指定认证器类型时，将选择交给
Windows：系统认证器、硬件密钥、手机，以及已注册为 Windows Passkey 提供器的
密码管理器都由系统处理。具体菜单取决于系统版本和已安装的提供器，尚未逐一实测。
网站显式要求 platform / cross-platform 时，保留该限制。

只有浏览器扩展、尚未接入 Windows 的密码管理器不会自动出现在原生选择器中。
这部分需要另一种 Host 适配器，不能把本轮结果视为已经支持所有密码管理器。
Windows 原生 APP 的 WebAuthn 调用也尚未接入。本轮支持的是远端 Edge 的代理。

Windows Passkey Manager 插件接口是另一种系统扩展点，但已检查的插件请求以
CTAP 数据为中心，不能假设它包含 Host WebAuthn 所需的原始 clientDataJSON。
这项限制不能推广到 MS-RDPEWA：后者明确包含该字段。因此不能据此前提把通用
实现锁定在浏览器扩展上。

## 浏览器诊断路径的会话与请求约束

- 认证通道使用与画面连接相同的 token 和新会话 nonce，独立于视频、音频和麦克风。
- 本地管道按 Windows 会话命名，拒绝网络客户端，并使用首次实例约束及系统默认 DACL。
  两端均采用 overlapped I/O；关闭时取消并等待 I/O 完成，再释放缓冲区。
- 单条 JSON 限制 256 KiB；检查 RP 与 origin 关系、挑战值及凭据长度。
  Chromium 首先执行网站权限和 RP 校验，Host 再次校验域名关系。
- 当前仅支持同源祖先链；代理没有保留所需的 topOrigin，因此拒绝跨源 iframe 请求。
  未实现的 PRF、largeBlob、AppID 等扩展明确拒绝，不静默丢弃。
- 一个连接最多接收 4096 个不同请求 ID，同时只运行一项真实认证。
  取消后不返回过期结果；退出客户端请求取消仍在进行的认证。
- Windows 取消 API 在操作开始前无效，且没有开始确认事件。因此只有已经取消的
  操作会每 10 ms 重试取消，直到原生调用结束；正常路径无轮询。浏览器和原生调用
  都有请求超时，原生超时上限为 120 秒。
- 日志只记录请求类型、ID、开始/完成阶段，不记录挑战、凭据、断言或用户验证内容。
  AnyRemote 不读取密码库，不导出私钥。系统认证仍由用户确认。
- 当前一条画面连接对应一个浏览器 native bridge。如果扩展被重载或浏览器重启，
  需重连客户端后再次点击扩展图标或测试页的“检查连接”。尚无自动多浏览器重接管。
  管道建立失败只禁用 Passkey，不阻断画面连接。

## 浏览器路径的可复现验证

构建 `anyremote-app-client`、`anyremote-app-host`、`anyremote-passkey-bridge`。
VM 中 `Install-LabPasskey.ps1` 注册当前实验用户的 Edge native messaging host；
`Start-LabPasskeyBrowser.ps1` 启动独立浏览器配置和仅监听 localhost 的测试页。
扩展目录是 `extensions/passkey`，公开 key 固定开发扩展 ID，没有私钥随仓库分发。
客户端和服务端使用协议 v25，必须一起更新。

`Test-LabPasskeyRelay.ps1` 在从未激活的 Host 隐藏桌面运行客户端，启用
`--passkey-capabilities-only`。它在进入原生认证前明确拒绝 create/get，因此无人值守
测试不会触发认证器、生成凭据或批准登录。测试页另用已取消的 AbortSignal 检查
浏览器取消。每轮使用不同页面标记，并检查 Host 日志，避免误读旧页面或本地回退。

2026-10-05 的 `artifacts/passkey-20261005/final-relay/result.json` 通过：
Host 能力查询返回 true；正常 get 请求经过 Host 的禁止认证开关返回预期错误；
浏览器预先取消正确；没有 native_start。115 个客户端、91 个服务端和 4 个
native bridge 单元测试通过，包括来源绑定、拒绝边界、管道双向收发、关闭排空，
以及原生调用尚未开始时的取消重试模拟。模拟取消不等于实际认证弹窗取消已验证。

手动测试：先点“检查连接”，再点“创建测试 Passkey”，在 Host 的系统窗口选择
认证器并确认，然后点“使用测试 Passkey”。页面使用 localhost 的临时测试账号，
验证返回签名、RP 哈希、来源、挑战值、用户在场及用户验证标志。页面只在内存里
保存测试公钥；创建的 Passkey 会保留在所选认证器里，可由用户在密码管理器中删除。

真实创建、签名、用户取消、认证中断线、各密码管理器兼容性仍待用户实测。
目前的成功结论是转发链路和能力/错误响应可用，不能据此宣称真实登录已经验证。

## 资料

- [MS-RDPEWA 请求格式](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/3012640f-f57a-45a4-aa87-e2afbad42a68)
- [MS-RDPEWA Windows 认证选项](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/508c6afe-166c-4b4b-8a1f-8604d0d95c10)
- [IWRdsProtocolConnection::CreateVirtualChannel](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-createvirtualchannel)
- [Windows WebAuthn APIs 与 Passkey 提供器](https://learn.microsoft.com/en-us/windows/security/identity-protection/hello-for-business/webauthn-apis)
- [Chrome Web Authentication Proxy](https://developer.chrome.com/docs/extensions/reference/api/webAuthenticationProxy)
- [Edge 支持的扩展 API](https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/api-support)
- [Windows WebAuthn 头文件](https://github.com/microsoft/webauthn/blob/master/webauthn.h)
- [Windows Passkey Manager 插件样例](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/passkeymanager/)
- [Windows 认证取消接口](https://learn.microsoft.com/en-us/windows/win32/api/webauthn/nf-webauthn-webauthncancelcurrentoperation)
- [命名管道同步和异步读写](https://learn.microsoft.com/en-us/windows/win32/ipc/synchronous-and-overlapped-input-and-output)
