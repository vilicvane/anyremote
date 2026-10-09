# 预研仓库的位置

2026-10-09 起，预研分支由 `codex/windows-session-dpi` 改名为 `research/windows-app-remoting`。正式版在同一远端的 `main` 分支重新开始，具有独立 Git 历史。

本机预研仓库移至 `C:/Users/vilicvane/Projects/vilicvane/anyremote/research/`，包含原 `.git`、源码、脚本、文档和 `target/`。进入正式开发前的验证代码基线为 `d6b2a40f8837f23efe0ba3009349e36bd5ba00d7`。

实验数据仍位于 `C:/Users/vilicvane/Projects/vilicvane/anyremote/artifacts/`。该目录包含按绝对路径注册的虚拟磁盘及实验服务所需数据，本次没有迁移 VM 存储，也没有重写历史报告。预研文档中原来的 `artifacts/...` 链接，在此本机布局中对应上一级目录下的 `artifacts/`。

旧构建产物已经移到本仓库的 `target/`。历史启动记录中的原绝对路径可能失效；重新运行实验前应重建对应程序并生成本轮启动记录。迁移不代表所有历史脚本已经重新验收，尤其不要直接重放固定旧路径的提权脚本。

两个仓库分别运行 Git 命令和提交，共用远端 `https://github.com/vilicvane/anyremote.git`。正式版只按模块参考本仓库，不把预研作为跨仓库构建依赖。
