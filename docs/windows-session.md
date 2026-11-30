# Windows 会话与 APP 宿主

本阶段把显式选择的 Windows 登录、远端显示、配置启动的 APP 与 QUIC 调试协议接在一起。目标用户必须已登录，开始时处于明确的 Active / Unlocked 状态；锁定、锁态未知或非活动会话在创建 run journal、注册 provider 和发起连接前拒绝，需先在本机解锁。登录身份、凭据和已撤销授权的恢复均由本机管理。默认只允许客户端选择预设启动项。本机可分别用 `-AllowAppSearch` 和 `-AllowLaunchByPath` 开放已安装应用搜索和完整路径启动。[应用启动权限](windows-client-integration.md#搜索已安装应用和按路径启动)

2026-10-29 已完成同会话 APP ↔ 单显示器桌面切换与普通桌面 OLE 捕获／安全取消检查点：`run-11` 八项桌面检查、`ole-product-13/14` 各 20 项原生 OLE 检查及 `regression-11` 的 36 项回归，共 84 项使用同一冻结 host/client 二进制通过。OLE 阶段四轮实际 Claude Opus 5.5 Extra 英文静态审查收尾无剩余阻断发现，详见 [OLE 验证记录](remote-debug.md#桌面-ole-验证记录2026-10-29)。后续协调器桌面检查点又通过启动失败的正式 Recover，以及 `-Desktop` 接管、持键归还和 Stop 后原 APP 保留，见下文。

协调器从受保护的本机配置启动 High 输入助手。同一构建的 Medium03 和 High03 已在 VM 中验证 APP 与桌面切换、持键归还、正式 Stop 和原 APP 保留。High03 的目标 APP 为普通权限，High／Medium 目标的原生输入另有 standalone 验收。产品桌面客户端已接入认证会话、窗口目录、APP 映射及输入。APP 范围和 High 的 OLE、桌面 TSF、UAC 安全桌面和并行视图另行验收。[High 输入助手](windows-input-broker.md) · [客户端接入契约](windows-client-integration.md)

## 状态归属

| 层 | 持有的状态 | 明确边界 |
| --- | --- | --- |
| 公共 `anyremote-windows-session` | 会话 ID、用户 SID、认证 LUID、登录时间，事件缓存及强进程身份 | WTS 事实和显式请求，不授予远端控制，不自动恢复 |
| `apps/windows-session-host` | 本机授权 generation、原始 console/lock 状态、恢复日志、provider 和交互宿主生命周期 | LocalSystem；不接收远端输入，不继承凭据到用户进程 |
| `apps/windows-session-provider` | 一次精确会话连接、原生回调、控制器存活事件 | 独立 CLSID/listener；连接请求、DriverLoad 与实际 Close 分开确认 |
| `drivers/windows-remote-display` | 该远端会话的 IDD 显示设备、监视器和 swapchain | 新硬件 ID；不安装到物理 console，不承担网络视频 |
| `apps/windows-host` | APP 的 Windows Job、强进程/窗口身份、附着与输入/文本清理 | 在目标用户下运行；保留既有媒体子进程隔离 |

Windows 会话 ID、线上 session/connection ID、APP ID、attachment ID、键盘 epoch 和文本 generation 各自管理不同生命周期，不能互换。会话协议只公开原生身份的 SHA-256 摘要，不发送 SID、认证 LUID 或密码。

### APP 视图与源显示器 DPI

协调器为新 run 分配一台专用远端 IDD 显示器。Host 在目标用户会话内核对本次授权、连接时刻、设备实例及目标窗口所在的显示路径。客户端通过 `SetWindowViewport` 提交本地客户区物理尺寸和显示 DPI。坐标和输入先失效，待实际显示 DPI、窗口布局和新采集画面匹配后，Host 回报实测结果。逐显示器 DPI 感知应用可以重新排版，旧式应用仍可能以 96 DPI 绘制。普通 standalone Host 保留原显示缩放，按两端显示器 DPI 换算源客户区。

分离、断连或本机归还时，Host 先收束输入和文本，再核对原显示缩放和受管窗口位置。观察到外部移动时保留本机选择的摆放。已结束的远程登录不能重新取得原设备的控制权。显示恢复未能确认时，清理保持 Pending。同一显示器上的其他窗口也受该显示器缩放影响。正式 Host 已接入协调会话的逐窗口显示路径分配。下面的 A9457 记录覆盖单路径；并行窗口采用不同 DPI 的实测范围见客户端接入记录。[客户端接入](windows-client-integration.md) · [Windows 预研索引](research-reference.md)

普通可缩放窗口收到视口请求后，Host 按实测边框和所在显示器的工作区计算外框。能放下时保留请求尺寸，只沿越界的轴移动到最近的位置。请求太大时先扣除任务栏和边框，再向应用提交能容纳的尺寸。受管会话使用分配给该窗口的显示路径。固定大小及最大化窗口沿用原生尺寸。客户端从 `WindowViewport.size` 读取应用实际采用的客户区，从 `min_mapping_id` 识别该次调整后的画面。`Adapted` 表示显示器采用了请求的 DPI，客户区仍可能受到工作区或应用自身限制。

在 192 DPI 私有桌面上，`cefbb85` 的视口工作线程将测试窗口扩大到 640×480 后，客户区末点 (8076, 2951) 落在所有显示器之外。修复版的工作线程在 3840×2064 工作区内实测了两种请求。保持 354×189 客户区时，外框向左移 32 像素、向上移 16 像素；请求 8192×8192 时，应用实际取得 3814×1993 客户区。正常归还后同一窗口恢复原位。另一轮中，测试程序在归还前从源端另行移动同一窗口，Host 保留了新的位置，两轮中旁边的窗口均保持原样。该对照检查原生几何和归还。双机画面与控件取样方法见[客户端复验说明](windows-client-integration.md)。本机记录在 `artifacts/viewport-offscreen-cefbb85/`。

2026-11-22，`ANYREMOTE-A9457` 上的 `managed-06` 在同一个原生编辑器窗口、同一 attachment 上完成 96→144→192→96→192 DPI。中间的 144 和 192 DPI 两步均为 840×580 物理客户区，编辑器测得字体高度分别为 18 和 24 像素，解码画面与同轮源字形的相关系数均超过 0.999。五次回复各有新的画面映射。从最后的 192 DPI 分离后，同一 PID/HWND 恢复到原 96 DPI、884×681 客户区及 12 像素字体，租约从 Releasing 转为 Available。本轮通过调试客户端发出指定 DPI，保留了预研的同窗口、原生重绘和恢复检查方式。两台物理显示器间拖动产品客户端仍需单独验证。

本机原始证据在忽略目录 `artifacts/desktop-dpi-20261122/managed-06/`。早期 `managed-03/04` 暴露了写入后的短暂窗口观察竞争，`managed-05` 发现 Shell 报告的缩放档位可落后于实际显示 DPI。后端现在按原生有效 DPI、该次配置请求和变更后的新捕获确认结果。

多窗口运行时，IDD 接受逐路径缩放，也接受替换整个拓扑的请求。窗口分离后，Windows 的 DPI 读数可能暂时仍是还原前的值。Host `5a775bd` 在增减显示路径前等待在途缩放得到确认，避免新增第三个窗口时把后台窗口已经提交的还原覆盖。已有显示路径仍可独立操作。回归用例覆盖还原期间增减路径、写入结果未确定和关闭后重新分配同一条路径。见[显示拓扑测试](../apps/windows-host/src/remote_display/topology_tests.rs)。

2026-11-22，独立测试机 `ANYREMOTE-ID4`（26300.9457）的 SetupAPI 发布 `oem3.inf`，正式协调器在原普通用户会话进入 `Active`，软件 Host 实际监听 guest 回环。该次启动使用 `28e9053` 的配套 Host 和诊断客户端，注册 `text-a`、`text-b` 两个原生编辑窗口的启动器。本机启动回执在 `artifacts/windows-id4-20261122/session-deployment-02/ready-handoff.json`。

ID4 的 `stage-dual-oracle` 在一个 QUIC 连接上保留两个窗口。A 在 `DISPLAY1`、B 在 `DISPLAY3` 时，实际 DPI 依次为 A96/B144、A192/B144、A192/B120。原生 EDIT 字体高度对应为 12/18、24/18、24/15 像素。每次更改均收到新的 `viewport_presented`，并从相关的解码帧取样 36 个像素。逐窗分离后，两个原 HWND 及各自文本保留，均回到 `DISPLAY1`、96 DPI、原外框和 884×681 客户区。另一轮 `stage-active-one` 中，B 首次从 96 升到 144 DPI 时，请求 816×552，实际为 810×535。两个回执均保存在 `artifacts/desktop-multi-dpi-20261122/native-proof/`。这些结果覆盖该 VM 内的软件回环和原生编辑器。

在 ID4 的下一次正式 run 中，`79abb65` 包含首次跨 DPI 的非客户区校正，并在判断扩展屏是否空闲时识别 Explorer 自己创建的隐藏输入窗口。两次打开 B 均实际取得 816×552、144 DPI。逐窗关闭仍暴露了另一项问题：A 先恢复到 884×681，关闭 B 后显示器减少为一条，A 又变为 784×496；下一轮 B 扩屏时，后台的 A 回到 884×681。A 始终是同一 HWND、96 DPI，客户端未在这两次拓扑变化时重配 A。复验需在最后一条显示路径完成变化后重新测量所有窗口。原始失败回执在 `artifacts/windows-id4-20261122/connector-regression-01/native-attempt-01/`。

独立对照的第一阶段将一个普通窗口留在主屏、96 DPI。该窗口全程未进入 Host 的授权目录。实验分别在单屏和双屏布局中把它设为 500×360 和 680×480。仅开关 A、B 的映射，该窗口便随拓扑收缩和增长分别恢复了之前的两种尺寸。随后五轮开关均从一屏扩至两屏、再回到一屏；五轮中后台 A 的尺寸都发生了变化，第三轮的 B 也未回到起始几何。另将普通未授权窗口移到扩展屏后关闭所有映射，系统保留了两屏及该窗口的位置和尺寸。旧预研使用固定槽位，直到整个会话结束才归还布局；逐窗开关的行为需单独验证。实测记录在 `artifacts/windows-id4-20261122/connector-control-02/export/control02-export/evidence/report.json`。[预研的多 DPI 与会话交接](https://github.com/vilicvane/anyremote/blob/research/windows-app-remoting/docs/multi-dpi-session-validation.md)

在同一 run 中正常关闭占用扩展屏的对照窗口后，两条路径自然保留。用新连接在这两条既有路径上开关 A、B 两轮，A 为 96 DPI，客户区分别为 752×464、768×512；B 为 144 DPI，分别为 832×568、848×584。四次均取得新画面，各轮打开或关闭 B 后 A 保持原位，全部关闭后两个窗口均回到各自的起始尺寸。这项对照覆盖会话内的固定两屏；新会话启动分配和最终归还本机仍需另验。原始记录在 `artifacts/windows-id4-20261122/connector-fixed-03/export/fixed03-export/evidence/report.json`。

A9457 的 v2 会话通过正式 Return、Stop 和 provider 清理后，在同一 Windows 登录启动 `e8befa5` 的 v4 Host。原有两个测试 APP 保留进程和已加载的旧文本模块。新 Host 沿用本机 QUIC 配对，通过独立 launcher 启动新的普通权限 APP，并为该用户启用了 ABI 2 文本服务。主机 Carbon 的 Win+R 入口已通过原 UDP 转发连接，在新窗口上请求并取得 1768×1362、192 DPI，客户端实际呈现含非客户区的 1772×1422 画面。源端交接回执在 `artifacts/windows-a9457-upgrade-v4-20261122/ready-handoff.json`，客户端回执在 `artifacts/client-complete-20261122/host-carbon-v4-live.json`。

自定义 DPI 会遇到系统取整。`managed-07` 请求 128 DPI，驱动提交 133% 提示，A9457 实际采用 120 DPI，旧实现因等待 128 而超时。当前 Host 优先使用源端已经生效的精确 DPI；需要调整且原档可恢复时选择最接近的标准远端档位。物理客户区按所选源 DPI 与客户端 DPI 的比例换算。源显示、逐显示器感知的窗口和新画面均确认后，精确匹配回报 `Adapted`，邻近档回报 `Adjusted`。无法安全更改显示时沿用 `Preserved`。[微软对远程 IDD 缩放提示的说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ns-iddcx-iddcx_displayconfigpath)

同机 `managed-09` 在同一 HWND 和 attachment 上依次请求 96、128、144、192、128、192 DPI。两次 128 都得到 `Adjusted`，源屏和窗口实际为 120 DPI，本地 840×580 对应源客户区 788×544。远端编辑框在点击后取得焦点，收到数字和退格，文本长度依次为 0、1、0。最后从 192 DPI 分离，源窗恢复到最初的 96 DPI、884×681 和 12 像素字体，租约回到 Available。每步的原生数据、源字形与解码图像保存在 `artifacts/desktop-dpi-20261122/managed-09/`。

两项单独的原生负例使用无视频帧的媒体测试进程，分别在请求超时和等待新画面时分离。普通交互桌面上，冻结包 `CB6C42` 两次都在观察原始窗口恢复时超时，日志缺少当时的等待原因。加入阶段核对和原生观察日志的 `76CF98` 两项均观测到原外框、客户区与 DPI 恢复，租约从 Releasing 转为 Available。在非输入桌面的两代重跑都提前返回 WrongDesktop。旧包两次超时的具体原因仍未查明。原始日志在 `artifacts/desktop-remote-20261122/run-f8a65e6199dc4b9c927151b9dd596d8b/`。

协调器启动交互 host 时显式要求 `TokenPolicy::RequireNonElevated`：令牌不能已提权，完整性不能高于 Medium。WTS 返回的令牌在创建前与进程挂起期间分别检查；不满足时拒绝启动，不自动切换 linked token 或声称已降权。该约束不把低完整性进程变成沙箱。

WTS 通知使用独立线程和单槽合并。收到变更后先失效旧缓存，再刷新原生事实；输入 actor 不等待 WTS 查询。旧缓存失效、本机接回、锁定、登录结束或控制器退出都会撤销该轮授权。撤销先使输入/激活/启动失效，再退休 attachment 和释放资源。迟到 ACK、解锁或 QUIC 重连不会自动恢复它。

## APP 的配置与生命周期

配置为 JSON 数组，使用稳定的 launcher ID；最多 64 个配置、32 个活动 APP，每个 APP 最多 64 个 Job 进程：

```json
[
  {
    "id": "editor",
    "label": "Configured editor",
    "executable": "C:\\Program Files\\Example\\Editor.exe",
    "arguments": [],
    "directory": "C:\\Users\\Example\\Documents"
  }
]
```

路径必须是已存在的绝对路径。远端 `launch` 仅携带配置 ID。宿主挂起创建根进程，加入自己的 Job 后才恢复执行；子进程通过原生 Job 关联跟踪。窗口归属验证持有进程句柄，并重新计算原生 owner 关系；同一 Job 的跨进程 owned window 可加入已授权家族，外部进程不能仅靠设置 owner 混入。

控制台 APP 使用自己的 Windows console 与输入/输出缓冲区，GUI APP 不额外创建 console。APP 不再沿用宿主重定向日志的标准句柄，宿主退出后也无需等待 APP 退出才能收到日志管道 EOF。这里保留普通 Windows 控制台交互，不提供终端协议或重定向的终端数据流。

跨进程窗口的目录归属不扩大底层输入的能力承诺。普通输入仍校验原生前台和桌面；`BeginClick` 的临时置顶与恢复目前只支持同进程 owner 家族，跨进程家族不会绕过这项限制。

APP 没有窗口时仍可运行，根进程退出也不等于 APP 退出。`AppExited` 以 Job 的活动进程归零为准。QUIC 断线会释放输入、退休视图，但保留 APP 与 Job；重连得到同一 APP ID / PID 以及新的 connection / attachment。宿主正常退出也不终止这些 APP，但当前没有宿主重启后重新认领 Job 的机制。通过单例转交给既有进程、脱离 Job 的外部服务或打包 APP broker 不会被自动认领。

`close-app` 向本轮 APP 的独立窗口发送正常 `WM_CLOSE`，保存提示与拒绝关闭仍由 APP 决定。`AppCloseRequested` 表示已请求，只有 `AppExited` 表示进程树已结束；无可关闭窗口会明确报错。它不执行强制结束。原有 `--window` / `--app-window` 是独立的调试授权；其历史 `AppClosed` 只表示该组最后一个已纳入窗口关闭。

独立调试已有本机桌面时，可以直接运行：

```powershell
./scripts/Start-RemoteDebug.ps1 -Mode Host -Launchers C:\AnyRemote\launchers.json -IdentityDirectory C:\AnyRemote\identity -Software
./scripts/Start-RemoteDebug.ps1 -Mode Client -IdentityDirectory C:\AnyRemote\identity -Software
```

这只启动当前登录中的协议宿主，不建立远端显示。若本机明确授权整个桌面，可在 Host 命令增加 `-Desktop`；省略时只能选择已授权 APP/窗口。完整会话入口见下节。

## 安装和完整会话入口

在供一个客户端独占的 Windows 工作区，可给 `Start-WindowsSession.ps1` 增加 `-Desktop -WorkspaceDrag`。直接运行 Host 时对应 `--desktop --workspace-drag`。这个开关默认关闭，由远端操作者在启动时授权。开启后，即使客户端只显示一扇 APP，拖动经过的远端普通窗口也可能收到悬停或投放，包括尚未映射的窗口。

拖到另一扇已映射窗口时，Host 按该窗画面上的落点定位。拖到本地映射之间的空白时，Host 从原按下点计算远端物理坐标，并由 Windows 决定实际接收方。坐标落在所有获准显示器以外时，Host 取最近的可达像素。应用决定在该处接受、取消或拆出新窗。显示拓扑变更会使旧手势的显示器授权失效。

```powershell
cargo build --locked -p anyremote-windows-session-host -p anyremote-windows-session-provider -p anyremote-windows-host -p anyremote-debug-client
```

本轮 x64 MSVC 构建依赖 Microsoft Visual C++ x64 运行库，包括 `VCRUNTIME140.dll`。干净 Windows 镜像未必预装；部署前安装与构建工具链匹配或更新的 [Microsoft Visual C++ Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist)。缺失时可在组件入口执行前出现 `0xC0000135`，不能把它归类为 provider 或 IDD 初始化失败。

IDD 使用独立 WDK 构建与明确的签名证书，见 [驱动说明](../drivers/windows-remote-display/README.md)。provider 和 IDD 的正式名称与旧预研完全不同；安装器记录具体注册/INF 所有权，卸载不覆盖其他组件、不强制删除使用中的设备。正式生产签名、安装发行和 Windows Server RDS 许可不是本轮实验签名的结论。

`scripts/Start-WindowsSession.ps1` 以显式选定的 Session ID 启动 LocalSystem 协调器。收到新目录的 `prepared` 后，先停止 TermService 及本轮记录的依赖服务，确认旧服务实例退场，再注册该目录的 provider，确保服务运行并等待真实宿主就绪。Windows 触发器可能立即重启服务；脚本在停止前持有原服务进程句柄，只有观察到 Stopped，或确认原进程退出且 SCM 报告新的 Running 实例，才继续。单纯 PID 变化不能证明退出，也不会再次停止已经重启的新实例。这个顺序防止新 provider 热加载后又被立即停止。TermService 重载会影响 Windows 会话，启动入口要求显式选择该操作并检查当前会话。它不启用普通 RDP、不修改登录策略。具体参数以脚本的 `Get-Help` 和 [协调器 README](../apps/windows-session-host/README.md) 为准。

管理员须预先显式允许机器的 RDS 连接，`Win32_TerminalServiceSetting.AllowTSConnections` 必须为 1；普通 `RDP-Tcp` listener 可以保持禁用。26300.9457 的旧预研与本轮干净 VM 都观察到：全局拒绝连接时，系统在 `GetSettings` 成功后释放自定义 listener，不调用 `StartListen`。启动脚本只读检查这个前置条件，失败即退出，不修改机器设置或防火墙。

安装好签名驱动、准备好受保护的组件和输入文件后，在远端管理员 PowerShell 7.2 或更新版本中使用以下入口。包装脚本创建自己的 SYSTEM 计划任务，无需手动打开 SYSTEM 终端。`SessionId` 来自当前登录查询；目标必须是当前机器唯一的已登录会话，即使另一个会话属于同一用户也会被拒绝。TermService 必须已运行，脚本不会更改其启动类型。

`Components`、`Inputs` 和 `Runs` 的父目录须预先存在。输入文件及对应目录由 SYSTEM/Administrators 所有，使用受保护 DACL；普通用户不能写入或删除输入，也不能通过删除、改名祖先目录来替换路径。仅关闭继承或保护文件本身不够。组件必须来自同一轮构建；先使用下方只读 ACL 回归入口检查安装器逻辑，再核验实际路径。`NEW_RUN` 与 `NEW_RUN.control` 都不能已存在，脚本不会覆盖旧记录。每次使用新运行目录：

```powershell
$components = 'C:\ProgramData\AnyRemote\Components'
$inputs = 'C:\ProgramData\AnyRemote\Inputs'
$run = 'C:\ProgramData\AnyRemote\Runs\NEW_RUN'
./scripts/Start-WindowsSession.ps1 `
  -Coordinator "$components\anyremote-windows-session-host.exe" `
  -SessionId 1 -RunDirectory $run `
  -Provider "$components\anyremote_windows_session_provider.dll" `
  -HostExecutable "$components\anyremote-windows-host.exe" `
  -IdentityFile "$inputs\server.json" -Launchers "$inputs\launchers.json" `
  -CredentialFile "$inputs\credential.bin" -UserName SelectedUser -Domain MACHINE `
  -Listen '0.0.0.0:47990' -Software -AllowTermServiceRestart

# 等待 ready 后连接客户端；归还与停止是独立操作。
./scripts/Invoke-WindowsSession.ps1 -Action Return -ControlRecord "$run.control\control.json"
./scripts/Invoke-WindowsSession.ps1 -Action Stop -ControlRecord "$run.control\control.json"
# 完成后卸载这一轮 provider 注册，保留日志。下次启动仍使用新目录。
./scripts/Uninstall-WindowsSessionProvider.ps1 -Record "$run\provider-install.json"
```

如果原协调器故障退出，走恢复分支，保留 run、control、安装记录与回执；不要先卸载或删除这些文件：

```powershell
# 不能与仍存活的协调器竞争，也不会创建新的远端授权。
./scripts/Invoke-WindowsSession.ps1 -Action Recover -ControlRecord "$run.control\control.json"
# 仅恢复证明完整后，停止仍存活的原 host；不会终止它启动的 APP。
./scripts/Invoke-WindowsSession.ps1 -Action Stop -ControlRecord "$run.control\control.json"
```

`Return` 等待协调器的 `returned`，然后仍可通过同一连接查询只读状态。`Stop` 要求恢复证明完整，并确认 host 退出；原协调器已故障退出时，由本次 helper 持有精确进程身份独立等待。包装器不会仅凭 journal 的 `Complete` 或已收到 Stop 请求就报告退出成功；旧协调器的异常退出仍保留为历史证据。

包装器按完整 JSON 行读取输出，先扫描再等待受保护的 run 级 auto-reset 事件。runner 完成 stdout/stderr 写入及原子发布退出记录后置位，不依赖长期打开日志文件的目录变更通知，也不定时轮询。事件只负责唤醒，日志及恢复回执才是结果依据；写入故障会发布明确错误，不冒充协调器已经退出。同一 run 的包装器命令必须顺序执行，内核互斥拒绝并发消费者；PowerShell 包装器在同一线程创建和释放该等待对象。事件与互斥对象仅 SYSTEM/Administrators 可访问，原 runner 保留事件句柄供后续 Return/Stop 使用。

已安装并为目标用户启用远端 TSF 时，可给启动脚本增加 `-TextService 'C:\ProtectedTip\anyremote_windows_text_tip.dll'`，对应协调器 `--text-service`。路径必须是已有、受保护的已注册 DLL 原路径；入口不安装、不复制该 DLL。省略时不启用远端 TSF，具体安装前置见 [远端文本](remote-text.md)。

要开放同登录的桌面视图，在 `Start-WindowsSession.ps1` 明确增加 `-Desktop`，或给协调器 `start` 增加 `--desktop`；协调器只将这项本机授权传给普通用户 host。该授权允许完整普通权限桌面交互，包括运行对话框、任务栏和 launcher 列表之外的 APP；launcher 配置约束协议启动命令，不限制桌面系统 UI 的启动操作，普通 UIPI 边界仍然适用。IDD `DisplayReady` 和 APP launcher 配置本身不授予桌面访问。客户端通过 `list-displays` 选择当前 `display_id`，再用 `desktop` 命令或列表切换；它会先确认旧 attachment 的输入/文本清理，再在同一 QUIC 连接上建立新视图。显示拓扑变化会退休原显示身份和映射，需重新选择；当前不提供合并多显示器、改变分辨率或并行 APP/桌面视图。TSF 只服务 APP 视图，桌面文本请求明确返回不可用。

客户端使用配对的 `client.json`；可以先通过 `Start-RemoteDebug.ps1 -Mode Identity` 生成一对独立调试身份，再把 `server.json` 放入远端受保护输入目录。Windows 登录凭据与 QUIC 身份是两种不同输入。启动 GUI 调试客户端：

```powershell
./scripts/Start-RemoteDebug.ps1 -Mode Client -Endpoint 'REMOTE_IP:47990' `
  -IdentityDirectory C:\AnyRemote\ClientIdentity -Software
```

协调器的核心 CLI 为：

```powershell
# LocalSystem 中列出原生身份，显式选择已登录用户。
anyremote-windows-session-host.exe list

# 凭据从隐藏的控制台输入取得；输出仅为机器 DPAPI 密文。
anyremote-windows-session-host.exe protect-credential --output C:\ProgramData\AnyRemote\Inputs\credential.bin

anyremote-windows-session-host.exe start --session-id 1 --run-directory C:\ProgramData\AnyRemote\Runs\NEW_RUN --provider C:\ProgramData\AnyRemote\Components\anyremote_windows_session_provider.dll --host C:\ProgramData\AnyRemote\Components\anyremote-windows-host.exe --identity C:\ProgramData\AnyRemote\Inputs\server.json --launchers C:\ProgramData\AnyRemote\Inputs\launchers.json --credential-file C:\ProgramData\AnyRemote\Inputs\credential.bin --user SelectedUser --domain MACHINE --listen 0.0.0.0:47990 --software

anyremote-windows-session-host.exe return --run-directory C:\ProgramData\AnyRemote\Runs\NEW_RUN
anyremote-windows-session-host.exe stop --run-directory C:\ProgramData\AnyRemote\Runs\NEW_RUN
anyremote-windows-session-host.exe recover --run-directory C:\ProgramData\AnyRemote\Runs\NEW_RUN
```

示例 Session ID、账户和路径必须替换为本次查询的值。输入目录与文件必须受管理员/SYSTEM 保护，不能是 reparse 路径；机器密文仍按凭据管理，不能放进仓库。交互 host 只读自身配置/身份文件，只能写单独的日志子目录。`--log-directory` 将无继承 stdio 的进程日志写到 `host.stdout.jsonl` 与 `host.stderr.log`。

`protect-credential` 在提权交互控制台中运行，输出父目录必须已受保护、目标文件必须不存在；重定向 stdin 会被拒绝。密文绑定生成它的 Windows 机器，复制到另一台机器不能作为登录输入。其余核心 CLI 要求 LocalSystem。直接调用 `start` 不会代替安装脚本：它在 `prepared` 后等待本机安装／服务加载及 InstallationReady，期限为300秒；实际接管确认另有120秒期限。High 的准备／激活期限见 [协调启动](windows-input-broker.md#协调会话启动)。常规操作使用上面的包装入口完成这些步骤。

provider 通知回调不调用 WTS，避免在 TermService 持有内部会话锁时重入。`LogonNotify` 只校验回调 token 的 SID、会话 ID 和原始认证 LUID，并通知独立 worker；worker 在原生连接调用返回后重新查询原登录，撤销或关闭均优先于 `Ready`。协调器随后仍复核完整会话身份和状态。空 token 或身份不符会拒绝启动，`DisplayReady` 本身不授予控制权限；历史成功轮次及本次 Medium03／High03 已验证该正向顺序，不扩展为空 token／错误身份等全部原生负例。

原生键盘/指针操作被接受，或真实用户的文本 Apply 被接纳到异步原生路径后，host 才发送 `InputActivity`；查询、reset、release 与自动清理不算活动。文本此时表示已收到并接纳用户意图，不代表 TSF 编辑已完成；后续拒绝或结果未知仍保留各自的类型化回执。协调器预创建并持有一个名称同时绑定 run ID 和 generation 的 auto-reset 事件：SYSTEM/Administrators 保留管理权限，目标用户仅有 `EVENT_MODIFY_STATE`，TermService 仅有 `SYNCHRONIZE`。host 不能等待并消费通知，provider 不能置位；连续通知合并为一个待处理槽，不排队保存输入，也不新增轮询线程或计时器。事件随最后一个句柄关闭而消失，不作为持久清理证明或新的控制授权。

provider 的既有 worker 消费通知后更新单调活动时钟，`GetLastInputTime` 只读返回距最近消费活动的毫秒数，不调用 WTS、不等待 host。尚无输入时以连接对象创建时刻为基准；正常线程调度延迟不被伪装成精确的输入接收时间。活动不会延长任何启动确认期限，也不会恢复已撤销的会话。host 通知失败会撤权并清理，已经执行的原生输入仍如实返回 Accepted。此前原 VM run04 的 WTS InfoEx 查询 `0x80070078` 与 provider 返回 `E_NOTIMPL` 强相关，尚未确证完整因果链。修正后的原 VM run05 观察到正常 WTS 返回，但未启动交互 host。后续成功的 `ab9457-run-04` 已验证真实输入活动：F24 阶段 provider idle 从 142087 ms 降到 76 ms，随后多次回落到 7–16 ms；持 Shift 阶段从 424807 ms 降到 62 ms。日志关联确认 host 活动反馈被 provider 消费；这些数值不是输入网络延迟测量，Windows 空闲策略行为仍未专项验收。

协调器将接管过渡与已授权运行分开：`Connecting` 期间，原登录的锁定、解锁及 console 断开可属于 Windows 接管流程；初始 console 上的重复 connect 通知也不直接认定为人工接回。已经观察到 Active 且 console 明确属于其他会话后，再回到原 console 会撤销启动。console ID 暂不可用只表示过渡，不能据此判为远端。Ready、DisplayReady 与 WTS 观察统一处理，最终重新核验完整登录身份及 Active/Unlocked/已知非本机 console 状态。Medium 在准入后启动 H；High 在原 console 预先启动 H 完成本机 UAC，准入后才发送 Activate，由 H 核验连接 epoch 和期限，再创建输入 owner。严格运行期撤权规则从已验证的远端准入开始，不以 H 的创建时刻代替。

`session_observed` 记录 phase、revision、causes、snapshot 和决策，另有 `session_refreshing`、`startup_identity_checked` 与 `startup_rejected`。合并通知无法判明接管顺序，或撤销时原生观察仍未完成，会独立持久化 `handoff_ambiguous`；它不等于已确认人工接回。Recover 可继续确认输入清理和实际 Close，但不会自动切 console、锁定用户或宣布 Complete。缺少这个必填字段的历史 journal 使用其对应原版协调器，不把字段缺失推定为无歧义。

## 调试协议与归还

调试客户端的命令栏或 `--stdio` 支持以下 JSONL，`id` 由操作者自行选择：

```json
{"id":1,"cmd":"windows-session"}
{"id":2,"cmd":"launchers"}
{"id":3,"cmd":"launch","launcher_id":"editor"}
{"id":4,"cmd":"apps"}
{"id":5,"cmd":"list"}
{"id":6,"cmd":"close-app","app_id":1}
{"id":7,"cmd":"return-local","expected_revision":1}
```

`app_id` 和 `expected_revision` 必须来自本轮真实回复。`ReturnLocal` 使用 revision 防止把旧 UI 的归还意图应用到已变化状态。`LocalReturnRequested` 仅确认受理；应继续观察 `WindowsSessionChanged` / `windows-session` 和协调器日志。归还完成后客户端仍可查询 APP、窗口与会话，但不能启动、关闭、激活或输入；重新授权必须通过新的本机流程。

正常归还等待键鼠和文本清理完成，然后请求 provider 关闭，并只以原生 `Close` 回调作为确认；最后验证原登录仍属于 console。已确认用户本机接回后不会因为旧记录而重新锁住他。

`journal.json` 在产生副作用前记录意图，以原子替换和同步落盘保存进度。`Pending` 不等于成功；缺少输入/文本清理或 provider Close 证据不会因进程退出而补成 Complete。恢复会重新检查原始登录与 PID 创建时间，拒绝认领复用的 Session ID/PID，也不执行自动重连或强杀 APP。

`Done` 是用于唤醒的内核事件，最后一个持有进程释放句柄后对象会消失，不能充当跨进程退出的持久证据。协调器预创建空的 `provider-close.json`：SYSTEM/Administrators 保留管理权限，TermService 只获内容读写，不能替换文件、修改 ACL 或写父目录。provider 在进入回调前持有该文件句柄；只有实际 `Close` 回调写入并同步落盘后才发出 `Done`。回执上限 4096 字节，绑定 run ID、generation、目标会话 ID/登录时间/认证 LUID/SID、原协调器 PID/创建时间，并记录 provider 进程身份。

恢复先核验受保护路径和完整绑定，随后才把有效回执记为 journal 的 `provider_done`。即使所有 provider 事件已消失，这份证明仍可使用；普通 callback 日志只能辅助诊断。文件缺失、为空、截断、身份不符或可被普通用户改写时都保持 `Pending`。恰逢写入中途的恢复也保守失败，待实际回调完成后可再次显式 `Recover`。启动失败、未加载 provider 或没有 `OnConnected` 日志都不是“没有建立连接”的证明，目前没有这样的替代终结状态。

已经持久化的 `agent_cleaned` 不会因 host 随后退出而失效；恢复只在该证明缺失时重开原 host 作为等待对象。缺少清理证明时，host 退出或 PID 复用仍不能推进完成。有效 Close 回执也不会替代键鼠/文本的清理证明。

`launch_recovery` 是新的必填字段。发起 host 启动前写入 `Unknown`；成功记录已验证的 host 身份后设为 `Clear`。验证失败、主线程从未恢复时，公共 `Error::LaunchCleanup` 保留精确 `ProcessLifetime` 句柄，协调器将独立的 `ProcessLifetimeIdentity`（PID/创建时间）记录为 `Suspended` 并尝试终止；只有确认该进程退出，才能撤回启动意图。Recover 只对这类明确未运行的进程执行强身份清理，不把正常 host 的退出当作 `Cleaned`。身份读取失败、权限拒绝或创建结果不明均保持 Pending，并禁止主动归还 provider/console。缺少该字段的历史 journal 保留对应旧二进制处理，不迁移或填默认值。

已恢复执行的 host 先校验精确登录／协调器身份，并消费本轮仅授予一次的 auto-reset `StartupClaim`；用户句柄只能等待、不能重新置位，重复 host 不会取得清理权。确定尚未创建输入 actor 的配置／初始化失败可由启动守卫确认 `Cleaned`。High 一旦 Hello 可能写出，便禁用守卫的 DropCleaned；此后必须由持有 broker 的启动 slot 或运行时显式确认普通输入／文本清理、认证 Stopped 和原 owner 退出，协调模式继续保留 Control 到 Stop。网络开放与否不能代替该证明。host 与协调器必须同时更新。协调器的失败路径会保存已收到的清理证明，即使 host 已退出；缺少该事件时仍不以进程消失或未见 Ready 推断安全。初始化失败先等待原生线程退出，日志句柄一直保留到终止错误写出，避免启动失败只留下空文件。参数、日志或守卫身份校验本身失败，以及进程突然终止，仍可能没有清理证明，不能自动补写旧记录。

启动准入还要求收到真实 remote-connect 通知，并将处理该通知时查询到的 `connect_time` 与当前连接对照，避免仅凭先到达的远程状态快照提前启动。remote-disconnect 或连接 epoch 改变会撤销此前的准入依据。WTS 通知本身只带事件类型和会话 ID，并不携带连接时间；查询若已跨越另一次重连，仍不能把它当作该连接的原子凭据。这一门槛不保证后续通知已全部排空，启动后的 lock／logoff／本地接管仍会撤权。

本轮实测 provider/console 切换不能保证保留已有锁态；`LockWorkStation` 又是异步请求，终止调用进程不能撤销已提交的锁屏。因此协调器移除了自动锁屏 helper，不接受从锁定状态开始接管，也不以“先锁再连接”或“接回后补锁”声称无暴露。异常记录若原先为 Locked，则保持 Pending，等待用户实际在本机接回和原生 Close 证据；不会主动 Close、连接 console 或锁屏。自动保持或恢复原锁态当前不支持，后续需单独确定平台方案和验收。公共 `Session::lock` 仍是显式原生 API，不参与此自动恢复流程。自定义 provider 使用过的登录不能交给普通 RDP 的已知限制仍在，见 [预研边界](research-reference.md)。

## 验收

本节提供当前范围的操作与验收步骤；各项实际结果及系统版本边界见末节。锁定会话的启动拒绝属于当前验收，自动锁态恢复属于后续范围。先运行无需安装组件的检查：

```powershell
./scripts/Test-WindowsSessionInstallation.ps1
./scripts/Test-WindowsSessionRunner.ps1
cargo test --locked -p anyremote-windows-session-host -p anyremote-windows-session-provider
cargo clippy --locked -p anyremote-windows-session-host -p anyremote-windows-session-provider --all-targets -- -D warnings
```

ACL 脚本只解析替代的安全描述符，不修改本机 ACL/注册表；Rust 测试包括截断和外来回执拒绝、回执句柄释放后重读、持久清理证明与进程退出交错。这些检查不调用 WTS 连接、安装驱动或证明 Windows 已完成真实回调。

`scripts/Test-RemoteApps.ps1` 面向已经启动的协议宿主，检查配置、启动、进程/窗口归属、断线重连保留、正常关闭与退出，输出独立 JSONL 证据；只关闭自己创建的 APP。独立显示、锁定启动拒绝、本机接回及故障恢复需在专用 VM 中结合协调器/provider/驱动证据确认。

```powershell
./scripts/Test-RemoteApps.ps1 -BinaryDirectory .\target\debug `
  -Endpoint 'REMOTE_IP:47990' -IdentityFile C:\AnyRemote\ClientIdentity\client.json `
  -EvidenceDirectory .\artifacts\remote-apps-NEW_RUN -LauncherId fixture -AppFixture -ReturnLocal

# 桌面往返验收入口：host 必须已用 --desktop / -Desktop 授权。
./scripts/Test-RemoteApps.ps1 -BinaryDirectory .\target\debug `
  -Endpoint 'REMOTE_IP:47990' -IdentityFile C:\AnyRemote\ClientIdentity\client.json `
  -EvidenceDirectory .\artifacts\remote-desktop-NEW_RUN -LauncherId fixture -AppFixture -Desktop

# 归还时仍持有桌面按键，并保留原 APP 供 Stop 后独立核对。
./scripts/Test-RemoteApps.ps1 -BinaryDirectory .\target\debug `
  -Endpoint 'REMOTE_IP:47990' -IdentityFile C:\AnyRemote\ClientIdentity\client.json `
  -EvidenceDirectory .\artifacts\remote-desktop-return-NEW_RUN `
  -LauncherId fixture -AppFixture -Desktop -ReturnLocal -RetainAppOnReturn
```

该脚本还会实际附着、解码，并重新捕获 viewer 像素，在断线前后分别验证呈现、不同 attachment 和增长的源采集时间。只有显式 `-AppFixture` 才要求两个测试窗口、固定色板，并发送 F24 验证白色变化后恢复黑色；普通 launcher 不执行这些输入或内容断言。`-ReturnLocal` 默认在 APP 正常退出后请求归还，并检查后续启动被拒绝。完成归还仍需检查协调器的 `returned` 与日志，而不能只凭协议请求被接受。

组合 `-RetainAppOnReturn -ReturnLocal -Desktop` 会保留本轮 APP，在新的桌面 attachment 中持有 Shift 后请求归还，并等待同一授权代际的 `LocalOnly`／`CleanupComplete`。在专用 `ANYREMOTE-LAB` 回环环境增加 `-LocalFixtureEvidence`，会在发送归还前确认本阶段恰好 DOWN 1／UP 0，再从这个新边界核对实际 UP，最终要求 DOWN／UP 各一次。检查发生在客户端退出或清理本地按键前，客户端补发的释放不能充当源端清理证据。归还结果不明时保留 APP 和证据。测试结果中的原进程身份用于后续独立核对：正式协调器 `Return`／`Stop` 完成后确认真实 provider Close、原 console 恢复、原 APP 的 PID／创建时间／token 不变，再对该实例普通关闭。此脚本本身不执行协调器停止或宣称已完成这部分证明。

`-Desktop` 要求同时使用 `-AppFixture`，新增同连接 APP → 主显示器桌面 → 原 APP 检查：Windows 登录/授权 generation 与 APP PID 不变，attachment 换代，桌面物理尺寸与显示 ID/revision 对应，F24 改变解码和 viewer 实际像素，标题栏按下/释放有独立按钮所有权，持键切换后完成清理。仅在 `ANYREMOTE-LAB` 回环端点增加 `-LocalFixtureEvidence`，才自动读取本轮 APP 原生日志并检查 Shift UP、菜单/下拉框、无焦点 reset、隐藏捕获及隐藏 owner 菜单；其他环境须另核对原生回执。隐藏菜单的 Esc/Enter 分开发送 DOWN/UP，核验菜单结束后 UP 仍同步。协议清理状态不能代替原生输入回执；显示拓扑变化后的旧 ID 拒绝仍需端到端验收。

2026-10-29 前一切换检查点的 `run-10` 通过八项 APP/桌面检查，包括隐藏菜单 Esc/Enter 分离 DOWN/UP 的原生回执与同步 ACK；`regression-06` 通过基线 15 项、窗口家族/焦点 13 项、媒体隔离 8 项。两轮使用同一 host/client 二进制，各阶段退出码 0，无强制终止或清理错误。脚本在新的窗口家族按键 DOWN 前等待实际呈现与同步且非 arming 的输入状态，不强制 focus/reset，也不重放被拒绝输入。后续 OLE 最终快照已以 `run-11`／`regression-11` 重跑这两类验收，历史失败与最终结果分别见 [桌面往返记录](remote-debug.md#桌面往返验证记录2026-10-29) 和 [OLE 记录](remote-debug.md#桌面-ole-验证记录2026-10-29)。运行范围仍为普通权限 console host/client、QUIC 回环与软件路径，不证明协调器 provider/IDD 桌面交接、`ReturnLocal`、硬件或跨机器全链路。

2026-10-29 协调器桌面检查点使用 `artifacts/windows-desktop-session-20261029/` 的独立运行记录。`run-03` 的原始 BOM 配置在开放网络前被拒绝，实际错误落盘、无 Ready，协调器保存真实 Cleaned 与 provider Close 后正式 Recover 达到 Complete，独立查询确认原 console；原失败退出码 1 保留。`run-04` 经正式 provider／IDD 取得 3840×2160 桌面，九项 APP／桌面／重连／持键归还检查通过，正式 Return／Stop 均完成。host 退出后，原 APP 的 PID／创建时间／镜像／Medium token 与两个源 HWND 不变，保存证据后仅普通关闭，退出码 0。归还后的 launch 拒绝来自客户端准入，未冒充服务器拒绝。此轮仍为同 VM QUIC 回环、软件编解码和已批准的来宾 IDD 实验开关，不代表硬件、WAN、UAC 或普通 Windows 安装的完整验收；失败历史、配套二进制及审查结论见 [.agents/project-memory/59.md](../.agents/project-memory/59.md)。

在 `ANYREMOTE-LAB` 或隔离对照 VM `ANYREMOTE-A9457` 中，可将 launcher 指向本轮 `anyremote-windows-host.exe`，参数为 `["--app-fixture"]`。它作为独立 APP 创建两个原生测试窗口，可用 F4 隐藏 owner 菜单、F5 隐藏捕获窗口、F6 清除焦点、F7 下拉框、F8 菜单、F9 模态框、F10 新窗口、F11 关闭当前窗口、F24 黑白切换；关闭最后一个窗口后进程退出。每次启动的日志在目标用户 `%TEMP%\anyremote-app-fixture-*`。该入口不需要 stdin，也不向普通用户桌面开放测试注入。F4/F5 不能替代 OLE 验收：正式桌面 OLE 路径另用独立进程 fixture 验证 message-only 捕获、异步 `WM_CANCELMODE` 完成后的语义取消及零 Drop，入口见 [OLE 验收](remote-debug.md#验收入口)。这不扩张 APP scope，也不保证任意第三方源接受取消；拒绝取消时保留隔离，不因期限到达强制松开鼠标。

原有画面/输入、窗口家族、媒体故障和文本回归入口仍见 [远程调试](remote-debug.md) 与 [远端文本](remote-text.md)。`DisplayReady` 仅表示驱动加载回调；显示几何与实际捕获像素必须另行验收。CaptureService 关闭死锁继续通过媒体子进程隔离，不宣称系统问题已修复。

完整会话另需在专用 VM 逐项验收，并保存 `.control` 的 stdout/stderr/exit、`journal.json`、`provider-close.json`、provider callback 和交互 host 日志：

| 场景 | 必须观察的结果 |
| --- | --- |
| 原会话解锁后正常接入、Return、Stop | 同一登录身份；实际远端显示与捕获；真实输入清理；Close 回执；console 恢复；host 退出，APP 不被强杀 |
| 原会话锁定时启动 | provider/连接变更前拒绝，需用户先在本机解锁；不启动自动锁屏 helper |
| 用户本机接回 | 远端立即撤权，无迟到输入或网络重新授权；不按旧锁态重新锁用户 |
| 活动期间原协调器退出 | host 实际释放输入；provider 实际 Close 并持久化；在原事件句柄全部释放后仍能核验回执；缺任一证明则 Pending |
| `agent_cleaned` 已落盘后 host 与协调器退出 | 不再依赖旧 host PID 存活，允许继续 provider/console 恢复；没有该清理证明时不得放行 |
| 启动中止或回执损坏 | 不根据缺失日志推断无连接；空、截断或错身份回执不得报告 Complete |
| 真实输入与空闲统计 | 对照 host Accepted 键鼠输入或已接纳文本 Apply 与 provider `Connection.GetLastInputTime` 的 idle 毫秒值；输入后归零附近再增长，查询/reset/自动清理不重置；活动不能延长启动期限或重新授权 |

故障注入只针对本轮记录的协调器或测试进程，不终止系统服务来模拟成功。当前公共包装器没有“一键制造故障”模式；在受控验收中保留现场，再用 `Invoke-WindowsSession.ps1 -Action Recover` 检查结果。

协调 High 配置可在已安装受保护 helper 后增加 `-Desktop -InputBroker INSTALLED_EXE`。包装器完成 provider 安装／服务重载才发布 InstallationReady；H 在原 console 完成本机 UAC，S 确认远端准入后发送 Activate。启动失败和归还共用合并 Cleaned 屏障，包含文本／普通输入、High Stopped 及精确 owner 退出；旧私有配置／journal 不自动迁移。该联合流程已通过 build04 High03 的延迟 UAC／九项交互／持键归还／正常停止清理与 APP 保留验收；恢复和取消负例独立记录，详见 [High 协调启动](windows-input-broker.md#协调会话启动)。

## 当前验证结果与 IDD 边界（2026-10-29）

代码检查已通过 Windows 工作区全目标测试、Linux 可移植测试、严格 Clippy、Rust 1.88 检查、rustdoc 和新公共 crate 的独立打包构建。后续 provider 生命周期修正另通过 21 项测试、严格 Clippy 与 Rust 1.88；安装 ACL 的 19 项检查、runner 的 20 项检查及 PowerShell/生成 launcher 语法检查也通过。驱动通过 WDK `/W4 /WX` 构建与包验证。以下 VM 结果单独说明实际平台行为，不能由这些代码检查替代。

| 范围 | 已有证据与边界 |
| --- | --- |
| 实际 Close 的持久恢复 | run03 的真实 Close 回执在原事件句柄释放后仍被匹配的协调器验证；Recover 以退出码 0 完成 `provider_done` 与 console 恢复。该轮未创建交互 host，不能替代活动输入/文本清理验收，也不证明后续范围的原锁态恢复。 |
| run04 / run05 | 保留原 `Pending`、`handoff_ambiguous` 和证据；有效 Close 回执不消除接管顺序歧义，也不把旧记录改写成 Complete。 |
| IDD 初始化 | 原 VM 26300.9711 的 run05 在下述 OS 功能门槛失败；独立 26300.9457 VM 的 `ab9457-run-04` 使用同一正式驱动通过 Adapter.Ready、Monitor.Arrival、Frame.Acquired，原生显示查询确认 3840×2160。 |
| 9711 来宾临时绕行后的完整会话 | 2026-10-29，`ANYREMOTE-LAB` 仅保留已批准的来宾功能 58945678 禁用覆盖，正式驱动与宿主配置未改。`run-02` Ready 后，`Apps-attempt02` 六项 APP/真实像素/F24 输入/重连/关闭检查通过，显示为 3840×2160，host 为普通用户 token。`Return-attempt02` 记录源窗口 Shift UP 和 LocalOnly/CleanupComplete；协调器 Return/Stop 完成、原退出码 0，实际 Close 回执匹配且 journal Complete，清理、provider_done、console_restored 均成立，无 handoff 歧义。`AfterHostExit-attempt02` 验证同一 APP/PID/创建时间/token 保留，再普通关闭退出 0。范围限软件编码、VM 内 loopback QUIC 与正常归还，不代表系统修复、硬件编码或跨机网络验收。 |
| 完整会话正常接入与归还 | `ab9457-run-04` 从 Active/Unlocked 接管原登录，真实 LogonNotify token 匹配原 Session/SID/AuthLUID，普通权限 host 成功启动；六项 APP/画面/输入/重连/关闭检查全部通过。随后新 APP 的原生 Shift DOWN → ReturnLocal → 原生 Shift UP、LocalOnly/CleanupComplete 均通过；真实 Close 回执、console 恢复和 journal Complete 已确认，正式 Stop 正常退出。宿主退出后 APP 保留同 PID/创建时间/用户 token，再由普通窗口关闭正常退出；独立查询确认原登录 Active/Unlocked、console ID 恢复且原 explorer 实例未变。自动原锁态恢复不属于当前支持范围。 |
| 控制器异常退出与恢复 | `ab9457-run-05` 再次接入后，用保留的精确进程句柄终止本轮协调器，保留退出码 43781；该轮没有持键或活动 APP。provider 独立写入真实 Close 回执，旧 journal 此时仍为 Active，host 仍存活。正式 Recover 核验回执并完成恢复，随后 Stop helper 按强进程身份确认残留 host 退出；原协调器异常退出不会被改写为正常。独立 SYSTEM 查询确认同一原登录仍为 Active/Unlocked、console ID 恢复。 |
| 独立 APP 宿主 | `app-local-01/acceptance-01` 六项通过，最终 host 又在 `app-local-04-test/acceptance-01` 完整通过：配置启动、两个独立窗口归属、解码与 viewer WGC 实际像素/F24 白黑变化、重连保留 APP ID/PID/强窗口 ID、重连使用新 attachment 且源采集时间增长，以及 `CloseApp` 后实际 `AppExited`。补充验收确认持 Shift 后 `ReturnLocal` 达到 LocalOnly / CleanupComplete，源窗口实际收到 Shift UP。`app-local-05-retention` 确认最终 host 正常退出且 stdout/stderr 都关闭时，APP 仍保留相同 PID、创建时间和用户/session/logon token，随后普通关闭窗口使 APP 正常退出。 |
| 撤权后的服务端准入 | `app-local-02/raw-admission-01` 直接使用 QUIC 协议查询 LocalOnly，再发送 `LaunchApp`，收到服务端类型化 `SessionUnavailable`；未经过 debug-client 的本地准入拦截，也未创建新 APP。 |

独立 APP 这轮在 Windows 26300.9711 VM 的原登录 console 上运行，host 未启用 `--session-control`。结果验证了现有桌面上的 APP 生命周期与 QUIC 画面/输入，不证明独立远端显示、协调器接管或完整会话归还已经成功。

本机保留的操作入口为 `artifacts/windows-session-20261023/app-local-06-live/Open-DebugClient.ps1`，它核对本轮 host 的 PID/创建时间、映像和 UDP 端口归属后打开客户端；`Stop-Host.ps1` 对同一 host 请求正常退出，并保留 APP。这些脚本依赖本机实验 VM 和本轮身份文件，不进入 Git，也不替代上面的通用验收入口。客户端本轮已收到 `Attached` 和实际 `presented=true` 的帧。

run05 环境为 Windows build **26300.9711 / 26H2**、IddCx **10.0.26100.4202**，检查时没有 pending reboot。本轮驱动进程 PID 5108（十六进制 `13F4`）的 WPP 显示：`IddAdapter::Init` 在 `adapter.cpp:260` 因 `DXGK_FEATURE_EXCLUSIVE_ENGINE_ACCESS_INTERFACE not enabled in OS` 抛出 `0x80004005`；随后的 IddCx 异常路径却返回 `STATUS_SUCCESS`，而适配器句柄为空。驱动的空句柄守卫阻止继续使用无效对象，未产生显示，也没有修复该系统路径。证据确认了本环境的直接阻断点，尚不能据此断言其在其他 Windows build 上的表现或功能未启用的系统配置成因。

后续使用与 9457 成功组相同的最终组件、从 Active/Unlocked 会话启动，在 9711 再次复现相同 WPP 错误。精确系统符号与两端只读查询进一步定位到 GPU-PV 宿主与来宾的 Windows 功能启用状态不一致，见 [IDD 初始化调查](windows-idd-initialization.md)。这排除了旧组件和起始锁屏状态作为该次阻断的原因；尚未将临时系统配置绕行视为正式驱动修复。

2026-10-29 的有条件通过结果及导出证据位于 `artifacts/windows-idd-20261029/evidence/`，guest 原记录保留在 `C:\AnyRemoteLab\windows-idd-20261024` 的 `run-02` 及相关目录。Start 在 Ready 后缺少客户端身份文件、首次 Apps 因 helper 无普通用户读取权限而未运行的失败记录均保留；旧 Apps 任务退出 0 且无输出不算验收。补齐测试准备、单文件读取权限及严格错误传播后，使用新的 `*-attempt02` 任务实测通过。私有功能覆盖仍只属于来宾实验，撤销 helper 的只读 Check 不等于已撤销或已完成恢复重启。

独立对照 VM **26300.9457 / 26H2** 使用独立账户、没有网络接口且未迁移原 VM 凭据。它在 `ab9457-run-04` 成功接入同一既有登录并交付真实画面；provider 回调、driver 日志、原生显示、host token 与 QUIC 像素验收相互对应。两台机器的 IddCx 文件版本字符串都是 **10.0.26100.4202**，但文件大小和 SHA-256 不同，不能共用 PDB/TMF 或仅按版本字符串判断二进制相同。该对照确认路线在较旧构建可用，并缩小了当前环境差异；它没有单独证明某个 Windows 更新是全部差异的唯一原因。

对照准备的前三轮分别停在全局 RDS 禁止监听、服务自动重启确认、热加载缺少 manager START 通知，均未到达 IDD，不能当作显示版本对照。正式包装器现在只读检查 RDS 前置，确认旧服务实例退出后才注册；provider 按 StartListen 接受显式 Connect，并以独立且不可复位的 manager/listener 终止事件处理取消。另用写入后显式事件替代延迟的目录更新通知。旧失败 journal 和回执保持原样，未通过重写记录补成成功。

初始化异常优先使用 [微软文档的 IddCx WPP 诊断](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/indirect-display-debugging)。在专用 VM 的管理员终端中，为每次显式连接尝试使用独立 trace 名和新 ETL 路径，在尝试前启动、结束后停止；确保失败路径也执行 stop：

```powershell
$trace = 'AnyRemote-IddCx-' + [Guid]::NewGuid().ToString('N')
$etl = 'C:\AnyRemoteEvidence\NEW_RUN\iddcx.etl'
logman.exe create trace $trace -o $etl -ets -mode circular -max 64 `
  -p '{D92BCB52-FA78-406F-A9A5-2037509FADEA}' 0x0ff4 0xFF
# 核对启动成功后，执行本轮已授权的连接尝试；在 finally 中停止记录。
logman.exe stop $trace -ets
```

ETL 以 64 MiB 环形文件为上限。使用与目标 VM 实际 `IddCx.dll` 精确匹配的微软 PDB 和标准 WPP 解码工具（如 WDK `tracefmt`）读取，不能用另一台机器的符号猜测调用点。按 PID/TID 与时间关联驱动、provider、协调器日志，保留 OS/组件版本、ETL 与哈希；`STATUS_SUCCESS` 或 provider `DisplayReady` 单独都不是显示可用证明。此入口不修改功能开关、注册表或 watchdog，也不尝试绕过已确认的 OS 门槛。
