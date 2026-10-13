# TIS 输入源实验工具

独立的 Objective-C 命令行工具，通过 Apple Text Input Sources API 枚举、注册、启用及选择输入源。输出只有输入源和进程元数据；不读取文档、不投递键盘事件。它改变的是用户输入源状态，不能按 PID 为任意控件建立 IMK composition session。

在 Mac 上构建（Apple Silicon，最低部署目标 14.0）：

```sh
bash experiments/mac-remote/ime-source/build.sh /tmp/anyremote-ime-source
/tmp/anyremote-ime-source/ime-source current
/tmp/anyremote-ime-source/ime-source list
```

最低部署目标不是 macOS 14 实机兼容性验收。本轮已在 M1 Max / macOS 27.0.1、SDK 15.5 编译运行，完成枚举、注册、选择与恢复读回。首次 enable 返回 0 但读回仍为未启用，最后通过系统设置添加输入源；不能把 API 返回 0 当作设备已启用。详见[实机报告](../../../docs/mac-remote-ime-prestudy.md)。

每次实验先保存 `current` 输出中的精确 `current.source_id`，再执行需要的操作。以下注册路径要求输入法已经安装；工具不会复制 bundle，也不会替换现有文件。不要把示例 bundle ID 当成已经枚举确认的 source ID。

```sh
ime_source_tool=/tmp/anyremote-ime-source/ime-source
"$ime_source_tool" current > /tmp/anyremote-ime-source-before.json
"$ime_source_tool" register "$HOME/Library/Input Methods/AnyRemote Input Lab.app"
"$ime_source_tool" list
# 将后续参数替换为 list 中确认的 source_id。
"$ime_source_tool" enable dev.anyremote.inputmethod.lab
"$ime_source_tool" select dev.anyremote.inputmethod.lab
# 实验结束：只选回第一步记录的 ID，不猜测原先使用的布局。
"$ime_source_tool" restore 'SOURCE_ID_FROM_CURRENT_BEFORE'
```

`current` 返回当前键盘输入源；`list` 包括已安装但未启用的所有输入源。`enable`、`select`、`restore` 使用精确 ID 查找且必须唯一，并仅允许 keyboard 类别。`select` 和 `restore` 不隐式 enable；输入模式的父输入法是否启用还由 TIS 判定。`restore` 与 `select` 调用同一 API，表示调用者明确选回保存的 ID；它不会撤销注册或恢复整个启用列表。新启用的实验源仍可能留在系统输入源菜单中。

操作完成后立即重新枚举并读回当前源；无重试、轮询、自动切换或静默回退。正常输出为一行 JSON，包含 `api_accepted`、`os_status`、`readback_verified` 及前后状态。退出码：`0` 成功且读回符合预期，`1` API/读取/输出失败，`2` 参数或前提不符，`3` API 成功但即时读回未确认。遇到 `3` 应另行检查 `current` / `list`，不能据此宣称请求未执行。注册读回只能证实同 bundle ID 已在枚举中，不能证明指定路径或新二进制版本已经载入。

在与待测 APP 相同的图形登录会话执行并记录实际结果；不能把 SSH 进程中的一次 TIS 读回直接当成目标 APP 的 IMK 激活证明。选择输入源会撤销先前的键盘输入源选择，可能影响设备所有者后续输入。目标 APP 的焦点、输入上下文及 IMK controller 生命周期应由输入法日志与目标控件另行确认。`target_composition_ack: false` 明确表示工具没有确认远端 marked text、提交文本或候选 UI。

## IMK bundle 配置与安装

本轮输入法 bundle ID 为 `dev.anyremote.inputmethod.lab`，名字为 `AnyRemote Input Lab.app`。Apple 的 IMKServer 初始化文档列出以下 Info.plist 配置；它们应与实际可执行文件、类和资源保持一致：

| 键 | 内容 |
| --- | --- |
| `LSBackgroundOnly` | 后台输入法进程（文档值为 1） |
| `InputMethodConnectionName` | 传给 `IMKServer initWithName:bundleIdentifier:` 的同一连接名 |
| `InputMethodServerControllerClass` | 运行时可解析的 `IMKInputController` 子类名称 |
| `tsInputMethodIconFileKey` | bundle 中的图标资源文件名 |
| `tsInputMethodCharacterRepertoireKey` | 用于语言分类的语言代码数组 |
| `TISInputSourceID` | TIS 的精确输入源 ID；无输入模式的输入法通常与 bundle ID 相同 |
| `TISIntendedLanguage` | 主要输入语言的 BCP 47 字符串；无特定语言可不设置 |

同时配置普通应用 bundle 的标识、可执行文件及版本等基本信息。SDK 说明：输入法缺少 `TISInputSourceID` 时使用 bundle ID；有 input modes 时各模式的 ID 另行定义，父输入法可能不可选，应通过枚举确认。最小代理可先不声明多模式。

`TISRegisterInputSource` 支持已经位于 `/Library/Input Methods/` 或 `~/Library/Input Methods/` 的输入法应用 bundle。本工具进一步要求 bundle 直接位于该目录，解析符号链接后检查实际路径，并检查可执行文件及 IMK 连接名、controller class 配置；这些检查不等同完整 bundle 校验或签名验证。它不请求管理员权限、不修改偏好 plist、不重启系统服务、不退出登录。

注册用于让系统重建必要缓存并能枚举新输入源；启用使其可供用户选择；选择才切换当前源。不能把注册成功当成输入法可运行或 IMK controller 已创建。签名、系统接受、首次安装和替换正在运行的二进制均需设备验证；这里不承诺首次安装或重新构建后一定无需重新登录。

依据：设备 SDK `HIToolbox.framework/Headers/TextInputSources.h` 的 `TISCreateInputSourceList`、`TISSelectInputSource`、`TISEnableInputSource`、`TISRegisterInputSource` 及 bundle packaging 注释；[Apple IMKServer 初始化文档](https://developer.apple.com/documentation/inputmethodkit/imkserver/init(name:bundleidentifier:))、[Apple IMKServer](https://developer.apple.com/documentation/inputmethodkit/imkserver)、[Apple NumberInput IMKit 示例](https://developer.apple.com/library/archive/samplecode/NumberInput_IMKit_Sample/Introduction/Intro.html)。最后一项为旧版示例，只用来理解 server 与应用 run loop 的结构，不作为当前系统安装兼容性保证。
