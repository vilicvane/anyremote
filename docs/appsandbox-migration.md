# App Sandbox GPU VM 实验

本轮把 Windows 11 Pro 实验环境迁移到 App Sandbox 的 HCS VM，以便向 guest 暴露 NVIDIA GPU-PV。AnyRemote 仍使用自己的协议 provider、remote IDD、窗口采集和输入通道；App Sandbox 负责 VM 与 GPU 的配置，没有替换成 RDP 图像传输。

## 环境与恢复

- App Sandbox 0.1.9，Windows 11 Pro build 26300，4 GB 内存、4 个 vCPU、128 GB 虚拟磁盘；GPU 为 NVIDIA RTX 5090 的分区。
- 新旧 VM 同名的 guest 账号拥有不同 SID。provider 从 `LogonUser` 验证通过的 token 取得 SID，后续登录与重连必须匹配该 SID。IDD 构建脚本要求显式传入 `-LabUserSid`，不再把旧账号 SID 编进 INF。
- 旧 Hyper-V VM 已保存。保存前确认原 Edge 进程 4108、窗口 2818506 与测试基线进程仍在；没有删除旧磁盘或重建旧账号。
- 新 VM 禁用自动登录，保留 UAC 安全桌面。实验密码、SSH 密钥和连接 token 不提交到仓库。

`ANYREMOTE_LAB_CONFIG` 只在当前进程选择实验环境。未设置时，脚本继续使用旧 Hyper-V VM；App Sandbox 配置示例如下，实际文件留在被忽略的 `artifacts/` 内：

```json
{
  "backend": "appsandbox",
  "name": "ANYREMOTE-LAB",
  "vm_id": "<当前 HCS RuntimeId>",
  "known_hosts": "<本机 SSH 主机指纹文件>",
  "token_file": "<本机连接 token 文件>",
  "provider_binary": "<带 lab-connection feature 的 provider DLL>"
}
```

启动记录在发出 guest 请求之前保存 VM 选择，避免响应丢失后对错误 VM 做恢复。App Sandbox 管理通道使用其本机 SSH 转发，请求脚本经过受限目录、哈希检查和短启动命令传入 guest；不会把密码放进命令行。超时表示结果未知，必须检查 guest 状态再重试。现有原型的部分旧测试脚本仍有固定 session 假设，不能仅靠切换配置就宣称全部测试已迁移。

## 自定义会话启动竞态

在 TermService 运行中注册 provider，然后马上重启服务，会触发注册变更引起的异步监听器重载。新的 DLL 冷加载更容易暴露问题：第一代 manager/listener 立即被销毁，连接落入退出中的服务代际，或 remote IDD 未完成初始化。

修复分两层：

1. 实验 VM 中先保存服务启动配置，暂时阻止 TermService 自动启动，停止服务后才写入 provider 注册，再恢复原配置并显式启动。恢复意图在修改之前写入受保护 manifest；失败与恢复入口都会恢复原启动方式。
2. provider 的每个 manager 拥有独立 readiness event，只有自身收到 `WTS_SERVICE_START` 才放行连接；停止或取消会唤醒并退出等待。上一代 manager 的状态不能放行下一代监听器。

没有添加固定延迟来掩盖竞态。两个不同 PE 时间戳的冷 DLL 对照均通过会话接管、remote IDD 初始化和同一 APP 恢复；随后新 VM 首次运行修复后的 release DLL 也成功。证据为 `artifacts/appsandbox-migration/offline-registration-cold{2,3}.json`、对应 `restored{2,3}.json` 和 `gpu-demo.json`。provider 的 9 项测试、Clippy 与格式检查通过。

## GPU 编码与连接配置

GPU-PV 暴露显卡不代表 Media Foundation 编码器已经可用。此 guest 有 NVIDIA 驱动文件，但缺少 H.264 MFT 的 COM 注册。`Enable-LabNvidiaEncoder.ps1` 仅在实验 VM 中接受 HostDriverStore 下签名有效的 NVIDIA DLL，注册后核对 CLSID 路径。还必须用真实编码测试确认工作，不能只看注册成功。

独立编解码探针已在 VM 中使用 `NVIDIA H.264 Encoder MFT` 完成 1600×1000 和 3840×1956 帧的编码、解码和图像检查。1600×1000 的 60 帧样本中，首次编码约 61.5 ms，其余帧中位数约 3.0 ms。这是探针编码耗时，包含该实现的 CPU 色彩转换，不是完整远程输入延迟；当前仍有 GPU 读回、CPU 转换和客户端软件解码。

HCS VM 有独立的 HvSocket service table，仅注册传统 Hyper-V 的全局 `GuestCommunicationServices` 不够。`Set-LabAppSandboxChannel.ps1` 使用 HCS 运行中更新接口，仅添加 AnyRemote 的 service GUID，连接权限限定本机客户端用户与 SYSTEM/Administrators。它检查当前 RuntimeId，可用 `-Remove` 移除该项；VM 重建后需要重新应用。App Sandbox 自己的六个通道保持独立。

```powershell
# 本机已提权的 PowerShell；参数使用本次实际查到的身份。
./scripts/Set-LabAppSandboxChannel.ps1 `
  -ExpectedVmId <RuntimeId> -ClientSid <HostUserSid> `
  -Out artifacts/appsandbox-migration/channel-result.json

$env:ANYREMOTE_LAB_CONFIG = '<实验配置文件>'
./scripts/Test-LabVideoClient.ps1 -Binary target/video-quality/release/anyremote-app-client.exe `
  -Codecs h264 -Out artifacts/appsandbox-migration/video-client-new
```

接口依据：[微软的 HCS HvSocket 更新实现](https://github.com/microsoft/hcsshim/blob/main/internal/uvm/hvsocket.go)、[资源路径](https://github.com/microsoft/hcsshim/blob/main/internal/hcs/resourcepaths/virtualmachine.go)、[HcsModifyComputeSystem](https://learn.microsoft.com/en-us/virtualization/api/hcs/reference/hcsmodifycomputesystem)。

## 完整客户端结果

运行中加入通道后，普通权限的主机客户端成功连接。三种尺寸和右键菜单全程使用 NVIDIA H.264 MFT，QP 18，没有软件或 LZ4 回退。

| 实际主图像尺寸 | 动画 fps | 图像流 Mbps | 输入到画面中位数 | 12 次观测最大值 |
| --- | ---: | ---: | ---: | ---: |
| 1600×1000 | 58.79 | 5.75 | 45.6 ms | 56.9 ms |
| 3814×1956 | 23.73 | 8.21 | 172.6 ms | 205.7 ms |
| 1001×1001 | 57.09 | 4.44 | 未测 | 未测 |

动画统计每个尺寸至少 60 帧。大窗口请求 3840×1956，APP 实际宽度受工作区限制为 3814。输入延迟仍使用 `video-latency-fixture.html`，检查提交给 DirectComposition 的匹配像素，不以 ACK 代替画面，不包括物理按键、系统 IME 和显示器扫描时间。旧 VM 对应中位数为 56.5 / 290.8 ms；这是不同 VM 的迁移前后比较，包含 GPU 渲染等环境变化，不能把差值全部归因于编码器。

同时通过 14 项 Opus/PCM 播放、静音和切换检查，10 项窗口边框/最大化/最小化/还原/DPI 检查，以及 10 项真实远端 TSF 与 DPI 组合检查。IME 覆盖 96/144/192 DPI 的组词、提交、取消、尺寸切换及还原后输入；这次未重跑所有系统中日韩输入法按键序列。结束测试后，Edge 的原 PID/HWND、96 DPI 和窗口位置尺寸完整恢复，鼠标与修饰键没有残留按下状态。

证据位于 `artifacts/appsandbox-migration/`：`channel-20261004-144900.json`、`video-client-gpu-02`、`latency-client-gpu-01`、`audio-client-gpu-01`、`window-client-gpu-01`、`ime-client-gpu-01` 和 `gpu-test-restoration.json`。输入法客户端测试已整理为 `Test-LabImeDpiClient.ps1`，可读取同样的 VM 配置。

硬件编码已接通，但 4K 流畅度与延迟仍未解决。当前整条链仍经过 WGC 读回、CPU 色彩转换与客户端软件解码；下一步应测量并改进这些环节，优先打通 GPU 图像路径。现有 QP 18 和 4:2:0 色度格式没有改变，文字质量不因此自动成为无损。

## 安装与主机问题的边界

2026-10-06 检查远端网页缓慢：guest DNS 为 `192.168.42.1, 8.8.8.8`，前者是
App Sandbox NAT 网关，本机测试未提供 DNS，定向查询各等约 7 秒超时；Google
DNS 给 B 站和百度返回了与 Host 不同的节点。App Sandbox 此版本 `tools/agent/agent.c`
的 `set_ip` 分支明确写入这两个 DNS，并非 AnyRemote 的 QUIC 弱网代理限速。
guest 网卡错误/丢弃计数为零，客户端到 VM QUIC RTT 约 0.5 ms。

已将本台实验 VM 的 DNS 改为实测可达的 `223.5.5.5, 223.6.6.6`，清除 guest DNS
缓存，原配置留在 guest `C:\AnyRemoteLab\artifacts\dns-repair-20261006.json`，Host
副本位于 `artifacts/font-cache-network-20261006/dns-repair.json`。相同 curl 请求，
B 站首页总耗时 6.274→0.191 秒、百度 3.285→0.176 秒；微软首页反而从 1.490
增至 2.682 秒。以上只说明本轮解析/节点选择及小响应延迟，不代表视频下载吞吐
或所有网站都加速。Host 网络设置未变。重新执行 App Sandbox `set_ip` 会覆盖
此修正，后续 VM 启动编排仍需显式应用合适的 guest DNS，不能把当前修正称为
上游默认行为已改变。

当前 VM 的安装并非原版 App Sandbox 一键成功。此 ISO 的 Pro 为 WIM index 6；本机 DISM 对目录挂载点应用镜像失败，实验安装器改用新虚拟卷的临时盘符。BCDBoot 又遇到主机已加载 BCD hive 的冲突，最终从隔离 guest 的 Windows 模板生成 BCD，并仅修复新虚拟磁盘的启动文件。没有修改主机 BCD/EFI。安装器改动与操作证据保存在实验 artifacts，尚未整理成通用无人值守安装器。

20:58 主机出现 Chrome 到整个桌面冻结、鼠标仍可移动。Chrome GPU watchdog dump 指向 `win32u!NtGdiDdDDIGetDeviceState` 等待；RDP 可连接，未证实主机重启或系统 TDR。其时间靠近一次 VM 会话恢复，但不足以证明 GPU-PV 是原因。独立编码探针运行在 20:36–20:37，不是冻结当时。此问题仍需要与迁移功能成功分开评估。
