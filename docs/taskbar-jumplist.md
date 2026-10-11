# Jump List 获取与远端执行验证

2026-10-11，Windows 11 实验 VM `ANYREMOTE-LAB`，普通交互用户会话。源码是独立、未发布的 MIT Rust workspace：`experiments/jumplist/`。证据在本机忽略目录 `artifacts/taskbar-jumplist-20261011/`。

## 结论

**Jump List 可以分层接入，但不能通过一个公开读取接口完整取得任意运行中 APP 的全部内容。** Recent/Frequent 可以按显式 AppUserModelID 从另一个普通进程读取；传统 COM 发布的自定义分类和 Tasks 需要观察源 APP 的发布调用。另有一条 WinRT 路径可以读回 WinRT 发布的自定义项，本轮已验证，但它没有读回传统 COM 列表。用户固定项属于 Shell 管理的个人状态，既不在源 APP 发布事务中，也没有公开的完整读取接口。

| 内容 | 无注入读取 | 观察发布调用 | 本轮证据 |
| --- | --- | --- | --- |
| Recent / Frequent | `IApplicationDocumentLists::GetList` | 不要求在首次发布前接入 | 两个 APP 身份各读取一个真实文档，发布者退出后独立进程仍可读取 |
| 传统 COM 自定义分类 | 无公开 getter | `AppendCategory` 中复制对象、顺序和分类名 | Beta、Alpha 的顺序及中文分类名保留 |
| 传统 COM Tasks / 分隔符 | 无公开 getter | `AddUserTasks` 中复制链接和属性 | Alpha、分隔符、Beta 的顺序保留 |
| WinRT 自定义项 | `JumpList.LoadCurrentAsync`，有调用身份前提 | 本轮不需要 hook | 新进程、另一个 EXE 文件名、相同显式 AppID 能读回；错误 AppID 返回空 |
| 用户固定项 | 无受支持的公共列表接口 | 不包含在 APP 的发布调用中 | 本轮依据微软接口契约划定边界；没有改变用户固定项，也没有尝试 Explorer 私有内存或文件格式 |

公开接口的范围由微软明确说明：[IApplicationDocumentLists](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-iapplicationdocumentlists)。自定义列表每次都是一次完整替换，调用方在 Begin/Append/Commit 事务中提交：[ICustomDestinationList](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-icustomdestinationlist)。

## WinRT 的读取分支

补充对照发现，不能把旧 COM 接口的限制推广到全部 Windows API。[Windows.UI.StartScreen.JumpList.LoadCurrentAsync](https://learn.microsoft.com/en-us/uwp/api/windows.ui.startscreen.jumplist.loadcurrentasync?view=winrt-26100) 可以读取当前应用的 Items。

在当前 VM 上，未打包的 Win32 Rust 程序设置自有显式 AppID 后，`IsSupported=true`。使用 WinRT `SaveAsync` 发布两个带标题、分组和原始参数的项目，退出源进程；另一个路径／文件名的同一探针 EXE 设置同一自有 AppID 后成功读回两项。换一个随机 AppID 则返回空；清空原 AppID 后新进程也读到空。原生 COM v2 列表在相同 AppID 下返回 `Items=[]`，所以它不是传统 ShellLink 列表的通用 getter。

这证明当前系统上的 WinRT 自有发布内容具备无需前置观察的恢复路径；接口文档定义的是“当前应用”，没有一个任意 AppID 参数。正式实现应隔离辅助进程的调用身份，不能在产品主进程随意改变 AppID。打包应用、隐式系统 AppID、第三方 WinRT 应用以及所有 Logo/移除标记尚未逐一实测；不将本轮两个自有显式 AppID 的实验当成所有应用均可读取的保证。证据为 `winrt-query.json`、`winrt-identity.json`。

## 获取时机与生命周期

与缩略图按钮不同，Jump List 自定义内容的下一次成功完整发布可以恢复当前列表，不必永远追溯第一次发布。本轮 late case 先提交 v1，再安装进程内观察；日志确实没有 v1 的分类和 Tasks。保留的同一 COM 对象随后提交 v2，观察器取得完整 v2。之后 v999 执行 AbortList，导出的快照仍为 v2。

重建模型只在成功 Commit 且已看见完整 Begin 事务时替换快照；失败 HRESULT、不完整捕获和 Abort 都不覆盖现有快照。3 个单元测试分别覆盖这些边界。这里的 late attach 是对自有程序已创建的 COM 对象进行真实 vtable 拦截，不是任意第三方进程的自动注入。程序长期不重新发布时，晚接入仍无法靠此路线获得其既有 custom/tasks。

本轮复制 ShellLink 的目标、参数、工作目录、标题、描述、显示方式、图标资源路径和索引，以及分隔符属性；文本和序列化结果不再依赖 COM 对象寿命。原对象释放、发布进程退出后仍能显示快照。文件型 ShellItem 取得绝对解析名称。非文件 Shell namespace 项、完整 PIDL、额外 ShellLink 属性、动态图标资源、删除项通知和任意第三方对象实现没有由本轮穷尽验证；不能将这个有限字段快照宣称为全保真通用 Shell 对象封装。

## Recent/Frequent 的对照

最初把指向 EXE 的任务链接提交给 SHAddToRecentDocs，公开列表为空。这不是“API 无法读取”的证据：微软注明 EXE 会被最近文档过滤，显式 AppID 还必须与文档类型注册一致。增加 VM 内随机、临时的专用文档类型及 ProgID 后，两个独立 APP 身份的 Recent 和 Frequent 都返回真实测试文件。读取发生在发布者退出之后，读取程序没有装载 hook。

注册只涉及自有随机扩展名和 ProgID；每轮 finally 删除两项，证据里的 `registry_cleanup_confirmed` 都为 true。没有修改 Host 的默认程序，也没有接触用户已有文件关联。参考：[SHAddToRecentDocs](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shaddtorecentdocs)、[AppUserModelID 一致性](https://learn.microsoft.com/en-us/windows/win32/shell/appids)。

## 点击回传与恢复

Host 简化窗口从持久化的 v2 快照显示分类项与 Tasks。点击仅传送自有 fixture 的 opaque token，远端按该 token 找回原持久化 ShellLink，校验目标、参数、工作目录均匹配自有程序，再由 ShellExecute 启动。源进程无需仍在运行；Jump List 的任务本来就可以启动新进程，不等同于向原 HWND 发送按钮消息。

自动验收启动了新的 Host 查看进程，恢复快照并调用两个可见按钮的 Click 处理路径。VM 收到 alpha、beta 两次任务启动，执行日志核对 PID、原始参数、工作目录以及记录数各增加 1。验收入口：

```powershell
pwsh -NoProfile -STA -File experiments/jumplist/Show-Mirror.ps1 -Record artifacts/taskbar-jumplist-20261011/mirror.json
```

每次点击后窗口下方显示远端执行回执。使用的是实验 VM 管理通道，速度不能代表产品延迟。窗口未将远端可执行路径直接交给 Host。这里验证了快照重建与远端执行语义，没有声称已实现本机原生 Jump List、QUIC 重连、任意 Shell verb 或单实例应用自己的启动转发协议。

## 真实 Shell 菜单补测

在 VM 新建一个只设置相同 AppID 的窗口，没有重新发布列表，然后真实右击其任务栏按钮。`native-menu.png` 已人工检查：显示“实验文档”分类的 Beta→Alpha、Recent 的 Document、Tasks 的 Alpha→分隔线→Beta，标题均为 v2，没有已 Abort 的 v999。说明原发布进程退出后 Shell 的原生列表确实保留，且事务导出结果与可见菜单一致。

随后按该截图中的位置点击 **Tasks / 打开 Alpha v2**。远端执行日志从 5 条增加到 6 条，新进程 PID 1976 的参数为 `task <本轮目录> alpha`，工作目录也匹配。它与 Host 简化按钮路径触发同一个源任务语义。`native-click.json` 和 `native-click-receipt.json` 保存前后回执；菜单结束后自有窗口 PID/创建时间核对并关闭，`native-cleanup.json` 确认退出。

UIA 可定位任务栏按钮，但本轮 RawView 遍历没有暴露截图里这些菜单条目，`InvokePattern` 对照没有找到 Alpha；最终点击使用已看见的截图坐标。这是当前构建和遍历方式的结果，不能推广成所有 Windows 版本都没有无注入菜单 UIA。它也不能补上原始命令、图标资源、用户固定项的完整数据契约。

## 验证入口与剩余范围

- `cases.json`：两轮完整原始日志、公共读取结果、事务导出结果及临时注册清理结果。
- `mirror-selftest.json`：Host 恢复的原始快照以及两个真实远端执行回执。
- `verified.json`：可重复断言结果；运行 `node experiments/jumplist/verify.mjs artifacts/taskbar-jumplist-20261011`。
- `winrt-identity.json`：WinRT 原进程发布、改名 EXE 同 AppID 读取、错误 AppID 对照、清空及再次读取。
- `native-menu.png`、`native-click*.json`、`native-cleanup.json`：真实 VM Shell 菜单显示、菜单点击执行与窗口清理。
- Rust 3 个事务重建测试、Clippy `-D warnings`、格式检查和 PowerShell 语法检查。

本轮已验证原生菜单实际显示与点击；大量项目的截断策略、第三方 APP、用户删除和固定项没有穷尽验证。公共能力路线已经足够明确：传统 COM 内容保存成功发布的版本化快照，WinRT 内容尝试独立身份上下文中的读取，按 APP 身份区分不同远端，客户端展示 local proxy 命令并回传远端执行；固定项和未观察到的自定义内容要明确标为不可得，不能用 recent/frequent 冒充完整列表。私有 Jump List 文件格式解析需要另行权衡兼容性，当前未选用。
