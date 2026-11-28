#!/usr/bin/env bash
# Install the experimental router service; existing credentials are never overwritten.
set -euo pipefail
umask 077

project=$(cd "$(dirname "$0")/.." && pwd)
router=${DIGIRIG_ROUTER:-root@192.168.1.158}
allowed=${DIGIRIG_ALLOWED_SUBNET:-192.168.1.0/24}
config_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/digirig
binary="$project/target/armv7-unknown-linux-musleabihf/release/digibrig-router"
[[ "$allowed" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}/[0-9]{1,2}$ ]] || { echo 'Invalid DIGIRIG_ALLOWED_SUBNET' >&2; exit 1; }
[[ -x "$binary" ]] || { echo 'Build the router binary first with scripts/build-router.sh' >&2; exit 1; }
[[ ! -e "$config_dir" ]] || { echo "Refusing to overwrite $config_dir" >&2; exit 1; }
ssh -o BatchMode=yes "$router" 'test ! -e /etc/digirig/token' || { echo 'Router credentials already exist or SSH failed' >&2; exit 1; }

temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout "$temporary/key.pem" -out "$temporary/cert.pem" -subj /CN=digibrig \
    -addext 'subjectAltName=DNS:digibrig' -addext 'basicConstraints=critical,CA:FALSE' \
    -addext 'keyUsage=critical,digitalSignature' -addext 'extendedKeyUsage=serverAuth' \
    -days 825 >/dev/null 2>&1
openssl rand -hex 32 > "$temporary/token"
mkdir -p "$config_dir"
cp "$temporary/cert.pem" "$config_dir/cert.pem"
cp "$temporary/token" "$config_dir/token"
chmod 600 "$config_dir/cert.pem" "$config_dir/token"

ssh -o BatchMode=yes "$router" 'umask 077; mkdir -p /etc/digirig'
tar -C "$temporary" -cf - cert.pem key.pem token | ssh -o BatchMode=yes "$router" 'tar -C /etc/digirig -xf -'
ssh -o BatchMode=yes "$router" 'cat > /usr/sbin/digibrig-router && chmod 755 /usr/sbin/digibrig-router' < "$binary"
ssh -o BatchMode=yes "$router" 'cat > /etc/init.d/digibrig-bridge && chmod 755 /etc/init.d/digibrig-bridge' < "$project/openwrt/digibrig-bridge.init"
ssh -o BatchMode=yes "$router" 'mkdir -p /etc/hotplug.d/sound; cat > /etc/hotplug.d/sound/90-digirig-agc && chmod 755 /etc/hotplug.d/sound/90-digirig-agc' < "$project/openwrt/90-digirig-agc"

ssh -o BatchMode=yes "$router" sh -s -- "$allowed" <<'EOF'
set -e
allowed=$1
uci set firewall.digirig_quic=rule
uci set firewall.digirig_quic.name='Digirig QUIC from home network'
uci set firewall.digirig_quic.src=wan
uci set firewall.digirig_quic.src_ip="$allowed"
uci set firewall.digirig_quic.proto=udp
uci set firewall.digirig_quic.dest_port=7443
uci set firewall.digirig_quic.target=ACCEPT
uci set firewall.digibrig_mdns=rule
uci set firewall.digibrig_mdns.name='Digibrig mDNS from home network'
uci set firewall.digibrig_mdns.src=wan
uci set firewall.digibrig_mdns.src_ip="$allowed"
uci set firewall.digibrig_mdns.dest_ip='224.0.0.251'
uci set firewall.digibrig_mdns.family='ipv4'
uci set firewall.digibrig_mdns.proto=udp
uci set firewall.digibrig_mdns.dest_port='5353'
uci set firewall.digibrig_mdns.target=ACCEPT
uci commit firewall
for path in /etc/digirig/ /etc/init.d/digibrig-bridge /etc/hotplug.d/sound/90-digirig-agc /usr/sbin/digibrig-router; do
    grep -qxF "$path" /etc/sysupgrade.conf || echo "$path" >> /etc/sysupgrade.conf
done
/etc/init.d/firewall reload
/etc/init.d/digibrig-bridge enable
/etc/init.d/digibrig-bridge start
EOF
printf 'Installed. Client certificate and token: %s\n' "$config_dir"
printf 'RTS/DTR keying is disabled by default; the service remains experimental.\n'
