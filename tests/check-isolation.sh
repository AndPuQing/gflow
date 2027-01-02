#!/usr/bin/env bash
# Linux CI runs the normal suite from a simulated, already configured account.
set -euo pipefail

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
root=$(mktemp -d /tmp/gflow-check.XXXXXX)
socket="$root/tmux-$(id -u)/default"
cleanup() {
    if [[ -S $socket ]]; then tmux -S "$socket" kill-server || true; fi
    rm -rf -- "$root"
}
trap cleanup EXIT

export HOME="$root" XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data"
export XDG_RUNTIME_DIR="$root/run" XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache"
export GFLOW_EXECUTOR__TYPE=invalid GFLOW_DAEMON__PORT=2
mkdir -p "$root"/{config/gflow,config/systemd/user,data/gflow/logs,run,state,cache}
echo 'invalid config' > "$root/config/gflow/gflow.toml"
echo 'invalid queue' > "$root/config/gflow/queue-$(cat /etc/machine-id).json"
echo 'existing service' > "$root/config/systemd/user/gflowd.service"
echo 'existing log' > "$root/data/gflow/logs/9001.log"

unset TMUX TMUX_PANE BASH_ENV ENV DBUS_SESSION_BUS_ADDRESS
export TMUX_TMPDIR="$root" SHELL=/bin/bash
if command -v tmux >/dev/null; then
    mkdir -m 700 "$(dirname "$socket")"
    tmux -S "$socket" -f /dev/null new-session -d -s gflow_server 'sleep 1800' \; \
        new-session -d -s gflow_server_new_other 'sleep 1800' \; \
        new-session -d -s gjob-1 'sleep 1800' \; set-environment -g GFLOW_CANARY untouched
    export TMUX="$socket,12345,0" TMUX_PANE=%42
fi

snapshot() {
    if command -v tmux >/dev/null; then
        tmux -S "$socket" show-environment -g | sha256sum
        tmux -S "$socket" list-sessions -F '#{session_name} #{session_id} #{pid}'
    fi
    find "$root"/{config,data,run,state} -type f -print0 | sort -z | xargs -0 -r sha256sum
}
snapshot > "$root/before"
status=0
cargo test --locked --all-features --workspace "$@" || status=$?
snapshot > "$root/after"
diff -u "$root/before" "$root/after"
echo "Developer sessions, environment, configuration and data unchanged"
exit "$status"
