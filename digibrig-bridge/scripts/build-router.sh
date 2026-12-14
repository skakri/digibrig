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
# cpal's ALSA backend links the image's libasound through pkg-config.
target_dirs=("$openwrt"/staging_dir/target-arm_cortex-a7+neon-vfpv4_*)
(( ${#target_dirs[@]} == 1 )) || { echo 'Expected one OpenWrt ARM target staging directory.' >&2; exit 1; }
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR="${target_dirs[0]}"
export PKG_CONFIG_LIBDIR="${target_dirs[0]}/usr/lib/pkgconfig"
# libasound is a shared library on the router, so link its shared musl too; a static C runtime
# would leave the binary with a loader path the router does not have. OpenWrt's musl 1.2 has a
# 64-bit time_t on 32-bit ARM, as its libasound expects; the libc crate needs telling, or ALSA
# writes 16-byte timestamps into 8-byte Rust ones.
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-feature=-crt-static --cfg libc_unstable_musl_v1_2"
cd "$project"
(( $# )) || set -- --features cpal --bin digibrig-router
cargo build --locked --release --target armv7-unknown-linux-musleabihf "$@"
