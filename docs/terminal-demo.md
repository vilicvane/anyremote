# Windows → Linux tmux 验证

本轮是独立能力 Demo，正式版尚无统一产品客户端。Windows 原生 Rust 客户端
运行在 Windows Terminal 中，通过真实 QUIC 连接 Linux；不是通过 WSL 标准
输入转发。服务端使用 `anyremote-terminal` crate 接入 tmux，tmux 保留 Shell
和终端状态。首轮环境是本机 WSL Ubuntu，使用 mirrored networking 的回环地址。

## 开始体验

需要 Windows Terminal、Windows/WSL Rust、Linux tmux、Vim（自动验收使用），以及
运行中的 systemd 用户管理器。无需安装桌面环境或提权。

```powershell
./scripts/Start-TerminalDemo.ps1 -Rebuild
```

可以输入中文、运行 `htop` / `vim`、调整窗口尺寸。按 **Ctrl+]** 断开，重新运行
脚本接回原会话；也可以关闭窗口再打开。`exit` 会结束当前 Shell，最后一个 Shell
退出后 tmux 会话也会结束，下一次连接会创建新的会话。

本机 Linux 端可以接入同一实例：

```powershell
wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo attach -t demo
```

自动检查会输入测试命令、打开并关闭 Vim，仅针对专用 Demo 会话；不要在该会话
存有未完成工作时运行。它包括 Windows 实际客户端的隐藏 ConPTY 测试，不移动
主机鼠标、不占用用户键盘。

```powershell
./scripts/Start-TerminalDemo.ps1 -Validate -NoWindow
```

## 分层与语义

- 公共库：`crates/anyremote-terminal`，MIT，Linux PTY 与 tmux attachment。
- Demo：`demos/terminal`，网络、双向 TLS、控制端租约、Windows 控制台和验收工具。
- 每次连接使用一条 QUIC 连接、一条双向 stream。上行按序传输输入、尺寸和 detach；
  下行传输原始终端字节。本布局仅适用于这个终端 Demo，不规定产品媒体通道。
- 只允许一个 AnyRemote 控制端，第二个连接明确失败。本机/SSH 的 tmux client
  仍可连接；多端尺寸由 tmux 策略决定，本轮没有产品级多端协作界面。
- Windows 使用自己的 VT 输入和输出能力，组词/候选界面由本机输入法负责。
  UTF-16 输入跨读取保存代理对，转成 UTF-8；没有逐键翻译为 Linux keycode。
- 使用 `CONIN$` / `CONOUT$`，因为新 ConPTY 中的进程仍可能继承父进程重定向的
  标准句柄。退出时恢复控制台模式、代码页和常用终端模式。
- 断线结束 attachment，不结束 tmux。重新连接由 tmux 重绘当前状态，不盲目重放
  已发送输入。连接失败不自动循环重连；再次启动即接回。
- 输出不丢弃中间字节。QUIC 接收/发送窗口各有 128 KiB 限制，输入通道为有界队列；
  下游慢时产生背压。断线后由 tmux 继续读取应用输出、维护有界历史。
- 没有应用层采样或批处理计时器。QUIC 10 秒 keepalive / 30 秒 idle timeout 用于
  空闲连接和故障检测，握手 10 秒期限用于回收不完整连接。专用 tmux 配置关闭
  ESC 判断等待和周期状态栏刷新；应用自身的计时逻辑不由 AnyRemote 改写。

本机 tmux 3.4 自身有 **250 ms 的 pane resize 限频**。外层窗口/状态栏可能先更新，
Shell/TUI 收到的 `SIGWINCH` 稍后到达；这不影响普通键入路径。源码位置为
[`server_client_check_pane_resize`](https://github.com/tmux/tmux/blob/3.4/server-client.c)。
本轮未修改或替换系统 tmux。自动测试监听应用实际的 `SIGWINCH` 输出，不用固定
sleep 假装尺寸已生效。若产品要求连续缩放也无这段等待，需继续评估 tmux 版本或后端实现。

## 凭据与运行范围

启动器首次生成临时私有 CA，并分别生成只用于 server/client 的证书和私钥，保存
在忽略目录 `artifacts/terminal-demo/tls/`。双方验证证书，不向 Windows 系统证书库
安装信任。CA 私钥不落盘。客户端配置包含登录凭据，不能公开或提交。

服务端默认只监听 Linux `127.0.0.1:44330`，以当前 Linux 用户运行。启动器使用
独立用户服务 `anyremote-terminal-demo.service` 和 socket `anyremote-terminal-demo`，
不读取用户 `.tmux.conf`。使用其他 Linux 机器时，在服务端显式配置 `--listen`，
把对应客户端凭据通过可信方式交付到客户端，再使用 `connect --address`。
本轮没有验证跨机器网络、弱网、自动重连或多用户身份管理。

停止网络服务会保留 tmux 会话：

```powershell
wsl.exe -d Ubuntu --exec systemctl --user stop anyremote-terminal-demo.service
```

确认不再需要会话后，可以显式结束专用 tmux 服务及其程序：

```powershell
wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo kill-server
```

它不是系统重启恢复工具；tmux 或 Linux 实例退出后，运行中的程序不会自动恢复。
历史滚动可用 tmux 的 `Ctrl+B`、`[`；本轮未专门实现鼠标报告、剪贴板策略或图片协议。

## 验证记录

证据保存在 `artifacts/terminal-demo/acceptance.json` 和 `console-acceptance.json`。
自动检查覆盖中文/emoji、独占控制、尺寸、Ctrl+C、Vim 全屏状态重连、Shell 状态
保留、非正常 QUIC 断开恢复，以及真实 Windows 客户端的 Home/Delete/End、Unicode、
缩放和 Ctrl+] 退出。中文输入法实际候选界面仍由用户在可见窗口验收。
