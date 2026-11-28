#!/usr/bin/env bash
set -euo pipefail

project=$(cd "$(dirname "$0")/.." && pwd)
openwrt=$(cd "$project/.." && pwd)
shopt -s nullglob
compilers=("$openwrt"/staging_dir/toolchain-arm_cortex-a7+neon-vfpv4_*/bin/arm-openwrt-linux-muslgnueabi-gcc)
if (( ${#compilers[@]} != 1 )); then
    echo 'Expected one built OpenWrt ARM toolchain; build the router image first.' >&2
    exit 1
fi
compiler=${compilers[0]}
toolchain_dir=${compiler%/*}
export STAGING_DIR="$openwrt/staging_dir"
export CC_armv7_unknown_linux_musleabihf="$compiler"
export AR_armv7_unknown_linux_musleabihf="$toolchain_dir/arm-openwrt-linux-muslgnueabi-ar"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="$compiler"
cd "$project"
cargo build --locked --release --target armv7-unknown-linux-musleabihf --bin digibrig-router "$@"
