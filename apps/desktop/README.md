# AnyRemote Desktop

Windows 客户端以 Carbon 风格的搜索弹层列出各远端的授权窗口。入口使用 Tauri 2、React 和 TypeScript，映射窗口由 Rust 原生线程接收 Windows Host 的 QUIC 会话、解码 H.264 并呈现。浏览器预览使用示例目录。

## 运行

需要 Node.js 22.12+、pnpm 10.29.3、Rust 1.90+、Windows MSVC C++ Build Tools、CMake 和 WebView2 Runtime。构建会从锁定的源码静态编译 libopus。请将 CMake 加入 PATH，或用环境变量 `CMAKE` 指向 `cmake.exe`。在 `apps/desktop` 执行：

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

## 连接 Windows Remote

先在目标 Windows 登录中启动正式 `anyremote-windows-host`，明确授权测试窗口或应用。客户端使用为该 Host 签发的 `client.json`。Host 的授权配置与身份生成步骤见[客户端接入契约](../../docs/windows-client-integration.md)。

直接打开 `anyremote-desktop.exe`。首次打开停留在搜索界面，点「添加远端」，填写名称、IP 和端口，选择对应的身份文件，再点「保存并连接」。IPv6 地址使用 `[地址]:端口`。客户端在当前 Windows 用户的配置目录保存远端信息及所选文件的路径，身份文件需要留在原处。

从搜索栏进入「管理远端」可以添加更多远端，分别连接、断开、编辑或删除。每份配置都有独立的「启动时自动连接」选项，默认开启。添加时立即尝试连接，之后打开客户端只会自动连接开启该选项的远端。断开某个远端会收起它的映射。多个在线远端的窗口可在同一入口搜索。

开发或自动化环境也可从仓库根目录传入临时连接。若已有客户端实例，先从托盘退出，新的进程才会读取本次调用的环境。

```powershell
./scripts/Start-DesktopRemote.ps1 -Endpoint '192.0.2.1:47990' -ClientIdentity 'C:\AnyRemote\client.json'
```

将示例地址和文件路径换成本次部署值。客户端优先使用硬件；图形设备或解码器不支持所需的硬件路径时会尝试软件路径。联调时可用 `-Software` 直接选择软件渲染和解码。开发版本也可以设置 `ANYREMOTE_REMOTE_ADDRESS`、`ANYREMOTE_REMOTE_IDENTITY` 和可选的 `ANYREMOTE_REMOTE_SOFTWARE=1` 后运行 `pnpm desktop`。启动脚本只给子进程设置这些变量。启动时已有同地址的已保存配置时，客户端按该配置的自动连接选项处理。

- 用 Win+R 唤起入口，搜索窗口名或应用名，按 Enter 打开。再次选择同一项会聚焦已有映射。同一条认证连接最多保留四个独立 APP 窗口。每个映射拥有自己的本地窗口、视频解码器和任务栏身份。输入交给当前选中的窗口。选择“远端桌面”会归还应用映射并打开选定显示器；重新选择应用可回到同一远端实例。
- 标题和窗口增减随目录事件更新。允许整桌面访问的 Windows Host 会列出同一普通桌面上已打开的独立应用窗口，包括已经最小化的窗口。在首页选择窗口即可映射原实例。仅授权特定应用或窗口的 Host 按授权范围提供列表。选中已最小化的目标时，客户端先请求远端还原，再按实际客户区尺寸映射。菜单和有 owner 的弹层随所属窗口呈现。缺少应用名称时，列表用进程号标识来源。
- 关闭映射窗口或在入口使用“关闭映射”会分离画面，远端应用继续运行。断线时收起对应远端的窗口及映射，连接失败原因可在「管理远端」查看。重新连接后客户端会读取新的目录。
- 列表显示远端窗口的图标和可用的任务栏进度。启动项优先使用关联窗口的图标，未运行的应用可从支持的 Host 读取程序图标。浏览列表时，客户端预取可见窗口的缩略图并缓存最近使用的画面。移动高亮立即显示已有预览，后台更新完成后再换图。
- 悬停入口的任务栏图标可预览授权窗口，点击缩略图会打开或聚焦对应映射。源窗口在后台请求任务栏提醒时，对应的本地后台窗口闪烁一次，当前键盘焦点保持原位。
- 输入应用名时，已有窗口排在可启动的应用前面。预设启动项始终按远端授权列出；启用 `--allow-app-search` 的 Host 还可返回应用目录中的匹配项。同一应用出现在多个远端时，选择带目标远端名称的结果并按 Enter。客户端会等待这次启动的应用出现独立窗口，再打开映射。
- 输入目标电脑上的完整路径（例如 `C:\Windows\System32\charmap.exe`），即可在启用 `--allow-launch-by-path` 的 Host 上启动。只有一台符合条件时按 Enter 即可，多台时先选择远端。路径只发送给所选远端，支持本地磁盘上的 EXE，带空格的路径可以整体加双引号。两个授权开关分别生效。
- Windows 应用搜索覆盖开始菜单和 App Paths 中可直接启动的经典桌面程序。仅通过商店应用标识激活的程序和需要启动参数的快捷方式尚不在目录中。如果应用把请求转交给已有进程，可以在「可用窗口」中选取该进程已经授权的窗口。
- “请求关闭远端应用”对由 Host 管理的 APP 发出正常关闭请求，远端仍有机会提示保存。要将会话交还远端电脑，在显示器上按 Ctrl+K。仅授权应用时，可在窗口或启动项上按 Ctrl+K；目录为空时，归还按钮会直接出现在空状态中。
- Host 启用 `--allow-clipboard-exchange` 后，当前输入映射的操作面板提供发送剪贴板、取回剪贴板和选择本机文件。也可从资源管理器将普通本地文件拖入当前选中的 APP 映射窗口，在本机确认目标窗口和文件后发送，再在远端粘贴。传输期间可取消。切换目标、关闭窗口或撤销授权会关闭原确认框。
- Host 启用 `--allow-app-audio` 后可接收当前 APP 的进程树音频。配置专用虚拟麦克风端点后可在映射操作中显式开启本机麦克风；操作面板的状态以设备打开结果为准。
- 映射随本地窗口的 DPI 和物理客户区变化。可调整的 Windows 远程显示器按客户端缩放，让支持逐显示器 DPI 的源应用原生重绘。保留源显示设置的部署按两端缩放换算客户区。等新画面呈现后才恢复输入。协议及验证条件见[客户端接入契约](../../docs/windows-client-integration.md#app-映射窗口的尺寸与手势)。
- 源应用使用标准标题栏时，由本地 Windows 绘制；自绘标题栏随画面显示。映射会跟随源窗口的最小化、最大化及调整尺寸能力。应用运行中切换外框时，可调整窗口按本地客户区重新排版，固定窗口采用源应用的实际尺寸。
- 点击远端自绘区域时，Host 查询目标窗口的原生命中结果，确认是标题栏或可调整的边角才进入本地系统拖动。标签和内容点击继续送入应用。
- 中文输入使用本机输入法。源端需要为目标登录启用正式 TIP 并以 `--text-service` 启动 Host。候选框位置取自当前已呈现画面对应的远端插入符。安装条件与验证范围见 [Windows 远端文本](../../docs/remote-text.md)。

## 示例模式验收

启动后显示 800 × 508 逻辑像素的无标题栏搜索弹层，跟随系统浅／深主题；搜索栏空白、分组标签及品牌区域可拖动。当前为滚动验收暂提供 24 个示例窗口（6 个应用各 4 个窗口），左侧显示窗口名、应用名、映射状态，以及应用支持的进度。弹窗高度固定，标准宽度下左侧滚动区域为 398 像素高；“可用窗口”及数量随候选列表一起滚动，搜索栏、底栏与预览区保持固定。已映射状态不使用勾。右侧固定展示高亮窗口的缩略图，不接收点击或键盘焦点，不遮挡候选列表；真实容器宽度不足 700 像素时改为底部预览条。之前的网格和单列搜索样机保留在 `docs/design/`，不随当前实现改动。

输入筛选窗口或应用，↑／↓ 选择并更新缩略图，Enter 或单击映射／聚焦。Ctrl+K（macOS 使用 ⌘K）、底部“操作”或右键将右侧预览切换为当前窗口的操作，并锁定目标；退出前搜索与候选列表暂不接受输入。操作只包含关闭映射，没有可用动作时隐藏入口，不再提供操作搜索。映射／聚焦成功后收起；失败时保留现场并显示错误。关闭映射返回预览。操作采用真实按钮焦点，↑／↓、Home／End 在动作间移动，Tab 在操作区内循环。

Esc 依次关闭操作面板、清空搜索、隐藏入口；关闭操作面板保留原搜索、选择及滚动位置。输入法组合期间不执行快捷操作。新一次原生唤起清空搜索并聚焦输入框；较早异步映射操作完成时不会隐藏后来重新唤起的入口。

Windows 客户端运行时接管不带额外 Ctrl／Alt／Shift 的 **Win+R**，用于唤起搜索入口。托盘左键、“打开 AnyRemote”和再次启动程序也能唤起入口。搜索页失焦时自动收起。管理、添加和编辑远端时可以切到其他应用，回来后继续填写。关闭入口会保留映射，托盘“退出 AnyRemote”结束客户端并释放快捷键。高权限前台阻止输入屏蔽时放行原系统快捷键。

悬停 **AnyRemote 入口**的任务栏图标，可直接看到各目标顶层窗口的原生预览。点击某个预览会打开独立映射，重复点击会聚焦它；映射后的窗口仍按远端 APP 独立分组。当前预览使用对应应用图标占位，没有真实远端画面。入口预览没有关闭远端窗口的语义。

1. 输入应用名并按 Enter 创建本地窗口；再次 Win+R 唤起后选择同一窗口会聚焦已有映射。关闭映射后，“已映射”状态消失。
2. 同时打开不同应用，检查任务栏各自分组和图标；AnyRemote 客户端入口单独成组。分组身份由稳定的后端 ID 与 APP ID 决定，同一 APP 的多个窗口共用身份，与标题、窗口 ID 和进程 ID 无关。
3. 高亮“媒体播放器”，确认只有普通窗口的预览与映射操作；未映射时不显示“操作”按钮，Ctrl+K 不打开空面板。当前客户端不再提供播放／暂停／上下曲按钮，也不生成示例任务栏媒体工具栏。
4. 打开“Project resources”，在映射窗口底部调整演示进度和状态，观察 Windows 任务栏上的正常、暂停、错误、不确定进度。列表右侧固定状态区同时反映进度，位置不随标题或应用名长度移动；已映射状态位于其上方，不增加行高。
5. 用方向键依次高亮不同应用的窗口，检查预览更新；记事本示例为竖窗，资源管理器为方形，终端为宽窗，保持原比例，不裁切拉伸。鼠标移入预览不会改变选择。搜索无结果时清空旧预览；图片缺失或加载失败显示明确占位，不保留其他窗口的旧图。滚动验收可使用滚轮、拖动滚动条及方向键查看首尾项，搜索栏、底栏和预览区应保持固定。
6. 关闭客户端入口，映射窗口继续存在；点击映射窗口的“返回窗口列表”重新打开入口。关闭最后一个映射后仍常驻托盘；选择“退出 AnyRemote”才结束进程。
7. 高亮任一已映射窗口，Ctrl+K 打开关闭映射操作，确认目标保持锁定；Escape 返回后保留原搜索、选中和滚动位置，并聚焦搜索框。

映射窗口使用空白画面占位。入口的缩略图来自 `public/demo-thumbnails/` 的真实 Windows 应用静态 PNG；应用图标从对应可执行文件或应用包提取，列表、映射窗口与任务栏共用同一来源。素材在专用虚拟机窗口内采集，未使用用户私人内容；来源、版本及尺寸见 [素材说明](src/demo/ASSETS.md)。入口继续标注“示例”：24 个候选是 6 份静态素材的重复样本，不代表发现了 24 个真实远端窗口。映射和进度只保存在当前进程，关闭映射不代表关闭远端 APP。设置、后端管理仍不在当前入口中。

当前实现已移除最近文件的数据模型、IPC 参数、菜单和示例数据，不解析 Jump List。后续可按实际技术路线映射远端原生弹出层；保存的历史设计样机不代表当前功能。

## 架构

| 位置                                           | 职责                                                            |
| ---------------------------------------------- | --------------------------------------------------------------- |
| `src/domain/`                                  | 平台中立的目录、应用、窗口、缩略图和媒体语义；Zod 校验 IPC 快照 |
| `src/state/`                                   | 先订阅后读取、revision 排序、异步清理、错误重试                 |
| `src/adapters/`                                | 桌面 IPC 与浏览器演示适配；UI 不接触 HWND 或传输                |
| `src/demo/workspace.json`                      | 浏览器和 Rust 共用的演示数据                                    |
| `src/ui/`                                      | 窗口列表、被动缩略图、映射视图和进度演示                        |
| `src/ui/launcher.tsx` / `launcher.css`         | Carbon 搜索弹层、候选窗口及操作面板、键盘与输入法交互           |
| `src-tauri/src/host.rs`                        | 权威状态、动作验证、窗口创建/复用/销毁、跨窗口权限              |
| `src-tauri/src/remote.rs`                      | 连接配置、实时目录、会话身份和映射确认                          |
| `../debug-client/src/embedded.rs`              | 原生映射线程、认证连接、视频和输入                              |
| `src-tauri/src/launcher.rs`                    | 入口显示／隐藏、托盘退出、主题与原生窗口生命周期                |
| `src-tauri/src/launcher_hotkey.rs`             | 独立消息线程中的 Win+R 接管、重复抑制与退出释放                 |
| `src-tauri/src/shell.rs`                       | 原生 Shell 适配入口，在 UI 线程执行 Windows 操作                |
| `src-tauri/src/shell_windows.rs`               | 每个窗口的 AppUserModelID、分组、属性释放                       |
| `src-tauri/src/taskbar.rs`                     | Windows 缩略图媒体按钮、原生消息回调、进度及资源生命周期        |
| `src-tauri/src/launcher_previews.rs`           | 入口任务栏目标预览、原生代理 HWND、点击映射及生命周期           |
| `src-tauri/src/preview_bitmap.rs`              | 按 DWM 请求尺寸生成有界、透明度正确的图标占位位图               |
| `public/app-icons/` / `src-tauri/src/icons.rs` | 真实应用 PNG、Lucide 缺图回退与原生图标绑定                     |
| `public/demo-thumbnails/`                      | 真实应用窗口的静态截屏，不作为实时捕获实现                      |

Rust 宿主维护单一权威状态，递增 revision 的事件同步各窗口；前端忽略迟到快照。动作使用已知标识，映射窗口只能操作自己的窗口和应用媒体会话。没有周期轮询、无界队列、模拟网络等待或自动推进的假进度。

窗口快照可携带 `thumbnail: { url, width, height }` 或 `null`，尺寸必须为正整数。应用通过 `iconUrl` 提供图标地址，缺失或加载失败时回退分类图标；前端不以应用类别推断品牌图标，不额外裁切真实图标的透明轮廓。预览使用标题下方剩余区域（标准入口约 320 × 333），图片按原比例在宽高双重约束下居中缩小，边框贴合图像自身；竖窗利用可用高度，横窗利用可用宽度，小尺寸来源不放大。窄布局保持 100 像素高的图槽，不因比例切换挤压列表。窗口或图片地址改变会重建加载状态，旧请求回调不能影响新窗口。未来图片更新通过快照事件传递新地址，传输和资源生命周期由适配层负责，UI 不直接采集窗口。

Windows 使用窗口级 AppUserModelID，而非共享宿主进程的默认分组。映射窗口尚无持久重启目标，暂时禁用其固定/重新启动入口；客户端入口不受影响。属性在 `WM_NCDESTROY` 中清空，COM 对象、窗口子类和图标有明确所有权。

入口采用 `RegisterTab` / `SetTabOrder`，为 Explorer 接受的每个顶层窗口保留一个隐藏代理 HWND。代理和入口必须共享显式 AppUserModelID；仅注册父子关系而身份不一致时，即使 API 返回成功，预览也可能不显示。实际映射窗口不注册到入口组。DWM 请求在本机即时回应，不阻塞等待后端；隐藏入口保留代理，入口可见时使用其任务栏预览，客户端退出并销毁入口时注销代理。每次 `TaskbarButtonCreated` 先注销旧关联再注册，跳过隐藏入口的迟到通知；本机已确认重复 `RegisterTab` 同一代理返回 `0x80004005`，先注销即可重新成功。预留 Explorer 重建后的恢复路径，未主动重启用户的 Explorer 验收。

远端窗口自身可能包含多个虚拟窗口或标签；入口始终只展示该顶层窗口的一个预览。源端内部标签采集与映射后的多标签呈现仍由后续模块接入，本轮没有扩展其状态模型。

任务栏可展示的目标数量取决于 Explorer 当次接受的注册。入口按候选顺序创建预览，某个目标无法注册时保留其他已接受项。遇到 Shell 的容量错误便注销刚注册但无法排序的代理，停止创建后续 HWND。其余窗口仍可在 Carbon 搜索、选择并映射。候选集合变化或 Explorer 重新创建入口按钮时，客户端根据最新目录重建预览并撤销旧代理的待处理点击。本机历史测试在 40 项中的第 26 项两次收到 `SetTabOrder` 错误（`0x8007007A`、`0x80070057`），未确认与屏幕高度的关系。

底层媒体工具栏适配保留用于后续真实远端能力接入，当前示例没有媒体会话，因此不会安装播放按钮。媒体工具栏和进度等待 `TaskbarButtonCreated` 后再应用；再次收到该事件时重建呈现。媒体动作由 `THBN_CLICKED` 回到同一宿主动作路径；本地按钮和未来远端事件都应更新统一状态。跨线程排队的媒体更新通过 revision 丢弃旧状态。进度接口返回实际 HRESULT 错误，未就绪时保存最新值等待系统事件。没有通过改变进程 AppUserModelID 来模拟多个应用。

缩略图媒体图标使用白色填充、黑色细描边，避免固定灰色在深色任务栏中看起来像禁用状态；悬停、按下和禁用效果交由 Shell 绘制。此方式遵循 [Windows 缩略图图像可访问性建议](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-thumbbarsetimagelist#accessibility)，与客户端 WebView 主题独立。

当前示例已移除虚构的媒体会话、播放状态与附加曲名，尚未采集真实应用元数据。Windows GSMTC 的 `TryGetMediaPropertiesAsync()` 可读取已接入系统媒体控制的应用发布的 `Title`、`Artist`、`AlbumTitle` 和 `Thumbnail`，后续可按 `MediaPropertiesChanged` 事件更新。该能力不适用于任意应用；`SourceAppUserModelId` 只标识源 APP，不提供 HWND，多窗口下媒体会话与目标窗口的准确关联仍需验证。本仓库尚未完成这条采集路径的实测验收，也不能从任务栏按钮采集结果推导已获得曲名。参考：[媒体属性](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssessionmediaproperties?view=winrt-26100)、[会话接口](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssession?view=winrt-26100)、[源应用身份](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssession.sourceappusermodelid?view=winrt-26100)。

Windows 机制参考：[AppUserModelID](https://learn.microsoft.com/en-us/windows/win32/shell/appids)、[窗口属性释放](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shgetpropertystoreforwindow)、[任务栏扩展](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar-extensions)。

产品单独拥有 Cargo workspace/锁文件，隔离桌面工具链与公共 crates；不依赖 `research/` 或预研 Demo 协议。

## 后续能力

目标是同步或转发远端窗口的系统能力，不局限于在客户端里重画控件。各平台通过 Shell 适配消费同一语义，能力逐项接入，不承诺任意 Windows API 均可透明代理。

- 远端缩略图工具栏的通用命令、SMTC、覆盖图标及持久重新启动目标。当前入口和映射均不展示示例播放控件。Jump List 解析已移除。
- UAC 临时视图、直接向远端应用拖放文件、系统 WebAuthn 及产品配对。普通桌面切换、获准应用音频，以及从资源管理器拖文件到映射并在远端粘贴，均可通过上面的 Windows Remote 入口体验。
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

测试覆盖快照到达顺序、订阅失败/清理、动作目标校验、媒体回绕、映射流程、操作焦点与目标锁定、异步唤起保护、缩略图切换及失败恢复，以及真实隐藏 HWND 的分组属性和销毁清理。Windows 客户端的完整检查和 release EXE 构建命令见 [desktop.yml](../../.github/workflows/desktop.yml)。任务栏设置、DPI 和 Explorer 恢复场景另需原生验收。

2026-11-26 在 UI2 和 VIEW2 上分别安装同名程序 Atlas Studio。客户端 `d93e9dd` 按远端展示两台机器各自的 EXE 图标。选中目标后自动映射对应的独立窗口，改变源窗口图标后，只有该机的列表行和映射窗口更新。程序名搜索、带空格或引号的路径输入、单机和多机选择、启动失败后修改查询均有对应回归。原生客户端测试还核对了切走再返回时表单保留，以及移动选择前下一窗口的缩略图已解码。客户端 `1828e4d` 从操作面板正常关闭按路径启动的应用时，另一台的映射保留了同一 HWND。双机验收回执位于本机 `artifacts/desktop-launcher-polish-20261126/`。

工作站用同一客户端和已保存的「remote 1」连接 A9457 Host `516c983`。在独立 Windows 桌面中，从搜索结果选择 Character Map 和输入 `C:\Windows\System32\charmap.exe` 各启动一次，核对了新源进程的 PID、窗口、映射首帧和正常关闭。测试结束后启动常驻客户端，保存的配置文件哈希一致。[工作站验收回执](../../artifacts/desktop-launch-flow-20261126/workstation-qa/run-3cc434fa52004ed7b6b4768cbce9b3e6/receipt.json)

在 UI2 和 VIEW2 上，Host `b189846` 仅凭已有整桌面授权列出了原先打开的编辑器、最小化窗口和资源管理器。连续四次启动短命进程后，两扇映射窗口均保留原身份。真正隐藏其中一扇后，另一扇仍能接收输入，源程序记录到一次 F23 按下和松开。[双窗口验收](../../artifacts/desktop-window-discovery-20261126/release-stability.json) · [输入回执](../../artifacts/desktop-window-discovery-20261126/release-sibling-input.json)

在工作站保存的「remote 1」上，同一配对升级前返回 0 扇窗口，升级后返回 14 扇，其中 5 扇已最小化。从空搜索页依次点 `A9457 v4 text-a`、`text-b`、`text-a`、`text-b`，四次都创建了独立实例并显示原生映射首帧。另从首页选择升级前就已存在的 text-a 和 text-b 窗口，两者均显示首帧；关闭本地映射后两扇源窗口仍在。[目录快照](../../artifacts/windows-a9457-presets-20261126/readback/after-b189846.json) · [重复启动](../../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-bc61dc8c2134400ab74c80b32651c77b/receipt.json) · [原窗口映射](../../artifacts/desktop-launch-flow-20261126/text-launch-qa/run-affa9e688643418a9835c19572854f1c/receipt.json)

本机验收脚本与证据位于忽略目录 `artifacts/desktop-20261010/` 和 `artifacts/desktop-20261013/`，不作为运行依赖。原生示例图标直接编译包含 `public/app-icons/<application-id>.png`，替换后需重建客户端；缺图时前端直接绘制 Lucide 分类图标，原生任务栏和映射窗口使用同一 AppWindow 字形的 PNG。

2026-10-13 缩略图调整：移除当前实现的最近文件链路并采用双栏入口。29 项前端测试、15 项 Rust 测试、严格检查及 release 构建通过。浏览器实看浅／深色、800／650／320 宽度、竖图、空结果、慢图和失败占位；验证不抢焦点、操作目标锁定、Tab／Esc、媒体及关闭映射。12 组真实 release WebView2 检查覆盖六张图片加载、快照和 IPC 清理、映射复用、跨窗媒体／进度同步、权限拒绝及重新唤起；另实际查看桌面外框与预览。检查时发现并修正键盘切换后旧鼠标行残留 hover 底色的问题，候选高亮只由选择状态决定。证据在 `artifacts/desktop-20261013/preview-*` 与 `client-thumbnail-*`。以下为历史验收，当时的最近文件行为已由本次调整移除。

2026-10-13：Carbon 搜索入口接入原生客户端，26 项前端测试、15 项 Rust 测试、严格 lint/typecheck、格式检查及 release 构建通过。实际查看浏览器及 release WebView2 的浅／深色、悬停、媒体和长文件列表；14 项原生验收覆盖搜索、键盘、IME 组合事件保护、文件映射、窗口复用/关闭、媒体跨窗同步、越权拒绝、进度与隐藏/唤起。重新唤起清空面板并聚焦搜索，连续隐藏/显示三轮均有 6 个任务栏预览注册成功，无注册错误。

同轮使用 Win32 输入验证左右 Win+R、R 长按重复及先释放 Win 的四条路径：均唤起入口，未出现系统“运行”，快捷键及屏蔽键全部释放。重复运行 EXE 保持原单实例；通过已核验主 UI 线程的正常事件循环退出，执行真实 `RunEvent::Exit` 清理，再验证系统 Win+R 恢复；该退出检查不冒充托盘菜单点击验收。本轮证据位于 `artifacts/desktop-20261013/`。未覆盖高权限前台、其他系统快捷键工具冲突、Explorer 重启或实际中文输入法候选界面，真实后端仍未接入。

2026-10-10：12 项前端测试、7 项 Rust 测试及严格 lint/typecheck 通过，release EXE 构建成功。release 内嵌资源、最近文档选择、窗口复用/关闭、多窗口媒体同步、跨窗口越权拒绝、原生进度 100%/暂停通过自动验收；实际收到 TaskbarButtonCreated，媒体工具栏注册和进度设置成功。桌面操作已核对入口画面、不同窗口图标，以及关闭入口后保留映射并重新创建入口、保留媒体状态。用户确认原生缩略图媒体按钮可点击，播放状态与图标同步；据反馈修正了固定灰色图标在深色任务栏中看似禁用的问题，用户复核新版按钮清晰、状态正常。

2026-10-11：用户确认 AnyRemote 入口弹出层中的目标预览可见，点击可打开独立映射。系统实际请求了 6 个目标的 DWM 图像。新增隐藏 HWND 测试覆盖目标选择、AppID、激活路由、无关闭语义和父窗口销毁清理；位图测试覆盖尺寸边界、透明边缘、原生 BGRA 像素及方向。当前 12 项前端测试、12 项 Rust 测试通过。

同日入口网格重设计：在 320、540、820、1280 像素视口验证无横向溢出、附加功能不增加卡片高度，并检查静止/悬停画面、菜单键盘焦点、最近文件映射、媒体状态同步和触屏操作。本轮浏览器截图及检查脚本位于 `artifacts/desktop-20261011/`，不代表已完成所有原生 WebView 或真实媒体采集场景的验收。

按行展开检查：320、540、820、1280 像素视口下展开区与网格等宽、紧随选中行，不与任何卡片或进度重叠；原行位置及卡片尺寸不变。使用临时添加的 40 项最近文件检查分列、滚动、完整文件访问以及缩放后保留文件焦点和滚动位置；关闭最后映射后的焦点、其他卡片单次点击映射也通过浏览器验收。前端现有 15 项测试通过，包含异步命令失败和外部关闭最后映射时的焦点恢复；几何和绘制检查使用真实浏览器，jsdom 不伪造布局。
