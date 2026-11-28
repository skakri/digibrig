#!/usr/bin/env bash
# Start the temporary Linux virtual devices and QUIC client together.
set -euo pipefail

# Enable clock recovery unless explicitly disabled for this run.
if [[ ${DIGIBRIG_CLOCK_RECOVERY:-1} == 1 ]]; then
    found=
    for arg in "$@"; do
        [[ $arg != --experimental-clock-recovery ]] || found=1
    done
    [[ -n $found ]] || set -- --experimental-clock-recovery "$@"
fi

project=$(cd "$(dirname "$0")/.." && pwd)
config_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/digirig
certificate=${DIGIRIG_CERTIFICATE:-"$config_dir/cert.pem"}
token=${DIGIRIG_TOKEN_FILE:-"$config_dir/token"}
[[ -r "$certificate" && -r "$token" ]] || { echo 'Client certificate or token not found' >&2; exit 1; }
for arg in "$@"; do
    [[ "$arg" != --serial && "$arg" != --serial=* ]] || { echo 'This launcher creates the serial pair; do not pass --serial' >&2; exit 1; }
done

log=$(mktemp "${XDG_RUNTIME_DIR:-/tmp}/digirig-serial-log.XXXXXX")
serial_pid=
cleanup() {
    [[ -z "$serial_pid" ]] || kill "$serial_pid" 2>/dev/null || true
    [[ -z "$serial_pid" ]] || wait "$serial_pid" 2>/dev/null || true
    rm -f "$log"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

"$project/scripts/linux-serial.sh" >"$log" 2>&1 &
serial_pid=$!
radio=
bridge=
for _ in {1..50}; do
    radio=$(sed -n 's/^Radio application: //p' "$log")
    bridge=$(sed -n 's/^Bridge client: *//p' "$log")
    [[ -n "$radio" && -n "$bridge" ]] && break
    kill -0 "$serial_pid" 2>/dev/null || { cat "$log" >&2; exit 1; }
    sleep 0.1
done
[[ -n "$radio" && -n "$bridge" ]] || { echo 'Serial pair did not appear' >&2; exit 1; }
printf 'Radio application serial port: %s\n' "$radio"
printf 'RTS/DTR are not carried by this Linux virtual serial pair.\n' >&2

"$project/scripts/linux-audio.sh" --certificate "$certificate" --token-file "$token" --serial "$bridge" "$@"
