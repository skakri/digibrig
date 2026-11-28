//! Offline 10 ms lossless block-codec experiment; does not transmit or key a radio.

use std::{fs, time::Instant};

use anyhow::{Context, Result, bail};
use digirig_bridge::PCM_BYTES;
use lz4_flex::block;

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("provide a 48 kHz mono s16le raw capture")?;
    let capture = fs::read(path)?;
    if capture.len() < PCM_BYTES {
        bail!("capture is shorter than one 10 ms frame");
    }
    let silence = vec![0_u8; PCM_BYTES * 500];
    let mut noise = vec![0_u8; PCM_BYTES * 500];
    let mut state = 0x1234_5678_u32;
    for byte in &mut noise {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
    let mut tone = Vec::with_capacity(PCM_BYTES * 500);
    for index in 0..(480 * 500) {
        let sample =
            ((index as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin() * 16000.0) as i16;
        tone.extend_from_slice(&sample.to_le_bytes());
    }
    for (label, data) in [
        ("capture", capture.as_slice()),
        ("silence", silence.as_slice()),
        ("tone", tone.as_slice()),
        ("noise", noise.as_slice()),
    ] {
        measure(label, data)?;
    }
    Ok(())
}

fn measure(label: &str, data: &[u8]) -> Result<()> {
    let mut encoded = [0_u8; block::get_maximum_output_size(PCM_BYTES)];
    let mut decoded = [0_u8; PCM_BYTES];
    let mut durations = Vec::new();
    let mut stored = 0_usize;
    let mut compressed_frames = 0_usize;
    for frame in data.as_chunks::<PCM_BYTES>().0 {
        let start = Instant::now();
        let count = block::compress_into(frame, &mut encoded)?;
        durations.push(start.elapsed().as_nanos());
        if count < frame.len() {
            let decoded_len = block::decompress_into(&encoded[..count], &mut decoded)?;
            if decoded_len != frame.len() || decoded != *frame {
                bail!("lossless round-trip failed");
            }
            stored += count;
            compressed_frames += 1;
        } else {
            stored += frame.len();
        }
    }
    durations.sort_unstable();
    let frames = durations.len();
    let p99_us = durations[(frames - 1) * 99 / 100] as f64 / 1000.0;
    let mean_us = durations.iter().sum::<u128>() as f64 / frames as f64 / 1000.0;
    println!(
        "{label}: frames={frames} payload_ratio={:.3} compressed_frames={compressed_frames} encode_mean_us={mean_us:.1} encode_p99_us={p99_us:.1}",
        stored as f64 / (frames * PCM_BYTES) as f64
    );
    Ok(())
}
