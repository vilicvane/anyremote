# AnyRemote

AnyRemote is an app-level remote desktop solution for "any remote".

## Development Principles

- Under stand the project structure before you change anything.
- AnyRemote involves complex remote versions & behaviors, to achieve relative robustness, pursue simple/general/adaptive methods and solutions to features and bugs, avoid whitelists and unnecessarily strict conditions for almost nothing. Thus, every bug fix should ideally address a category of issues.
- If you failed to fix a bug in one shot, or found anything that suggests there's not a direct simple fix, ask for Opus/Carbon to first verify the issue itself and then the fix. Make sure to create tests that cover the issue in a generic way.
- Avoid magic timers and prefer the state/event driven approaches, if you must use a timer, use a robust multi-stage timer.

## Development Workflow

- Use the same worktree by default, create an isolated one if necessary.
- Commit & push when appropriate. After some major refactoring, ask the user to try out before push (as `main` branch CI would automatically release `latest` versions).
