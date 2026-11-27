# AnyRemote

以单个 APP 为单位的远程交互项目。正式版从 Windows 开始，使用 Rust 开发。

`main` 是正式开发分支。Windows 桌面客户端可连接已授权的 Host，搜索远端窗口并在本机打开交互映射。底层 Rust crates 采用 MIT 许可证，尚未发布到 crates.io。

产品需求和设计决定统一记录在[项目需求记录](.agents/project-memory/records.md)。较大的需求在对应条目下维护分期和验收进度。

| 包 | 能力 |
| --- | --- |
| [anyremote-windows-graphics](crates/anyremote-windows-graphics/) | 共享 D3D11 设备、自有图像、GPU 颜色转换与透明度处理 |
| [anyremote-windows-video](crates/anyremote-windows-video/) | Media Foundation H.264 编解码、流换代、关键帧与有界背压 |
| [anyremote-windows-capture](crates/anyremote-windows-capture/) | Windows 窗口/显示器捕获与自有 GPU 帧 |
| [anyremote-input](crates/anyremote-input/) | 原始键盘发送/接收同步与键鼠输入所有权 |
| [anyremote-text](crates/anyremote-text/) | UTF-16 文本事务、上下文与严格组词序号 |
| [anyremote-windows-text](crates/anyremote-windows-text/) | 异步远端 TSF 组词、文本提交、上下文与清理 |
| [anyremote-windows-control](crates/anyremote-windows-control/) | 窗口生命周期、事件与几何观测、共享状态的原生键鼠控制 |
| [anyremote-windows-session](crates/anyremote-windows-session/) | Windows 登录强身份、WTS 事件观测、显式会话请求与目标用户进程启动 |
| [anyremote-windows-audio](crates/anyremote-windows-audio/) | Windows 进程音频、默认麦克风及事件取消 |
| [anyremote-windows-webauthn](crates/anyremote-windows-webauthn/) | Windows 原生 Passkey 创建、认证与取消 |
| [anyremote-tmux](crates/anyremote-tmux/) | Linux 上的 tmux pane 输入输出、状态快照及 tmux PTY 附着 |

模块边界、应用接入约定和验证命令见 [crates 设计](docs/crates.md)。每个包都包含独立示例；运行 `cargo test --workspace --all-targets` 检查。

GPU 视频往返及实验 VM 中的输入→捕获→编解码→实际显示像素验收见 [Video Demo](demos/video/README.md)。

Windows host 与独立协议调试客户端的启动、JSONL 调用、可交互画面及完整链路验收见 [远程调试入口](docs/remote-debug.md)。它们使用内部 `anyremote-session` 包协调 QUIC、附着、输入租约和视频状态。

运行产品入口、配置客户端身份和试用 Win+R 映射见[桌面客户端](apps/desktop/README.md#连接-windows-remote)。部署配置、线上消息、视频与输入的时序约束、清理与恢复语义见 [Windows 客户端接入契约](docs/windows-client-integration.md)。

Windows 会话授权、远端显示、APP 宿主及本机归还入口见 [Windows 会话与 APP](docs/windows-session.md)。会话基础 API、特权协调器、RDS provider 和交互用户 host 分别拥有自己的状态；网络断线保留 APP，重新取得控制需要仍然有效的本机授权。

Windows 客户端到 Linux tmux 的可运行验证入口见 [Terminal Demo](docs/terminal-demo.md)，
运行 `./scripts/Start-TerminalDemo.ps1` 打开；使用 QUIC 和 Windows Terminal，独立于图形桌面 Demo。

## 工作目录

```text
anyremote/
  .git/         正式版仓库，分支 main
  AGENTS.md     开发约定和预研入口
  docs/         正式版文档
  crates/       独立可打包的 Rust 库
  research/     独立预研仓库，分支 research/windows-app-remoting
  research-macos/ 独立 macOS 预研仓库，分支 research/macos-app-remoting
  artifacts/    本机实验数据，不进入 Git
```

三个仓库都使用 `https://github.com/vilicvane/anyremote.git` 作为远端。Windows 旧预研与正式版历史相互独立；macOS 预研从正式版 `4f720fb` 分叉，保留实验历史和依赖快照。两个预研目录均被正式版忽略，不是子模块或 linked worktree，也不是产品构建依赖。

新机器需要查阅预研源码时，在正式版根目录执行：

```sh
git clone --single-branch --branch research/windows-app-remoting https://github.com/vilicvane/anyremote.git research
git clone --single-branch --branch research/macos-app-remoting https://github.com/vilicvane/anyremote.git research-macos
```

模块位置、验证结论及本机实验数据的位置见 [预研参考](docs/research-reference.md)。
