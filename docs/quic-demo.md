# QUIC 网络能力 Demo

2026-10-06：现有 Rust APP host/client 已增加 Quinn QUIC 入口。主机通过 `192.168.42.2:47990` 连接 App Sandbox 实验 VM，图像、输入和关联通道经过 UDP/IP。Hyper-V socket 仍可用于本机基线；VM 管理、启动和会话接管仍使用原实验设施。

这是网络能力验证。当前只有一个具体的传输枚举与同步读写适配器，后续正式开发再定义产品接口。

## 已实现的行为

一条 QUIC 连接绑定一个 APP 控制会话，承载四条可靠双向流：

| 流 | 内容 |
| --- | --- |
| 主流 | 输入/窗口/DPI/IME 请求和帧 ACK；反向传输主窗口、弹层画面及状态响应 |
| APP 音频 | 远端进程树音频；反向传输 PCM/Opus 配置 |
| 麦克风 | 客户端音频与启停世代；反向传输虚拟麦克风状态 |
| 系统认证 | 原有原生 WebAuthn 代理消息 |

辅助流只能从主流所属的同一 QUIC 连接接受，继续核对 token 和随机会话 nonce。其他连接的流不能混入。主会话退出会关闭连接，辅助流及输入租约一起结束；辅助流的设备故障可以单独结束该流。重连会重新建立 TLS、应用鉴权及输入状态。

TLS 使用显式配对的服务端 DER 证书，保留正常名称和签名验证，ALPN 为 `anyremote-demo-quic-1`。证书里的名称为 `anyremote-demo`，连接地址可以变化。没有跳过证书检查，也没有开启 0-RTT。服务端私钥留在 VM；客户端只拿公开证书和已有的 APP 会话 token。应用协议升级到 v29，两端须一起更新。

发送窗口为 2 MiB，单流接收窗口 4 MiB，总接收窗口 8 MiB。没有增加媒体发送队列或固定采样计时器。QUIC 的重传、拥塞控制、空闲超时及 10 秒保活由协议栈处理；保活用于静止 APP 的连接存活和 UDP 映射。I/O 失败或超时会终止相应流，不能在部分消息后继续解析。

网络模式默认 H.264 目标 12 Mbps、60 fps；`--video-bitrate`、`--video-qp` 和 `--max-fps` 可覆盖。码率是视频编码目标，透明度、弹层、音频及协议开销另计，不能当作总出口限速。默认帧窗口为 `ceil(RTT × fps) + 2`，限制在 2–16；`--video-in-flight` 可指定固定值。它避免长 RTT 被固定两帧确认窗口卡住，不代表每帧必须排队等待。积压画面继续在编码前合并，已编码的 H.264 参考链保持有序。

状态文件增加 `transport`，包含协议、对端、QUIC RTT、收发字节、丢包计数及本端拥塞窗口。GUI 显示 QUIC RTT；它与源帧到显示刷新的延迟是不同指标。隐藏桌面没有可靠显示统计时仍显示 Frame unavailable，不用提交时间代替。

## 运行

构建沿用现有 Windows Rust/CMake 环境：

```powershell
cargo build --release --target-dir target/quic-demo --bin anyremote-app-host --bin anyremote-app-client --example quic_identity --example quic_media_probe
```

在已经准备好 APP、会话和输入法代理的远端运行。先在具有合适 ACL 的私有父目录下生成一次身份；`quic_identity` 的目标目录必须不存在：

```powershell
quic_identity.exe C:\AnyRemote\private\network-demo
anyremote-app-host.exe --pid <PID> --hwnd <HWND> --listen 0.0.0.0:47990 --tls-cert C:\AnyRemote\private\network-demo\certificate.der --tls-key C:\AnyRemote\private\network-demo\private-key.der --token-file C:\AnyRemote\session-token.txt --out C:\AnyRemote\host-run
```

传递公开证书和会话 token 到已配对客户端，允许客户端地址访问远端 UDP 47990：

```powershell
anyremote-app-client.exe --connect <远端IP>:47990 --server-cert .\certificate.der --token-file .\session-token.txt --out .\client-run --max-fps 60
```

已有实验 VM 可用 `Initialize-LabQuic.ps1 -Out <新目录>` 生成私钥、复制公开证书，并创建只允许当前主机源地址的客机防火墙规则。网络记录传给 `Start-LabThirdPartyDemo.ps1 -NetworkRecord` 或 `Start-LabAudioDemo.ps1 -NetworkRecord`；`Show-LabThirdPartyClient.ps1` 自动采用对应连接方式。DPI、远端专用显示器、IME 代理及虚拟麦克风的原参数继续生效。初始化本身不会创建 Windows 会话或配置 GPU。

关闭可见客户端后，原 watcher 恢复 APP 和实验会话。网络身份保留以便再次测试；停止关联 Demo 后，可用 `Remove-LabQuic.ps1 -NetworkRecord <记录>` 删除该记录的客机规则和私钥目录。不会修改主机全局网络、音频或显示设置。

## 本轮验证

本地证据在 `artifacts/quic-20261006/`，不包含在 Git 提交里：

| 项目 | 结果与证据 |
| --- | --- |
| Rust 自动测试 | lib 34、client 120、host 96，共 250 项通过；`cargo-test.txt` |
| QUIC 核心 | 8 项：证书拒绝、同连接配对、跨连接隔离、单流关闭、主连接关闭唤醒读取、终止性超时、8 MiB 大传输并行小流，以及人工延迟/丢包 |
| 丢包环境 | UDP 代理每方向增加 25 ms、每 41 个包丢弃一个；256 KiB 数据完整往返，验证 RTT 和帧窗口调整。此为传输测试，不是 GUI 公网性能测试 |
| 图像和弹层 | H.264 1600×1000、1001×1001 和独立右键菜单通过；`video-03/results.json` |
| 窗口 | 最大化、最小化、还原、边框切换、96/144/192 DPI，共 10 项；`window-01/results.json` |
| 输入法 | 三档 DPI 原生预编辑/提交、DPI/尺寸/窗口变化时取消、还原后继续输入，共 10 项；`ime-01/results.json` |
| 应用鉴权 | 错误 token 被拒绝，之后合法连接继续工作；`rejected-token/self-test.json`，以及之后的 `video-03/` |
| 配置清理 | 独立测试身份及 UDP 47991 防火墙规则创建、删除、回读通过；`cleanup-result.json` |
| 系统认证 | 原生能力查询、Get 和 Make 请求往返到主机测试拦截器；`passkey-01/result.json`。没有执行真实认证器签名 |
| 音频 | 远端 Edge 的 440 Hz 测试音经 Opus5/QUIC 到主机解码，峰值 668；`media-01/result.json`。未在主机播放 |
| 麦克风 | 主机生成的确定信号经 Opus5/QUIC 到远端解码和已初始化的虚拟设备入口，收到 48,000 帧，峰值 1,001；显式关闭已确认。此为有限突发，不是实时采集或虚拟录音设备回采验证 |

`quic_media_probe` 使用现有 wire/codec 实现，在缺少本机音频设备时检查媒体数据通路。默认不发送麦克风；`--exercise-microphone` 明确启用合成信号，完全不读取真人麦克风。它不是用户客户端，也不证明实际扬声器播放、AEC 或通话质量。

本轮 VM 中 NVIDIA 设备没有作为可用适配器出现，因此视频选择 Microsoft 软件 H.264；主机当前会话的 WASAPI 设备枚举为空。没有为测试重启或改动主机 GPU/音频设置。这是未解决的环境差异，本轮不能作为之前 GPU 低延迟结果的复验。1600×1000 两次短样本约 55–61 fps；本轮没有可信的显示刷新延迟统计。原来的 3840×1956 用例也受到当前主机工作区大小约束，没有把被钳制后的尺寸算作 4K 通过。

### GPU 回退诊断

2026-10-06 追加诊断：主机 RTX 5090 正常，VM 内 NVIDIA 设备是未连接的历史设备（Code 45），H.264 MFT 注册和驱动 DLL 仍在。App Sandbox 日志显示 10:28、13:18 的 GPU-PV 挂载均被 HCS 以 `0x80041001` 拒绝，随后 VM 继续启动。两次均伴随启动瞬间的虚拟固件错误及重置；这说明需要排查启动与挂载时序，但还不能据此确认底层原因。重启 VM 和管理进程后，客机仍未枚举到 GPU。

App Sandbox 当前 `hcs_start_vm` 忽略 `hcs_apply_gpu` 的失败返回值。因此管理 API 的 `running=true`、`gpuMode=1` 只说明 VM 已启动且配置要求 GPU，不能作为实际硬件编码证据。诊断记录位于 `artifacts/gpu-recovery-20261006/`。

客机启动完成后，直接重复同一挂载请求返回成功，但设备仍未出现，GPU 纹理编码探针仍失败。随后先将该 VM 的 GPU `AssignmentMode` 更新为 `Disabled`，再恢复原来的 `List` 与 NVIDIA 路径，设备恢复正常（Code 0）。同一探针随即通过 1600×1000、3840×1956 各 120 帧黑白交替检查，均使用 NVIDIA H.264 MFT 和 D3D11 GPU 解码，RGB 最大 MSE 为 0。证据分别是 `attachment-retry.json`、`probe-before-reset.json`、`attachment-reset.json`、`guest-after-reset.json`、`probe-after-reset.json`。这是已验证的恢复办法，尚未修复 App Sandbox 的启动故障。

`Repair-LabAppSandboxGpu.ps1` 为管理员提供一次明确的挂载重试：要求客机代理已上线、核对 HCS 运行实例 ID、核对 VM 配置中的 GPU 路径与主机可分区设备，然后只更新 `ANYREMOTE-LAB` 的 GPU 资源并记录结果。`-ResetAttachment` 显式启用先解除再重建挂载，应在实验 APP 已停止且确认客机 GPU 缺失时使用。脚本不修改主机 GPU 驱动、全局分区数量或其他 VM；记录中的 `success` 只表示 HCS 请求成功，仍需检查客机设备和实际编码后端。失败记录保留 `detached`，以区分解除失败和重新挂载失败。使用的枚举值与资源定义见 [微软 HCS GPU 配置](https://learn.microsoft.com/en-us/virtualization/api/hcs/schemareference#gpuconfiguration)。

硬件验收应给 `Test-LabVideoClient.ps1` 加 `-RequireHardwareEncode`：H.264 模式下会明确拒绝 `software:*` 后端。默认软件回退仍可用于传输功能测试，但应单独注明。

恢复后，`video-hardware-01/results.json` 记录了 QUIC 下 1600×1000、1001×1001 各至少 600 帧持续动画，分别约 59.74、59.73 fps，独立右键菜单通过。两种尺寸全程使用 NVIDIA H.264 MFT 和 D3D11 GPU 解码，配置为 60 fps、12 Mbps CBR。可见客户端也已确认同一路径（`client-confirmed.json`）。3840×1956 此次只通过独立编解码探针，未重做该尺寸的完整客户端性能或显示刷新延迟验收。

新增传输模块与诊断例子的严格 Clippy 检查通过。完整 host/client 的严格 Clippy 仍有已有的嵌套 if、回调类型复杂度警告；测试构建另有测试模块位置警告，均不属于本次传输接入新增代码。

## 下一阶段边界

- 当前四条流均可靠有序。音频 DATAGRAM、丢包隐藏/FEC、过期包处理尚未接入。
- 主流里的视频与控制响应仍共享有序下行；上行输入独立于下行，但下行丢包可能拖慢状态响应。进一步拆分控制流和各窗口媒体流需要明确几何、世代及帧 ACK 的因果关系。
- QUIC 各流共享拥塞控制；辅助流优先级较高，但不能保证拥塞时音频、麦克风或认证的硬时限。还没有根据带宽自动调整编码码率。
- 仅验证主机—VM 的 IP 网络与人工丢包。NAT 穿透、中继、地址发现、跨公网 GUI、长期移动网络与自动重连还没有验收。
- 现有 Demo 的单 APP、单控制者、Windows 会话准备与设备可用性限制继续存在。产品级配对、凭据生命周期和通用传输接口尚未实现。

实现参考：[Quinn](https://docs.rs/quinn/latest/quinn/)、[TransportConfig](https://docs.rs/quinn/latest/quinn/struct.TransportConfig.html)、[QUIC RFC 9000](https://www.rfc-editor.org/rfc/rfc9000.html)、[QUIC DATAGRAM RFC 9221](https://www.rfc-editor.org/rfc/rfc9221.html)。
