--- 77aa69f ---

1. [user] Windows 前端采用 Tauri 2 + React + TypeScript，保留跨平台交互设计和 Rust 原生窗口/Shell 适配；先交付无真实后端的可操作前端架子，代码质量按生产版本要求。[详细范围](./1.md)。
2. [agent] 桌面产品隔离工具链，采用 Rust 权威状态与带 revision 的跨窗口同步，演示 UI 与未来原生媒体/Shell 接入分层。[实现与能力边界](./2.md)。

--- 2463851 ---

3. [user] 客户端入口应非常简洁克制，仅保留已要求交互必需的内容；设置、后端展示及其他未提到元素暂不加入。
4. [user] 不同 APP 的映射窗口应在 Windows 任务栏中分成不同组，并与 AnyRemote 客户端入口分开；对应窗口图标也应替换。
5. [user] 媒体按钮要求出现在映射窗口的 Windows 任务栏缩略图上；远端窗口支持的 Windows API / Shell 能力应尽量同步模拟或转发，列表内的辅助按钮不能替代此目标。

--- 6a7d493 ---

6. [user] AnyRemote 入口的任务栏弹出层按远端顶层窗口展示虚拟预览；点击才创建独立映射。即使目标自身包含多个虚拟窗口，此入口也只显示一个，内部多虚拟窗口留到映射后处理。[范围与实现](./6.md)。

--- 6218937 ---

7. [user] 入口窗口内部以窗口网格展示远端候选窗口，延续简洁克制的界面范围。grid.

--- 312fee7 ---

8. [user] 入口网格需要去掉不必要的交互。
9. [agent] ~~将入口精简误解为删除卡片的媒体控制、进度及更多菜单。~~ 用户纠正，superseded by 10.

--- cb21387 ---

10. [user] “去掉不必要的交互”指删除菜单内重复的映射 APP 等冗余操作，必须保留功能性交互；大量窗口观察结束，示例窗口数量可以减少。
11. [agent] 卡片恢复媒体控制、进度及最近文件；菜单移除重复的映射／聚焦项，无可用功能时隐藏菜单。示例恢复原有 6 个顶层窗口。

--- b4aa7a2 ---

12. [user] 窗口附加功能不应占据额外空间。
13. [agent] 媒体控制和进度叠放在候选窗口预览底部，菜单叠放在预览右上角；取消独立功能栏，不增加卡片高度。功能保留，覆盖层空白区域仍可点击映射。

--- 378c316 ---

14. [agent] 入口网格以独立预览和下方标题构成卡片；媒体控制及可选曲名融入渐变遮罩，菜单在悬停、键盘聚焦或展开时显示，触屏直接显示。进度常驻底边细线，数值按需显示；媒体与进度共存时将数值移到左上角避免遮挡。功能不占额外高度、空白覆盖区仍可映射。
15. [agent] 媒体名称有 Windows GSMTC 公开读取路径，但当前曲名是演示数据，尚无真实采集验收；源应用需要发布系统媒体信息，媒体会话与具体窗口的关联仍待验证。[证据与边界](./15.md)。

--- befee0f ---

16. [agent] ~~入口菜单采用占据整个预览区的内嵌面板。~~ 用户反馈长内容使用不友好，并指出进度条穿模；superseded by 17.

--- 4e8e058 ---

17. [agent] ~~入口菜单改为整卡锚定的同宽浮层。~~ 用户再次否定该设计，superseded by 18.

--- 68803db ---

18. [agent] ~~更多操作按行展开全宽文件区，后续各行下移。~~ 用户明确否定交互；该实现在客户端提交 `c8b6f7b` 中，技术检查通过不代表设计获得认可。新设计探索见 20。

--- c8b6f7b ---

19. [user] 再次否定按行展开的交互，要求从交互设计师角度重新考虑，让操作顺手并让用户感到设计到位。
20. [agent] ~~原位操作表面样机将整张原卡隐藏，窗口身份从下方标题移入操作表面头部。~~ 用户认可原位操作方向，但指出身份隐藏／换位影响后续设计；整体结构重构见 23。
21. [user] 正面认可原位操作表面的样机方向，要求列表至少撑满原有高度，不要因条目少而收矮；明确“卡片高度”是卡片形状（圆角预览框）的高度，不是含标题的 grid 内容高度。
22. [user] 指出展开时隐藏窗口名称与程序名称、再将它们移到列表顶部造成困扰；要求将整个入口界面纳入重构，整体考虑交互和布局。
23. [agent] 当前交互样机采用一体窗口卡片：顶部固定真实身份栏（图标、窗口名、应用名及操作入口），下方内容区切换预览与列表，身份 DOM 和位置保持不变，原入口以向上箭头收起。预览采用 16:9 横向比例，无 216 像素硬下限；进度线固定在标题栏下沿，切换操作态仍可见，取消可见百分比文字，保留无障碍进度值。操作面板至少与预览等高，短内容及关闭映射自然从顶部排列；标题下方整个操作区统一滚动，包含分区标签、文件、媒体和关闭映射，滚动条覆盖正文完整高度，末尾保留 8 像素内边距，重新展开回到顶部。所有展开／收起统一 160 毫秒透明度、裁剪及内容位移过渡，滚动容器与内层动画分离；每卡片持有独立面板和动画状态，支持中途反向、退出层立即停止拦截输入及 reduced motion。已验收 352–1024 宽度、空／短／底行 20 文件、进度固定、媒体、键盘、快速切换与减少动态效果；仅样机，尚未接入客户端。
24. [user] 指出新卡片比例不协调，进度条应考虑放在标题下方；空列表的关闭映射沉到最底部更明显；长列表有 transition 而短列表没有，视觉反馈应一致，不能沿用旧布局生搬硬套。
25. [user] 指出有实现／布局困难又非必要的内容不要放入界面，以进度百分比文字为例；截图标出滚动条上方与列表底部，要求修正滚动范围。
26. [user] 要求修好展开面板下方露出卡片残部的问题，并保存当前版本。
27. [agent] 已保存当前入口样机源码与独立预览至 `docs/design/`。长操作面板仅在内容与视域足够时扩至同列下一张卡片完整底边，不再以任意高度截断下方卡片；短内容、底行及单列保留原预览高度并整体滚动，网格不移动。完全被覆盖的卡片临时 inert，关闭或空间变化即恢复。测量前先将面板恢复原预览高度，避免未限高内容暂时产生文档滚动条而误算网格宽度；同时监听根布局和视口尺寸。已经复核浅／深色截图及 352／600／1024 宽度、仅视口高度变化、空／短／20 项列表、键盘末项、快速切换与 reduced motion。保存的是设计样机，未替换客户端实现。
28. [user] 已映射窗口的样式不要使用勾，改用其他方式表达状态。
29. [agent] ~~已映射状态使用应用图标下方的固定短线。~~ 用户要求界面不要绑定 Windows 的视觉表达，后续方案见 31。
30. [user] 客户端入口界面不用与 Windows 绑定，要求另考虑已映射状态的表现方式。
31. [agent] 已映射卡片改用淡色身份栏与稳定细边框；移除图标短线，不增加可见符号或文字。标题与预览的主操作在悬停时统一显示整卡轻阴影，取消标题中上下贴边的局部色块与仅使预览图标变亮的反馈；音乐空白预览同样有主操作反馈。更多／媒体按钮独立局部高亮，不触发整卡阴影；键盘焦点保留控件轮廓，展开层沿用所属卡片边框。映射底色和边框在临时交互中保持稳定，阴影过渡遵从 reduced motion。字体使用 system-ui。已实际悬停并查看浅／深色标题、预览、更多和播放按钮截图，映射／关闭与展开前后身份栏尺寸不变；保存的源码和独立预览已同步。

--- 8fc4301 ---

32. [user] 现有卡片网格保留为备选；另探索类似 Raycast 的弹出层风格与更键盘友好的交互，允许继续用网页画出完整弹层及内部元素以加快迭代。
33. [agent] 新搜索弹层样机独立保存为 `docs/design/window-launcher.fragment.html` 及对应预览，未修改 grid 或接入正式客户端。主列表搜索窗口／应用，方向键选择，Enter 映射或聚焦；Ctrl/⌘K、右键和底部操作入口打开固定目标窗口的操作面板，支持操作／最近文件搜索及连续媒体控制。映射或打开文件后收起；关闭映射回列表；Esc 依次退出操作面板、清搜索、关弹层，并保留可重新打开的评审入口。已映射使用文字，不使用勾或 Windows 专属视觉；焦点恢复、IME 组合保护、空结果、长列表和浅／深色窄宽度已做浏览器验证。所有业务动作为本地模拟，新设计尚待用户评审。

--- e4cfd2b ---

34. [user] 要求搜索弹层尝试比较专业的蓝色风格，尚未确认最终配色。

--- 187f81b ---

35. [user] 明确否定上一轮蓝色方案的“专业风”表现，要求先多做色卡调研，暂未确定下一版配色。
36. [agent] 完成 Carbon、Primer、Spectrum 2、Atlassian 和 Radix 官方色卡及角色对照，记录版本差异、透明色和状态语义；研究判断是以接近中性的灰阶承载内容，仅在必要交互上用蓝色。当前建议优先比较中性灰＋钴蓝、纯灰＋靛蓝，尚未获用户采纳，也未据此更改启动器。[来源与具体边界](./36.md)。

--- bf9d6ca ---

37. [user] 要求调研完色卡后将配色放入界面，以实际效果比较，尚未选定最终方案；应用对照与验证记录见 [36.md](./36.md)。

--- 276123f ---

38. [user] 在搜索弹层配色对照中认为“Carbon 那套最合适”；认可限于本轮配色，不代表整个客户端或全部交互定稿。调研及历史三色对照仍可参考 [36.md](./36.md)、提交 `276123f` 与已发送的 `anyremote-launcher-palettes.html`。

--- c82c503 ---

39. [user] 要求将已选 Carbon 搜索弹层实现到客户端；快捷键在方便实现时覆盖 Windows + R。
40. [agent] 客户端入口使用平台中立 React launcher，共用原有 Rust 权威状态、映射窗口与 Shell 能力；Windows 适配采用常驻隐藏入口、托盘退出、单实例唤起和仅进程运行期间的 Win+R 接管。实现范围与验收边界见 [40.md](./40.md)。

--- 9be3171 ---

41. [user] 因技术路线调整，暂不考虑 Jump List 解析，要求从当前这一套客户端实现移除相关功能；以后可能直接映射远端弹出层。增加高亮窗口的缩略图，位置和交互应简单、自洽，避免小窗带来的误操作；历史备选样机不在本轮范围内。
42. [agent] 当前入口改为固定双栏：左侧候选，右侧被动缩略图；操作显式替换右侧预览并锁定目标，Esc 返回。移除最近文件完整数据／调用链和操作搜索，无可用操作不显示入口。缩略图先用标注为示例的本地画面验证；布局、加载和验收边界见 [42.md](./42.md)。
43. [user] 建议真实桌面和外框预览在虚拟机里操作，避免与用户的主机操作冲突（消息写作“VIM”，本轮按 VM 理解）。

--- d68052d ---

44. [user] Host 上的客户端应保持运行，方便随时查看交互；这不改变自动桌面验收优先使用 VM 的安排。
45. [user] 缩略图下方的窗口名和应用名多余，移除重复文字，窗口身份保留在候选列表中。

--- a72e74c ---

46. [user] 询问窗口列表／弹窗的最大高度，并要求撑满以观察滚动条。当前弹窗固定 508 逻辑像素，列表可视高度 362；本轮暂将示例增加到 24 个供 Host 交互验收，不代表确定新的产品窗口数量或高度策略。

--- 72c24aa ---

47. [user] 指出条目在固定“可用窗口”标签下直接裁切的观感一般，要求滚动后增加分割线，或标签与列表一起滚动。
48. [agent] 采用一起滚动：标签／数量和候选共用左侧滚动容器，滚动条贯穿从搜索下沿到底栏的整个主体；搜索、底栏及右预览固定。标准宽度下滚动区高 398，回首项或清搜索归零，退出操作仍保留原位置。

--- 5ff2d98 ---

49. [user] 窗口预览需要处理不同比例的窗口，根据实际情况调整样式。
50. [agent] 预览改用右侧标题下的完整剩余空间，边框贴图像，取消固定 16:10 底板。横窗按宽、竖窗按高等比约束并居中，预览区域和列表几何保持稳定；窄布局保持固定 100 像素图槽。新增方形文件窗口及超宽终端示例供 Host 对比，具体边界见 [42.md](./42.md)。

--- dd47f25 ---

51. [user] 要求将当前客户端的应用图标和窗口缩略图换成真实素材，查看实际效果。
52. [user] 当前任务栏进度在列表中的展示位置不正确，应固定且规整，一并调整。
53. [agent] 在专用 VM 中采集记事本、Edge、媒体播放器、Terminal、资源管理器与画图的真实静态截屏和应用图标；按 DWM 可见窗口边界排除隐形 resize 边。UI 通过应用 iconUrl 加载图标，原生映射及任务栏共用同批 PNG，缺图仍有分类回退；24 条继续用 6 份素材复制，未接实时捕获。进度改为右侧固定 64 像素状态区中的 52 像素条，媒体及已映射状态在其上方，行高保持 58，不显示百分比。具体实现与验收边界见 [42.md](./42.md)。

--- a2b3634 ---

54. [user] 媒体播放器的交互操作也可以去掉。
55. [agent] 当前 launcher 和映射视图移除播放／暂停／上下曲操作及虚构的媒体状态，示例媒体会话清空，原生映射也不再生成演示播放按钮。媒体播放器仍作为普通窗口保留真实图标、静态预览、映射／聚焦及关闭映射；底层 Shell 媒体适配保留用于后续真实能力接入，历史样机不改动。

--- d1e95f4 ---

56. [agent] 2026-10-29 在 ANYREMOTE-LAB 26300.9711 完成已批准的来宾 IDD 功能覆盖后验收：3840×2160、普通用户 host、APP 像素/输入/重连、持键归还、实际 Close、原登录恢复与 host 退出后 APP 保留均通过。仅覆盖软件编码与 VM 内 loopback；私有开关仍是实验室绕行，不进入正式驱动或安装器。精确撤销预检通过但未撤销；边界与证据见 [56.md](./56.md)。

--- a1c2e86 ---

57. [user] 要求继续补齐正式 Windows 后端的其余功能缺口，每完成一项先复盘重构需求，并用英文征询 Claude Opus 5.5 Extra 的意见。[agent] 已完成同会话 APP／单显示器桌面切换检查点、资源归属重构及四轮实际英文审查，最新静态复审无新阻断缺陷；`ANYREMOTE-LAB` console 软件回环 `run-10` 八项原生检查和同一二进制的 `regression-06` 全部 36 项回归通过。此前测试呈现/恢复时序失败与证据均保留，未放宽产品输入屏障。独立原生探针确认 OLE message-only 捕获与通用安全取消缺口，作为下一独立阶段先于 UAC 处理；此检查点不代表完整 Windows 后端完成。实现、重构与验收边界见 [57.md](./57.md)。

--- 9f1ee06 ---

58. [agent] 已完成普通桌面 OLE 私有 capture 身份、异步取消确认及清理恢复；同一冻结二进制通过桌面八项、普通／子线程 OLE 各 20 项和最终原有回归 36 项，共 84 项。四轮实际 Claude Opus 5.5 Extra 英文静态审查收尾无剩余阻断发现，最终文档与打包验证完成，全部任务及测试进程已清理。公开窗口权限、普通 UP 与取消语义仍分离；APP scope OLE、UAC 等保留独立缺口，失败证据和边界见 [58.md](./58.md)。

--- 6d7f6e8 ---

59. [agent] 已完成新增桌面路径经正式协调器接管／归还的端到端验收：修复启动错误日志、一次性无输入清理证明及连接通知准入；run-03 正式 Recover 通过，run-04 九项桌面／持键归还检查、Return／Stop 和原 APP 保留通过。三轮实际 Claude Opus 5.5 Extra 英文审查及独立复核完成，无剩余高／中严重度发现；最终只追加诊断字段，未改验收动作。后台操作仅在既有 ANYREMOTE-LAB，失败证据、复盘与边界见 [59.md](./59.md)。

--- 679eb4f ---

60. [agent] 已完成本机授权 High 普通桌面输入的核心检查点：真实 UAC bootstrap／无 Job owner、Hello 前取消、High／Medium 输入与画面、跨窗口持键、异步分离及持键断连后原生释放／租约归还通过；独立 13 项 peer／framing 原生检查通过。174 项产品测试、严格 Clippy、Rust 1.88 和 fmt 通过，实际 Claude Opus 5.5 Extra 最终英文复审无剩余高／中严重度发现，复盘无需追加结构重构。保持 Medium 网络／媒体和唯一输入账本，无公共 API／线上协议变更；仍为 standalone，显式 Release、真实失焦、High OLE 和其余取消／权限负例待独立原生验收，协调器与安全桌面未接入。失败证据与 AppSandbox 原 daemon 退出原因未知的边界见 [60.md](./60.md)。

--- 5b3e028 ---

61. [user] 要求继续完成可供客户端接入的 Windows 后端，并告知可开始接入的时机。[agent] 基础客户端现在可按接入契约并行实现。High Release／真实失焦已独立通过；协调High已完成准入和组合清理，build04的Medium03／High03分别通过九项APP／桌面检查、持键归还、正式Stop及APP保留，High03真实UAC延迟对应provider等待112.404秒。347项测试和实际Claude Opus5.5 Extra多阶段英文审查通过，末轮无高／中严重度问题；旧High02超时失败及原AppSandbox退出未知原因保留。端口占用早期失败的正式Recover另已通过，其余恢复／取消和跨机仍独立验证，桌面文本／音频／安全桌面尚未完成；记录见 [61.md](./61.md)。

--- 6e2ad99 ---

62. [user] 将桌面客户端接入正式 Windows Remote，界面图标接入 Lucide。映射窗口须按 Windows 预研的原生行为设计并达到可交付标准，包括 DPI、输入法、边框与拖拽。[agent] 窗口目录、输入和实时画面共用认证会话；映射分离后保留远端应用，原生验收与能力范围见 [62.md](./62.md)。
63. [user] 批准客户端和 Windows Remote 一起扩展内部协议，用源窗口真实 DPI 排版，并由源端确认自绘区域的原生命中以区分窗口拖动、标签和按钮。
64. [user] 专用测试 VM 属于开发任务范围，如何停机、恢复及切换备用 VM 由开发者判断。[agent] 原 VM 在部署前蓝屏重启，正常关机未生效后已强制停止并保留磁盘，本轮在备用 VM 完成联调。记录见 [62.md](./62.md)。
65. [user] 应让支持此能力的远端（例如 Windows Remote）适应客户端所在显示器的 DPI，让源应用在目标 DPI 重绘。[agent] A9457 同窗口验收覆盖 96、144、192 DPI 原生重绘。请求 128 DPI 时使用实测 120 DPI 的邻近档，保留映射、控件命中和键盘输入。从 192 DPI 分离后恢复原窗口尺寸、字体和租约。[会话验证](../../docs/windows-session.md#app-视图与源显示器-dpi)
66. [user] 桌面客户端须按 Windows 已预研的能力接完，单窗口链路跑通不算交付完成。批准客户端和 Windows Remote 分批扩展内部协议，覆盖并行窗口、图标和缩略图、任务栏状态、音频、剪贴板／文件与 Passkey。[agent] 首批双机验收包括独立映射的像素与输入、单窗分离、窗口资产、任务栏提醒、授权 APP 音频及文件交换。[阶段记录](./62.md#windows-客户端的并行映射与附加通道)
67. [agent] Windows 内部协议 v4 将握手版本绑定到 QUIC ALPN。最多四个 APP 视图共享一个键鼠和文本控制权；每个窗口单独保存尺寸与归还状态。普通输入桌面变化后，客户端等相同 revision 的 Ready 和新画面再恢复输入。四窗、应用音频与剪贴板的双机实测范围，以及系统 Passkey 的只读来源观测，分别见[客户端接入契约](../../docs/windows-client-integration.md)和[附加通道](../../docs/windows-client-channels.md)。

--- 0a05b26 ---

68. [agent] 普通权限 APP 的根外菜单、模态框关闭后的跨窗口切换，以及微软拼音提交和取消已在同一条双机 v4 连接通过。系统文本服务的安装及当前用户启用分别核验。见[客户端阶段记录](./62.md#windows-客户端的并行映射与附加通道)。

--- 035b8de ---

69. [agent] 每个本机映射核对源窗口、客户区、实际 DPI 和已呈现帧后，可在重新获焦时复用已确认的布局。系统输入法未启用时保留键鼠；四个 DPI 档位的双窗相互隔离、逐窗还原和普通桌面往返已有原生证据。[客户端阶段记录](./62.md#windows-客户端的并行映射与附加通道)

--- a9f9dee ---

70. [agent] 打开后台映射的首次点击等源窗口获得输入权后交给原目标。可把资源管理器中的本地文件拖到已选映射并明确确认发送，源端剪贴板提供已校验的文件。两项均已有双机正例及独立对照。[客户端阶段记录](./62.md#windows-客户端的并行映射与附加通道)

--- 8317df6 ---

71. [agent] 应用下行音频按双方协商选用 10 ms Opus。双机测得新旧 v4 端的三种配对均能播放获准源，源端相邻进程的标记音没有进入客户端。真实 UAC 挂起和源端主动切换 APP 前台也已分别完成双机验收。[客户端阶段记录](./62.md#windows-客户端的并行映射与附加通道)

--- 53894c3 ---

72. [agent] 映射跟随源窗口实时切换系统标题栏、自绘标题栏与固定窗口。可调窗口延续本地客户区，固定窗口跟随源实际尺寸。两台 Windows VM 已验证同一 HWND 的四次切换、首行点击和后台前台保持。[双机记录](./62.md#windows-客户端的并行映射与附加通道)

73. [agent] 整桌面输入法需同时确认本次受管 Host、已授权普通 APP 的真实前台编辑上下文和当前显示器画面。APP 文本租约在切换视图时收回，普通 Host 的整桌面维持物理键鼠，现有 APP 输入法继续使用 ABI 2。

--- 31db3e5 ---

74. [agent] 映射遵循 Windows 的最小化还原语义，各端保留原普通位置。拖动自绘客户区时让源 APP 接收完整手势，仅在确认根窗口进入系统移动后跟随；原生移动循环内断连时清除已销毁窗口的消息路由。[原生及双机验证](./62.md#windows-客户端的并行映射与附加通道)

--- 61491bb ---

75. [agent] 固定窗口跨越 100% 和 125% 的客户端显示器时，按两个轴独立取整，使视频铺满 DPI 换算后的自然客户区。双机已逐次核对最右一列和最上一行的真实点击。[双机记录](./62.md#windows-客户端的并行映射与附加通道)
76. [user] 正式开发可以按适合进度的批次提交并推送。

--- 04d5d46 ---

77. [agent] 同一客户端在两个 APP 间回切时，Host 保留一次等待窗口目录稳定的音频启动请求，按原窗口和授权复核。双机六次设备回读都只测到选中进程树的标记音。详细数据见[应用音频接入与验收](../../docs/windows-client-channels.md#音频)。本次 Opus 英文复核因账户余额不足未取得意见。

--- 5dad15b ---

78. [agent] 窗口状态暂不可读时，Host 将 Shell 的图标重绘提示保留给原订阅者，直到能重新核对同一窗口。双机上一次提示即可更新目录行与已映射窗口的图标，恢复时同样生效。仅换大图标且 Shell 没有提示的对照中，目录保留原图。[图标验收](../../docs/windows-client-integration.md)

--- 92335a7 ---

79. [agent] 微软同步软件 H.264 解码器可在首次取图要求更多数据后交付原画面。正式路径继续使用同一访问单元，在释放通知后再取一次输出，并保留原时间戳、取消和期限。两个逻辑处理器上四个并发解码器的三组固定码流共 4,240 次输出逐帧核验通过，其中包括 GitHub Windows 失败任务的原始测试帧。[解码验证](../../docs/crates.md#windows-软件-h264-解码验证2026-11-23)

--- b12a572 ---

80. [agent] 已映射窗口持续保有自己的 viewport 请求和可呈现的最低 mapping_id。切到后台或快速重选后，迟到的旧画面不能覆盖该窗口。私有桌面的两个真实 HWND 验证了旧版误画、修复版丢弃旧帧以及新帧在各自窗口恢复呈现。[窗口与画面](../../docs/windows-client-integration.md#独立-app-窗口)

--- e2bdc67 ---

81. [user] 双输入框映射向右拉大后会持续留白。[agent] 已用屏内、跨屏和越界位置复现。Host 在目标显示器的物理工作区内同时调整窗口位置和尺寸；双机与 192 DPI 验收核对了新画面上的控件边线和关闭映射后的原位置。[拖宽窗口复验](../../docs/windows-client-integration.md#拖宽窗口后的缺画复验)

--- 95c18f6 ---

82. [user] 实体机入口仍显示双输入框右侧留白。[agent] 该入口当时仍连接 A9457 旧 Host；用户截图在 x=2278 的裁口与实际源客户区越出屏幕的边界完全对应。已在原端口和配对上升级受管 Host，并保留旧源进程。[实体机现场和升级验收](../../docs/windows-client-integration.md#拖宽窗口后的缺画复验)

--- 86b48ca ---

83. [user] 优先打通打开客户端、配置及启动应用等常见流程，每个流程开始前单独对齐方向。首次打开停留在默认搜索入口，提供「添加远端」链接。允许保存多个远端，并为每个远端单独设置是否自动连接。[操作入口](../../apps/desktop/README.md#连接-windows-remote)

--- f7cc961 ---

84. [agent] 已在两台独立 Windows Host 验证首次添加、手动断开、编辑、删除和重启后按配置自动连接。测试机硬件 H.264 解码接口返回 E_NOINTERFACE 时，客户端在同一显示设备上用软件解码，两端映射均核对过源端色块，断开一台后另一台继续呈现。工作站 Win+R 入口已换成同一冻结版本，并读回空搜索界面的「添加远端」。验收数据位于本机 `artifacts/desktop-profiles-20261126/`。

--- 7332dc7 ---

85. [user] 仅 launcher 搜索页失焦时自动收起，其他页面保持打开。同步远端应用图标，列表中已经启动的应用要预先准备缩略图，切换高亮时可以直接查看。

86. [user] 同意复用搜索入口，支持搜索多台远端的应用和按完整 EXE 路径启动。已有窗口优先，同名应用按远端分别选择。输入完整路径时仅在多个远端均可启动时选机。启动后映射本次应用的主窗口。

--- 516c983 ---

87. [user] 工作站已配对的测试远端「remote 1」同时开放应用搜索和按路径启动。[agent] 双机已验证同名应用选机、源图标同步、缩略图预取及配置页失焦。工作站在原保存配置上分别通过搜索和完整路径启动 Character Map，确认两个独立远端进程、首帧与正常关闭。范围和验收位置见[客户端说明](../../apps/desktop/README.md#检查)。

--- cb7a34a ---

88. [user] 已获整桌面授权的远端自动在入口列出当前桌面上已打开的普通应用窗口，包括最小化窗口。点选即可映射，菜单和临时弹窗随所属窗口显示。

--- b189846 ---

89. [user] 保持 GitHub CI 停用，本次升级以同一提交在本地跑完工作流的同等检查、通过双机验收为准，~~趁工作站空闲时切换~~（工作站测试客户端的切换时机见记录 111）。

90. [agent] 「remote 1」保留原配对升级后，窗口列表由 0 项变为 14 项。工作站从空搜索页各点两次 text-a 和 text-b，得到四个独立实例。直接映射旧 text-a 和 text-b 后关闭本地窗口，六个升级前已有的进程及其窗口仍在。双机和工作站的回执见[客户端说明](../../apps/desktop/README.md#检查)。

--- 89c0665 ---

91. [user] 同意先试用首帧后转交焦点的交互。点已有窗口或启动应用时保留搜索和选择，目标画面显示后再收起入口；出图前失败时在原处提示。[agent] 用户改选、重新唤起入口或切到其他应用后，迟到的窗口在后台显示。

--- 0d07393 ---

92. [agent] 视口请求还没写入窗口时，若已有摆放变化无法归因于 Host，就保留实际几何并等同一窗口的新帧。已提交的原生写入仍须按回执确认。A9457 原有的一扇窗口在 96→192 DPI 时向上移动 271 像素，新 Host 按实际 1774×1369 客户区确认首帧；关闭本地映射后，原窗口回到打开前的摆放和 96 DPI。窗口自身的摆放和专用显示器缩放各自归还。

--- 8c675d6 ---

93. [user] 后续支持从客户端入口启动需要管理员权限的远端应用。在「remote 1」选择 `Memory Diagnostics Tool` 并启动，目前返回 `0x800702E4`（The requested operation requires elevation）。[agent] 实现前对齐远端 UAC 交互。验收覆盖用户确认后继续映射本次启动的窗口，以及取消后保留原搜索和选择。

--- 751c4d8 ---

94. [user] 后续前端在合适的交互中加入 transition 或过场动画。[agent] 优先考虑搜索页与远端管理页之间的切换、预览和操作面板的切换。键盘选中和焦点交接即时生效，动效遵循系统的减少动态效果偏好。

--- c10ad1e ---

95. [user] 前端有合适的全局状态管理需求时，可以引入 MobX、Jotai 等状态管理库，具体选型届时决定。

--- e32ab75 ---

96. [user] 打开远端桌面时保留搜索和当前选择。所选显示器呈现首帧后再转焦；若用户已改选或切走，桌面留在后台。失败时可原地重试。

97. [user] AnyRemote 正式图标以启动器左下角的窗格为蓝本。由 AnyRemote 打开的远端应用窗口保留应用图标，并带上能识别远端映射的角标。

--- d2142f2 ---

98. [user] 启动器按远端分组。每组显示远端名称和菜单，下面依次列出已打开的窗口和可启动应用。空组保留组头。组菜单提供桌面直连。远端托盘图标默认不映射，用户可以在对应远端的组菜单中主动开启所选图标的映射。本机 AnyRemote 托盘菜单也提供映射远端应用窗口的入口。[分期与验收](./98.md)
99. [user] 对容易混淆的窗口拖动、标签手势和原生缩放保留可重跑的测试或回归测试。用户接受通用且健壮的源端缩放通知。

--- 0990fbf ---

100. [user] 确认「打开桌面」默认进入这台远端专用的本机 Windows 虚拟桌面。每台远端复用一个桌面，所选显示器首帧就绪后在当前本机屏幕全屏。Win+Ctrl+左右方向键留给本机，用户切回工作桌面时维持远端连接。

--- c6052b6 ---

101. [user] 同意给公共 Rust 输入库增加可选方法，让 Host 区分鼠标移动已送出和因窗口变化尚未送出。以后类似的兼容新增可以直接做，保留现有调用方的行为。
102. [user] 同意远端支持同一扇已选窗口内的系统拖放，包括让 Windows 的拖放服务接续这次移动和松手；普通实现和回归测试可以直接推进。

--- 2a022ab ---

103. [user] 映射窗口需要跨应用通用的应用内外拖拽方案。AnyRemote 透传拖拽信息，行为由参与的应用决定；不能预设标签会拆窗、合并或换序。

--- e9614c7 ---

104. [user] 拖拽的关键信息至少包括位移和拖拽内容。方案须逐一推演应用内、跨窗口、跨应用的场景、不同原生实现及边界情况，再继续开发。[场景、交接契约与反例](../../docs/windows-mapped-window-drag.md)
105. [user] 同一次手势可以进入同一远端另一扇已映射且已获控制授权的窗口，由 Windows 和应用决定是否接收。此项扩展仅限已授权映射，松手即结束这次手势的授权；仅查看的窗口不能作为输入或投放目标。

--- c9fa5dc ---

106. [agent] 两进程 Windows 原生对照证实，已打开的控件可由所属应用显式提供按该窗寿命绑定的接收接口。同进程其他窗及后来遮挡落点的窗没有收到数据对象，原窗撤权或销毁重建后旧接口均拒收。原样 Rich Edit 没有向外部进程提供同一接口；任意源或目标的系统拖放仍须单独解决。[定向交付的条件与回归](../../docs/windows-mapped-window-drag.md#已打开的窗口能否定向接收内容)

--- f48763e ---

107. [agent] Windows 原生拖放的鼠标释放、源取消和内容投放要分别核实。同像素拒收回调内先松手再露出第二个目标，后者仍可能收到内容。能标识本次操作的源可以在提交前取消它；原样 Explorer 的当前选区对象和实际拖放对象身份不同。[同窗移动、取消与回归](../../docs/windows-mapped-window-drag.md#同一窗口内移动文件及中途取消)
108. [agent] 原样 Explorer 的特定视图能在拖动起始阶段报告自己是来源；同窗进入子文件夹后信号可变回否。独立的显式传递已验证用源选区对象向指定的现有目标视图复制或退出，遮挡目标零进入、零投放。[既有视图的定向复制](../../docs/windows-mapped-window-drag.md#现有资源管理器之间的定向复制)

--- ed7e66b ---

109. [user] 工作站上的 AnyRemote 客户端供测试使用，开发过程中可以在合适的阶段直接更新。[agent] 升级后核对原配对重连，切换时机见记录 111。

--- 5775e19 ---

110. [user] 同一远端的同名窗口保留每窗一行，标出窗口序号，每行仍可直接映射。[agent] 序号放在副标题开头，按完整远端窗口目录计算，筛选、切换选中项和目录重新排序时保留窗口与序号的对应关系。

--- be27c5c ---

111. [user] 工作站的 AnyRemote 测试客户端有可用版本时就更新，随时可以停掉，包括有映射开着的时候。[agent] 通过记录 89 的验证后，正常关闭本地映射和旧客户端，保留远端应用实例及原配对，启动新版并核对重连。

--- 4679ea7 ---

112. [user] 只有需要用户亲自试用时，才主动弹出工作站客户端。[agent] 后台更新后静默恢复常驻和原配对；自动化交互验证使用独立桌面，用户仍可自行按 Win+R 唤起。

--- 3f14530 / 83d882e ---

113. [agent] 同一原窗内的系统拖放可以在离开投放目标后松手。Host 核对最后一步实际送达的坐标、原窗口和同次捕获，随后由应用决定是否换位或拆窗。没有按住鼠标时，过时的悬停被拒也应保留 Host 已确认的键盘状态。回归同时核对两端的真实松键、标签次序和紧随其后的第一个字母。[双发行包验收和原生对照](../../docs/windows-client-integration.md)

--- 3f14530 / 83d882e ---

114. [agent] Windows Terminal 最大化后还原的双机回归应对齐同一源窗口的原生模式、实际客户区、视口应答和第一幅实际呈现的还原画面。4K、192 DPI 下已实测外框恢复后仍短暂显示最大化旧帧，产生约 29 像素黑边。[还原时间线与两端证据](../../docs/windows-client-integration.md#窗口状态)

--- f80125d ---

115. [agent] 已显示的活动映射跟随源窗口最大化或还原时，要等当前附件、窗口和视口的首幅匹配画面再切换本地外框。两台 RTX 5090 测试机已验证 2214×1249 还原时的字号和边缘、连续切换、关窗后重新映射。[验收记录](../../docs/windows-client-integration.md#窗口状态)

--- 0bb8b0d ---

116. [user] 在窗口映射中显示随指针移动的原生拖影，适用于 Terminal 和其他应用。[agent] 受控桌面已取得 Terminal 标签真实透明图层，Shell 拖放参与方也能通过精确句柄取得自定义拖影。共享桌面的发布验证须包含同时移动的无关浮层、透明源窗口和松手后画面。[成对验证及发布边界](../../docs/windows-mapped-window-drag.md#原生拖影的像素来源)

--- ea528a1 ---

117. [agent] Windows 的 WinRT 拖放代理将输入与可见拖影分到两扇窗口。对可见窗口单独采集，已从 Terminal 标签及独立 XAML 应用取得原始透明拖影，并排除同时移动的外窗像素。发行版接入需验证手势归属和松手后淘汰缓存。[源码和像素实测](../../docs/windows-mapped-window-drag.md#winrt-拖影的独立窗口)

--- cf0cef0 ---

118. [user] 正式版按拖影来源统一处理，验收跟手和松手后无残留再更新测试客户端。[agent] Host 将本次系统拖放的透明图层合成到已授权的窗口映射中。后台首点起拖、快速松手和外窗遮挡须在两机核对，既检查客户端像素，也确认源应用实际完成拖放、左键和捕获已释放。[实现和双机验证](../../docs/windows-mapped-window-drag.md#映射画面中的原生拖影)

--- d4c84a5 ---

119. [user] AnyRemote 测试环境是临时的。联调和更新需要关闭测试应用或标签、归还测试会话、恢复或重启服务及虚拟机时，直接处理，不必逐次等待用户授权。

--- a16e9ec ---

120. [user] 已映射应用后续创建的独立窗口应自动捕获并映射，包括应用原生拖放拆出的窗口。[agent] 采用同一连接内的应用授权或经验证的进程寿命关联，每扇新窗独立申请映射。已有窗口保留在列表内供手动打开；新映射的出现不改变当前拖动的投放权限。

--- 52b1289 ---

121. [user] 独立映射的拖动应随本地窗口位置、重叠和前后顺序变化，Host 可移动已授权窗口以对应用户看到的布局。[agent] 两个独立进程已验证位置和前后顺序，持有捕获的控件 A 能收到映射 B 实际落点的坐标。物理 UP 必须保留本次按下的有符号终点和松手时的目标。Host 提交绝对鼠标输入时须保持每显示器 DPI 感知 V2，实际像素和手势归属分别核验。WinRT 测试源取消自己持有的操作后，同一映射可继续点击打字。原版 Terminal 在本地空白处的 UP 已送达 Host，Host 拒绝该落点，原窗仍持有两个标签。验收须核对原应用的结果、真实拆窗、两端捕获和下一次输入。[位置与层序](../../docs/windows-mapped-window-drag.md#独立映射窗口的位置和前后顺序) · [双机松手回执](../../docs/windows-mapped-window-drag.md#第一笔移动的原生坐标)

122. [user] 独占的远端工作区可以整区授权拖动。客户端仍显示独立映射的应用，未映射的远端窗口也可以收到悬停和投放。[agent] 由 Host 启动配置显式启用整区拖动，普通共享桌面继续按已映射窗口授权。单窗模式已在原版 Terminal 核实后台首拖、自然拆窗、自动映射、跨显示器及上边缘释放。另一款应用在同一物理像素分别完成无接收方和跨进程投放。[双机实测](../../docs/windows-mapped-window-drag.md#独占工作区内的单窗口拖动)

--- 163a60a ---

123. [agent] 独占工作区里，拆窗后须覆盖两扇已映射源窗分别留在不同输出时的连续操作。Host 按各窗实际几何确认布局，把超出输出的映射像素投至可达点，移动和松手复用同一落点。验收包括新窗再次拖出、两窗切换输入、跨屏合并回原窗并继续打字。[两台机器的连续拖动](../../docs/windows-mapped-window-drag.md#拆窗后在两个远端显示器上继续操作)

124. [user] 独立拖影要能经过源窗、本地空白和另一扇映射窗口，跟随真实鼠标，显示远端实际反馈，松手或取消立即消失。[agent] 双机实测了原版 Terminal 拆出再合并及合并后的输入，并用另一款应用验证禁止与 Copy 标记、连续投放和 Esc 取消。绑定同笔原生图层，独立管理采集寿命和本地撤销。[实测与实现](../../docs/windows-mapped-window-drag.md#跨映射窗口显示原生拖影)

125. [user] 映射窗口的关闭按钮应关闭对应的远端窗口，取消映射作为单独操作。[agent] 双机验证了同进程的两扇窗、远端拒绝首次关闭后继续输入、再次关闭与单独取消映射。跨窗拖动优先解析当前命中的已呈现目标；同笔拖影正文热点由客户端保持。[双机实际落点与关闭回执](../../docs/windows-mapped-window-drag.md#指针进入另一扇映射窗口)

126. [user] 从一扇窗口进入另一扇窗口的标签栏并立即松手应能合并，拖动中启动第三方截图工具也应收回鼠标。[agent] 4K、200% 的双机验收覆盖从空白直接入栏松手、窗口重叠、插入两个已有标签之间，以及合并后直接输入。截图工具只消费热键时保留拖动；选区接管捕获时取消并核对下一次真实投放。[跨窗松手](../../docs/windows-mapped-window-drag.md#跨过空白后立即松手) · [截图接管](../../docs/windows-mapped-window-drag.md#截图快捷键接管鼠标)
127. [user] 提议让独占远端会话的屏幕配置与客户端对齐。[agent] 工作站两块 4K 屏均为 200%，副屏原点为 (3840,450)。当前远端驱动将第二块屏排在 (3840,0)，Host 按映射窗口预留输出。双机已验证可见目标标签的合并、相邻控件的不同落点和后续输入；逐屏复现客户端拓扑仍待实现。[落点回归](../../docs/windows-mapped-window-drag.md#目标标签与相邻控件)
128. [user] 接入与客户端屏幕配置对齐的远端独占工作区，先在 ID4 验证驱动，再在 A9457 使用各自的签名证书。[agent] 新驱动与 Host、Windows 客户端已接通。双机验证错位双屏、跨屏合并 Terminal 标签、后续输入、连接中改布局及断开恢复。A9457 原配对实际读回与工作站相同的两块 4K、200% 输出及副屏纵向偏移。[实现与验收](../../docs/windows-mapped-window-drag.md#客户端孪生屏幕)
129. [user] 孪生屏幕更新后，从前窗将标签拖回后窗时仍看到禁止图标。[agent] 一次跨窗松手实际到达目标，落点在该窗口随后读回的 Tab 控件右侧。原版 Terminal 重叠对照中，空标题栏松手拆窗、已有标签中央松手合并。现有双机验收脚本可同时校验两处位置、原生结果和后续收键。[相邻落点回归](../../docs/windows-mapped-window-drag.md#重叠时区分标签和空标题栏)
130. [user] 鼠标移到其他标签上时，拖动的标签会消失。[agent] 拖影观察仅跟踪原按下和系统捕获，目标进入、离开继续用于输入判断。双机验证跨窗两次进入已有标签、经过空隙、同窗换序、松手清除及合并后输入。[双机悬停回归](../../docs/windows-mapped-window-drag.md#鼠标停在已有标签时的拖影)
131. [user] 标签合入目标后要重新获得焦点才能操作；Move 与禁止提示在 200% 下偏小。[agent] 已验证跨窗合并后直接打字、源窗保留与关闭两种情形；提示尺寸的处理由第 132 条修正。[双机验收](../../docs/windows-mapped-window-drag.md#合并后直接打字和拖放提示的-dpi)
132. [user] Move 提示放大后超过了标签栏高度。[agent] 跟随原生拖影的物理像素，效果提示与标签共用一次映射缩放。双机 200% 下 Move 为 75×37，禁止标记为 32×32，标记内部逐像素相符。[原生画面对照](../../docs/windows-mapped-window-drag.md#合并后直接打字和拖放提示的-dpi)
133. [user] 200% 下保留拖放效果提示的原生尺寸，把 Move 和禁止符号渲染清楚。[agent] 在最终物理像素重绘已识别的系统提示笔画；双机实测 Move 75×37、禁止 32×32，两个方向合并后均收到首键。[截图与回归](../../docs/windows-mapped-window-drag.md#合并后直接打字和拖放提示的-dpi)
134. [user] 保留远端 Move 和禁止标记的真实像素，并批准在启动请求中携带客户端屏幕配置。[agent] 第 133 条的本地重绘已撤下。受管应用启动前读回孪生屏的位置、尺寸和 DPI；双机在 200% 对照了新进程及原生效果像素，另记录了相对指针的位置差。[启动与截图回归](../../docs/windows-mapped-window-drag.md#从启动器按客户端-dpi-创建应用)
135. [user] 独立映射窗口应支持标题栏首次拖动、拖到屏幕顶边最大化，并在无任务栏的显示器上填满工作区。[agent] 双机验证了从后台首次拖到另一屏顶边，两端实际窗口和视频均填满副屏；记录了还原过程中强制改动几何时被拒的首拖。[首拖和工作区验收](../../docs/windows-mapped-window-drag.md#标题栏首拖与跨屏顶边最大化)

--- 53381c7 ---

136. [user] 重新梳理并重构拖拽、窗口映射、孪生屏幕和中断边界，直到各种窗口位置与操作顺序都能稳定使用。[agent] 客户端仅在输入提交成功后取得按钮或键盘所有权；未发送按键的提交失败会撤回飞行状态，激活失败、Host 视图释放、失焦和捕获转移都只清理真实远端输入并使旧手势整体失效，不新增协议字段或应用特例。[不变量与待验收场景](./136.md) · [正式说明](../../docs/windows-mapped-window-drag.md#输入所有权与中断清理)

--- d79329c ---

137. [user] 接受一体化客户端加本机被控管理、系统常驻服务支持虚拟屏独占与当前桌面直连双模式，以及在线一次性配对码与单文件配对包多客户端管理方案，授权直接实现直观自然的界面设计。[产品与服务架构](./137.md)
138. [user] 接受先重构底层窗口空间舞台与跨窗拖拽隔离架构，并放开同时映射窗口与显示器上限。[agent] 以无锚点舞台几何、待应用布局合并队列与 1×1 StageShield 空白隔离层统一三类会话模式下的跨窗拖拽，修复启动显示器目标为空、后台首点 Z 序自失效与布局代数比对三处缺陷，并将并发映射上限提升至 16 窗、8 显示器。[空间舞台与拖拽隔离](./138.md)

--- 5170167 ---

139. [agent] 系统拖放接收方除独立进程 DataExchangeHost 外同步支持原线程 ole32!DoDragDrop（CLIPBRDWNDCLASS），客户端补齐多视图切换的事件驱动延迟选择队列与后台首点平移场景兼容，被控服务完善保护目录继承校验、会话提供器轮换退场与已注册 TIP 路径解析；双虚拟机已完成双模式服务、12 位在线配对与即时吊销、6 窗并发映射及 StageShield 空白隔离跨窗 OLE 拖放验收。[双机联调与 OLE 拖放交接](./139.md)

--- 35bddc8 ---

140. [user] 实测反馈映射的 Terminal 窗口只能拖动一小段距离，且 Notepad 标签页拖动无反馈。[agent] 根窗口系统移动手势改为校验已生效的布局代数而非起拖前静态矩形，标题栏平移反馈兼容 User32 取整超调与工作区钳制；`anyremote-windows-control` 与 `windows-host` 接入脱离 Win32 线程捕获队列的 WinUI 3 `DataExchangeHost` 进程外拖放路由、`StageShield` 捕获判定与 `DragVisualWindow` 浮动拖影采集，并支持同进程多子线程窗口源内释放；双虚拟机已通过 Terminal 双路径长距／越界拖动、Notepad 标签拖影与拆窗及 6 窗 OLE 回归。[整窗长距拖动与 WinUI 标签拖影](./140.md)

--- 06a81de ---

141. [user] 要求带入用户真实操作与复杂应用（可按需在虚拟机中安装更多程序）持续迭代，并补全已预研的各项能力，按合适频率提交推送，目标是在此轮结束后无易触发的 P0 缺陷与明显功能缺失。
142. [agent] 补齐 MSIX／打包应用（`FOLDERID_AppsFolder` + `IApplicationActivationManager`）与资源管理器发现启动及 48×48 图标、UWP `ApplicationFrameWindow`（`CoreWindow` 重设父窗退役与真实宿主进程解析）、单实例与 Packaged COM 启动移交（`explorer.exe` 退出码 1、`Code.exe` 残留子进程作业、`wt.exe` 跨进程移交）、友好窗口应用名、`0×0` 系统代理幽灵窗口过滤、静态窗口 DWM 扩展边框异步收敛首帧恢复，以及客户端事件驱动指数退避自动重连，并在双虚拟机完成 8 款复杂应用并发启动映射与服务重启自动重连验收。[打包与单实例应用启动及自动重连](./142.md)

--- a202083 ---

143. [agent] 补齐 `"PNG"` + `CF_DIBV5`／`CF_DIB` 无损透明图像双向剪贴板、保留空目录且严格拦截重解析点的递归文件夹传输与文件夹选择发送动作，以及基于映射窗口坐标换算与 `IShellWindows` -> `IShellView` -> `IDropTarget` 的资源管理器拖放直投（辅以 `CF_HDROP` 剪贴板兜底），并在双虚拟机完成四角像素与半透明通道核对、文件夹拉取及真实资源管理器跨机拖拽直投验收。[图像剪贴板、文件夹传输与直投](./143.md)

--- 31bd655 ---

144. [agent] 打通 Windows `WebAuthN_Channel` 动态虚拟通道端到端 Passkey 转发：会话提供器在准入期内经 Session／SID 校验移交单次运行命名管道给 `TermService`，Host 以 1600 字节 WTS 分片桥接至 `ARPK` QUIC 双向流，兼容 Windows 11 `webauthn.dll` 真实 MS-RDPEWA 报文、CTAP `credProtect` 与 CBOR 凭据响应编码，客户端提供带远端证书指纹核验且默认拒绝的本地同意弹窗及跨并发通道 GUID 取消，并已在双虚拟机完成能力查询、拒绝授权与跨通道取消端到端验收。[WebAuthn／Passkey 动态虚拟通道转发](./144.md)

--- 609687e ---

145. [agent] 支持远端 UAC 安全桌面（`WinSta0\Winlogon`）临时视图与提权应用跨 UIPI 启动映射：Host 主进程使用非提权 `TokenUIAccess = 1`（`S-1-16-12304`）并在启动用户应用与 `ShellExecuteExW("runas")` 时切换 `S-1-16-8192` 模拟令牌，独立捕获进程使用 `WindowTracker::track_read_only` 跨 UIPI 采集 `0x3000` 高完整性窗口，`AnyRemoteServer` 按严格 `consent.exe` 校验在 `WinSta0\Winlogon` 启动 DXGI／GDI `--uac-helper` 经 `ARUC` 流驱动客户端 `AnyRemote · 远端安全桌面 (UAC)`，取消后保留启动器查询与选中项并恢复原映射，已在双虚拟机完成 `MdSched.exe`、`regedit.exe`、`hdwwiz.exe` 取消／确认映射与跨 UIPI 关闭验收。[UAC 安全桌面与提权应用](./145.md)

--- b6efb24 ---

146. [agent] 完成同一远端会话及应用实例在独立 APP 与完整桌面模式间的无缝切换（含专属虚拟桌面往返、全屏桌面内唤起启动器不跳回原桌面、完整桌面下 UAC 恢复，以及无既有输入租约／后台窗口视口异步还原期间的 `LeaseState::Releasing` 隔离修复），并实现零注入、默认关闭的远端系统托盘按需映射（`NotifyIconSettings` + `Shell_NotifyIconGetRect` + `Shell_TrayWnd` UIA 发现既有与新增图标、加载态与空态区分、本机 Tauri `TrayIcon` 角标镜像、左右键转发与唤醒窗口自动映射、取消映射与 `NIM_DELETE` 自动清理及 `IsPromoted` 还原），双虚拟机端到端验收全部通过。[模式切换与托盘按需映射](./146.md)

--- b0b8001 ---

147. [agent] 执行覆盖复杂应用并发启动、无损透明 PNG 剪贴板与资源管理器直投、WebAuthn Passkey 同意与跨通道取消、UAC 安全桌面提权与跨 UIPI 关窗、APP／完整桌面切换与按需托盘映射及服务重启自动重连的 6 阶段双机连续回归，修复高负载缩略图子进程超时误熔断、UIAccess（`0x3010`）宿主读取中完整性自定义剪贴板格式 `"PNG"` 受阻（引入同程序 `0x2000` `--clipboard-worker` 与 `EnumClipboardFormats`）及零活动窗口断连时 `TwinDisplays` 泄漏三处缺陷。[多应用全链路回归修复](./147.md)

--- c0aa4d1 ---

148. [user] 反馈启动器搜索应用时列表渲染闪烁。[agent] 搜索输入变化期间保留并按标签／关键字前缀即时收窄同远端已返回的应用候选（含退格历史），抑制 120 ms 内快响应的首帧「正在搜索应用…」空态闪现，按回车启动时自动等待飞行中的最新搜索完成，并在同一桌面授权周期内跨按键保留启动器只读图标读取许可。

--- a5b664b ---

149. [user] 询问应用列表中同时出现 `code` 与 `Visual Studio Code` 的区别，反馈列表图标加载不稳定、启动界面先显示「已映射」但映射窗口仍需等待较久才建立，并要求修改后自行充分试用把玩、自主修复容易发现的明显问题再交付。
150. [agent] 应用发现将注册表 `App Paths` 与开始菜单快捷方式按规范化可执行文件合并去重、保留命令别名、跳过 `WindowsApps` 打包路径并默认取可执行文件父目录为工作目录，搜索改为按精确名／命令词元／标题前缀／词首前缀多级相关度排序并剔除打包应用 Publisher 哈希噪声；图标链路改为 Host STA 公寓提取加 `IShellItemImageFactory` 回退与 GDI 缩放舍入容差、`ClientCore` 跨搜索保留已披露图标授权不中止在途读取、Tauri 内存缓存与忙重试、前端 LRU 图标缓存加滚动预取与失败退避重试；「已映射」严格以 `WindowPresentation::Ready` 首帧呈现为界（首帧前展示「正在建立映射…」并跳过阻塞式图标消息），Host `--media-worker` 启动即预热 D3D11 与硬件 H.264 编码器，同时补齐启动器中文拼音预编辑即时搜索、`Win+R` 终止未提交组合串及连接中／离线空态提示，并清理 `remote 1` 历史遗留测试启动项，已在双虚拟机完成真实按键／滚动／拼音／多应用映射与全屏桌面往返实测验收。

--- b63e65e ---

151. [user] 反馈在映射的资源管理器中新建文本文件后打开无反应，要求严肃代入希望将 AnyRemote 作为实际远程应用方案的真实用户深度体验把玩并自主修复遇到的问题。
152. [agent] 完成资源管理器全操作、多应用开发流、浏览器标签拆窗与多窗口重叠缩放跨屏、UAC 安全桌面与提权控制台、双向剪贴板／托盘镜像／独立 APP 与完整桌面双路径往返五组真实用户旅程深度实测，修复沉浸式高 Z-band 系统窗口（`OpenWith.exe`）发现置顶、跨应用唤起与单实例重激活自动映射及 `PendingCleanup` 输入恢复、浏览器拆窗同线程兄弟窗口移动交接、UAC 点击重入崩溃与退出后多窗口 Z 序恢复、`ConsoleWindowClass` 非 GUI 线程键鼠拖拽输入与 Windows 11 默认终端启动移交、`AlphaMode::Opaque` 消除终端字形白斑、多窗口并发 D3D11 解码共享 `IMFDXGIDeviceManager` 与硬件编码器流变更重协商，以及退出完整桌面后全部原独立映射窗口自动恢复。[深度把玩与全工作流缺陷清扫](./152.md)

--- 28e3607 ---

153. [user] 反馈多窗口远端应用在任务栏未合并为一组（应与本地原生应用分组规则一致）、输入法无效、窗口未获焦时鼠标移动未传递，并要求扩展试用路径继续发现并修复盲区问题。
154. [agent] 协议在 `WindowInfo` 增加可选 `app_group_id`（按窗口显式 `PKEY_AppUserModel_ID` > 打包进程 AUMID > 规范化 EXE 路径生成），客户端按 `backend_id + app_group_id` 设置映射窗口 `PKEY_AppUserModel_ID`，使同名远端多窗合并且与本地原生应用隔离；文本链路支持 Win11 Notepad 等多线程应用聚焦子编辑器线程注入与动态重绑、进程级单调 `EPOCH`、`WM_KILLFOCUS` 唤醒、`WM_NCDESTROY` 同步清理与目标 UI 线程退出确认释放，并修复窗口模式因标题变更推进 `input_revision` 导致首字即中止组合串及候选框跳动；新增无租约、不抢焦点的 `InputCommand::Hover` 与 `HoverWheel`（含 `hover_pointer` 能力协商与活跃／后台停靠视图转发）实现未获焦悬停与滚轮滚动，并修复客户端异常断开快速重连时因旧连接未超时导致孪生屏拓扑占用失败，已在双虚拟机完成 Notepad 多窗多标签／查找栏、Edge、VS Code 与 Explorer 实测验收。
155. [agent] 修复映射窗口被 FancyZones 等快速拖拽贴边时卡在“远端布局未确认”且出现左右黑边与底部 6px 裁切的问题：主机端将并发布局占位错误类型化为 `ViewportBusy -> ErrorCode::Busy`、`SetWindowViewport` 到达时干净取代待处理 `pending_layout`、将 `begin_display_viewport` 中初始 `target.snapshot()` 的瞬态 `StateChanged` 延后至 `Stage::Admission` 重试，并按 `DWMWA_EXTENDED_FRAME_BOUNDS` 不可见缩放边框适度放宽 `ResizePlan::fit_to` 外框拟合（保证客户区仍在 `rcWork` 内）；客户端在 `views.layout.pending()` 或 `modes.in_flight()` 期间暂存待发视口、对 `Busy`/`StaleGeometry`/`CleanupPending` 做有界指数退避重试，并在重新获焦已失败窗口时自动重试；此外由于 Windows 11 24H2 忽略 `ITaskbarList3::SetThumbnailClip`，在 `viewer_thumbnail.rs` 中改为仅在映射窗口处于黑边信箱态（`surface != client`，如后台停靠窗或固定尺寸窗）时按需启用 `DWMWA_FORCE_ICONIC_REPRESENTATION` / `DWMWA_HAS_ICONIC_BITMAP`，通过 `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)` 裁切视频区域提供无黑边任务栏缩略图与实时预览，一旦恢复 1:1 匹配立即切回原生 DWM 实时缩略图，已在双虚拟机实测验收。
156. [agent] 修复用户实测发现的四项体验问题并完成双虚拟机全链路实测：1) File Explorer 输入法支持（地址栏、搜索框与 `F2` 文件重命名）：在 `anyremote-windows-text` 的工作线程安装按目标进程过滤的事件驱动 `SetWinEventHook(EVENT_OBJECT_FOCUS)`（配合 `MsgWaitForMultipleObjectsEx` 零轮询即时感知子控件焦点切换），新增进程外 MTA `uia.rs` 检查 WinUI 3 / XAML Islands 输入站点（校验 `CurrentProcessId`/启用/非密码/非只读与编辑控件类型）并在 TSF `GetTextExt` 为空或裁切时以 UIA `CurrentBoundingRectangle` 回填候选框坐标，同时为传统 Win32 `Edit` 补充 `GetGUIThreadInfo::rcCaret` 屏幕坐标映射并在 `blocked_context` 保留 `GetFocus()` 句柄；2) 远端鼠标光标形状同步：在 `PROTOCOL_VERSION = 4` 向后兼容地新增 `Welcome.cursor_shape`、`Command::SetCursorWatch` 与 `ServerEvent::CursorChanged`（支持 16 种标准 `IDC_*` 共享句柄零拷贝同步、隐藏态以及受限 `<= 64x64` 自定义光标平面），主机端 `cursor.rs` 使用 `EVENT_OBJECT_NAMECHANGE` + `EVENT_OBJECT_SHOW..=EVENT_OBJECT_HIDE`（仅 `OBJID_CURSOR`）事件驱动观测，客户端 `viewer_cursor.rs` 与 `client_views.rs` 在 `WM_SETCURSOR` / 悬停刷新与新建映射窗继承当前光标形状；3) 触控板快速双击稳定性：在 `hit_test.rs` 增加 `RecentClientHit`（550ms/8px 内二次主按键直接走有序输入流，避免多余 `WindowHitTest` 往返），并修复无关悬停工具提示变更导致在途点击被误取消的问题；4) 新开窗口立即被 FancyZones 贴边导致的分辨率失配竞态：在 `client.rs` 的 `Event::Viewport` 中当 `modes.blocks_input()` 时暂存而非丢弃、`viewport_reply` 记录调整后的实际本地视口，并在 `flush_viewport()` 空闲时比对 `confirmed.local != live` 自动补发 `SetWindowViewport`。
157. [user] 每次收到用户反馈都应审视此前试用链路的盲区、扩展试用范围主动排查同链路上其他潜在问题，并将试用案例持续沉淀更新至专门文档。[agent] 在 `docs/windows-dogfooding-cases.md` 建立活试用与回归用例清单（包含历史反馈→盲区复盘映射表及 A–E 五大链路用例矩阵），并在本次反馈排查中一并修复：1) Explorer 右键“在终端中打开”后点击 Windows Terminal 立刻崩溃消失的 P0 问题（根因：`bridge.rs::resolve_dispatch_target` 将同线程焦点路由至 `Windows.UI.Input.InputSite.WindowClass`，随后 `agent.rs` 调用 `SetWindowSubclass` 触发 `InputHost.dll` `0xc0000409` `__fastfail`；改为同线程始终返回 `root` 且永不对 `InputHost.dll` 输入站点子类化）；2) 自绘标题栏映射窗口上边缘双层加粗边框（`viewer_frame.rs` 非最大化 `top_inset` 由 `1` 改为 `0`，与 Win11 原生自绘窗口一致）；3) 主动扩展审计发现的未聚焦点击/双击受无关悬停 tooltip 表面变化误取消的缺陷（`viewer_selection_press.rs`），均已在双虚拟机实测通过，同时在用例清单记入探索中发现的越界右键菜单黑色阴影（E5）待后续专项处理。
158. [user] 禁用独立映射应用窗口的视频缩放，并先尝试远端驱动的实时 resize 方案（兼容 PowerToys FancyZones 自动贴边收敛）。[agent] 在 `apps/debug-client/src/viewer.rs`、`viewer_thumbnail.rs` 与 `client.rs` 实现：1) `layout_picture()` 对独立应用映射窗口彻底禁用 `viewport::fit` 缩放与居中黑边，始终以远端帧真实 1:1 像素锚定于 `(0, 0)`（独立桌面模式仍保留自适应缩放），`viewer_thumbnail.rs::clip_rect` 同步更新为左上角 `(0, 0)` 裁切且在 `surface >= client` 时直出原生 DWM 缩略图；2) 在 `WM_ENTERSIZEMOVE` 模态拖拽期间放开 `WM_SIZE -> viewport_changed` 并通过 `WAKE` 实时唤醒 `service_modal`、`enqueue` 对同视图跨事件合并最新 `Event::Viewport`、主循环在 `in_modal_loop()` 期间放行实时 1:1 帧呈现，松手 `WM_EXITSIZEMOVE` 后恢复严格输入/帧屏障并对最小尺寸 clamp 执行最终对齐；已完成双虚拟机手动拖边框、FancyZones 瞬间贴边及后台停靠窗 1:1 收敛实测并更新 `docs/windows-dogfooding-cases.md`。
159. [user] 反馈拖边框时本地容器明显比内容跟手，且静止时窗口圆角处可见黑色背景，要求改为纯远端驱动同步更新并消除四角黑边。[agent] 1) 在 `apps/debug-client/src/viewer_resize.rs` 实现纯远端驱动锁步缩放（接管 `WM_NCLBUTTONDOWN` 边框／角及 `START_FRAME_GESTURE` 自绘顶边拖拉，保留 `HTCAPTION` 原生标题栏拖动与 FancyZones 贴边）：指针移动期间绝不提前改写本地容器尺寸，仅转发 `Event::Viewport`，在 `Presenters::present` 调用 `Presenter::draw` 前由 `sync_remote_driven_frame` 按对侧静止边锚定同步调整容器与视频子窗尺寸至刚到达的 1:1 远端帧，做到每帧 `container == content` 零黑缝、最小宽度零越界零弹跳、`Esc` 中途取消复原及未聚焦停靠窗直接拖边框生效；2) 定位静止黑角根因为 PowerToys FancyZones 贴边将本地窗口设为 `DWMWCP_DONOTROUND`（直角）而远端窗口仍为 Win11 圆角导致 WGC 在四角输出黑色三角；在 `apps/windows-host/src/window_stream.rs` 新增 RAII `CornerSquareGuard`，捕获期间将远端窗口暂设为 `DWMWCP_DONOTROUND` 并在解除捕获时还原原属性，彻底消除直角贴边黑角与圆角 H.264 4:2:0 暗角渗色；双虚拟机已完成按住中途抓图、四边与最小宽度／`Esc`／后台窗拖拉、FancyZones 贴边及 6× 四角放大目视验收，并同步更新 `docs/windows-dogfooding-cases.md`。
160. [user] 反馈窗口菜单尚不支持“取消映射”、未获取焦点时鼠标光标模式似乎未同步，同时确认上轮重构后 PowerToys 快捷键+拖动直接放入指定区域已可正常使用。[agent] 1) 窗口菜单“取消映射”全入口补齐：在 `crates/anyremote-session/src/protocol.rs` 的 `ServerEvent::WindowHitTest` 向后兼容新增可选字段 `caption_menu`，Host `runtime/hit_test.rs` 识别自绘标题栏根窗 `HTCAPTION`/`HTSYSMENU` 及子窗（含 Explorer `TITLE_BAR_SCAFFOLDING_WINDOW_CLASS` 与 `HTTRANSPARENT` 透传），客户端新增 `viewer_menu.rs` 在 `Alt+Space` 与自绘标题栏顶部区域右键命中标题栏时（`client_pointer.rs::CaptionMenuProbe`）弹出同步项状态的本地 `GetSystemMenu`（含“取消映射”），同时保留右键标签页/控件转发远端菜单及 `HTCAPTION` 左键拖动与 PowerToys 贴边；2) 未聚焦及异步应用光标同步修复：定位 Electron/Chromium（VS Code）与 WinUI 3 异步 `SetCursor` 不稳定触发 `EVENT_OBJECT_NAMECHANGE` 且 `mark_dirty()` 在 `SendInput` 后 0 ms 过早采样导致光标滞后一拍甚至停驻卡死，在 `apps/windows-host/src/cursor.rs` 与 `runtime.rs` 增加有界两段收敛采样（`+16ms`/`+48ms` 后归零休眠），在 `client.rs` 修复 `hover_in_flight` 遇 `ServerEvent::Error`/断连未清理导致的永久卡死，并在 `client_pointer.rs` 补齐本地聚焦但远端未前台时的悬停回退；双虚拟机已完成 Notepad/Explorer 标题栏右键与标签页右键对照、`Alt+Space`、点击“取消映射”保留远端窗口及 VS Code 未聚焦单步多区域光标实测验收，并更新 `docs/windows-dogfooding-cases.md`。
161. [user] 反馈任务栏菜单也可加上“取消映射”，询问启动窗口被 PowerToys 自动 align 到区域左上角的干净处理方式，并报告点击“将会话管理权限还给远端”后客户端持续重连且连不上。[agent] 1) 任务栏图标右键菜单（Jump List）“取消映射”：新增 `apps/desktop/src-tauri/src/shell_jumplist.rs`，在独立 STA 线程通过 `ICustomDestinationList` 按映射应用/桌面 AUMID 动态发布用户任务（单窗“取消映射”，同组多窗“取消映射全部窗口”及各窗条目，末窗关闭与退出时 `DeleteList`），经 `tauri_plugin_single_instance` 接收 `--unmap-window`/`--unmap-display`/`--unmap-group` 静默解除映射且不弹出启动器；2) 启动窗口排除 FancyZones：因启动器与映射窗口共享 `anyremote-desktop.exe` 进程，不能在 PowerToys 按进程排除；在 `apps/desktop/src-tauri/src/launcher.rs` 通过 `WM_STYLECHANGING` 子类拦截 `tao` 的 `WindowFlags::apply_diff` 样式覆写，使搜索面板恒为 `WS_POPUP | WS_EX_TOOLWINDOW`（移除 `WS_CAPTION` / `WS_EX_APPWINDOW`、保留圆角阴影并按指针所在显示器工作区居中），原生避开 FancyZones 而不影响映射窗口贴边，切换到“管理远端 / 本机被控”页面时恢复普通 `WS_EX_APPWINDOW` 窗口；3) 归还远端控制权后持续重连且服务端卡死根因与修复：现场取证发现 `windows-session-host` 归还控制台阶段写 `journal.json` 时与 `AnyRemoteServer` `DirectoryWatch` 并发读锁触发 Windows `MoveFileExW` `ERROR_ACCESS_DENIED (0x80070005)` 导致 `restore()` 中断于 `Phase::Pending` 且未恢复物理控制台，同时 `service.rs` 漏判 `Pending`/失败/协调进程退出而永久停在假 `exclusiveReady`，客户端 `host/remotes.rs` 也未在归还控制权后关闭 `desired_online`；已在 `windows-session-host/src/native.rs` 与 `windows-host/src/server_state.rs` 加入有界瞬态共享冲突重试，在 `service.rs` 识别 `Complete`/`Pending`/协调进程退出并调用 `Recover`+`Stop` 收敛至 `pausedLocalTakeover`，在客户端 `host.rs` 与 `host/remotes.rs` 遇显式归还控制权或远端本地接管时清零 `desired_online` 并展示平静离线说明（手动重连可再次接入）；全部 3 项均已完成双 VM 截图与点击实测验收并更新 `docs/windows-dogfooding-cases.md`。
162. [user] 反馈深色模式下启动器外围出现白色边框（含左上角标题残影），并要求远端托盘图标不再叠加右下角角标（因图标过小且容易遮挡应用自身的功能性右下角状态标），改为在悬浮标题中体现远端差异。[agent] 1) 启动器边框修复：定位 `tao` 在 `MARKER_UNDECORATED_SHADOW` 下的 `WM_NCCALCSIZE` 固定缩进 8px DWM 阴影边距，而此前将 `GWL_STYLE` 改为 `WS_POPUP` 破坏了 DWM 透明阴影帧导致该 8px 区域被绘成经典白色非客户区边框；改为保持 `GWL_STYLE` 完全不动、仅通过 `WM_STYLECHANGING` 改写 `GWL_EXSTYLE`（`WS_EX_TOOLWINDOW` 且无 `WS_EX_APPWINDOW`）即可同时排除 PowerToys FancyZones 并保持 `tao` 原生透明阴影边距，已在 `ANYREMOTE-UI2` 切换深色模式后 1:1 裁切截图目视确认四边干净无白边；2) 远端系统托盘图标去角标：更新 `apps/desktop/src-tauri/src/tray_bridge.rs` 直接使用远端原始 PNG 图标不再叠加右下角角标，并将悬浮标题格式化为 `<标题>（远端 · <远端名>）`（空标题回退 `远端托盘图标（<远端名>）`）；已更新单元测试与 `docs/windows-dogfooding-cases.md`。
163. [user] 反馈 `Shift + 拖动` 贴边到 PowerToys FancyZones 在 VS Code 上不生效，并明确架构约束：实现中尽量不要出现针对特定程序和环境的补丁；确有需要时考虑提供架构内自用的插件机制方便以后扩展。[agent] 采用 100% 通用 Win32 协议层方案（零应用/PowerToys 专属判断）：1) 在 `apps/debug-client/src/{viewer_state,viewer,source_drag,client_pointer}.rs` 区分拖拽修饰键（`Shift`/`Ctrl`）与非拖拽组合键（`non_drag_chord`，仅辅助键/`Alt`/`Win`），放行按住 `Shift` 启动标题栏拖拽与子窗自绘标题栏跟随；2) 在 `apps/windows-host/src/runtime/source_drag.rs` 允许 `caption_child` 拖拽在仅按下拖拽修饰键时进入 `follow_root`；3) 新增 `handoff_caption_move`——当任意子窗承载自绘标题栏的应用（VS Code / Explorer / Electron / WinUI 等）在远端确认进入顶层移动（`GUI_INMOVESIZE` → `RootTranslation { caption_drag: true }`）时，先释放远端拖拽并向本机窗口投递原生 `WM_NCLBUTTONDOWN(HTCAPTION)` 移动循环（以实时 `GetCursorPos` 为锚点），从而原生触发 `EVENT_SYSTEM_MOVESIZESTART / EVENT_SYSTEM_MOVESIZEEND` 供 FancyZones 与 Windows Snap 接管；4) 单元测（`anyremote-debug-client` 260 passed、`anyremote-windows-host source_drag` 66 passed）与双 VM 挂载真实 `SetWinEventHook` 实测 VS Code / File Explorer / Notepad 的 `Shift+Drag` 与 `Drag+Shift` 6/6 全通过，已更新 `docs/windows-dogfooding-cases.md`（F20、E8）。
164. [user] 反馈两个后续问题：1) `Shift + 拖动` VS Code 贴入 PowerToys FancyZones 格子后，先正确填充但紧接着底部收缩留出约 14–16px 间隔；2) 最大化窗口后无法直接拖动一步完成还原与拖动，拖动只会使窗口还原。[agent] 同样采用 100% 通用 Win32 机制修复：1) 底部回缩根因是 `apps/debug-client/src/viewer.rs` 的 `outer_for_client` 在计算 `usable` 时把隐形 DWM 缩放边框（200% DPI 下约 16px）从 `rcWork` 扣除，一旦远端应用返回哪怕 1px 差异触发 `accept_native_size` 即把高度缩减 14–16px，且 Host 侧 `apps/windows-host/src/runtime/viewport.rs` 非 `twin_monitor` 分支也未调用 `fit_for_invisible_frame`；已在 `viewer_frame::invisible_insets` 与 `outer_for_client` 扣除隐形边框并允许 `accept_native_size` 保持 `rcWork` 满高不缩水，Host 侧统一经 `fit_for_invisible_frame` 适配；2) 最大化一步拖移还原根因是子窗自绘标题栏窗口在最大化态进入远端 `GUI_INMOVESIZE` 时因 `original.maximized` 被阻断，仅下发普通 `WindowChanged` 触发 `ShowWindow(SW_SHOWNOACTIVATE)` 还原而中止拖拽；现于 `apps/windows-host/src/runtime/{hit_test,source_drag}.rs` 识别最大化窗持左键退出最大化并直接进入 `GUI_INMOVESIZE` 的通用信号下发 `caption_drag: true`（同时容忍其瞬态 `PointerMove`），客户端 `apps/debug-client/src/{source_drag,client_pointer,client_window_mode,viewer}.rs` 静默按原抓取比例锚定还原并交接给原生 `WM_NCLBUTTONDOWN(HTCAPTION)` 移动循环（在 `WM_ENTERSIZEMOVE` 同步还原后视口）；已在双 VM 实测 VS Code / File Explorer / Notepad 的满高奇数宽贴边 `bottomGap=0`（3/3）及最大化一步还原拖动触发 `START->END` 并跟随指针落位（3/3），并补充单元测试与 `docs/windows-dogfooding-cases.md`（F21、E9）。
165. [user] 反馈两个新问题：1) 映射 VS Code 后窗口不会自动跳到最前面；2) Edge 的标签无法拖拽出标签栏。[agent] 仍坚持 100% 通用 Win32 / 协议机制修复，并同步根除复现中暴露的最大化窗口冷开 12s 首帧超时死锁：1) 映射自动前置与最大化冷开死锁：在 `apps/debug-client/src/client_presentation.rs` 与 `apps/desktop/src-tauri/src/remote/presentation.rs` 引入 `last_ready_generation`（`Target::Window` 在首帧就绪后的健康视口重协商期间持续可聚焦，避免 FancyZones `EVENT_OBJECT_SHOW -> SetWindowPos` 或最大化 `sync_window_modes` 推进代次导致 `focus_presented_window` 报“画面已变化”；`Target::Display` 保持严格代次），在 `apps/debug-client/src/client.rs` 移除 `modes.blocks_input()` 期间回写 `viewport.deferred` 导致的 `Presentation::Wait` 循环死锁，在 `viewer.rs::show_mapping` 增加 `BringWindowToTop` 与同进程 `AttachThreadInput` 兜底，并在 `launcher.rs`/`host.rs` 通过 `GA_ROOTOWNER` 放行启动器所属弹窗；2) Edge/Chromium 标签页拖出：在 `crates/anyremote-windows-control/src/input.rs` 新增 `SiblingMoveHandoff::{Pending, Active}` 状态识别并在 `workspace_drag.rs` 预写捕获切换时返回 `Ok(false)` 延迟观测而不触发 `StateChanged` 释放；Host `attachment.rs`/`runtime.rs`/`source_drag/{mod,layout_capture,deferred}.rs` 为同线程兄弟窗口从创建置前到进入 `GUI_INMOVESIZE` 的过渡提供有界 800ms `Pending` 宽限（耐受短暂空前台闪烁与有序排队 `Left UP`），并在 `text.rs`/`text_integration.rs` 使兄弟窗口移动交接保留期间 `observe_text()` 与空闲 `FocusLost` 的 `poll_text()` 仅静默撤销文本租约而不调用 `release_view()` 中断拖拽；客户端 `client_views.rs::tick_parked` 在拖拽/按键按住期间改为被动后台展示关联新窗并延后至松手后 `follow_foreground` 前置；已完成全部单元测试及双 VM 截图实测（前置 7/7 含普通/FancyZones 竞态/直接 CDP 竞态/最大化 VS Code 与 Edge/最小化/已映射遮挡，Edge 标签拖出在已开文本租约下最大化向下/普通向上/普通持续向下 3/3 全通且像素级对齐，最大化 VS Code 一步还原拖动无退化），并更新 `docs/windows-dogfooding-cases.md`（F22、F23、A10、D5）。
166. [user] 实机试用反馈 Edge 标签拖出完成度仍差（缺少中间态、拖动中途突然终止等），且建立 Edge 映射时窗口仍未自动跳到最前面。[agent] 结合实体机远端 `A9457` `host.stderr.log` 现场证据与全链路审计，定位 7 处根因并全部以 100% 通用 Win32 / 协议机制彻底修复：1) **鼠标点击启动器映射未前置**：`apps/desktop/src/ui/launcher.tsx` 的被动悬停 `onPointerMove -> selectResult` 在首帧等待期误递增 `interaction.current++` 取消 `opened.focus()`，改为仅显式键盘/点击改选取消在途焦点交接；`apps/desktop/src-tauri/src/remote/presentation.rs::Observation::result()` 统一按 `last_ready_generation` 对 `Target::Window` 判就绪（与 `focusable()` 对齐），`viewer::show_mapping` 补充 `SetWindowPos(HWND_TOP)`、`host.rs` 增加拒焦诊断；2) **超长拖动 ~1s 中断（`held motion deadline expired`）与跨同应用双窗拖入中断（`scope changed`）**：`crates/anyremote-windows-control/src/input.rs` 的 `sibling_move_handoff_state()` 将“同线程可见前台兄弟顶层窗持活鼠捕获（含子窗捕获，无需 `GUI_INMOVESIZE`）”直接识别为 `Active`；`apps/windows-host/src/runtime.rs` 对活动 sibling `PointerMove` 跳过逐移动同步 `observe()` 并放行 `ObservationRecovery` 持续重试，`deferred.rs` 在 `sibling_move_capture()` 时立刻唤醒并恢复排队移动；`workspace_drag.rs` 预写前遇 `StateChanged` 返回 `Ok(false)` 重观测、`layout_capture.rs` 使拖出后回插原窗继续走 `workspace_control_input` 完成滑动与释放；3) **拖出中途实时可视浮窗与 60–85Hz 跟手平滑移动**：`apps/windows-host/src/runtime/{parallel_views.rs,parallel_views/attach_wait.rs}` 允许被动并行视图在活动 sibling 拖拽期间免目录静默附着且附着/退役不调用 `advance_input_scene` 打断活跃拖拽；`media_ipc.rs`/`media_worker.rs`/`media_stream.rs`/`window_stream.rs` 为被动视图提供 `allow_translation`（允许纯 `(x, y)` 平移不丢编码帧，选为活跃视图时立刻切回严格 `matches_native` 并请求关键帧），并在 sibling 移动期间经 `publish_live_parked_positions()` 直推实时坐标；客户端 `client.rs`/`related_windows.rs`/`client_views.rs`/`viewer.rs`/`viewer_pointer.rs`/`viewer_layout.rs` 在 `PointerRoute::{Source,Mapped,Direct}` 拖拽期间即刻打开并 `show_above_noactivate` 展示新关联窗，借助 `drag_passthrough` + Z 序穿透（跳过透明分层辅助窗且排除布局上报）避免抢焦点与污染落点，随实时坐标/视频帧连续平移并在松手后清穿透并自动前置。双 VM 全量复验覆盖鼠标点击+悬停漂移（普通/已映射遮挡/最大化+FancyZones 竞态）、>3.49s 85Hz 连续长距拖动（中途 4 个检查点实测浮窗实时跟手）、最大化上方浮窗拖出、拖出半透明浮窗→回插原窗标签栏→滑行→松手、双 Edge 跨窗拖入标签栏并滑行 >1s 松手、以及向上拖出空白桌面全部通过且 `host.stderr.log` 0 异常（含 0 `held_motion_rejected`），并更新 `docs/windows-dogfooding-cases.md`（F24、F25、A10、D5）。
167. [user] 实体机继续试用反馈标签拖出仍不稳定、单标签时无法拖拽整个窗口，并明确要求“从第一性原理出发，找到各种场景的共性，用最简单健壮的方式处理这些问题，不要打补丁，从根本上重构解决”。[agent] 基于实体机 `A9457` 实录日志定位四大共性架构缺陷，以零应用/环境专属补丁完成四支柱第一性原理重构：1) **统一同线程窗口拖拽模型（`ThreadDragOwner`）**：以 `ThreadDragOwner::{SourceMove { native_loop }, SourcePending, SiblingActive(HWND), SiblingPending(HWND)}` + `try_move_thread_drag` / `try_release_thread_drag`（`crates/anyremote-windows-control`）与 Host 单一路由 `Runtime::try_thread_drag_input` + 单一真源 `Press::handles_thread_drag` + `publish_live_drag_positions` 统一覆盖普通/最大化单标签整窗移动（`GUI_INMOVESIZE` 与应用自驱 `SetWindowPos + SetCapture`）、单标签跨窗合并（放行 `!visible`）、多标签撕出与跨窗拖入、以及标题栏一步还原拖动；同步修复 `window_stream::bind_frame` 在 `allow_translation=true` 时复用单一根快照并同步平移 `capture_origin`（根除平移期间裁剪框漂移致客户端 `Follow::End`）及客户端 `apply_remote_source_restore`（在 `self.state.enter()` 作用域内按自定义无系统标题栏精确还原，消除 31px 底部黑条且不发 `WM_CANCELMODE`）；2) **非激活悬停弹窗免疫**：`window_stream::source_landing_point` 与 `drag_scene` 仅阻断可激活 owned 表面（`!no_activate`），使人类悬停 500–900ms 触发的标签预览卡/tooltip 出现、消失或横穿向下拖出路径时永不触发 `window family changed` / `an owned surface covers the root`；3) **短命窗口媒体槽位永不致死**：`anyremote-windows-capture` 将 `CreateForWindow` 遇关闭/隐藏/不可捕获窗口返回的 `E_INVALIDARG (0x80070057)` / `ERROR_INVALID_WINDOW_HANDLE` 及 `0x0` 尺寸显式归类为 `ErrorKind::SourceClosed` / `InvalidArgument`（保留原始 HRESULT），`media_worker::scene_invalidated` 将其与 `Error::InvalidTarget(_)` 一并转为非致命 `Event::Invalidated` 场景重试而非终止媒体工作进程；4) **零预写 `StateChanged` 泄漏**：全面隔离 `source_capture`、`workspace_drag::try_input`、`prepare_pointer_move`、`layout_pixel` 并发移动（`prewrite_landing_error`）与 `root_gesture_scope`（使用 live `probe`、`thread_drag_owner_retry` 与同线程回泊瞬时 `GetForegroundWindow()==NULL` 容忍 `SourcePending`），确保写前观测竞态永不调用 `self.fail()` 释放左键。双 VM 完整验收 S1–S6（含单标签普通连续双拖、单标签最大化一步还原拖移、单标签拖入第二窗合并、900ms 悬停预览卡下直接拖出、5 轮快速撕出回插媒体槽压测、4.58s 280 步画圆压测）、A1–A3、B1–B5 与最大化 VS Code 一步标题栏拖拽（`EVENT_SYSTEM_MOVESIZESTART / END`）全部像素级一致通过且 `host.stderr.log` 0 异常，已更新 `docs/windows-dogfooding-cases.md`（F26、D5、D6）。
168. [user] 工作站（200% / 192 DPI 双 4K）实测 `4eb6174` 反馈两项 Edge 拖拽问题依然存在，要求查看刚刚的日志彻底根治。[agent] 结合工作站 192 DPI 实录日志与 `ANYREMOTE-UI2` 切至 144 DPI（150%）后的原生 `GUITHREADINFO` 逐帧抓轨，定位 96 DPI 正常而高 DPI 必现失败的通用第一性原理根因并全链路修复：1) **高 DPI 首移伴随像素取整（`+2px..+8px` 推进 `layout_revision`）**：在 `anyremote-windows-control::input` 与 `windows-host::runtime::{source_resize,source_drag}` 统一以 `is_dpi_rounded_translation`（至少一轴双对边同向平移或归位原起点且宽/高差 `<= 16px`，严格拒绝任意 1px 以上的单边/角缩放）放行 `classify_thread_drag`、`held_on_primary`、`Motion::observe` / `Motion::admits`（不再受 `!allow_resize` 阻断）、`handles_thread_drag`、`observed_source_translation`（不再受 `observe_resize` 阻断）与 `measure_released_motion`；客户端 `apps/debug-client/src/source_drag.rs::translation_destination` 恒定本地宽高仅平移左上角（`SWP_NOSIZE`），并在 `client.rs::flush_viewport` 空闲后对 1:1 DPI 匹配的 2–8px 远端尺寸漂移做单次无环回正；2) **非激活悬停弹窗命中与屏幕空间拖拽零误释放**：`window_stream::{hit_point,mapped_point}` 忽略未覆盖落点的 `WS_EX_NOACTIVATE` owned 弹窗；`input::{try_move_thread_drag,try_release_thread_drag}` 屏幕空间拖拽不再要求源窗静止 `position_revision`/`input_revision`；`window.rs` 暴露 `owns_thread_window` 并将 `GetWindowInfo` 的 `ERROR_INVALID_WINDOW_HANDLE (0x80070578)` 归类为 `Error::StaleTarget`（`media_worker::scene_invalidated` 同步纳入 `Error::Closed`）；`attachment.rs` 简化 `PendingThreadDrag` 为单一有界 800ms 宽限，Host `observe_with_gesture`（放行 `Closed`/`StaleTarget` 查实时根证明）、`refresh_family_with` / `expire_pending_thread_drag` / `deferred::root_gesture_scope`（同线程或空前台瞬态挂起宽限）与 `observe_text`（在途文本操作亦只撤销文本租约而不调 `release_view()`）根除中途 `window changed during observation` 与 `input ownership is being released`。已完成双 VM **144 DPI（150%）** 与 **96 DPI（100%）** 双档位全链路实测与截图目视核验（144 DPI 撕出回插、带 650ms 悬停预览卡独立单标签连续 3 次拖动、单标签跨窗合并与最大化单标签一步拖移还原全部像素级对齐且 0 异常；96 DPI S1–S3/S5/S6 与最大化 VS Code 一步标题栏还原拖动全部通过且 0 异常），并同步更新 `docs/windows-dogfooding-cases.md`（F27、D7）。

--- 810291c ---

169. [user] 反馈工作站无法映射远端窗口（先报 `viewport observation timed out at Resizing(Some(192), 192)`，随后所有映射永久卡在 `远端尚未完成上一次窗口操作，请稍后重试。` / `CleanupPending`），并说明长期在双 4K 200%、Surface（RDP 非常规/可变 DPI）与 Surface + VR Glasses（100% / 96 DPI）间切换显示拓扑，同时顺便清理构建产物。[agent] 全链路以零应用/环境专属补丁根治四类根因并强化多屏/混合 DPI/RDP 拓扑切换：1) **消除 24/7 空闲 CPU/磁盘风暴**：`apps/windows-host/src/service.rs` 新增 `ServiceStatusPublisher` 去重未变化的 `service-status.json` 写入，切断 `DirectoryWatch` 自触发循环（`A9457` 5s 空闲实测 Service/Host CPU 增量 `0 ms`）；2) **根治 `Resizing` 超时与永久 `CleanupPending` 卡死**：`native/placement.rs` 将 `input_revision` 移出 `Before` 预写几何栅栏，消除无关后台焦点/标题事件饿死 `apply_resize_plan`；`runtime/{viewport_placement,viewport,viewport/modes,viewport/parked,cleanup}.rs` 区分每窗显示器回滚与孪生屏共享拓扑（`expect_display_rollback = self.display.is_some()`，孪生屏无独立显示器回滚时遇 DPI 差异直接收敛为 `PreservedExternal`），并为异步还原与显示器回滚加入有界截止期（`2s`/`4s`），避免钳制/拒收还原永久锁死 `LeaseState::Releasing`；3) **动态多屏、非标 RDP DPI 与混合 DPI 跨屏**：`remote_display/{twin.rs,mod.rs}` 将非常规 RDP DPI 吸附到最邻近标准 IDD 缩放档（`twin_scale_percent`/`twin_effective_dpi`）、容忍 Explorer 外部更新任务栏 `rcWork` 及 PnP 切换瞬态错误重试；`runtime/viewport.rs` 等待目标窗显示器与 `window_layout_ready` 落稳后再捕获基准，并新增有界 `Stage::TwinHop` 跨孪生屏迁跃（`rebaseline_after_twin_hop` + `twin_monitor_for_origin`）使混合 DPI 双屏跨屏拖拽始终 1:1 `Adapted`；4) **客户端拓扑韧性与启动器跨屏居中**：`apps/debug-client/src/{viewer,client_window_layout,client}.rs` 强化 `WM_DISPLAYCHANGE`/`WM_DPICHANGED`（取消在途缩放锚点、按 `clamp_rect_to_work` 将离屏/超大窗钳回 `rcWork` 且保留 24px 贴边隐形边框、刷新实时 DPI 并重发视口），容忍 RDP 重连瞬态 0 显示器而不杀死会话；`apps/desktop/src-tauri/src/launcher.rs` 跨屏居中后复读 `WM_DPICHANGED` 尺寸二次居中。已完成单元测试（debug-client 270/270、desktop 89/89、host 新增与既有 582 通过）及双 VM 96↔144↔168 DPI 实时多窗切换、混合 DPI 双屏（144 + 96 DPI）双向 `Stage::TwinHop` 跨屏、批量取消与立即重映射全链路截图验收，并更新 `docs/windows-dogfooding-cases.md`（F28、G1–G3）。

--- 8801760 ---

170. [user] 反馈双击 Edge 窗口上边缘不能最大化、还原。[agent] 结合 `A9457` 实录日志与 `WM_NCHITTEST` 探针定位两项通用 Win32 根因（零应用专属补丁）：1) 对根窗直接返回 `HTCAPTION`/`HTTOP`/`HTBOTTOM` 的自绘标题栏应用（Edge / Notepad / Terminal 等），本地 `window_proc` 因 `top_inset = 0` 将点击送入 `surface -> WindowHitTest`，而 `client_pointer.rs` 原先仅处理单次按下拖拽（快击 `test.released` 直接吞掉、按住则恒发 `WM_NCLBUTTONDOWN`，从未派发 `WM_NCLBUTTONDBLCLK`）；已在 `apps/debug-client/src/{viewer_frame,viewer_state,viewer_pointer,viewer_resize,viewer_mode,viewer,hit_test,client_pointer}.rs` 实现逐窗 `NativeFrameClick` 双击追踪（记录真实 `WM_LBUTTONDOWN` 时刻与屏幕坐标，在窗口未移动/未缩放/未变态且处于系统 `GetDoubleClickTime()` 与 DPI 适配双点容差内时向本机窗口派发 `DefWindowProcW(hwnd, WM_NCLBUTTONDBLCLK, ht, packed)`，并在拖拽、按键、非左键、失焦、模式/DPI 变化及三击时自动清零）；2) `viewer_resize.rs` 原先从 `rcWork` 扣除隐形 DWM 缩放边框计算 `max_client`，且未短接 `dx == 0 && dy == 0`，导致已纵向最大化的窗口在 `HTTOP`/`HTBOTTOM` 首击零位移即回缩 `-7px` 破坏 Windows `IsWindowArranged` 状态而无法二次双击纵向还原；改为仅扣除可见非客户区边距并在零位移时保持原客户区不变。已完成单元测试（`anyremote-debug-client` 273 项全通）及双 VM 7 项实测截图验收（Edge 空顶栏常规与 8ms 超快触控板双击最大化↔还原、Edge 顶边 `HTTOP` 与底边 `HTBOTTOM` 纵向最大化↔精确纵向还原、拖拽后轻点与三击守卫、Notepad 与 File Explorer 跨应用回归），并更新 `docs/windows-dogfooding-cases.md`（F29、E10）。

--- e6f08b8 ---

171. [user] 反馈目前 launcher 的缩略图基本比较糊。[agent] 全链路排查定位三层根因并从协议、采集编码到前端布局彻底重构：1) **分辨率与线协议瓶颈**：此前 `WindowAsset::Thumbnail` 以原始未压缩 RGBA8 + base64 塞入 `128 KiB` 控制消息而被硬限死在 `192 × 108`（在 4K 200% DPI 的 `320 × 220` 预览区被放大 3.33× 线性 / 11× 面积）；现将 `anyremote-session` 的 `WindowAsset::Thumbnail` 升级为 `WindowPng`（上限 `640 × 480`、PNG 载荷 `<= 360 KiB` 并校验 PNG 魔数与 IHDR 宽高一致，`MAX_MESSAGE_BYTES` 同步扩至 `512 KiB`），既给足 2× HiDPI 像素，又使典型应用缩略图线协议体积从 `110 KB` 降至 `15–69 KB`；2) **Host 高质量重采样与自适应编码**：`apps/windows-host/src/window_thumbnail/{mod,worker}.rs` 采集前按 `DWMWA_EXTENDED_FRAME_BOUNDS` 裁去隐形缩放边框，以可分离 2-pass **Lanczos2** 替代整数截断盒式均值重采样（保留锐利文字与纯色一致），不透明窗体自动编码 RGB24 无损 PNG（自适应滤波），极端高熵图按有界档位自动降档保证绝不超预算；3) **桌面端零重编码直通与前端精确像素网格**：`apps/desktop/src-tauri/src/remote/assets.rs` 直接透传 PNG Data URL，`launcher_artwork.rs` / `preview_bitmap.rs` 支持 `640 × 480` PNG 解码与面积加权 DWM 任务栏预览缩放；前端 `.window-thumbnail-image` 采用 `box-sizing: content-box` 与 `PREVIEW_MAX_WIDTH = 320 / PREVIEW_MAX_HEIGHT = 240`（`launcher.css` 预留 `322px` 槽宽），在 200% DPI 下精确 1:1 映射无 2px 边框次像素模糊。已完成全部单元测试及双 VM 100% / 150% / 175% DPI 实机截图与原始 PNG 目视验收（VS Code `640×426` `51 KB`、File Explorer `640×361` `69 KB`、Notepad `640×344` `15 KB`，正文清晰可读且日志零错误），并更新 `docs/windows-dogfooding-cases.md`（F30、E11）。

--- 74578d2 ---

172. [user] 反馈将映射窗口拖动到显示器一侧触发 Windows 分屏后，窗口下方与任务栏之间留有一条细缝。[agent] 实体机与 `A9457` 实况几何对照定位到 Windows 11 高 DPI 专属通用根因（零应用特例）：192 DPI（200%）下本地分屏窗未禁圆角（`corner=0`），`nc=[13,0,13,13]`、`inv=[11,0,11,11]`，请求满高客户区 `2062px`（外高 `2075px`）；而远端被捕获窗口由 `CornerSquareGuard` 设置了 `DWMWCP_DONOTROUND`（`corner=1`），导致 Windows 11 DWM 将 `DWMWA_EXTENDED_FRAME_BOUNDS` 报告的隐形边距收缩为 `inv=[7,0,7,7]`（Win32 实际非客户区边框仍为 `13px`），进而令 `apps/windows-host/src/native/placement.rs::fit_for_invisible_frame` 将远端外高 `2075` 误钳短至 `2064 + 7 = 2071`（`-4px`；175% 下 `-3px`、150% 下 `-2px`），回传缩小的 `WindowViewport` 后由客户端 `accept_native_size` 缩减本地高度产生底边细缝。基于“AnyRemote 仅采集与交互 `client` 区域，且需保证 `client` 与系统顶标题栏严格位于 `rcWork` 内”的第一性原理，在 `placement.rs` 按窗口显式 DPI 查询系统缩放边框厚度上限（`SM_CX/CYSIZEFRAME + SM_CXPADDEDBORDER + SM_CX/CYBORDER`），令 `expand_fit_for_frame` 对左/右/下三边按 `inv.max(nc.min(frame_limit)).min(nc)` 放宽拟合（顶边仍严守 `inv_top.min(nc_top)`），并在 `runtime/viewport/layout.rs` 的 `Placement::Arrange` 同步放宽工作区包络。已完成单元测试（`placement` 80/80、`viewport` 99/99）与双 VM 150% / 175% / 100% 三档 DPI 跨 VS Code / File Explorer / Notepad / 标准系统标题栏（`conhost`）24/24 左右分屏全通验收（全部 `gapTop=0`、`gapBottom=0`、`gapSide=0`、`child==cli`、远端 `cliBelowWork <= -1`、175% VS Code 底部状态栏点击直达打开 Problems 面板，且 2× 放大截图目视零像素贴齐任务栏），并更新 `docs/windows-dogfooding-cases.md`（F31、E12）。

--- 9a65246 ---

173. [user] 使用 Surface Pro 11 跨 Tailscale 实测连接本机 `DirectDesktop`（共享控制台）后反馈：1) 宿主机未做显示器适配致最大化异常，认可保留本机可操作，并明确方向：新建 1..N 块与物理屏共存的孪生虚拟显示器，映射窗口自动移入、取消映射移回（含孪生屏新建窗口移回物理屏的位置规划）；2) 输入法未生效，要求按理想方案修复；3) 拖拽后突发弹出一堆宿主窗口映射。[agent] 全链路以纯通用 Win32 机制落地三大能力并完成双 VM 两阶段实测：1) **共享桌面安全防误弹与日志**：协议在 `Welcome` 向后兼容新增 `exclusive_session`，客户端 `related_windows.rs` 在共享控制台下禁用独占式前台/全局窗口自动附着、仅对孪生屏内新建窗口按 `workspace_origin` 平移坐标自动映射；`apps/desktop/src-tauri/src/local_server.rs` 补传 `--log-directory` 并自动探测已注册 TSF TIP 传入 `--text-service`；2) **共存孪生虚拟显示驱动与窗口迁入/返还规划**：新增纯 UMDF 2.25 / IddCx 1.4 驱动 `drivers/windows-console-display/`（空闲 `Count=0`、合成 EDID 1.4 私有描述符支持 `1..=8` 块任意异构屏、`GetMonitors` 返回精确 `(OsAdapterLuid, OsTargetId)`、`HoldSession` 手动取消队列实现 Host 崩退 `46ms` 自动清屏、严格校验活跃控制台会话），并在 `ANYREMOTE-UI2` 实测证实纯 UMDF 驱动在生产 `testsigning=OFF`（`CI opts=0x5`）下信任自签 `.cer` 即可零重启正常启动（`Status=OK, CM_PROB_NONE`）；Host `console_twin.rs` 与 `runtime/viewport.rs` 按 CCD 齐边规则挂出共存孪生屏、迁入普通及预最大化映射窗、协议下发 `workspace_origin` 供客户端换算，取消映射/断连时精准归还既有窗口并对孪生新建窗执行 `plan_physical_return`（DPI 缩放 + `rcWork` 钳制 + 级联）与卸载前安全疏散，映射归零自动卸载回 `Count=0`；3) **理想双级输入法**：`crates/anyremote-windows-text` 新增免提权提交回退（`Session::open_unicode_fallback` + UIA `IUIAutomationTextPattern` 光标追踪 + Win32 `ES_PASSWORD`/UIA `IsPassword` 密码防护 + `OpenDesktopW(MAXIMUM_ALLOWED)` 修复工作线程 `SendInput` `0x80070005`），并移除 `apps/windows-text-service` 旧实验室机名门控。双 VM（`ANYREMOTE-ID4` ↔ `ANYREMOTE-UI2` 混合双屏 168+96 DPI）完成 Phase 1（无 TIP 免提权中文提交、密码框拦截、物理屏点击/启动 `calc.exe` 零误弹、孪生新建窗疏散、预最大化 Paint 迁入还原与空闲自动卸载）与 Phase 2（注册启用 TSF TIP 完整行内预编辑 `Begin->Update->Commit` 及卸载回滚）全链路截图目视验收，同步更新 `docs/windows-dogfooding-cases.md`（F32、G4）。

--- d30be26 ---

174. [user] Surface Pro 11 实机试用 `DirectDesktop`（微信、New Outlook）反馈四项问题：1) 拖拽微信窗口无法触发 Windows 触边分组与最大化；2) 宿主机出现大量未使用的繁体、日文、韩文输入法且归还控制权后仍残留；3) 输入法仍无法正常使用；4) 客户端按 `Win+Space` 切换输入法时同步切到了宿主机的输入法。[agent] 全部采用纯通用 Win32 / 协议机制根治：1) **自绘标题栏拖拽交接 OS 分屏/最大化**：`apps/windows-host/src/runtime/source_drag.rs` 识别无同线程兄弟顶层窗的整窗平移（`has_same_thread_sibling_window == false`，涵盖 Qt/WeChat/Electron/Skia 等返回 `HTCLIENT` 的自绘标题栏，支持 `GUI_INMOVESIZE` 与 `SetCapture+SetWindowPos` 两种模式及子窗捕获），自动下发 `caption_drag: true` 交接客户端原生 `WM_NCLBUTTONDOWN(HTCAPTION)`；存在同线程兄弟窗时仍保留跨窗合并标签能力，且客户端 `apps/debug-client/src/{source_drag,client_pointer}.rs` 在拖至显示器左右边、空顶边或按住 `Shift` 时亦自动交接；2) **零污染 TSF TIP 注册与按需启停**：`apps/windows-text-service/src/registration.rs` 移除硬编码 `0x0404/0x0411/0x0412`、修复 `Description`/`IconFile` 缺 NUL 终止符导致的注册表乱码、改用 `ITfInputProcessorProfileMgr::RegisterProfile(..., bEnabledByDefault = false, TF_RP_HIDDENINSETTINGUI)` 仅注册本机既有语言并默认禁用，DLL 部署至 `C:\ProgramData\AnyRemote\text-service\` 并授予 `Users` + `ALL APPLICATION PACKAGES (RX)` 权限；`crates/anyremote-windows-text/src/session.rs` 新增 `TransientProfileGuard` 仅在活跃文本租约期间按目标线程当前语言临时启用并在释放后立即禁用，彻底清除空闲/归还后 `Win+Space` 残留；3) **跨进程 WebView2 与自定义画布（微信等）通用输入法**：`bridge.rs` 与 `uia.rs` 放行同根跨进程子窗（如 New Outlook `olk.exe` → `msedgewebview2.exe`），`session.rs` 在 Tier-1 附着不可用时自动降级 `run_unicode_with_uia` 永不阻断客户端输入法，对无 TSF1 且非密码/只读/显式非文本控件的自定义画布（如微信 `Qt51514QWindowIcon`/`MMUIRenderSubWindow`）开放 `can_insert = true` + `SendInput(KEYEVENTF_UNICODE)`（同时保留 TIP 抑制宿主机本地中文输入法干扰英文按键），客户端 `native_ime.rs`/`viewer.rs` 在无远端光标矩形时按最近点击点定位候选框；4) **独立映射窗口 `Win` 键本地隔离**：`apps/debug-client/src/viewer.rs` 新增 `is_local_shell_key` 在独立映射窗口模式下将 `VK_LWIN`/`VK_RWIN` 及所有 `Win+*` 组合键（`Win+Space`/`Win+方向键`/`Win+Tab`/`Win+V` 等）全部交由本地 `DefWindowProcW` 处理，不再向宿主机泄漏（全屏远端桌面模式保留原透传）。已完成全部单元测试（`anyremote-windows-text` 27/27、`anyremote-windows-text-service` 4/4、`anyremote-windows-host` `source_drag` 67 + `hit_test` + `text` 26、`anyremote-debug-client` 273+5 全通），工作站已清理旧 5 语言注册并重装干净隐藏 TIP，新版客户端已通过 Tailscale 发送至 `wsh-surface`。

175. [user] 核对预研阶段的输入法处理能力后，要求结合已掌握的各类场景边界，从第一性原理重新思考并重构输入法全链路实现。[agent] 对照 `research/` 与真机实证（发现跨语言 `GetKeyboardLayout(tid)` 与 TSF `GetCurrentLanguage()` 失配、升级后进程缓存旧 DLL 引发 split-DLL、以及正式版重构时遗漏预研的 MSAA `OBJID_CARET` 与 `TextPattern2::GetCaretRange`），从第一性原理完成全链路 4 层重构：1) **零失配单语言激活与干净注册**：`apps/windows-text-service/src/registration.rs` 与 `bridge.rs` 剥离 `\\?\` 路径前缀并补齐 `GUID_TFCAT_TIPCAP_COMLESS` / `GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT`；`session.rs::TransientProfileGuard` 与 `agent.rs::activate_owned_proxy` 统一单语言启用并通过实测验证的 `TF_IPPMF_DONTCARECURRENTINPUTLANGUAGE` 跨语言激活（退出完整还原原输入法，零多语言错配），且在检测到目标进程缓存旧版 COM DLL（split-DLL）时立即回滚并带明确诊断平滑回退；2) **进程内全栈精确光标**：`agent.rs` 移除以整窗矩形冒充光标的回退，新增 `native_caret_rect`（`WM_IME_REQUEST(IMR_QUERYCHARPOSITION)` → `ImmGetCandidateWindow`/`ImmGetCompositionWindow` → `GetGUIThreadInfo::rcCaret`）覆盖 Qt5/微信、RichEdit 与传统 IMM32 控件，并在 `owner_subclass` 同步监听 `WM_SETFOCUS`/`WM_KILLFOCUS`；3) **统一进程外无障碍引擎与单状态机文本会话**：`uia.rs` 切换为带 100 ms 有界超时的 `CUIAutomation8`/`IUIAutomation2`，补回预研的 MSAA `OBJID_CARET`（`AccessibleObjectFromWindow`）与 `IUIAutomationTextPattern2::GetCaretRange` → `TextPattern::GetSelection` → 单行 `Edit/ComboBox` 左缘锚点，且永不覆盖有效进程内光标；`session.rs` 将两套分裂事件循环合并为单一 `Backend::{Tip, Unicode}` 状态机与动态多 PID `FocusHooks`（同时监听顶层 PID 与跨进程嵌入式子窗 PID 的 `EVENT_OBJECT_FOCUS` 及 `OBJID_CARET` 移动，如 New Outlook `olk.exe` → `msedgewebview2.exe`）；4) **客户端候选定位、高 DPI 回退字体与错误恢复**：`apps/debug-client/src/native_ime.rs` 统一 `effective_placement`（修复 `IMN_OPENCANDIDATE` 将点击回退清零的缺陷并同步用于 `IMR_QUERYCHARPOSITION`）与 DPI 感知的 `ImmSetCompositionFontW`；`ime.rs` 区分可恢复前置拒收（`StaleContext`/`FocusLost`/`ReadOnly` 等，仅取消过期本地组词并接纳新上下文而不再永久锁死租约）与不确定/清理失败，并将窗口模式光标包络放宽至外框 `g.window` 以覆盖 DWM 扩展标题栏搜索框。全部单元测试（`anyremote-text` 8/8、`anyremote-windows-text` 28/28、`anyremote-windows-text-service` 5/5、`anyremote-windows-host text` 26/26、`anyremote-debug-client` 275+5）与 `clippy -D warnings` 全通过。

176. [user] Surface Pro 11 实测 `3ee209d` 反馈三项问题：1) 微信与 Windows Terminal 无法正常鼠标操作；2) Notepad 输入法位置与大小异常；3) 点击任务栏窗口图标不能最小化。[agent] 结合工作站现场实录日志与进程 DPI 取证定位三组通用第一性原理根因（零应用特例）：1) **点击期间 TSF 租约抖动打断鼠标输入**：`client_pointer.rs` 原先在每次左键进入 `PointerRoute::Hit` 时返回 `allows_text_input() == false`，导致每次点击都同步发出 `TextCommand::Close`（卸载 `CleanupWindow` + `ActivateProfile` + 全局 `EnableLanguageProfile(false)`），2 ms 后 `WindowHitTest` 返回 `Client` 又立刻发 `TextCommand::Open`（全局 `EnableLanguageProfile(true)` + 挂钩 + `ActivateProfile`），在 `Button(down)`/`BeginClick` 抵达瞬间触发 `StateChanged` 与 `remote text cleanup remains pending` 拒收；已改为三态 `PointerTextPolicy::{Ready, KeepOpen, Close}`（内容点击与按住期间经 `Ime::active_target()` 保持既有租约不断开、且延迟全新 `Open` 至松手，仅原生边框/整窗拖移关闭），将 `TransientProfileLease` 提升至 Host `TextHost` 会话级（仅首次打开启用单语言、断连或撤权后释放，零逐窗/逐点击注册表与 TSF 广播抖动），并将 `viewer.rs` 左键点击 `last_click`/IMM 调用移至 `SetFocus`/`SetCapture` 之后且仅组词中重定位，同时补充被拒指针与命中测试诊断日志；2) **高 DPI 输入法位置与字号错位**：`anyremote-windows-host.exe` 为 `PROCESS_DPI_UNAWARE` 而 `"anyremote-text"` 工作线程未设 PMv2，导致 200% DPI 下 `GetGUIThreadInfo`/`ClientToScreen`/MSAA `accLocation`/UIA 全部返回 96-DPI 虚拟化减半坐标与减半字高；已在 `run_worker` 进入 `PhysicalDpiScope`（PMv2），并在 `Event::Ready` 前即刻执行初始 `Operation::Snapshot` 使 TSF1 编辑器首帧直接进入 `native_composition = true`；客户端 `native_ime.rs` 修复 `sync()` 先于 `ImmAssociateContext` 填充 `state.editor` 并在 `native_composition` 切换时重发 `WM_IME_SETCONTEXT` 抑制重复本地组词框、`WM_IME_STARTCOMPOSITION` 补齐光标与字体同步、`IMR_QUERYCHARPOSITION` 放行组词中 `dwCharPos <= cursor`（不再因 `dwCharPos == 0` 或远端 `feed` RTT 滞后返回 0）、以及 `ImmSetCompositionFontW` 改用正值 `lfHeight` 精确匹配单元格高度（消除负值 em-height 放大 ~33%）；3) **任务栏图标点击无法最小化**：跨进程 `ShowWindow(SW_SHOWMINNOACTIVE)` 在 Windows 上异步投递，原 `worker.rs` 5 µs 后读回旧 `Normal` 或 `StateChanged`、`window_mode.rs` 缺少 `StateChanged` 重试、`modes.rs` 因尾部 WinEvent 推进 revision 误判外部变更，叠加客户端 `client_window_mode.rs` 在停靠窗失焦或 `Minimize` 失败/返回 `Normal` 时强行 `reflect_mode(Normal)` 将本地窗立即弹回；现于 `worker.rs` 对跨进程模式切换做 250 ms 有界落稳读回、`modes.rs` 允许尾部同态 revision 并在 `submit_mode_action` 前刷新 `before_update`、`window_mode.rs` 对 `StateChanged` 增设 10 ms 重试唤醒，客户端不再对停靠窗或用户触发的本地最小化强行弹回（瞬态错误有界重试 3 次），且 `client.rs` 在短暂视图切换期不再丢弃 `Event::WindowMode`。已完成全部新增与既有单元测试及 `clippy -D warnings` 检查。

--- bcc520b ---

177. [user] Surface Pro 11 实测 `bcc520b` 反馈：1) 重启微信后输入法坐标仍不对，切回主机再回 Surface 后微信输入法直接彻底失效，要求从根本上彻底修复输入法、不再反复打补丁；2) 托盘图标映射未持久化；3) 右键映射的托盘图标反而在主机上打开了桌面右键菜单。[agent] 结合工作站现场日志、进程模块与 DPI 实测，以纯通用 Win32 / 协议机制根治全部三类缺陷：1) **输入法全链路彻底重构（Host + TIP + Client）**：`apps/windows-host/src/main.rs` 进程启动即设 PMv2 消除任意后台线程退化为 `PROCESS_DPI_UNAWARE`；`runtime/text_integration.rs` 在 `TextCommand::Open`/`Apply` 遭遇前台切换瞬态 `window_revision_advanced()` 时刷新观察而非直拒 `Busy`，`runtime.rs` 在左键松手与按键抬起时触发合并 `text.refresh()` 使 IMM32/Qt5/UIA 自绘编辑器即时刷新光标；客户端 `ime.rs`/`client.rs` 彻底解除瞬态 `Open` 拒收（`Busy`/`FocusLost`/`StaleContext`/`Cancelled`）及干净自发 `TextState(Complete)` 引发的永久 `blocked = true` 死锁，改用有界指数退避重试（`40..1500ms` 接主循环唤醒截止期）并修复 `TextResult` 在同 `epoch` 下清空 `self.geometry`/`caret` 导致连续打字退回旧 `last_click`；`native_ime.rs` 修复 `IMR_QUERYCHARPOSITION` 在 `TranslateMessage` 阶段（`WM_IME_COMPOSITION` 更新 `s.cursor` 前）拒答 `dwCharPos > s.cursor` 导致 Win11 微软拼音退回屏幕角落的问题，并在全部编辑模式同步 `ImmSetCompositionFontW` 与 `IMN_CHANGECANDIDATE`；`crates/anyremote-windows-text` 修复 `TransientProfileGuard` 仅启用宿主机用户自身已有键盘布局（`GetKeyboardLayoutList` ∩ 已注册语言，零额外语言污染且退出全还原）与 `activate_owned_proxy` 同语直启/切换语言消除 `0x80004005`、`owner_matches` 放行跨线程同根焦点消除多 UI 线程误报 `FocusLost (0x8004A208)`、`agent.rs` 增加非 PMv2 应用 `LogicalToPhysicalPointForPerMonitorDPI` 物理像素换算、`GetTextExt` 整窗校验、`ImmGetCompositionWindow + ImmGetCandidateWindow + ImmGetCompositionFontW` 联合精确行高（拒绝单窗根 `(0,0)` 未初始化坐标）、`owner_subclass` 监听 `WM_IME_NOTIFY` 事件驱动唤醒，并在旧进程缓存分体 DLL (`0x8004A205`) 时干净回滚 profile 并保留进程内观察者模式继续读取精确 IMM32 光标与提交后刷新；2) **托盘右键点击误点桌面根治**：`apps/windows-host/src/tray.rs` 原观察线程运行在 `PROCESS_DPI_UNAWARE`（200% 4K 双屏读得半尺寸 `3840×1305` 却归一化物理坐标 `(2972,2112)` 致 `SendInput` 右键直落副屏空白桌面）且未排除溢出折叠按钮 `{7820AE78-...}`；现全线程进入 PMv2、等待脱离溢出按钮并优先对齐 UIA `NotifyItemIcon` 边界，并在 `SendInput` 前强校验落点严格位于 `Shell_TrayWnd` 内；3) **托盘图标映射持久化**：`apps/desktop/src-tauri/src/{profiles.rs,profile_commands.rs,remote.rs,host.rs,host/remotes.rs,tray_bridge.rs}` 在 `Profile` 增加 `mapped_tray_icons` 持久化（编辑配置保留）、在 `Observation` 分离持久化 `desired_tray_icons` 与在线活跃集 `enabled_tray_icons`（离线/受限仍即时清理本机镜像满足记录 98，重连或远端应用重启重现时自动恢复 `SetTrayIconWatch` 与本机镜像）。全部修改 crate 单元测试与 Clippy 零新增警告全通过。
178. [user] 反馈本机连过 RDP 后，AnyRemote 客户端虽能连上但始终处于受限状态（`restricted`）。[agent] 现场取证确认 `DirectDesktop`（非独占模式 `control.is_none()`）存在三层叠加根因：1) `apps/windows-host/src/windows_session.rs` 的 `Authority` 在 Console↔RDP 切换或锁屏时按单进程粘性授权撤销并完成终端清理后，不会在会话恢复 `Active && Unlocked` 时退出以开启新权限与图形/捕获纪元，且 `console_disconnect`/`remote_connect` 合并切换时可能漏撤、共享桌面 `RDP→Console` 误报 `Reason::LocalTakeover`；2) `apps/desktop/src-tauri/src/local_server.rs` 的 `StateWatcher` 仅监听状态目录未监听直连子进程句柄退出，无法事件驱动拉起新 `anyremote-windows-host.exe`；3) `apps/desktop/src-tauri/src/remote/commands.rs` 的 `session_status()` 将 `WindowsSessionState::Returning` 置于 `Locked`/`Disconnected`/`Unavailable` 之前，导致所有锁屏或 RDP 切换都被误判为“正在将控制权交还给远端电脑”并触发 `host/remotes.rs` 永久抑制自动重连。修复保持协调器独占模式全部粘性授权与本地接管不变量不变：为无协调器 `DirectDesktop` 新增 `Authority::should_restart_direct_session()`（仅在非 `ExplicitReturn`/`Logoff`、终端清理完成且 WTS 确认 `Active && Unlocked` 后令 `runtime.rs` 干净退出 0，锁屏/断连期间保持在线回报准确状态零循环），`local_server.rs` 以 `DuplicateHandle` + `WaitForMultipleObjects` 实现零轮询事件驱动子进程托管与有界退避重建，`service.rs::find_owner_user_session` 优先选择 `Active && Unlocked` 会话（支持 RDP），`remote/commands.rs` 修正 `Returning` 状态文案优先级使瞬态断连/锁屏保留客户端自动重连；全部新增单测与 Clippy 通过。
179. [user] 确认重连后恢复正常，同时反馈微信实测两项输入法问题：1) 预编辑框 `s` 落在绿色光标下方一行且与候选条间距偏大；2) 微信里输入法一度无法退格，切出切回后又恢复。[agent] 结合像素实测（绿光标 `y=23..41`、白框 `y=42..63`、候选条 `y=84..116`）与客户端 IMM32 消息流定位根因并修复：1) `apps/debug-client/src/native_ime.rs` 的 `set_position()` 原将 `COMPOSITIONFORM.dwStyle` 设为 `CFS_POINT`（允许 IME 依据 `candidate.rcArea` 自动下移默认组合框），现改为 `CFS_FORCE_POSITION` 将回退组合框严格钉在 `(left, top)`；2) 修复非组合态下 Windows 11 微软拼音/CUAS 将退格等编辑控制键包装为 `VK_PROCESSKEY (0xe5)` 检查退格重选却未消费时，原逻辑既吞掉 `WM_KEYDOWN(0xe5)` 又丢弃控制字符 `WM_CHAR(0x08)` 导致退格彻底失效的问题，改为 `TranslateMessage` 前读取 `ImmGetVirtualKey`、若本轮无任何同步/入队 IME 活动且为控制编辑键则清空伴随控制 `WM_CHAR` 并以 `KeyOwner::RemotePassthrough(real_vk)` 将真实键码连同连按/抬起透传给远端；同时在 `WM_IME_COMPOSITION` 收到空预编辑或纯提交后标记 `preedit_empty` 并为 `flags == 0` 转发 `DefWindowProcW`，杜绝 `WM_IME_ENDCOMPOSITION` 延迟前滞留的 `composing=true` 误吞退格；3) `crates/anyremote-windows-text/src/session.rs` 将 Qt 5 等框架创建的 `<6px` 不可见 2×2 Win32 光标按 DPI 扩展至标准行高，`apps/windows-host/src/text.rs` 记录精确 `caret` 与窗口矩形用于现场核验。全部单测与修改文件 Clippy 通过。
180. [user] 同意在工作站启用 `ExclusiveVirtual` 虚拟屏独占模式（使关闭 RDP 后客户端无需依赖 RDP 在线），确认输入法已修复，并反馈三项实测问题：1) Surface 上关闭已映射窗口（如微信最小化到托盘）后主机窗口已关闭，但 Surface 端窗口停在最后一帧卡住；2) 远端托盘图标右键菜单（微信）没有映射；3) 切回 Surface 显示器后启动器高宽变得很窄、内容显示不全。[agent] 全部采用纯通用 Win32 / 协议机制根治并同步收尾 IME 候选条间距与独占驱动检测：1) **关闭隐藏到托盘窗口卡最后一帧**：现场日志证实经启动器启动/接管纳入 `self.applications` 授权的应用窗口调用 `ShowWindow(SW_HIDE)` 时，`apps/windows-host/src/family.rs` 因 `old.contains(&id)` 跳过不可见检查而从未从目录移除或退役视图；现对任何由可见转为 `!visible && !minimized` 的非初始隐藏种子窗口立即退役并发出 `WindowClosed` + `RetirementReason::SourceClosed`（`runtime.rs` 同步将隐藏退役归类为 `SourceClosed`），最小化窗与既有初始隐藏测试夹具保持不变；2) **远端托盘图标右键菜单通用映射**：协议在 `WindowInfo` 向后兼容新增 `transient_popup`；Host `tray.rs` 在右键点击前记录所属进程 PID 与既有可见顶层窗快照，`runtime.rs`/`family.rs` 事件驱动捕获新弹出的同用户会话顶层菜单/弹窗（涵盖 Qt5 `QMenu`、传统 `#32768`、Electron/WinUI 等）并以 `transient_popup` 独立根接纳（`viewport.rs` 直接 `Preserved` 应答绝不挪移/缩放远端菜单），`anyremote-windows-control::input` 与 `runtime.rs` 支持同线程隐藏菜单宿主的前台/捕获授权，分离时以 `WM_CANCELMODE` + `VK_ESCAPE` 干净关闭远端菜单；客户端 `tray_bridge.rs`/`host.rs`/`remote.rs`/`viewer.rs`/`client.rs`/`client_window_layout.rs`/`related_windows.rs` 记录本机托盘点击坐标，以无边框 `WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` 紧贴任务栏点击点上方呈现（排除启动器列表与工作区布局），点击项后自动回收并沿用关联窗跟踪自动映射菜单打开的新应用窗，失焦即分离收起；3) **启动器跨 DPI 切屏变窄裁切与候选间距**：`apps/desktop/src-tauri/src/launcher.rs` 在 `center_on_active_monitor`（并在 `show_server` 补调）及 `WM_DPICHANGED` 子类中基于目标显示器 `GetDpiForMonitor` 强制按 `800×508` 逻辑尺寸重算物理宽高并钳制工作区；`native_ime.rs` 将 `CFS_EXCLUDE` 的 `candidate.ptCurrentPos.y` 修正为 `top`；`local_server.rs::query_idd_installed` 改为精确匹配 `"anyremote remote display"` 避免把 `AnyRemote Console Display` 误判为独占 RDS 驱动已就绪；`service.rs::setup_service` 对 `C:\ProgramData\AnyRemote\` 下已注册的 TSF TIP DLL 同步施加受保护只读 DACL（保留 `Users`/`ALL APPLICATION PACKAGES` 执行权限）以满足 `ExclusiveVirtual` 完整性校验。全部单测与修改文件零 Clippy 警告通过。

--- 11f2e2d ---

181. [user] 询问配置虚拟屏独占会话的 Windows 密码时能否先就地验证，随后实测通过验证但发现两项问题：1) 验证通过提示在滚动面板最顶部很难看到；2) 已安装系统服务状态下点击「更新服务与登录凭据」返回「系统服务配置返回错误代码 1」。[agent] 全链路修复全部四处问题：1) 在 [local_server.rs](../../apps/desktop/src-tauri/src/local_server.rs) 新增免 UAC 凭据校验（`WTSQuerySessionInformationW(WTSSessionInfo)` 核对当前会话 `Domain\User` 并将 `.` 规范化为实际主机/域名 + `LogonUserW(LOGON32_LOGON_NETWORK)` + 令牌 SID 核验与易失性清零）；2) 在 [service.rs](../../apps/windows-host/src/service.rs) 修复 `setup_service` 原先在停止运行中的 `AnyRemoteServer` 服务前覆写 `protected\bin\anyremote-windows-host.exe` 导致 `os error 32` 退出码 1 的缺陷——先等待既有服务完全停止再更新二进制与凭据，并新增 `--error-file` 透传具体失败原因；3) `start_exclusive_run` 禁用颜色输出、清理 ANSI 转义码、直接读取 `run-*.control\stderr.log` / `journal.json` 透出真实协调器错误并清理历史 `runs/`，同时停止失败后每 30 秒反复重启 `TermService` 的循环（改在配置变化或用户点击「重试启动」后重试）；4) [server-panel.tsx](../../apps/desktop/src/ui/server-panel.tsx) 将「验证凭据」与「配置/更新系统服务」的成功与错误提示改放在按钮上方紧邻位置，并在独占报错态提供「重试启动」按钮。Rust 与前端单测、Clippy 及 lint/format 全部通过。

--- 5eb6c3f ---

182. [user] 更新服务后在工作站启用虚拟屏独占会话仍失败，客户端卡「正在连接」，服务端报错 `Error: provider startup rejected: ProviderDone`。[agent] 经提权提取 `run-1798102307324\logs\provider-events-99768.jsonl`、`journal.json` 与 Windows LSM/RCM/DPAPI 事件日志确认精确根因：Microsoft Account（`CloudAP`）`LogonUserW` 与 `EnhancedReconnect.UserSid` 均已通过，但由于工作站 `Session 1` 此前已通过普通 Windows 远程桌面（RDP）连接过，Windows `lsm.dll` 会在整个登录生命周期内将该会话标记为 RDP 协议 GUID 直至注销/重启（对应预研记录 `research/docs/rdp-session-handoff-investigation.md`），导致 Enhanced Fast Reconnect 将 `Session 1` 过滤出候选集、跳过 `Arbitrate` 并尝试新建 `Session 8`，被 provider 严格的 `target_session_id` 校验拒收并关闭连接。已在 [connection.rs](../../apps/windows-session-provider/src/connection.rs) 补充 `Controller.CredentialsFailed` 与 `*.Rejected` 会话拒收事件日志（不削弱任何授权检查），在 [service.rs](../../apps/windows-host/src/service.rs) 新增 `diagnose_provider_events` 解析 `provider-events-*.jsonl` 将此类失败直接翻译为可操作的 RDP 协议锁定提示（引导注销重新本机登录/重启或临时改用「当前桌面直连」），并在 `start_exclusive_run` 失败后立即调用 `retire_provider_registrations` 清理 `WinStations\AnyRemoteSession` 与 CLSID 注册防残留；新增单元测试与 `docs/windows-dogfooding-cases.md`（用例 29）全部通过。

--- d2ebb97 ---

183. [user] 提问能否复用 RDP 协议 GUID 或建立后台回环 RDP 连接以彻底根治 RDP 污染会话无法进入独占模式的问题，并批准先做 PoC 验证再转入正式实现。[agent] 完成 `ANYREMOTE-UI2`（本地 NTLM）与 `WSH-STATION`（Microsoft Account `CloudAP` + 既有 RDP 污染的 `Session 1` + 双 4K + RTX 5090 NVENC）双环境实证后，正式以**原生 Windows Session 0 无头回环 RDP 架构**全面替代 `ExclusiveVirtual` 路径（彻底移除自定义 WRDS Session Provider DLL、自定义 IDD 驱动、PowerShell 7 编排及 `TermService` 重启依赖）：1) 新增 [loopback_rdp](../../apps/windows-host/src/loopback_rdp/mod.rs)（`Secur32.dll` `CREDSSP` SSPI 携带 `ISC_REQ_DELEGATE` 自动解锁 + `WSAEventSelect`/`WaitForMultipleObjects` 纯事件驱动零轮询 + `MS-RDPEGFX` 帧确认背压静默将回环图形开销压至 `0 B/s` + `MS-RDPEDISP` 实时动态多屏混合 DPI + `DWMFRAMEINTERVAL=17` 避免 66 Hz 与 60/30 fps 拍频减半 + `SetErrorInfo(0x05)` 即时检测物理本机接管 + `WebAuthN_Channel` DVC 双向命名管道中继）；2) 新增 [rdp_twin.rs](../../apps/windows-host/src/remote_display/rdp_twin.rs) 与 [service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs)（内核校验调用方 PID 与进程创建时间的重叠命名管道 `\\.\pipe\AnyRemote.Display.<run_id>`、7 个按 Owner SID 隔离的内核事件、`epoch_ended` 类型化断开归类使本机接管清理从 11s 降至 ~1s、启动失败自动回滚控制台），并在 [service.rs](../../apps/windows-host/src/service.rs) 移除 ~850 行旧协调器代码、在 [uac_bridge.rs](../../apps/windows-host/src/uac_bridge.rs) 统一 `SupervisedHost` 身份校验；3) 修复 VM 端到端验收抓出的两项通用缺陷：[encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) / [media_worker.rs](../../apps/windows-host/src/media_worker.rs) 保持硬件优先并在无硬件 H.264/D3D11 环境下显式回退软件编码与 WARP，[placement.rs](../../apps/windows-host/src/native/placement.rs) 将 `WM_DISPLAYCHANGE` 后 Explorer 异步重排任务栏触发的 `WorkArea::validate()` 转为 `Error::StateChanged` 重试（仍严格保持写前 `ResizeNotApplied` 拦截）；4) 精简桌面端 [local_server.rs](../../apps/desktop/src-tauri/src/local_server.rs) 与 [server-panel.tsx](../../apps/desktop/src/ui/server-panel.tsx) 就绪检测（仅核验系统常驻服务、Windows 登录凭据、系统远程桌面回环服务）。`ANYREMOTE-UI2` 全流程 5 项实机验收全部通过（冷启 1.9–4.3s、5s 空闲 CPU `0.0 ms`、`MS-RDPEDISP` `2560×1440@168dpi + 1280×720@96dpi` 双屏 + Notepad H.264 视频流 + 动态切单屏 `1920×1080@144dpi`、本机接管 1.05s 收敛、RDP 污染会话 2.54s 重新待命、客户端 `ReturnLocal` 0.83s 归还控制台），详见 `docs/windows-dogfooding-cases.md`（用例 30）。

--- af6d214 ---

184. [user] 实机反馈：1) 桌面端发行版再次因未嵌前端打不开，要求根治避免反复出现；2) 尚未有远端连接时切到「虚拟屏独占会话」立刻把本机踢到锁屏体验不合理，明确要求按需接管，且所有远端断开后退出回环 RDP 并保持锁屏由用户自己解锁。[agent] 1) 在 [build.rs](../../apps/desktop/src-tauri/build.rs) 增加编译期硬拦截（`PROFILE == "release" && tauri_build::is_dev()` 直接 panic 阻断），从根上杜绝漏带 `tauri/custom-protocol` 编出指向 `127.0.0.1:1420` 的坏包（提交 `af6d214`）；2) 将 `ExclusiveVirtual` 升级为 **Session 0 按需待命门控（`StandbyGate`）**：在 [service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs) 与 [service.rs](../../apps/windows-host/src/service.rs) 新增 `ServicePhase::ExclusiveStandby`，无人连接时仅在 Session 0 监听 QUIC 端口（支持在线配对与 `ServerTrust` mTLS 鉴权，零锁屏零打扰、3s 空闲 CPU `0.0 ms`）；仅在已授权客户端连入时释放端口并按需拉起回环 RDP 与 `anyremote-windows-host`（客户端首次 1s 重试即无缝接通）；全部远端断开超过 3s 后自动退出宿主机与回环 RDP 并调用 `session.disconnect()` 使会话保持 `Disc` 锁屏态待用户本地解锁，同时服务无缝退回 `ExclusiveStandby`；本机物理接管（含启动中 Windows Hello 扫脸 `StartupLocalTakeover`）亦平滑回到 `ExclusiveStandby` 并施加 5s 防抖冷却（避免在途重连反踢本机）。`ANYREMOTE-UI2` 全部 5 项按需生命周期实机验收通过（待命不锁屏、`3.68s` 按需唤醒+全链路双屏视频流、`3.48s` 断连退回环且锁屏 `Disc`、`1.04s` 锁屏 `Disc` 态二次唤醒解锁、`1.12s` 本机接管回待命），详见 `docs/windows-dogfooding-cases.md`（用例 30）。
185. [user] 实机用上 Surface 联调 `ExclusiveVirtual` 后反馈：1) 首次映射微信时偶发类似 `window changed during observation` 的错误；2) 启动器中打开某窗口操作或远端菜单时，左侧列表仍然可见但既不能选择也不能滚动，体验反直觉。[agent] 1) 根因定位到宿主机日志 `stage=Cleanup requested_dpi=Some(192) observed_dpi=None error=window viewport Some(Cleanup): window changed during observation`：一是按需唤醒的回环 RDP 固定以 `1920x1080 @ 100% (96 DPI)` 建连，导致 4K `192 DPI` 宿主机连 Surface `192 DPI` 时所有窗口在 2 秒内经历 `192 -> 96 -> 192` 双重全桌面 DPI 切换；二是 `Stage::Cleanup` 在 `confirm_workspace_displays` 之前就做全桌面 `require_observed()`，容易被 `WM_DISPLAYCHANGE` 风暴中无关窗口的 WinEvent 拖慢；三是 `runtime::wait_timeout` 对 `<1ms` 余量向下取整为 `0ms` 导致在 deadline 边缘返回裸 `StateChanged` 而丢失超时阶段信息；四是 `RdpTwinDisplays` / `loopback_rdp::client` 未在 `DYNVC_CLOSE` 时清理 `disp` 通道态且不对早期被丢弃的 `MS-RDPEDISP` 做有界重试。已在 [viewport.rs](../../apps/windows-host/src/runtime/viewport.rs)、[runtime.rs](../../apps/windows-host/src/runtime.rs)、[rdp_twin.rs](../../apps/windows-host/src/remote_display/rdp_twin.rs)、[client.rs](../../apps/windows-host/src/loopback_rdp/client.rs)、[service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs) 与 [service.rs](../../apps/windows-host/src/service.rs) 一次修齐（先完成拓扑验证再做目录观测、缓存最近客户端主屏分辨率/DPI 消除二次唤醒双重 DPI 抖动、`DYNVC_CLOSE` 清理与 2s 单次补发、`timeout_ms_until` 向上取整并细化超时诊断）；2) 启动器左侧冻结系 [launcher.tsx](../../apps/desktop/src/ui/launcher.tsx) 对 `.launcher-main` 与 `.launcher-searchbar` 直接施加了 `inert={panelOpen}`，阻断了滚轮/触控板滚动与鼠标切换。已移除 `inert={panelOpen}`，在保持右侧操作面板/远端菜单键盘导航锁定与悬停防误触（`!panelOpen` 门控 `onPointerMove`/`onFocus`）的同时，允许随时滚动左侧列表、点击切换选中窗口并关闭旧面板、右键直切目标窗口操作、点击搜索框直接退出面板搜索，并在 [launcher.css](../../apps/desktop/src/ui/launcher.css) 补充非选中行悬停反馈与 [launcher.test.tsx](../../apps/desktop/src/ui/launcher.test.tsx) 回归测试。
186. [user] 实机点击「更新服务与登录凭据」报错 `保存配置失败: failed to persist temporary file: Access is denied. (os error 5)`。[agent] 根因：在被 `AnyRemoteServer` `DirectoryWatch`（`FindFirstChangeNotificationW`）实时监控的 `C:\ProgramData\AnyRemote\Server\state\` 目录内，[local_server.rs](../../apps/desktop/src-tauri/src/local_server.rs) 的 `write_json_atomic` 使用 `NamedTempFile::persist` 单次 `MoveFileExW` 覆盖 `server-config.json` 且无重试；新建临时文件瞬间唤醒 `AnyRemoteServer` 读取 `server-config.json`，Windows 上对正被并发打开读取的目标文件执行 `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` 会返回 `ERROR_ACCESS_DENIED (5)`（与之前在 `windows-host/src/server_state.rs` 修复过的同源竞态一致）。已将 [local_server.rs](../../apps/desktop/src-tauri/src/local_server.rs)、[pairing.rs](../../crates/anyremote-session/src/pairing.rs) 与 [profiles.rs](../../apps/desktop/src-tauri/src/profiles.rs) 统一改为先写盘关闭临时文件句柄、再对 `PermissionDenied / os error 5 | 32` 做有界 16 次退避重试 `fs::rename`，彻底消除与 `DirectoryWatch`/杀毒软件并发读取时的原子替换失败。
187. [user] 实机 Surface Pro 11 经 Tailscale 连接 `WSH-STATION` 时反馈三类问题：1) `Ctrl+A` 不能用；2) 内网环境画面慢且经常高压缩；3) 中间多次断联。[agent] 结合宿主机日志（`run-1798116367296`、`run-1798118509641`）与全链路代码定位出四项根因并统一重构：
  - **IME 拦截快捷键（`Ctrl+A` 等）**：开启微软拼音时，Windows 11 CUAS 会将 `Ctrl+A/C/V/Z/F/S`、`Alt+<key>`、`F1..F24` 等以 `WM_KEYDOWN(VK_PROCESSKEY)` 递交；[native_ime.rs](../../apps/debug-client/src/native_ime.rs) 此前仅对 15 个编辑/导航键白名单探测拒收，导致 `Ctrl+A` 被 `TranslateMessage` 拒收后连同 `WM_CHAR(0x01)` 一并吞掉。已改为基于第一性原理的通用探测：在无活动组合态时对所有非 IME 协议键、非独立修饰/锁定键的 `WM_KEYDOWN | WM_SYSKEYDOWN(VK_PROCESSKEY)` 探测 `TranslateMessage`，若未产生任何 `ime_activity`、活动 preedit、队列 IME/可打印/死键输出，则排干控制字符并将真实 VK 透传至远端（且在连发与松键上保持粘性），同时保留独立 `Shift`/`Ctrl` 切中英与 `Ctrl+Space`/`Ctrl+.` 输入法热键。
  - **高压缩与画面卡顿**：[encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) 此前固定 `8 Mbps CBR` + `30 fps` + `Baseline Profile`，在 Surface `2880×1824`（5.25 MP）下平均每帧仅 `33 KB`，IDR 与滚动瞬间把 QP 压到 40+；叠加 [media_stream.rs](../../apps/windows-host/src/media_stream.rs) 每次 `revision` 变化都强发 IDR、[media_delivery.rs](../../apps/windows-host/src/media_delivery.rs)/[network.rs](../../apps/windows-host/src/network.rs) 严格单帧停等 `stream.stopped()` 导致 RTT 锁步掉帧、以及 [transport.rs](../../crates/anyremote-session/src/transport.rs) 默认 Cubic 在 Wi-Fi/Tailscale 抖动下反复折半 cwnd。已升级为 H.264 High→Main→Base 零 B 帧协商 + `PeakConstrainedVBR`（按窗口像素面积自适应 `6..=48 Mbps` 均值 / `12..=64 Mbps` 峰值，`MaxQP=32`、GOP 600、60 fps）、`revision` 变化仅标脏（真实丢帧才请求 IDR）、视频单向流 2 帧有界流水线（`MediaSender::start` + `JoinSet`）及 QUIC BBR（`256 KiB` 初始窗口、`30 ms` 初始 RTT、`5 s` keep-alive），客户端 `FrameQueue` 同步扩至 5 帧。
  - **高频触控板/Wi-Fi 抖动引发的断联与重复断开风暴**：Surface 120–240 Hz 精密触控板移动/滚轮无合并直发，在 Wi-Fi/Tailscale 抖动时迅速打满客户端 `Outgoing` 队列（`128`）、`pending`（`256`）或宿主机 `outbox::INPUT_CAPACITY`（`128`，且小于客户端 256 上限！），叠加 5 秒写超时与 `failed_clients` 未去重、`disconnect()` 未幂等守卫，引发单连接重复 12–75 次断开日志与中段断联。已在 [viewer.rs](../../apps/debug-client/src/viewer.rs) 合并连续同向滚轮增量、在 [client_pointer.rs](../../apps/debug-client/src/client_pointer.rs) 对聚焦空闲鼠标移动做单在途合并、在 [client_pointer_mapped.rs](../../apps/debug-client/src/client_pointer_mapped.rs) 合并拖拽队尾连续移动/滚轮、将宿主机 `outbox` 扩至 `INPUT=512 / ORDINARY=256` 且客户端 `Outgoing` 扩至 `512`、读写写超时放宽至 `15 s`、在 QUIC 关闭原因中附带具体错误摘要，并使宿主机 `failed_clients` 去重且 `disconnect()` 幂等。
  - **旧同级 `anyremote-windows-host.exe` 阴影覆盖**：[local_server.rs](../../apps/desktop/src-tauri/src/local_server.rs) 的 `find_host_binary()` 此前无条件优先返回同级旧拷贝而屏蔽了更新的仓库 `target/release/anyremote-windows-host.exe`，导致更新服务时部署了旧版二进制；现改为在同级与祖先 `target/{release,debug}` 候选中选择修改时间最新的二进制（时间戳相同时优先同级，兼顾独立打包部署）。

--- cd45738 ---

188. [user] 实机试用后继续反馈三项问题并同意一并处理：1) 客户端按 `Ctrl+V` 透传到宿主机时粘贴的是宿主机旧剪贴板，提出应在复制时自动同步剪贴板、且数据与文件应只同步引用而非整份提前传输；2) 注意到断连伴随着主机屏幕熄灭（而非纯网络问题）；3) 微信托盘菜单显示异常。[agent] 以纯通用 Windows 原生机制一次落地全部三项：
  - **主机熄屏 5 分钟断连根治与精确断连诊断**：事件日志与三轮运行日志（`run-1798116367296`/`118509641`/`125067981`）证实每次断连均精准落在 `VIDEOIDLE = 300s`（AC 5 分钟熄屏）时刻并伴随 `LKD_0x193_DxgkrnlLiveDump:81E`（物理显示器在无本地 HID 输入时触发 WDDM D0→D3 电源切换，与回环 RDP 中活跃的 WGC/D3D11/NVENC 冲突触发 GPU 看门狗挂起）。新增 RAII 内核电源请求守卫 [power.rs](../../apps/windows-host/src/power.rs)（`PowerCreateRequest` + `PowerRequestSystemRequired` + `PowerRequestDisplayRequired`），在 Session 0 [service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs) 的 `ExclusiveRun` 生命周期内以及 [network.rs](../../apps/windows-host/src/network.rs) 有活跃客户端连接期间持有，一旦断开/退回待命/本机接管立即释放以恢复正常闲时熄屏；同步修复 `network.rs` `connection.closed()` 静默吞掉 QUIC 关闭原因的问题，并将 [outbox.rs](../../apps/windows-host/src/network/outbox.rs) 返回值细化为 `ReserveError::{Full(lane), Closed(lane)}` 以在宿主机日志明确区分队列满与正常关闭。
  - **自动双向惰性剪贴板同步（延迟渲染 + OLE 虚拟文件引用）**：在 [clipboard_sync.rs](../../crates/anyremote-session/src/clipboard_sync.rs) 新增 `ARC1` 双向 QUIC 流协议（`Welcome.clipboard_sync` 能力协商；复用于宿主机 `ClientStream` 与客户端 `ServerStream` 魔数解复用；持续 `Offers` 流仅传轻量格式清单或虚拟文件元数据，按需一次性 `FetchFormat`/`FetchFile` 流在真正粘贴时拉取，取消即重置流中止远端磁盘读）。在 [apps/windows-exchange](../../apps/windows-exchange/src/lib.rs) 实现专用 STA 引擎（[sync_native.rs](../../apps/windows-exchange/src/sync_native.rs)、[virtual_files.rs](../../apps/windows-exchange/src/virtual_files.rs)、[sync_worker.rs](../../apps/windows-exchange/src/sync_worker.rs)、[sync_session.rs](../../apps/windows-exchange/src/sync_session.rs)）：1) `AddClipboardFormatListener` 监听变更，基于 `GetClipboardSequenceNumber()` + `GetClipboardOwner()` + `OleIsCurrentClipboard()` + `AnyRemoteClipboardSyncMarker` 彻底抑制回环与本机自连震荡，跳过密码管理器/隐私标记（`ExcludeClipboardContentFromMonitorProcessing`、`Clipboard Viewer Ignore`、`CanIncludeInClipboardHistory == 0`）；2) 文本（`CF_UNICODETEXT`）、图片（`PNG` + `CF_DIBV5`，同代缓存避免单次粘贴重复拉取）、`HTML Format` 与 `Rich Text Format` 使用 Win32 Delayed Rendering（`SetClipboardData(fmt, None)` + `WM_RENDERFORMAT` 按需拉取）；3) 文件/目录（`CF_HDROP`）仅扫本地非重解析点元数据，接收端以 COM `IDataObject`（`CFSTR_FILEDESCRIPTORW` + 按需分块流式 `CFSTR_FILECONTENTS` `IStream` + `CFSTR_PREFERREDDROPEFFECT`）发布至 `OleSetClipboard`，支持资源管理器原生进度条、取消与大文件流式零落盘；4) UIAccess 宿主机（`TokenUIAccess = 1`）自动通过 kill-on-close Job 隔离的同二进制中等完整性子进程（`--clipboard-sync-worker`）持有剪贴板与 COM 对象，彻底绕开 UIPI 对中等完整性应用 `WM_RENDERFORMAT`/COM 编组的拦截，并在断连、切入安全桌面（UAC）或失权时自动清零远端占位。
  - **透明层叠托盘菜单（`transient_popup`）每像素 Alpha 呈现**：宿主机对 `transient_popup` 场景跳过 `CornerSquareGuard` 并在 [media_ipc.rs](../../apps/windows-host/src/media_ipc.rs)/[encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) 按需启用既有 `AlphaMode::Preserve`（不透明菜单零开销，含透明阴影/圆角的层叠菜单无损传 LZ4 Alpha 通道）；客户端 [viewer.rs](../../apps/debug-client/src/viewer.rs) 为 `transient_popup` 以 `WS_EX_NOREDIRECTIONBITMAP | WS_POPUP` 建窗且不叠加 DWM `DWMWCP_ROUNDSMALL` 边框、按到帧 `1:1` 同步窗口尺寸，并在 [presenter.rs](../../apps/debug-client/src/presenter.rs) 改用 `DirectComposition` + `CreateSwapChainForComposition(DXGI_ALPHA_MODE_PREMULTIPLIED)` 真每像素预乘合成，消除透明阴影区发黑与双重圆角黑框。

--- 797f703 ---

189. [user] 确认微信托盘菜单正常，随后反馈三项问题：1) 重启新版客户端后微信托盘图标固定位置丢失（询问是否绑定 binary）；2) 浏览器播放视频没有声音（并同意一步到位支持多窗口并发音频）；3) 使用过程中仍有卡住现象。[agent] 结合工作站现场进程、端口与日志根治全部三项：
  - **剪贴板同步 `Arc` 循环引用死锁与服务强回收**：现场复现宿主机 `PID 71424` 与中等完整性子进程 `PID 117212`（`--clipboard-sync-worker`）退出死锁并永久占死 `UDP 47990`（`AnyRemoteServer` 切回待命报错；强杀子进程后宿主机立刻解锁退出）。根因为 [sync_session.rs](../../apps/windows-exchange/src/sync_session.rs) 用 `tokio::task::spawn_blocking` 阻塞读取 `ev_rx.recv()` 并持有强 `Arc<Shared>`（连带 `ClipboardSyncBackend` 与 `quinn::Connection`），`SessionGuard::drop` 调用 `abort()` 无法中止运行中的阻塞线程导致 `drop(tokio)` 永久挂死（客户端断开/退出同源泄漏）。已将事件通道改为有界 `tokio::sync::mpsc(32)` + 非阻塞 `try_send`，桥接任务改为持有 `Weak<Shared>` 的普通异步 `tokio::spawn`，并在 [sync_worker.rs](../../apps/windows-exchange/src/sync_worker.rs)/[sync_native.rs](../../apps/windows-exchange/src/sync_native.rs) 增加显式幂等 `shutdown()` 由 `SessionGuard::drop` 立即收尾；同步在 [service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs) 与 [service.rs](../../apps/windows-host/src/service.rs) 为超时未退出的宿主机补齐 `lifetime().terminate(...)` 兜底防止死占端口。
  - **虚拟屏独占模式静默 `RDPSND` 音频槽 + 多窗口并发 APP 音频**：定位无声根因为回环 RDP [protocol.rs](../../apps/windows-host/src/loopback_rdp/protocol.rs) 设置了 `INFO_NOAUDIOPLAYBACK (0x80000)` 导致独占会话内无任何音频渲染端点，浏览器产出纯静音。现移除 `INFO_NOAUDIOPLAYBACK`（亦不设外放的 `INFO_REMOTECONSOLEAUDIO`），在 [protocol.rs](../../apps/windows-host/src/loopback_rdp/protocol.rs) 与 [client.rs](../../apps/windows-host/src/loopback_rdp/client.rs) 实现支持静态 `rdpsnd` 与动态 `AUDIO_PLAYBACK_DVC` 的统一 `[MS-RDPEA]` 静默虚拟音频槽（协商 48 kHz 立体声 PCM、丢弃并确认 `SNDC_WAVE2`/`SNDC_WAVE` 波形，本机音箱零外放而会话始终具备活跃 "Remote Audio" 端点供 WASAPI ProcessTree 采集）。同步升级多应用并发音频：宿主机 [audio.rs](../../apps/windows-host/src/audio.rs)/[runtime/audio.rs](../../apps/windows-host/src/runtime/audio.rs)/[network.rs](../../apps/windows-host/src/network.rs) 与 [media_io.rs](../../crates/anyremote-session/src/transport/media_io.rs) 支持单连接并发采集多个已映射独立窗口（`MAX_CAPTURES=8`、`AudioSender::CAPACITY=32`、按 `(connection, attachment)` 追踪且切换焦点不中断后台音频）；客户端 [playback.rs](../../apps/debug-client/src/playback.rs) 为所有已映射独立窗口并发维护播放流，按远端 `(process_id, process_start_time)`（无 PID 时回退 `app_id`）去重杜绝同浏览器多窗双倍回声，并自动过滤 `transient_popup`/菜单窗口。
  - **镜像托盘图标确定性 Win32 `uID` 持久化固定位置**：Windows 11 托盘固定态按键 `(ExecutablePath, uID)` 存储，原 `tray-icon 0.25.1` 依赖进程内递增 `COUNTER` 导致重连或顺序变化即丢固定位。已在 [model.rs](../../apps/desktop/src-tauri/src/model.rs)/[remote.rs](../../apps/desktop/src-tauri/src/remote.rs) 传递稳定的 `source_id`（宿主机 `NotifyIconSettings` 子键），并将 [tray_bridge.rs](../../apps/desktop/src-tauri/src/tray_bridge.rs) 改写为原生 Win32 `Shell_NotifyIconW` 管理（不设 `NIF_GUID` 规避未签名路径锁死、基于 `(backend_id, source_id)` SHA-256 在 `0x4000_0000..=0x7FFF_FFFF` 派生确定性 `uID`、支持 `TaskbarCreated` 自动重注册与 RGBA→`HICON` 转换），使同路径升级、重启、断连重连及 Explorer 重启均稳定保留任务栏固定位置。

--- 4c9625e ---

190. [user] 实机反馈四项问题并明确偏好：1) 浏览器视频声音虽已有但滋滋声很重，要求音频不要过度压缩（除非成为传输瓶颈）；2) 映射画面绿屏明显变多；3) 窗口使用中再次卡住；4) 在本机登录后客户端自动连回踢出本机，随后主动断连过一会儿又自动连上。[agent] 结合工作站现场 Process Loopback 实探与运行日志（`run-1798131680599` / `131979483` / `132014591`）定位并根治全部四类根因：
  - **音频滋滋声根治与默认无损 PCM**：实探证实 Windows `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 返回的每个 10 ms 包均携带 `device_position == 0`；[codec.rs](../../apps/windows-audio-render/src/codec.rs) 此前无条件校验 `next_position != packet.device_position` 导致 Opus 编解码状态每秒硬复位 100 次产生剧烈 100 Hz 滋滋爆音（仅在 `device_position != 0` 时跟踪位置连续性）。同时按用户偏好将客户端 [playback.rs](../../apps/debug-client/src/playback.rs) 默认音频档位设为无损 48 kHz 16-bit 立体声 `AudioProfile::Pcm`（约 `1.54 Mbps`，保留 `Opus10` 协议能力备低带宽使用）并新增有界 `AudioReorder` 队列重排乱序 QUIC 单向音频流；同步扩大 WASAPI 抖动缓冲（[queue.rs](../../apps/windows-audio-render/src/queue.rs) 160 ms、[native.rs](../../apps/windows-audio-render/src/native.rs) 100 ms 硬件缓冲 / 30 ms 起播预缓冲 / 50 ms 填充上限 / 500 ms 欠载宽限防反复 `Stop+Reset`，[audio.rs](../../apps/windows-host/src/audio.rs) 16 包 / 200 ms 有效期）。
  - **视频绿屏（GPU 跨引擎竞态与乱序 IDR 风暴）根治**：1) [device.rs](../../crates/anyremote-windows-graphics/src/device.rs) 新增 `Device::flush()`，[codec.rs](../../crates/anyremote-windows-video/src/codec.rs) 在编码提交 `MFCreateDXGISurfaceBuffer` 给 NVENC 前执行 `image.device().flush()` 保证 3D `to_nv12()` 绘制已落入命令队列，并在 DXVA 解码拷贝输出纹理时以 `IMFDXGIDeviceManager::LockDevice`（遵循 MF 锁序先于 `ID3D10Multithread`）包裹 `Image::copy_from` + `device.flush()` 再释放 `IMFSample`，彻底消除 Adreno/NVENC 跨引擎读写未同步或已回收 NV12 表面导致的 `Y=U=V=0` 绿屏；2) [media_delivery.rs](../../apps/windows-host/src/media_delivery.rs) 在 IDR 帧在途期间暂不并行启动后续 P 帧以防小 P 帧反超 IDR；3) [frame_queue.rs](../../apps/debug-client/src/frame_queue.rs) 新增按 `(generation, sequence)` 有界重排（`MAX_REORDER_LAG = 2`）与恢复 IDR 后的 `post_idr_stash` 抢救，彻底消除高并发音视频流乱序触发的无谓 `Decoder::reset()` 与 IDR 风暴。
  - **窗口切焦后静默卡死根治**：[video_view.rs](../../apps/debug-client/src/video_view.rs) 此前在 `apply_video()` 检查 `switching.busy()` 前即提前置位 `recovery_requested = Some(revision)`，一旦切换窗口期间请求被跳过就会永久停留在 `waiting_keyframe == true` 不再补发（静态窗口如终端永远不触发 GOP 刷新）。现改为 `VideoUpdate.keyframe: Option<u64>`，仅在实际发出 `RequestKeyframe` 后调用 `mark_keyframe_requested(revision)`，并结合 `FrameQueue::waiting_keyframe()` 与 1.5 s 重试期限（同时纳入 [client.rs](../../apps/debug-client/src/client.rs) 主循环与 [client_views.rs](../../apps/debug-client/src/client_views.rs) 停靠视图截止期）确保丢 IDR 或静帧窗口自动恢复。
  - **本机登录接管与宿主机主动断开后反复自动重连根治**：1) [windows_session.rs](../../apps/windows-host/src/windows_session.rs) 修复协调独占模式下先到 `WTS_REMOTE_DISCONNECT` 后到 `WTS_CONSOLE_CONNECT`/`control.revoke` 时 `Authority::revoke` 忽略精化及 `poll()` 覆盖 `ExplicitReturn` 的缺陷，允许 `Disconnected -> LocalTakeover | ExplicitReturn` 精化并向客户端广播准确原因；2) [runtime.rs](../../apps/windows-host/src/runtime.rs)/[session_integration.rs](../../apps/windows-host/src/runtime/session_integration.rs)/[network.rs](../../apps/windows-host/src/network.rs) 通过 `Bridge::shutdown_reason` 在宿主机退出前先向全部活跃 QUIC 连接发送显式 `CONNECTION_CLOSE`（`local session active` / `control returned to host`）并等待 30 ms 冲刷后再中止任务，[debug-client/src/network.rs](../../apps/debug-client/src/network.rs) 优先上报 `connection.close_reason()`；3) [service.rs](../../apps/windows-host/src/service.rs) 为宿主机主动断开（`DisconnectClients`）后的独占退出同样施加 5 s `wake_allowed_at` 防抖冷却；4) [remotes.rs](../../apps/desktop/src-tauri/src/host/remotes.rs) 将 `local session active`、`control returned to host` 与 `disconnected by local operator` 全部纳入终止自动重连名单并展示明确中文状态，彻底杜绝接管或主动断连后的后台自动重连循环，同时保留用户手动重连能力。

--- bf67603 ---

191. [user] 实机试用 `bf67603` 后反馈仍遇到画面卡顿伴随客户端崩溃，以及中间仍有瞬时整窗闪绿屏，明确要求对重复出现的问题定位根因、不要盲目打补丁。[agent] 通过 Surface Pro 11（Qualcomm Adreno X1-85）与工作站（RTX 5090）联合取证与实测定位：
  - **卡顿 + 客户端崩溃确定性根因已定位并根治**：提取 Surface Windows Application 事件日志发现 `12:29:06` 发生 `0xC0000409`（偏移 `0x00e530c5`）且 WER 用 6 秒抓取转储后强杀进程（对应“卡住几秒后崩溃”及宿主机随后无 `CONNECTION_CLOSE` 的 8 次发送超时）。本地匹配 PDB 符号化精确命中 `std::panicking::panic_with_hook -> std::sys::pal::windows::abort_internal`（`"thread caused non-unwinding panic. aborting."`）。全仓审计 `extern "system" fn` 与 `RefCell::borrow_mut` 定位到 [sync_native.rs](../../apps/windows-exchange/src/sync_native.rs) 的确定性重入缺陷：`drain_commands` 持有 `STA_STATE.borrow_mut()` 调用 `apply_remote_offer`/`clear_remote_if_owned`，一旦本机剪贴板已由 AnyRemote 持有（远端第 2 次复制、清空或断连），`EmptyClipboard()`/`OleSetClipboard()` 会同步回调 `sync_wnd_proc(WM_DESTROYCLIPBOARD)` 并再次 `STA_STATE.borrow_mut()`，触发 `RefCell already mutably borrowed` panic 穿过 `extern "system" fn` 立刻 `__fastfail(7)`（宿主机 `--clipboard-sync-worker` 共享同源码）。已重构 [sync_native.rs](../../apps/windows-exchange/src/sync_native.rs) 确保所有 Win32/OLE/COM 调用及 `IDataObject` 释放均在释放 `STA_STATE` 借用后执行，增加 `publishing` RAII 守卫、`sync_wnd_proc` `catch_unwind` 边界及同步重入单元测试，同时将 [network.rs](../../apps/debug-client/src/network.rs) 的非致命 `Incoming::MediaError` 改为 `try_send` 防止背压阻塞媒体读循环。
  - **瞬时整窗闪绿屏两轮独立实测排除项与零停顿现场取证**：分别在工作站 RTX 5090（含 40 层 3D 重负载、无 Flush 对照组、非 16 对齐分辨率与 120 帧零停顿解码）和 Surface Adreno X1-85（两轮独立实测含 60 帧全路径对照与 120 帧零 `readback` 停顿异步突发 + 真实 `IDXGISwapChain1::Present` + 双线程 MTA）验证全部为 `0` 绿屏，排除了纯编解码与 Adreno 常规 `CopySubresourceRegion`/着色器缺陷假设，避免了盲目打补丁。为精确定位真实独占会话中整窗瞬时闪绿来自宿主机 WGC、宿主机回环 RDP NVENC、客户端解码还是客户端 SwapChain/DWM MPO，在 [client_log.rs](../../apps/desktop/src-tauri/src/client_log.rs) / [main.rs](../../apps/desktop/src-tauri/src/main.rs) / [debug-client/src/lib.rs](../../apps/debug-client/src/lib.rs) 新增 `%LOCALAPPDATA%\AnyRemote\logs\client.log` 滚动客户端日志与完整 panic backtrace 钩子（解决 release `windows_subsystem = "windows"` 静默丢弃 stderr 的盲区），并在 [decode_worker.rs](../../apps/debug-client/src/decode_worker.rs) 与 [encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) 新增零停顿 5 像素（`D3D11_MAP_FLAG_DO_NOT_WAIT`，20 字节）绿色帧取证探针（客户端命中的关键帧同步触发一次软件复解对比）与 GPU 适配器日志，一旦实机再现即可一击锁定精确环节。

--- 9fad4db ---

192. [user] 实机试用 `9fad4db` 后反馈：1) 这次无绿屏、未断连，但同时映射多窗时卡到几乎不动，提供了 `client.log`，并询问窗口视频是否独立编码传输、能否按焦点动态调整码率与帧率；2) 点击「连接」后按钮会先闪回未连接再回到连接中。[agent] 联合比对客户端 `client.log` 与宿主机 `run-1798184220537` 日志定位全部确定性根因并完成根治：
  - **多窗口高分屏严重卡顿根因与焦点感知动态视频 QoS**：证实每个映射窗口均为独立 `--media-worker` 进程 + 独立 WGC 采集 + 独立 NVENC 编码 + 独立 Adreno 解码；此前无论是否聚焦，3 个最大化 `2880×1824` 窗口均以 `60 fps`、`40.5–64 Mbps` 全速并发（总计 `180 fps / 121.5–192 Mbps`），超出 Adreno X1-85 硬件解码上限（`~120–160 fps`）并导致 83 ms 容量的 `FrameQueue` 反复溢出触发巨型 IDR 风暴。现从底层公共库到宿主机全链路实现零重建动态焦点分级 QoS：1) [anyremote-windows-capture](../../crates/anyremote-windows-capture/src/lib.rs) 新增 `Capture::set_max_fps`（`SetMinUpdateInterval`）；2) [anyremote-windows-video](../../crates/anyremote-windows-video/src/stream.rs) 新增 `Encoder::set_bitrate`（热改 `AVEncCommonMeanBitRate`/`MaxBitRate` 且零编码器重建/零 IDR 闪烁，RTX 5090 实机测试通过）；3) 宿主机 [media_stream.rs](../../apps/windows-host/src/media_stream.rs) / [encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) / [media_delivery.rs](../../apps/windows-host/src/media_delivery.rs) / [window_stream.rs](../../apps/windows-host/src/window_stream.rs) / [parallel_views.rs](../../apps/windows-host/src/runtime/parallel_views.rs) 按焦点动态切换——聚焦窗口保持 `60 fps`、1080p 基准 `12/20 Mbps`（`2880×1824` 上限 `28/42 Mbps`）、`max_in_flight = 2`；非焦点后台停靠窗口实时降至 `12 fps`、`3/5 Mbps`（`2880×1824` 上限 `6/10 Mbps`，每帧码字密度与前景一致保持清晰）、`max_in_flight = 1`；4) [media_routes.rs](../../apps/windows-host/src/runtime/media_routes.rs) 与 [media_io.rs](../../crates/anyremote-session/src/transport/media_io.rs) 实现前景优先调度与 QUIC 流优先级分层（前景 `-2` 优于后台 `-4`）；5) [frame_queue.rs](../../apps/debug-client/src/frame_queue.rs) 提升队列容量 `5 -> 8` 缓冲正常 Wi-Fi 突发聚合而不误触 IDR 重置。
  - **静音 APP 每秒 300 条空音频流洪泛与客户端日志节流**：此前每映射一个 APP 即持续每秒发出 100 条无损 PCM 单向 QUIC 流（3 个静音 APP = 300 流/秒、`4.6 Mbps`），网络排队超过 200 ms 即触发成片流重置（`client.log` 记录 `285 ms` 内连续 33 次 `stream reset by peer: error 1`）并同步刷盘拖慢 GUI 线程。现于 [audio.rs](../../apps/windows-host/src/audio.rs) 在编码前引入 `SilenceGate`（静音期零编码零发流，声音结束后保留 200 ms / 9600 帧尾音零值平滑排空扬声器缓冲，恢复出声自动置 `discontinuity = true` 且序列号保持严格连续）；同时在 [client.rs](../../apps/debug-client/src/client.rs) 对 `MediaError` 按 5 秒节流汇总并补齐 `ViewerPump` / [remote.rs](../../apps/desktop/src-tauri/src/remote.rs) `EmbeddedEvent::Disconnected`/`Stopped` 的诊断日志落盘。
  - **点击「连接」按钮闪回未连接根治**：证实 `StandbyGate` 认证后返回 `waking exclusive session` 释放 `UDP 47990` 拉起独占宿主机期间，[remotes.rs](../../apps/desktop/src-tauri/src/host/remotes.rs) 将状态置回 `offline` 等待 1 秒重连导致按钮闪烁 1 秒。现引入 `waking_until`（20 秒宽限 + 600 ms 稳定轮询），唤醒与等待就绪全程维持 `connecting`（文案提示「正在唤醒远端独占会话…」/「正在等待远端独占会话就绪…」），同时保留手动断开、本机接管（`local session active`）及宽限超时立即退出机制。

--- 15a375c ---

193. [user] 实机试用 `15a375c` 后反馈三项：1) Windows Terminal 新建标签的下拉弹出层收不到鼠标事件；2) 多窗口同时映射时仍出现一起卡住且画面几乎定格（Surface 本地窗口不受影响）；3) 建议在日志里加上构建版本号避免偶尔漏换程序。[agent] 结合工作站现场窗口探测（`WindowsTerminal.exe`）与双端日志（`run-1798188484137` + `client (1).log`）完成以下落地：
  - **交互式 `WS_EX_NOACTIVATE` 弹出层指针路由根治（含 Windows Terminal 新建标签菜单）**：现场枚举证实 Terminal 下拉层为 `Xaml_WindowedPopupClass`（`ex=0x08200000 = WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP`，不带 `WS_EX_TRANSPARENT`）；此前提交 `810291c` 为透传 Chrome 标签悬停卡把所有 `no_activate` owned 弹窗一刀切跳过，导致点击落回背后根窗并触发 `InputController::pointer_route` 的 `Error::OutsideTarget`（`host.stderr.log` 精确命中 `attachment=4` 两次 `pointer position is outside the target`）。现于 [family.rs](../../apps/windows-host/src/family.rs) 为 `Member` 记录 `click_through`（`WS_EX_TRANSPARENT`），并在 [window_stream.rs](../../apps/windows-host/src/window_stream.rs) 以 `owned_receives_pointer` 按第一性原理统一决策——可激活 owned 表面始终接收、`WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` 始终透传、其余 `WS_EX_NOACTIVATE` 弹窗执行与 `InputController` 同源的只读 `WindowFromPoint` + `IsChild` 判定；同步应用于 `mapped_point`/`hit_point`/`source_landing_point`，并放行背后根窗或兄弟 tooltip 刷新时的未变交互式弹窗输入。
  - **双端启动日志构建版本标识**：新增 [apps/windows-host/build.rs](../../apps/windows-host/build.rs) 并扩展 [apps/desktop/src-tauri/build.rs](../../apps/desktop/src-tauri/build.rs) 注入 `ANYREMOTE_BUILD_ID`（`<short-git-hash[-dirty]> <UTC timestamp>`），分别写入 [client_log.rs](../../apps/desktop/src-tauri/src/client_log.rs)（`client.log`）与 [apps/windows-host/src/main.rs](../../apps/windows-host/src/main.rs)（`host.stderr.log`）启动横幅。
  - **多窗口同步卡死零开销双端取证快照**：`15a375c` 现场日志已确认 `FrameQueue` 溢出归零（4 视图全部 `dropped=0`）、零绿屏、零解码错、零崩溃，且卡死时宿主机 `Runtime`（15 µs）与客户端 GUI 线程（5 s `activation_timeout`）及控制通道均存活，证明盲区在于视频管线静默停帧无任何可观测计数器。严格遵循不盲目打补丁原则，在 [transport.rs](../../crates/anyremote-session/src/transport.rs) 新增 `format_connection_stats`（RTT/cwnd/MTU/丢包/拥塞/黑洞/流控阻塞/流重置），并在客户端（[network.rs](../../apps/debug-client/src/network.rs)、[decode_worker.rs](../../apps/debug-client/src/decode_worker.rs)、[video_view.rs](../../apps/debug-client/src/video_view.rs)、[viewport_state.rs](../../apps/debug-client/src/viewport_state.rs)、[client_views.rs](../../apps/debug-client/src/client_views.rs)、[client.rs](../../apps/debug-client/src/client.rs)）与宿主机（[network.rs](../../apps/windows-host/src/network.rs)、[media_process.rs](../../apps/windows-host/src/media_process.rs)、[media_routes.rs](../../apps/windows-host/src/runtime/media_routes.rs)、[media_delivery.rs](../../apps/windows-host/src/media_delivery.rs)、[media_stream.rs](../../apps/windows-host/src/media_stream.rs)、[monitor_media.rs](../../apps/windows-host/src/monitor_media.rs)、[media_worker.rs](../../apps/windows-host/src/media_worker.rs)、[runtime.rs](../../apps/windows-host/src/runtime.rs)）补齐无锁原子计数与事件触发式管线快照（`activation_timeout` / `decode_stall >= 1.5s` / `video_stall >= 3s` / `video_tx_stall >= 3s` / `media_error` / `keyframe_req` / `disconnect`），下次如复现即可一次锁定精确卡点。

--- 7db0145 ---

194. [user] 实机试用 `7db0145` 后反馈三项问题并提供截图与 `client (2).log`：1) 浏览器播放视频再次没有声音；2) 微信的表情弹出层未正常显示；3) 最后仍然卡住。[agent] 结合 `run-1798192097735` 双端管线快照、本机 WASAPI Process Loopback 实测与活体桌面窗口枚举定位全部四类根因并完成通用机制修复：
  - **浏览器首次音频启动失败后永久放弃恢复根治**：`run-1798192097735` 日志显示 Chrome（`att=1`）挂载在首次 `MS-RDPEDISP` 与 `1920×1032 → 2880×1824` 视口收敛期间，宿主机 [runtime/audio.rs](../../apps/windows-host/src/runtime/audio.rs) 的 2 秒 `PendingStart` 窗口超时返回 `StaleGeometry`，而客户端 [playback.rs](../../apps/debug-client/src/playback.rs) 收到错误后将路由置回 `Idle` 却未清除 `entry.requested`（且错误写入 release 丢弃的 `stderr`），导致该附件永久不再重试音频启动。现将宿主机待命窗口延长至 5 秒并经 `diagnostic!` 落盘失败原因；客户端改用 `log_diagnostic` 落盘，对瞬态启动失败（`StaleGeometry`/`Busy`/`SessionUnavailable`/`CleanupPending`）与本地 WASAPI 渲染端点错误增加有界指数退避重试（`500ms..5s` 最多 5 次），并将 `client.audio.deadline()` 接入 [client.rs](../../apps/debug-client/src/client.rs) `ViewerPump::poll` 截止期集合。
  - **WASAPI Process Loopback ±1 LSB 抖动击穿 `SilenceGate` 根治**：实测证实 `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` 在静音包内注入确定性 `±1` LSB TPDF 抖动（`silent=false`, `max_abs=1`，~215/960 样本非零），使原有严格零值判静完全失效，导致 `7db0145` 单次 4.7 分钟会话仍发送 `48,037` 个空音频包并触发 `764` 次 QUIC 流重置。现于 [audio.rs](../../apps/windows-host/src/audio.rs) 将 `SilenceGate` 静音峰值阈值设为 `SILENCE_PEAK_THRESHOLD = 4`（~`-78 dBFS`），彻底消除静音音频洪泛同时完整保留低音量有效信号。
  - **同线程无主/隐藏助手所属 `WS_EX_TOOLWINDOW` 与无边框 `WS_POPUP` 弹出层纳入窗口族（含微信表情面板）**：日志显示点击微信表情按钮后远端前台已切到 `hwnd=34019432` 但 `att=2` 保持 `bound=1/1`，根因为 Qt5 `Qt::Popup`/`Qt::Tool` 弹出层无 Win32 `GW_OWNER`（或归属隐藏助手窗）被 `desktop_windows::owned_popup` 与 `family::admit_owned` 排除。现于 [desktop_windows.rs](../../apps/windows-host/src/native/desktop_windows.rs) 与 [family.rs](../../apps/windows-host/src/family.rs) 实现纯通用同 `(pid, thread_id)` 弹出层归属（要求可见、非穿透 `WS_EX_TRANSPARENT`、排除 `<16×16` 无激活辅助垫片/IME/shell/tooltip，仅当同线程存在活跃非最小化独立根窗时按相交→前台→已映射→距离→Z 序归入对应窗口族并二次传播嵌套子弹窗；保留 `transient_popups` 独立托盘菜单与无主独立无边框应用）。
  - **10.6 秒 `Runtime` 主线程卡顿定位（AUMID 热路径缓存 + 无锁阶段看门狗）**：`host.stderr.log` 第 168–172 行（`client outbox Closed("input")` 先于 `host_pipeline_snapshot` 且 `a_tx` 停留在 `48037` 长达 10.6 秒、`lease=Held { attachment: 3 }`）证实在 `Message::Input` 处理期间主线程被同步阻塞（并排除随后 15–30 秒才发生的本机接管 `Kernel_193`）。先消除 `Catalog::observe()` 热路径每帧对全桌面窗口重复发起未缓存的 `SHGetPropertyStoreForWindow` Shell COM 调用（在 [app_identity.rs](../../apps/windows-host/src/app_identity.rs) 增加按 `(window_id, hwnd)` 分 TTL 缓存 `60s/5s`），并新增零开销无锁 [stall_watchdog.rs](../../apps/windows-host/src/runtime/stall_watchdog.rs) 在 [runtime.rs](../../apps/windows-host/src/runtime.rs) 覆盖全部主循环与 `InputCommand` 细粒度阶段（阻塞 `>=1s` 实时打印精确阶段名与目标 ID，恢复 `>=500ms` 打印耗时），为潜在的单一 Win32/COM/RPC 阻塞提供精确一击锁定。

--- 54097d5 ---

195. [user] 实机试用 `54097d5` 后反馈仍会卡住且本次开始连接时出现多次受限，提供了 `client (3).log`。[agent] 借助 `54097d5` 新增的 `runtime_stall_watchdog` 与双端管线快照并对照 `RdpCoreTS`/`LocalSessionManager`/WER 系统事件日志，完整确认音频 `SilenceGate` 与 `Remote audio started` 已彻底生效（停播后 `a_tx` 静止 38 秒零重置），同时一击锁定持续卡死与建连受限的四项深层根因并根治：
  - **`MS-RDPEGFX` 帧确认长期截留卡死 `RDPUDD`/`dwm.exe`/WGC 与 `LKD_0x193:81E`**：此前 [loopback_rdp/client.rs](../../apps/windows-host/src/loopback_rdp/client.rs) 打开 `Microsoft::Windows::RDS::Graphics` 却永久不回复 `RDPGFX_FRAME_ACKNOWLEDGE_PDU`，导致 `rdpcorets`/`RDPUDD`/`dwm.exe` 帧队列满死——表现为 `MS-RDPEDISP` 切屏期间同步 ALPC `DwmGetWindowAttribute` 阻塞 `600ms–7,732ms`、新开/重开静态窗口 WGC 连续 `8–13 秒` 零帧（`att=4` `wgc=0` 8 秒；`att=5` `invalidate_pixels` 后 13 秒无帧）、以及每次 `WTSDisconnectSession` 在 `dxgkrnl` 内卡死 10–11 秒并稳定生成 `LKD_0x193_DxgkrnlLiveDump:81E`（`WATCHDOG-20261225-1753/1841.dmp`）。现新增纯 Rust 无依赖的 `[MS-RDPEGFX]` ZGFX（RDP8）分片解压与帧解析模块 [rdpgfx.rs](../../apps/windows-host/src/loopback_rdp/rdpgfx.rs) 并接入 [client.rs](../../apps/windows-host/src/loopback_rdp/client.rs)：启动、`MS-RDPEDISP` 切屏、`RDPGFX_RESET_GRAPHICS_PDU` 后 2 秒及退出阶段均 0 ms 立即回复 `RDPGFX_FRAME_ACKNOWLEDGE_PDU`，稳态按 200 ms 节拍回复（闲时零帧零 CPU、播 60fps 视频时自动限速约 5fps 且永不卡死 `RDPUDD`/`dwm.exe`/WGC）。
  - **持久化独占默认分辨率/DPI 并消除断连重连 DPI 震荡**：[service_exclusive.rs](../../apps/windows-host/src/service_exclusive.rs) 与 [service.rs](../../apps/windows-host/src/service.rs) 将 `InitialDisplaySpec` 原子持久化至受保护目录 `last-display.json`，服务升级重启后首次按需唤醒即可直连目标分辨率与 DPI；同时 [rdp_twin.rs](../../apps/windows-host/src/remote_display/rdp_twin.rs) 的 `restore()` 仅恢复 `SPI_SETWORKAREA` 不再在短断连时将独占虚拟屏缩回 `1920×1080@100%`，彻底杜绝 `192 ↔ 96 DPI` 反复全桌面抖动。
  - **无变化视口保活 WGC 与避免 160 ms 过早重建 WGC**：[viewport.rs](../../apps/windows-host/src/runtime/viewport.rs) / [window_stream.rs](../../apps/windows-host/src/window_stream.rs) / [media_routes.rs](../../apps/windows-host/src/runtime/media_routes.rs) 对无尺寸/无换屏/无拓扑/无 DPI 变化的纯空操作 `SetWindowViewport` 使用 `frame_barrier()`（退役旧映射并触发新 IDR，不再 `invalidate_pixels()` 销毁健康 WGC）；[media_stream.rs](../../apps/windows-host/src/media_stream.rs) 将首帧未到前（`wgc_frames == 0`）的重试间隔由 `160 ms × 8` 调整为 `1,000 ms × 3`，避免在 GPU/DWM 忙碌时反复掐断尚未首帧落地的 WGC 会话。
  - **入站消息时间片让出与慢观测子阶段计时**：[runtime.rs](../../apps/windows-host/src/runtime.rs) 主循环的 `try_recv` 批处理增加 16 ms 时间片边界（防止突发 `ReadWindowAsset` 连续触发全量观测饿死 `PeekMessageW`/视频/视口），并在 `observe()` 耗时 `>=500ms` 时输出 `discover`/`eligible`/`catalog`/`dir` 子阶段耗时拆解；[app_identity.rs](../../apps/windows-host/src/app_identity.rs) 将无显式 AUMID 缓存 TTL 由 5 秒放宽至 30 秒。

--- 3adf324 ---

196. [user] 实机试用 `3adf324` 反馈截至目前未再卡死，但滚动时依然很卡，且键盘退格、回车不能用，要求彻底梳理相关问题解决好、不要打补丁。[agent] 结合 `run-1798197368290` 宿主机日志（零卡死、零 `LKD_0x193:81E`、`WTSDisconnectSession` 1s、但存在 `129` 次 `media_worker_keyframe`、`47` 次 `keyframe_req`、`2,890` 次丢包 / `220` 次拥塞 / `cwnd=4920` / `rtt=186ms`）与工作站实测输入法环境（`WeType` 微信输入法 `wetype_tip.dll` + Win11 TSF/CUAS）从第一性原理重构键盘/IME 路由与滚动/码率链路：
  - **键盘与本地 IME 路由第一性原理重构**：定位旧 [native_ime.rs](../../apps/debug-client/src/native_ime.rs) 存在六项系统性缺陷：1) `ImmGetVirtualKey` 在 Win11 TSF/CUAS（如微信输入法 WeType 与微软拼音）下常返回 `0`、`0xE5` 或残留上一键，导致退格/回车等 `VK_PROCESSKEY` 无法还原而被吞；2) `has_live_composition` 以 `|| ImmGetCompositionStringW(GCS_COMPSTR) > 0` 兜底，而 CUAS 提交后常残留旧缓冲使所有控制键被永久判为组合态；3) `has_queued_ime_output` 误把所有 `WM_IME_NOTIFY` 当作输入法已消费；4) 非组合态的退格/回车/方向/删除/功能键及 `Ctrl`/`Alt` 快捷键仍被送入本地 `TranslateMessage`；5) `Remote` 与 `RemotePassthrough` 不对称，遇 `VK_PROCESSKEY` 连按或松键会泄露 `0xE5` 触发 `InvalidKey` 卡键；6) 被包成 `VK_PROCESSKEY` 的 `Shift`/`Ctrl`/`Alt` 仅本地消费未转发远端，破坏 `Shift+Enter`/`Shift+方向`/`Shift+点击`。现按四项不变量彻底重写：仅以 IMM 组合消息生命周期判定组合态；对硬件扫描码固定键以 `MapVirtualKeyExW(MAPVK_VSC_TO_VK_EX)` 权威还原真 VK（跨过失真/过期的 `ImmGetVirtualKey`，同时兼容无扫描码软键盘与 `physical_only` 切换竞态）；非组合态按四类纯路由表分发（编辑/导航/功能/`Ctrl`/`Alt` 快捷键直接绕过 `TranslateMessage` 转发远端；修饰键双路 `KeyOwner::Both` 兼顾本地 `Shift` 切中英与远端组合键；可打印键及 `Ctrl+Space`/`Ctrl+.`/`Shift+Space` 精准探测且仅以真正组合/字符/候选窗/模式切换消息判定消费并清理残留控制字符或重复 `WM_KEYDOWN`）；以统一三态 `KeyOwner::{Local, Remote(u16), Both(u16)}` 覆盖按下/连按/抬起全生命周期。
  - **高频滚动流畅度、防误撤权与抗 IDR/拥塞风暴根治**：1) 客户端 [client_pointer.rs](../../apps/debug-client/src/client_pointer.rs)/[client.rs](../../apps/debug-client/src/client.rs) 为聚焦滚轮与悬停滚轮均新增双轴增量求和的 1-in-flight 合并器 `PendingWheel`（首滚零延迟、精密触控板 120–240 Hz 微增量在途无损求和），[core.rs](../../apps/debug-client/src/core.rs) 将空闲 `Wheel` 归为非破坏性 `PendingInput::Hover`；2) 宿主机 [input.rs](../../crates/anyremote-windows-control/src/input.rs)/[window_stream.rs](../../apps/windows-host/src/window_stream.rs)/[attachment.rs](../../apps/windows-host/src/attachment.rs)/[runtime.rs](../../apps/windows-host/src/runtime.rs) 让空闲滚轮按真实几何/前景/未遮挡检验（忽略标题与提示条导致的非几何 `input_revision` 抖动，且注入前拒收不触发 `release_all`）、绕过每次滚动的 742 窗全量 `observe()` 扫描，并将 `WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` 穿透提示窗（如 Chrome/微信悬停提示）从 `InputController::set_targets` 授权集隔离（仍保留于视频合成），彻底消除提示窗闪现触发的断连级联与文本租约反复吊销；3) 宿主机 [media_ipc.rs](../../apps/windows-host/src/media_ipc.rs)/[media_process.rs](../../apps/windows-host/src/media_process.rs)/[media_worker.rs](../../apps/windows-host/src/media_worker.rs)/[media_stream.rs](../../apps/windows-host/src/media_stream.rs)/[monitor_media.rs](../../apps/windows-host/src/monitor_media.rs)/[window_stream.rs](../../apps/windows-host/src/window_stream.rs)/[runtime.rs](../../apps/windows-host/src/runtime.rs) 拆分轻量 `RefreshFrame`（补发 2–8 KB 增量帧推进静态窗 `mapping_id`）与重型 `Keyframe`（仅真解码丢链/重建时发 200–450 KB IDR），同步移除客户端 [core.rs](../../apps/debug-client/src/core.rs) 激活/点击/恢复时的冗余 `RequestKeyframe`；4) [encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs)/[codec.rs](../../crates/anyremote-windows-video/src/codec.rs)/[network.rs](../../apps/windows-host/src/network.rs)/[media_routes.rs](../../apps/windows-host/src/runtime/media_routes.rs) 将高分屏活跃码率校准为 `10..15 Mbps@1080p`、`16..24 Mbps` 上限（后台 `1.5..3.5 / 3..5.5 Mbps`）、VBV 缩至 `0.25s` 且 `MaxQP=36`，并接入基于 QUIC 实时 `rtt`/丢包/拥塞事件的 AIMD 自适应码率缩放 `AdaptiveRateController`（`35%..100%` 原地热调零 IDR），同时将活跃流水线升至 `ACTIVE_MAX_IN_FLIGHT=3`（客户端 [frame_queue.rs](../../apps/debug-client/src/frame_queue.rs) 同步 `CAPACITY=12` / `MAX_REORDER_LAG=3`）。

--- cdfe005 ---

197. [user] 实机试用 `708ea49` 反馈本次坚持较久、未再卡死，但退格键一开始有用、后来失效且大量键盘按键均不能用，并提供 `client (4).log`。[agent] 结合 `run-1798200304505`（5 分钟 9,204 帧零丢链零看门狗报警、无 `input_reset`）与 `client (4).log`（键盘彻底失效瞬间客户端仍保持 `sync=true foc=true fg=true geo=true`）彻底定位并根治四项导致原始键盘静默死锁的系统性缺陷：1) **焦点 `unobserved_held`/`blocked` 永久死锁**：[client.rs](../../apps/debug-client/src/client.rs) 在 `Event::Focus(true)` 扫描 `8..=254` 物理按键加入 `Keyboard.unobserved_held` 时未排除独立映射窗口中由 [viewer.rs](../../apps/debug-client/src/viewer.rs) 本地吞掉 `WM_KEYUP` 的 `VK_LWIN`/`VK_RWIN`（`0x5B`/`0x5C`）及 IME 协议键，用户一旦按 `Win+Space`（切输入法）或 `Win+Tab`/`Alt+Tab` 且焦点回到映射窗口时 `Win` 仍按下片刻，松键即被 `viewer.rs` 吞掉导致 `Keyboard.unobserved_held` 永久非空，后续所有原始键（退格/回车/方向/删除/快捷键/英文）在 [keyboard.rs](../../crates/anyremote-input/src/keyboard.rs) 被静默丢弃；且 [client_views.rs](../../apps/debug-client/src/client_views.rs) 在多个映射窗口间切换时未调用 `reconcile_released`、`Client::key()` 亦未在拒绝新按下前核对物理抬起状态，导致整套会话全部窗口一起失灵。现将 `Win`（独立映射窗口模式）与 IME 协议键从 `should_block_focus_held_vk` 排除，在 [lib.rs](../../crates/anyremote-input/src/lib.rs)/[input_state.rs](../../apps/debug-client/src/input_state.rs) 暴露只读 `has_blockers`/`blocker_counts`，并在 `Event::Focus(true)`、映射窗口切换及 `Client::key()` 收到非连按新键前以 `GetAsyncKeyState` 实时清理已物理松开的残留 blocker（仍按住的修饰键继续严格阻断）；2) **[viewer.rs](../../apps/debug-client/src/viewer.rs) 线程缓存 `GetKeyState(VK_LWIN/RWIN)` 过期吞键**：改用实时硬件状态 `GetAsyncKeyState` 判定 `win_down`，并在正常键按下时清除该键在 `swallowed_win_keys` 的残留；3) **[native_ime.rs](../../apps/debug-client/src/native_ime.rs) 残留 `composing` 自愈与 `preedit_empty` 误丢 `WM_CHAR`**：`character()` 仅在 `s.composing && !s.preedit_empty` 时屏蔽非 IME `WM_CHAR`，在 `WM_IME_ENDCOMPOSITION`/`IMN_CLOSECANDIDATE`/空预编辑转换上推进 `ime_output_seq`，并在 `dispatch()` 中为 `ActiveComposition` 探针检测“零同步/排队 IME 输出且 IMC `GCS_COMPSTR <= 0`”以自动清理 TSF/CUAS 漏发 `WM_IME_ENDCOMPOSITION` 造成的孤儿组合态；4) 在 `client_pipeline_snapshot` 与键阻塞/自愈路径补充 `kb(blk/unobs)` 与 `ime(comp/pe/phys)` 诊断字段。
198. [user] 补充两项此前可能遗漏的产品场景，并确认采纳对应设计与推进方案：1) 托盘图标双击（`WM_LBUTTONDBLCLK` → `TrayIconAction::DoubleClick`）与统一「用户主动激活意图（User-Initiated Activation Intent）」窗口映射规则（已映射则还原并聚焦；未映射且在短窗口期内由隐藏/最小化变为可见前台则自动映射并聚焦；纯远端自发后台弹窗仍不抢焦，供托盘点击/双击、托盘菜单点击及后续系统通知共享）；2) 远端系统通知（Toast/Notification）透传与双向点击激活/消除。[agent] 已在工作站以非打包 Win32 进程实测 WinRT `UserNotificationListener::Current().RequestAccessAsync()` 返回 `Allowed` 并成功读取实时 Toast 列表，确认无需 MSIX/Sparse Package 即可在宿主机交互会话侧实现监听。

--- d4367b5 ---

199. [user] 实机试用 `d4367b5` 后反馈三项输入/输入法问题并提供微信两张截图与 `client (5).log`：1) 右 Shift + 符号打不出；2) 微信里输入法输入第一个字母与第二个字母后候选框位置会变（并询问位置本身是否合理）；3) 回车间歇失效后又恢复、感觉不稳定。[agent] 结合 `run-1798201813126` 宿主机日志、`client (5).log` 与 Windows 11 全量 `MapVirtualKeyExW`/`SendInput` 实测锁定并根治三项根因：
  - **右 Shift（`0x36`）与 NumLock（`0x45`）`KF_EXTENDED` 误带导致整套键盘失步**：实测证实 Windows 11/Surface 键盘驱动常对右 Shift（Set-1 `0x36`）与 NumLock（`0x45`）的 `WM_KEYDOWN`/`WM_KEYUP` 置位 `KF_EXTENDED`（bit 24），但 `MapVirtualKeyExW(0xE036/0xE045, MAPVK_VSC_TO_VK_EX)` 返回 `0`、`SendInput(0x36, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY)` 静默无效；此前宿主机 [input.rs](../../crates/anyremote-windows-control/src/input.rs) 直接返回 `InvalidTarget("unmapped scan code")` 并吊销 `sync=false`（`client (5).log` 记录按右 Shift+`:`/`"` 或中文全角括号后立即进入 `sync=false kb=1/0`，连带导致随后的回车与所有按键全部失效直至重新点击窗口恢复）。现于 [keyboard.rs](../../crates/anyremote-input/src/keyboard.rs)（`RawKey::from_message` 对 `0x36` 清除 `extended`）、[native_ime.rs](../../apps/debug-client/src/native_ime.rs)（`key_tag` 与 `map_scan_code_to_vk` 归一化 `0x36`/`0x45`）及 [input.rs](../../crates/anyremote-windows-control/src/input.rs)（`map_key` 归一化 `0x36`/`0x45`、`keyboard_input`/`inject_key` 对 `0x36` 剔除 `KEYEVENTF_EXTENDEDKEY`）三层统一根治；并在 [core.rs](../../apps/debug-client/src/core.rs) 补齐 `input_rejected_invalidated` 诊断日志避免后续静默失步。
  - **孤儿组合态下 `Backspace`/`Enter`/`Escape` 不再受过期 `GCS_COMPSTR` 牵制**：[native_ime.rs](../../apps/debug-client/src/native_ime.rs) 的 `KeyProbe::ActiveComposition` 自愈判定拆出 `active_composition_consumed`，对在真实组合态下绝不可能静默无输出的 `Backspace`/`Enter`/`Escape`（`0x08`/`0x0D`/`0x1B`）在 `TranslateMessage` 零输出时直接自愈放行，不再查询易在 Win11 TSF/CUAS 残留脏数据的 `GCS_COMPSTR`（边界方向键仍保留 live IMC 检查）。
  - **微信候选框首字/次字跳动根治**：实测确认两张截图间候选框右移 `+13 px`、上跳 `-19 px`，精确对应宿主机 [agent.rs](../../crates/anyremote-windows-text/src/agent.rs) 在 `Operation::Update("s")` 后将选区折叠到 `TF_ANCHOR_END` 使微信（Qt6）`GetTextExt` 返回退化 1px 矩形 `[709, 1597, 713, 1598]`（较初始 `[696, 1596, 713, 1616]` 右移 13px 且底边上缩 18px），以及客户端 [native_ime.rs](../../apps/debug-client/src/native_ime.rs) 在活跃组合期内盲目覆盖 `state.placement`。现于客户端 `resolve_document_placement` 在同编辑器非空组合期锁定起始锚点（提交/清空预编辑后即时解锁更新），并在宿主机 `agent.rs` 活跃组合期优先读取组合范围及其 `TF_ANCHOR_START` 且拒收 `<4 px` 退化高度；同时确认微信基础纵坐标偏低（初始 `top=1596` 低于可见绿色光标 `1549..1585`）源自微信自身 Qt6 TSF `GetTextExt` 报告口径（Terminal/Antigravity/Notepad 均贴合真实行高），保持纯通用实现不做应用硬编码补偿。

--- fad5547 ---

200. [agent] 落地已确认的托盘双击 + 统一「用户主动激活意图」窗口映射规则与远端系统通知（Toast）双向映射：
  - **协议与身份对齐**：[protocol.rs](../../crates/anyremote-session/src/protocol.rs) 为 `TrayIconAction` 新增 `DoubleClick`、为 `TrayIconInfo` 补齐与 `WindowInfo::app_group_id` 同源的 `app_group_id`；新增 `Welcome.notifications`、`SystemNotification`、`Command::{SetNotificationWatch, ActivateNotification, DismissNotification}` 及 `ServerEvent::{NotificationWatchSet, NotificationPosted, NotificationRemoved, NotificationActivated, NotificationDismissed}`（诊断日志脱敏仅记 `notification_id`/`app_name`/`has_icon`）。
  - **托盘双击与统一主动激活规则**：客户端 [tray_bridge.rs](../../apps/desktop/src-tauri/src/tray_bridge.rs) 实现 `TrayClickStateMachine` + `WM_TIMER`（`GetDoubleClickTime().clamp(180, 260)` ms）区分单击与双击（`WM_LBUTTONDBLCLK` 立即派发 `DoubleClick` 并抑制紧随其后的第二次 `WM_LBUTTONUP` 防误切换；右键 `ContextClick` 0ms 直发）；宿主机 [tray.rs](../../apps/windows-host/src/tray.rs) 以真实 `Shell_TrayWnd` 双击物理 `SendInput` 执行 `DoubleClick` 并填充 `app_group_id`。客户端新增统一策略模块 [activation.rs](../../apps/desktop/src-tauri/src/remote/activation.rs) 并在 [remote.rs](../../apps/desktop/src-tauri/src/remote.rs) 统一服务于托盘单击/双击、托盘右键菜单关闭后的后续窗口打开以及通知点击：已映射窗口还原/聚焦，未映射窗口在短意图窗口期内新出现/还原/升至前台时自动映射并聚焦（并在 180ms 后为已在前台但被本地窗遮挡的同应用窗口兜底抬前），无意图时远端自发后台弹窗保持不抢焦。
  - **远端系统通知双向映射**：宿主机新增 [notifications.rs](../../apps/windows-host/src/notifications.rs)（独立 MTA 线程监听 WinRT `UserNotificationListener` + `NotificationChanged` 事件驱动与 2.5s 安全对账，首次开启记录已有 Action Center 基线不洪泛历史通知，过滤 `AnyRemote.*` 自环，缓存 64×64 应用 Logo PNG），在 [runtime.rs](../../apps/windows-host/src/runtime.rs) 实现点击通知三层激活（优先还原/聚焦同 `app_group_id`/`app_name` 活体窗口并直返 `window_id` → 打包应用走 [applications.rs](../../apps/windows-host/src/applications.rs) `activate_aumid` → 缩入托盘的 Win32 应用匹配托盘图标点击）并同步移除远端通知；客户端通过 [core.rs](../../apps/debug-client/src/core.rs)/[lifecycle.rs](../../apps/debug-client/src/core/lifecycle.rs)/[embedded.rs](../../apps/debug-client/src/embedded.rs)/[client.rs](../../apps/debug-client/src/client.rs) 桥接至新增的原生 Toast 桥 [notification_bridge.rs](../../apps/desktop/src-tauri/src/notification_bridge.rs)（自动注册 `HKCU\Software\Classes\AppUserModelId\AnyRemote.Desktop`，支持带源应用图标与归属来源的原生 Windows 11 Toast、点击回传激活并映射目标窗、仅用户主动 `UserCanceled` 才反向消除远端通知，以及远端已读/断连/进全屏桌面/客户端退出时的自动清理）。

--- 4cb0b47 ---

201. [user] 实机试用 `4cb0b47` 后反馈四项问题并提供截图与 `client (6).log`：1) 将拖出的标签页拖回原窗口尚未松手时再次卡死（要求定位确切根因并用测试验证，不能盲打补丁）；2) QQ 音乐窗口额外套了一层系统标题栏；3) 音频频繁卡顿，并决定切回 Opus 编码；4) 询问在帧未消化完跳过的设计下为何仍看到画面像排队回放一样的延迟。[agent] 结合宿主机 `run-1798206026333\logs\host.stderr.log` 与客户端 `client (6).log` 毫秒级双端对账，完整验证并落地四项通用根治：
  - **拖出窗口合并回兄弟窗时的指针清理永久死锁（先写失败复现测试、后修复验证通过）**：双端日志精确吻合——整个 10 分钟运行期零视频/解码/看门狗停顿，卡死精确发生在被拖拽的 Chrome 拆出窗口（`att=6`, `hwnd=13637858`, `pid=22620`, `tid=159784`）在左键按住期间并回主窗（`att=1`, `hwnd=12258672`, 同 `pid`/`tid`）并被 Chrome 销毁、鼠标捕获移交至同线程主窗的瞬间；旧 [window.rs](../../crates/anyremote-windows-control/src/window.rs) 的 `capture_for_cleanup()` 与 `cancel_capture()` 一见源 HWND 失效（`original_ended()`）即直接返回 `Ok(None)`/`Ok(())`，漏发 `WM_CANCELMODE`，导致 [input.rs](../../crates/anyremote-windows-control/src/input.rs) `cancel_pointer()` 每次读到 `gui_info(0).hwndCapture != NULL` 便在发送 `SendInput(MOUSEEVENTF_LEFTUP)` 之前直接返 `Err(Error::CleanupPending)`，形成循环死锁（`lease` 永久卡死在 `LeaseState::Releasing { attachment: 6 }`、`active=None`、`vp_busy=true`，客户端 72 秒内连续收到 21 次 `viewport cleanup or configuration is pending`）。现于 `window.rs` 新增 `Lease::process_alive()`、`owns_cleanup_thread_window()`/`owns_cleanup_thread_capture()` 与一次性 `PostMessageW(VK_ESCAPE)` 兜底（若 `WM_CANCELMODE` 被同步吞掉而未释捕获），令源 HWND 虽毁但保留进程句柄仍存活的租约继续定位并取消同进程同线程同桌面兄弟窗捕获（同时完整保持已退出进程防句柄复用安全测试）；同步更新 `input.rs` `cancel_pointer()` 与 [parallel_views.rs](../../apps/windows-host/src/runtime/parallel_views.rs) `select_view()`（在 `active.is_none() && LeaseState::Releasing` 时先 `poll_cleanup(true)` 再检查 `viewport.busy()`）；补齐两项原生 Win32 回归测试。
  - **DPI-Unaware 自绘标题栏窗口误套双层标题栏根治（含 QQ 音乐）**：[window_frame.rs](../../apps/windows-host/src/window_frame.rs) 此前将所有 `snapshot.dpi != monitor_dpi` 窗口直接判为 `None`，导致高分屏位图缩放的 DPI-Unaware 自绘窗（`WS_CAPTION`、`menu == 0`、`client.top == window.top`，如 QQ 音乐 `96 DPI` 跑在 `192 DPI` 屏）被客户端回退套上一层系统标题栏。现放行 `style & WS_CAPTION != WS_CAPTION` 与 `menu == 0 && client.top == window.top` 在 DPI 不等时直接判为 `system_caption: false`（非零顶部边距的混 DPI 窗继续保守返回 `None`），并增补 [window_frame_tests.rs](../../apps/windows-host/src/window_frame_tests.rs) 回归测试。
  - **音频切回 192 kbps CBR Opus + PLC + 采集线程无锁直发 + WASAPI 抖动缓冲加宽**：复核确认早期 Opus 杂音根因是 `bf67603` 之前 WASAPI Process Loopback `device_position == 0` 触发每秒 100 次 `reset_state()`（`bf67603` 已修好但同期切去了 PCM），且旧解码器遇单包丢包未做 PLC。现将 [audio.rs](../../crates/anyremote-session/src/audio.rs) `OPUS_BYTES` 调为 `240`（192 kbps CBR / 10ms，单 UDP 包 260 B），[codec.rs](../../apps/windows-audio-render/src/codec.rs) 启用 192 kbps CBR 编码与 1–2 包 Opus PLC（仅 `discontinuity` 或丢包 `>2` 才重置）；[playback.rs](../../apps/debug-client/src/playback.rs) 恢复优先协商 `AudioProfile::Opus10` 并加宽 `MAX_REORDER_PACKETS = 8`；[native.rs](../../apps/windows-audio-render/src/native.rs)/[queue.rs](../../apps/windows-audio-render/src/queue.rs) 将渲染端缓冲加宽至 `150ms` 缓冲 / `50ms` 预缓冲 / `80ms` 目标水位 / `240ms` 队列；宿主机 [audio.rs](../../apps/windows-host/src/audio.rs)/[runtime/audio.rs](../../apps/windows-host/src/runtime/audio.rs)/[network.rs](../../apps/windows-host/src/network.rs) 调整 `PACKET_AGE = 300ms` / `mpsc(48)`，并在 `AppAudioStarted` 入队后经 `admit_direct()` 严格 FIFO 冲刷预存帧并切换至 WASAPI 采集线程无锁直发 `client.audio`，使音频彻底绕开 `Runtime` 主线程调度抖动。
  - **视频零排队追帧（新 IDR 顶替 + 批量连续解码仅呈最新帧 + 拥塞感知 `max_in_flight`）**：消除客户端按帧顺序逐一送显导致的“排队回放”体感——[frame_queue.rs](../../apps/debug-client/src/frame_queue.rs) 在新 IDR 抵达时直接清空更旧待解码帧并置 `reset_decoder`，新增 `drain_matching()`；[decode_worker.rs](../../apps/debug-client/src/decode_worker.rs) 与 [video_view.rs](../../apps/debug-client/src/video_view.rs) 新增 `submit_batch()` 在 MTA 解码线程内连续解完积压突发帧以保持 H.264 参考链完整，但仅将最后一帧最新画面回传 GUI 供 `DirectComposition::Commit()`；宿主机 [media_delivery.rs](../../apps/windows-host/src/media_delivery.rs)/[media_stream.rs](../../apps/windows-host/src/media_stream.rs)/[monitor_media.rs](../../apps/windows-host/src/monitor_media.rs) 根据 `AdaptiveRateController` 的 `rate_scale_pct` 动态收紧活跃在途上限（`<=60%` 限 `1`、`<90%` 限 `2`、`>=90%` 限 `3`，后台恒为 `1`）。

--- fde9b4a ---

202. [user] 实机试用 `fde9b4a` 后反馈未再卡死，但存在四项体验问题并提供实时日志 `client (7).log`（授权从第一性原理自查并直接修复）：1) 切到浏览器尤其一开始很卡、怀疑传输层有大问题；2) 拖出标签并回原窗仍未松手即并入，且后面多次拖标签拖不出来（疑似叠加触摸板双击拖拽）；3) 弹出通知后输入法短暂变成英文且一段时间无法用 Shift 切回中文（第二次通知未触发）。[agent] 对照宿主机 `run-1798209025158\logs\host.stderr.log` 与客户端 `client (7).log` 锁定并按第一性原理根治五项根因：
  - **QUIC 传输层防 Bufferbloat + Opus 迁移 QUIC Datagram + 切窗改轻量增量帧**：证实此前 [transport.rs](../../crates/anyremote-session/src/transport.rs) 启用 `quinn` 实验性 BBRv1 + `16 MiB` 窗口导致 Tailscale 下 `cwnd` 膨胀至 `14.15 MB`、`rtt` 飙至 `729 ms`，叠加 [parallel_views.rs](../../apps/windows-host/src/runtime/parallel_views.rs)（与 [viewport.rs](../../apps/windows-host/src/runtime/viewport.rs)）每次切窗仍强制发巨型 IDR，引起切回 Chrome 开头连续 4 帧 2 秒超时雪崩；同时 10ms 260B Opus 走可靠单向流触发 448 次 `RESET_STREAM(1)`（尽管客户端收齐 `3365/3367` 包）。现改用 RFC 8312 `CubicConfig`（`initial_window=256 KiB`）、收紧 `send_window=2 MiB`/`stream_receive_window=1 MiB`/`receive_window=4 MiB`、开启 RFC 9221 QUIC Unreliable Datagram（`256 KiB`/`64 KiB`）；[audio.rs](../../crates/anyremote-session/src/audio.rs)/[media_io.rs](../../crates/anyremote-session/src/transport/media_io.rs)/[network.rs](../../apps/windows-host/src/network.rs) 优先通过 `AudioSender::try_send_datagram` 零建流零重置直发 Opus 帧并在 `MediaReceiver::next_packet` 高优接收（PCM 或旧对端无感回退 uni-stream）；切窗改用 `refresh_frame()` 发轻量增量 P 帧；`AdaptiveRateController` 增加 30 秒滚动 `min_rtt` 排队延迟检测（`>=45ms`）、视频发送超时即时降码率及仅在有在途视频帧时触发的 250ms 采样。
  - **消除点击/文本 `StateChanged` 竞态与修复 `RecentClientHit` 误吞自定义顶栏标签拖拽**：证实两次拖标签失败因 `TrackedWindow::snapshot()` 被悬停提示条单次 WinEvent 触发 `Error::StateChanged` 直接拒收，且 [client_pointer.rs](../../apps/debug-client/src/client_pointer.rs)/[hit_test.rs](../../apps/debug-client/src/hit_test.rs) 的 `RecentClientHit` 在点击/双击自定义标题栏标签后 550ms 内绕过 `WindowHitTest` 导致 `PointerRoute::Source`/`observe_drag` 未武装，且 `8 px` 硬编码容差在 200% DPI Surface 上仅 4 逻辑像素。现于 [window.rs](../../crates/anyremote-windows-control/src/window.rs) 新增 `snapshot_settled()`（对瞬态 `StateChanged` 最多重试 3 次）并接入 [input.rs](../../crates/anyremote-windows-control/src/input.rs)（`validate_hover_window`/`pointer_geometry`/`wheel_geometry`）、[hit_test.rs](../../apps/windows-host/src/runtime/hit_test.rs)、[text_integration.rs](../../apps/windows-host/src/runtime/text_integration.rs) 与 [text.rs](../../apps/windows-host/src/text.rs)；客户端 `RecentClientHit` 改为按 DPI 缩放容差（`8` 逻辑像素）并对自定义无系统标题栏顶部 `72 DIP` 标签/标题带禁用快捷绕行，确保点击或触摸板双击拖拽标签始终武装 `SourceDrag`。
  - **修复通知弹出后输入法变英文且 `Shift` 无法切回中文**：锁定双根因——1) [native_ime.rs](../../apps/debug-client/src/native_ime.rs) `classify_key_outside_composition` 仅对包装为 `VK_PROCESSKEY` 的修饰键走 `TranslateAndRemote`，一旦微软拼音/微信输入法进入英文态下发原生 `VK_SHIFT`，客户端跳过 `TranslateMessage` 与 `DefWindowProcW`，导致 `Shift` 彻底无法到达本地 IME；2) 通知引发的瞬态 `text command rejected: Busy` 导致 [ime.rs](../../apps/debug-client/src/ime.rs) 重试期间 `native_ime::sync` 立即 `ImmAssociateContext(hwnd, NULL)` 将窗口打回英文态，且 `Apply` 收到 `Err(Busy)` 直接 `stop_editing()` 锁死租约。现将修饰/锁键一律走 `TranslateAndRemote`；新增 `Ime::is_opening_or_retrying()` 与 `native_ime::sync_with_policy(..., keep_ime_attached)` 在瞬态开窗重试期保持 HIMC 绑定；`Apply` 收到零副作用 `Err(Busy/StaleContext/FocusLost/Cancelled)` 时清本地未落盘编辑或退避重开而不锁死租约。
  - **Win32 KnownFolder-GUID 路径型通知 AUMID 激活兜底**：针对日志发现的 `{1AC14E77-...}\WindowsPowerShell\v1.0\powershell.exe` 触发 `ActivateApplication` `0x80070057`，在 [runtime.rs](../../apps/windows-host/src/runtime.rs) `activate_notification_source` 新增 `known_folder_aumid_exe_name` 与 `process_exe_filename` 优先按进程可执行文件名匹配活体窗口，且不再对未注册的 `{GUID}\...\*.exe` 路径无效调用 `activate_aumid`。

--- 374af20 ---

203. [user] 实机试用 `374af20` 后反馈三项体验问题并同步 `client (9).log`：1) Chrome 拖拽标签仍有问题；2) QQ 音乐托盘图标右键菜单点击外部想关闭时未关闭，反而移到了点击区域；3) QQ 音乐点击窗口自绘关闭后客户端窗口未关闭，第一次关闭后点开界面卡住，第二次关闭后点任务栏图标会自动再最小化。[agent] 结合宿主机 `run-1798211017428\logs\host.stderr.log`、`client (9).log` 与本机活体 `QQMusic` HWND 探测确认 `374af20` 传输/音频/输入法 25 分钟零丢包稳定（`a_drop=0/119,052`、`rst=3/0`、`rtt=6–35ms`），并按纯通用 Win32 第一性原理定位并根治三项主问题及全量回归暴露出的三处历史隐患：
  - **自定义托盘弹窗点击外部未关闭且重吸收移位根治**：证实 QQ 音乐托盘菜单是自定义 DUI 弹窗 `TXGuiFoundation`/`TXMenuWindow`（`WS_POPUP | WS_EX_TOOLWINDOW`, `owner=0`），忽略 `WM_CANCELMODE`/`VK_ESCAPE` 且仅在失焦（`WM_ACTIVATE(WA_INACTIVE)`）时关闭；旧 [runtime.rs](../../apps/windows-host/src/runtime.rs) `dismiss_transient_popup` 未将前台焦点移离弹窗线程且立刻移除 `transient_popups`，致 [family.rs](../../apps/windows-host/src/family.rs) 将仍在前台的菜单重吸收进主窗家族、随后 `Activate(主窗)` 选回菜单重激活并合成绘入主窗。现于 `dismiss_transient_popup` 在弹窗或其线程持前台时主动 `AllowSetForegroundWindow(ASFW_ANY)` + `SetForegroundWindow` 切至中性 Shell 窗（`GetShellWindow`/`Shell_TrayWnd`，前台未移离或非激活弹窗补发 `PostMessageW(WM_ACTIVATE, WA_INACTIVE)`）；[family.rs](../../apps/windows-host/src/family.rs) 维护 `dismissed_transient_popups` 防止已发关闭的弹窗在异步隐藏前被父窗重吸收；客户端 [client_views.rs](../../apps/debug-client/src/client_views.rs) 修复 `reconcile_views` 与 parked `Focus(false)` 对 `transient_popup` 的失焦关窗，[client_pointer.rs](../../apps/debug-client/src/client_pointer.rs) 跳过无边框托盘菜单的 `WindowHitTest`。
  - **同线程兄弟窗合并拖拽延迟退役接力、`SelectView` 观测竞态重试与拆出后稳定接焦**：针对 Chrome 拖回单标签窗并入主窗时未松手即销毁源 HWND 并移交 `SetCapture` 给同线程主窗，旧宿主机直接 `retire_unsolicited` 提前合成 `LEFTUP`，现于 [input.rs](../../crates/anyremote-windows-control/src/input.rs) 令源 HWND 已关但保留 OS 进程句柄存活且同线程兄弟顶层窗持前台/捕获时保持 `ThreadDragOwner::SiblingActive` 继续屏幕坐标移动与物理松手；[attachment.rs](../../apps/windows-host/src/attachment.rs)/[runtime.rs](../../apps/windows-host/src/runtime.rs)/[source_drag.rs](../../apps/windows-host/src/runtime/source_drag.rs) 新增 `DeferredCloseRetirement` 延迟 `SourceClosed`/`WindowClosed`/`AppClosed` 直至物理松手或兄弟捕获结束，并在合并期发送 `WindowChanged(visible=false)` 让客户端 [viewer.rs](../../apps/debug-client/src/viewer.rs) 通过 `SetWindowRgn` 空区域透明露出下方兄弟窗 60 FPS 实时标签栏同时保活本地 `SetCapture`；宿主机 `require_observed()` 在 `window_revision_advanced()` 时有界重试 3 次，客户端 [client.rs](../../apps/debug-client/src/client.rs)/[client_views.rs](../../apps/debug-client/src/client_views.rs) 为原生 `SelectView` 增加最多 2 次 `StaleGeometry` 重试，并以 `ViewSlot::focus_after_drag` 确保拆出标签释放后稳定接管焦点。
  - **隐藏且最小化（`WS_MINIMIZE` 无 `WS_VISIBLE`）窗口关闭到托盘退役根治**：活体探测证实 QQ 音乐点击自绘关闭后同时置位 `WS_MINIMIZE` 并清除 `WS_VISIBLE`（`vis=False, iconic=True`），而 Windows 正常任务栏最小化窗始终保留 `WS_VISIBLE`；旧 [family.rs](../../apps/windows-host/src/family.rs) 与 [runtime.rs](../../apps/windows-host/src/runtime.rs) 以 `!visible && !minimized` 判隐藏致托管窗未退役、客户端恢复时撞上 [window_mode/native.rs](../../apps/windows-host/src/runtime/window_mode/native.rs) `current.visible` 校验失败并自动再最小化。现于 `family.rs`/`runtime.rs`/`window_mode.rs` 统一按 `!visible` 判隐藏并清理已可见 `hidden_seeds`。
  - **顺带修复全量回归暴露出的三处宿主机既有缺陷**：1) [runtime.rs](../../apps/windows-host/src/runtime.rs) `disconnect()` 保留防重复断连守卫但将 `self.clients.remove(&connection)` 移回 `cancel_held_moves()` 之后，恢复断连前挂起移动取消回执投递；2) [desktop_access.rs](../../apps/windows-host/src/runtime/desktop_access.rs) 拆分 `desktop_ready_revision` 与 `desktop_ready_announced`（统一由 `announced_ready_revision()` 门控），既在 `observation_recovery` 期间扣留 `InputDesktopReady`，又不再将 `desktop_ready_revision` 重置为 `None` 避免后续 `observe()` 误以 `desktop_grant=None` 冲掉桌面窗目录；3) [executable.rs](../../apps/windows-host/src/window_icon/executable.rs) 仅在 `extract_file` 确认 PE 含内嵌图标资源但 `rasterize` 失败时才回退 `IShellItemImageFactory`，防止无图标资源的可执行文件在 COM 已初始化线程上误返系统合成默认图标。

--- 5f5b57e ---

204. [user] 实机试用 `5f5b57e` 后提出五项需求与方向确认：1) Chrome 拖拽标签页拖回问题尚未解决，明确要求从跨窗口语义化拖拽架构出发彻底重构而非打补丁；2) 整体流畅度相比同网络环境 Windows RDP 仍有差距，要求从第一性原理全面优化；3) 落地预研的任务栏窗口预览媒体控制按钮并选定方案 B（零注入纯 WinRT SMTC 事件驱动）；4) 支持自动映射独立弹出层（如 1Password、Monoid SSH Agent 右下角弹出层等）；5) 远端浏览器全屏视频时客户端未全屏仍露出任务栏，要求一并修复（任务栏图标区分方式暂缓）。[agent] 分五条主线按纯通用 Win32/WinRT 第一性原理一次落地并通过全仓回归与严格 Clippy 检查：
  - **跨窗口语义化拖拽架构重构（取代 `5f5b57e` 的延迟退役与假目录补丁）**：在 [protocol.rs](../../crates/anyremote-session/src/protocol.rs) 与 [state.rs](../../crates/anyremote-session/src/state.rs) 引入会话级拖拽租约（`AttachmentRetired.retained_press`、`SessionState::{detach_retaining_gesture, require_gesture_control}`）；[window.rs](../../crates/anyremote-windows-control/src/window.rs) 与 [input.rs](../../crates/anyremote-windows-control/src/input.rs) 修复 `WM_DESTROY` 竞态、支持源窗刚关闭瞬态空前景过渡至 `SiblingPending` 及死源同线程兄弟捕获校验；宿主机 [attachment.rs](../../apps/windows-host/src/attachment.rs)/[runtime.rs](../../apps/windows-host/src/runtime.rs)/[source_drag.rs](../../apps/windows-host/src/runtime/source_drag.rs)/[media_routes.rs](../../apps/windows-host/src/runtime/media_routes.rs) 移除 `DeferredCloseRetirement`，改为在源窗销毁瞬间立即退役旧视图流与目录条目并转交独立 `RetainedDrag` 租约，提供分段连续跨窗坐标并将活跃拖拽兄弟窗视频动态提速至 60 FPS；客户端 [core.rs](../../apps/debug-client/src/core.rs)/[viewer.rs](../../apps/debug-client/src/viewer.rs)/[client_views.rs](../../apps/debug-client/src/client_views.rs)/[client_pointer.rs](../../apps/debug-client/src/client_pointer.rs) 实现 `RetainedGestureLease` + 透明捕获载体（`capture_carrier`）+ 释放后稳定交焦（`promote_post_drag_focus`）。
  - **全链路端到端流畅度优化（对标同网络 Windows RDP）**：1) 传输与码率：[transport.rs](../../crates/anyremote-session/src/transport.rs) 配置 QUIC `AckFrequencyConfig(threshold=2, max_ack_delay=5ms)`；[network.rs](../../apps/windows-host/src/network.rs)/[media_process.rs](../../apps/windows-host/src/media_process.rs)/[media_delivery.rs](../../apps/windows-host/src/media_delivery.rs)/[encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs) 修复 `AdaptiveRateController` 局域网正常抖动锁底与空闲回升缓慢、修复丢失的 `SetBitrateScale` IPC 写入、提升 `ACTIVE_MAX_IN_FLIGHT=5` 并将高分屏活跃码率调至 `28/42 Mbps`；2) 回环 RDP 虚拟屏：[client.rs](../../apps/windows-host/src/loopback_rdp/client.rs) 与 [rdpgfx.rs](../../apps/windows-host/src/loopback_rdp/rdpgfx.rs) 将 `GFX_PACED_ACK_DELAY` 由 `200ms` 降至 `33ms`（匹配 ~30fps）并引入编译期 O(1) 9-bit ZGFX Huffman 查表加速；3) 客户端输入与呈现：[client_pointer.rs](../../apps/debug-client/src/client_pointer.rs) 将滚轮/悬停/聚焦移动升级为 120 Hz 流水线 `StreamInputLane`（`MAX_STREAM_INPUT_IN_FLIGHT=8`、`8ms` 合并）；[codec.rs](../../crates/anyremote-windows-video/src/codec.rs)/[stream.rs](../../crates/anyremote-windows-video/src/stream.rs) 补充 H.264 `MFSampleExtension_CleanPoint`/`Discontinuity` 与 `Decoder::decode_discard`（客户端 [decode_worker.rs](../../apps/debug-client/src/decode_worker.rs) 对突发积压前 `N-1` 帧只推进参考链零纹理拷贝）；[presenter.rs](../../apps/debug-client/src/presenter.rs) 启用低延迟 waitable/tearing `SwapChain`。
  - **SMTC 任务栏缩略图媒体控制按钮（方案 B）**：[protocol.rs](../../crates/anyremote-session/src/protocol.rs) 扩展 `Welcome.media_controls`、`WindowMediaControls`、`MediaControlAction` 及双向订阅/调用指令；宿主机新增独立 MTA WinRT 事件驱动工作线程 [media_controls.rs](../../apps/windows-host/src/media_controls.rs)（监听 `SessionsChanged` + `PlaybackInfoChanged`，零轮询零注入，按任务栏分组与可执行文件名通用匹配授权窗口）；客户端 [core.rs](../../apps/debug-client/src/core.rs)/[mapped_shell_assets.rs](../../apps/desktop/src-tauri/src/mapped_shell_assets.rs)/[shell.rs](../../apps/desktop/src-tauri/src/shell.rs)/[remote.rs](../../apps/desktop/src-tauri/src/remote.rs) 复用共享按钮图标对有活跃媒体的映射窗口懒加载 `ITaskbarList3::ThumbBarAddButtons`（上一曲/播放暂停/下一曲）并经 `WM_COMMAND / THBN_CLICKED` 反向控制远端。
  - **独立交互弹出层通用自动映射（零应用硬编码）**：基于活体 Win32 属性探测（Monoid SSH Agent 为 `WS_EX_TOPMOST | WS_EX_NOACTIVATE`、`360×141`；1Password 弹窗为无主 `WS_POPUP | WS_EX_TOOLWINDOW`），在 [protocol.rs](../../crates/anyremote-session/src/protocol.rs) 为 `WindowInfo` 增加 `floating_overlay` 与 `no_activate`；宿主机 [desktop_windows.rs](../../apps/windows-host/src/native/desktop_windows.rs) 新增 `is_standalone_interactive_overlay`（过滤点击穿透 `WS_EX_TRANSPARENT`、小尺寸助手垫片及同线程存在可见普通根窗的弹窗）、[runtime.rs](../../apps/windows-host/src/runtime.rs)/[viewport.rs](../../apps/windows-host/src/runtime/viewport.rs) 对 `floating_overlay` 保留原位尺寸且对 `no_activate` 浮层 0ms 响应 `Activate`、[input.rs](../../crates/anyremote-windows-control/src/input.rs) 放行显式授权 `WS_EX_NOACTIVATE` 浮层的指针移动/点击/滚轮同时保持 `WindowFromPoint` 与键盘前台隔离；客户端 [related_windows.rs](../../apps/debug-client/src/related_windows.rs) 基线去重后仅自动映射新弹出浮层并支持跨分辨率边角/居中投影定位，[viewer.rs](../../apps/debug-client/src/viewer.rs)/[client_views.rs](../../apps/debug-client/src/client_views.rs)/[input_state.rs](../../apps/debug-client/src/input_state.rs)/[remote.rs](../../apps/desktop/src-tauri/src/remote.rs) 以置顶无任务栏窗体呈现（`no_activate` 不抢焦且点击直接完成 `BeginClick→Move→UP`，可激活弹窗自动聚焦）。
  - **远端无边框全屏覆写客户端任务栏**：[protocol.rs](../../crates/anyremote-session/src/protocol.rs) 新增 `WindowInfo.fullscreen`；宿主机 [native.rs](../../apps/windows-host/src/native.rs) `classify_monitor_fullscreen` 与 [family.rs](../../apps/windows-host/src/family.rs) 基于 `rcMonitor`/`rcWork`、`maximized` 与 `WS_CAPTION` 精确识别远端真无边框全屏（严格区分于普通最大化，含自动隐藏任务栏/虚拟副屏场景），并在 [viewport.rs](../../apps/windows-host/src/runtime/viewport.rs) 暂停对全屏源窗强行回缩；客户端 [viewer_fullscreen.rs](../../apps/debug-client/src/viewer_fullscreen.rs)/[viewer_frame.rs](../../apps/debug-client/src/viewer_frame.rs)/[viewer_mode.rs](../../apps/debug-client/src/viewer_mode.rs)/[viewer.rs](../../apps/debug-client/src/viewer.rs)/[client.rs](../../apps/debug-client/src/client.rs) 在进入全屏时保存原边框/矩形/最大化态并切换为铺满本地 `rcMonitor` 的 `WS_POPUP` 让 Windows Shell 自动隐藏任务栏，退出全屏时原样恢复并继续正常视口同步。

--- a048499 ---

205. [user] 实机试用 `a048499` 时遇到映射的 Antigravity 窗口在使用过程中无故消失两次并同步客户端日志 `client (10).log`。[agent] 双端日志（宿主机 `run-1798257098600\logs\host.stderr.log` 与 `client (10).log`）锁定并根治由 `a048499` 将 `ACTIVE_MAX_IN_FLIGHT` 提至 `5` 后下游多段硬编码容量未联动引发的全链路失配：1) **直接根因（致 Antigravity 连续 3 次退役消失）**：[media_process.rs](../../apps/windows-host/src/media_process.rs) 仍硬编码 `FRAME_CAPACITY=4 < ACTIVE_MAX_IN_FLIGHT(5)` 与 `NOTICE_CAPACITY=32`，活跃 60fps 突发 5 帧在途（`send=5/5`）叠加交错 `Busy/Encoding/Encoded/Frame/Written` 通知立即触发 `"media worker event queue overflow"` 并终止媒体子进程、退役该映射窗；2) **客户端误判丢帧**：[frame_queue.rs](../../apps/debug-client/src/frame_queue.rs) 仍硬编码 `MAX_REORDER_LAG=3 < 5` 与 `CAPACITY=12`，致 5 条并发 QUIC 视频流正常乱序完成时在零丢包（`v_fail=0, rst=0/0`）下连续触发 7 次误丢帧并请求关键帧；3) **中转通道与流池窄颈**：[network.rs](../../apps/windows-host/src/network.rs) `client.media` 仅 `mpsc(4)`、[transport.rs](../../crates/anyremote-session/src/transport.rs) `VIDEO_STREAMS=8` 且 [media_worker.rs](../../apps/windows-host/src/media_worker.rs)/`media_process.rs` `COMMAND_CAPACITY=16`。现将 [media.rs](../../crates/anyremote-session/src/media.rs) 的 `MAX_ACTIVE_VIDEO_IN_FLIGHT = 5` 作为跨仓单一事实来源，所有上下游上限（`FRAME_CAPACITY=12`、`NOTICE_CAPACITY=128`、共享 [media_ipc.rs](../../apps/windows-host/src/media_ipc.rs) `COMMAND_CAPACITY=32`、`VIDEO_DELIVERY_CHANNEL_CAPACITY=21`、`VIDEO_STREAMS=16`、客户端 `MAX_REORDER_LAG=6` 与 `CAPACITY=16`）全部由其派生并加编译期 `const assert!` 与单元测试（覆盖全突发交错通知不溢出与 5 帧全逆序零丢包重排）。

--- 529134b ---

206. [user] 实机试用 `529134b` 后确认 Antigravity 未再消失，提出五项事项：1) 记录 Windows 音画同步缓冲协调长期方案备用；2) 修复当前音频仍会偶发“卡一下”的问题；3) 为被完全遮挡的多窗口维持极小视频码率限制；4) 让 AnyRemote 任务栏常驻方便通过任务栏预览窗口直接映射远端应用；5) 安排子代理继续深挖传输与视频优化潜力，并尝试为 ARM64 Surface 交叉编译原生客户端。[agent] 完成前四项全链路落地并记录长期方案与优化路线：
  - **音画同步长期方案备忘（`A/V Sync`）**：Windows 无全局 DWM 延迟整窗机制，原生通过 WASAPI `IAudioClock`/`GetStreamLatency` 暴露延迟让播放器只延后 `<video>` 而不拖慢 UI 交互；长期演进路线为：1) 客户端自适应抖动缓冲 + 微变速重采样（本轮已落地）；2) 宿主机侧虚拟音频驱动（如 SysVAD）将网络 RTT/2 + 客户端抖动缓冲上报给 Windows 音频引擎，实现蓝牙耳机式“视频自动对齐、交互 0ms 响应”；3) 纯用户态可选窗口级观影 QPC 呈现偏移（仅在全屏/观影窗启用）。
  - **客户端音频偶发卡顿三根因根治**：日志证实宿主机零丢包（`a_tx=56769, a_drop=0`），但 Wi-Fi/Tailscale 存在 0.31% UDP 丢包（`lost=2448, cong=180`）。1) [playback.rs](../../apps/debug-client/src/playback.rs) `AudioReorder` 此前沿用旧可靠流 `MAX_REORDER_PACKETS=8`（80ms），每丢 1 个永不重传的 Opus Datagram 即锁死 80ms 掏空 50ms WASAPI 缓冲，现按 profile 拆分为 `Opus10 = 2`（20ms）/ `Pcm = 8` 并统计 `reorder_skips`；2) 新增 [adaptive.rs](../../apps/windows-audio-render/src/adaptive.rs) 与更新 [queue.rs](../../apps/windows-audio-render/src/queue.rs)（320ms）/[native.rs](../../apps/windows-audio-render/src/native.rs)（WASAPI 40ms 硬件环 + 自适应 60–160ms 总缓冲），通过 ±0.8% 无感线性微重采样自动抵消晶振漂移并在低水位/近空前无声回血，消除欠载后永久卡在 0–10ms 刀尖的死循环，且基于尾静音过滤区分正常暂停与真欠载，真欠载时短暂重缓冲并做 2ms 淡入消爆音；3) [codec.rs](../../apps/windows-audio-render/src/codec.rs) 将 Opus PLC 连续丢包掩盖上限由 `2` 扩至 `5`（50ms）并对超长断层重置首帧做 2ms 淡入，同时把 `underruns/target_ms/buffered_ms/plc_frames/gap_resets/reorder_skips` 接入诊断快照。
  - **被完全遮挡窗口极低码率/帧率档位（`VideoTier::Occluded`）**：[protocol.rs](../../crates/anyremote-session/src/protocol.rs) 与 [validation.rs](../../crates/anyremote-session/src/protocol/validation.rs) 扩展 `Welcome.window_occlusion`、`Command::SetWindowOcclusion` 与 `ServerEvent::WindowOcclusionSet`；宿主机 [media_ipc.rs](../../apps/windows-host/src/media_ipc.rs)/[media_delivery.rs](../../apps/windows-host/src/media_delivery.rs)/[encoder_worker.rs](../../apps/windows-host/src/encoder_worker.rs)/[media_stream.rs](../../apps/windows-host/src/media_stream.rs)/[window_stream.rs](../../apps/windows-host/src/window_stream.rs)/[parallel_views.rs](../../apps/windows-host/src/runtime/parallel_views.rs) 将二态 `focused` 升级为三态 `VideoTier { Active, Background, Occluded }`，其中 `Occluded` 降至 **2 FPS、`250–450 kbps` 均值 / `450–800 kbps` 峰值、`in_flight=1`**（既保住任务栏/Alt+Tab 实时缩略图，又释放近 90% 带宽与编解码负载；被揭开或聚焦时原地 `set_bitrate` 提档并立刻 `refresh_frame`）；客户端新增 [viewer_occlusion.rs](../../apps/debug-client/src/viewer_occlusion.rs)（纯 Rust 矩形覆盖裁剪 + Win32 Z-order 不透明窗口遍历 + 轻量 `SetWinEventHook` 感知本机外进程遮挡，跳过 `WS_EX_LAYERED`/`WS_EX_TRANSPARENT`/`DWMWA_CLOAKED`/复杂区域窗，防误判）并在 [client_window_layout.rs](../../apps/debug-client/src/client_window_layout.rs) 变更时增量上报。
  - **AnyRemote 任务栏常驻及预览映射**：[launcher_previews.rs](../../apps/desktop/src-tauri/src/launcher_previews.rs)、[launcher_artwork.rs](../../apps/desktop/src-tauri/src/launcher_artwork.rs)、[shell.rs](../../apps/desktop/src-tauri/src/shell.rs) 与 [main.rs](../../apps/desktop/src-tauri/src/main.rs) 新增独立最小化任务栏锚点窗体 `AnyRemote.TaskbarAnchor`（`WS_EX_APPWINDOW | WS_EX_NOACTIVATE`、`ShowWindow(SW_SHOWMINNOACTIVE)`、`LIBRARY_ID` 与品牌图标，拦截 `WM_SYSCOMMAND(SC_RESTORE)`/`WM_QUERYOPEN` 唤起搜索面板且不抢焦、不干扰搜索面板的 `WS_EX_TOOLWINDOW` 与 FancyZones 排除），将既有 `ITaskbarList3::RegisterTab` 远端应用缩略图组改绑至常驻锚点并修复最小化父窗下 `preview_bounds` 尺寸回退；[host.rs](../../apps/desktop/src-tauri/src/host.rs) `open_taskbar_window` 同步取消因任务栏悬停浮层收起导致的旧前景校验拦截，确保点击任务栏预览缩略图后可靠映射并交焦。
  - **子代理传输与视频深挖 + ARM64 交叉编译准备**：子代理基于 `529134b` 实机日志识别出四大 P0 瓶颈（Winsock 默认 64 KiB UDP 缓冲溢丢、Quinn 同优先级 5 帧轮转互拖及 2s 级联超时、`AdaptiveRateController` 震荡 + 1.31 MiB NVENC VBV + 10s 周期 IDR、同局域网绕行 Tailscale 用户态 TUN）及 P1/P2 优化项；ARM64 方面已安装 `aarch64-pc-windows-msvc` Rust target 且确认 Windows SDK `10.0.26100.0\um\arm64` 就绪，仅缺 VS 2022 BuildTools 的 `Microsoft.VisualStudio.Component.VC.Tools.ARM64` 组件。
