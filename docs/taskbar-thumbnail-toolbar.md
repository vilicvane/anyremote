# 任务栏缩略图工具栏：采集与点击回传验证

日期：2026-10-10。实验 VM：Windows 11 Pro，26H2，build **26300.9457**，x64，普通用户交互会话。源码和复现入口见 [experiments/thumbbar](../experiments/thumbbar/README.md)。这是新增专项预研，不是正式版已经支持任意 APP 的声明。

## 结论

**在 APP 第一次发布工具栏前接入，可以完整捕获原始按钮数据并转发点击；对于已经运行的任意 APP，目前没有可靠的通用完整快照入口。** 进程内拦截能接住后续变化，但不能凭空恢复拦截前已经丢失的顺序、图标和未再更新的字段。

| 路径 | 初始信息 | 后续变化及点击 | 判断 |
| --- | --- | --- | --- |
| 公开 Shell API，无注入 | `ITaskbarList3` 没有工具栏 getter / 枚举接口 | 已知原始 ID 后可发点击通知 | 不满足通用采集要求 |
| UI Automation / MSAA，无注入 | 取决于 Shell 的可访问性实现；没有原始 HICON / HIMAGELIST / APP 按钮 ID 的完整契约 | 部分实现可能可 Invoke；本轮未拿到可操作的缩略图按钮节点 | 只能考虑能力受限的补充，不能作完整数据源 |
| 首次发布前进程内拦截 | 本轮完整获得 ID、顺序、UTF-16 提示、flags、图标像素/掩码、图像列表索引 | 部分字段更新、图像列表替换及点击回传均通过 | 完整路径可行，需正式工程化 |
| 运行后进程内拦截 | 已存在 COM 对象的后续调用可捕获；旧状态缺失 | 后续 Update / SetImageList 可捕获 | 必须明确标为不完整 |
| 运行后触发 APP 重新发布 | 合作测试程序会重发；不合作程序直接忽略 | 重复 Add 的成功 HRESULT 不代表 Shell 重置了当前按钮 | 不可作为通用无损接管方案 |

公开接口及结构约定：[ITaskbarList3](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-itaskbarlist3)、[THUMBBUTTON](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/ns-shobjidl_core-thumbbutton)。截图/OCR 可以提供外观，但不满足本次原始图标、ID 和状态的要求。读取 Explorer 私有结构或拦截它的内部实现未在本轮尝试，也不属于稳定公开 API。

## 实验方式及观测

测试程序使用真实 `ITaskbarList3` 与 VM 的真实 Explorer 交互。它先创建并保留 COM 对象，再让外部控制器按指定时机接入。线程限定的 `WH_CALLWNDPROC` 仅用于在测试程序 UI 线程加载助手；助手修改该实现共享 vtable 中 Add、Update、SetImageList 三个槽。新建对象与原有对象的 vtable 地址一致，原有对象发出的调用确实被捕获。没有在 Host 或 Explorer 中加载助手。

捕获端在原调用返回给 APP 之前复制图像，记录原 HRESULT，状态端按 `dwMask` 合并。测试程序的独立 `oracle_*` 记录只用于逐项校验，导出器和镜像 UI 不读取这些记录。

| 用例 | 观测结果 |
| --- | --- |
| HICON 初始发布 | 顺序 `[701, 11, 4093]`；提示含中文；flags 为启用、禁用、隐藏；像素与提交前 oracle 一致 |
| 原 HICON 生命周期 | Add 返回后立即 DestroyIcon，已复制数据仍可用 |
| HIMAGELIST 初始发布 | 在拥有它的进程内 Duplicate，再提取各图标；原列表在 SetImageList 返回后、Add 之前销毁，采集和 Shell 渲染仍可用 |
| 图像列表替换 | 新列表像素逐项匹配，旧副本保持不变；本机镜像收到新图标 |
| 非顺序部分更新 | 按 `[4093 flags, 701 tooltip, 11 flags]` 更新，最终仍保留原始按钮顺序；未声明字段中的故意无效句柄未被读取 |
| Alpha / 单色图标 | 保留 32 位颜色数据和 mask；单色图标保留双倍高度的 AND/XOR 平面 |
| 资源释放 | 128 次列表快照循环前后，进程 GDI / USER 对象计数相同 |
| 后接入、不重发 | 原始 Add 发生在接入前且原图像已销毁；只能看到部分 Update，无法恢复完整旧状态 |
| 后接入、合作重发 | 能记录重发数据；不能据此宣称它等于现有 Shell 状态 |
| Host 点击到 VM | 本机 WinForms 按钮实际触发 VM 原窗口；收到 ID `701`、notification `0x1800`、LPARAM `0`，计数递增 |

“原始图标”在这里指 APP 提交给 Shell 的 HICON 实现出的像素及掩码；不是还原源 `.ico` 文件及其所有尺寸。HICON、HIMAGELIST 和 HWND 都不是可以直接发送到另一台机器使用的资源。源端同步取得自己的副本并转换为独立字节，接收端创建自己的资源；借用句柄不进入网络协议。

`THUMBBUTTON` 文档明确 Shell 会复制 HICON；[CopyIcon](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-copyicon) 返回的副本由调用方释放。[SetImageList](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbarsetimagelist) 的公开文档没有同等明确的列表释放时点保证，因此“立即销毁原列表仍成功”只记为这个 build 的实测结果，采集实现仍在进程内立即复制。

## 重发并不能保证恢复已有工具栏

`TaskbarButtonCreated` 是正常 Shell 生命周期通知，APP 通常在收到它后发布工具栏；Explorer 重启也需要恢复相关状态。但它不是读取旧状态的查询接口。实验分别使用忽略重复通知和重新初始化两种 APP 行为，已经证明不能假定每个 APP 都会重发。

进一步做了可见状态对照：先把隐藏按钮显示出来，使三个按钮均可见；再提交最初“第二个禁用、第三个隐藏”的 Add。重复 Add 返回 `S_OK`，但任务栏仍显示三个按钮，关闭并重新打开缩略图后也一样。与此同时，单独的 SetImageList 确实更新了图标。

这与 [AddButtons](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbaraddbuttons) 的生命周期约束一致：数量与顺序首次建立后不可用 Add 重置，应使用 [UpdateButtons](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbarupdatebuttons) 修改。不能把调用成功当作重复添加已经改变 Shell 的证明。

据此，实验状态模型默认不完整。只有控制器通过启动时序确认从首次发布开始观察，才允许输出 `complete: true` 并供镜像点击；重复 Add 不覆盖已知当前状态。人工重发用于这次受控诊断，不应自动应用于任意运行中的 APP。真实 Explorer 重启后的新工具栏世代需要重新建模，本轮没有验证自动恢复。

## 无注入探测的证据边界

先枚举了 VM 的可访问性原始树、Explorer 子窗口及显示缩略图时的原生窗口事件。能找到任务栏 APP 项和 XAML 弹出宿主，也能在截图里看到真实工具栏；本轮 UIA 树没有暴露可用的缩略图按钮节点。未把 UIA AutomationId / RuntimeId 当成 APP 的 `iId`，也没有把截图中的图案当成原始图标。

这不能推出所有 Windows build 的 UIA 都无法 Invoke。足以判定不满足完整需求的是：公开 API 不提供所需的完整原始数据契约；本轮探测也没有补齐它。未通过截屏识别、菜单位置猜测或 Explorer 私有内存扫描来掩盖这个缺口。

## 后续正式实现的边界

- 全量采集优先在受控 APP 首次发布之前建立观测。接管已运行程序时，明确区分“完整”“仅后续变化”“不可用”；不能把候选重发升级为完整快照。
- 每个窗口与 Shell 世代分别维护版本化状态。协议携带稳定窗口身份、按钮 ID、有序列表、字段掩码、资源内容和递增版本；不携带进程指针。Windows 通知的按钮 ID 只有 LOWORD，不能悄悄截断更宽的 ID。
- 点击由源端再次检查当前世代、窗口身份、按钮存在性与禁用/隐藏/不可交互状态，再发送 `WM_COMMAND`，HIWORD=`THBN_CLICKED`。本轮点击回传已验证；跨完整性级别需接入已有权限助手，本轮未重新验证。
- 捕获原生资源必须发生在有效生命周期内；后续序列化、网络发送放到有界工作队列。不能在正式 hook 回调中沿用实验的同步 JSON 文件写入。
- 实验只覆盖 x64、普通完整性级别、STA fixture 的已加载实现。x86/ARM64、其他 COM 实现、多线程并发、受保护进程/代码完整性策略、hook 安全卸载、Explorer 重启和第三方 APP 覆盖率均未验证。共享 vtable 的实验不是可发布的通用注入引擎。

本轮确定了数据模型、资源生命周期和晚接入的根本边界。正式 crate 应先抽取有证据的图像快照和状态合并能力；不要把通用注入支持作为已经完成的公共 API 承诺。

## 证据与验收

本机证据位于根目录 `artifacts/thumbbar-20261010/`，被 Git 忽略：

- `verified.json`：原始数据和顺序、部分更新、晚接入与重复 Add 日志校验。
- `mirror-selftest.json`：Host 原生按钮 → VM 原窗口的端到端自检。
- `thumbbar-early-*.jsonl`、`thumbbar-late-*.jsonl`：原始调用及 oracle。
- `thumbbar-repeat-add.jsonl`、`shell-before-hover.png`、`shell-reopened-after-republish.png`：重复 Add 的 HRESULT 与实际 Shell 对照。画面检查为人工视觉检查。
- `uia-*-summary.json`、`hover-console.png`：可访问性探测与工具栏可见性。
- `login-cleanup.json`：实验 VM 一次性登录辅助设置已恢复；没有更改 Host 登录设置。

本地检查：7 个 Rust 测试通过，Clippy `-D warnings` 通过；四组交互会话用例通过。Host 镜像入口及操作说明见 [实验 README](../experiments/thumbbar/README.md#host-acceptance-viewer)。该窗口是独立实验验收 UI，不是正式产品客户端。
