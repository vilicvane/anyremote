# 本地输入法与通用远端 TSF 代理

2026-10-03。Rust 代理输入法已接入测试客户端和 APP host。客户端继续使用用户自己的输入法和候选栏；远端只有一个通用 TSF TIP，把收到的组词更新应用到 APP 的原生 composition。远端不包含拼音、日文或韩文转换器，也不需要安装客户端使用的输入法。

2026-10-09 已追加[管理员 APP 的权限边界验证](ime-integrity-validation.md)：High TSF 原生编辑及 Medium 经 High broker 转发均通过。该结果支持继续使用现有通用 TIP；完整客户端的高权限桥接入口尚未集成，后文早期的权限覆盖范围以这份补测为准。

## 分工与协议

```mermaid
sequenceDiagram
    participant I as 客户端系统输入法
    participant C as AnyRemote 客户端
    participant T as 远端通用 TSF TIP
    participant A as 远端 APP
    A->>T: 焦点、编辑、布局事件
    T->>C: 上下文代次、插入点、周边文本、输入提示
    I->>C: 开始、组词文本、光标、显示属性
    C->>T: Begin / Update
    T->>A: 异步 edit session 更新原生 composition
    A-->>C: APP 画面
    I->>C: 提交或取消
    C->>T: Commit / Abort
    T->>A: 提交或清理 composition
```

Windows 的输入配置文件需要关联 LANGID，因此注册器为已安装语言和常见中日韩语言注册同一个 COM 实现。语言配置文件不是不同的转换算法。生产路径只为目标 UI 线程临时激活代理，断开时恢复该线程原配置；不设置系统默认输入法。

普通按键继续走原始键盘协议。客户端通过 IMM 兼容接口读取系统输入法事件；只有输入法处理的组词和提交走文本事务。IME On/Off、转换键、韩文/日文模式键由本地输入法处理，非组词状态的 Escape 保持原始按键语义。

线协议版本为 **18**。`Begin` 绑定焦点 epoch 和唯一 composition ID；`Update/Commit/Cancel` 使用严格连续序号。文字、光标和属性位置均以 UTF-16 单元计数。拒绝损坏的代理对、越界位置、超长文本、重复提交、序号缺口和旧上下文操作。每次最多 4096 UTF-16 单元；IPC 映射和响应也有独立上限。

韩文等输入法可以在一次组词过程中提交前一段并立即开始下一段。客户端先处理 RESULTSTR，再处理新 COMPSTR；已提交事务的迟到结束通知不能取消下一段。网络或 IPC 超时具有未知结果时，不重发文字。

## 生命周期与位置

远端通过 TSF 焦点、上下文栈、编辑和布局通知更新信息。edit session 使用异步写锁，APP UI 线程不等待网络。连接独立拥有租约事件；即使 host 进程还活着，连接退出也会清理对应 composition。额外监视 owner 进程退出，避免崩溃留下代理状态。Windows 切换输入配置并停用代理后，事件触发的快照会在连接租约仍有效时重新激活它，同时分配新的上下文代次，拒绝旧请求。

取消只清理本事务实际写入的内容。如果 APP 在此期间外部改写文档，保留 APP 的改动。客户端失焦、最小化、源窗口切换、队列溢出和连接结束会释放输入状态并取消自己拥有的事务。清理消息带 composition ID，不能误取消后来的事务。

插入点来自远端 GetTextExt 的物理屏幕坐标，按当前窗口/画面几何代次映射到客户端。布局暂不可用、范围被裁剪或 APP 返回整段矩形时，不把它当成精确插入点；继续使用既有原生/UIA 定位能力。远端 APP 绘制组词，因此字体、换行和富文本继承由 APP 决定。候选栏仍由本机输入法绘制。

本地 IMR_DOCUMENTFEED 只读取已经验证的缓存，不同步查询网络。周边文字有界，并避开被截断的 UTF-16 代理对。密码和敏感字段不发送周边正文。输入范围提示通过 SetInputScopes 传给本机输入法；新增的组词与周边文本诊断在 host 和客户端均省略正文，只记录长度、位置等元数据。IMR_QUERYCHARPOSITION 只回答当前已知光标位置，不猜测其他字符的位置。

整个新增运行路径没有采样定时器或周期轮询。内核事件、窗口消息和条件变量驱动工作；3 秒 IPC 故障期限用于终止无响应请求，不用于输入节奏。测试脚本同样使用事件与有界故障等待。

上下文快照由独立工作线程等待 TSF 读锁，完成后通过事件发布到 host。鼠标按下、窗口恢复等阶段，Chromium 可能延后授予读锁；host 不再为这类读取阻塞后续鼠标抬起、按键或画面更新。请求合并且最多一个读取在途；本机代次会丢弃编辑或焦点变化前的迟到结果，快照完成本身不会触发下一次读取。窗口尺寸和焦点事件继续触发更新。

Windows 可能在会话切换后保留已选中的通用 TIP。接入时允许复用没有 composition、没有控制器租约的服务；新连接分配新的上下文代次并重置事务编号。断开恢复原来的输入配置，即使原配置也是该 TIP。不能仅凭“已选中该输入法”就判定存在另一个控制器。

## 能力回退

| 场景 | 当前行为 |
|---|---|
| 可用的 TSF 编辑上下文、折叠插入点 | 远端原生 composition |
| 选中非空文本，尤其混合富文本 | 保留远端选区，本地组词，提交时通过原有 Unicode 输入替换选区 |
| 标准 Win32 EDIT、没有启用 TSF 的 RichEdit、自绘控件无可靠上下文 | 本地组词和既有 Unicode 提交路径 |
| 只读、密码或敏感字段 | 不发布可写 TSF 能力；敏感字段不发布正文或几何信息 |
| APP 主动终止、焦点变更、旧请求、超时 | 结束对应事务或明确拒绝，不能自动重放文字 |

非空选区回退是实测后的保护措施：把混合粗体/斜体选区先替换成组词，取消时仅恢复字符串，无法恢复 APP 内部全部格式结构。当前代理不声称能够通用地序列化任意编辑器的格式。

RichEdit 还暴露出 CRLF 写入后 composition 范围收缩的问题。适配层先把逻辑换行统一成单个 LF，再按 APP 实际返回的 CR/LF 表示映射光标和属性；保留传输层的原始 UTF-16 内容。只允许等价换行变换，其他截断或替换明确报错。

## 验证结果

环境：Windows 11 x64 VM，Edge Chromium、启用 TSF 的 RICHEDIT50W、标准 EDIT；当前控制台会话，96 DPI。主机自动测试客户端运行在从未切换到前台的独立桌面，实际输入法按键只在 VM 中注入。用户原完整 Edge 的进程与标签页保留。

| 层次 | 已验证内容 | 证据 |
|---|---|---|
| 远端控件 | 13 项：EDIT 回退、原生组词、Unicode/emoji/组合字符、取消、选区保护、重复/缺序拒绝、空文本、换行和 RTL、只读/密码、外部改写、detach | Test-NativeControls-final24.json |
| Edge 基础 | 9 项：真实 DOM composition 事件、选区回退和替换、多行/RTL/emoji、分段提交、焦点变化、只读/密码、detach | Test-Edge-final24.json |
| Edge 编辑行为 | 7 项：混合格式保护、17px Georgia 斜体与光标位置、原生撤销/重做、RTL、富文本字体继承、周边文本边界、owner 崩溃清理 | Test-EdgeExtended-final24.json |
| 本机系统输入法 | 微软拼音 5 项、日文 3 项、韩文 2 项；选词、取消、退格、光标/分节、连续提交、韩文部分结果与后续组词 | local-ime-pinyin-final23.json、local-ime-japanese-final23.json、local-ime-korean-final24.json |
| 完整客户端/host/TIP/Edge 链路 | 提交、取消、客户端崩溃清理、重连；重放上述真实中日韩组词事件，APP 最终文字与预期逐字一致，零拒绝/丢弃 | client-final23-*.json、client-reconnect23-replay*.json |
| 窗口状态 | 组词期间最小化、还原后保持已提交正文，清理未提交内容 | client-minimize23*.json、client-restore23.json |
| 输入配置切换 | 会话切换到其他 IME 后，重新激活通用代理；旧 epoch 的开始请求被拒绝，新输入成功 | profile-recovery24.json |
| 单元与接口 | 事务生命周期、序号溢出、UTF-16/属性边界、IPC 身份/长度/取消、COM 枚举、换行映射、同步查询缓冲区、输入提示、键盘路由、诊断脱敏 | 204 项工作区 Rust tests |

证据位于本地 artifacts/ime-native-20261003/；可重复的脚本与页面在 scripts/ime/。validation-summary.json 保留简短、无用户正文的结果索引。录制器验证的是本机输入法到客户端事务的转换，单独不算远端 APP 端到端证据；表中完整链路重放补上了这一层。

日文测试最初连续切换输入配置后立即发键，仍处于字母模式。分开配置激活阶段与按键阶段，再发送原生 IME On 键，确认得到“日本語”和“今日はいい天気です”。没有在产品路径增加等待或按语言转换逻辑。

最后在独立完整 Edge 浏览器中再次通过真实客户端链路验证提交、取消和重连：APP 原生 composition 可用，提交后正文为 6 个 UTF-16 单元，取消追加组词后保持不变，输入拒绝与丢弃均为 0。证据为 full-edge26-commit.json、full-edge26-cancel.json 和 full-edge26-window.json。浏览器加载 scripts/ime/demo.html，带普通文本、大字号斜体和富文本区域；地址栏和标签页均可正常使用。客户端以不激活窗口的方式打开，用户自行切入试用。

原用户 Edge 进程仍缓存了最早一版实验 TIP DLL，无法在同一进程中直接替换 COM 实现。本轮保留原进程与标签页，使用独立测试配置启动新的完整浏览器。正式安装更新需要处理已加载 DLL 的应用生命周期，不能假定修改注册路径后旧进程立即采用新版。

### DPI、窗口管理与输入法联合验证

第三方演示入口现在同时启用自有会话/远程显示适配和通用 TIP，使用同一组 release 二进制。`Start-LabThirdPartyDemo.ps1` 明确要求 `-ImeAgentDll`，不再分别准备只有窗口适配或只有输入法的演示。客户端仍按实际 DPI 请求远端布局，远端原生窗口重排后采集。

在同一条客户端→host→TIP→完整 Edge 链路上，`scripts/ime/Test-CombinedDpi.ps1` 的 10 项用例全部通过：96/144/192 DPI 原生组词和提交、DPI 变化取消未提交内容、窗口缩放取消、最大化/还原/最小化/还原，以及恢复后继续提交。光标与客户端候选定位锚点在对应物理像素下相差不超过 2px；APP 自有页面的 DOM composition 事件和最终正文独立确认写入，输入拒绝和丢弃均为 0。证据：`artifacts/ime-dpi-20261003/combined-matrix14.json`。

另测组词期间关闭客户端、同一浏览器进程重连：未提交内容被清理，24 个 UTF-16 单元的已提交正文保留；重连后继续提交得到预期的 28 单元正文，零拒绝/丢弃。证据：`reconnect-final28.json`。结束会话后，原演示浏览器回到控制台的 96 DPI、800×500 客户区和原位置，鼠标及修饰键均释放，见 `app-restoration.json` 和 `session-restoration.json`。工作区 Rust tests 增至 205 项，Clippy 无警告。

自动测试在隐藏宿主桌面合成 `WM_DPICHANGED`，实际验证了远端原生 DPI、浏览器 DPR 和窗口重排；它不等于宿主物理跨屏或宿主 RDP 断开重连测试。早期会话建立曾在 Windows 连接阶段失败，发生在 APP host/TIP 接入前；移除 TIP 后一次成功、重新安装后也成功，因此不能据此归因于 TIP。保留相关失败日志，尚未确定这次会话启动失败的根因。

最后从恢复后的控制台状态使用统一入口重新建立会话，保持 TIP 安装，成功接入新的完整 Edge。客户端和远端均为 192 DPI，原生组词与取消正常，零拒绝/丢弃，见 `unified-start28.json`、`unified-client28.json`。旧的两个用户浏览器进程保留。

### 首次组词前的候选定位

旧客户端只在 composition 已开始时响应光标元数据的位置变化。隐藏 VM 桌面的对照验证发现：从第一个输入位置切换到第二个位置后，Windows 的候选排除区仍是 `[80,160,82,208]`，而当前光标映射后应为 `[480,520,482,584]`。读取诊断本身不改变位置；旧版和修复版使用相同的确定性光标输入。证据：`artifacts/ime-first-position-20261003/idle-position-ab03.json`。

现在获焦客户端收到光标元数据后立即更新 IMM 定位，在交给 `TranslateMessage` 处理按键之前再读取一次最新缓存；获焦、移动、缩放和 DPI 变化也更新对应位置。没有增加定时器或延后输入。`Test-IdlePosition.ps1` 的 10 项原生 IMM 缓存检查全部通过，客户端 90 项 Rust tests 和 Clippy 通过，见 `idle-matrix04.json`。这些测试没有显示真实候选窗口；具体输入法首次弹出的视觉效果仍需新版客户端复测。

本次同时保留了旧演示中的其他异常证据：弹出层遮挡引发鼠标目标校验拒绝，以及一次远端 TSF 读取超时。它们不是上述缓存缺陷已被修复的证据，仍需在后续完整交互中单独核对。诊断位置：`artifacts/ime-first-position-20261003/before-client.json` 和 `before-errors.json`。

## 尚未覆盖的边界

- 任意选中文字的再转换：IMR_RECONVERTSTRING/IMR_CONFIRMRECONVERTSTRING 明确返回不支持。需要带文档 revision 的选区协议，不能把旧缓存直接写回。
- 客户端是 IMM 接口接入，尚未实现完整 TSF text store；本轮实测不能代表所有第三方输入法、手写、语音或触摸键盘。
- 尚未验证 x86/ARM64、提权 APP、安全桌面、锁屏期间的 TSF 编辑，以及 Office、Electron、自绘编辑器和跨 UI 线程子窗口的完整兼容性。当前桥接要求进程位数匹配；不同 UI 线程需要独立上下文适配。
- 已覆盖自有远程会话内的 96/144/192 DPI 与活跃 composition 联动；仍需验证宿主物理跨屏和宿主 RDP 重连，尤其输入法自身候选窗口在系统切换后的布局。
- 桥接 hook 与注册器目前仅允许专用实验 VM；安装失败回滚、签名、按用户安装及正式产品卸载器尚不属于这套实验安装工具。

## 代码与使用

crates/ime-bridge/ 提供通用 TSF TIP、异步 edit session、显示属性、进程内桥接、受限 IPC 与 VM 注册器。src/client_ime.rs 管理客户端事务；src/remote_ime.rs 管理连接租约；src/ime_document.rs 和 src/ime_scope.rs 提供本机同步查询与输入提示。src/lab_ime*.rs 仅用于显式开启的 VM 测试模式。

```powershell
cargo build --release --workspace
# 以下安装/卸载只在 ANYREMOTE-LAB VM 中以管理员运行。
anyremote-ime-lab.exe install --dll C:\AnyRemoteLab\ime\anyremote_ime_bridge.dll
anyremote-ime-lab.exe uninstall
# APP host 增加参数；客户端无需安装代理输入法。
anyremote-app-host.exe <既有参数> --ime-agent-dll C:\AnyRemoteLab\ime\anyremote_ime_bridge.dll
# 同时启用 DPI/窗口适配与 TIP 的完整浏览器演示：
./scripts/Start-LabThirdPartyDemo.ps1 -ApplicationRecord <APP记录.json> -ImeAgentDll C:\AnyRemoteLab\ime\anyremote_ime_bridge.dll -Title 'Edge Browser'
./scripts/Show-LabThirdPartyClient.ps1 -Record <返回的run.json>
```

详细复现方法见 scripts/ime/README.md。既有只读探针仍保留在 crates/tsf-probe/；新通路不会把只读探针的偶然快照当作编辑授权。

## 对应机制与资料

已有产品采用相近分工：[Citrix Generic Client IME](https://support.citrix.com/external/article/CTX696545/citrix-virtual-app-and-desktop-new-micr.html) 明确有远端 IME 代理；[Horizon 本地 IME 扩展](https://docs.omnissa.com/HorizonClient-WindowsGuide-V2312/UseaLocalIMEwithPublishedApplicationsonHorizonWindowsClient) 支持客户端处理输入法；[MS-RDPETXT EditBuffers](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/e671754f-653f-4cdc-a3f7-67275ba96cde) 描述本地编辑缓存。这些资料不能证明各产品内部实现完全一致，本项目继续使用自己的协议。

实现依据：[TSF compositions](https://learn.microsoft.com/en-us/windows/win32/tsf/compositions)、[异步 RequestEditSession](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession)、[线程/会话配置激活](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfinputprocessorprofilemgr-activateprofile)、[GetTextExt](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-gettextext)、[SetText](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfrange-settext)、[SetInputScopes](https://learn.microsoft.com/en-us/windows/win32/api/inputscope/nf-inputscope-setinputscopes)、[IMR_DOCUMENTFEED](https://learn.microsoft.com/en-us/windows/win32/intl/imr-documentfeed)。
