# 传统标签、缩略图与 Peek 验证

2026-10-11，在专用 Windows 11 VM 中运行独立 Rust fixture；源码位于 `experiments/taskbar-tabs/`，证据位于本机 `artifacts/taskbar-tabs-20261011/`。本轮验证传统 `ITaskbarList3::RegisterTab` 路线，现代 Edge 的 `WindowTabManager` 另见 [身份与现代标签报告](taskbar-identity.md)。

## 已验证的链路

| 项目 | 证据与结果 |
| --- | --- |
| 标签注册、顺序、激活与注销 | 在首次发布前安装进程内观察，得到三个代理 HWND 与父窗口关系；重排后为 3、1、2；激活和删除准确更新快照 |
| 缩略图与 Peek 原图 | 拦截真正的 DWM API，原样执行后记录 HRESULT；复制 BGRA、尺寸与 Peek 偏移。独立验证器逐像素核对 fixture 图案 |
| 图像生命周期 | APP 每次提交后立即销毁原 HBITMAP，导出的 owned bytes 仍能创建新的本机 HBITMAP。单元测试核对原件销毁后的复制及再创建 |
| 最小化时请求图像 | 源窗口最小化后仍处理缩略图和 Peek 请求，返回同样的正确图案；不是对最小化窗口做屏幕截图 |
| 实际 Shell 缩略图 | `vm-exclusive.png` 已实际查看，三个原生缩略图显示蓝、红、绿，标题和顺序对应采集结果；实际点击绿色预览触发源标签激活 |
| 实际 Shell Peek | `r2/socket-peek.png` 显示绿色标签的完整 360×220 图案及对应标题，其他 APP 暂时隐藏；与当前父窗口内两个小图案明显不同，确认使用了自定义 Peek 图像 |
| Host 原生镜像 | 新建本机代理窗口并注册到 Host 任务栏，用已复制的远端图像回答 DWM。选择本机代理后，源日志记录相应标签激活，回传快照也更新 active |
| 晚接入 | 先发布再安装观察，能看到后续排序、激活及图像调用，但缺少原始注册关系；导出明确保持 `complete=false`，不拼凑成完整列表 |

首次两组实验共 13 个状态检查点、36 次图像逐像素核对，结果保存于 `verified.json`。后续真实 Shell 与 Host 镜像操作独立保存于截图和 `mirror-events.jsonl`，不混入最初的 oracle 断言。

最终代码另跑两组 `r2/` 回归，仍通过 13 个检查点、36 次图像核对。`r2/mirror-test-result.json` 进一步验证本机操作最小化源窗口、选择标签恢复源窗口、关闭单个源标签，以及关闭／重开 Host 镜像后恢复剩余两个标签。`Test-Mirror.ps1` 只操作自有 Host 代理 HWND，没有控制 Host 键鼠。

## 读取、拦截与资源边界

`ITaskbarList3` 没有传统标签列表、顺序和 active 的完整公共 getter。枚举到隐藏窗口或拿到某张图像，并不能可靠恢复其任务栏父组和历史顺序。UIA 在本轮系统上没有给出原生标签预览的完整结构；原生缩略图实际可见与 UIA 可枚举是两回事。

捕获只针对自有 `tabs-fixture.exe`：线程限定的 Windows hook 加载 DLL；DLL 修改 COM vtable 的四个方法，并修改 fixture EXE 正常 IAT 中的两个 DWM 函数。源程序不是主动把内容交给捕获器，它另外记录 oracle 供交叉核对。DLL 固定到进程退出，避免调用目标卸载后的地址。动态导入、其他模块、并发、32 位、不同 COM 实现和第三方防护不是本轮已验证能力。

图像在原始句柄仍有效时复制，调用者保留并销毁原件；这与微软的 DWM 资源契约一致。若源调用成功但复制失败，模型清除旧图像，避免把旧像素当成当前状态。注册失败、注销失败等失败 HRESULT 不修改模型。

本机镜像仅在图像或顺序实际变化时使 Shell 缓存失效或重排，避免“Shell 请求 → 回传相同快照 → 再次失效”的反馈循环。GUI 从本机缓存立即回答 DWM；实验管理 RPC 在另一进程中执行，不阻塞窗口消息线程。正式传输仍需按请求尺寸和状态版本合并刷新，不能照搬这个 JSON 验收通道。

验收器目前在 Host 操作或 DWM 请求后拉取快照，没有持续订阅源端独立变化；源端自行关闭、重排或改名的实时推送不属于本轮完成项。代理窗口的激活／关闭在同一 UI 线程同步交给源父窗口，原始 Shell 调用和状态修改完成后才返回控制命令，避免立即读取仍是旧状态的快照。

## Peek 与 Shell 实测方法

Peek 的图像采集、原始资源销毁后的重建、偏移及真实 API 返回成功先行通过，随后用实际悬停补齐最终合成画面。微软明确说明：不处于预览中的窗口也可能返回成功，然后丢弃 bitmap。因此单独的 `S_OK` 不作为 Peek 最终显示成功的证据，本轮最终以 `r2/socket-peek.png` 为准。

初次自动测试受到并行 fixture 启闭、诊断进程退出及任务栏位置变化影响。最终在固定窗口集合下，用现有 AppSandbox HvSocket 输入通道直接移动 VM 鼠标，不在悬停期间启闭交互诊断进程；先悬停真实任务栏按钮，再悬停已看见的绿色缩略图，得到完整 Peek。没有修改 Host 或 VM 的 Peek 设置。

## 操作入口

```powershell
pwsh -NoProfile -File experiments/taskbar-tabs/Show-Mirror.ps1
```

悬停 Host 的 **AnyRemote - Tab Previews** 任务栏图标，查看、选择或关闭一个彩色标签。窗口内按钮可以请求源端重排、换图和最小化。关闭 Host 镜像保留源实例，再运行同一入口恢复快照。该入口是专项验收器，尚未接到正式版客户端。

本轮没有验证全部标题更新来源、非零 DWM frame flags、系统菜单的所有操作、Explorer 重启或任意第三方 APP 的完整自动接入。图片尺寸上限也仅覆盖 fixture；不代表正式库的通用限制。

## 官方依据

- [RegisterTab](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-registertab)：代理窗口注册到父组。
- [任务栏扩展](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar-extensions)：标签、缩略图裁剪、预览和切换的职责。
- [DwmSetIconicThumbnail](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticonicthumbnail)：缩略图提交。
- [DwmSetIconicLivePreviewBitmap](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmseticoniclivepreviewbitmap)：Peek 的资源、偏移及成功但不显示的条件。
