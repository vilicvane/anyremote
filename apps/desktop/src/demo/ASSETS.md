# 真实应用素材

2026-10-13 在 `ANYREMOTE-LAB` 虚拟机的专用普通用户窗口中采集。缩略图由 `PrintWindow(PW_RENDERFULLCONTENT)` 获取真实应用 UI，并按 `DWMWA_EXTENDED_FRAME_BOUNDS` 指定的可见区域排除系统隐形 resize 边；应用内文本、文件夹、网页、几何画布及 30 秒静音音频均为本次创建的示例内容，没有使用主机私人窗口或文件。

| 应用 ID    | 应用             | 应用版本        | 截屏尺寸   | 图标来源                                                                                |
| ---------- | ---------------- | --------------- | ---------- | --------------------------------------------------------------------------------------- |
| `code`     | 记事本           | 11.2607.14.0    | 700 × 890  | Notepad.exe 图标，64 × 64                                                               |
| `edge`     | Microsoft Edge   | 155.0.4283.45   | 1158 × 789 | msedge.exe 图标，64 × 64                                                                |
| `music`    | 媒体播放器       | 11.2607.16.0    | 1004 × 989 | Microsoft.ZuneMusic 包的 MediaPlayerAppList.targetsize-96_altform-unplated.png，96 × 96 |
| `terminal` | Windows Terminal | 1.24.2610.01001 | 1278 × 639 | WindowsTerminal.exe 图标，64 × 64                                                       |
| `files`    | 文件资源管理器   | 10.0.26100.8117 | 858 × 869  | explorer.exe 图标，64 × 64                                                              |
| `design`   | 画图             | 11.2605.81.0    | 1386 × 989 | mspaint.exe 图标，64 × 64                                                               |

可执行文件图标通过 `ExtractIconExW` 的第 0 个大图标导出，复制像素后释放图标句柄。媒体播放器窗口由 `ApplicationFrameHost.exe` 托管，图标取自实际媒体应用包，不使用宿主进程的通用图标。未给透明图标添加统一底板，也未重绘应用界面。Windows 和各应用的名称、标识属于各自所有者；这些资产用于客户端演示中的应用识别。

`public/demo-thumbnails/<application-id>.png` 保留原始捕获尺寸；`public/app-icons/<application-id>.png` 同时供前端和原生示例图标使用。`workspace.json` 保存尺寸和图标地址，应用 ID 沿用现有测试身份，名称与素材对应。

素材是静态捕获，不会随进度或映射动作更新；截图中的播放器按钮是图像内容，不接收交互。24 个列表条目重复使用这 6 份素材以观察滚动；不代表实时远端枚举结果。当前仅保留确定性的演示进度，不再提供示例媒体会话或播放操作；采集这些图片不能证明已经读取了任意应用的媒体或任务栏数据。

本机采集脚本、原始清单及验收截图保存在忽略目录 `artifacts/desktop-20261013/real-assets/`，不包含在产品依赖中；正式接入时由后端提供图标与窗口图像。
