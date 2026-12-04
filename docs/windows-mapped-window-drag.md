# 映射窗口的应用内外拖拽

设计与验证记录。应用决定这次拖动是选文字、换位置，还是交付数据。下表列出各场景应保留的行为。已在原样资源管理器上验证同窗移动文件，以及向指定视图显式复制或取消；任意现有应用之间的映射拖放仍待解决，特别是接收窗口在松手后变化的情况。

## 映射里看得到、远端屏幕上点不到的控件

窗口捕获能显示伸到所有远端屏幕外的内容。用户点击这种位置时，Host 会拒绝这一次按下，在当前显示器上平移同一个普通窗口，保留大小、层级和已有的显示设置。窗口大于工作区时，优先让被点的像素可达。新画面到达后，下一次真实点击才会交给应用。悬停、持键、过期画面和屏内遮挡都不会触发这个平移。分离映射时沿用已有的位置恢复规则。[Windows 预研的点击归位对照](../research/docs/window-placement-dpi.md)

在隔离机上，Terminal 标签和 RichEdit 输入框的中心都被放到屏幕上方 5 像素。两次首次按下均被拒绝，随后 Host 自行归位。相同画面坐标上的第二次点击分别选中了目标标签、将焦点从按钮交给输入框，数字 9 只到达目标一次。两扇窗口分离后都恢复了测试中从外部设置的原始矩形。[Terminal 普通按下](../artifacts/paired-input-20261128/unreachable-press/run-e636811df84e/results/events.jsonl) · [RichEdit 新一轮输入的首次点击](../artifacts/paired-input-20261128/unreachable-press/run-959cd04ae8ac/results/events.jsonl)

同一冻结后端上，Windows 搜索面板遮住了一个位于真实屏幕内的标签。首击被拒绝，源窗口四边与原位置相同。手动关闭测试打开的搜索面板后，在同一物理坐标重新点击，只有目标标签收到了一次数字 9。[搜索遮挡与关闭后的原坐标对照](../artifacts/paired-input-20261128/search-foreground/run-c706ab817b77/results/events.jsonl)

普通双机配对还验证了用户实际看到的位置。在 500×320 的测试窗上，远端顶部为 −101，映射中距顶部 96 像素的目标落在远端屏幕上方 5 像素。旧客户端与同版本客户端各走一遍相同鼠标轨迹。悬停保持源位置；首击使顶部回到 0，应用按下、松开计数仍各为 1；再点同一处才各变为 2。两端均保留窗口大小，客户端外框四边全程一致。[两种客户端的双机验收记录](../artifacts/drag-surface-20261128/paired-a76ef8b.json)

同一版本还在源窗口进入 Windows 原生拖窗循环后保持左键按下，切换到另一款客户端本地应用。映射随即释放鼠标捕获，本地应用收到完整的左右键和滚轮；源端进出移动循环各一次。[首击归位与第二次投递](../artifacts/mapped-interaction-20261128/reach-a76ef8b-3369bcdd0db44596b8b66c63f95b5c0d.json) · [拖窗中切换本地应用](../artifacts/mapped-interaction-20261128/reach-blura76ef8b-20af4e499dcd42b1923bbb60d2a2a138.json)

## 一次拖拽中的位移与内容

**位移**描述指针从哪里按下、沿什么路径移动、在哪里松开。保留按键和修饰键变化的顺序，同时保留两个坐标基准：相对按下点的有符号位移，以及指针实际覆盖的映射、该映射的几何版本和落点。指针可能在所有映射之外。远端滚动内容、移动窗口和显示拖影都是操作结果，不能拿这些画面变化反推指针走过的距离。

**拖拽内容**描述应用通过原生系统提供了哪些格式、允许怎样传递、目标选了什么效果，以及目标真正索取了哪些数据。一次按下可以始终没有数据对象，也可以在应用越过自己的拖动阈值后才有。已提供但尚未取数、成功读取零字节、取数失败是三种不同结果。移动本身不会创建内容，出现数据对象也不会重发一次按下。

同一台远端上的两个应用可以交换 Host 看不到的对象。这时 Host 继续传原生输入并让操作系统路由；只有原生拖放参与方确实拿到数据对象时，才有依据向另一会话公布格式。画面里某个项目跟随指针移动，也可能只是应用在本地维护这个项目。

还须分别跟踪输入的接收方和数据的接收方。例如，从编辑器内拖选到窗外时，捕获鼠标的编辑控件可继续扩展选区；从已有选区向另一个应用拖文本时，源可以保有这次手势，另一个应用同时成为数据目标。当前焦点、鼠标下的窗口和捕获窗口可以各不相同。[Windows 鼠标捕获](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setcapture) · [原生数据目标](https://learn.microsoft.com/en-us/windows/win32/api/oleidl/nn-oleidl-idroptarget)

## 按场景推演

| 场景与实现 | 位移和内容怎样走 | 原生对照应观察到什么 |
| --- | --- | --- |
| 同窗内的画线、滑块、文字拖选。控件自行处理鼠标，可选择捕获 | 传递有序轨迹及按键转换。若控件捕获，越界后仍用源坐标，允许负值。没有原生数据对象时，无需数据传输 | 折返到起点仍有画过的轨迹。拖选到边缘停住，是否自动滚动由控件决定。未进入拖动就松手时，应用仍可解释为单击 |
| 同窗内从已有选区拖到另一个控件。应用可能自绘，也可能启动 OLE、XAML 或浏览器拖放 | 同样发送原始按下；若应用稍后开始系统拖放，延续原手势。同远端保留其原生对象。页面或应用内部保存的条目标识留在原运行环境 | 同样的起点和位移可引起不同结果。目标可接受一种格式、拒绝另一种，或全程没有系统投放；应用直接运行时的结果是对照 |
| 同一应用的两扇独立窗，包括多进程应用。源可能持有捕获、自行命中目标，也可能调用系统拖放 | 原输入接收方按 Windows 的捕获规则变化。已进入原生数据拖放时，用目的映射换算落点，由远端应用和 Windows 交换原对象；经由应用私有消息或进程内状态的内容继续由应用持有 | 经过第二扇窗不会多出一次按下。源或目标新建、销毁窗口时按真实生命周期更新。跨窗成功不能以进程相同或出现新 HWND 判定 |
| 同一远端、不同应用，例如资源管理器拖文件到编辑器 | 两个应用共享远端桌面，系统拖放直接使用源提供的对象。普通按住移动若没有原生数据对象，仍按其原有输入路径运行 | 编辑器可拒收；Ctrl／Shift 能改变反馈。B→空白→C 再松手时，只有系统最终接受的目标能处理投放，源数据不出远端 |
| 普通按住移动经过另一应用，源没有取得捕获，也没有启动系统拖放 | 保留按钮按住的事实，由 Windows 按有效落点分派后续输入。手势仍关联最初的按下，但 A 没有因此获得捕获，B 也没有获得内容 | 在两扇原生测试窗分别记录消息。B 可以观察到鼠标经过，不会收到人为补发的 DOWN，也不会仅因这次经过而收到文件或 Drop |
| 客户端系统边框、源窗口标题栏或自绘标题区 | 客户端绘制的系统边框由本地窗口管理。源内容区域的按下交给源，Windows 确认原窗实际移动或缩放后才同步外框。拖影可以只提供视觉反馈 | 指针位移、源窗外框和映射外框分别测量。只有指针移动而原窗保持原位时，本地外框也保持原位 |
| 本机应用→远端应用，例如拖文件到上传区；远端应用→本机应用，例如拖选中的文本到本机编辑器 | 按方向建立原生数据桥。起点一侧接收真实数据对象，落点一侧只公布能兑现的格式，实际进入、离开、取数和最终效果传回原手势。普通应用私有拖动没有可导出的对象时，只保留能表达的源操作 | 双向分别测。接受文本、拒绝格式、拖回原应用、数据尚未到齐即取消，均须与目标真正收到的回调及源端结果一致。传统 `WM_DROPFILES` 只交付文件列表，本身不提供悬停协商和通用数据读取接口 |
| 一台远端→另一台远端，或经过本地桌面空隙 | 两个会话各自有输入状态和坐标。只有数据源、目的端和传输方向均可用时，才在两端原生拖放之间传递内容。空隙本身不会成为数据目标 | 目的端拒绝、会话断开或返回旧目标时，上一目标失效，结果不能串到后一个目标。普通捕获拖动仍可回到原窗松手 |

这里的 XAML `DataPackage`、网页 `DataTransfer` 和 OLE `IDataObject` 属于各自的运行环境。跨 Windows 会话的桥只能使用应用实际交给系统且可传递的那部分。页面内事件、应用内部对象或拖影的存在，都不足以认定另一个进程能够取到数据。[Windows 应用拖放](https://learn.microsoft.com/en-us/windows/apps/develop/data/drag-and-drop) · [HTML 拖放模型](https://html.spec.whatwg.org/multipage/dnd.html) · [WM_DROPFILES](https://learn.microsoft.com/en-us/windows/win32/shell/wm-dropfiles)

窗口命中结果只说明按下的位置。鼠标跨过一个窗口不等于按下移交给它，鼠标松开也不等于目标完成了投放。窗口目录继续按真实窗口生命周期更新；拖拽通路不生成“拆窗”“合并”“打开文件”等命令，也不从进程名、窗口标题或出现的时间推断它们发生。

## 同一远端先保留原生手势

现有输入请求用 `attachment` 标识源映射，带标记的移动保留按下时的图像坐标。Host 在系统拖放路径中还要求当前指针与下一落点都命中原窗口客户区。这套接口无法同时描述“从 A 按下”和“当前在 B 的这个位置”。拟保留原手势身份，另传此次指针命中的映射、该映射呈现的几何版本及图中落点；没有对应映射时显式表示无目标。落点只影响坐标与可投放范围，不让 B 重新获得一次按下。[当前输入契约](../crates/anyremote-session/src/protocol.rs) · [系统拖放落点校验](../crates/anyremote-windows-control/src/input/system_drag.rs)

- **按下。** 客户端沿用现有请求身份，绑定远端会话、输入租约、源映射及按下时呈现的几何。目标是在 Host 一次处理内完成起点验证并向源窗口投递原始按下，减少自绘区域的首动等待。需要防止过期画面点击新内容，起点无效就结束本次请求。后续不切换为另一端重新按下。
- **移动。** 分开记录按下时的坐标基准和指针当前覆盖的表面。普通捕获拖动保持相对源窗的有符号窗外坐标。系统拖放进入另一扇映射时，使用目的映射的裁剪、比例、DPI 和远端位置换算，并复核当前命中。对于本地挨着、远端却相距很远或被其他窗口盖住的映射，不在两落点之间插值，也不抬起远端窗口伪造命中。
- **反馈。** 系统接手捕获时校验它是否仍服务于此次手势；原 HWND 丢失捕获本身不足以判定拖动结束。主窗几何、远端指针／效果和可确认归属的拖影属于反馈，拖影不接收输入。建议将已确认的根窗几何作为有序控制事件单独传递；画面仍按对应几何呈现。这样编码落后一帧时仍可移动外框、投递真实松手。新内容的坐标继续接受几何校验。[Windows 捕获变更](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-capturechanged)
- **收尾。** 每个按键转换和修饰键变化保序；待发队列有界。只有证明可合并且不影响语义的移动才可合并，绘图轨迹、跨目标、改键和松手处都需要保留。松手按输入通道在最后相关移动后处理，不等新视频、窗口目录刷新或另一次点击。重复或迟到的消息按手势身份去重。分别记录原生按下／松手是否已投递、是否仍有捕获、系统拖放是否有最终结果。
- **中断。** 原生捕获的正常交接、用户实际按 Esc、切走焦点、撤销授权、断开连接分别处理。异常时客户端释放自己持有的捕获，Host 仅在确认的原操作范围内清理由它引入的持键；结果不明就标作未知。重连须重建输入租约并核实清理，不重放上一次按下、松手或投放。

指针离开最后一扇映射后，正常的出窗捕获应能继续，数据拖放则要撤销上一目标的反馈。让远端指针停在旧目标再补发松手，可能把内容误投给它。验收时先悬停在可接收的 B，再移入一个明确拒绝投放的本地表面并松手。仍然存活的 B 应收到 Leave、零次 Drop，源侧按键最终释放。看似空白的本机桌面也可能是接受文件的 Shell 目标，须按本机真实命中处理。没有等价远端落点时，需要在两机上验证能让系统进入无目标区域并真实结束，或通过已建立的原生桥退出。不能保证这两者的路径不应声明支持窗外投放。

## 客户端与 Host 的交接契约

同一远端的授权范围是**本连接内已经映射、已经获准控制的普通窗口**。B 进入授权集合的检查时机在指针进入 B 前。只读映射、缩略图、别的连接或远端的窗口，均不能成为本手势的输入或数据接收方。需要重新校验的是用户看到的那一代 B、对应媒体几何和当前真实命中。源端仍持有唯一输入租约。

内部 v4 协议用 `Welcome.mapped_pointer_gestures` 通告能力，缺省关闭。选择使用的客户端在 `InputRequest.gesture` 上发送 `PointerGestureSample { press, over }`。起始 DOWN 的请求号即 `press`，后续沿用源 attachment、epoch 和源图像中的有符号坐标。`over` 单独给出 `MappedPointerPoint { attachment, mapping_id, point }` 或明确的无映射；UP 带上当时的落点，即使此前没有最后一次 MOVE，也能区分松在 B 和松在窗外。初始 DOWN 只有一个，收到这个请求不能代替 Host 已向原生系统投递的回执。已提交的附加按键由同一手势记账；起始按钮松开后结束跨窗权限，其他仍持有的按钮归原租约清理。

| 时刻 | 客户端提供 | Host 的责任与回执 |
| --- | --- | --- |
| 按下 | 同一次物理按下的身份、按钮、已呈现的源映射和落点。用户在回复返回前快速抬键时，仍保留原顺序 | 验证源映射、桌面与租约，只投递一次 DOWN。起点校验失败可以明确回复「未投递」。已投递或结果未知时，不得改走另一条路径再按一次 |
| 移动或改键 | 同一手势的有序样本、相对按下点的位移，以及当前所指表面和对应几何。修饰键在指针静止时也可变化 | 捕获源处理轨迹时保留源坐标，系统数据拖放用目的表面换算落点。区分原生事件已送、确定未送或结果未知。只对确定未送的样本在相关状态变化后恢复。若该步最终无法投递，明确结束等待并转入清理，不能让未发送的队列无限阻住松手 |
| 进入或离开数据目标 | 若已建立数据桥，关联原手势、此次进入的目标以及允许的格式和效果 | 同一远端由 Windows 直接分派。跨边界桥仅转达真实的进入、悬停、离开、取数和效果回执。再次进入同一窗口也算新一次进入，迟到的上一次反馈作废 |
| 松手 | 一次真实的 UP、最终位置及键状态。队列满时仍应能接纳收尾；保不住必要轨迹时显式中止 | 原生投递 UP、捕获结束、数据目标最终完成分别记账。无数据对象的普通拖动在输入收尾后即可结束。目标拒收也能正常松手。画面呈现可稍后完成 |
| 撤权、断线或应用退出 | 终结旧手势，本机释放属于它的捕获 | 丢弃尚未投递的输入；核实已按下的按钮和原生操作能否清理。无法确认是否已 Drop 或能否安全取消时报告未知或清理中。重连不会重放 DOWN、UP 或 Drop，也不会用 Esc 代替用户的动作 |

v4 已有上述手势身份和落点字段。正式 Windows Host 在 `Welcome` 中将这项能力置为关闭，普通同窗输入继续走原有路径。旧的关联命中 ID 只覆盖选择观察根窗的按下。跨映射目的地须在双方协商后启用，否则旧 Host 可能把 B 中的坐标解释成 A 中的坐标。[v4 输入与能力协商](../crates/anyremote-session/src/protocol.rs) · [Host 的能力通告](../apps/windows-host/src/runtime.rs)

## 输入所有权与中断清理

客户端把“计划发送”和“已经取得远端输入所有权”分成两个步骤。`InputState` 先只生成指针命令，不修改本地按钮集合；命令进入有序请求队列后，客户端才提交对应的按下或松开。提交失败时，失败的下行不会留下本地所有权，失败的上行也不会提前丢掉所有权。同一批激活输入在发送前只预测后续按钮状态，用于保持批内顺序，每条命令仍按自己的实际提交结果记账。

后台首点的激活路径在修改输入状态前，先检查远端权限、当前附件、视图切换、请求容量和请求编号。`BeginClick` 或其后的输入提交失败时，客户端只在本次连接确实转发过按钮、按键或待释放票据时发送 `Release`；否则只使本地状态失效，不凭空制造一次远端释放。`BeginClick` 已进入队列后，请求关键帧只是低延迟提示，失败不会让调用方误以为原生按下没有提交，也不会因此断开连接。

键盘使用同一提交边界。排队的按键在命令进入有序输入队列以前不属于远端输入；`prepare` 之后的发送失败会撤回已取出的按键、废弃本次键盘飞行和 epoch、给被取出的请求编号返回本地错误，并且不会为从未发送的按键补发 `Release`。命令成功提交后，客户端保守地记为“可能已由远端持有”，直到应用成功的回执给出实际按键、同一 epoch 的完整清理确认空状态，或连接已经断开。独立的同步状态观察可以证明远端持有按键，但不能反证一个更早的在途批次没有写入。

Host 释放视图时先把排队中的持键移动全部结束为明确回执，再使命中观察中的 offered、active、released 和等待状态全部失效。即使原生清理随后停在 `Releasing`，之后到达的移动、松手或命中也不能重新观察已经撤销的按下和落点。

失焦与捕获转移可能由同一个外部动作先后触发，也可能只出现其中一个。客户端对 `Focus(false)` 和 `CaptureLost` 使用同一清理入口：撤销本地手势，并且只对真实到达远端的输入发送释放。尚未取得原生按下的本地命中仲裁、已交付的按下、已转发的按键和待释放票据分别保留各自的真实状态；重复事件不会重复制造远端输入。截图工具只消费热键时仍由原有按键路径处理，只有焦点或捕获确实被接管时才进入这条清理。

## 跨 Windows 会话的数据拖放

同一远端上，源和目标可直接交换它们的原生对象，包括 AnyRemote 不认识的私有格式。跨机器时，鼠标轨迹无法把该对象交给另一台机器。Windows 的 OLE 拖放允许源提供数据对象与允许的效果，目标在进入、悬停和离开时反馈，实际投放时决定如何接收。目标甚至可以在悬停时就请求数据。[DoDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop) · [IDropTarget](https://learn.microsoft.com/en-us/windows/win32/api/oleidl/nn-oleidl-idroptarget) · [IDataObject](https://learn.microsoft.com/en-us/windows/win32/api/objidl/nn-objidl-idataobject)

建议先用两个独立进程验证双向桥接。源侧须作为真实投放目标取得系统交付的数据对象，目标侧通过原生拖放源提供它能兑现的格式。客户端映射窗口可注册为本机投放目标。反方向还须验证远端拖出映射区域时，真实拖放如何进入 Host 拥有的接收表面，期间不遮住合法目标，拖回原窗也能恢复。仅凭输入捕获事件无法取得任意第三方应用的数据对象。这是双向桥接的可行性验证点。[RegisterDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-registerdragdrop)

跨边界只公布双方均能提供、允许传输的格式和效果。目标按需读取，反馈带上目标身份和序号；退出后丢弃它的迟到反馈。先验证 Unicode 文本及允许复制的普通文件，文件名与内容分别传输，本机路径对另一台机器没有相同含义。需要进程内指针、句柄或提供方私有会话的格式，在缺少有效表示时不公布。先只协商可兑现的复制；移动还需打通原生完成回执、延迟读取和失败恢复，目标结果未知时禁止报告移动成功或自行删除源数据。跨远端另需两端针对数据流向的授权。已有显式文件交换可以复用传输能力，不能用一次剪贴板粘贴代替目标的原生投放。[Shell 数据传输](https://learn.microsoft.com/en-us/windows/win32/shell/datascenarios)

## 必须推演的反例

| 事件顺序 | 正确结果或可行性边界 |
| --- | --- |
| 原窗正随鼠标移动；视频晚一帧；指针折返再快速松手 | 指针位移与系统确认的窗口位移各应用一次。以新画面为新原点重复累加会让窗口跳动；等待视频才能松手会产生卡键。核原生 DOWN／UP 各一次、源窗最终外框和对应呈现帧，下一次点击独立成功 |
| 源始终捕获，而本地 A 与 B 相邻、远端相隔一屏；或 B 被遮挡、跨 DPI、在松手前被替换 | 对普通捕获保留相对 A 的轨迹，对原生数据目标以 B 实测几何和当前命中为准。一个系统指针无法同时满足互相冲突的两个落点。若某应用既依赖连续轨迹又自行查询指针下的远端窗口，此布局没有精确等价物；不跳跃经过无关窗口，不强行前置 B，不将旧投放移交给替代窗 |
| 同一手势从普通位移转为系统拖放，又从远端进入本机，最后拖回远端 | 对外部目标的 Leave 只结束本次悬停。原源对象须仍可供远端目标使用。两地即使各有原生拖放循环，最终也只能发生一次有效投放；桥接表面的中途交接不能向源伪报成功。先在双进程、双机各方向验证这个往返 |
| 一次移动等待窗口观察，用户已经抬键；或取消时第三方系统拖放仍持有捕获 | 在源端确认尚未写入的移动才可恢复。清理旧手势时只释放自己引入的按键，分别记录实测的捕获和投放终态。ID4 的原生反例中，向源发 `WM_CANCELMODE` 后 800 毫秒仍有捕获；另一轮发送 Esc，源反而创建了新窗。两者都不能当作通用的取消确认。[现有原生取消对照](windows-client-integration.md) |
| 数据目标悬停时索取格式，传输仍在进行；用户按住不动改 Ctrl、Shift 或按 Esc | 允许按需取数并传递实际修饰键，重算格式／效果的交集，无交集即拒收。取数请求及其应答须能在原生回调期间推进，避免双方阻塞同一消息循环。取消使旧目标的回调失效，悬停取过数据也不构成成功投放 |
| 目标投放后延迟读取虚拟文件；完成回执丢失或源先退出 | 原生提供方支持异步提取时按其约定保持数据对象和流的寿命；无法保持时不公布该能力。区分已接到 Drop、数据提取完成以及最终效果未知。未知时不重复投放、不声称 Move 成功、不删除源文件。[Windows 异步数据提取](https://learn.microsoft.com/en-us/windows/win32/api/shldisp/nn-shldisp-idataobjectasynccapability) |
| 右键发起拖放并在松手时弹出效果菜单，或应用锁定指针、读取原始设备增量 | 保留发起按钮；弹出菜单时应等待应用的最终选择。锁定指针的原始增量和笔压等设备信息不能从映射坐标差重建。这些输入方式须独立和原生结果对照，普通左键鼠标通过不涵盖它们 |

**当前推进判断。** 普通鼠标位移、同一远端的原生数据对象以及跨边界格式协商各有明确职责。生产实现前还需在专用环境回答三个问题。

1. 布局不等价时，指针离开映射后能否让真实目标收到 Leave，并在窗外松手后释放原按钮？同时观察源控件和目标 B，要求 B 零次 Drop，接着的第二次拖动可正常开始。
2. 跨边界后拖回源会话时，两个原生循环能否只有一处完成投放？让各目标记录进入、离开、取数和投放，跟踪同一数据提供方的寿命。先测文本 Copy，再测按需读取文件；未通过的方向和格式不通告。
3. 源或链路在 Drop 临界点消失时，能否区分未提交、已提交、结果未知？分别在目标处理前和处理后断开，核对实际投放次数、源文件状态、捕获与按键。若不能确认移动的最终效果，该桥只协商双方都接受的 Copy；源只允许 Move 时，拒绝本次跨边界投放。

无法满足的路径须修订设计或明确列为不支持，再改生产行为。整窗拖动和同窗换位的已有成功记录不覆盖这些问题。

## Windows 原生对照

2026-11-27 在 ID4 用独立进程提供源 A、目标 B 和拒收窗口。A 的 GUI 线程还创建了一扇同线程测试窗。每次都向实际命中的测试窗口发送鼠标输入，记录应用真正收到的消息、OLE 回调、源返回值和系统按键状态。十个用例连续完成，三进程正常退出。测试只使用固定的测试文本。[可运行的原生对照](../scripts/fixtures/NativeDragRouting.cs)

| 操作 | 实测 | 对实现的约束 |
| --- | --- | --- |
| A 捕获后跨到独立 B，松手 | A 收到负 x 的移动和 UP；B 没收到第二个 DOWN | 保留源坐标和捕获，不能把越界值截到图像边缘 |
| A 未捕获，分别进入同线程另一窗、独立进程 B | 同线程窗收到按住的移动和一次 UP。独立 B 本轮没有收到 UP，随后收到真实的未按键移动。两轮系统左键都已抬起 | 原租约跟踪物理手势。按消息实际路由，不给落点窗口补发 DOWN 或 UP |
| OLE 进入 B，拖到拒收窗口，分别松手或拖回 B | 窗外松手时 B 一次 Enter、一次 Leave、零 Drop，源返回 None。拖回时 B 两次 Enter、一次 Leave、一次含正确文本的 Drop，源返回 Copy | 能否投放看真实接收方及效果。鼠标释放、输入回执和数据提交分别记录 |
| 指针静止在 B，拒收窗口覆盖当前像素，直接松手或重新露出 B | 全程 A 保持前台。在没有新增移动的情况下，B 收到 Leave，拒收窗口收到 DragEnter；原地松手时 B 零 Drop。重新露出 B 后可再进入并完成一次 Copy | 当客户端空白没有对应的远端像素，普通 OLE 可由 Host 自有的、不激活的拒收表面承担。须等该表面的真实进入回执后释放；仅显示 HWND 或等待固定时长均不能证明旧目标已经离开 |
| B 在 DragEnter 读取文本后拒收 | B 在松手前取得完整测试文本；最终零 Drop、源返回 None | 允许应用接收悬停，已经允许它接触数据。授权检查必须早于 DragEnter |
| A 在处理第一次越界 MOVE 时才开始 OLE | 两组中 A 都在保持捕获时收到同一坐标 `(-135, 65)`。远端该像素露出 B 时，B 在没有下一次移动、没有松手的情况下就读取了文本；在移动前用拒收面遮住同一像素，A 仍收到相同的有符号位移，B 零进入、零取数、零投放 | Host 必须在提交这一步位移前处理真实落点，即使此刻仍由 A 捕获。等观察到系统拖放后再补做授权，已经晚了一步 |

在重入 B 的对照中，指针保持在同一像素，移开拒收面后等到 B 读出正确文本，随后才提交松手。从拒收面收到 Enter 到 B 读出文本之间没有任何鼠标或键盘输入。试验中的所有窗口均是自建且获准参与的测试窗。由此可以推得，在共享桌面上，若已获准的窗口在光标下消失、露出另一个数据目标，单靠“每次注入前检查命中”无法保证只有先前获准的窗口可以读到数据；事后收到遮挡变更事件，也无法收回已经交给目标的数据对象。

因此接入分两层。协议现在能描述一笔真实手势和每次落点；控制单个源窗、确认原窗正在移动或缩放的既有能力可以分别使用。同远端跨应用的数据路径要在整个原生拖放期间都能限定接收方，例如由参与方在交付对象前核验接收方，或使用能隔离实际投放目标的运行环境。仅验证几组固定窗位或加快检查频率，都不能代替这个前提。现有共享桌面 Host 不通告新能力。

这组 WinForms OLE 使用源 UI 线程上的辅助窗口捕获鼠标。它与 A 的子窗、直接 owner、根 owner 检查均不匹配。七次 OLE 操作中，注册在源 GUI 线程的观察器每次都收到 A 释放捕获、辅助窗取得并释放捕获，以及在 OLE 返回后发送的队尾标记；七次均没有收到 `EVENT_OBJECT_DRAGSTART`。Terminal 的实测路径则由另一个系统进程接手，并有源应用的原生拖放事件。同一条凑巧对 Terminal 成立的判据在普通 OLE 中会漏掉真实操作。

拒收窗口的进入回执证明这里有真实数据对象。`DragEnter` 的参数里没有源 HWND，单凭这次回调也无法辨别同线程的哪扇窗发起；同线程可拥有其他未经授权的窗口。实现须分别证明原始按下、实际捕获交接和当前已授权落点。客户端的映射标识不能给远端辅助窗口增加权限。跨机桥的交回、异步 MOVE 和断线终态需另验。[DoDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop) · [DragEnter](https://learn.microsoft.com/en-us/windows/win32/api/oleidl/nf-oleidl-idroptarget-dragenter)

2026-11-28 在同一测试机扩展到 13 项原生对照。新增三项都检查真实数据结果及最终的按键和捕获。

| 松手附近的顺序 | 三个独立进程中的结果 |
| --- | --- |
| B 已接受悬停。拒收窗遮住 B，在自己的 DragEnter 回调里提交唯一的 UP，确认左键已释放，再露出同一像素下的 B | B 再次进入，随后收到一次正确测试文本。源返回 Copy。整个过程光标停在原像素。只要应用仍在原生拖放循环里，即使在已确认的拒收目标上松手，稍后的目标变化仍会影响投放 |
| 同一个源为这一笔拖拽单独创建取消标识。B 已接受悬停，驱动程序设置该标识并松手 | 源在自己的 QueryContinueDrag 中取消；B 收到一次 Leave、零次 Drop，源返回 None |
| 紧接着发起新的拖拽。B 已接受悬停，驱动程序再设置上一笔的取消标识并松手 | 新手势完整交付一次测试文本，源返回 Copy。应用可以在实际提交前识别并取消自己的操作，旧标识也有明确的失效边界 |

因此，支持操作级取消的源可以在数据提交前兑现取消；已发生的悬停取数仍须单独处理。普通现存应用没有对 Host 提供这种取消标识时，拒收窗不能替代它。用系统输入模拟 Esc 也需要知道哪个操作会消费按键。[回归实现](../scripts/fixtures/NativeDragRouting.cs) · [源与目标回调顺序](../artifacts/explorer-gesture-20261128/validation.json)

在独立 Windows 实验机的交互会话中，可从仓库根目录构建并运行该夹具。将示例里的机器名换为实际实验机名。输出使用一个新的目录，每个角色的日志及进程退出码用于复核；测试会在这台实验机移动指针、按下并释放左键。

```powershell
$compiler = "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
$fixture = (Resolve-Path 'scripts/fixtures/NativeDragRouting.cs').Path
$trial = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
$binary = "$trial.exe"
& $compiler /nologo /warnaserror+ /target:winexe /platform:x64 /r:System.Windows.Forms.dll /r:System.Drawing.dll "/out:$binary" $fixture
if ($LASTEXITCODE) { throw 'Fixture build failed' }
$run = Start-Process $binary -ArgumentList ('driver ANYREMOTE-ID4 "' + $trial + '"') -PassThru -Wait
if ($run.ExitCode) { throw "Native reference failed ($($run.ExitCode)). Logs in $trial" }
```

## 已打开的窗口能否定向接收内容

可以，但需要有人持有这个窗口实际使用的接收接口。2026-11-27 在一个从未切为输入桌面的 Windows 私有桌面上，用两个独立进程做了对照。源进程从自己的 Rich Edit 选区取得真实 `IDataObject`。目标进程先创建多扇正常可用的窗口，随后只为其中一扇公开 COM 接口，并将它绑定到该次创建的 Rich Edit 控件。通过这个接口，目标应用把进入、离开和投放直接交给它持有的原生 `IDropTarget`。整个实验使用固定的 Unicode 文本，没有启动桌面级 `DoDragDrop`。[取得源选区的数据对象](https://learn.microsoft.com/en-us/windows/win32/api/richole/nf-richole-iricheditole-getclipboarddata) · [控件所有者取得接收接口](https://learn.microsoft.com/en-us/windows/win32/api/textserv/nf-textserv-itextservices-txgetdroptarget)

| 对照 | 在目标进程内实际观察到的结果 |
| --- | --- |
| 进入获准的 B，创建同进程的新窗覆盖同一落点，再离开 B | B 在悬停时读到了完整测试文本。原有的另一扇窗和新窗都没有收到数据对象，三扇窗均无文字插入。各窗用同一种 Rich Edit 回调分别计数 |
| 用仍绑定到 B 的接口明确向 B 投放，随后重复投放 | B 原生返回 Copy，只有 B 插入一份正确的文本。重复投放被拒绝。这一步验证接口指向哪扇窗；用户实际拖到未获准的新窗时走上一行的离开流程 |
| 悬停后撤销授权，原窗仍打开 | 旧接口的投放失败，原文本保持一份。窗口在同一位置销毁、重建并重新授权后，旧接口仍失败；只有重新取得的接口能向新控件投放 |
| 外部源进程直接向普通 Rich Edit 查询同一接口 | 本机原样的系统控件返回 `E_FAIL`。所属应用在自己的 UI 线程能取到控件接口，并可主动将按窗口寿命绑定的接口提供给别的进程 |

测试通过 `OBJID_NATIVEOM` 让已配合的窗口公开自己的对象。该机制由应用按需实现；`EM_GETOLEINTERFACE` 返回的进程内指针也不能当作任意外部 Host 的通用入口。测试中的授权是本进程对控件的选择，在私有桌面上运行。实际产品还需要把调用者与已配对连接、手势和映射授权绑定，并在传给原生控件之前处理撤权。已经开始的 COM 调用可能重入；撤销后禁止下一次投放，不代表能收回对方先前已读的数据，或能判断一个尚未返回的 Drop 是否提交。[公开窗口自有对象](https://learn.microsoft.com/en-us/windows/win32/winauto/using-objid-nativeom-to-expose-a-native-object-model-interface-for-a-window) · [Rich Edit 的进程边界](https://learn.microsoft.com/en-us/windows/win32/controls/about-text-object-model) · [实测数据回调](https://learn.microsoft.com/en-us/windows/win32/api/richole/nf-richole-iricheditolecallback-queryacceptdata)

这一结果验证了**所有者配合时对既有窗口定向交付文本 Copy**。它不接管第三方已经启动的系统拖放，也不建立原始按下与另一个进程所提供数据对象之间的联系。共享桌面的通用跨窗能力仍保持关闭。后端无需按 Rich Edit 或 Terminal 的类名改变普通输入行为。

在 x64 Visual Studio Developer PowerShell 中，从仓库根目录可独立构建和运行该回归。每轮使用新的私有桌面，两进程自行退出，无需移动鼠标。[完整夹具](../scripts/fixtures/OwnedDropEndpoint.cpp)

```powershell
$output = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
cl /nologo /std:c++17 /EHsc /W4 /WX /DUNICODE /D_UNICODE scripts/fixtures/OwnedDropEndpoint.cpp user32.lib ole32.lib oleacc.lib uuid.lib "/Fo$output.obj" "/Fe:$output.exe"
if ($LASTEXITCODE) { throw 'Fixture build failed' }
& "$output.exe"
if ($LASTEXITCODE) { throw 'Owned endpoint regression failed' }
```

## 已打开的 Windows 资源管理器

在普通用户的测试桌面 VIEW2，分别打开源目录与空目标目录。鼠标从源窗口拖出测试文件，按住 Ctrl 移到目标区域，松开左键。中间测试窗通过 `RegisterDragDrop` 接收资源管理器发起的真实 OLE 操作，将数据对象、屏幕坐标、按键状态和允许的效果原样转给目标视图。目标视图通过当前目录、已打开的顶层 HWND 和视图 HWND 确认身份，再从活动 `IShellView` 查询 `IDropTarget`。应用无需改造。测试期间源和目标都在同一台机器。[原生夹具](../scripts/fixtures/ExplorerNativeDrag.cpp) · [Windows Shell 视图接口](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ishellview)

| 对照 | 实际结果 |
| --- | --- |
| 两轮从资源管理器实际拖文件，保持 Ctrl 到目标返回 | 每轮各一次 Enter、一次 Drop。进入时 Ctrl 和左键均按下，投放时只剩 Ctrl。原生效果为 Copy，源文件保留，目标文件 SHA-256 与源文件一致，最后左键和 Ctrl 都已释放 |
| Enter 后关闭原目标视图，重新打开同一目录 | 原视图的子 HWND 已销毁。旧接口的下一次 DragOver 返回 `RPC_E_DISCONNECTED`，新窗口没有收到本次投放，目标目录未出现该次测试文件 |
| 提早释放 Ctrl | 此次 Drop 到达目标时 Ctrl 已松开。文件转移到目标目录且源文件消失，Drop 返回的效果值为零。应保留应用实际看到的修饰键顺序；最终效果和数据落地可分别记录 |

对同一视图调用 `GetItemObject(SVGIO_BACKGROUND, IID_IDropTarget)` 返回 `E_NOINTERFACE`，而直接查询视图成功。目录对象自身也能接收文件，但目录路径和文件夹对象均不能证明眼前的窗口仍是原目标。[Shell 视图的 GetItemObject](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishellview-getitemobject) · [Shell 文件夹对象的 GetUIObjectOf](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishellfolder-getuiobjectof)

这个实验验证了已经打开的应用可以提供真实拖放对象，且特定的现存视图可以定向接收。测试窗只占用受控落点。源应用进入全桌面拖放循环后、指针进入测试窗前，以及指针移出测试窗后，Windows 仍可向别的目标交付对象。源对象的原生回调也不携带 AnyRemote 的按下标识。该实验不为共享桌面的通用跨窗能力提供授权依据。

### 复验

在具备交互桌面的专用 Windows 测试机上，把机器名传给脚本。它会打开和关闭两扇新的资源管理器窗口，操作鼠标与 Ctrl，并在临时目录中保留受测文件及回执。构建可使用 x64 Visual Studio Developer PowerShell。运行入口会核对两个窗口的身份，以及复制后两份文件的散列。[测试入口](../scripts/Test-ExplorerNativeDrag.ps1)

```powershell
$output = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
cl /nologo /std:c++17 /EHsc /MT /W4 /WX /DUNICODE /D_UNICODE scripts/fixtures/ExplorerNativeDrag.cpp user32.lib ole32.lib oleaut32.lib shell32.lib uuid.lib uiautomationcore.lib "/Fo$output.obj" "/Fe:$output.exe"
if ($LASTEXITCODE) { throw 'Fixture build failed' }
./scripts/Test-ExplorerNativeDrag.ps1 -ExpectedComputer 'ANYREMOTE-VIEW2' -Fixture "$output.exe"
```

### 同一窗口内移动文件及中途取消

在 UI2 → VIEW2 的两端发行包上，资源管理器中同一窗口内的文件应向上移动 28 个物理像素，落到一个子文件夹。Host 拒绝中途的一步，远端还停在起点上方 7 像素，左键保持按下。另一次带发送日志的同版复现确认，客户端随后在本地松手时，原输入租约已失效，那次 UP 没有发到 Host。在这时向远端旧像素补 UP，可能让应用把文件放错位置。[双机复现](windows-client-integration.md#同窗拖放的双机回归) · [发送与回执](../artifacts/mapped-pointer-20261127/paired-ole-input-8bdf82f.txt)

在 ID4 的两个新建测试目录运行同一原生夹具。每次使用不同文件内容。表中 Esc 均为显式提交到系统输入队列的一对按下、抬起事件。

| 操作 | 实际鼠标和内容结果 |
| --- | --- |
| 同一窗口从文件拖到上方文件夹再松手 | 位移为 `(0, -28)`。一份文件进入子目录，散列相同，源位置消失，按键和捕获释放 |
| 同一路径到达文件夹，左键还按着时按 Esc | 捕获在左键抬起前已经结束。源文件保留，子目录为空 |
| 另一现有视图已收到原生 DragEnter，此时按 Esc | 目标收到一次 Leave、零次 Drop。左键随后释放，源文件保留，目标目录为空。保持 Ctrl 正常松手的对照完成一次实际 Copy |
| 在光标下放一个明确拒收的目标，分别什么也不做、向原顶层发送 WM_CANCELMODE、向按下时的控件发送 WM_CANCELMODE | 三次目标都收到了 DragEnter 并返回 E_ABORT。两次取消消息都有同步回复。500 毫秒后指针仍在同一像素，原捕获和左键仍在。最后在稳定的拒收位置抬起左键，三次均释放、零 Drop、文件保留 |

可用前述构建命令和同一测试入口分别运行 `-Mode MoveWithinWindow`、`EscapeWithinWindow`、`Escape`、`Copy`、`Refuse`、`CancelRoot` 和 `CancelControl`。脚本独立核对源文件、目标目录和内容散列。[同窗移动](../artifacts/explorer-gesture-20261128/23-MoveWithinWindow.json) · [同窗 Esc](../artifacts/explorer-gesture-20261128/23-EscapeWithinWindow.json) · [跨窗 Esc](../artifacts/explorer-gesture-20261128/23-Escape.json) · [控件取消](../artifacts/explorer-gesture-20261128/23-CancelControl.json)

这组结果给同窗 OLE 的实现留下两个条件。首先，要把原按下绑定到实际发起拖放的源，并核实最后一段轨迹仍通往用户选择的落点。原生观测看到了最初控件交出捕获、同一线程的 OLE 辅助窗取得捕获；这个辅助窗的身份本身没有记录哪一次按下创建了当前数据对象。其次，要分别记录源已取消、原按钮已释放、目标是否已接收内容。用户按 Esc 时可以沿有效手势传递 Esc；断线时，要有只能结束原操作的取消途径。仅凭消息已处理、目标拒收或光标还在原窗，均不足以报告清理完成。[原生捕获事件](../artifacts/explorer-gesture-20261128/native-source-positive.json) · [OLE 拖放循环](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop)

另一次直接从原 `IShellView` 在按下后、拖动开始前两次获取选区数据对象。两次得到同一个 COM 身份；同一 STA 随后从实际 DragEnter 获得的对象却有另一个身份，最终文件仍正确复制。在另一组原地释放对照中，拒收窗保持原位时，底下的视图零 Enter、零 Drop；在回调返回前让出同一像素，两次底下的视图都在左键已抬起后收到 Enter 和 Drop。两次目标目录均为空。这些结果区分了选中的内容、操作使用的对象、目标回调以及最终落盘。[选区与真实拖放对象](../artifacts/explorer-gesture-20261128/13-selection-identity.json) · [稳定拒收窗](../artifacts/explorer-gesture-20261128/12-stable.json) · [同像素接收方变化](../artifacts/explorer-gesture-20261128/12-uncover-repeat.json)

**原样资源管理器能提供一条源视图信号。** 在三扇已打开的视图上调用 `IFolderView2::IsMoveInSameFolder`。其中两扇在同一进程内显示同一个目录，使用不同的顶层窗口和 GUI 线程。按下前和按下后尚未拖动时，三扇都返回 `S_FALSE`。拖动刚开始、指针仍在源窗时，只有实际发起的那扇返回 `S_OK`，跨到目标进入回调时亦然。正常完成后三扇均回到 `S_FALSE`。接入时须区分这两个 HRESULT；两者都满足 `SUCCEEDED`。这个接口也用于剪切粘贴，观察到来源仍需结合本次按下、捕获和实际落点。其他应用需提供各自可验证的来源。[同目录双视图对照](../artifacts/explorer-gesture-20261128/17-same-folder-twin.json) · [Windows Shell 接口语义](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifolderview2-ismoveinsamefolder)

同一视图内拖进子文件夹时，这个信号还会变化。两次到达文件夹后，左键仍按着且 OLE 辅助窗仍持有捕获，此时源视图返回 `S_FALSE`。同一辅助 HWND 在两笔拖动之间存活并被复用。同步向它发送 Esc 按下和抬起均取得回复，捕获仍在；将同一键序列投到它的消息队列，两次都在真正释放左键前结束了捕获，原文件保留。此对照只能证明消息在这些时序下影响了当前拖放；按 HWND 投递没有逐笔的操作身份。后端不能用它自动取消排队时已换成另一笔的操作。[连续两次操作](../artifacts/explorer-gesture-20261128/19-reused-capture.json) · [目标收到 Leave 的对照](../artifacts/explorer-gesture-20261128/18-Escape.json)

用独立线程驱动同一条 28 像素的真实轨迹，观察线程异步读取视图，鼠标无需等查询返回。起点向上约 5 至 17 像素的样本里出现 `S_OK`，随后直到松手都是 `S_FALSE`；同一辅助窗仍捕获鼠标，文件最终确实进了子文件夹。因此不能在每步 MOVE 或 UP 时都要求源视图回答“是”，也不能把一次回答“是”当成之后每一笔都有效。测试入口的 `-Mode SourceView` 另核对两扇视图在按下前、真实 DragEnter 里和松手后的返回值。[不中断轨迹的原生对照](../artifacts/explorer-gesture-20261128/21-moving-observer.json) · [源视图回归](../artifacts/explorer-gesture-20261128/23-SourceView.json)

### 现有资源管理器之间的定向复制

如果用户已明确选择起点视图与接收视图，可以让两扇现有窗口直接参与数据传递。夹具在源视图选择自己的测试文件，通过 `IShellView::GetItemObject(SVGIO_SELECTION)` 取得选区对象，把对象直接交给目标视图的 `IDropTarget`。目标坐标上还盖着另一扇已注册接收拖放的测试窗。全程鼠标停在原处，没有系统级按下、松手或 DoDragDrop。

- `-Mode DirectCopy` 向绑定视图交付一次 Drop，源文件保留，目标文件散列相同，遮挡窗零 Enter、零 Drop。[复制回执](../artifacts/explorer-gesture-20261128/23-DirectCopy.json)
- `-Mode DirectLeave` 在 DragOver 后对同一视图执行 DragLeave，源文件保留、目标目录为空，遮挡窗也未接收对象。[离开回执](../artifacts/explorer-gesture-20261128/23-DirectLeave.json)

这提供了既有应用的一条接入路线：使用能核实归属的原生源和接收接口，显式传递已经选择的内容。这次验证的格式和效果是同机 Shell 普通文件 Copy。已经由应用启动的鼠标拖放仍有自己的源对象、目标变化和提交时机，不能在中途把选区再复制一遍。

### 现有窗口的隔离边界

在另一组测试中，源与接收窗已经存在，属于同一进程的同一 GUI 线程。把该进程加入启用 `JOB_OBJECT_UILIMIT_HANDLES` 的作业，回读限制值和作业成员均正确，对接收 HWND 调用 `UserHandleGrantAccess(..., FALSE)` 也返回成功。指针停在原位，接收窗覆盖该像素后仍在 DragEnter 中读到了测试正文，松手后无投放。对普通版本与限制作业版本各做了一次；两次按键和捕获均已释放。Windows 作业的 USER 句柄限制无法隔开这一进程中的两扇窗。[Windows 作业 UI 限制](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_ui_restrictions)

另用两个未切换到前台的 Win32 输入桌面核验已有窗口的归属。拥有活 HWND 的原线程切换目标桌面返回 `ERROR_BUSY`（170），原 HWND 仍在原桌面。销毁后可在另一桌面创建新 HWND。这条 API 可以用来安排新窗口的初始桌面，不能用来透明搬迁用户已打开的窗口。[SetThreadDesktop](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddesktop)

## 实现顺序和验收

1. **先复现“拖不动、卡住”。** 同一版 Windows Terminal、同一 DPI，依次在源桌面和双机映射上做连续操作。不重置会话，覆盖快拖快放、长按、反向、出窗再入、窗外松手，再立刻点击和拖第二次。另用原生文本框测选择、绘图控件测路径。按手势标识记录输入到达、原生投递、捕获交接、外框反馈和松手时间，比较首动延迟与中途最长停顿。日志无需输入内容或文件名。
2. **再验证同一远端的跨窗口行为。** 两个测试应用分别记录真实接收的输入及原生拖放回调。源持有捕获的普通拖动、进入→离开→回来、目标拒绝、Ctrl／Shift 更改效果、不同本地与远端布局和遮挡，逐条与源桌面直接操作对照。补上不同 DPI、画面延迟、断线和关闭目标；每组检查没有误投、重复松手、残留按键，下一次操作可正常开始。Terminal 只作为其中一个应用。
3. **最后验证跨机桥接。** 本机→远端和远端→本机分别覆盖接受、拒绝、拖回、取消、悬停取数、延迟读取、投放回执丢失、链路中断。两远端互拖另验来源和去向的授权。分方向报告已验证的格式、效果和限制。

**根窗反馈与输入顺序。** `3edf027` 增加与按下请求和映射实例关联的根窗位置通知，使客户端可以在新的视频帧抵达前跟随源窗平移。缩放仍需对应画面。`afeb5db` 的客户端在已提交的拖动获得输入回执后发出松手，再处理排队的下一次按下。边缘缩放和同窗标签换序各有独立的双机用例。[现有窗口与输入验收记录](windows-client-integration.md) · [客户端窗口跟随](../apps/debug-client/src/source_drag.rs) · [客户端松手顺序](../apps/debug-client/src/hit_test.rs)

**快拖仍可复现回弹。** UI2、VIEW2 两端均为 `afeb5db`。在双标签 Terminal 的空白标题栏向右下快拖 44×22 像素，松开后约 100 毫秒点另一个标签。先调换标签的三轮、拖动时有其他测试窗口变化的两轮，以及单独快拖的一轮，源窗均从 (17, 24) 移到 (46, 38) 再回到原位。六轮结束时原左键和捕获均已释放，四轮选中了另一个标签。Host 每轮均暂存了移动，随后报告队列被取代或过期。这条日志本身无法区分具体的取消原因。该版本未通过快拖验收。[逐轮回执及窗口轨迹](../artifacts/mapped-pointer-20261127/paired-release-validation.json) · [Host 输入队列](../apps/windows-host/src/runtime/source_drag/deferred.rs)

前五轮另从远端测试进程向 Terminal 的真实顶层窗口各发送 400 次 `WM_NULL`，每轮采样覆盖实际持键时段。每轮第 95 百分位为 0.65–0.74 毫秒，最大单次 56.32 毫秒，均在 100 毫秒内返回。第六轮关闭这项探测也复现了回弹。这里测的是应用处理窗口消息的耗时。判断物理工作站整机是否卡顿，另需同一时段的系统负载或合成帧记录。

**一条实际打断路径。** 在同一配对上，Host `40a5c68` 记录触发队列取消的请求，客户端使用基于 `afeb5db` 的诊断构建，同时记录发送和回执的请求号。连续两次快拖中，第一轮等到窗口位置更新后送达了末段移动。第二轮的第 226 号移动暂存，随后到达的第 227 号请求属于文本服务。此时原按下的授权仍有效，队列还剩 999807 微秒。Host 拒绝了移动，客户端收到拒绝后发出第 228 号释放，源窗口回弹。这一轮只操作了鼠标，诊断记录未采集文本内容或区分文本子命令。[成功的对照](../artifacts/mapped-pointer-20261127/term-repeat-2eed809ca044.json) · [Host 取消原因](../artifacts/mapped-pointer-20261127/term-repeat-9be6fd737aa3.json) · [对应的客户端请求](../artifacts/mapped-pointer-20261127/order-trace-afeb/wire-9be6fd737aa3.log)

**文本维护与拖动的双机回归。** Host `c95d3a5` 依照文本服务自己的上下文代次处理 Close，其他文本操作仍需通过正常的目标、授权和次序检查。使用常规客户端分别快拖 (+44, +22) 和 (−44, −22) 像素，两次都观测到末段移动暂存、文本 Close 执行、移动恢复。两端位移一致，随后点击切换了标签，原按键和捕获均已释放。再次使用带记录的客户端，先重排两个标签再快拖，得到相同结果。另一项回归在真实 RichEdit 中用微软拼音输入“你好”，在组合阶段读到活动组合，提交后读回文字和结束状态，最后核对恢复的原文和选区。[向右下拖动](../artifacts/mapped-pointer-20261127/term-repeat-489716904f43.json) · [向左上拖动](../artifacts/mapped-pointer-20261127/term-repeat-53c04a74853e.json) · [重排后拖动](../artifacts/mapped-pointer-20261127/term-repeat-a1efe268b878.json) · [RichEdit 组合与提交](../artifacts/mapped-pointer-20261127/rich-result-243baab5b7dc4f549da3e8f7033cae19.json)

仍有独立失败。一轮源窗已经位于前台，Host 接受了按下，随即以轨迹越过其他表面为由拒绝首个移动并释放按键，源窗和本地窗口都停在原处。同一次快速操作的下一次点击切换了标签。此轮未触发上述文本与移动的队列冲突。另有初始标签换序未能完成的轮次，不能据文本回归通过推断所有拖拽场景均已可用。[首段移动被拒的两端记录](../artifacts/mapped-pointer-20261127/term-repeat-ca06333613a3.json) · [客户端发送及回执](../artifacts/mapped-pointer-20261127/order-trace-afeb/wire-ca06333613a3.log)

**一次移动就越过客户区上沿。** 在 Host `c6656f6` 上，两次先把同一个源窗恢复到工作区中央的 (180, 150)–(1309, 785)，再从同一空白标题栏像素 (1023, 171) 按下。向左下只移动一次 (−44, +22) 后松手，源窗和映射都平移了 (−44, +22)。向左上只移动一次 (−44, −22)，落点比源客户区上沿高一像素，源窗平移 (−44, −21)，本地窗口停在原处。这一轮绑定的按下、移动和松手均被接受，后续点击选中了新标签。这个用例可以分别检查 Windows 实际收到的坐标、Host 报告的原窗位置及客户端最终外框。把源窗贴近显示器上沿会引入另一种行为，实测 Windows 将源窗最大化，本地窗口也取得相同的最大化矩形。[向内单次移动](../artifacts/mapped-pointer-20261127/term-repeat-e0944680e7ee.json) · [向外单次移动](../artifacts/mapped-pointer-20261127/term-repeat-e933cb820418.json) · [贴屏幕上沿的对照](../artifacts/mapped-pointer-20261127/term-repeat-ddbc84011a4d.json)

Host `4569a7a` 在成功投递鼠标移动时保留实际提交给 Windows 的坐标，用这个坐标关联松手后观测到的原窗平移。沿用上述客户端、起点和单次移动轨迹，向外请求 (−44, −22) 时，Windows 源窗和本地映射的四边都实际平移了 (−44, −21)。向内请求 (−44, +22) 时，两端均平移 (−44, +22)。两次松手后远端按键和捕获均已释放，再点击另一标签均能切换。[双机回执](../artifacts/mapped-pointer-20261127/centered-4569a7a.json)

工作站使用的普通客户端 `afeb5db` 与 Host `4569a7a` 重做上述两次拖动，四边位移、松手和后续点击均通过。普通客户端与旧 Host `8bdf82f` 也在空闲测试配对上完成了打开已有窗口、首帧后转焦和关闭映射。[普通包拖拽回执](../artifacts/mapped-pointer-20261127/centered-4569a7a-normal.json) · [新客户端与旧 Host 的对照](../artifacts/mapped-pointer-20261127/mixed-workstation-versions.json)

工作站切换时，旧 Host 通过原配对返回的 `Status` 中附件数为 0，输入租约仍是 `Releasing(5)`。新客户端自动重连后能列出原有窗口，但打开已有文本窗口时，Host 报告鼠标捕获已越过原输入范围，前一窗口的输入清理尚未完成。检查此类问题时，应同时核对新映射和旧输入租约。[只读租约](../artifacts/mapped-pointer-20261127/workstation-afeb-lease.json) · [原测试窗口的打开回执](../artifacts/mapped-pointer-20261127/workstation-afeb-oldhost/workstation-smoke.json)

### Terminal 标签换序时的画面和松手

用有两个可区分标签的原生 Terminal，同时记录源桌面和映射窗口的标签栏。按住第一个标签，经过第二个标签中心，在其右半部停一下再松手。另测快速经过右边界的路径。用两端实测客户区换算指针位置，记录按住期间的两处画面、松手后的标签顺序，以及下一次能否打开原有窗口。

- UI2 客户端 `afeb5db` 与 VIEW2 Host `4569a7a` 均使用正式包。在 96 DPI、一比一显示时，指针停在第二个标签宽度的 72% 处。源桌面可见跟随指针的标签，映射里只看见留在原栏中的内容。松手后两端都由 A、B 变为 B、A，原窗位置保持不变，按键和捕获均已释放。过程截图左右分别来自源桌面和映射窗口，不能据此单独认定拖影由哪个 HWND 提供。[按下、悬停和松手的并排画面](../artifacts/mapped-pointer-20261127/tab-visual-client-inner-57316d368507/phases.png)
- 同一配对向第二个标签右边界外 3 像素快拖时，客户端在物理松手前已失去这个映射。远端指针停在标签中心，采样结束时已持续按住超过 20 秒，Windows 的拖动窗口仍持有捕获。源 Terminal 根窗存活；稍后原测试窗重新成为前台且位于原落点时，实验机在原地单独抬起左键，捕获释放，同一个双标签窗口可以再次映射。这是实验机现场恢复，自动向后来经过指针的窗口补发松手仍会改变投放对象。[两端轨迹、窗口身份与恢复记录](../artifacts/mapped-pointer-20261127/tab-visual-client-past-bf5e264299c6/)

在同一台 VIEW2 上直接向原生 Terminal 输入鼠标移动作对照，慢拖到第二个标签的右半部会换序，拖过右边界的一次操作则拆出了第二个真实根窗。随后在映射的换序路径上，以 Windows Graphics Capture 分别开启和关闭 `IncludeSecondaryWindows` 捕获同一原窗。两路各收到 32 帧，按住时两路都只有原栏和空位，而同一手势的源桌面上可见拖动中的标签。验收时要在松手前同时取源桌面、原窗捕获和客户端的画面，另行核对释放与下一次输入。[原生换序](../artifacts/mapped-pointer-20261127/tab-visual-source-inner-1b272ccad5cc/phases.png) · [原生拆窗](../artifacts/mapped-pointer-20261127/tab-visual-source-past-18088674c705/phases.png) · [两种窗口捕获的同位置画面](../artifacts/held-text-motion-20261128/tab-strip-wgc-01/inner-02/inspect.png)
### 拖窗后的点击与系统通知

在普通双机配对上，从同一处标题栏拖动 12 步，合计向左 270、向下 132 像素。旧 Host 把 Terminal 客户区左边移到了屏幕外 140 像素。映射仍画出完整标签，点击第一个标签中心时，其源屏幕坐标为 −12，选中项没有变化。点击同一个标签还留在屏内的部分则成功切换。在已取得前台的同一窗口，Host `498cb82` 将客户区左边停在屏幕坐标 0，纵向仍走完 132 像素，两端位移一致，松手后的点击成功。[旧版轨迹](../artifacts/mapped-interaction-20261128/current-trial.json) · [同一标签的可点击部分](../artifacts/mapped-interaction-20261128/click-visible.json) · [屏幕边缘的双机对照](../artifacts/mapped-interaction-20261128/constrained-focused-trial.json)

ID4 的另一轮把指针请求推进到屏幕坐标 −18。旧版拒绝了这一步并取消按下，源窗随即回弹。在 `6bf6d4f` 上同一根窗仍持有按键与捕获，沿边继续移动、转回屏内、松手。随后在新画面上点击第一个标签，源窗口确认选中了它，分离时捕获和按键都已释放。已经位于屏外的任意窗口仍须单独验证。[旧版拒绝](../artifacts/drag-surface-20261128/run-21a9c705b4ad/results/events.jsonl) · [沿边移动、返回及下一次点击](../artifacts/drag-surface-20261128/run-80d0d4d2dd4a/results/events.jsonl)

屏幕内有独立的中断路径。在同版双机的无边框 WinForms 窗口尝试向右下拖动 (+137, +65) 时，映射停在 (+68, +32)，源窗回到原位。第 117 号移动使用的画面与实测窗口位置修订都是 7，布局修订都是 1，输入修订从 224 变成 225。其后同一窗口实收左击、右击和一格滚轮。该次日志没有记录触发修订的事件类型。ID4 的 Terminal 对照记录到了窗口移动后送达的根窗位置通知（`EVENT_OBJECT_LOCATIONCHANGE`，对象为窗口自身）；测试这一时序要同时记录呈现的几何、源窗口实测位置、原生捕获和通知。[WinForms 双机回执](../artifacts/mapped-interaction-20261128/mouse-native-6bf.json) · [ID4 通知和位置采样](../artifacts/drag-surface-20261128/run-a5c5b7c06015/results/host.stderr.log) · [Windows 事件定义](https://learn.microsoft.com/en-us/windows/win32/winauto/event-constants)

在相同 WinForms 夹具上，加上通知记录后的三次操作都走完了 (+137, +65)。记录显示同一源窗口自身发出了位置通知，窗口快照与通知的到达顺序可交错；原失败请求没有这层记录。回归另固定一帧已经移动到中途的画面，验证只收到该根窗位置通知时能否继续，并以失去捕获和其他原生状态变化作对照。[WinForms 根窗口通知](../artifacts/mapped-interaction-20261128/pad-observation.jsonl)

在 ID4 的两次真实 Terminal 拖窗中，第五步后固定一帧，确认原窗仍在系统移动循环并持有捕获，再人为补发一条该窗口的位置通知。两次的输入修订均为 34→35，位置修订 6、布局修订 1、窗口与客户区四边在通知前后完全一致。用保留的帧发送第六步时，正式包 `6bf6d4f` 拒绝并回弹；`d744a94` 走完 12 步，松手后点击标签 A 生效。将通知换成窗口状态变化，`d744a94` 在同一步拒绝并释放按键与捕获。这一对照证明迟到的位置通知足以触发旧故障，也验证了按通知类型区分的路径。[旧版](../artifacts/drag-surface-20261128/run-09225fc0a849/results/events.jsonl) · [修正版](../artifacts/drag-surface-20261128/run-401715d6a738/results/events.jsonl) · [状态变化对照](../artifacts/drag-surface-20261128/run-3e27a3b6236a/results/events.jsonl)

普通 UI2/VIEW2 使用 `6bf6d4f` 客户端和 `d744a94` Host，WinForms 窗口三轮均实际移动 (+137, +65)，随后左击、右击、滚轮到达源应用。紧接拖窗松手就发下一次左击的两个额外用例仍出现回弹或遗漏左击，Host 没有记录持键移动被拒；这两次结果需要分别沿新按下的路径核对。[常规操作](../artifacts/mapped-interaction-20261128/paired-d744-mouse-3.json) · [紧接松手的第一轮](../artifacts/mapped-interaction-20261128/paired-d744-immediate-1.json) · [第二轮](../artifacts/mapped-interaction-20261128/paired-d744-immediate-2.json)

在其中一次紧接松手的左击中，UI2 已收到前一笔松手的成功回执 245，新左击在映射 23 上发起只读命中查询 249。查询失败时，新按下尚未发往源应用；客户端随后呈现了更新的画面。Host 将同一组可交互窗口的旧画面标为 `StaleGeometry`，错误携带原查询和映射窗口的标识。客户端可以等新画面实际显示后再查询该点。映射已退役、窗口成员或前台归属改变、点在另一个窗上，均不能凭此恢复输入。已经送出的鼠标按下沿用原有回执。这条记录解释该次漏点，普通拖动途中回弹仍需独立核对。[连续输入日志](../artifacts/mapped-interaction-20261128/trace-immediate.log)

使用同一提交 `8f2c916` 的正式 Host 和客户端，在 UI2/VIEW2 连续五轮拖动 (+137, +65)、松手后立即左击、右击、滚轮。每轮源应用都记录了完整位移、一次进入和退出系统移窗循环、左键与右键各一次按下和抬起、滚轮 +120。该序列覆盖紧邻松手的下一击。[首轮](../artifacts/mapped-interaction-20261128/joint8f-quick-1.json) · [第五轮](../artifacts/mapped-interaction-20261128/joint8f-quick-5.json)

中途回弹另有实测。用 `8f2c916` 正式 Host 搭配基于 `d744a94` 的诊断客户端，应用窗口回到了起点。附件 8 的移动请求 136 已被接受，当时远端仍记录左键按下。随后 Host 主动报告按键清空、输入失去同步并开始归还控制权，此时客户端仍在同一前台窗口收到物理移动。对文本会话 150 的关闭请求 137 返回“上下文已失效”发生在归还完成之后。定位触发点需结合 Host 的归还路径；单凭这些文本请求的先后次序不能判定原因。[源应用结果](../artifacts/mapped-interaction-20261128/state-immediate-1.json) · [输入与控制权时序](../artifacts/mapped-interaction-20261128/state-events.log)

另一轮在普通 96 DPI 测试窗内连续往返拖动。源窗口原本没有边框。在位置从 (347, 204) 移到 (352, 206) 时，旧 Host 先读取了移动前的外框，再读取到了移动后的客户区。紧接着向 Windows 一次查询两个矩形，两者的左上角都是 (352, 206)。错误采样及随后的恢复把布局版本从 1 推进到 3，Host 因此在左键仍按下时拒绝移动请求 66 并归还输入。应用退回原位，客户端停在偏移 (+42, +20) 的位置。[源端逐次采样](../artifacts/mapped-interaction-20261128/tear-baseline-1-host.log) · [双机轨迹](../artifacts/mapped-interaction-20261128/tear-baseline-1-pace.csv)

`2893bb7` 改用 `GetWindowInfo` 一次读取物理屏幕坐标下的窗口和客户区。原有布局、焦点和输入有效性检查继续使用这一观测。在独立的 192 DPI 测试桌面上，一条线程只平移测试窗口，另一条线程读取实际窗口快照。旧实现的 20 轮中有 2 轮把纯位移记成了布局变化，修正版 20 轮均保持了布局版本。相同夹具另行验证了真正的尺寸变化会推进布局版本及镜像窗口的客户区边界。[回归测试](../crates/anyremote-windows-control/tests/native_windows.rs) · [旧版记录](../artifacts/drag-surface-20261128/layout-race-01/baseline-rounds.json) · [修正版记录](../artifacts/drag-surface-20261128/layout-race-01/fixed-rounds.json)

在 `2893bb7` 正式双机配对上，短拖后紧接的左击、右击和滚轮在源窗口都有记录。165 个采样点的往返拖动仍会中断。其中一次停了 1453 毫秒，Host 拒绝请求 754 时报告指针位置已过期。[短拖后的实际输入](../artifacts/mapped-interaction-20261128/fixed2893-quick-5.json) · [长拖源端日志](../artifacts/mapped-interaction-20261128/fixed2893-pace-1-host.log) · [客户端外框采样](../artifacts/mapped-interaction-20261128/fixed2893-pace-1-pace.csv)

在同一往返轨迹的九轮诊断中，源端一直在成功提交移动，随后却把刚到队首的移动判作超时。例如请求 265 完成后，266 沿用了这一批最初的截止时间。每个等待事件的输入现从各自入队时起计时；后续移动到达不会延长前一笔的期限。松手继续按顺序处理，明确释放控制权会取消未发送的移动。[连续九个附件的源端记录](../artifacts/mapped-interaction-20261128/native-stale2893-9-host.log) · [队列回归](../apps/windows-host/src/runtime/source_drag/deferred/root_release_tests.rs)

修正排队期限后，同一路径的前三轮都在源端和客户端停到 (+137, +65)，最长连续停顿为 77–80 毫秒。第四轮中，窗口第二次经过 (354, 207) 时，客户区和外框与之前的画面完全一致，布局版本仍为 1，位置版本已从 59 走到 80。Host 拒绝了移动请求 626，源应用取消拖动并回到起点，客户端停在 (+49, +23)。这次拒绝发生在校验位置版本时。[拒绝时的两次测量](../artifacts/mapped-interaction-20261128/per-move-4-host.log) · [两端最终位置](../artifacts/mapped-interaction-20261128/per-move-4.json)

`e13d2d9` 在单次左键按住期间记录由原窗口捕获、已实际送出的平移。源窗口折返到先前画面的位置时，Host 会核对画面与最近成功移动之间直至当前的观测。仅有平移和位置通知，且同一窗口仍在接收这笔原生拖动时，才继续发送移动。中途变化的前台、布局和捕获都会使这项依据失效。普通点击和内容拖放各自检查接收窗口。[控制器](../crates/anyremote-windows-control/src/input.rs) · [折返和中途失效回归](../crates/anyremote-windows-control/src/window.rs)

在 ID4 的 Windows Terminal 里，按住同一个测试窗口，送出移动让它离开位置 6，再回到与位置 6 完全相同的矩形。窗口实际经过三个位置版本 6、7、8。下一次移动引用位置 6 时的画面，旧版 `eaada6f` 在发送前拒绝；`e13d2d9` 接受，随后松手并成功点击标签 A。另一次在折返后发出原窗口的状态变化通知，`e13d2d9` 拒绝了同样的旧画面。三轮结束时 Windows 均报告左键已抬起、鼠标捕获已释放。[三轮正式包与原始事件对照](../artifacts/drag-surface-20261128/translation-return-01/native-comparison.json)

UI2 与 VIEW2 使用同一版本的正式客户端和 Host。8 轮长拖每轮按住左键约 2.6 秒，经过 165 个指针位置，中途折返回起点，最终向右 137、向下 65 个像素。各轮均在松手后立即发送左击、右击和一格滚轮。源窗口实收全部操作，两端窗口的最终位置一致；客户端在松手后 0.3、0.8、1.5 和 2.5 秒的四次位置采样均已到位。长拖期间两次本地外框位置更新之间的最大间隔为 61–79 毫秒。另 3 轮短拖和 3 轮普通速度的拖动也通过。[逐轮回执](../artifacts/mapped-interaction-20261128/final13-checks.json) · [松手后位置采样示例](../artifacts/mapped-interaction-20261128/final13-pace-4-after-up.csv)

另做一次长拖后，在同一客户端桌面打开独立的 WinForms 窗口。该窗口实收左、右键的按下和抬起各一次，滚轮增量为 120；操作前后映射线程均无鼠标捕获或系统移动循环。真实 Terminal 在两次标签换序前后，五个阶段均由选中标签收到预期的英文、退格和回车，后续连续点击 A、B、A 均切换到对应标签。[本机鼠标回执](../artifacts/mapped-interaction-20261128/final13-local-local.json) · [Terminal 收键](../artifacts/mapped-interaction-20261128/final13-terminal.json) · [标签切换](../artifacts/mapped-interaction-20261128/final13-terminal-clicks.json)

UI2 和 VIEW2 随后使用同一提交的正式客户端和 Host 连做 3 轮短拖、3 轮普通拖动和 8 轮长拖。每次长拖有 165 个采样点，从起点到 (+137, +65)，折返起点，再拖到 (+137, +65)。8 轮的源窗口和本地窗口都到达终点；松手后在约 0.3、0.8、1.5、2.5 秒测量本地窗口，每次都仍在终点。长拖期间，本地窗口相邻位置变化之间最长的采样间隔为 61–79 毫秒。14 轮中紧随拖动的左右键和滚轮均由源应用记录。[双机结果](../artifacts/mapped-interaction-20261128/final13-checks.json) · [第八轮松手后的位置](../artifacts/mapped-interaction-20261128/final13-pace-8-after-up.csv)

### 单窗口里的浮动标签

ID4 同窗换序时，系统拖放接收窗口处于隐藏状态，位置在指针移动过程中保持不变。此时外部观测进程取得的系统光标和拖动图像列表都为空，同一观测器可以读到它自己启动的原生图像列表。直接对隐藏接收窗口创建 Windows Graphics Capture 返回 `E_INVALIDARG`；同一操作中源 Terminal 的窗口捕获收到两帧。另一次用 DWM 注册该接收窗口的缩略图成功，系统报告 200×110，实际检查的上方 200×72 区域显示灰色通用窗口图标。完整桌面映射可见原生浮动标签；单窗口映射沿用应用实际输出的标签栏像素，后续通过单独的可见系统窗口取得了原生浮动图像，见下文。[同窗换序与原生对照](../artifacts/drag-surface-20261128/run-46ec73c527b9/results/events.jsonl) · [窗口捕获结果](../artifacts/drag-surface-20261128/run-a01f042ea7b8/results/pixel-status.txt) · [缩略图实拍](../artifacts/drag-surface-20261128/run-5e9bddcdea88/results/thumb-Magenta.png)

### 原生拖影的像素来源

窗口画面应包含应用自己绘制的拖动效果。对于主窗口以外的拖影，先用同一手势比对源桌面、单窗口捕获和松手后的画面。以下两个应用经 Windows 自己完成拖放，浮层均可见，取图方式不同。

| 场景 | 实测结果 |
| --- | --- |
| Windows Terminal 标签换序 | 拖住时 UI Automation 能读到被抓取的标签及其原位置。源桌面上浮动标签已离开该位置，原窗口捕获只显示标签让位。排除原窗口后，桌面合成中仍能看见完整的浮动标签。再排除本次持有鼠标的隐藏窗口，画面逐像素相同。[排除测试对照](../artifacts/drag-visual-20261129/mag-compare.png) |
| 使用 Windows Shell 拖影的 Win32 应用 | 应用给本次 OLE 数据对象设置了双色拖影。投放目标从该对象的 `DragWindow` 格式取到确切句柄，外部采集进程用它取得 80×46 的原生图像。在两种实测桌面底色上做预乘 alpha 合成，图中两色的结果均与桌面逐通道相同。旁观进程能看到窗口出现和移动，本次只有拖放参与方从数据对象读到该句柄。[原生采集和像素校验](../artifacts/drag-image-source-20261129/README.md) · [Shell 拖放格式](https://learn.microsoft.com/en-us/windows/win32/shell/clipboard) |

在独占测试桌面上，给不透明的 Terminal 放置已知底色，用 Windows 放大镜的多个控件同时观察同一块区域。由黑、白两路反推出拖影和透明度，再把结果合成到第三种底色。第一个停点取得 240×32 的原生标签，包含 23 个半透明像素。指针再移动 56 像素，两处标签的像素完全一致。第三路实拍逐通道验证通过，起拖前与松手后均为空。另一次按住时，把其余 137 个枚举到的顶层窗口分组加入排除列表，所有组均保留了同样的拖影。[实测拖影](../artifacts/drag-visual-20261129/terminal-native-tab.png) · [底色复算](../artifacts/drag-visual-20261129/reference-results.json) · [窗口排除对照](../artifacts/drag-visual-20261129/grid-results.json)

在反例中，一个与 Terminal 无关的测试窗口在按住时显现，与鼠标一起移动 56 像素并在松手时隐藏。合成结果混入 112 个该窗口的绿色像素，复算第三种底色依然零误差，平移后也逐像素吻合。[同速移动的无关窗口](../artifacts/drag-visual-20261129/transient-results.json) · [鼠标穿透窗口的对照](../artifacts/drag-image-source-20261129/verification.json)

在半透明源窗口后放置底色会改变用户看到的画面。另在没有底板时直接用窗口捕获取得放大镜输出，排除源和相交窗口后能看见黑底上的标签，此时 570×64 个像素的 alpha 均为 255。下节的独立窗口采集直接保留透明度，可绕过这些桌面取色问题。[半透明窗口实测](../artifacts/drag-image-source-20261129/DragPlane-09e4eaaf18f6/readback/matte.csv) · [无底板的窗口捕获](../artifacts/drag-visual-20261129/no-backplate.png) · [原始 alpha](../artifacts/drag-visual-20261129/raw-alpha29.csv)

#### WinRT 拖影的独立窗口

UI2 安装的 Windows Terminal 为 1.24.11911.0，使用 Microsoft.UI.Xaml.2.8 包 8.2511.26001.0。Terminal 开始拖标签时记录换序状态，在数据包中写入源窗口 ID、PID 和移动意图。WinUI 2 的标签控件把操作交给继承自系统 XAML `ListView` 的列表。公开的后续 XAML 实现展示了默认绘图过程：将被拖元素渲染成位图，连同指针热点交给拖放操作。该源码用于对照；测试机系统 XAML 的精确版本由微软配套符号核实，其中有 `DragVisual::RenderAsync` 和 `CreateSoftwareBitmap`。[Terminal 起拖处理](https://github.com/microsoft/terminal/blob/v1.24.11911.0/src/cascadia/TerminalApp/TerminalPage.cpp#L5560-L5603) · [WinUI 2 控件](https://github.com/microsoft/microsoft-ui-xaml/blob/v2.8.7/dev/TabView/TabView.idl#L201) · [XAML 的位图渲染](https://github.com/microsoft/microsoft-ui-xaml/blob/8b908ce2188aed9b1995e533b2d1d40e54a42184/dxaml/xcp/dxaml/lib/DragVisual_partial.cpp#L63-L105) · [符号版本](../artifacts/drag-source-20261129/symbols.json)

同一次真实换序的 Windows 事件记录中，拖动源和投放目标均为 Terminal；`DataExchangeHost.exe` 记录了 WinRT 拖动开始和投放成功。该进程有两扇不同的窗口。隐藏的 `DragWindow` 接管指针。可见的 `DragVisualWindow` 跨越测试机两块显示器，其 HWND 可供另一个进程直接用 Windows Graphics Capture 采集。代理的配套符号区分了托管图像内容的 `CDragVisual::ContentHost` 和随指针移动的 `CDragVisual::UpdatePosition`。[真实手势事件](../artifacts/drag-source-20261129/source-events.xml) · [进程、窗口和采集结果](../artifacts/drag-source-20261129/README.md)

| 直接采集同一类系统窗口 | 画面对照 |
| --- | --- |
| Terminal 默认标签 | 2944×1080 的透明帧中只有一张 240×32 的标签。7634 个不透明像素全部与显示器捕获一致，另有 29 个半透明像素。移动 56 像素后，标签逐像素相同。[原生标签 PNG](../artifacts/drag-source-20261129/terminal-tab-rgba.png) |
| 另一进程的窗口跟随指针 | 两个停点的显示器画面各有 3120 个该外窗的标记色像素，直接捕获的拖影中均为零。无需改变源窗口的背景。[像素对照](../artifacts/drag-source-20261129/verification.json) |
| 独立 XAML 应用自定义拖影 | 应用从灰色控件开始拖动，提供 84×36 的双色位图。外部采集进程读回两种原始预乘颜色，各 1064 像素，alpha 均为 160。源和目标均报告正常完成。[源端记录](../artifacts/drag-source-20261129/srcxaml-source.txt) · [采集结果](../artifacts/drag-source-20261129/verification.json) |

该方法可用于采用这一系统拖影宿主的应用。Windows 公开了按 HWND 采集的接口；宿主窗口类名及它与某次拖动的关联属于系统实现细节。两款应用松手后该 HWND 都已销毁，采集端缓存仍保留最后的非空画面。另测记事本 11.2605.34.0 标签时，源根线程采样未观察到相同捕获关系，该用例尚未确认拖影来源。[Windows 采集接口](https://learn.microsoft.com/en-us/windows/win32/api/windows.graphics.capture.interop/nf-windows-graphics-capture-interop-igraphicscaptureiteminterop-createforwindow) · [采集及结束状态](../artifacts/drag-source-20261129/README.md)

#### 映射画面中的原生拖影

应用在自身窗口内绘制的内容随原窗口采集。使用 WinRT 系统拖放时，Host 在转发左键按下前记录已有的图层。它根据源窗口的拖动事件或源控件向系统移交鼠标捕获的过程，核对本次手势、接管捕获的系统代理以及唯一新出现的可见图层。应用可以使用默认拖影，也可以为每次拖动提供自己的图像。

媒体进程直接采集这扇窗口的预乘透明图像，按屏幕物理坐标裁到映射画面，在 GPU 上合成。拖影更新可以单独触发视频帧。松手、隐藏、窗口销毁或失去输入授权时，Host 撤销该图层，刷新画面，并丢弃尚未发出的旧帧。图层只参与绘图，映射的窗口尺寸、鼠标命中区域和可投放目标沿用原来的规则。

发行版 `cf0cef0` 使用 ID4 和 UI2 对照远端原生事件与客户端实际呈现的视频，两台机器均使用 RTX 5090。

| 操作 | 客户端画面与源端结果 |
| --- | --- |
| Terminal 标签拖过正文，再回到标签栏 | 两个停点之间鼠标移动 185 像素，图中的标签也移动 185 像素，途中采到 7 个不同位置。单独在栏内横拖后，同一扇源窗口的标签从 A/B 换为 B/A。[正文上方的真实标签](../artifacts/drag-visual-release-20261129/dv-cf-term-body/019.png) · [移动采样](../artifacts/drag-visual-release-20261129/cf-term-body.json) |
| 在 Terminal 标签栏空白处松手 | 标签与鼠标均平移 150 像素。松手后第 16 毫秒仍见上一帧，第 64 毫秒已清除，随后的 811 毫秒没有再出现。[客户端逐帧采样](../artifacts/drag-visual-release-20261129/cf-term-clear.json) |
| 后台首点另一款 XAML 应用并拖动 | 从灰色控件按下，出现应用自定义的半透明双色图。鼠标和图像都移动了 (170, 15) 像素。松手后第 15 毫秒已清除。另一次短拖在按下后 469 毫秒松手，第 63 毫秒已清除。两次源应用都收到了投放并释放鼠标。[首点像素](../artifacts/drag-visual-release-20261129/cf-xaml-cold.json) · [短拖采样](../artifacts/drag-visual-release-20261129/cf-xaml-quick.json) · [源应用事件](../artifacts/drag-visual-host-20261129/paired-cf0cef0/xaml.log) |
| 无关窗口在拖影旁随鼠标移动 | 在源桌面 13 个位置实测到另一进程的青色窗口。客户端 66 帧中都未出现该标记色，双色拖影仍随指针移动，源应用完成投放。[源桌面读数](../artifacts/drag-visual-host-20261129/paired-cf0cef0/foreign-mark.csv) · [客户端像素](../artifacts/drag-visual-release-20261129/cf-xaml-mark-foreign.json) |

该实现覆盖映射画面内、能够归属到本次手势的 WinRT 系统拖影。经典 OLE 的独立拖影需要另外取得与本次操作关联的图层。只识别到鼠标捕获或同名窗口时，仍显示原窗口的画面。

### 换序后的键盘输入

在普通双机配对上，用两个标签分别读取自己控制台的输入。每次在映射窗口输入
`qa49`、退格、`2` 和回车，由源标签校验收到的内容为 `qa42`。分别在打开映射、
点击正文、第一次换序松手、点击另一个标签、第二次换序松手后输入，期间保持同一映射。
客户端使用英文键盘布局时，五次均由当时选中的标签收到完整内容，两个标签都收到过输入。
两次换序后源端左键已抬起，鼠标捕获已释放。[双机连续输入回执](../artifacts/window-ordinals-20261128/terminal-32adfedbb1094f02b2b73d599e1f2a8a.json)

上述双机步骤在发键前会读取源窗口状态。另在没有运行 AnyRemote 的 ID4 上，把字母 L 紧接在鼠标松手后发出。
一次同窗换序中，原先选中的 B 收到了 L，随后 A 收到了 M；单独一次快拖中，Terminal 把 A 拆成新的前台窗口，原窗口只剩 B，这次 L 也到了 B。
验收紧邻松手的按键时，分别记录每个标签实收的键、松手后的窗口归属和稍后的输入，并核对客户端对每个按键只按原顺序转发一次。
[同窗换序时的收键](../artifacts/terminal-post-drop-20261128/run-dfff1ad2b55c/results/events.jsonl) · [拆出新窗时的两扇窗口](../artifacts/terminal-post-drop-20261128/run-99eeb4443d39/results/events.jsonl)

复现字母没有直接出现时，需要同时记录两端焦点窗口的输入法状态。在同一次测试中，
客户端最初为拼音中文模式，源 Terminal 为拼音英文模式。源端直接输入可得到上述字符；
通过映射输入时，前面三个键成为两项 Unicode 输入，后续数字、退格和回车到达了同一标签。
单独切换测试映射窗口到英文布局后，源端实收的七个按键与直接输入逐项相同。
该对照覆盖应用收键和焦点归属，拖动中的画面另按上一节验收。[两端输入状态与原生收键](../artifacts/window-ordinals-20261128/layout-comparison.json)

## 拖出映射窗口后的真实落点

在 A9457 的发行包 `cf0cef0` 上，Terminal 同窗换序后再次从原窗拖出标签。Host 已将系统拖影关联到左键按下 1135。第 1179 笔移动越过源客户区时，Host 拒绝移动并尝试归还输入。Windows 仍把鼠标交给这笔拖动的系统窗口，左键保持按下。现场核对前台和光标仍在原 Terminal 后，执行了一次测试恢复用的原位松手，Windows 拆出一扇新窗，左键和捕获均已释放。这次原位恢复不能证明用户的窗外落点得到了执行。[Host 拒绝的请求](../artifacts/drag-outside-20261129/a9457-host.jsonl) · [恢复后的两扇根窗与输入状态](../artifacts/drag-outside-20261129/native-after.json)

客户端在物理移动和松手时分别记录当前可见的落点。每次命中测试的 `supports_source_landing` 要求 Host 同时支持按序松手。协商成功后，有符号位移沿用按下时的坐标基准，落点单独带上实际 DOWN 的请求号，以及当前命中的源映射、画面版本和像素。窗外、遮挡或另一扇映射都报告无目标。即使窗口还保有鼠标捕获，或者松手前没有新的移动消息，也以 UP 本身的落点为准。旧版不发送这些附加观测。[协议和校验](../crates/anyremote-session/src/protocol.rs) · [源窗口手势的发送和收尾](../apps/debug-client/src/client_pointer.rs)

配对回归分两次实际松手。一条路径穿过边界后回到源应用的有效目标，在该目标松手并核对一次原生 Drop；另一条在窗口外松手，分别核对投放结果、远端左键、系统捕获以及能否立即开始下一次交互。单看本地按钮变为抬起或拖影消失不能判定完成。旧发行包的 XAML 往返对照中，UI2 保持本地捕获，经 884 像素宽画面的右侧到达 x=930，再回到 (560,225) 松手，源应用实际收到一次 Copy。[UI2 物理轨迹](../artifacts/mapped-drag-exit-20261129/de-base-xaml-out-back/local-outcome.json)

Host 从 `ad6249d` 起，已确认的原生拖动离开源窗口时保留此次按下，回到窗口后继续传递。配对测试中，指针从 Terminal 左边界拖出，再回到标签栏的 (48,24) 松手。原窗口中的标签从 A/B 变为 B/A，源端左键抬起，两端均已释放捕获。[客户端轨迹](../artifacts/mapped-drag-exit-20261129/de-term-cf5-return/local-outcome.json) · [源窗口实序](../artifacts/drag-outside-20261129/paired-return.json)

在 `a16e9ec` 客户端与 `7614350` Host 的发行包上，直接在宽 1113 像素的 Terminal 映射右侧 (1190,125) 松手，仍复现远端鼠标卡住。客户端物理左键和捕获均已释放，源端指针停在原窗口内，左键仍按下，系统拖放窗口仍持有捕获。当前 Host 仅支持回原窗口完成这笔拖动，尚未通告无目标落点能力。共享桌面中，另一扇窗可以在鼠标静止时收到 DragEnter。在原位置补发松手可能投到用户没有选择的位置。[物理松手](../artifacts/mapped-drag-exit-20261129/de-final-terminal-outside-drag/local-outcome.json) · [同时读取的源端状态](../artifacts/drag-outside-20261129/paired-outside-up.json)

### 独立映射窗口的位置和前后顺序

客户端从每扇已呈现的映射窗读取客户区的物理像素和本机前后顺序，以当前选中窗口为原点发送相对布局。Host 只移动同一连接中已附着的独立窗口，保留各自尺寸，并回读实际位置和顺序。拖动中本地鼠标仍由起点窗口捕获，每条采样同时保留相对起点的有符号位移，以及指针下方那扇映射窗自己的画面编号和像素。移入两窗之间的空隙时，采样的目标为空。

发行包 `52b1289` 在 UI2 和 ID4 上分别映射两个独立测试进程 A、B。两窗重叠时，两端客户区原点差同为 (350,105)。交换本地前后顺序，远端物理像素 (898,363) 先命中 B，再命中 A。两窗拉开后，原点差同为 (975,100)，远端 (703,378) 落在两窗之间。未映射的第三扇窗口始终处于原位。[本地交换顺序](../artifacts/mapped-window-layout-20261130/layout-overlap-a-01.json) · [远端先命中 B](../artifacts/mapped-layout-20261130/overlap-b-01.json) · [随后命中 A](../artifacts/mapped-layout-20261130/overlap-a-01.json) · [空隙](../artifacts/mapped-layout-20261130/gap-01.json)

同一版本上，从 A 正文 (160,125) 拖到 B 正文 (140,105)，该点换算到 A 为 (1115,205)，A 的控件实际收到 (519,205) 的松手。另一次拖到空隙，预期 (695,180)，实收 (519,180)。519 是 A 宽 520 像素的最后一列。回归须对照应用实际收到的坐标和松手后的原生捕获。[跨窗轨迹](../artifacts/mapped-window-layout-20261130/layout-baseline-over-b-01.json) · [空隙轨迹](../artifacts/mapped-window-layout-20261130/layout-baseline-gap-01.json)

在验证分支 `codex/mapped-source-landing-viewer-3011` 上，两台测试机分别运行客户端 `5654246` 和 Host `8cd612a`。从持有鼠标捕获的 A 拖到另一进程的映射窗 B，在 B 客户区 (140,105) 松手。Windows 将这笔 UP 送给持有捕获的 A，A 实收 (1115,205)，与两窗的位置差完全一致，B 没有收到额外的点击。早一版客户端已在本机命中 B 的视频窗口，却在发送阶段要求落点属于 A，导致 Host 只收到一次提前清理。回归覆盖从实际按下、经过空隙到 B 的移动和松手进入发送队列的过程。[客户端物理轨迹](../artifacts/mapped-window-layout-20261130/layout-565-release-to-b-01.json) · [源窗口实收事件](../artifacts/mapped-layout-20261130/paired-release-b-01.json)

同样从 A 起拖，在本机空隙松手时，A 应对应的坐标为 (695,180)，实际收到旧位置 (507,160) 的清理 UP。此后远端左键与两处捕获均已释放，下一次点击 B，B 正常收到 (160,125) 的按下和松手。该结果仅验证后续点击可用，空隙处的原生松手仍未实现。[空隙上的物理松手](../artifacts/mapped-window-layout-20261130/layout-565-release-gap-01.json) · [A 的清理位置](../artifacts/mapped-layout-20261130/paired-release-gap-01.json) · [B 随后的点击](../artifacts/mapped-layout-20261130/paired-release-next-click-01.json)

同一对发行包还单独测试了 Windows Terminal。仅映射一扇含 A、B 两个标签的普通窗口，选中 B，从客户区 (368,25) 起拖，在 1113 像素宽的画面右侧 (1185,125) 松手。客户端实际左键已抬起，本地捕获为零。源端光标停在原窗口内，两个标签仍在原窗，远端左键仍按下，两条输入队列仍由系统拖放窗口捕获。这个版本没有解决 Terminal 在本地空白处松手。[客户端鼠标和捕获回执](../artifacts/mapped-drag-exit-20261129/de-layout-565-term-out-01/local-outcome.json) · [松手后的原生窗口和按键](../artifacts/mapped-layout-20261130/terminal-gap-01/after-outside.txt)

### 松手所在的像素和拖放操作的终态

验证分支客户端 `1bb72c7` 将一次物理松手、屏幕坐标和当时指针下的映射作为同一条事件入队。这样在按下仍等待命中回执时快速松手，也能用按下那一刻的坐标系换算终点。如果最后一步位移只出现在松手事件中，先发送这一步，再发送 UP。如果指针没动、下方窗口换了，UP 携带此刻的落点。原生窗口回归覆盖 A 持有鼠标捕获、在 B 上松手，发送回归同时检查 A 的有符号坐标和 B 自己的画面像素。[原生窗口回归](https://github.com/vilicvane/anyremote/blob/1bb72c7fd8656c02e931ab2a72ad8999c1c07a5d/apps/debug-client/src/viewer_popup_test.rs) · [输入发送回归](https://github.com/vilicvane/anyremote/blob/1bb72c7fd8656c02e931ab2a72ad8999c1c07a5d/apps/debug-client/src/core/tests.rs)

远端另用自有 WinRT 源直接检查操作结果。指针已经停在接受 Copy 的区域时，源应用对这一笔 `StartDragAsync` 返回的对象调用 `Cancel()`。目标收到 Leave，源收到 `DropCompleted(None)`，鼠标捕获已清，左键在真正松手前仍按着。旧操作的取消请求到达下一笔时，测试源忽略它，新操作正常 Copy。外部进程用源窗口和子窗口向 Windows 取得视图管理器，两个管理器都未提供源应用持有的异步操作接口。普通 Terminal 仍缺少该操作的可用外部入口。[源操作、Drop 和后续按键](../artifacts/source-drag-end-20261130/native-operation-03.log) · [外部进程的接口实测](../artifacts/source-drag-end-20261130/peer-interop-03.log)

UI2 和 ID4 在同一扇测试窗、同一次连接中连续操作。第一笔拖回窗内接收区，应用收到一次 Drop、结果 Copy，随后文本框收到数字 6。第二笔在宽 884 像素的映射右侧 (960,180) 松手。远端指针还在起点，左键按下，系统持有捕获。Host `4cc8c35` 拒绝的是移动请求 78，并报告清理未完成。测试用的源应用随即应实验指令取消这笔操作，未发生 Drop，无需人工补 UP，原映射的下一次点击和数字 6 到达了文本框。第三笔全程在窗内，移动请求 94 同样被拒绝，也需要源应用取消。两笔首拒都发生在实际投放前。这三个结果分别验证普通投放、源配合后的恢复，以及仍可复现的输入中断。[客户端窗外松手](../artifacts/mapped-drag-exit-20261129/source-operation/de-end-v2-out-01/local-outcome.json) · [应用三笔结果](../artifacts/source-drag-end-20261130/paired-02-source.log) · [Host 拒绝原因](../artifacts/source-drag-end-20261130/paired-02-host.log)

#### 第一笔移动的原生坐标

在 ID4 的 2944×1080 双屏桌面上，控制库将按下位置换算为屏幕物理像素 (203,216)，Windows 实际把光标落在 (203,215)。下一笔移动因起点不一致被拒绝。只移动鼠标也能复现此偏差。在相同虚拟桌面、相同输入值下，调用线程不感知 DPI 时，使用像素中心的 8 个点中有 6 个偏移。用每显示器 DPI 感知 V2 调用 `SendInput`，5 组取值各测 8 个点，40 次实际光标位置均等于请求值。[首笔移动的原始读数](../artifacts/source-drag-end-20261130/first-motion-02.trace.log) · [线程 DPI 和实际光标位置对照](../artifacts/source-drag-end-20261130/pixel-awareness-01.log)

Host `e410b68` 在实际提交绝对鼠标输入时保留物理像素上下文。修正后，在同一 WinRT 测试应用上连续两笔窗内拖放都收到 Copy，其中一笔紧接着文本输入。另两笔起点坐标准确，在处理 Windows 拖动开始事件时被拒绝。两次事件的系统时间戳都与 Host 建立观察的时刻相同。复测时须分别记录物理落点、事件顺序、应用的投放结果和下一次输入。[修正后的坐标](../artifacts/source-drag-end-20261130/dpi-fixed-eight-pixels.log) · [四笔操作结果](../artifacts/source-drag-end-20261130/dpi-fixed-first-motion.log) · [事件与按下的时间戳](../artifacts/source-drag-end-20261130/dpi-fixed-first-motion-events.log)

用客户端 `1bb72c7` 和 Host `e410b68` 在双机上重复同窗测试，第一笔落在 (628,313)，源收到一次 Drop 和 Copy，随后收到数字 6。第二笔在准确的起点 (203,216) 停住，Host 拒绝移动请求 78，原应用取消这笔操作后才释放捕获。这次正式包的回执记录了首拒和坐标，未记录原生事件相对于按下的时间戳。[两笔操作的源端结果](../artifacts/source-drag-end-20261130/paired-03-source.log) · [源端鼠标状态](../artifacts/source-drag-end-20261130/paired-03-snapshots.jsonl)

同一对发行包上另外只映射一扇原版 Terminal。在 1113×627 的映射右侧 72 像素松手，客户端的落点为 (1185,125)。Host 收到同一按下 29 的松手请求 68，目标为空，在已确认的布局外，返回清理未完成。此时原窗口仍有 A/B 两页，源端光标停在屏幕 (1283,302)，左键按下，两条输入队列仍由同一个系统窗口捕获。实际松手已传到 Host，这一笔在远端投递前被拒绝。[客户端实际松手](../artifacts/mapped-drag-exit-20261129/de-end-e410-term-out01/local-outcome.json) · [Host 的松手回执](../artifacts/source-drag-end-20261130/terminal-e410-host.log) · [Terminal 的标签和捕获](../artifacts/source-drag-end-20261130/terminal-e410-out.jsonl)

#### 打字后重新起拖

Host `83cfd7c` 在 Windows 确认接收按下之后，对该源线程新建一份原生拖放开始事件订阅。同一时钟刻度的开始事件还须得到这份订阅确认。专机的源应用连续 12 次在自身窗口内收到 Copy，每次投放后都收到了数字 6。[控制器对照](../artifacts/source-drag-end-20261130/after-submit-01-controller.log) · [源应用回执](../artifacts/source-drag-end-20261130/after-submit-01-source.log)

两台机器上的独立映射测试覆盖 8 次真实投放，包括在接收区折返、按下后约 0.45 秒松手，以及单独平移本地窗口。源应用收到了 8 次 Copy 和 8 次数字 6。第一笔投放后媒体配置超时，重新打开同一源窗才送达第一个 6；此后 7 笔在同一映射中连续完成。原版 Terminal 的标签从窗口左侧拖出去再拉回栏内松手后，原窗由 A/B 换为 B/A，源端左键和捕获均已释放。此轮也发生了媒体配置超时，重新映射后仅选中的 B 收到 6。[逐笔结果](../artifacts/mapped-drag-exit-20261129/source-operation/paired-83c-results/results.json) · [首次映射结束原因](../artifacts/source-drag-end-20261130/paired-04-first-retirement.log) · [Terminal 换序](../artifacts/source-drag-end-20261130/terminal-83c-return.jsonl) · [重新映射后的输入](../artifacts/source-drag-end-20261130/terminal-83c-remap-key.jsonl)

为定位媒体配置超时，在同一源码的诊断包中记录每条配置从发出到应用的时点。原版 Terminal 四次拖动中，添加和移除拖影的配置均收到确认，包括新 Host 和新媒体进程启动后的首次拖动。最后一笔松手后，原映射中的 B 再次收到数字 6，A 的输入记录为空。两次发行包故障只留下配置超时记录，同期 Windows 应用程序事件和错误报告也未记录调用位置。具体阻塞在哪一步仍待定位。[前三笔的配置回执](../artifacts/source-drag-end-20261130/media-83c-qa01/warm-three.log) · [新进程的首次拖动](../artifacts/source-drag-end-20261130/media-83c-qa01/cold-control.log) · [同一映射松手后的输入](../artifacts/source-drag-end-20261130/media-83c-qa01/cold-source-key.jsonl) · [系统错误记录查询](../artifacts/source-drag-end-20261130/media-83c-qa01/application-metadata.json)

## 完整桌面里的窗外松手

通过远端组菜单打开一台显示器后，应用外的桌面像素也属于这张映射。客户端在移动和松手时核对本地鼠标实际覆盖的视频表面，先交付最后一步移动，再交付同一落点的松手。鼠标被本地窗口遮住或离开显示器画面时，客户端请求清理当前输入。这项操作沿用完整桌面的授权范围。[原生鼠标采样](../apps/debug-client/src/viewer_pointer.rs) · [落点和画面版本](../apps/debug-client/src/drag.rs)

在 UI2 与 ID4 的两个发行包上，客户端 `d980d17` 把 Terminal 的 B 标签从 (576,233) 拖到 (1500,331)，越过原窗口右边 171 像素，到达终点随即松手。Host `b40879b` 上，原窗口只剩 A，新窗口只含 B。远端指针停在实际落点，左键和鼠标捕获均已释放。随后在新窗口点正文、按数字 6，只有 B 收到。[本地物理操作](../artifacts/drag-release-desktop-20261129/paired-display-fix408-terminal-release01/result.json) · [松手后的原生窗口](../artifacts/terminal-refusal-baseline-20261129/read-final-term-up.jsonl) · [两个标签分别收键](../artifacts/terminal-refusal-baseline-20261129/read-final-term-key.jsonl)

同一对发行包下，一款独立的 XAML 应用把拖动项放回自己的接收区，收到一次 Drop，结果为 Copy。再次把拖动项放到桌面空白处，应用报告 None，没有第二次 Drop。两笔松手后均在远端核对了鼠标位置、左键和捕获。[应用收到的两次结果](../artifacts/terminal-refusal-baseline-20261129/final-xaml-none.log) · [空白落点的原生状态](../artifacts/terminal-refusal-baseline-20261129/landing-final-xaml-none.json)

早一轮 `0470315` 的真实拖动在越过同一右边界 3 像素处停住，客户端已在 (1500,331) 松手，远端仍按着左键。回归保留这笔失败，以区分应用拆窗和人工恢复后才出现的新窗。[人工恢复前的现场](../artifacts/terminal-refusal-baseline-20261129/candidate-released.jsonl)

同一位置还可能先后显示两扇属于同一应用的窗口。双机回归让 XAML 的普通预览面板在悬停后自行收起。客户端在同一像素采到下方正文的颜色后保持指针不动，然后在 (668,386) 松手。旧 Host `6033b1a` 此时仍用已收起的面板判断落点，拒绝了第 244 个请求，远端左键仍按着。Host `b40879b` 对这次真实松手重新检查所选显示器当前的落点，应用收到一次 Drop，结果为 Copy，两处鼠标捕获均已释放。[旧版拒绝记录](../artifacts/terminal-refusal-baseline-20261129/rel-preview-rejected.log) · [新版客户端实际画面采样](../artifacts/drag-release-desktop-20261129/paired-display-fix408-panel-up01/panel.json) · [应用回执](../artifacts/terminal-refusal-baseline-20261129/preview-fixed.log) · [新版远端输入状态](../artifacts/terminal-refusal-baseline-20261129/landing-preview-fixed.json)

## 应用新窗口的自动映射

打开一扇独立应用窗口后，客户端记住该实例已在目录中的窗口。应用随后创建的可见独立窗口各自向 Host 申请映射，收到实际首帧后才显示。关联使用当前连接的应用授权，或同一进程 ID 与创建时间。已打开的其他窗口留在启动器中，菜单和附属层继续随原窗口呈现。同时打开的窗口映射上限仍为四扇。用户主动关闭此实例最后一扇映射时，客户端停止跟随。

窗口自然销毁时，实例可以暂时没有任何映射。一次真实单标签拆窗中，第 93 次目录发布关闭旧 B，客户端随即查到了一份缺少 B 的完整列表，第 116 次发布才出现新 B。客户端跨过这个空档等待实例后续的窗口事件。用两个发行包再次操作，旧窗口 16 和新窗口 289 分属不同的应用授权 ID。源端确认新 B 属于同一进程并已释放鼠标，客户端只自动映射新 B，画面可读到标签专属的正文。[旧版有序事件](../artifacts/drag-outside-20261129/follow-trace-01/replacement.jsonl) · [源端窗口及捕获](../artifacts/drag-outside-20261129/paired-final-replacement.json) · [客户端实际画面](../artifacts/mapped-drag-exit-20261129/de-final-single-picture/before.png)

在普通多窗口编辑器中，从映射的编辑窗口按 Ctrl+N，新窗口在本地前台显示，原有其他窗口保留在列表。切回启动器后，再从源端新建窗口，三扇映射均保持后台。手动关闭所有编辑器映射后再创建第八扇编辑器窗口，启动器列出了它，本地仅保留原有的 Terminal 映射。[编辑器实际画面](../artifacts/mapped-drag-exit-20261129/de-final-editor-picture/before.png) · [后台窗口与前台状态](../artifacts/mapped-drag-exit-20261129/de-final-background-inventory/geometry.json) · [发行包验收记录](../artifacts/mapped-drag-exit-20261129/follow-acceptance.json)

## 独占工作区内的单窗口拖动

测试时，客户端从启动器只打开一扇带 A、B 两个标签的 Windows Terminal。远端 Host 以 `--desktop --workspace-drag` 授予该独占工作区拖动权限。按下来自 B 标签，窗外的最后一次移动和松手保留有符号的窗口相对坐标。Host 换算为实际显示器像素，在同一次系统拖动上交付松手。Terminal 自己拆出 B 后，新根通过目录和正常的 Attach 自动映射。[工作区授权](windows-session.md)

在两台 Windows 测试机上，先让另一款应用占据远端前台，再从单窗映射的 B 标签向左快速拖出 76 像素。远端收到松手，原根只含 A，新根只含 B。客户端以原窗的实际呈现位置为基准摆放新窗，保留远端两窗之间的相对位移。本地 B 的客户区原点为 (221,17)，A 为 (403,199)。在 B 中第一次点击后立即输入 `6`，源端只有 B 收到。[客户端手势](../artifacts/mapped-drag-exit-20261129/de-rel-e8-left/trace.json) · [新窗位置](../artifacts/mapped-drag-exit-20261129/de-rel-e8-first/geometry.json) · [源端标签与输入](../artifacts/source-drag-feedback-20261130/read-left-key-a.jsonl)

另一次将源窗放在远端主屏右下角，从标签栏拖到副屏的 (1980,673) 松手。客户端当时仍只映射 Terminal。Windows 自然拆窗，左键已抬起，源线程和前台线程均无鼠标捕获。B 自动映射，随后的首次点击和数字也只到了 B。[窗外轨迹](../artifacts/mapped-drag-exit-20261129/de-e8-edge-right/trace.json) · [实际松手位置](../artifacts/source-drag-feedback-20261130/read-edge-release.jsonl) · [后续输入](../artifacts/source-drag-feedback-20261130/read-edge-key.jsonl)

单窗映射还用独立的 XAML 拖放源做了相同物理落点的对照。拖到源窗自己的绿色接收区，应用收到 Copy。两个停点的客户端截图显示灰色拖影依次经过两处像素，松手后两处都恢复底色。随后在窗外 76 像素的 (2908,291) 快速松手，落点显示壁纸时，源操作自行完成并返回 None。把另一个进程的接收窗口放在同一点，重复手势，此次源返回 Copy，接收进程恰好收到一次包含预期测试文本的 Drop。测试期间客户端始终只显示源应用。两笔窗外松手后远端左键与两条输入队列的鼠标捕获都已释放。[拖影逐帧取色](../artifacts/mapped-drag-exit-20261129/source-operation/de-e8-xaml-in-true/visual-samples.json) · [同像素两种投放结果](../artifacts/source-drag-feedback-20261130/paired-workspace-37ef57b.json)

两扇 Terminal 都已映射时，点击后台的 B 并立即打字，需要等 B 的画面与实际前台相符。客户端按下时先确认 B 对应的窗口布局，保留同一笔点击之后的键盘顺序。Host 在提交键盘批次以前若发现窗口目录刚刚更新，会重新观察当前目标。实测连续四次从前台 A 转到 B，B 每次恰好多收到一个数字，A 始终为空。[首次点击](../artifacts/source-drag-feedback-20261130/read-f548-first.jsonl) · [第四次点击](../artifacts/source-drag-feedback-20261130/read-f548-bg3.jsonl)

鼠标可以在选择 B 的第一次按下时直接起拖。实测从后台的单标签 B 向左拖出 62 像素，实际松手点为 (75,278)。原 B 被 Terminal 自己的新根替换，A 保持打开，源端鼠标捕获归零。向上拖过远端所有显示器时，Host 把请求点 (278,-62) 投到最近可达的 (278,0)。Terminal 再次替换 B，新映射的第一次点击后立即打出的数字只到 B。[后台首拖](../artifacts/mapped-drag-exit-20261129/de-f548-cold-left/trace.json) · [真实松手](../artifacts/source-drag-feedback-20261130/read-f548-left-up.jsonl) · [屏幕上缘](../artifacts/source-drag-feedback-20261130/read-f548-top-up.jsonl) · [随后输入](../artifacts/source-drag-feedback-20261130/read-f548-top-key.jsonl)

单标签窗口被替换后，有一次第一次点击时源端光标仍停在上次松手点，B 也没有收到数字。该次未记录普通点击的逐请求回执，原因尚未确定。按相同窗口位置和层序复测，在原样发行客户端连续三次拆窗后，第一次点击均到达新的 B，B 各收到一个数字，A 没有收到输入。第二次在新窗出现后等了 21 秒再点击。[第一次复测](../artifacts/source-drag-feedback-20261130/read-rl548za.jsonl) · [延后点击](../artifacts/source-drag-feedback-20261130/read-rl548zb.jsonl) · [第三次复测](../artifacts/source-drag-feedback-20261130/read-rl548zc.jsonl)

### 拆窗后在两个远端显示器上继续操作

测试从一扇映射的 Terminal 开始，把标签 B 拖到窗外，等目录自动映射新 B，再让 A 和 B 分别位于两个远端显示器。旧 Host 要求所有映射窗口位于同一工作区，第二次从 B 拖出时无法确认布局。在只修正布局的版本上，宽 1113 像素的客户区仍有一部分伸出宽 1024 像素的副屏。指针经过这部分时，客户端仍命中 B，Host 却在交付移动时拒绝了这个屏幕外坐标。两次失败都实测到本地已松手、远端左键仍按下，系统拖放仍持有捕获。[旧版第二次拖动](../artifacts/source-drag-feedback-20261130/read-base-second.jsonl) · [布局已确认时的首个失败请求](../artifacts/post-split-drag-20261130/intermediate-trace.log)

已授权整区拖动时，Host 按每扇窗的实际输出、几何、模式和原生层序确认跨屏布局。窗口超出物理屏幕的帧像素会投到最近的可达像素，移动和松手均使用该点，并在实际投递前核对命中窗口和原生捕获。正常共享模式仍按原窗口授权。两台机器通过独立应用入口实测了以下连续操作。

1. 从双标签窗口拖出 B，随即把两扇源窗分置于两屏。再次从 B 向右拖，经过 B 超出副屏的部分，在本地窗外松手。请求点 (3113,325)，远端实际松手点 (2943,325)。Terminal 替换 B，旧 A 保留，新的 B 独自收到了数字 6。[实际松手](../artifacts/post-split-drag-20261130/final-host.log) · [两窗与输入](../artifacts/source-drag-feedback-20261130/read-g9-key.jsonl)
2. 从新 B 再向左拖回主屏松手。检查替换后的 B 收键，再分别点击 A 和 B 输入。两扇窗口分别记录了各自收到的键。[反向拖动](../artifacts/source-drag-feedback-20261130/read-g9-third.jsonl) · [切回 B](../artifacts/source-drag-feedback-20261130/read-g9-back-b.jsonl)
3. 从副屏 B 拖入主屏 A 的标签栏。Terminal 将两页合并回原 A 根，客户端收回已关闭的 B 映射。在合并后的页面点击、输入，选中的 B 收到一个新数字。以上各笔松手后，远端实际左键和两条输入队列的捕获均已释放。[合并结果与随后输入](../artifacts/source-drag-feedback-20261130/read-g9-merged-key.jsonl)

## 跨映射窗口显示原生拖影

Windows Host 从当前按下所绑定的系统拖影窗口取得预乘 BGRA 像素，同时读取实际光标的形状、热点和可见性。双方协商独立拖影后，Host 将这些数据单独发送，窗口视频继续显示应用自己的内容。客户端在本地鼠标位置绘制一扇不激活、可穿透的透明窗。远端图层包含的禁止、复制等标记随原生像素更新。窗口移动、桌面间隙和目标窗口沿用同一个按下编号。松手、Esc 或捕获撤销会在本地撤掉图层，迟到的数据不能重新显示已结束的拖影。

每笔拖影的采集使用独立子进程。一次双机测试中 Windows 在关闭上一笔 WGC 会话时阻塞，下一笔拖动已经开始。分开采集进程后，同一映射连续完成了投放、取消、再次投放，应用分别报告 Copy、None、Copy。目标进程只收到两次投放。上下两行截图分别来自远端实际桌面与客户端，依次为源窗、桌面间隙和目标窗。[拖影与徽标对照](../artifacts/detached-feedback-20261130/paired-final.png)

两扇映射窗口在本地分开摆放时，远端工作区可能较窄，两扇实际窗口仍会重叠。在显式整区授权的拖动中，如果目标像素被同一布局中的另一扇映射窗口挡住，Host 调整两窗的前后关系，重新核过实际命中才投递输入。实测将原版 Terminal 的 B 标签拖过空白、合并回 A 窗口后，旧 B 映射退出，原窗口保有 A、B 两页。紧接着点正文输入，只有选中的 B 收到数字 6，远端左键及两处捕获均已释放。[两端观测](../artifacts/detached-feedback-20261130/verification.json) · [合并后输入](../artifacts/detached-feedback-20261130/results/read-ovmergekey.jsonl)

### 指针进入另一扇映射窗口

整区授权下，客户端逐次命中本地指针下已呈现的窗口，发送该窗口的 attachment、画面编号和画面内坐标。即使目标没有列入按下时的布局，Host 也能由该连接当前的目标映射还原它的实际像素。最终释放用该目标和已经实际投递的移动做核对。没有命中映射画面时，使用从原按下点算出的有符号位移和可达的工作区像素。该像素的实际接收方由 Windows 决定。

在 UI2 将拆出的 B 页拖过空隙并在 A 页标签栏快速松手时，由源点外推会得到远端 (2590,417)。正式包实际向 A 的画面落点 (984,417) 松手，ID4 上原来的窗口保有两页，随后数字 6 只进入 B 页。WinRT 测试程序向另一进程连续执行投放、取消和再次投放，源应用的结果依次为 Copy、None、Copy。客户端用本地鼠标放置透明层，每次拖动固定正文热点，远端继续提供图像和效果标记。[双机读回](../artifacts/detached-feedback-20261130/semantic-f2be3e2/verified.json)

### 跨过空白后立即松手

在 UI2 的两扇独立映射窗口之间拖动，4K、200% 缩放时，指针从空白直接进入目标标签并立即松手，旧 Host 已经把光标送到正确像素，Terminal 却又创建了一扇窗口。同一条路径在目标上停留 80 毫秒后，Terminal 合并了标签。Windows 接受鼠标移动和目标应用处理悬停是两个不同的时点。[立即松手](../artifacts/detached-feedback-20261130/paired-dispatch16/read-managed-late15.jsonl) · [同一落点稍作停留](../artifacts/detached-feedback-20261130/paired-dispatch16/read-managed-hold8015.jsonl)

系统接管拖放后，Host 在另一扇已映射窗口最后一次实际移动处，给目标处理悬停留出最多 100 毫秒。若真实松手先到，Host 保留这次按下对应的松手请求，到期重新核对接收窗口、捕获和落点，再投递一次。用户可立即放开，本地拖影随物理松手撤销。以两扇原版 Terminal 重放相同轨迹后，B 合并进 A，紧接着输入的数字只到 B。两窗重叠时反向拖动同样合并；把 B 拖到已有 A、C 的窗口中间后，远端读回同一窗内的顺序为 A、B、C，左键和捕获均已释放。[合并及后续输入](../artifacts/detached-feedback-20261130/paired-dispatch16/read-dispatch-keyone16.jsonl) · [重叠窗口](../artifacts/detached-feedback-20261130/paired-dispatch16/read-dispatch-overlap416.jsonl) · [插入两页之间](../artifacts/detached-feedback-20261130/paired-dispatch16/read-dispatch-joined316.jsonl)

同机原生对照中，已有标签的中央和右缘可以合并；松在加号或其右侧的空标题栏，Terminal 会拆出新窗。远端应用决定这些位置的投放行为。[原生标签右缘](../artifacts/detached-feedback-20261130/paired-dispatch16/old-native-physright.log) · [加号](../artifacts/detached-feedback-20261130/paired-dispatch16/old-native-physplus.log) · [空标题栏](../artifacts/detached-feedback-20261130/paired-dispatch16/old-native-physblank.log)

两端采样可交给 [Test-MappedTerminalTabReturn.ps1](../scripts/Test-MappedTerminalTabReturn.ps1) 自动判定。输入为拆窗后的源快照、客户端经过桌面间隙并松手的记录、松手后的源快照，以及点正文输入一个 6 后的源快照。脚本检查原目标 HWND 和进程创建时间、标签顺序、两端鼠标状态，以及只有 B 新增一个 6。将上一段使用的旧版立即松手记录交给同一脚本，会在仍有两扇 Terminal 时失败。

### 目标标签与相邻控件

ID4 和 UI2 在 4K、200% 下仅映射 Terminal 的两扇窗口。客户端指针从桌面间隙直接进入原 A 的可见标签后松手，原 A 的 HWND 保留，标签按 B、A 排列。继续点正文输入 6，仅 B 收到一次。相同路径在目标窗口的加号或其右侧空标题栏松手时，各生成了另一扇仅含 B 的窗口。这些读数只对应本次 Terminal 版本和实测位置。运行回归脚本时可用 `-ExpectedOrder BA` 验证插在 A 左侧。

新 B 出现在目录时，另一扇映射可能仍在调整尺寸。Host 在此期间保留原打开请求，并在操作结束后重新检查窗口身份和授权；原生回归覆盖了这一时序。双机连续拆开、替换 B、再合并的过程中，各次新 B 均自动映射。最后一次合并后的实际按键和两处捕获由同一断言核实。[源窗口与标签](../artifacts/post-split-drag-20261130/tabreturn18/center.jsonl) · [后续输入](../artifacts/post-split-drag-20261130/tabreturn18/typed.jsonl)

#### 重叠时区分标签和空标题栏

在工作站的 200% 映射中，一次从前窗拖向后窗的松手实际到达 (1549,435)。随后在同一目标 HWND 读取 UI Automation 几何，标签横向占 [824,1320)，包含按钮的整个 Tab 控件占 [816,1450)。松手点在控件右侧 99 个物理像素。此几何采样晚于松手，不能用于判定同一连接的其他手势。[当时的松手回执](../artifacts/twin-displays-20261130/a9457/drop-report-01.out) · [目标控件回读](../artifacts/twin-displays-20261130/a9457/drop-roles-read.out)

在 ID4 原版 Terminal 上按同一相对位置重叠放置两扇窗。从前窗的 B 拖到后窗标题栏，等 160 毫秒再松手，鼠标命中 A，B 仍然独立，并换了 HWND。把终点移到 A 标签文字的中央，保持相同等待，原 A 窗内出现 A、B 两页；两次均已释放鼠标。[标题栏空白](../artifacts/twin-displays-20261130/drop-row/native-physical21blank.log) · [标签中央](../artifacts/twin-displays-20261130/drop-row/native-physical21center.log) · [最终标签顺序](../artifacts/twin-displays-20261130/drop-row/read-physical.jsonl)

双机回归脚本支持将同一轮的两次松手一起验收。提供 `-AdjacentGesture` 与 `-AfterAdjacentRelease` 后，脚本检查第一次原生终点在现有标签右侧且窗口仍分开，第二次原生终点在该标签上且合并到原窗口，然后检查实际收键。两次之间的目标外框和合并前的标签位置必须稳定。

### 鼠标停在已有标签时的拖影

Host 按发起拖动的元素和同一次系统鼠标捕获跟踪拖影。Windows 的目标进入、离开事件可以来自另一扇窗口；输入路径用它们判断落点，拖影继续绘制系统提供的图像。以前两者共用目标检查，跨到另一扇 Terminal 的标签时，Host 会在鼠标仍按住时提前撤掉拖影。

在 ID4 和 UI2 上，从副屏上目标标签的上方空隙进入标签中央，退回空隙，再次进入后松手。旧版从第一次进入开始丢失拖影；修正版在两次悬停和中间空隙都显示拖影，标签中央显示远端的 Move 标记。松手后透明层消失，原目标窗口包含 B、A 两个标签，只有 B 收到随后输入的 6。同窗从 B 拖过 A 时也可见拖影，最终原窗顺序为 A、B，两处捕获均已释放。[旧版悬停截图](../artifacts/drag-hover-20261130/redjoin-tabfirst.png) · [修正版同点截图](../artifacts/drag-hover-20261130/greenjoin-tabfirst.png)

[Test-MappedDragFeedbackHover.ps1](../scripts/Test-MappedDragFeedbackHover.ps1) 的 `-ViewerGesture` 接收这五个停点的客户端采样，`-TargetTitle` 指定目标映射窗口。用相同断言检查此次旧、新两版，旧版在首次进入标签时失败。

### 截图快捷键接管鼠标

测试机上注册了一个全局快捷键，分别模拟只复制画面，以及弹出选区窗口并接管捕获。第一种情况下，客户端忽略只在本地处理的按键，原拖动仍能完成跨窗投放。第二种情况下，客户端撤销拖影，Host 在独占工作区内核对原按下和系统拖放捕获，发起取消并释放按键。WinRT 源程序连续三次读回 Copy、None、Copy，接收窗只收到了两次数据，最后一次在原映射上完成。具体截图软件可通过不同方式处理全局热键，此处验证了上述两种行为。[源应用回调](../artifacts/detached-feedback-20261130/paired-dispatch16/release-xaml.log) · [接收窗投放记录](../artifacts/detached-feedback-20261130/paired-dispatch16/receiver.jsonl)

## 客户端孪生屏幕

在已启用整区拖放的独占会话中，首次打开单窗口映射时，Windows 客户端向 Host 提供各显示器的物理边界、工作区和有效 DPI。主屏原点是 (0,0)，副屏可位于主屏任一侧。Host 在同一个会话显示适配器上配置最多四个输出，按实际屏幕位置摆放映射窗口。客户端更改显示配置后，在现有连接中更新布局。拥有该配置的连接断开时，Host 核对当前配置和所有权，再恢复连接前的配置。

驱动在连接器的原生分辨率变化时重新枚举该显示器。Host 在确认 Windows 实际看到的主屏、各屏位置、分辨率和 DPI 后才完成适配。映射普通窗口时使用客户端工作区约束尺寸。远端任务栏仍由该登录的 Shell 管理，显示驱动继续使用会话配置的刷新率。

ID4 与 UI2 的双机验收使用 1920×1080 主屏，以及原点为 (1920,450) 的 1024×768 副屏。将 B 从单独映射的 Terminal 中拆出，再拖到副屏上 A 的标签栏。远端原窗实际包含 B、A 两页，松手后鼠标捕获归零，紧接着输入的数字 6 只到 B。保持映射时将副屏移到 (1920,0)，远端随即更新；连接结束后恢复原有的单块 4K 屏。[布局回读](../artifacts/twin-displays-20261130/native/offset.jsonl) · [合并后的标签和捕获](../artifacts/twin-displays-20261130/native/joined.jsonl) · [实际收键](../artifacts/twin-displays-20261130/native/typed.jsonl) · [恢复后的输出](../artifacts/twin-displays-20261130/native/restored.jsonl)

A9457 经原配对用独立测试窗口复核，两块输出均为 3840×2160、192 DPI，副屏实际原点为 (3840,450)。该登录的副屏比客户端额外保留了底部 96 像素的任务栏空间。[原生显示器回读](../artifacts/twin-displays-20261130/a9457/native-two-end.out)

## 合并后直接打字和拖放提示的 DPI

跨映射松手后，客户端用本次按下的拖影、真实松手回执和远端前台窗口确认是否应把输入交给接收窗口。在窗口选择、激活和键盘同步完成前，保留属于本次交接且尚未发出的按键。远端稍早回报目标尚未取得前台时，随后观察到的真实前台变化可触发一次新的激活验证。

ID4 与 UI2 的 4K、200% 双机验收中，两个 Terminal 根都保留时，B 在两窗之间连续往返八次。每次松手后直接键入一个 6，再点击正文键入一个 6，十六次输入均由 B 收到。重新连接后的首拖单独验证了完全不点正文也能收到第一键。另将 B 拆到单独窗口后拖回，原单标签根关闭，接收窗继续收键。可用 `scripts/Test-MappedTerminalTabReturn.ps1 -ImmediateInput` 核对原生根、标签、松手状态和收键次数，加 `-BeforeClick` 可校验仅打第一键的样本。[双机逐笔结果](../artifacts/merge-focus-20261201/verified.json)

远端 Windows 把效果提示和拖动内容合在一张图里。此前在 4K、200% 的单窗口映射上，客户端与源端的提示等大，内部像素也逐点一致，但源位图里模糊的笔画随之保留。[原生位图基线](../artifacts/native-drag-hint-20261201/effect-samples.json)

a0a031f 版本在最终显示分辨率绘制标准英文 Move 和禁止提示的笔画。识别依据是远端提示的边框和完整前景图案。自定义图案、其他语言和其他效果继续使用源像素。Move 文字使用本机 Segoe UI 常规字重，箭头和禁止符号用抗锯齿路径绘制。标签、提示框和热点共用原来的视图变换。

ID4 与 UI2 的 4K、200% 实拖中，经过空隙的禁止标记在两端均为 32×32，进入另一扇映射窗口标签时的 Move 均为 75×37。Move 字区内相邻像素灰阶差至少 160 的边数从 32 增到 91。该版本在两个方向上均合入原接收窗，松手时浮层消失，被拖的标签在点击前后各收到一次按键。[同笔拖动的截图对比](../artifacts/crisp-drag-hint-20261201/native-size-comparison.png) · [像素测量](../artifacts/crisp-drag-hint-20261201/effect-comparison.json) · [合并与收键](../artifacts/crisp-drag-hint-20261201/merges.json)

早期候选的一次冷启动拖动中，源端有提示，客户端在空隙和标签上两次采样都没有浮层。合并和后续收键成功。Host 在同一次按下中清除后重新发布过视觉层；当时缺少客户端逐包记录，这次清晰度更改没有验证该间歇现象的原因。[当次采样](../artifacts/crisp-drag-hint-20261201/viewer-crisphintone.jsonl)

### 从启动器按客户端 DPI 创建应用

在启用了孪生屏幕的独占工作区里，客户端从启动器选择预设或按路径启动时，会随请求发送当前屏幕配置，即使还没有映射窗口。Host 从 Windows 重新读取输出的物理位置、尺寸和 DPI。全部匹配后才创建进程。等待期间如果连接断开、桌面切换或超时，Host 丢弃这次待启动请求。已经运行的进程继续使用 Windows 为它提供的图像。

客户端在 1:1 映射时直接呈现完整的远端拖影像素，包括文字、透明边缘和效果标记；映射比例变化时整幅图只缩放一次。同一次按下期间，系统图层可能短暂消失又重新出现。Host 保持这次按下的帧序递增，以新的采集配置识别重新出现的图层，松手时结束本次拖影。

ID4 与 UI2 的 4K、200% 实拖中，首个应用在创建时读到 192 DPI，随后才启动 Terminal。Windows 在空隙显示 46×46 的禁止标记，在目标标签上显示 124×56 的 Move。对齐提示框并去掉四像素边缘后，两端分别有 1,444 和 5,568 个像素参与比较，全部相同。松手后浮层消失，B 标签在点击前后均收到按键。本次截图中，客户端浮层相对指针比源端向左 88 像素、向下 5 像素；位置差仍可复查。[启动时的 DPI](../artifacts/native-launch-dpi-20261201/first-dpi-final.log) · [两端像素与位置](../artifacts/native-launch-dpi-20261201/release-compare.json)

### 标题栏首拖与跨屏顶边最大化

在工作站的 4K 副屏，映射窗口客户区为 3840×2160，源端却按带任务栏的工作区最大化为 3840×2064。视频在本地居中，上下各留 48 个物理像素。独占孪生屏现在逐屏应用并读回客户端的工作区。归还屏幕时，Host 核对显示器身份、边界和自己最后设置的值，再恢复原来的工作区。[工作站窗口](../artifacts/mapped-caption-edge-20261201/client-live.json) · [A9457 源窗口](../artifacts/mapped-caption-edge-20261201/source-live.json)

从后台窗口的标题栏首次按下时，同一笔拖动可以等目录和视频分别确认窗口已到前台。客户区、命中或布局发生实质变化时，仍须重新确认输入。鼠标在显示器顶边松开后，客户端等远端确认左键已抬，将窗口放到松手所在的显示器；孪生屏布局确认后再最大化。这样即使只有鼠标和一小段标题栏越过两屏交界，远端也能在正确的屏幕最大化。

ID4 与 UI2 的真实 Terminal 从后台首拖跨过两屏交界，在副屏物理坐标 (1940,0) 松开。副屏没有任务栏，两端客户区与客户端视频均为 1024×768；有任务栏的主屏最大化使用 1920×1032。另一次测试在还原尚未完成时强制改变窗口位置及尺寸，紧接着起拖，Host 以窗口几何已变化拒绝了该笔输入。窗口已经最大化后再更改任务栏设置，Windows 也可能到下次切换窗口状态才重算现有窗口的尺寸。[副屏首拖与视频](../artifacts/mapped-caption-edge-20261201/ship-cold-cross.json) · [对应远端窗口](../artifacts/mapped-caption-edge-20261201/ship-cold-source.json)
