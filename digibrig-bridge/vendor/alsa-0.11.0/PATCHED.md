# alsa 0.11.0, patched

The crates.io release of `alsa` 0.11.0 with one change: `Status::get_htstamp`,
`get_trigger_htstamp` and `get_audio_htstamp` zero-initialise their `timespec` instead of
building it with a struct literal, as `alsa` 0.12 does.

On 32-bit ARM, OpenWrt's musl 1.2 has a 64-bit `time_t`, and so does its libasound. The router
build tells the `libc` crate (`--cfg libc_unstable_musl_v1_2`), whose 64-bit `timespec` has
private padding and cannot be built with a literal. Without that cfg, libasound writes 16-byte
timestamps into 8-byte Rust ones and the router crashes when it opens the sound card.

Remove this copy and the `[patch.crates-io]` entry once `cpal` depends on `alsa` 0.12 or later.
