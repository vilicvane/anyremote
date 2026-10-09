# AnyRemote

以单个 APP 为单位的远程交互项目。正式版从 Windows 开始，使用 Rust 开发。

`main` 是正式开发分支，目前只建立工作目录和预研参考入口，尚未引入产品实现。

## 工作目录

```text
anyremote/
  .git/         正式版仓库，分支 main
  AGENTS.md     开发约定和预研入口
  docs/         正式版文档
  research/     独立预研仓库，分支 research/windows-app-remoting
  artifacts/    本机实验数据，不进入 Git
```

两个仓库都使用 `https://github.com/vilicvane/anyremote.git` 作为远端，具有独立的 Git 历史。`research/` 被正式版忽略，不是子模块，也不是产品构建依赖。

新机器需要查阅预研源码时，在正式版根目录执行：

```sh
git clone --single-branch --branch research/windows-app-remoting https://github.com/vilicvane/anyremote.git research
```

模块位置、验证结论及本机实验数据的位置见 [预研参考](docs/research-reference.md)。
