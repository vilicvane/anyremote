# Windows → Linux tmux pane 验证

Windows 原生 Rust 客户端通过 QUIC 连接 Linux，直接操作 tmux 管理的独立终端
（pane）。Linux 使用 tmux Control Mode，按 pane ID 转发程序原始输出和输入。
客户端自行渲染终端；tmux 的状态栏、分屏边框、菜单和前缀键处理不进入这条链路。

这是独立能力 Demo，尚不是完整产品客户端。首轮环境是 WSL Ubuntu 24.04、tmux
3.4 和 Windows Terminal，通过 mirrored networking 的回环地址连接；没有借用
WSL 的标准输入输出传输终端数据。

## 开始体验

需要 Windows Terminal、两端 Rust、Linux tmux、运行中的 systemd 用户管理器。
自动验收还使用 Vim。无需 Linux 桌面环境或提权。

```powershell
./scripts/Start-TerminalDemo.ps1 -Rebuild
```

输入中文，运行 `htop` / `vim`，或者调整窗口尺寸。`Ctrl+B` 现在直接交给程序；
例如在 Bash 命令行中它会将光标左移，不会进入 tmux 前缀模式。Windows 自己负责
输入法候选界面、字体和终端渲染。按 **Ctrl+]** 断开，再运行脚本接回原 pane。
关闭窗口也会断开。`exit` 会结束当前 Shell；网络断开不会结束 Shell。

可以指定 pane（参数是 `%N` 的数字部分），不同 pane 可同时连接：

```powershell
wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo list-panes -s -t demo
./scripts/Start-TerminalDemo.ps1 -Pane 1
```

不指定时连接该会话列表中的第一个 pane；已有连接不会跟随其他 tmux 客户端的
活动窗口切换。此 Demo 每个客户端连接一个 pane，同一 pane 只允许一个 AnyRemote
控制端。tmux 自己的本地客户端仍可连接原会话：

```powershell
wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo attach -t demo
```

### 输入 byobu 直接进入同一会话

在 Windows 上启用当前 WSL 用户的默认入口：

```powershell
./scripts/Start-TerminalDemo.ps1 -EnableByobu -NoWindow
```

随后在该 Linux 用户的普通终端或 SSH 登录终端中运行 `byobu`，无须记住 socket
或会话名，就会进入 AnyRemote 的 `demo` 会话。可以先在 AnyRemote 里运行程序，
按 Ctrl+] 断开，再从 Byobu 继续；原 Shell、工作目录和程序仍然存在。Byobu 入口
沿用这个 tmux 服务的现有主题和键位；当前 Demo 使用 **Ctrl+B，再按 D** 退出本地
连接。这次配置不把正在运行的 tmux 服务转换为完整 Byobu 主题／功能键配置。

Linux 端也可以显式配置其他已经存在的会话：

```bash
bash scripts/Configure-TerminalByobu.sh enable anyremote-terminal-demo demo
```

使用 Byobu 原生的 `windows.tmux` 启动配置指定准确的 socket 和会话，同时选择
tmux 后端。原 `windows.tmux` 和 `backend` 保存在同目录的
`.anyremote-default-session/` 中。仅改变当前用户的无参数默认入口，不修改系统
可执行文件、Shell alias 或 PATH；显式的 Byobu 参数仍由 Byobu 处理。
`BYOBU_CONFIG_DIR` 可指定配置目录；否则沿用 Byobu 的 `~/.byobu`／XDG 目录选择。
若在 `.byoburc` 中自定义了配置目录，启用及恢复时也应设置相同的
`BYOBU_CONFIG_DIR`。不要同时使用 `BYOBU_WINDOWS` 命名窗口集覆盖默认入口。

目标会话不存在时直接报错，不重建 Shell 或连接其他会话。普通连接不会踢掉
AnyRemote；双方同时输入和改变尺寸仍会作用于同一终端，独占交接策略尚未实现。
Byobu 中创建了分屏后，也仍受下方 Demo 的分屏限制约束。

恢复原默认行为，不结束 tmux 或其管理的程序：

```bash
bash scripts/Configure-TerminalByobu.sh disable
```

如果启用后用户又改动了受管理的文件，恢复会停止并指出备份位置，避免覆盖修改。
专项验收使用独立配置、独立 tmux 服务和隐藏 PTY，不向当前用户会话输入内容：

```bash
bash scripts/Test-TerminalByobu.sh
```

覆盖无参数 Byobu 的准确会话选择、真实终端输入、断开／重接的 Shell PID 和环境
保持、目标缺失、重复安装、配置冲突保护，以及原文件和符号链接恢复。

## 实现边界

- 公共库：`anyremote_tmux::linux::control`（包名 `anyremote-tmux`）。提供 pane 枚举、类型化 ID、
  原始输入输出、屏幕状态快照、显式断开；不包含 QUIC 或 Demo 线协议。
- 连接模型：一条 QUIC 连接、一条双向 stream 对应一个终端。上行有序传输 pane
  选择、输入、尺寸和 detach，下行传输初始快照的 VT 重绘及后续原始输出。
- tmux 本身持续管理 Shell、进程和终端状态。AnyRemote 网络服务重启后可接回相同
  pane；tmux 或 Linux 实例退出不等于可恢复原进程。
- Control Mode 的 `%output` 按字节解码八进制转义，保留非 UTF-8、分段 UTF-8 和
  不完整的终端序列。输入通过 `send-keys -H -t %N` 送到明确 pane，不经过前端键表。
- 重连按一个同步命令列表取得可见屏幕、备用屏幕保存的主屏幕、光标、模式、
  滚动区域、制表位和不完整转义序列。命令响应作为顺序边界，丢弃已包含在快照
  中的旧输出，随后继续原始字节流。`capture-pane` 仅用于初始化/缩放恢复，不轮询采样。
- 本轮仅为**单 pane 的 tmux 窗口**提供随客户端缩放。使用 `resize-window`，会改变
  这个共享窗口的尺寸，本地 tmux 客户端也会看到变化。已有分屏布局明确拒绝连接，
  避免暗中调整兄弟 pane 或拆散用户布局；公共库仍可枚举和读取这些 pane。
- 独立分屏布局、完整客户端会话选择 UI、历史滚动恢复、鼠标/剪贴板策略和图片
  协议尚未接入。终端断开后不自动重连，重新运行客户端即可连接。

### 快照的准确性边界

tmux 3.4 的公共格式接口并不导出完整终端模拟器状态。当前 Demo 已验证 Bash、
Vim 的常见交互与全屏重连，但**不是任意终端状态的无损检查点**：当前 SGR 画笔、
部分键盘/粘贴模式、待自动换行状态等没有完整恢复；重连时的屏幕字体样式可由
`capture-pane -e` 恢复，后续没有重新设置属性的输出仍可能有差异。历史 scrollback
也未包含在快照里。库公开实际取得的状态，不将这些未导出能力描述为已恢复。

这与上一版转发 tmux 前端不同：上一版由 tmux 自己完成全部重绘和模式适配；现在
这些职责需要由 AnyRemote 的终端层逐项承担。Byobu 的 tmux 后端可沿用 Control Mode；
GNU Screen、Zellij 不能仅替换启动命令就自动拥有相同的程序化能力，需要另行评估。

## 背压、资源与安全

控制连接、读写操作使用调用者 Tokio runtime，没有后台采样计时器。Control Mode
按通知处理拓扑变化。QUIC 的 10 秒 keepalive / 30 秒 idle timeout 用于连接存活与
故障检测，10 秒握手/连接期限用于回收未完成的连接，不用于批处理输入输出。

QUIC 收发窗口各 128 KiB，网络输入队列为 8 条、每条至多 16 KiB。控制协议行、
响应和待消费事件分别限额；不丢弃终端中间字节来追赶。当读取跟不上时，tmux 可能
主动断开控制客户端；应用报告错误，重新连接从快照恢复，不冒充连续无损流。

启动器首次生成私有 CA、独立的服务端/客户端证书及私钥，存于忽略目录
`artifacts/terminal-demo/tls/`，双方验证证书，不安装系统信任。CA 私钥不落盘；
客户端配置包含访问凭据，不得提交或公开。服务端仅监听 `127.0.0.1:44330`，以
当前 Linux 用户运行，使用专用 socket，不修改用户的全局 tmux 配置。

本轮没有验证跨机器网络、弱网或多用户身份管理。

## 验证与清理

```powershell
./scripts/Start-TerminalDemo.ps1 -Validate -NoWindow
```

自动验收使用独立的 `anyremote-terminal-validation` socket、用户服务及端口
44331，完成后清理测试进程；不会往用户当前 Demo 终端输入命令。隐藏 ConPTY
验证实际 Windows 客户端，不操作主机鼠标和键盘。

检查覆盖：双向 TLS、pane 控制端独占、Unicode、Ctrl+B 直达应用、Ctrl+C、Home/
Delete/End、空闲缩放、Vim 未保存内容重连、Shell 状态保留、异常断开恢复。
库集成测试还验证两个 pane 的输出隔离、快照边界不重复输出，以及在不完整转义
序列中间取得快照后的继续输出。证据保存在 `artifacts/terminal-demo/`；中文候选
界面仍需用户在可见客户端中验收。

停止网络服务保留终端会话：

```powershell
wsl.exe -d Ubuntu --exec systemctl --user stop anyremote-terminal-demo.service
```

确认不再需要该 Demo 会话及其程序后，才执行：

```powershell
wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo kill-server
```

## 接口依据

- [tmux Control Mode](https://github.com/tmux/tmux/wiki/Control-Mode)：pane 原始输出、命令响应、事件及流控。
- [tmux 手册](https://man.openbsd.org/tmux)：pane/window ID、capture-pane、send-keys 和 resize-window。
- 本机 tmux 3.4 源码 `control.c` 确认输出与命令响应的顺序；`cmd-capture-pane.c`
  和 `format.c` 确认快照、未完成序列与可导出状态的边界。
