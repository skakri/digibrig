#!/usr/bin/env bash
# Create a temporary byte-only serial pair. Linux PTYs do not relay RTS/DTR.
set -euo pipefail

runtime=${XDG_RUNTIME_DIR:-/tmp/digirig-$(id -u)}
if [[ ! -d "$runtime" ]]; then
    mkdir -m 700 "$runtime"
fi
radio_link=$runtime/digibrig-radio
exec {lock_fd}>"$runtime/digirig-serial.lock"
flock -n "$lock_fd" || { echo 'A Digibrig serial pair is already running' >&2; exit 1; }
if [[ -e "$radio_link" || -L "$radio_link" ]]; then
    if [[ -L "$radio_link" && ! -e "$radio_link" ]]; then
        rm -- "$radio_link"
    else
        echo "Serial path already in use: $radio_link" >&2
        exit 1
    fi
fi
directory=$(mktemp -d "$runtime/digirig-serial.XXXXXX")
cleanup() {
    [[ -z "${socat_pid:-}" ]] || kill "$socat_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    if [[ -L "$radio_link" && $(readlink -- "$radio_link") == "$directory/radio" ]]; then
        rm -- "$radio_link"
    fi
    rm -f "$directory/radio" "$directory/bridge"
    rmdir "$directory" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

socat "PTY,raw,echo=0,link=$directory/radio" "PTY,raw,echo=0,link=$directory/bridge" &
socat_pid=$!
for _ in {1..50}; do
    [[ -e "$directory/radio" && -e "$directory/bridge" ]] && break
    kill -0 "$socat_pid" 2>/dev/null || { echo 'socat failed' >&2; exit 1; }
    sleep 0.1
done
[[ -e "$directory/radio" && -e "$directory/bridge" ]] || { echo 'serial endpoints did not appear' >&2; exit 1; }
ln -s -- "$directory/radio" "$radio_link"
printf 'Radio application: %s\nBridge client:     %s/bridge\n' "$radio_link" "$directory"
printf 'These PTYs carry serial bytes only; RTS/DTR are not relayed.\n' >&2
wait "$socat_pid"
