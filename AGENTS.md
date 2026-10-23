# AnyRemote macOS Remote 预研

当前仓库是 `research/macos-app-remoting` 分支的独立克隆，通常位于正式仓库下被忽略的 `research-macos/`。它不是 Git 子模块或 linked worktree；默认在本目录开发、提交 macOS 预研，不向外层正式仓库提交。

## 范围与基线

- 从已验证的 `4f720fb2dc8d51ef0de9e0cdd8617f9e7b424ed3` 分叉，保留完整历史。2026-10-23 的目录整理不代表重新完成设备验收。
- 源码入口为 `experiments/mac-remote/README.md`；能力、测试结果和剩余边界见 `docs/mac-remote-*.md`。
- 本分支中的其他应用和 crates 是分叉时的依赖／参考快照，不代表此处继续正式产品开发。正式版开发在外层仓库 `main`，Windows 旧预研另在 `research/windows-app-remoting`。
- Windows 测试客户端通过相对路径引用本克隆内的 `crates/anyremote-windows-graphics` 和 `crates/anyremote-windows-video`，并继承本克隆的根 workspace 配置；不要改为跨仓库路径依赖。
- origin 为 `https://github.com/vilicvane/anyremote.git`；提交和推送应显式针对 `research/macos-app-remoting`，不要把整条分支合入正式版。

## 构建与证据

- 独立 Rust workspace 为 `experiments/mac-remote/link/Cargo.toml`；从本克隆运行 `cargo test --locked --manifest-path experiments/mac-remote/link/Cargo.toml`。
- 原生构建与设备授权按各工具 README 执行。Mac 端临时签名重编译可能导致系统授权失效，不应只凭设置页旧开关判断新进程已获授权。
- 历史报告保留原路径。本机 `artifacts/...` 对应外层正式仓库的 `artifacts/`，不复制、不提交日志、身份文件、凭据或旧二进制；新克隆没有这些实验数据。
- 旧启动记录包含绝对路径、PID 和会话信息。重跑时先检查当前设备、权限和会话状态，在本克隆重新构建并生成本轮配置，不直接重放旧提权脚本。
- 本次目录拆分不迁移 Mac 上的实验目录，不重启测试程序，也不修改已有授权。

## 开发约束

- 客户端与 Remote 平台角色保持独立；本目录研究 Mac 被控端，客户端可以是 Windows、macOS 或 Linux。
- 默认对齐正式 Windows 的控制权、输入状态、背压与低延迟规则；平台差异应记录证据和理由。
- 输入不能穿透到其他 APP 或系统遮挡层；失焦、断连和切换会话时必须清理持键／按键状态。
- 通过浏览器中的 VNC 操作 Mac；用户已明确全局 Windows computer use 会干扰其工作。系统认证交由用户完成，密码不进入聊天或日志。
- 保留用户正在验收的窗口和连接，必要时可保持 Mac 唤醒；需要实际观察结果时给出简短测试步骤。
