# 输入法验证脚本

这些脚本仅在 `ANYREMOTE-LAB` 专用 Windows VM 内操作窗口，要求 PowerShell 7。不要在宿主默认桌面运行输入注入。主机可通过已有 `Invoke-LabInteractiveTask.ps1` 执行它们；安装、卸载 TIP 和 Windows 语言组件需要 VM 管理员。普通 APP 编辑验证使用普通交互用户；明确的 High APP 对照使用同会话高权限调用，不能用提权运行替代普通 APP 的权限验证。

管理员 APP 的小范围对照见 [权限边界验证](../../docs/ime-integrity-validation.md)。`Start-NativeFixtures.ps1 -Record` 和 `Test-NativeControls.ps1 -FixtureRecord` 可指定独立清单；`Test-IntegrityRelay.ps1` 必须以 Medium 运行，由另一个 High `ime_integrity_probe` 提供固定目标的 TSF 桥接。它们是实验入口，尚未接入普通 GUI 客户端的高权限 IME 路径。

## 远端代理

1. 构建 release workspace，把 `anyremote_ime_bridge.dll`、`anyremote-ime-lab.exe`、`anyremote-text-fixture.exe` 复制到 VM 固定实验目录。安装 DLL 后，重新启动仅属于测试的 APP，避免 COM 缓存继续加载上一版 DLL。
2. 运行 `Start-NativeFixtures.ps1 -Binary <fixture.exe>`。它创建 EDIT 与启用 TSF 的 RichEdit，记录 PID/HWND 到当前用户 `%TEMP%\ime-fixtures.json`。
3. 用独立 Edge profile 打开本目录 `fixture.html`，把窗口身份保存为 `%TEMP%\ime-test-edge.json`，内容包含 `Pid` 和 `Hwnd`。必须使用专门测试窗口；基础与扩展测试会用 F5 重载、F8 切换自有页面的案例。
4. 依次运行 `Test-NativeControls.ps1`、`Test-Edge.ps1`、`Test-EdgeExtended.ps1`，均传入 `-Cli <ime-lab.exe> -AgentDll <bridge.dll>`。`-WindowHelpers` 默认指向实验环境已有的 `thirdparty-window-diagnostics-v2.ps1`。每项输出 `case/passed/data/error`；出现 false 不能视为整轮通过。

`Test-ProfileRecovery.ps1` 另需 `-RecorderTools <RecorderTools.ps1>` 和运行中的 VM 录制器。它通过测试录制器切换会话级输入服务，确认代理恢复且旧 epoch 被拒绝。CLI 的 `wait-context` 等待实际 TSF 事件，只有故障期限，没有周期轮询。仅改变 HKL 可能保留同一个通用 TIP，因此不能用 HKL 改变代替停用证据。

Edge 页面将专用测试数据写入窗口标题，测试用 WinEvent 等待变化。没有浏览器调试端口、网络页面注入或固定间隔等待。页面本身用 requestAnimationFrame 报告布局完成；这是测试页面的渲染通知。

例如从宿主把脚本作为普通用户任务运行，参数路径需由调用者明确指定：

```powershell
$code = Get-Content scripts/ime/Test-Edge.ps1 -Raw
$guest = '& {' + $code + "`n} -Cli 'C:\AnyRemoteLab\ime\anyremote-ime-lab.exe' -AgentDll 'C:\AnyRemoteLab\ime\anyremote_ime_bridge.dll'"
$results = ./scripts/Invoke-LabInteractiveTask.ps1 -Script $guest -TimeoutSeconds 90
$results | ConvertTo-Json -Depth 24 | Set-Content edge-results.json
if ($results | Where-Object { -not $_.passed }) { throw 'IME validation failed' }
```

## 客户端系统输入法

`--lab-ime-record --enable-diagnostic-commit` 是 VM 专用客户端模式。它运行真实窗口、真实 IMM 输入法消息处理和真实客户端事务队列，但接收端是确定性的文档录制器，**不是远端 APP**。模式依然需要已有的 `--vm/--service/--token-file/--out` 参数；它不连接网络，也不读写其他 APP。启动后把 `pid/hwnd/out` 保存到 `%TEMP%\ime-recorder.json`。

VM 需要微软拼音、日文 IME、韩文 IME 和对应 Language.Basic 组件。保存原用户语言列表，验证结束后恢复；不要改宿主语言配置。把本目录全部 PowerShell 文件复制到 VM 同一目录。

```powershell
./Test-LocalIme.ps1 -Phase Activate -Language Japanese
# 激活调用返回不代表系统 IME 的异步输入模式切换已完成。
# 单独启动按键阶段；不要在产品代码里加固定延迟。
./Test-LocalIme.ps1 -Phase Run -Language Japanese
```

对 Pinyin、Japanese、Korean 分别执行。测试会在 VM 的可见录制器窗口中发送原生按键；Run 阶段 finally 恢复激活前的输入配置。关闭录制器也恢复配置。候选词预期使用本次干净实验环境的微软词库；个性化词库改变候选顺序时，应核对实际候选，不能简单把断言改成“有提交即可”。

`Test-IdlePosition.ps1 -Binary <client.exe> -TokenFile <既有令牌文件> -Out <新的目录>` 验证尚未组词时的定位。脚本在 VM 创建从不激活的桌面，使用两个确定性光标位置，覆盖切换输入位置、窗口缩放/移动、DPI 消息和重新获焦。只读 `ime_position_probe` 在客户端所属 UI 线程读取原生 `CANDIDATEFORM/COMPOSITIONFORM`，不会为测试主动纠正坐标。10 项检查均在开始 composition 之前执行；这属于原生 IMM 定位缓存验证，不代表实际候选弹窗或远端 APP 的端到端验证。等待使用文件事件，结束时关闭本轮录制器。

脚本同时检查客户端状态和最终 UTF-16 提交内容，避免把输入模式错误产生的空格误认为日文通过。韩文检查同一次 composition 中的部分提交。录制 JSONL 包含自有测试文字，只在显式实验模式启用。

## 完整链路

使用 `Start-LabSelectedAppHost.ps1 -ImeAgentDll <VM DLL>` 启动真实 host，连接常规客户端。宿主自动验证必须使用 `LabIsolatedClient.ps1` 创建从不激活的测试桌面；不要用宿主 SendInput。

客户端显式开启 `--enable-diagnostic-commit` 后，可使用 `IsolatedViewer.ImeOn` 发送带源 PID/HWND 的 `ime_begin/ime_update/ime_commit/ime_end`。这些诊断入口复用真实事务队列和传输，不绕过 host 编辑校验。用 Edge 页面标题独立检查 DOM composition 和最终文字；不能仅凭客户端 ACK 宣称 APP 写入正确。

本轮还覆盖了客户端崩溃后清理、重连、中日韩真实事件重放，以及组词期间最小化/还原。结果索引见 `validation-summary.json`，完整本地证据位于仓库的 `artifacts/ime-native-20261003/`。

结束后关闭只属于本轮的录制器和测试 APP，恢复 VM 用户语言列表，检查修饰键/鼠标全部释放。保留用户原来的完整 Edge 进程和标签页。实验 TIP 可通过 `anyremote-ime-lab.exe uninstall` 卸载；宿主客户端不需要安装它。

## DPI 与窗口状态组合

统一演示使用 `Start-LabThirdPartyDemo.ps1 -ApplicationRecord <记录> -ImeAgentDll <VM DLL>`，默认取 `target/release`，同时启动自有远程会话、远程显示布局和 TIP。`Show-LabThirdPartyClient.ps1 -Record <run.json>` 不抢占宿主焦点；用户关闭客户端后，既有 watcher 恢复会话、APP 窗口尺寸和 DPI。必须使用与 APP 已加载版本一致的 DLL；更新注册后应新建专用测试进程，保留用户原浏览器。

把 `dpi-fixture.html` 复制到 VM，用独立 Edge profile 打开并保存 PID、HWND。连接启用了远程显示和 TIP 的 host；宿主测试客户端放在 `AnyRemoteValidation-` 隐藏桌面，并开启 `--enable-diagnostic-commit`。待页面空文本框获得焦点后运行：

```powershell
./scripts/ime/Test-CombinedDpi.ps1 -ClientLaunch <隐藏客户端launch.json> -ApplicationRecord <APP记录.json> -Out <新的结果.json>
```

测试合成客户端 DPI 消息，检查远端实际 DPI 和浏览器 DPR，不修改宿主显示器。页面只包含自有测试文字，以紧凑窗口标题报告 DOM 状态。10 项覆盖组词、提交、缩放、最小化、最大化和还原；还原后的原始 End 键会收起连续快速点击形成的原生双击选区。等待均由诊断文件事件驱动，只有失败期限。

最新组合证据位于 `artifacts/ime-dpi-20261003/`：`combined-matrix14.json`（10 项）、`reconnect-final28.json`（同 APP 重连继续输入）、`app-restoration.json` 和 `session-restoration.json`（断开恢复）。这个测试驱动注入的是客户端真实事务入口，系统中日韩 IME 的按键转换覆盖仍由前面的本机系统输入法用例提供。
