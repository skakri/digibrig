//! Jitter-buffered audio playback, with optional experimental clock recovery.

use crate::{
    FRAME_SAMPLES,
    jitter::{JitterBuffer, JitterStats},
};
#[cfg(feature = "clock-recovery-experiment")]
use crate::{PCM_BYTES, clock_recovery::ClockRecovery};

pub enum Playout {
    Plain(JitterBuffer),
    #[cfg(feature = "clock-recovery-experiment")]
    Corrected(Box<CorrectedPlayout>),
}

impl Playout {
    pub fn new(corrected: bool) -> Self {
        Self::with_capacity(corrected, 0)
    }

    /// See [`JitterBuffer::with_capacity`]; 0 keeps the default.
    pub fn with_capacity(corrected: bool, frames: usize) -> Self {
        let jitter = JitterBuffer::with_capacity(frames);
        #[cfg(feature = "clock-recovery-experiment")]
        if corrected {
            return Self::Corrected(Box::new(CorrectedPlayout { jitter, ..CorrectedPlayout::default() }));
        }
        assert!(!corrected, "clock recovery feature is not enabled");
        Self::Plain(jitter)
    }

    pub fn push(&mut self, sequence: u32, pcm: &[u8]) -> bool {
        match self {
            Self::Plain(jitter) => jitter.push(sequence, pcm),
            #[cfg(feature = "clock-recovery-experiment")]
            Self::Corrected(playout) => playout.push(sequence, pcm),
        }
    }

    /// Produce one 10 ms block; missing audio becomes silence.
    pub fn render(&mut self, output: &mut [i16; FRAME_SAMPLES]) {
        match self {
            Self::Plain(jitter) => {
                if let Some(frame) = jitter.next_frame() {
                    for (sample, bytes) in output.iter_mut().zip(frame.as_chunks::<2>().0) {
                        *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
                    }
                } else {
                    output.fill(0);
                }
            }
            #[cfg(feature = "clock-recovery-experiment")]
            Self::Corrected(playout) => playout.render(output),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Plain(jitter) => jitter.reset(),
            #[cfg(feature = "clock-recovery-experiment")]
            Self::Corrected(playout) => {
                playout.jitter.reset();
                playout.position = FRAME_SAMPLES;
                playout.clock = ClockRecovery::default();
            }
        }
    }

    pub fn stats(&self) -> JitterStats {
        self.jitter().stats()
    }
    pub fn target_frames(&self) -> usize {
        self.jitter().target_frames()
    }
    pub fn buffered_frames(&self) -> usize {
        self.jitter().buffered_frames()
    }
    pub fn correction_ppm(&self) -> i64 {
        match self {
            Self::Plain(_) => 0,
            #[cfg(feature = "clock-recovery-experiment")]
            Self::Corrected(playout) => playout.clock.correction_ppm(),
        }
    }
    fn jitter(&self) -> &JitterBuffer {
        match self {
            Self::Plain(jitter) => jitter,
            #[cfg(feature = "clock-recovery-experiment")]
            Self::Corrected(playout) => &playout.jitter,
        }
    }
}

#[cfg(feature = "clock-recovery-experiment")]
pub struct CorrectedPlayout {
    jitter: JitterBuffer,
    clock: ClockRecovery,
    frame: [u8; PCM_BYTES],
    position: usize,
}

#[cfg(feature = "clock-recovery-experiment")]
impl Default for CorrectedPlayout {
    fn default() -> Self {
        Self {
            jitter: JitterBuffer::default(),
            clock: ClockRecovery::default(),
            frame: [0; PCM_BYTES],
            position: FRAME_SAMPLES,
        }
    }
}

#[cfg(feature = "clock-recovery-experiment")]
impl CorrectedPlayout {
    fn push(&mut self, sequence: u32, pcm: &[u8]) -> bool {
        let old_resyncs = self.jitter.stats().resyncs;
        let accepted = self.jitter.push(sequence, pcm);
        if self.jitter.stats().resyncs != old_resyncs {
            self.position = FRAME_SAMPLES;
            self.clock = ClockRecovery::default();
        }
        accepted
    }

    fn render(&mut self, output: &mut [i16; FRAME_SAMPLES]) {
        let queued =
            self.jitter.buffered_frames() * FRAME_SAMPLES + (FRAME_SAMPLES - self.position);
        let target = self.jitter.target_frames() * FRAME_SAMPLES;
        self.clock.update(queued, target);
        let jitter = &mut self.jitter;
        let frame = &mut self.frame;
        let position = &mut self.position;
        self.clock.render(output, || {
            if *position == FRAME_SAMPLES {
                *frame = jitter.next_frame().unwrap_or([0; PCM_BYTES]);
                *position = 0;
            }
            let i = *position * 2;
            *position += 1;
            i16::from_le_bytes([frame[i], frame[i + 1]])
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{FRAME_SAMPLES, Playout};
    use crate::PCM_BYTES;

    fn frame(value: i16) -> [u8; PCM_BYTES] {
        let mut frame = [0; PCM_BYTES];
        for sample in frame.as_chunks_mut::<2>().0 {
            sample.copy_from_slice(&value.to_le_bytes());
        }
        frame
    }

    #[test]
    fn plain_path_preserves_samples_and_reorders() {
        let mut playout = Playout::new(false);
        for sequence in [10, 12, 11, 13] {
            assert!(playout.push(sequence, &frame(sequence as i16)));
        }
        let mut output = [0; FRAME_SAMPLES];
        for sequence in 10..14 {
            playout.render(&mut output);
            assert!(output.iter().all(|&sample| sample == sequence as i16));
        }
    }

    #[cfg(feature = "clock-recovery-experiment")]
    #[test]
    fn corrected_playout_reorders_inserts_silence_and_resyncs() {
        let mut playout = Playout::new(true);
        for sequence in [10, 12, 11, 13] {
            assert!(playout.push(sequence, &frame(1234)));
        }
        let mut output = [0; FRAME_SAMPLES];
        for _ in 0..4 {
            playout.render(&mut output);
            assert!(output.iter().all(|&sample| sample == 1234));
        }
        playout.render(&mut output);
        // Interpolator lookahead may carry the last old sample across the edge.
        assert!(output[2..].iter().all(|&sample| sample == 0));
        assert_eq!(playout.stats().missing, 1);
        assert!(playout.push(1000, &frame(5678)));
        assert_eq!(playout.stats().resyncs, 1);
        for n in 1001..1006 {
            assert!(playout.push(n, &frame(5678)));
        }
        playout.render(&mut output);
        assert!(output.iter().all(|&sample| sample == 5678));
    }

    #[cfg(feature = "clock-recovery-experiment")]
    #[test]
    fn corrected_jitter_buffer_recovers_from_excess_queue() {
        let mut playout = Playout::new(true);
        let pcm = frame(1234);
        for seq in 0..12 {
            assert!(playout.push(seq, &pcm));
        }
        let mut output = [0; FRAME_SAMPLES];
        for seq in 12..30_012 {
            playout.render(&mut output);
            assert!(output.iter().all(|&sample| sample == 1234));
            assert!(playout.push(seq, &pcm));
        }
        assert!(playout.buffered_frames() <= playout.target_frames() + 3);
        assert_eq!(playout.stats().missing, 0);
        assert_eq!(playout.stats().resyncs, 0);
    }

    #[cfg(feature = "clock-recovery-experiment")]
    #[test]
    fn corrected_playout_recovers_after_a_bursty_network_pause() {
        let mut playout = Playout::new(true);
        let pcm = frame(1200);
        for seq in 0..4 {
            assert!(playout.push(seq, &pcm));
        }
        let mut output = [0; FRAME_SAMPLES];
        let mut delayed = Vec::new();
        for seq in 4..8_004 {
            playout.render(&mut output);
            if (100..115).contains(&seq) {
                delayed.push(seq);
            } else {
                if seq == 115 {
                    for late in delayed.drain(..) {
                        playout.push(late, &pcm);
                    }
                }
                playout.push(seq, &pcm);
            }
        }
        assert!(playout.stats().missing > 0);
        assert!(playout.stats().late > 0);
        assert!(playout.buffered_frames() < 16);
        assert!(output.iter().all(|&sample| sample == 1200));
    }
}
