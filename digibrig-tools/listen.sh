#!/usr/bin/env bash
# Play the Digirig's capture audio on the local PipeWire default output.
set -euo pipefail

router=${DIGIRIG_ROUTER:-root@192.168.1.158}
device=${DIGIRIG_CAPTURE_DEVICE:-hw:0,0}

if [[ ! "$device" =~ ^[[:alnum:]_,:.-]+$ ]]; then
    printf 'Invalid ALSA capture device: %s\n' "$device" >&2
    exit 1
fi

ssh -o BatchMode=yes -o ConnectTimeout=5 "$router" \
    "arecord -q -D '$device' -t raw -f S16_LE -r 48000 -c 1" |
    pw-play --raw --rate 48000 --channels 1 --format s16 --latency 20ms --volume 0.5 -
