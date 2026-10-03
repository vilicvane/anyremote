# 本地输入法与远端 TSF 代理预研

2026-10-03。目标是保留客户端自己的输入法和候选栏，让远端 APP 提供编辑上下文并绘制组词。当前完成了 Rust 只读探针和 VM 初测，尚未注册 TIP，也未接入客户端的组合、提交或取消通道。

## 已有产品的对应机制

| 产品 | 官方资料能确认的内容 | 不能据此断言的内容 |
|---|---|---|
| Citrix Generic Client IME | 本地处理输入法，远端 VDA 切到 Citrix IME 作为代理 | 具体 COM 类、内部协议和实现细节没有在这份资料中公开 |
| Horizon 本地 IME 扩展 | 本地 IME 可用于发布应用，服务端不必安装用户的输入法，启用后忽略原有服务端 IME | 用户手册不足以证明其内部与本项目拟议的 TSF TIP 完全相同 |
| Microsoft MS-RDPETXT | 远端编辑控件通过 EditBuffer 在客户端维护文本副本，供本地输入法快速同步查询 | 不能脱离 RDP，直接把 Windows 内置的服务端实现当成通用接口使用 |

来源：[Citrix IME proxy](https://support.citrix.com/external/article/CTX696545/citrix-virtual-app-and-desktop-new-micr.html)、[Horizon 发布应用使用本地 IME](https://docs.omnissa.com/HorizonClient-WindowsGuide-V2312/UseaLocalIMEwithPublishedApplicationsonHorizonWindowsClient)、[MS-RDPETXT EditBuffers](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/e671754f-653f-4cdc-a3f7-67275ba96cde)。这些资料支持采用同类思路；本项目仍使用自己的通信协议。

## Rust 探针与实测

代码在 `crates/tsf-probe/`。`anyremote-tsf-probe.exe` 为指定 PID/HWND 的 GUI 线程安装一次 WH_CALLWNDPROC 钩子，加载 `anyremote_tsf_agent.dll`。DLL 在 APP 线程通过 TF_GetThreadMgr 取得现有管理器，读取焦点文档与顶层上下文，在同步只读 edit session 内查询选区、文字范围和布局。结束后配对 Deactivate、撤销钩子并关闭共享内存。不创建替代文档，不修改文字、选区、组合或输入法配置。

两端均限制为 `ANYREMOTE-LAB`，要求位数匹配；请求校验 PID/TID，共享响应限 32 KiB。默认不返回正文，`--include-test-text` 只用于专门构造的测试文字，读取插入点附近的有限范围。3 秒 SendMessageTimeout 是故障期限，不用于采样、等待文字布局或输入节奏。同步 edit session 被拒绝时直接记录结果，不能把拒绝解释成 APP 不支持 TSF。此探针不是生产环境的安全边界，也不是正式的输入法安装器。

```powershell
cargo build --release -p anyremote-tsf-probe
# 在专用 VM 的交互用户会话中运行；输出路径必须可写。
anyremote-tsf-probe.exe --pid <PID> --hwnd <HWND> `
  --dll C:\AnyRemoteLab\scripts\anyremote_tsf_agent.dll `
  --out "$env:TEMP\tsf-context.json" --include-test-text
```

VM 中使用单独的 Edge 测试窗口，保留用户原浏览器的标签页。测试通过 VM 内的 SendInput 写入专门的中英文文字，探针本身保持只读。

| 实测对象 | 读到的信息 | 观察到的限制 |
|---|---|---|
| Edge Chromium textarea，96 DPI | 非空中英文上下文；UTF-16 选区位置 31、长度 0；屏幕插入范围 `[420,179,420,210]`；view HWND 与目标一致 | 查询的字体名称、point 字号和字重属性均未提供。一次立即读取仍看到旧的空文本，说明还必须处理渲染器异步更新 |
| 标准 Win32 EDIT，96 DPI | 焦点上下文、布局、Segoe UI 字体名称 | 即使测试设置了非空正文与选区，TSF 快照仍给出位置 0、长度 0、空正文；字号和字重未提供。不能把这个适配上下文的 ACP 偏移当成原控件文档偏移 |

这些是当前控件和系统配置下的观察，不代表所有版本或所有输入法的行为。标准 EDIT 的适配结果仍需用正式 TIP 激活后的行为继续核对，不能先宣称它绝不支持完整上下文。Edge 中字体属性缺失，也不意味着 APP 无法按其自身字体渲染 composition。

证据在 `artifacts/tsf-probe-20261003/contexts-unicode.json`、`contexts-final.json` 和 `probe-contexts-final.ps1`。初测修正了 windows-rs 的一个诊断陷阱：成功返回空 COM 接口时，便利方法可能表现为 HRESULT 为 S_OK 的 Error；现在显式区分“无焦点文档/无属性”和真正的失败。IPC 测试覆盖错误目标身份、重名映射、超长响应和恶意长度；工作区测试、Clippy、格式检查通过。

## 下一阶段实现边界

正式方案应由远端 TSF TIP 维护 APP 中的 composition，客户端 text store 连接本机输入法。客户端继续展示本机候选栏，组合文字与显示属性交给远端 APP 绘制，这样换行、字体、富文本和选区替换由编辑器处理。[TSF compositions](https://learn.microsoft.com/en-us/windows/win32/tsf/compositions)

需要先把下列行为做完整，再替换现有客户端的本地预编辑覆盖层：

1. **上下文生命周期。** 用焦点、文档/上下文栈、编辑和布局事件通知更新状态。焦点 epoch、文档 revision、composition ID 与已有窗口几何 generation 分开管理；焦点或窗口改变后拒绝旧操作。无有效上下文时明确回退。
2. **事务与取消。** 开始、更新、提交、取消都有唯一序号和确认。断连、远端点击换焦点、APP 主动终止 composition，以及延迟到达的提交必须有确定结果，不能重复写入或删除已经提交的文字。
3. **本地同步查询。** TSF 同步回调只读取本地文本副本，不等待网络；远端 edit session 内不等待 IPC。网络回复通过事件唤醒 GUI 线程申请异步编辑锁，处理异步 grant、布局暂不可用和文档变更冲突。[RequestEditSession](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession)
4. **信息有效性。** GetTextExt 返回屏幕坐标，可能被裁剪或因布局尚未就绪而失败；候选栏需要按源窗口及图像的同一几何代次映射。字体属性属于可选能力，不能用猜测值标成精确数据。[GetTextExt](https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-gettextext)、[字体属性](https://learn.microsoft.com/en-us/windows/win32/tsf/predefined-font-attributes)
5. **兼容与恢复。** 优先验证 Edge 和 RichEdit，再覆盖 Win32 EDIT、Electron、自绘编辑器；对受保护/密码字段不复制周边正文。连接时仅为目标线程/上下文启用代理，断开恢复用户原输入配置；不修改系统默认输入法。x64 实验不能替代 x86/ARM64 安装与加载验证。

下一项具体实验是 VM 内可卸载的最小 TIP：先验证远端 APP 能原生绘制、更新、提交和取消 composition，再接本地输入法和正式状态协议。当前客户端仍走既有 IMM32/Unicode 提交通路，没有把单次探针读数直接用于生产输入。
