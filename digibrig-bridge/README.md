# Digibrig QUIC bridge — experimental

This is an early Rust prototype, not yet ready for on-air use. The router sends
and receives 48 kHz mono signed 16-bit audio in 10 ms QUIC datagrams. Each frame
uses lossless LZ4 compression when it reduces its size and otherwise carries raw
PCM. Protocol version 3 requires matching updated clients and router. A reliable
QUIC stream carries serial bytes and optional modem-line commands. Authentication
uses a pinned server certificate and a separate shared token.

Digibrig is the project; Digirig is one supported radio interface. A panadapter
sound card is planned, but this prototype currently supports only one audio path.
Some executable, configuration, and device identifiers retain their `digirig`
names for compatibility.

The prototype was built for OpenWrt ARM, Linux x86-64 and Windows x86-64. The
Windows executable was cross-compiled but has not been run on Windows. Audio
dropouts were observed in a short hardware test; latency, sample-clock drift,
waveform fidelity and long-running reliability have not been measured. Keep the
radio disconnected while testing.

## Safety and audio processing

The OpenWrt service and sound hotplug script set Digirig capture to step 6
(-6 dB on the C-Media codec). Set the rig's line-output level while observing
the capture meter, and use the listener's media volume for listening comfort.
The Digirig playback mixer is set to 100%. It feeds the rig's transmit audio
input.

The router attempts to disable the Digirig's `Auto Gain Control` mixer switch
when the sound device appears and when the service starts. It also checks and
disables the switch at the start of every authenticated session, refusing the
session if it cannot verify that the switch is off. A device power cycle can
briefly restore its default before the hotplug handler runs. Verify it with:

```sh
ssh root@192.168.1.158 "amixer -c 0 sget 'Auto Gain Control'"
```

The router denies remote RTS/DTR assertions unless explicitly started with
`--allow-ptt`. A line assertion must be refreshed every 2 s; otherwise it is
released. Disconnect and process-error handling also attempts to release both
lines. Physical PTT behavior, including adapter-open transients and process
crashes, has **not** been verified. CAT serial commands can themselves key some
radios even when RTS/DTR control is disabled.

On Windows, disable audio enhancements on **both** virtual input and output
devices, including automatic gain, echo cancellation, noise suppression and
communications processing where offered. Microsoft's instructions cover the
[input](https://support.microsoft.com/en-gb/office/disable-audio-enhancements)
and [output](https://support.microsoft.com/en-us/windows/hardware/audio/fix-sound-or-audio-problems-in-windows)
settings. The client uses the system audio backend and does not currently detect
or disable Windows or driver enhancements; shared-mode conversion can still alter
samples. Disable similar effects in the radio application and verify levels and
waveform fidelity before use.

## Build

From this directory, with the OpenWrt toolchain already built:

```sh
rustup target add armv7-unknown-linux-musleabihf
./scripts/build-router.sh
cargo build --locked --release --features cpal --bin digibrig-client
cargo test --features cpal
```

`build-router.sh` builds the router with cpal against the image's libasound. It
links OpenWrt's shared musl, whose `time_t` is 64-bit on 32-bit ARM, and the
`libc` crate is told so; `vendor/alsa-0.11.0` carries the one fix `alsa` 0.11 needs
for that (see its `PATCHED.md`).

On the router, `digibrig-router --list-audio` lists the sound devices, and with the
service stopped `digibrig-router --test-audio 5` captures and plays silence for
five seconds and reports the frames each way. `--audio` selects the device: an
ALSA card name such as the default `hw:Device,0`, a cpal device ID from the list,
or part of a device's description.

On Windows, install Rust and a compatible C toolchain, then use the same `cargo
build --locked --release --features cpal --bin digibrig-client` command. The
client uses WASAPI on Windows and ALSA on Linux. On this PC, ALSA routes the
local virtual devices through PipeWire; no networked PulseAudio service is used.

## Current router installation

The experimental service is installed as `/usr/sbin/digibrig-router` and runs
under procd as `digibrig-bridge`. UDP port 7443 is permitted from the home
subnet and the configured UniFi Teleport client subnet `192.168.2.0/24`;
authentication is required. The VPN subnet is specific to this installation and
should be checked if UniFi changes its allocation. The initial installer only
allows the home subnet; to restore the VPN rule after a fresh install:

```sh
uci add_list firewall.digirig_quic.src_ip='192.168.2.0/24'
uci commit firewall
/etc/init.d/firewall reload
```

The certificate and token must still be supplied by every client. The client
certificate and secret token are in `~/.config/digirig/`; keep the token private.
The router's server key and token are in `/etc/digirig/`. These files and the service binary are included in
the router's sysupgrade backup configuration.

Check the service with `ssh root@192.168.1.158 /etc/init.d/digibrig-bridge status`.
The router advertises `_digibrig._udp.local.` via IPv4 mDNS/DNS-SD, and the
client discovers it automatically on the same LAN. Discovery provides an
address only: the client still verifies the pinned certificate before sending
its token. Advertisements and `--list-servers` output are unauthenticated.
Multicast can be blocked by client isolation, firewalls, or network boundaries;
discovery across different subnets requires suitable mDNS forwarding.

To see discovered endpoints or connect directly if discovery is unavailable:

```sh
./target/release/digibrig-client --list-servers
./scripts/digibrig.sh --baud 19200 --server 192.168.1.158:7443
```

The router firewall allows IPv4 UDP 5353 multicast from the configured home
subnet. The existing QUIC firewall rule still controls access to port 7443.
The router accepts `--no-mdns` if advertising should be disabled. An explicit
`--server` bypasses discovery; `--server-name` remains the certificate name,
which is independent of the advertised mDNS hostname.

For a three-second audio probe that sends silence and does not assert RTS/DTR:

```sh
./target/release/digibrig-client --probe \
  --certificate "$HOME/.config/digirig/cert.pem" \
  --token-file "$HOME/.config/digirig/token"
```

## Linux virtual devices

Start the serial pair, virtual audio devices and client together:

```sh
./scripts/digibrig.sh --baud 19200
```

Select **Digibrig RX audio** as the radio application's input, **Digibrig TX
audio** as its output, and the printed serial path as its port. The serial path
is stable across launcher restarts (normally `/run/user/1000/digibrig-radio` on
this PC); it exists while the launcher is running. Stop the launcher
with Ctrl+C. Use the baud rate required by the radio. The PTY pair passes serial
bytes only, not RTS/DTR; it can only support PTT via serial protocol commands.
Changes made by the application on its PTY are not automatically propagated.

For manual setup, `scripts/linux-serial.sh` and `scripts/linux-audio.sh` can also
be run separately. `DIGIRIG_CERTIFICATE`, `DIGIRIG_TOKEN_FILE`, and
`DIGIRIG_CLIENT` override the launcher's credential and executable paths.

### WSJT-X receive and headphone monitoring

With the launcher running, set these in WSJT-X **Settings → Audio**, both Mono:

- **Input:** `digirig.rx.source` (Digibrig RX audio), from the radio.
- **Output:** `digirig.tx.sink` (Digibrig TX audio), to the radio.

In **Settings → Radio**, select the printed serial path. For the G90, use
19,200 baud, 8 data bits, no parity, one stop bit, and no flow control. The
launcher must also use `--baud 19200`.

To listen on headphones at the same time, leave WSJT-X connected to its input
and run a second loopback in another terminal. On this PC, for the analog
headphone output:

```sh
pw-loopback -n digibrig-monitor -c 1 -m '[ MONO ]' -l 40 \
  -C digirig.rx.source \
  -P alsa_output.pci-0000_08_00.4.analog-stereo
```

PipeWire copies the receive source to both WSJT-X and the monitor; mono is
played through both headphone channels. Set a low headphone volume first and
adjust the `digibrig-monitor` playback stream in the volume control. Its volume
is separate from the WSJT-X input level. `wpctl status` shows the monitor and
audio devices; `wpctl inspect ID` shows a device's `node.name` if a different
headphone output needs to be substituted for `-P`. Object IDs may change.
Stop monitoring with Ctrl+C in the monitor terminal; the launcher and WSJT-X
continue running. If the launcher restarts, reopen WSJT-X's serial and audio
connections and restart the monitor if necessary.

## Buffering and monitoring

Each receiver has an adaptive jitter buffer. Its target starts at 40 ms, grows
when frames are missing, and falls slowly after a stable period, between 20 and
120 ms. With experimental clock recovery enabled, the actual queue can shrink
gradually as the target falls; without it, no queued samples are discarded solely
to reduce the target. The router captures and plays through cpal (ALSA on
OpenWrt) in 10 ms periods by default; `--audio-period-frames` changes the period.
It numbers capture frames on the audio thread, so a frame the network side has no
room for leaves a numbered gap the client fills with silence, and the audio after
it keeps its timing. Sound card overruns and underruns are logged. These figures
are not end-to-end latency measurements.

Use `./scripts/digibrig.sh --baud 19200 --stats` for client counters every 30
seconds. The router service logs its counters on the same interval; inspect them
with `ssh root@192.168.1.158 "logread | grep 'audio rx='"`. Missing or late
frames and growing queues help identify unstable transport; payload byte counts
do not include QUIC, UDP or IP overhead. Buffering may replace missing audio with
silence, so lossless compression alone does not guarantee a lossless connection.

For experiments, `--audio-period-frames 480` asks the client backend for 10 ms
audio periods at 48 kHz. The client prints the period sizes actually reported by
the backend; support and rounding depend on the device. Smaller periods can
increase CPU load or cause dropouts. Without the option the backend chooses.
On the current PC, 480-frame periods were accepted, down from the backend's
2,048-frame choice. A short simultaneous packet-timing capture later observed
73–74 ms receive gaps at the PC while the router continued sending. Those gaps
were observed after the router's transmit capture point; their precise cause is
not established. With clock recovery disabled, short gaps can leave excess audio
queued long after the target falls.
The PC's receive GRO can merge packets before tcpdump sees them, so packet-capture
gaps and packet sizes with GRO enabled do not necessarily describe individual
wire packets. In one 65-second comparison per setting, neither GRO-on nor
GRO-off showed new audio missing frames; this is too short to evaluate rare gaps.
The original GRO setting was restored.

On this PC, recurring roughly five-minute audio interruptions correlated with a
`wlp5s0` background scan. On 2026-11-28, the scan began at 14:35:36 local time;
both bridge receivers reported missing audio in that interval. The active
association's wpa_supplicant `bgscan` was changed from `simple:30:-65:300` to
an empty setting. No new scan or missing frames occurred through the next
expected scan window. A root-owned NetworkManager dispatcher script is installed
at `/etc/NetworkManager/dispatcher.d/90-digibrig-wifi-bgscan` to repeat this
on connection-up for this PC's `wlp5s0` and home profile UUID only. The source
copy is `../digibrig-tools/90-digibrig-wifi-bgscan`. Background-scan-based roaming
is reduced while this profile is active. The handler was tested by invoking it
with a simulated up event; a real reconnect/reboot has not yet been tested.

To remove the persistent hook and restore the original setting on the current
association (currently network id 0):

```sh
sudo rm /etc/NetworkManager/dispatcher.d/90-digibrig-wifi-bgscan
sudo wpa_cli -i wlp5s0 set_network 0 bgscan '"simple:30:-65:300"'
```

Check `sudo wpa_cli -i wlp5s0 status` for the current network id before restoring;
do not apply the setting to a different connection.

With the radio disconnected, a short simultaneous probe measured about 0.88
Mbit/s combined IP traffic using compression, versus about 1.9 Mbit/s for raw
audio. Actual savings depend on the signal. On the router, an offline test of
idle audio measured roughly 0.2 ms for the 99th percentile LZ4 encoding time per
10 ms frame. End-to-end latency and radio waveform fidelity remain unmeasured.
The system allocator remains the default; `jemalloc` is an optional Cargo feature
for further experiments.

An experimental clock-recovery path is enabled by the supplied OpenWrt service
and `scripts/digibrig.sh`, and is installed on the current router. The feature
`clock-recovery-experiment` is compiled by default; the binaries activate it
only when given `--experimental-clock-recovery`. To disable it for one client
run, use `DIGIBRIG_CLOCK_RECOVERY=0 ./scripts/digibrig.sh --baud 19200`. To
disable it on the router, remove the flag from the service and restart it.
It adjusts playback rate by up to 1,000 ppm using linear interpolation,
so samples can change and frequency shifts during correction. Simulations cover
queue recovery, clock skew and tone error. Six simulated FT8 messages at -20 dB
were decoded with correction at both limits and in the control run; one message
was marked uncertain in all three runs. This is not a radio or weak-signal
reliability validation. An isolated router benchmark processed 20 seconds of
synthetic audio in about 367 ms; it did not include the rest of the bridge.
The integrated jitter path has synthetic reordering, loss and queue-drain tests;
long-running and real-radio tests remain necessary. `correction_ppm` in `--stats`
reports the applied correction. `queued_ms` counts complete jitter-buffered
frames and excludes the partially consumed frame and other device buffers.

## Windows virtual devices

Install appropriate virtual audio and virtual null-modem COM-port drivers on the
Windows machine. Two independent virtual audio paths are required: radio app
output → client input for TX, and client output → radio app input for RX. Use
`digibrig-client.exe --list-audio` to find the client-side devices; pass their
names or IDs via `--input` and `--output`, and pass the bridge side of the
virtual COM pair via `--serial`. Copy the certificate and token to that machine
over a secure channel. `--map-modem` is experimental, depends on the virtual
driver's wiring, and cannot key the router unless its service explicitly enables
RTS/DTR. It has not been tested on Windows.

### Serial teardown and CAT PTT watchdog (development)

Control protocol version 3 uses length-delimited CBOR over the authenticated
QUIC stream. Audio packets also carry version 3. Upgrade the router and every
client together; older clients cannot connect to this version.

Clients may register up to eight opaque serial teardown steps (1–256 bytes
each, at most 2048 bytes total). The router sends them in order on session
cleanup. The sequence should be safe to repeat: it can also run on an explicit
request or after a lease expires, and then again on disconnect. A client that
uses the lease must wait for the router to acknowledge that it is armed before
sending any command that can key the radio, and refresh it before its 2 s
deadline. Raw serial clients remain responsible for their own PTT behavior.

The desktop companion accepts repeatable `--teardown-hex` arguments, one
hex-encoded serial step each. They register disconnect cleanup only; they do
not monitor whether WSJT-X or another program using the virtual port is
still running, and do not provide a PTT lease. Use commands appropriate for
the configured radio and serial settings.

The router advertises its CAT PTT watchdog in the authenticated handshake.
When a capable client starts a CAT transmission, it supplies both the radio's
key and unkey commands. The router retains the unkey command, requires lease
refreshes, and sends unkey after 2 s without a refresh or during session
cleanup. A late refresh does not re-key the radio. Desktop applications can continue
to use the serial interface; their raw CAT PTT commands are not
covered by this lease. A client must not use guarded CAT PTT unless the router
advertises the capability.

This is not a guarantee against router power loss, forced termination of the
router process, serial failure, or a radio that ignores its CAT release command.
If a serial write fails or times out after a partial command, retrying can send
that command's prefix again; the bridge cannot tell how the radio interpreted it.
The updated router and a capable client need to be deployed and tested with a
dummy load before relying on this path for transmission.

## Optional G90 panadapter

Connect the G90 quadrature output to the stereo input of the ICUSBAUDIO2D
(USB ID `0d8c:8810`). Keep the Digirig (`0d8c:0012`) connected for FT8.
Update the router binary, init script and sound hotplug script together.
The scripts select the Digirig mixer by USB ID even if the cards change order.

While streaming, a dedicated Linux capture thread reads 96 kHz
packed 24-bit stereo, forms L − jR, removes the block mean, applies a Hann
window and estimates conjugate leakage from asymmetric peaks. Both FFT sizes cover 96 kHz. FT8YL displays the inner 80 kHz.

After authentication the default is continuous delivery on one server-initiated
unidirectional QUIC stream, starting with ASCII `IQ01` followed by fixed-size
rows. A receiver can stop the stream to end delivery for this connection.
A consumer that does not read the stream should advertise zero incoming
unidirectional streams to avoid unsolicited traffic. Both FT8YL and the
audio-only desktop client do this during
the handshake, including on reconnect, so the router leaves the card closed.

For on-demand use, open a second bidirectional stream and send the four-byte
format identifier, then one byte per requested row. Close this stream to
stop capture. An idle request stream times out after two seconds.

| Format | FFT bins | Bin spacing | Hop | Rows/s | Payload/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| IQ01 (default push or on demand) | 8192 | 11.72 Hz | 8192 | 11.72 | 96 kB |
| IQ02 (FT8YL on demand) | 16384 | 5.86 Hz | 3072 | 31.25 | 512 kB |

One unsigned byte represents each bin, starting at −48 kHz with DC halfway
through the row. The nominal level in dBFS is `byte / 2 - 128`. Only the
latest capture row is retained. FT8YL pipelines up to three requests to
cover Wi-Fi latency and stops requesting rows when the view is paused.
The audio datagram format and CAT stream are unchanged.

### Optional I/Q noise calibration

With the radio off and normal cables connected, record at least 10 seconds
of raw 96 kHz packed S24_3LE stereo on the I/Q card. Use the same gain as
during reception. The card must be free while recording. Run
`python3 scripts/iq-profile.py radio-off.s24le noise.iqn` with NumPy installed.
Copy the resulting profile to `/etc/digirig/noise.iqn` on this router only.
The next spectrum subscription loads it. Rename it and reopen the spectrum
to disable compensation. Recalibrate after wiring or gain changes.

The IQN1 file contains the four-byte magic followed by 8192 and 16384
one-byte attenuation limits in half-dB steps. Compensation reduces stationary
excess at calibrated frequencies in the displayed spectrum. It can also
reduce weak signals sharing those bins. It does not repair interference in
the analog path or change the Digirig audio used for decoding.

### Reliable transmit audio (TX01)

Clients request both `tx_lead` and `reliable_tx` during authentication.
When the router confirms both, it grants one client unidirectional QUIC
stream at a time. RX stays on datagrams. Older peers continue using TX
datagrams. A failed stream never switches transport mid-transmission.

Each stream begins with `TX01` and a big-endian u64 playback generation
(1 for the first arm, advanced once per arm and release). Each audio packet
has a big-endian u16 length followed by the existing encoded 10 ms frame,
numbered from zero. The router waits for 24 frames at startup (about 120 ms
at the initial 2x send rate). Release discards queued and partial frames.
The periodic `rendered` counter counts frames handed to audio playout.
It does not measure RF output. Compare cumulative counter deltas after
release, since a stream may finish while the output queue still drains.

The TX delivery line reports the largest gap between complete TX01 frames.
`before_frame` is the zero-based frame ending that gap. `udp_delta` counts all
connection datagrams processed between samples, including the one ending the gap.
`queue_at_gap_ms` samples the playback queue before adding the frame.
`min_playing_queue_ms` is the smallest such sample after rendering starts,
excluding the final drain. It is -1 if playback had not started at the last
sample. These measurements do not identify carrier loss or RF quality.

### Optional staged PCM playback

PC applications (including WSJT-X via a virtual sound device) continue to use
the ordinary bidirectional PCM datagram path. No CAT, slot timing or waveform
knowledge is required for network audio. Only reliable TX sessions advertise
`staged_tx`. A client can then open TX02 instead of TX01, send the next epoch
and 48 raw 10 ms mono S16LE blocks at 48 kHz, and hold them outside playback.
Only GO on that stream during the matching armed window releases the prefix.
Normal framed audio resumes at sequence 48. A reset, incomplete prefix or
2.5 s staging timeout discards pending bytes. Staging never arms or refreshes
the lease. Release still flushes the playback generation.

Once the complete prefix is buffered, the router sends TXOK and the originating
unidirectional stream index (u64 big-endian) on a new server-initiated
bidirectional stream. Wait for the matching receipt before arming. An epoch
alone cannot distinguish retries after a cancelled preparation.

### Receive rate

The capture device stays at 48 kHz. Each session starts with the existing
48 kHz datagrams. The CBOR control message `{"type":"receive_rate","hz":12000}`
selects filtered 12 kHz receive audio. Use 48000 to return to full rate.
An RX12 datagram carries the four ASCII bytes RX12, a big-endian u32 sequence,
and 120 signed little-endian 16-bit mono samples. Both formats use the same
sequence and 10 ms cadence. Playback and TX are independent of this setting.
