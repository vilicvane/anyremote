#!/usr/bin/env bash
# Configure the current user's plain `byobu` command using Byobu's window-set
# configuration. This does not own the tmux server or change its running panes.
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }
usage() {
    die 'Usage: Configure-TerminalByobu.sh enable SOCKET SESSION | disable'
}

action=${1:-}
case "$action" in
    enable) [[ $# == 3 ]] || usage ;;
    disable) [[ $# == 1 ]] || usage ;;
    *) usage ;;
esac

# Match Byobu's legacy/XDG directory selection. An explicit BYOBU_CONFIG_DIR
# also supports custom installations and isolated acceptance tests.
if [[ -n ${BYOBU_CONFIG_DIR:-} ]]; then
    config_dir=$BYOBU_CONFIG_DIR
elif [[ -d $HOME/.byobu ]]; then
    config_dir=$HOME/.byobu
else
    config_dir=${XDG_CONFIG_HOME:-$HOME/.config}/byobu
fi
state_dir=$config_dir/.anyremote-default-session

check_installed() {
    local name
    for name in windows.tmux backend; do
        [[ ! -L $config_dir/$name ]] &&
            cmp -s -- "$config_dir/$name" "$state_dir/installed-$name" ||
            die "$config_dir/$name changed after installation; preserve it and resolve manually. Backups: $state_dir"
    done
}

if [[ $action == disable ]]; then
    [[ -d $state_dir ]] || die 'AnyRemote Byobu default is not installed.'
    check_installed
    for name in windows.tmux backend; do
        if [[ -e $state_dir/original-$name || -L $state_dir/original-$name ]]; then
            # Move the saved object back, including a pre-existing symlink.
            mv -fT -- "$state_dir/original-$name" "$config_dir/$name"
        else
            rm -- "$config_dir/$name"
        fi
        rm -- "$state_dir/installed-$name"
    done
    rmdir -- "$state_dir"
    printf 'Restored Byobu defaults. tmux sessions and programs are still running.\n'
    exit 0
fi

socket=$2
session=$3
for value in "$socket" "$session"; do
    # windows.tmux is expanded as command-line words by Byobu. Keep values
    # within the same bounded name alphabet accepted by anyremote-terminal.
    [[ $value =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$ ]] || die "Invalid tmux name: $value"
done
command -v byobu-tmux >/dev/null || die 'Install Byobu with its tmux backend first.'
[[ -z ${BYOBU_WINDOWS:-} ]] || die 'Unset BYOBU_WINDOWS before selecting a default window set.'
tmux -L "$socket" has-session -t "=$session" || die 'The target session must already exist.'
mkdir -p -- "$config_dir"

if [[ -e $state_dir ]]; then
    check_installed
    expected="-L $socket attach-session -t =$session"
    [[ $(cat -- "$state_dir/installed-windows.tmux") == "$expected" ]] ||
        die 'Another AnyRemote default is installed. Disable it before changing the target.'
    printf 'Byobu already opens %s on socket %s.\n' "$session" "$socket"
    exit 0
fi

# Preserve both the prior backend choice and startup commands. Do not replace
# a directory or silently follow a symlink while writing the managed files.
for name in windows.tmux backend; do
    [[ ! -d $config_dir/$name ]] || die "Not a configuration file: $config_dir/$name"
done
mkdir -m 700 -- "$state_dir"
for name in windows.tmux backend; do
    if [[ -e $config_dir/$name || -L $config_dir/$name ]]; then
        cp -a -- "$config_dir/$name" "$state_dir/original-$name"
    fi
done
printf '%s\n' "-L $socket attach-session -t =$session" > "$state_dir/installed-windows.tmux"
printf '%s\n' 'BYOBU_BACKEND=tmux' > "$state_dir/installed-backend"
for name in windows.tmux backend; do
    install -m 600 -- "$state_dir/installed-$name" "$state_dir/pending-$name"
    mv -fT -- "$state_dir/pending-$name" "$config_dir/$name"
done
printf 'Plain byobu now opens %s on socket %s. Backups: %s\n' "$session" "$socket" "$state_dir"
