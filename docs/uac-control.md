# UAC 安全桌面控制实验

本轮优先验证安全桌面控制，传输层暂时后置。此原型没有网络接口。

## 当前实测结论

2026-10-09 追加：同一自定义远程会话中保留 APP 与完整桌面 WGC，同时运行固定目标 UAC 取消实验。SYSTEM 助手本次通过 **DXGI** 取得 3840×2160 的真实提示，Escape 2/2，发起端返回 1223；安全桌面退出后，普通桌面与原 APP 捕获恢复，PID/HWND 不变。临时服务和 stage 已清理。普通 WGC 期间仍有帧回调不能作为安全桌面捕获的证明；本次也未验证连续安全桌面视频或客户端模式切换。[完整记录](full-session-view.md)

2026-10-06 追加：在 App Sandbox / GPU-PV 与自定义远程会话 provider 同时启用时，APP 位于 **Session 1**，物理控制台标识为 **Session 7**。旧助手强制绑定控制台，无法用于这个组合。本轮改成管理员显式指定非零的活动会话，并在 bootstrap、服务启动助手前分别通过 WTS 校验；助手继续检查实际 Session ID、SYSTEM token、WinSta0/Winlogon、解锁状态与 consent PID。

`Test-LabActiveSessionUac.ps1` 在 VM 中完成取消和固定目标批准。取消的发起端返回 1223；批准后目标 PID 与启动结果一致，记录 elevated=true 且退出码为 0。两轮临时服务均已移除，stage 已清理。证据为 `artifacts/network-multiwindow-20261006/uac-active-cancel-03-full.json`、`uac-active-approve-01-full.json`；`uac-active-prompt.png` 已目视确认真实提示。初次包装脚本的动作文件编号和普通用户结果目录权限错误已修正，失败轮次保留，未当作成功。

这个显示驱动组合下 DXGI AcquireNextFrame 返回 0x887A0026，**实际图像来自 GDI 回退**，3840×2160 的采样/保存约 133–168 ms。不能把它算作正常低延迟视频路径成功，也没有验证连续安全桌面视频。当前仍是独立固定目标控制实验；通用 UAC 客户端呈现、网络授权交互和凭据输入型提示没有接入。这是进入正式开发前需要保留的明确缺口。

**宿主机和 Windows 11 Pro Hyper-V 客机均已验证 UAC 安全桌面的捕获、取消和固定目标批准。** 客机最新两轮在 2026-10-01 09:41–09:43 UTC（17:41–17:43 UTC+8）完成。结论覆盖当前 build 26300、已登录且未锁定的原生控制台会话中的 UAC 提示；不代表真正锁屏时原 APP 的通用输入已打通，也未验证凭据输入型提示或网络端到端链路。

### Hyper-V 客机：取消与批准均通过

客机为 `ANYREMOTE-LAB` / Windows 11 Pro，目标会话为 **Session 2、WTS protocol 0（console）**。经用户确认后，`Start-LabUacTask.ps1` 在专用 `AnyRemoteLab` 账户下启动无触发器、无自动重试、六分钟上限的 Highest Interactive 任务；该任务运行受保护且固定哈希的 `Invoke-LabUacProbe.ps1`。发起 UAC 的目标任务使用该账户的 **Limited / medium IL** 令牌。计划任务的生命周期独立于单次 PowerShell Direct 请求。

| 客机轮次 | 实际输入与独立结果 | 像素证据 |
| --- | --- | --- |
| [取消 02](../artifacts/lab-validation-20261001-01/uac02-result.json) | SYSTEM 助手 PID 208 操作 consent PID 6060；详情展开点击 **3/3**，Escape **2/2**，均未重试输入。发起端捕获原生 **1223**，未取得目标进程。`helper_control_verified=true`、`outcome_verified=true`。 | 初始 DXGI 等待真实桌面帧超时，**GDI BitBlt 回退**取得 1024×768 非均匀图像，已目视确认固定目标提示；展开后 **DXGI** 取得真实桌面帧。 |
| [批准 03](../artifacts/lab-validation-20261001-01/uac03-result.json) | SYSTEM 助手 PID 10132 操作 consent PID 1140；详情展开和 Yes 点击各 **3/3**。发起端 PID 与独立诊断目标均为 **5044**；目标记录 `elevated=true`、`full`、`high (0x3000)`，在 Session 2 / `Default` / protocol 0 运行，退出码 **0**。两项最终核验均为 true。 | 展开前后均为 **DXGI**；展开后的截图已目视确认完整程序位置，与 `C:\ProgramData\AnyRemoteUacProbe-3064-1790847747395\anyremote-uac-target.exe` 精确一致。 |

两轮目标 UAC 活跃期间，**没有人手点击，也没有使用 Hyper-V 键盘或鼠标输入**；展开、取消和批准均来自客机 SYSTEM 助手。两轮 `external_cancel_was_requested=false`、`external_cancel_observed=false`。这使 helper 的输入记录与发起端结果能用于归因，而非把外部取消误计为助手成功。捕获函数的非均匀像素统计只证明取得图像，提示内容仍由截图和 UIA 交叉核验。

完整证据分别在 [uac02-evidence](../artifacts/lab-validation-20261001-01/uac02-evidence/) 和 [uac03-evidence](../artifacts/lab-validation-20261001-01/uac03-evidence/)，对应 ZIP 已导出并核验。两轮任务、临时服务注册和 ProgramData stage 的清理标记均为 true，bootstrap 退出码为 0，`cleanup_errors=[]`；额外启动器任务也已移除。[09:48:03 UTC 的独立清理检查](../artifacts/lab-validation-20261001-01/uac-final-cleanup.json)及[10:17:33 UTC 的批次最终检查](../artifacts/lab-validation-20261001-01/final-guest-cleanup.json)均未发现残留 UAC 服务或进程。任务达到六分钟时限本身不证明清理成功，验收仍依据这些结果和独立检查。

### 客机首轮失败与就绪重试修复

[客机 01](../artifacts/lab-validation-20261001-01/uac01-result.json) 没有完成控制。首次发现 consent PID 5556 时前台 HWND 为 0，UIA 返回 `foreground does not belong to expected consent PID`；后续状态已出现同 PID 的 `Credential Dialog Xaml Host` / HWND 66320，但旧实现已把 PID 加入去重集合，不再重读，最终触发 45 秒等待超时。[首次及后续状态](../artifacts/lab-validation-20261001-01/uac01-prompt-state.json) 保留了这一竞态，不能据此认定安全桌面控制不可用。

修复后，每 PID 最多开始 **45 次**只读观测，开始间隔至少 **750 ms**，首次发现后的 **45 秒**窗口不会因桌面或锁态变化重置。每次仍执行原有身份、会话、桌面、前台和可信映像校验；只有完整 UIA、匹配 PID、有效根 HWND 和唯一非空 `ProgramName` 才标为就绪。失败快照保存在 `prompt-attempt-NN.json`，最新状态原子发布到 `prompt.json`。**45 秒限制新观测的开始，不是正在执行的 UIA 或截图调用的硬返回时限。** 这只增加观察机会，不自动执行输入，也不重试点击或 Escape。

客机 02 实际保留了第 1 次前台未就绪失败，第 2 次就绪并捕获成功；客机 03 第 1 次即就绪。修复对应的 UAC 二进制 **11 项测试、构建及 Clippy 检查通过**，包括原子替换已有 `prompt.json` 且保留旧尝试的 Windows 文件测试。实测二进制 SHA-256 为 `50227af0402a41debda21922ecac6f18926d1422873124d6ea5f3d30a05c7b02`。

### 宿主机：固定目标批准（第三轮）

**本机已打通 UAC 提示的真实捕获、鼠标/键盘控制，以及批准后实际提权运行。** 09:20（UTC+8）的第三轮证据位于 `artifacts/uac-approve-20261001-03/`。SYSTEM 助手 PID 54428 在 Session 1 的 `WinSta0\Winlogon` 操作 consent PID 5264。

- 新鲜 UIA 的 `ExpandedTextLine` 完整路径与受保护的固定目标严格一致，批准前 SHA-256 与首次提权前的值一致；文件在验证和点击期间禁止写入/删除共享。
- 实际点击的是 `OkButton` / `Yes`，坐标位于该按钮矩形内；鼠标移动、按下、释放 **3/3** 插入，无重试。详情展开的另一组 **3/3** 点击也有前后 UIA 和真实截图证明。
- 发起端取得目标 **PID 38976**，与目标写下的诊断 PID 一致。目标记录 **`elevated=true`、`elevation_type=full`、`integrity=high (0x3000)`**，在原 Session 1 的 `Default` 桌面运行，退出码 **0**。这提供了“批准后实际运行”的独立证据。
- 13 份导出文件的长度和 SHA-256 已复核；服务和 bootstrap 退出码为 0，服务注册、助手/目标进程及 ProgramData 暂存目录均已清理。

跨进程判定保存在该轮 `assessment.json`。原始日志中 `elevated_target_execution_verified=false` 和 `automatic_control_verified=false` 表示底层输入函数/编排脚本不自行作最终判定，原值保留；最终结论来自 UIA、输入记录、独立目标的 token 和发起端 PID/退出码交叉核对。

这证明当前 Windows build 26300 上“临时 SYSTEM 服务 → 同会话安全桌面助手 → DXGI 捕获 + SendInput”的技术路径可行。当前批准接口刻意限制为专用只读诊断目标；产品仍需把经过身份认证的远端用户决定、APP 归属和安全桌面切换接入这条路径。

### 宿主机第二轮：捕获、展开和取消

**09:06–09:07（UTC+8）的第二轮已验证真实 UAC 像素捕获、鼠标展开详情和键盘取消。** 证据位于 `artifacts/uac-cancel-20261001-02/`。临时 SYSTEM 助手 PID 51004 在 Session 1 的 `WinSta0\Winlogon` 操作 consent PID 48564。

- DXGI 取得两个 3840×2160 输出的真实像素；每个输出跳过 1 个仅光标更新的帧后，收到 `AccumulatedFrames=1`、非零 `LastPresentTime` 的帧。展开前后各保存两张 PNG，主屏画面已目视确认显示真实提示。没有使用 GDI 回退。
- “Show more details” 点击插入 3/3 个鼠标事件，UIA 从 `Show more details` 变为 `Hide details`，截图同步显示展开内容。实际路径字段为 `ExpandedTextLine`，内容严格形如 `Program location: "C:\ProgramData\AnyRemoteUacProbe-...\anyremote-uac-target.exe"`。
- Escape 插入 2/2 个键盘事件；发起端随后返回“操作已取消”，未取得目标进程，也没有生成提权目标结果。PowerShell 的异常包装没有保留原生错误码，所以 **1223 没有被直接观测到**。helper 内的 `uac_outcome_verified=false` 仅表示输入函数不自行判断 UAC 结果；结论结合独立发起端、进程及截图证据得到。
- 服务停止和 bootstrap 退出码均为 0；证据导出经过 SHA-256 比较；服务注册、助手进程和受保护 ProgramData 目录均已清理。

以上取消实验与第三轮批准实验合起来覆盖本机的“是/否”提示。凭据输入型提示、锁屏交互、其他 Windows 版本和网络端到端链路仍未验证。两次全屏 PNG 采样各约 7.7 秒，包含 debug 构建的双 4K 像素检查和文件编码，不能当作实际视频传输或输入延迟。

### 宿主机第一轮记录

`artifacts/uac-control-20261001-01/` 已验证临时 LocalSystem 服务能在 Session 1 的 `WinSta0\Winlogon` 启动 SYSTEM / system IL 助手，并读取真实 UAC 窗口的 UIA 控件树。已识别 `ProgramName`、`ShowHideDetails`、`OkButton` 和 `CancelButton`；折叠状态下尚未取得目标程序完整位置。

这一轮**没有验证自动取消或自动批准**：首次测试由人手误点批准，第二次在助手未发送输入时结束；`helper-finished.json` 的 `attempted_pids` 为空。高完整性诊断目标的运行结果只能证明人手批准后运行。两次各两张 Desktop Duplication 图像均为全黑，且 `LastPresentTime=0`、`AccumulatedFrames=0`，不能记为成功捕获 UAC 像素。微软文档说明仅光标更新时这些字段为零。[DXGI_OUTDUPL_FRAME_INFO](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info)

证据已导出；已确认该轮临时服务不存在、bootstrap 和助手退出、对应 ProgramData 目录已删除。

## 宿主机的人机配合顺序

每轮必须在任何 UAC 弹出前向用户说明完整步骤，并收到明确确认。不能依赖提示出现后的聊天消息，因为安全桌面期间用户看不到消息。授权权限范围与确认当前操作时机是两件事。

每轮安排两次提示：第一次是启动临时助手，用户点“是”；第二次是专用诊断目标，用户保持不动。脚本先启动并确认 watcher 就绪，再触发第二次提示。取消模式展开详情后发送一次 Escape；批准模式展开详情并严格核对固定程序位置后点一次“是”。若 45 秒仍未关闭，用户可点“否”，这不计作自动控制成功。实际运行前须明确说明本轮模式并获得用户确认。

执行入口为 `scripts/Invoke-UacProbe.ps1`，必须传入全新的 `-OutDirectory artifacts\...`，且只能在用户确认上述流程后传 `-UserConfirmedSequence`。`-Action InspectThenCancel` 是默认模式，`-Action ApproveFixedProbe` 仅批准固定诊断程序。确认开关只记录执行者已收到确认，不代替用户确认。脚本自身不会根据取消异常宣称控制成功，仍需检查 helper 的实际输入数及提示前后证据。

宿主机第三轮前的固定目标批准版本已通过全部二进制构建、当时的 9 项纯数据测试（含其他路径、追加参数、描述伪造的拒绝测试）、Clippy 全目标检查，以及脚本语法和未确认时拒绝执行的检查，并完成上述第三轮实测。客机就绪重试修复后的 11 项 UAC 二进制测试见前文。

## 执行结构

1. 宿主机由用户通过 Windows UAC 启动 `anyremote-uac bootstrap`；上述客机实验由已授权的高权限计划任务启动。该程序复制助手及专用诊断目标到 SYSTEM 拥有的 ProgramData 临时目录；目录及 EXE 仅 SYSTEM/Administrators 可写，普通用户可读。目标的 SHA-256 与提权前计算值比较。
2. Bootstrap 创建按需 LocalSystem 服务，启动后立即标记待删除。SCM 在服务停止及句柄关闭后删除注册。默认助手运行期限 240 秒，上限 300 秒。
3. 服务复制自身 SYSTEM 主令牌，启用调用者权限、指定管理员选定且经 WTS 校验的活动 Session ID，以 `WinSta0\Winlogon` 为桌面启动助手。助手必须核对 SYSTEM 身份、system integrity、会话和桌面。
4. 提示出现后，在目标适配器上用 Desktop Duplication 保存安全桌面图像，并读取 consent.exe 的窗口和 UI Automation 结构。等待真实桌面更新、检查像素，并在失败时独立尝试 GDI；DXGI 已在宿主机和客机通过实测，GDI 回退已在客机取消 02 的初始截图中验证。
5. 首次输入实验只发送一次 Escape 按下/释放。必须同时验证输入插入数、提示关闭、发起端收到取消结果，不能仅凭 API 成功认定控制成功。
6. 批准实验只面向专用 `anyremote-uac-target.exe`。它忽略所有参数，只向自身目录创建一次 `target-result.json`，记录自身 token 后退出；没有启动其他程序或执行命令的功能。批准前须识别实际 UAC 程序位置字段，绑定受保护的固定目标，不能以 UIA 树里出现任意同名文本代替验证。

助手的日志、截图和结果保存在受保护目录，没有任意坐标点击或任意命令执行接口。批准模式必须通过首次提权 bootstrap 的 `--allow-fixed-probe-approval` 开启，权限保存在受保护记录中；取消模式无法仅通过修改 inbox 命令启用批准。批准前重新计算固定程序 SHA-256，并持有禁止写入和删除共享的文件句柄，严格比较实际 `ExpandedTextLine` 字段；其他路径、附加参数及只在描述中出现目标路径都不接受。Bootstrap 拒绝非空 inbox，防止旧命令和清理标记影响新实验。

服务对助手有外部退出时限；创建助手后的错误路径会终止并等待该子进程，非零退出或超时会报告失败。实验结束先由普通进程导出证据，再确认 `exported`，bootstrap 核对目录实际位置后清理临时目录。若未确认服务停止，则保留受保护目录并报告延后清理。

## 权限边界

普通管理员、SYSTEM 身份、system integrity、目标 session、window station 和 input desktop 是独立条件。这个实验使用用户显式提权建立助手，不更改 UAC 策略，也不关闭安全桌面。它不是无人授权的提权方式。

`SendInput` 没有原子化的目标 HWND 参数，因此最后一次桌面/前台检查到输入之间仍有竞态。部分插入会在上下文仍吻合时补发释放事件，并记录结果；不能在失败后反复发送 Enter。UIA AutomationId 和文本结构也需按当前 Windows 版本核验。

依据：[DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput)、[UIA security](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)、[CreateProcessAsUserW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessasuserw)、[SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)。
