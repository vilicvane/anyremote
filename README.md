# AnyRemote macOS Remote research

This independent checkout tracks [`research/macos-app-remoting`](https://github.com/vilicvane/anyremote/tree/research/macos-app-remoting). It preserves the macOS experiments, reports, and dependency snapshot from commit [`4f720fb`](https://github.com/vilicvane/anyremote/commit/4f720fb2dc8d51ef0de9e0cdd8617f9e7b424ed3). The directory split on 2026-10-23 does not constitute new device validation.

The research covers controlling apps on a Mac from clients on different platforms. It is not a formal macOS product backend.

## Start here

- [Native probes, fixtures, bridge, IME and client entry points](experiments/mac-remote/README.md)
- [Capability and permission boundaries](docs/mac-remote-capabilities.md)
- [Capture and input results](docs/mac-remote-prestudy.md)
- [Lock, sleep and session return](docs/mac-remote-session-prestudy.md)
- [Virtual display lifecycle](docs/mac-remote-virtual-display-prestudy.md)
- [QUIC interaction and control ownership](docs/mac-remote-interaction-prestudy.md)
- [Native IME experiments](docs/mac-remote-ime-prestudy.md)
- [H.264 latency, recovery and consent-overlay findings](docs/mac-remote-video-prestudy.md)
- [Application menu enumeration and invocation](docs/mac-remote-menu-prestudy.md)

The Windows research viewer uses the graphics and video crates inside this checkout. The remaining repository files are the fork-time dependency/reference snapshot. Formal development continues on `main`; do not redirect the viewer's path dependencies to another checkout.

```sh
cargo test --locked --manifest-path experiments/mac-remote/link/Cargo.toml
```

Native macOS builds require the Mac SDK and device permissions described by each tool's README. Code and unit-test checks do not replace device acceptance.

## Local layout and evidence

On the existing workstation this clone is `anyremote/research-macos/`, alongside the separate Windows research clone `anyremote/research/`. Each has its own `.git` directory; neither is a submodule or linked worktree.

Historical report references to `artifacts/...` still resolve from the outer `anyremote/` directory. Experiment logs, identities, credentials and old binaries are not copied into this clone or committed. Other relative source/build paths in the macOS reports refer to this checkout's root. Inspect old absolute launch paths before rerunning anything, and supply fresh explicit output/identity paths.

To obtain this research on another machine:

```sh
git clone --single-branch --branch research/macos-app-remoting https://github.com/vilicvane/anyremote.git research-macos
```

Repository boundaries and working rules are in [AGENTS.md](AGENTS.md).
