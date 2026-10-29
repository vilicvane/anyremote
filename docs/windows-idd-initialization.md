# Windows 26300.9711 IDD 初始化调查

## 定位结果（2026-10-24）

2026-10-24 的实验环境阻断来自 **GPU-PV 宿主机与来宾机的 Windows 功能启用状态不一致**。新版来宾 IddCx 启用了编码器访问限制，其初始化要求 exclusive engine access 接口；图形内核将该全局能力查询交给宿主机，而宿主机的依赖功能未启用，因而返回接口不可用。

这不是正式 IDD 缺少 remote adapter 标志。微软要求 remote IDD 同时设置 `REMOTE_SESSION_DRIVER` 和 `USE_SMALLEST_MODE`，当前驱动符合这个约定。删除标志、替换系统 DLL 或改成 console IDD 都不构成该问题的修复。[Remote IDD 约定](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/iddcx1.4-updates-for-remote-idds)

## 证据链

1. 失败 VM 的 IddCx WPP 指向 `IddAdapter::Init` 的 `adapter.cpp:260`：`DXGK_FEATURE_EXCLUSIVE_ENGINE_ACCESS_INTERFACE not enabled in OS`，HRESULT `0x80004005`。异常转换路径错误地返回 `STATUS_SUCCESS` 和空 adapter；正式驱动已有空句柄守卫。
2. 精确 DLL/PDB 对照确认：9457 的 IddCx 初始化没有这段检查；9711 环境的 IddCx 增加了此路径。两者都显示文件版本 `10.0.26100.4202`，不能据版本字符串共用符号。新版实际来自 WinSxS 的 `10.0.26100.9549` 组件，因此不能把代码变化仅归因于 October 9711 累积更新。
3. 新版初始化查询 `D3DKMTQueryFeatureInterface`，FeatureId 为 `0x10000009`。此时 `hAdapter` 仍是构造时的零；真实 render adapter handle 在后续内核消息处理时才建立。独立的全局查询与这一调用参数一致。
4. 两端哈希一致的 `10.0.26100.9711 dxgkrnl.sys` 的功能描述符将该能力标为全局、`DeferToHost`，不要求 NVIDIA KMD 功能协商。连接 GPU-PV 的来宾会使用宿主机返回的结果；微软也明确说明 GPU-PV 的功能支持由系统在两端协商。[WDDM 功能查询](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/querying-wddm-feature-support-and-enablement)
5. 两端公开查询均返回 NTSTATUS 0、KnownFeature、Enabled=false、Version=0。Windows 内部功能配置的只读查询显示，来宾的 `ConfAccImp` 已启用，而宿主机配置返回 Disabled（priority 0）；这里没有证据说明是用户手动禁用。精确符号与反汇编确认它是 `ExclusiveEngineAccess` 的必要依赖。

| 实测项 | 宿主机 WSH-STATION | 来宾 ANYREMOTE-LAB |
| --- | --- | --- |
| Windows build | 26300.9711 | 26300.9711 |
| `ConfAccImp` 61161268 | Disabled，priority 0 | Enabled，priority 4 |
| `ExclusiveEngineAccess` 57508812 的直接配置 | 未找到条目，按默认值及依赖求值 | 未找到条目，按默认值及依赖求值 |
| 全局 `0x10000009` 查询 | Disabled，version 0 | Disabled，version 0 |

“未找到配置条目”不等于禁用。IddCx 的限制功能还要求 `ExclusiveEngineAccess` 和 `EnableIddCx112`；它按来宾的 Windows 功能配置求值，而后续图形接口查询按 GPU-PV 宿主状态求值。这两个不同的判断才形成了矛盾。

## 适用边界

此结论针对现有两台机器的精确二进制、功能配置和 GPU-PV 路径。它不意味着每台 26300.9711 都失败，也不意味着硬件 GPU 不支持该接口。没有发现可以通过公开 IDD 参数修正这一系统状态差异的方法。

关闭 GPU-PV 的独立 VM 可以作为进一步对照，但会失去 GPU 加速，不能替代当前硬件环境的验收。Windows 内部功能覆盖也只能作为显式批准的实验室临时绕行；不得进入正式驱动 INF、安装器或默认启动流程。

## 已批准的实验室绕行

本次实验仅在 `ANYREMOTE-LAB` 禁用 `IddCxAdapterRestrictVideoEncoderAccess`（58945678）。此功能的读取路径使用 `FEATURE_CHANGE_TIME_REBOOT`，最终查询 Boot 配置，因此写入之后必须重启来宾；只重启驱动宿主或设置 Runtime 配置不足以改变这条初始化路径。[功能生效时机](https://learn.microsoft.com/en-us/windows/win32/api/featurestagingapi/ne-featurestagingapi-feature_change_time)

2026-10-24 的首次重启后，只读查询确认 Boot 与 Runtime 均为该功能的 User priority 8 / Disabled 覆盖（flags 24），来宾 OS build 与 IddCx/dxgkrnl 哈希保持不变，公开全局能力仍为 `KnownFeature=true / Enabled=false`。宿主机对应功能配置及公开图形能力查询与修改前一致。没有修改驱动标志、系统二进制、父级功能或宿主配置。

实验使用受机器 GUID、硬件 UUID、OS build 和精确组件哈希约束的脚本，保留修改前记录及本轮实际创建的注册表项。覆盖会影响整个来宾，并禁用新版编码器访问限制；它只用于解除实验环境阻断，不能作为正式安装前置条件。撤销同样需要重启，必须在有效 Boot 查询恢复后才能声称配置已经恢复。

重启期间，该项新增了 `TelemetryFlags` DWORD 1，last-write 时间也随之改变；没有直接审计写入者。原脚本的严格撤销检查会拒绝这个状态，因此另备独立撤销 helper，固定校验原 Apply 脚本、baseline/applied 及本轮重启后观测的哈希、精确三值和时间戳。原始记录保持不变；helper 默认只读 `Check`，显式 `Restore` 才非递归删除这一项，不放宽对其他修改的拒绝。

## 绕行后的实际验收（2026-10-29）

`ANYREMOTE-LAB` 保持上述来宾覆盖，使用原正式驱动与系统组件，`run-02` 成功接入新登录并达到 Ready。本轮没有修改宿主机配置、正式驱动标志或安装流程。真实显示查询为单屏 **3840×2160**，交互 host 为对应登录的普通用户 token；`Apps-attempt02` 的六项检查全部通过，包含两个 APP 窗口、实际解码和 viewer 像素/F24 输入变化、断线重连保留及正常 APP 关闭。

`Return-attempt02` 确认源窗口实际收到 Shift DOWN → UP，协议进入 `LocalOnly / CleanupComplete`。随后协调器 Return、Stop 均完成，原协调器退出码为 0；journal 为 `Complete`，`agent_cleaned`、`provider_done`、`console_restored` 均为 true，`handoff_ambiguous` 为 false，真实 provider Close 回执与本轮 run 身份匹配。`AfterHostExit-attempt02` 确认原 APP 的 PID、创建时间及用户 token 保留，随后普通 `WM_CLOSE` 退出码为 0。

独立 SYSTEM 查询最终确认原 Session/SID/AuthenticationId/logon time 不变，登录恢复为 Active/Unlocked console，AnyRemote 进程已全部退出；本轮 provider 注册正常卸载。驱动日志包含成功的 `Adapter.Ready`、`Monitor.Arrival` 和 `Frame.Acquired`。启动时也记录了一次旧 swapchain 在 Unassign 后的 `SetDevice 0x887A0026`；随后新 Assign 的 SetDevice 与实际帧成功。这一过渡错误保留在证据中，不将本轮描述为完全没有原生错误。

本轮使用 **软件编码和 VM 内 loopback QUIC**，证明的是这一临时来宾配置下的显示、APP、输入、重连与正常归还；不覆盖硬件编码、跨机网络、全部故障恢复或自动原锁态恢复。成功不表示 Windows 功能状态已修复，也不使私有开关成为产品要求。

原 `run-02` 的 Start 外层在 Ready 后因缺少客户端身份文件而失败；补齐已有身份文件后，首次 Apps 任务又因普通用户不能读取 helper 而未实际运行，旧外层错误地返回 0 且没有输出。这些失败记录保持原样。仅修正测试 helper 的读取权限与错误传播，使用新的 `*-attempt02` 任务和结果目录完成了上述验收，没有重启或替换已 Ready 的会话。

冷启动改变了该 AppSandbox VM 的 SMBIOS UUID；新增撤销入口以本轮机器、磁盘连续性、原所有权记录和精确组件/注册表快照约束新 UUID。guest 直接 `Check` 及清理后的完整本机 wrapper `Check` 均返回 eligible，后者另确认无活动任务、进程、provider 注册或未完成 journal。临时覆盖仍保留；本轮未执行功能开关撤销或恢复重启，不能把此检查称为配置已恢复。宿主对应功能的状态/优先级及公开图形能力结果与先前一致；查询的全局配置 stamp 已变化，不将这些跨日快照称为逐字相同。

## 本机原始证据

所有转储、符号、系统二进制和设备记录均留在被 Git 忽略的 `artifacts/`，不进入发布包：

- `windows-session-20261023/run-05/iddcx-run05.txt`：原始失败 WPP。
- `windows-session-20261024/iddcx-compare/`：新旧 IddCx 精确符号及初始化路径对照。
- `windows-idd-20261024/kernel-static/findings.md`：图形内核依赖、虚拟化转发和具体 RVA。
- `windows-idd-20261024/{host,guest}-feature-configuration-chain.json`：两端只读功能配置。
- `windows-idd-20261024/{host-feature,original-vm-feature-query}.json`：公开图形能力查询。
- `windows-idd-20261024/guest-component-origin.json`：WinSxS 来源与系统组件签名、哈希记录的索引。
- `windows-idd-20261024/repro-9711-01/result.md`：最终组件、Active/Unlocked 起始状态下的匹配复现，以及实际 Close 与 Complete 恢复记录。
- `windows-idd-20261024/feature-experiment/`：仅限该 VM 的实验脚本、修改前后记录、重启后的有效配置与精确撤销约束。
- `windows-idd-20261024/host-feature-configuration-after-guest-apply.json` 和 `host-feature-after-guest-apply.json`：来宾修改之后的宿主只读复核。
- `windows-idd-20261029/evidence/`：本轮 Ready、显示/token、APP/输入/重连、归还、host 退出后 APP 保留及实际 Close/journal 证据的导出；guest 原目录为 `C:\AnyRemoteLab\windows-idd-20261024` 下的 `run-02`、`run-02.control`、`evidence-02`、`acceptance-02` 与 `tasks-02`，run ID 为 `EA981AD7-B140-4539-ACCB-19932B664D28`。
- `windows-idd-20261029/acceptance/` 与 `restore/`：本轮独立验收 helper、失败传播检查，以及精确冷启动撤销入口、连续性记录和静态验证；旧脚本与记录未覆盖。

完整会话与 APP 的各轮验收范围见 [Windows 会话宿主](windows-session.md)。未应用该实验覆盖的 9711 失败证据与本次有条件通过的结果分别保留。
