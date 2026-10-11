# AnyRemote Desktop

Tauri 2 + React + TypeScript 的 Windows 客户端架子。入口以响应式窗口网格展示远端候选窗口及必要操作。当前使用确定性示例数据，没有真实后端、远端画面、文件读取或音频播放。

## 运行

需要 Node.js 22.12+、pnpm 10.29.3、Rust 1.90+，Windows MSVC C++ Build Tools 和 WebView2 Runtime。在 `apps/desktop` 执行：

```powershell
pnpm install --frozen-lockfile
pnpm desktop
```

浏览器预览：`pnpm dev`，访问 `http://127.0.0.1:1420`。浏览器只在同一标签中预览；桌面版创建独立顶层窗口。开发入口共用端口，请勿同时启动。

```powershell
pnpm desktop:build
# src-tauri/target/release/anyremote-desktop.exe

pnpm tauri build
# 另生成 NSIS 安装包；尚未配置产品签名与自动更新。
```

## 验收入口

入口网格随窗口宽度自动调整列数；默认宽度显示 3 列，最小桌面窗口宽度显示 2 列。卡片以应用图标占位，展示窗口标题及应用名，点击映射／聚焦；保留媒体控制、进度和最近文件等功能。菜单不重复提供映射／聚焦，没有可用菜单功能时隐藏菜单。当前提供 6 个示例窗口。

预览与标题分开排列；附加操作均叠放在预览内部，不增加卡片高度。媒体控制及有值时的曲名融入底部渐变遮罩，菜单入口位于右上角，在悬停、键盘聚焦或菜单展开时显示；触屏设备直接显示。进度常驻为底边细线，数值按需显示；媒体与进度共存时数值移到左上角，避免覆盖按钮。覆盖层空白仍可点击映射。

点击更多操作，在该卡片所在行之后展开一个全宽文件区，原卡片及同行窗口保持原位。展开区使用 APP 名称标明归属，选中卡片的边框和收起按钮同步变化；平时不预留空间，展开时将后续各行向下推移。文件按可用宽度分列，少量内容自然收紧，长列表在最多 360 像素／半个视口高度内滚动，标题及关闭映射留在列表外。长文件名和路径省略显示，并保留完整文本提示。进度条始终裁剪在原预览内，与文件区没有重叠。

展开区可用收起按钮、再次点击原菜单入口或 Escape 关闭；点击其他卡片的菜单直接切换内容，点击卡片直接映射并收起。原预览和媒体控件始终可用；曲名文字不拦截映射点击。窗口缩放时文件列表保留滚动位置和焦点，异步命令及外部移除映射后保留有效的卡片焦点。映射窗口头部仍使用原下拉菜单，动作与入口共用。

悬停 **AnyRemote 入口**的任务栏图标，可直接看到各目标顶层窗口的原生预览。点击某个预览会打开独立映射，重复点击会聚焦它；映射后的窗口仍按远端 APP 独立分组。当前预览使用对应应用图标占位，没有真实远端画面。入口预览没有关闭远端窗口的语义。

1. 点击列表中的应用创建本地窗口；重复点击聚焦已有窗口。关闭映射后，列表中的勾选状态消失。
2. 同时打开不同应用，检查任务栏各自分组和图标；AnyRemote 客户端入口单独成组。分组身份由稳定的后端 ID 与 APP ID 决定，同一 APP 的多个窗口共用身份，与标题、窗口 ID 和进程 ID 无关。
3. 打开“音乐”，将鼠标悬停在其任务栏图标上，在 **Windows 原生缩略图下方** 使用上一曲、播放/暂停、下一曲。映射窗口与入口卡片的状态同步；当前没有实际音频。
4. 打开“项目资源”，在映射窗口底部调整演示进度和状态，观察 Windows 任务栏上的正常、暂停、错误、不确定进度。
5. 在入口的 VS Code 卡片菜单中选择 `workspace.tsx`，检查映射窗口标题中的文档选择；映射窗口菜单中也可使用最近文件。这只是应用内菜单；系统 Jump List 尚未接入。
6. 关闭客户端入口，映射窗口继续存在；点击映射窗口的“返回窗口列表”重新打开入口。关闭最后一个窗口后进程退出。
7. 用键盘打开窗口菜单，以 Escape 关闭，焦点返回触发按钮。

映射窗口使用空白画面占位。应用图标是与网格一致的示例 SVG/PNG，后续替换为后端提供的真实图标。映射、媒体和进度只保存在当前进程，关闭映射不代表关闭远端 APP。设置、后端管理、搜索、侧栏及虚构的远端画面均不在当前入口中。

## 架构

| 位置                                           | 职责                                                          |
| ---------------------------------------------- | ------------------------------------------------------------- |
| `src/domain/`                                  | 平台中立的目录、应用、窗口、文档和媒体语义；Zod 校验 IPC 快照 |
| `src/state/`                                   | 先订阅后读取、revision 排序、异步清理、错误重试               |
| `src/adapters/`                                | 桌面 IPC 与浏览器演示适配；UI 不接触 HWND 或传输              |
| `src/demo/workspace.json`                      | 浏览器和 Rust 共用的演示数据                                  |
| `src/ui/`                                      | 窗口列表、最近文件菜单、映射视图和辅助媒体控制                |
| `src-tauri/src/host.rs`                        | 权威状态、动作验证、窗口创建/复用/销毁、跨窗口权限            |
| `src-tauri/src/shell.rs`                       | 原生 Shell 适配入口，在 UI 线程执行 Windows 操作              |
| `src-tauri/src/shell_windows.rs`               | 每个窗口的 AppUserModelID、分组、属性释放                     |
| `src-tauri/src/taskbar.rs`                     | Windows 缩略图媒体按钮、原生消息回调、进度及资源生命周期      |
| `src-tauri/src/launcher_previews.rs`           | 入口任务栏目标预览、原生代理 HWND、点击映射及生命周期         |
| `src-tauri/src/preview_bitmap.rs`              | 按 DWM 请求尺寸生成有界、透明度正确的图标占位位图             |
| `public/app-icons/` / `src-tauri/src/icons.rs` | 示例应用图标源与原生窗口图标                                  |

Rust 宿主维护单一权威状态，递增 revision 的事件同步各窗口；前端忽略迟到快照。动作使用已知标识，映射窗口只能操作自己的窗口和应用媒体会话。没有周期轮询、无界队列、模拟网络等待或自动推进的假进度。

Windows 使用窗口级 AppUserModelID，而非共享宿主进程的默认分组。映射窗口尚无持久重启目标，暂时禁用其固定/重新启动入口；客户端入口不受影响。属性在 `WM_NCDESTROY` 中清空，COM 对象、窗口子类和图标有明确所有权。

入口采用 `RegisterTab` / `SetTabOrder`，每个已发现的顶层窗口对应一个隐藏代理 HWND。代理和入口必须共享显式 AppUserModelID；仅注册父子关系而身份不一致时，即使 API 返回成功，预览也可能不显示。实际映射窗口不注册到入口组。DWM 请求在本机即时回应，不阻塞等待后端；关闭入口会注销并销毁代理，重新打开入口会重建。每次 `TaskbarButtonCreated` 都重新注册，预留 Explorer 重建后的恢复路径，未主动重启用户的 Explorer 验收。

远端窗口自身可能包含多个虚拟窗口或标签；入口始终只展示该顶层窗口的一个预览。源端内部标签采集与映射后的多标签呈现仍由后续模块接入，本轮没有扩展其状态模型。

大量任务栏目标仍有待解决的问题：本机 40 项演示两次在第 26 项 `SetTabOrder` 失败，分别返回 `0x8007007A`、`0x80070057`。该轮 24 项注册成功，用户确认以接近屏幕高度的标题列表显示，观察后已恢复为 6 个示例。失败是否与屏幕可用高度有关尚未证实；原生适配没有添加数量上限，不能把 25 当作 Windows 的固定上限。

媒体工具栏和进度等待 `TaskbarButtonCreated` 后再应用；再次收到该事件时重建呈现。媒体动作由 `THBN_CLICKED` 回到同一宿主动作路径；本地按钮和未来远端事件都应更新统一状态。跨线程排队的媒体更新通过 revision 丢弃旧状态。进度接口返回实际 HRESULT 错误，未就绪时保存最新值等待系统事件。没有通过改变进程 AppUserModelID 来模拟多个应用。

缩略图媒体图标使用白色填充、黑色细描边，避免固定灰色在深色任务栏中看起来像禁用状态；悬停、按下和禁用效果交由 Shell 绘制。此方式遵循 [Windows 缩略图图像可访问性建议](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbarsetimagelist#accessibility)，与客户端 WebView 主题独立。

媒体名称当前来自演示数据，尚未采集真实应用元数据。Windows GSMTC 的 `TryGetMediaPropertiesAsync()` 可读取已接入系统媒体控制的应用发布的 `Title`、`Artist`、`AlbumTitle` 和 `Thumbnail`，后续可按 `MediaPropertiesChanged` 事件更新。该能力不适用于任意应用；`SourceAppUserModelId` 只标识源 APP，不提供 HWND，多窗口下媒体会话与目标窗口的准确关联仍需验证。本仓库尚未完成这条采集路径的实测验收，也不能从任务栏按钮采集结果推导已获得曲名。参考：[媒体属性](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssessionmediaproperties?view=winrt-26100)、[会话接口](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssession?view=winrt-26100)、[源应用身份](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssession.sourceappusermodelid?view=winrt-26100)。

Windows 机制参考：[AppUserModelID](https://learn.microsoft.com/en-us/windows/win32/shell/appids)、[窗口属性释放](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shgetpropertystoreforwindow)、[任务栏扩展](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar-extensions)。

产品单独拥有 Cargo workspace/锁文件，隔离桌面工具链与公共 crates；不依赖 `research/` 或预研 Demo 协议。

## 后续能力

目标是同步或转发远端窗口的系统能力，不局限于在客户端里重画控件。各平台通过 Shell 适配消费同一语义，能力逐项接入，不承诺任意 Windows API 均可透明代理。

- 接入后端的窗口发现、能力协商、状态增量与动作转发；替换演示数据和图标。
- Windows Jump List、通用缩略图工具栏命令、SMTC、覆盖图标及持久重新启动目标。目前媒体工具栏仅实现上述三个标准动作。
- GPU 视频和原始输入由独立原生渲染模块承载；当前 WebView 占位不是已经完成的 D3D11 媒体路径。
- APP/完整桌面切换、UAC 临时视图、输入/IME、音视频、拖放、WebAuthn 与配对认证。
- 其他操作系统的原生 Shell 适配；目前只有 Windows 完成分组、媒体工具栏和进度接口。

## 检查

```powershell
pnpm check
pnpm test
pnpm build
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo test --manifest-path src-tauri/Cargo.toml --locked
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked -- -D warnings
```

测试覆盖快照到达顺序、订阅失败/清理、动作目标校验、媒体回绕、最近文件与映射流程、菜单焦点，以及真实隐藏 HWND 的分组属性和销毁清理。Windows CI 执行检查并构建 release EXE。真实后端和音视频没有验收；Shell 调用成功不等于已经验证所有任务栏设置、DPI 和 Explorer 恢复场景。

本机验收脚本与证据位于忽略目录 `artifacts/desktop-20261010/`，不作为运行依赖。修改示例 SVG 后，可用 `pnpm exec tauri icon public/app-icons/<kind>.svg --output src-tauri/icons/apps/<kind> --png 64` 更新对应原生图标。

2026-10-10：12 项前端测试、7 项 Rust 测试及严格 lint/typecheck 通过，release EXE 构建成功。release 内嵌资源、最近文档选择、窗口复用/关闭、多窗口媒体同步、跨窗口越权拒绝、原生进度 100%/暂停通过自动验收；实际收到 TaskbarButtonCreated，媒体工具栏注册和进度设置成功。桌面操作已核对入口画面、不同窗口图标，以及关闭入口后保留映射并重新创建入口、保留媒体状态。用户确认原生缩略图媒体按钮可点击，播放状态与图标同步；据反馈修正了固定灰色图标在深色任务栏中看似禁用的问题，用户复核新版按钮清晰、状态正常。

2026-10-11：用户确认 AnyRemote 入口弹出层中的目标预览可见，点击可打开独立映射。系统实际请求了 6 个目标的 DWM 图像。新增隐藏 HWND 测试覆盖目标选择、AppID、激活路由、无关闭语义和父窗口销毁清理；位图测试覆盖尺寸边界、透明边缘、原生 BGRA 像素及方向。当前 12 项前端测试、12 项 Rust 测试通过。

同日入口网格重设计：在 320、540、820、1280 像素视口验证无横向溢出、附加功能不增加卡片高度，并检查静止/悬停画面、菜单键盘焦点、最近文件映射、媒体状态同步和触屏操作。本轮浏览器截图及检查脚本位于 `artifacts/desktop-20261011/`，不代表已完成所有原生 WebView 或真实媒体采集场景的验收。

按行展开检查：320、540、820、1280 像素视口下展开区与网格等宽、紧随选中行，不与任何卡片或进度重叠；原行位置及卡片尺寸不变。使用临时添加的 40 项最近文件检查分列、滚动、完整文件访问以及缩放后保留文件焦点和滚动位置；关闭最后映射后的焦点、其他卡片单次点击映射也通过浏览器验收。前端现有 15 项测试通过，包含异步命令失败和外部关闭最后映射时的焦点恢复；几何和绘制检查使用真实浏览器，jsdom 不伪造布局。
