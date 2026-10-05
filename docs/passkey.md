# Passkey 转发

这里的 Host 指运行 AnyRemote 客户端的物理电脑，远端指运行 APP 的 VM。
目标是让远端 APP 使用 Host 上的认证器和密码管理器，私钥仍由原认证器保管。

## 第一条已接入的路径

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

Windows Passkey Manager 插件接口适合让系统发现认证器，但其请求使用 CTAP 数据，
不能直接替代接受 clientDataJSON 的 Host WebAuthn 入口。通用实现仍需保留浏览器
请求来源、RP、挑战值和选项，不应降为转发认证结果文字或模拟按键。

## 会话与请求约束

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

## 可复现验证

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

- [Chrome Web Authentication Proxy](https://developer.chrome.com/docs/extensions/reference/api/webAuthenticationProxy)
- [Edge 支持的扩展 API](https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/api-support)
- [Windows WebAuthn 头文件](https://github.com/microsoft/webauthn/blob/master/webauthn.h)
- [Windows Passkey Manager 插件样例](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/passkeymanager/)
- [Windows 认证取消接口](https://learn.microsoft.com/en-us/windows/win32/api/webauthn/nf-webauthn-webauthncancelcurrentoperation)
- [命名管道同步和异步读写](https://learn.microsoft.com/en-us/windows/win32/ipc/synchronous-and-overlapped-input-and-output)
