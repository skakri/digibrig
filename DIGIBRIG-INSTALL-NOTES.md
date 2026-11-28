# RT-AC58U v1 OpenWrt installation notes

The router is intended for a digirig-over-Wi-Fi setup. OpenWrt 25.12.6
(`ipq40xx/generic`, `asus_rt-ac58u`) was installed successfully; the digirig and
Wi-Fi configuration still needs to be done. The local OpenWrt clone was not used
to build the installed image.

## Serial connection

The router's serial header is labeled `VDD, RX, GND, TX`. Use 3.3 V TTL serial
at 115200 baud, 8 data bits, no parity and one stop bit. Do not connect VDD.

With a Bus Pirate 4 running community firmware 7.0:

- Bus Pirate GND → router GND
- Bus Pirate MISO (UART RX) → router TX
- Bus Pirate MOSI (UART TX) → router RX

Select UART mode at 115200, 8N1, idle high, and normal 3.3 V output. Run `W`
to enable the Bus Pirate interface, then use macro `(1)` and confirm to enter
the transparent UART bridge.

## Installation

1. Connect the computer to a yellow router LAN port. The computer's Wi-Fi also
   used `192.168.1.0/24`, so Ethernet was configured separately as
   `192.168.77.70/24`, without a default route, to avoid disrupting Wi-Fi.
2. Download the matching OpenWrt initramfs and sysupgrade images from the
   official 25.12.6 `ipq40xx/generic` release and verify both against its
   `sha256sums` file. Serve the initramfs via TFTP on `192.168.77.70`.
3. Power-cycle the router and select **1: Load System code to SDRAM via TFTP**
   from the serial boot menu. Enter router address `192.168.77.1`, TFTP server
   `192.168.77.70`, and the initramfs filename. The bootloader saved its
   environment before starting the RAM image.
4. Once the RAM system has booted, press Enter on serial for a root shell. Add
   the temporary address `192.168.77.1/24` to `br-lan` and transfer the
   sysupgrade image to `/tmp`; verify its checksum again on the router.
5. Back up the stock `jffs2` UBI volume before removing it. On this device it
   was `/dev/ubi0_5` and was copied to the host and verified with SHA-256. The
   copy is at `/tmp/rt-ac58u-openwrt/stock-jffs2.ubi`; `/tmp` is temporary and
   the copy is not a complete stock firmware backup.
6. Free the stock volume and install the image:

   ```sh
   ubirmvol /dev/ubi0 --name=jffs2
   sysupgrade -n -v /tmp/openwrt-sysupgrade.bin
   ```

   This removes the stock `jffs2` volume and changes the flash layout. Wait for
   the upgrade to complete and the router to reboot; do not interrupt power.

The upgrade reported success. After reboot, the serial shell reported OpenWrt
25.12.6 (`r33311-981c978eff`) and a mounted writable UBIFS overlay with roughly
55 MiB available. The default LAN address is `192.168.1.1`; take care when the
computer's Wi-Fi uses the same subnet. No root password has been configured yet.

The device-specific installation procedure is documented in the [OpenWrt device
support commit](https://lists.infradead.org/pipermail/lede-commits/2018-March/006388.html).

## Clone build setup

The local clone's development branch is configured for this device using the
untracked `digibrig.seed` file. The current `.config` and `feeds.conf` are ignored
by Git. The active feeds are packages, LuCI, routing and telephony; the optional
video feed was omitted because its Qt configuration produced a recursive
dependency warning. Some unselected video-related packages in the packages feed
may report missing optional dependencies as a result.

To initialize a fresh checkout with the same selections:

```sh
sed '/^src-git video /d' feeds.conf.default > feeds.conf
./scripts/feeds update -a
./scripts/feeds install -a
cp digibrig.seed .config
make defconfig
make -j12
```

The seed enables USB audio, CP210x USB serial, ALSA utilities, USB inspection,
`socat`, and LuCI. It does not start any network audio or serial services.
The PC runs PipeWire with its PulseAudio compatibility service; the network audio
and control protocol still needs to be chosen and tested. In particular, plain
serial byte forwarding alone does not establish how RTS/DTR push-to-talk control
will be transported.

The connected Digirig enumerates as a C-Media USB audio device and a CP210x
serial adapter (`/dev/ttyUSB0`). A 48 kHz, mono, 16-bit audio capture on
`hw:0,0` was verified over SSH. To listen on the PC's default PipeWire output:

```sh
./digibrig-tools/listen.sh
```

Stop with Ctrl+C. `DIGIRIG_ROUTER` and `DIGIRIG_CAPTURE_DEVICE` override the
default SSH destination and ALSA device. This is a receive-only prototype using
SSH; latency and reliability have not been measured, and it does not control PTT
or send audio to the radio.

An experimental Rust QUIC bridge is now in `digibrig-bridge/`; see its README for
the Linux and Windows client setup and limitations. The installed router service
checks that the Digirig's automatic gain control is off at session startup, and
a sound hotplug handler also attempts to turn it off after reconnecting the USB
device. It is currently off, but a USB power cycle may briefly reset the hardware
setting. Disable Windows audio enhancements separately on both virtual audio
endpoints; the client cannot currently verify or change Windows enhancement
settings.

The resulting custom image was installed with configuration preserved. The
router now runs snapshot `r38597-088e490be1` with kernel `6.18.64`; Wi-Fi,
key-based SSH, and hostname were verified after reboot. The pre-upgrade
configuration backup is `/home/kk/digirig-backups/pre-custom-sysupgrade.tar.gz`;
it contains sensitive settings and has owner-only permissions.

LuCI is available from the home subnet at `https://192.168.1.158/`. Its root
password is stored in the owner-only file
`/home/kk/digirig-backups/luci-password.txt`; SSH remains key-only. HTTP is
redirected to HTTPS, which uses the router's self-signed certificate. The
pre-upgrade configuration backup predates this password and web firewall rule.

## Joining the home Wi-Fi

The build includes `wpad-basic-mbedtls` for Wi-Fi client mode, including WPA3
Personal, and LuCI for configuration. In LuCI, use **Network → Wireless →
Scan → Join Network** and enter the access point's credentials. Assign the new
client interface to the WAN firewall zone and use DHCP for its address.

The running router has joined the home AP over 5 GHz using WPA3 Personal. It
received `192.168.1.158` by DHCP, and SSH was verified from the PC with
`ssh root@192.168.1.158` using the PC's `~/.ssh/id_ed25519` key. The address
can change when the DHCP lease changes. Password authentication is disabled;
the WAN firewall permits SSH from the home `192.168.1.0/24` subnet.

The router's wired LAN was moved to `192.168.77.1/24` to avoid the home Wi-Fi
subnet. The host's `rt-ac58u-temporary` Ethernet profile uses
`192.168.77.70/24`. Credentials and the SSH public key were configured on the
running router, not baked into the custom image. Preserve configuration during a
future sysupgrade or be prepared to reconfigure access over serial; `sysupgrade
-n` discards it.
