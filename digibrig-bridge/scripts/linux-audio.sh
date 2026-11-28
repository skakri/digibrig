#!/usr/bin/env bash
# Create temporary PipeWire endpoints for radio software and start the client.
set -euo pipefail

client=${DIGIRIG_CLIENT:-"$(cd "$(dirname "$0")/.." && pwd)/target/release/digibrig-client"}
config=$(mktemp "${XDG_RUNTIME_DIR:-/tmp}/digirig-alsa.XXXXXX")
tx_pid=
rx_pid=
cleanup() {
    [[ -z "$tx_pid" ]] || kill "$tx_pid" 2>/dev/null || true
    [[ -z "$rx_pid" ]] || kill "$rx_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -f "$config"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

cat > "$config" <<'EOF'
</usr/share/alsa/alsa.conf>
pcm.digirig_bridge {
    type pipewire
    capture_node "digirig.tx.source"
    playback_node "digirig.rx.sink"
    hint.description "Digibrig Bridge"
}
EOF

pw-loopback -n digirig-tx -c 1 -m '[ MONO ]' \
    -i '{ node.name = digirig.tx.sink node.description = "Digibrig TX audio" media.class = Audio/Sink }' \
    -o '{ node.name = digirig.tx.source node.description = "Digibrig TX bridge" media.class = Audio/Source }' &
tx_pid=$!
pw-loopback -n digirig-rx -c 1 -m '[ MONO ]' \
    -i '{ node.name = digirig.rx.sink node.description = "Digibrig RX bridge" media.class = Audio/Sink }' \
    -o '{ node.name = digirig.rx.source node.description = "Digibrig RX audio" media.class = Audio/Source }' &
rx_pid=$!

ready=
for _ in {1..50}; do
    nodes=$(pw-dump)
    if [[ "$nodes" == *digirig.tx.source* && "$nodes" == *digirig.rx.sink* ]]; then
        ready=1
        break
    fi
    kill -0 "$tx_pid" "$rx_pid" 2>/dev/null || { echo 'PipeWire loopback failed' >&2; exit 1; }
    sleep 0.1
done
[[ -n "$ready" ]] || { echo 'PipeWire endpoints did not appear' >&2; exit 1; }

echo 'Select Digibrig RX audio as input and Digibrig TX audio as output in your radio application.' >&2
ALSA_CONFIG_PATH="$config" "$client" --input alsa:digirig_bridge --output alsa:digirig_bridge "$@"
