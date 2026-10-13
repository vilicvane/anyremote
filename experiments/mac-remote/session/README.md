# macOS 登录会话观察器

这是独立的 AppKit 实验程序，用于区分普通锁屏、登录会话切出／切回、显示列表变化。它不捕获图像、不注入输入、不请求 Screen Recording、Accessibility 或 Input Monitoring 权限，也不修改原 Mac Probe 的 bundle 或授权身份。观察器自己的 bundle ID 为 `dev.anyremote.research.MacSessionObserver`。

默认只观察。只有显式传入 `--switch-to-login-window` 才会在观察器就绪 3 秒后尝试一次私有切出接口；不会自动锁屏、注销、解锁、选择用户或循环重试。运行结束也不切回用户桌面。返回桌面的认证由现场用户完成。

## 构建与运行

在 Apple Silicon Mac 上构建，依赖系统 Command Line Tools，不引入额外包：

```bash
bash experiments/mac-remote/session/build.sh "$HOME/anyremote-session-build"
```

构建显式使用 `arm64-apple-macos14.0` target，Info.plist 最低系统版本同为 14.0。这是构建配置，不代表已经验证 macOS 14 运行兼容性。脚本对独立 bundle 进行 ad-hoc 签名，不需要签名证书。

在已经登录的 GUI 会话中通过 LaunchServices 启动；`--log` 必须是绝对路径，父目录必须存在，文件必须尚不存在。文件以 `0600` 权限创建，拒绝覆盖既有证据：

```bash
open -g -n -W "$HOME/anyremote-session-build/AnyRemote Mac Session Observer.app" \
  --args --log "$HOME/session-observe-01.jsonl"
```

等待日志出现 `observer_ready` 后，现场用户可手动按 `Control-Command-Q`，停留约 5 秒，再用系统提供的方式认证返回。这个命令本身不锁屏。观察器不显示窗口、不抢前台、不设置系统睡眠策略。

单独验证切出到登录窗口时，使用明确的可选参数，并事先安排好现场用户的返回操作：

```bash
open -g -n -W "$HOME/anyremote-session-build/AnyRemote Mac Session Observer.app" \
  --args --log "$HOME/session-switch-01.jsonl" --switch-to-login-window
```

切出前必须同时读到 `on_console=true` 与 `login_done=true`；缺失或不满足时只记录 `switch_skipped`。执行前已经注册会话与显示通知。调用只发生一次，是否实际切出需结合后续状态和通知判断，不能只看私有接口的返回码。

`open -W` 等待应用结束；不要把 `open` 自身的退出码当作应用结果。检查 JSONL 中的 `observer_stopped`，或异常终止标记 `hard_deadline`。正常观察使用单次 `DISPATCH_SOURCE_TYPE_TIMER`，设置 `DISPATCH_TIMER_STRICT` 和零 leeway，在启动后约 119 秒收尾。120 秒的独立 `SIGALRM` 截止保护会以退出码 124 结束阻塞中的程序；不会在超时后尝试恢复桌面。严格计时器仍不保证主队列及时运行，系统睡眠或进程被系统挂起时，用户态程序也无法保证按墙钟期限获得执行机会，恢复调度后才能退出。

## 记录语义

每行是独立 JSON。普通记录包含 `event`、`pid`、`monotonic_seconds` 与进程内 `elapsed_seconds`；时间使用 `mach_absolute_time` 转秒，适合在同一次系统启动内对齐实验事件，不是日历时间，也不是系统睡眠期间持续推进的保证。紧急信号路径的 `hard_deadline` 仅写固定标记，以避免在信号处理器中调用 Objective-C。

| 字段／事件 | 语义与边界 |
| --- | --- |
| `session.security_session_id` | `SessionGetInfo(callerSecuritySession, …)` 得到的调用者 Security 登录会话 ID；记录返回状态和原始属性位。不能用 UID 替代。 |
| `process_uid`、`process_euid`、`session.user_uid` | 进程及当前 CoreGraphics 字典中的用户 ID，与登录会话 ID 分开记录。 |
| `same_security_session_as_start` | 与本进程首次成功查询的 Security 会话 ID 比较。相同会话 ID 本身不能证明其他 APP 实例或远程传输保留。 |
| `on_console`、`login_done` | CoreGraphics 公共会话字典键。字典不可用会单独记录；缺失值不会伪装成 `false`。 |
| `session_did_resign_active` | `NSWorkspace` 的用户会话即将切出通知；不是普通 APP 失焦通知。 |
| `session_did_become_active` | `NSWorkspace` 的用户会话已经切入通知。 |
| `session_return_observed` | 本进程已见 resign，再见 become 时立即记录一次，并附当时会话／显示快照；随后继续观察至截止。 |
| `screen_lock_distributed_hint` | `com.apple.screenIsLocked`／`com.apple.screenIsUnlocked` 分布式通知。名称与语义未由所查公共 API 承诺，不能混同会话切出／切入。 |
| `screen_locked_private_hint` | 仅当当前会话字典中存在数值型 `kCGSSessionScreenIsLocked` 时记录，属于未公开键提示。 |
| `io_console_locked_undocumented_hint` | 经公共 IOKit 读取根 entry 的 `IOConsoleLocked` 数值属性；属性名称及锁状态语义未公开承诺，不能据此认定调用者已切出。它描述 console 侧提示，不枚举其他用户。 |
| `displays.online_displays` | 当前进程可见的 online 显示 ID、active／asleep／main／built-in 标志、像素尺寸与 bounds，最多 64 项并记录查询状态及是否可能截断。没有读取屏幕像素。 |
| `display_reconfigured` | 公共 CoreGraphics 重配置回调；保留回调发生时的单调时间、原始 flags，再到主线程记录快照。 |
| `screen_parameters_changed`、`workspace_power_notification` | AppKit 屏幕参数，以及 `NSWorkspace` 系统／屏幕睡眠和唤醒通知。 |
| `periodic_sample` | 每秒一次有界快照，用于证实观察器仍在运行，并交叉核对不保证送达的私有锁提示。采样时刻不是状态切换的精确时刻。 |
| `deadline_scheduled` | 分别记录 `normal_stop` 与 `hard_stop` 的计划单调时刻、计时机制；正常截止还记录 strict 与零 leeway。 |
| `timer_fired` | 正常截止回调开始时，在查询 Session／CoreGraphics／IOKit 快照之前记录回调时刻和相对目标的延迟。没有该事件与有该事件但没有 `observer_stopped` 是不同诊断状态。 |
| `switch_call_begin`、`switch_call_return` | 私有函数调用前与返回后的记录；后者保存原始 `OSStatus`。返回 0 不等同于已经成功切出、捕获可持续或隔离已成立。 |
| `switch_unavailable` | `dlopen` 或 `dlsym` 失败，记录失败阶段与动态链接错误，不再尝试。 |

通知处理器在 `applicationWillFinishLaunching` 中安装，因为 Apple 说明非活动会话启动时，resign 通知可能位于 will-finish 与 did-finish 之间。通知处理和周期采样使用主事件循环。显示回调只把事件派发到主线程。日志只筛选已知标量，不记录用户名、会话 UUID、整份会话字典或 IOConsoleUsers。

## 公共与私有接口边界

`SessionGetInfo` 是 Security 公共接口，回答安全会话身份与属性；`CGSessionCopyCurrentDictionary` 是 CoreGraphics 公共接口，回答调用者 WindowServer 会话的信息；`NSWorkspace` session 通知用于会话切入／切出。三个观察面相互补充，不能把普通屏幕锁定、用户会话不在 console、进程失焦混成一个状态。

可选切出路径动态打开 `/System/Library/PrivateFrameworks/login.framework/Versions/A/login`，查找 `OSStatus SACSwitchToLoginWindow(void)`。这是 Chromium 当前源码所使用的私有路线，不是 Apple 公共 SDK 的稳定契约。路径、符号、行为与分发可接受性都需按系统版本另行核实；本实验仅在用户选择后调用，保存返回码与实际状态变化。Chromium 还记录了无物理显示时可能静默失败的边界，因此本工具的成功返回不能充当无头或隐私隔离保证。

这份源码只建立观测／单次切出入口。持续 ScreenCaptureKit、后台输入、原 APP 身份、登录界面控制、锁定状态恢复和多用户隔离，仍需与独立实验的时间线一起验收。观察器本身不提供这些能力。

## 资料与验证状态

访问日期均为 **2026-10-13**。官方页面正文通过页面提供的 Markdown 版本核对；Chromium 是实现证据，不构成 Apple API 保证。

- Apple：[SessionGetInfo](https://developer.apple.com/documentation/security/sessiongetinfo(_:_:_:))、[CGSessionCopyCurrentDictionary](https://developer.apple.com/documentation/coregraphics/cgsessioncopycurrentdictionary())。
- Apple：[sessionDidResignActiveNotification](https://developer.apple.com/documentation/appkit/nsworkspace/sessiondidresignactivenotification)、[sessionDidBecomeActiveNotification](https://developer.apple.com/documentation/appkit/nsworkspace/sessiondidbecomeactivenotification)。
- Apple 归档：[Supporting Fast User Switching](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPMultipleUsers/Concepts/FastUserSwitching.html)，区分登录 session ID 与 UID，并描述切出后进程继续运行的模型；旧文档描述不能替代当前系统实测。
- Chromium：[login_util.cc](https://github.com/chromium/chromium/blob/main/base/mac/login_util.cc)，动态加载私有 framework 和调用符号；[curtain_mode_mac.cc](https://github.com/chromium/chromium/blob/main/remoting/host/curtain_mode_mac.cc)，先注册切回监听、检查 console/login 状态，并记录 headless 路线的限制。
- Apple：[dispatch_after](https://developer.apple.com/documentation/dispatch/dispatch_after)、[dispatch_source_set_timer](https://developer.apple.com/documentation/dispatch/dispatch_source_set_timer)；[开源 libdispatch source.c](https://github.com/apple-oss-distributions/libdispatch/blob/main/src/source.c) 的 `_dispatch_after_leeway`／`_dispatch_after` 与 [source.h](https://github.com/apple-oss-distributions/libdispatch/blob/main/dispatch/source.h) 的 `DISPATCH_TIMER_STRICT` 定义。到时入队不等于回调已经完成，零 leeway 也不消除所有延迟。

2026-10-13 已在 M1 Max MacBook Pro、macOS 27.0.1（26A434）完成编译与运行。Windows／WSL 上另核对了 Bash 语法与 LF 换行；不据此宣称其他系统版本通过。

首版正常收尾使用 `dispatch_after`。两轮旧日志在约 119 秒仍有周期快照，随后出现 120 秒 `hard_deadline`，没有 `observer_stopped`。这说明正常退出未在硬截止前完成，不否定此前状态样本。Apple 公开源码按 QoS 为 `dispatch_after` 配置约 5%／6.7%／10% 时间余量，旧代码预期 119 秒一定完成回调的假设不成立；由于旧版没有回调入口日志，不能唯一归因这两次实测延迟。

改为显式严格计时器、零 leeway 并增加截止日志后，三轮完整运行均记录 `timer_fired` 和 `observer_stopped`，没有触发硬截止：

| 证据（仓库根目录 artifacts 下） | 回调相对 119 秒目标的延迟 | 正常收尾记录的 elapsed |
| --- | --- | --- |
| [state-now/session.jsonl](../../../artifacts/mac-remote-20261013/results/state-now/session.jsonl) | 0.131000 ms | 119.002138 s |
| [lock01/awake-observer.jsonl](../../../artifacts/mac-remote-20261013/results/lock01/awake-observer.jsonl) | 0.053042 ms | 119.000797 s |
| [lock01/awake-stable-observer.jsonl](../../../artifacts/mac-remote-20261013/results/lock01/awake-stable-observer.jsonl) | 0.131542 ms | 119.001383 s |

上述三轮覆盖显示睡眠、唤醒及显示增删期间的观察。期间 Security 会话 ID 为 `100014`，`on_console=true`，`IOConsoleLocked=true`；未收到会话 resign／become 通知。它们验证了本机观察与截止路径，不是 `--switch-to-login-window` 私有切出、实际解锁返回或其他用户会话切换的验收。
