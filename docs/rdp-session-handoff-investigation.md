# RDP 与自定义 provider 的会话交接排查

2026-10-09。已定位本次 7069 的直接原因：Windows 的 Local Session Manager 在会话中保留已使用协议的 GUID，并拒绝来自另一协议的重连。APP 仍是普通原生进程；限制发生在整个登录会话的连接阶段。

本次没有修复跨协议交接。回到 console、卸载 provider 和重启 TermService 都不足以清除已观察到的会话协议记录，因此不能把这些清理步骤作为“恢复普通 RDP 兼容”的验收标准。

2026-10-09，用户同意将此结果记录为当前方案的 limitation。限制作用于整个登录会话，与 APP 最初在本机还是远程启动无关；本机和 AnyRemote 继续使用同一实例的结果仍成立。这里只确认普通 RDP 与当前 provider 的交接限制，不推广为所有其他远程桌面都不可用。此项保留为已知边界，不以注销、重启 APP 或改变协议身份作为通过验收的替代办法。其余能力的验证顺序见 [验证状态](validation-status.md)。

## 实测与对照

实验仅操作 ANYREMOTE-LAB。Host 使用 Windows RDP ActiveX，在屏幕外创建不激活的诊断窗口，没有注入 Host 键鼠。沿用前一轮的 Session 1；新建 Session 11 作为尚未使用 AnyRemote 的 RDP 对照。

| 操作 | 结果 |
| --- | --- |
| RDP 登录新会话 11，再经 console 断开、RDP 重连 | 回到同一个 Session 11，有真实 `login_complete` 事件 |
| RDP 连接处于 Session 11 时，将旧 Session 1 接入该连接 | `WTSConnectSessionW(1, 11, "", TRUE)` 返回 7069 |
| 把旧 Session 1 接回 console | 成功；原 fixture PID 9016 保留 |
| 随即再将 Session 1 接入 RDP | 仍为 7069；内部日志确认旧协议 GUID 保留 |
| 将纯 RDP Session 11 接回 console，再让 AnyRemote 接入 | 目标 Session 11 未进入可重连候选；连接未完成 |
| 两种会话分别接回 console | 均成功；实验中的 PID 9016 / 2188 和启动时间保持 |

Session 11 的测试 fixture 为 PID 2188、HWND 262716。它在两次 AnyRemote 接入失败后仍为原实例；实验结束才正常关闭并注销这个新建的诊断会话。旧 Session 1 和 PID 9016 保留。

反向测试中，provider 收到的唯一候选为旧 Session 1，未收到目标 11。这是 Windows 筛选后的结果，不是我们的候选函数在两个会话之间选错。它支持协议隔离的解释，但反向筛选的内部判断没有在本轮日志中直接展开；不能把新建的登录前会话或清理成功记作目标会话接入成功。

## 定位到具体判断

先从客机复制 `lsm.dll` 做离线分析，再从 Microsoft 符号服务器取得与该文件 RSDS 匹配的公开 PDB。没有修改 Windows 二进制、附加服务调试器或写入服务内存。

- 客机 `lsm.dll` 文件版本：`10.0.26100.6725`。
- 文件 SHA-256：`EFE3E8D0BC9D7FBE79CDD3F38D89BDF32CF4DADC143CC4F957F1AC7CB113C9DE`。
- PDB 身份：`B14A9F0D32DCC9849636AC5AC2783C681`。
- `CUtils::IsTerminalCompatibleToSession`：本文件 RVA `0x3A24C`。
- `CUtils::ValidTerminalToGeneric`：RVA `0x3C63C`。
- `CTSSession::IsSessionProtocolCompatible`：RVA `0x71680`。

随后启用该系统组件自身的 ETW provider `LSM`，GUID 为 `557d257b-180e-4aae-8f06-86c4e46e9d00`，再次调用同一 `WTSConnectSessionW`。这次运行证据包含：

| 比较字段 | 记录值 |
| --- | --- |
| 目标用户会话已保存的协议 GUID | `81ff33ae-3817-461e-a535-2925bf119456`，与仓库的 `CLSID_ANYREMOTE_PROVIDER` 完全一致 |
| 目标会话重连类型 | `7`，日志名为 `GENERIC` |
| 接入端的协议 GUID | `d5993eae-8d06-4a05-9cb4-94cea280dc6b`，来自当前 RDP 连接 |
| 接入端类型 | `9` |

紧随比较之后，LSM 日志报告：

```text
Terminal protocol is different from the one the session was tainted with
failed: 0x80070005 in CUtils::ValidTerminalToGeneric
```

随后报告 `Invalid terminal to generic` 和 `Terminal not compatible`，外部 API 返回 7069。这里的 *tainted* 是 Windows 日志对会话保留协议记录的称呼，不表示应用被修改或损坏。

把同一个 Session 1 接回 console 的对照中，接入端 GUID 为零、类型为 1，连接成功。之后重新尝试 RDP 时，目标会话 GUID 仍是 AnyRemote 的 GUID，仍被上述比较拒绝。这解释了为什么“原生 APP 可以继续在本机操作”与“普通 RDP 无法继续这个会话”会同时成立。

这是协议 GUID 比较，不是显示器分辨率、DPI 或 `WTSClientProtocolType` 的数字比较。原会话的后者可以报告 0，却仍保留非零的协议 GUID。修改 `WRDS_CONNECTION_SETTINGS_1.ProtocolType` 的数字不能据此视为修复，也没有必要把 remote IDD 驱动卸掉来解释本次错误。

## 对实现的影响

1. 同一 APP 在 AnyRemote 与本机之间往返，之前的成功结果仍成立。
2. 当前独立 protocol provider 方案不能声称支持与普通 RDP 交替接管同一登录会话。是否同时使用不是关键，退出之后也会受保存的协议记录影响。
3. 已检查的公开 WTS / WRDS 接口中，尚未找到保留所有 APP 实例、同时清除这一记录的受支持操作。注销会话会结束 APP，不能作为同实例交接方案。
4. `TerminalTypes\...\ReconCompat` 是另一层终端类型检查。此次错误已落在后续的协议 GUID 检查，修改该注册表兼容表不是针对本次根因的修复。
5. 正式设计需要明确选择：继续使用独立 provider 并承认同会话 RDP 交接缺口，或重新研究能够兼容 RDP 的会话接入方式。不能通过伪装微软 provider GUID、修改 LSM 内存或重启 APP 把此项标成通过。

上述内部判断来自本次 Windows 版本的实测和匹配符号，不是微软公开 API 的跨版本兼容承诺。此前文档中的“尚未分离协议、显示驱动和会话历史”已缩小为：本次 7069 的直接拒绝点是会话保留的协议 GUID。尚未证明其他版本或其他接入设计都没有可行路径。

## 顺便修复的诊断脚本问题

同一账号同时存在多个登录会话时，计划任务的 `Run` 会启动到旧会话，导致最初的 RDP-first fixture 没有出现在目标 Session 11。现在：

- `Invoke-LabInteractiveTask.ps1` 和 `Start-LabSessionBaseline.ps1` 可以显式指定 `-SessionId`。
- `Start-LabSessionClient.ps1` 的 runner 使用 APP 已验证的 SessionId。
- 指定会话时使用 `RunEx(..., TASK_RUN_USE_SESSION_ID, sessionId, ...)`。

修改后已实际确认 fixture 和 runner 均启动在 Session 11。这修复了对照实验的启动位置，不能算作修复 7069。

## 证据与恢复

证据根目录为 `artifacts/rdp-handoff-20261009/`：

- `rdp-before/`、`rdp-control-11/`、`rdp-trace-11/`：实际 RDP 登录 / 重连事件。
- `compatibility-events.jsonl`：直接失败调用的 LSM 原始 payload 和可读日志。
- `console-comparison.txt`：console 成功、随后 RDP 失败及原进程保持的对照。
- `reverse-provider-result.txt`：反向实验的 provider 候选和退出恢复证据。
- `cleanup.txt`：原 Session 1 回到 console、原 APP 保留、临时防火墙规则数为 0、RDP 禁止值恢复为 1、listener 恢复为 1。

所有 ETW 采集已停止，屏幕外诊断客户端已退出，两次 provider wrapper 均完成恢复。仅注销本轮新建的 Session 11，没有注销原 APP 会话。

参考：[会话连接 API](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw)、[连接回调生命周期](https://learn.microsoft.com/en-us/windows/win32/api/wtsprotocol/nn-wtsprotocol-iwrdsprotocolconnection)、[指定计划任务会话](https://learn.microsoft.com/en-us/windows/win32/taskschd/registeredtask-runex)。这些文档用于解释公开入口；具体拒绝原因以本轮 ETW 为依据。
