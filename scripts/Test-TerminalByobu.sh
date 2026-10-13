#!/usr/bin/env bash
# Live acceptance using an isolated tmux server, Byobu configuration and PTY.
# Only test deadlines use timeouts; attachment/input completion use tmux events.
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
test_dir=$(mktemp -d)
socket=anyremote-byobu-test-$$
terminal_pid=
cleanup() {
    tmux -L "$socket" kill-server 2>/dev/null || true
    if [[ -n $terminal_pid ]]; then
        kill "$terminal_pid" 2>/dev/null || true
        wait "$terminal_pid" 2>/dev/null || true
    fi
    rm -rf -- "$test_dir"
}
trap cleanup EXIT
export BYOBU_CONFIG_DIR=$test_dir/config
export TERM=xterm-256color
unset TMUX BYOBU_WINDOWS BYOBU_BACKEND BYOBU_INCLUDED_LIBS
mkdir -- "$BYOBU_CONFIG_DIR"
printf 'BYOBU_BACKEND=screen\n' > "$BYOBU_CONFIG_DIR/backend"
printf 'original-user-window-set\n' > "$test_dir/original-windows"
ln -s "$test_dir/original-windows" "$BYOBU_CONFIG_DIR/windows.tmux"

tmux -L "$socket" -f /dev/null new-session -d -s managed 'bash --noprofile --norc'
tmux -L "$socket" new-session -d -s other
pane_pid=$(tmux -L "$socket" display-message -p -t '=managed:' '#{pane_pid}')
bash "$script_dir/Configure-TerminalByobu.sh" enable "$socket" managed
bash "$script_dir/Configure-TerminalByobu.sh" enable "$socket" managed

mkfifo -- "$test_dir/input"
exec 9<> "$test_dir/input"
tmux -L "$socket" set-hook -g client-attached 'wait-for -S acceptance-attached'

attach() {
    # `script` supplies a real terminal. Byobu receives no command-line arguments.
    timeout 30 script -qefc byobu /dev/null < "$test_dir/input" > "$test_dir/terminal.log" 2>&1 &
    terminal_pid=$!
    timeout 10 tmux -L "$socket" wait-for acceptance-attached
    [[ $(tmux -L "$socket" list-clients -F '#{client_session}') == managed ]]
    [[ $(tmux -L "$socket" display-message -p -t '=managed:' '#{pane_pid}') == "$pane_pid" ]]
}
detach() {
    printf '\002d' >&9
    # The PTY's outer timeout bounds a stuck detach; successful completion has
    # no polling or fixed wait.
    wait "$terminal_pid"
    terminal_pid=
}

attach
printf "export ANYREMOTE_BYOBU_PROOF=preserved; tmux wait-for -S acceptance-input\r" >&9
timeout 10 tmux -L "$socket" wait-for acceptance-input
detach
attach
printf "printf 'BYOBU_%%s\\\\n' \"\$ANYREMOTE_BYOBU_PROOF\"; tmux wait-for -S acceptance-proof\r" >&9
timeout 10 tmux -L "$socket" wait-for acceptance-proof
tmux -L "$socket" capture-pane -p -t '=managed:' | grep -q '^BYOBU_preserved'
detach
printf 'PASS: plain byobu selects the exact session; input, detach and reattach retain the shell.\n'

# A missing target must fail rather than attach to `other` or create a new shell.
tmux -L "$socket" kill-session -t '=managed'
if timeout 10 script -qefc byobu /dev/null < /dev/null > "$test_dir/missing.log" 2>&1; then
    printf 'Missing session unexpectedly succeeded.\n' >&2
    exit 1
fi
[[ $(tmux -L "$socket" list-sessions -F '#{session_name}') == other ]]

printf '\n# user change\n' >> "$BYOBU_CONFIG_DIR/backend"
if bash "$script_dir/Configure-TerminalByobu.sh" disable 2> "$test_dir/conflict.log"; then
    printf 'Modified user configuration was overwritten.\n' >&2
    exit 1
fi
cp -- "$BYOBU_CONFIG_DIR/.anyremote-default-session/installed-backend" "$BYOBU_CONFIG_DIR/backend"
bash "$script_dir/Configure-TerminalByobu.sh" disable
[[ $(cat -- "$BYOBU_CONFIG_DIR/backend") == BYOBU_BACKEND=screen ]]
[[ -L $BYOBU_CONFIG_DIR/windows.tmux ]]
cmp -- "$BYOBU_CONFIG_DIR/windows.tmux" "$test_dir/original-windows"
[[ ! -e $BYOBU_CONFIG_DIR/.anyremote-default-session ]]
printf 'PASS: missing target fails; configuration conflicts are preserved; original files and symlink restored.\n'
