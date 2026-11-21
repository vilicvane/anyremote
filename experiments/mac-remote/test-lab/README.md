# AnyRemote Test Lab

统一的 macOS 预研 GUI 宿主。本轮运行 Safari／TextEdit 菜单 AX 探针；后续探针继续加入同一程序，以运行模式区分，避免每次创建新的临时应用身份。

固定身份：Bundle ID `dev.anyremote.research.TestLab`，应用 `AnyRemote Test Lab.app`，可执行文件 `TestLab`。它是 accessory GUI 应用，采用 debug 构建。本目录的全部 `*.swift` 一起编译；GUI 顶层入口放在 `main.swift`，并根据参数选择 `safari` 或 `textedit`，不可同时运行两种模式。

在 Mac 上构建并运行：

```bash
SIGN_IDENTITY='Apple Development: Your Name (TEAMID)' \
  bash build.sh "$HOME/Applications"

open -g -n -W "$HOME/Applications/AnyRemote Test Lab.app" --args safari /absolute/path/to/run
open -g -n -W "$HOME/Applications/AnyRemote Test Lab.app" --args textedit /absolute/path/to/run
```

`SIGN_IDENTITY` 必须是本机已有的 Apple Development 身份完整名称；脚本不搜索、导出或复制凭据，不回退到临时签名。复用输出目录前先退出正在运行的宿主。构建脚本只生成并验签应用，不安装、不启动。

首次打开应用时会检查辅助功能权限。授权后再运行指定模式。每轮使用新的输出目录，其中 `status.json` 记录本次进程权限，`safari.json` 或 `textedit.json` 记录观测；省略输出目录时写到 `~/Library/Logs/AnyRemote Test Lab/`。菜单读取只保留允许的固定标题及状态，动态文档／网页标题脱敏。TextEdit 测试只对本轮已保存的测试文档执行关闭命令。

固定 Bundle ID 和开发签名便于复用测试身份，但不同 macOS 系统权限、签名／证书或系统策略变化仍可能要求重新授权。辅助功能、屏幕录制等权限分别验证；不承诺统一宿主可以免除后续授权。
