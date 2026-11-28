//! Experimental sample-rate correction, disabled unless explicitly requested.
//!
//! Linear interpolation changes samples and slightly shifts frequency while the
//! rate is adjusted. Radio-mode decoding and CPU cost must be tested before use.

const SCALE: i64 = 1_000_000;
// At the 1,000 ppm limit, a 1,500 Hz tone shifts by up to 1.5 Hz;
// the shift scales with both the input frequency and the applied correction.
const MAX_PPM: i64 = 1_000;
const DEAD_BAND_SAMPLES: i64 = 480;
const PPM_PER_FRAME: i64 = 125;

/// A bounded proportional queue controller and streaming linear interpolator.
///
/// The caller must provide a continuous stream, including any silence inserted
/// for missing network frames, and account for its own one-sample lookahead.
#[derive(Default)]
pub struct ClockRecovery {
    phase: i64,
    left: Option<i16>,
    right: Option<i16>,
    correction_ppm: i64,
}

impl ClockRecovery {
    /// Update at a fixed cadence, using queue size and target in audio samples.
    pub fn update(&mut self, queued: usize, target: usize) {
        let error = queued as i64 - target as i64;
        let magnitude = (error.abs() - DEAD_BAND_SAMPLES).max(0);
        self.correction_ppm =
            (error.signum() * magnitude * PPM_PER_FRAME / 480).clamp(-MAX_PPM, MAX_PPM);
    }

    pub fn correction_ppm(&self) -> i64 {
        self.correction_ppm
    }

    /// Render samples without dropping a complete packet or changing length.
    pub fn render(&mut self, output: &mut [i16], mut input: impl FnMut() -> i16) {
        if self.left.is_none() {
            self.left = Some(input());
            self.right = Some(input());
        }
        for sample in output {
            let left = i64::from(self.left.unwrap());
            let right = i64::from(self.right.unwrap());
            let value = left * (SCALE - self.phase) + right * self.phase;
            *sample = (value / SCALE) as i16;
            self.phase += SCALE + self.correction_ppm;
            while self.phase >= SCALE {
                self.phase -= SCALE;
                self.left = self.right;
                self.right = Some(input());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ClockRecovery, MAX_PPM};
    use std::collections::VecDeque;

    #[test]
    fn zero_correction_preserves_samples_across_chunks() {
        let original: Vec<i16> = (0..3_000).map(|n| (n * 19 - 20_000) as i16).collect();
        let mut source = original.iter().copied();
        let mut recovery = ClockRecovery::default();
        recovery.update(1_920, 1_920);
        let mut output = [0; 2_400];
        for chunk in output.chunks_mut(137) {
            recovery.render(chunk, || source.next().unwrap());
        }
        assert_eq!(&output, &original[..output.len()]);
    }

    #[test]
    fn excess_queue_drains_gradually_without_packet_drops() {
        let mut recovery = ClockRecovery::default();
        let mut queue = VecDeque::from(vec![1234_i16; 6_240]);
        let target = 1_920;
        let mut output = [0; 480];
        for _ in 0..20_000 {
            queue.extend([1234; 480]);
            recovery.update(queue.len(), target);
            assert!(recovery.correction_ppm().abs() <= MAX_PPM);
            recovery.render(&mut output, || queue.pop_front().unwrap());
            assert!(output.iter().all(|&sample| sample == 1234));
        }
        assert!(queue.len() < target + 1_500, "queue: {}", queue.len());
        assert!(queue.len() >= target, "queue: {}", queue.len());
    }

    #[test]
    fn correction_follows_queue_error_in_both_directions() {
        let mut recovery = ClockRecovery::default();
        recovery.update(8_000, 2_000);
        assert_eq!(recovery.correction_ppm(), MAX_PPM);
        recovery.update(0, 2_000);
        assert!(recovery.correction_ppm() < 0);
        recovery.update(2_100, 2_000);
        assert_eq!(recovery.correction_ppm(), 0);
    }

    #[test]
    fn tracks_a_slower_input_clock_without_running_out() {
        let mut recovery = ClockRecovery::default();
        let mut queue = VecDeque::from(vec![456_i16; 1_920]);
        let mut output = [0; 480];
        // One missing sample per ten frames is about 208 ppm of clock skew.
        for frame in 0..30_000 {
            queue.extend(std::iter::repeat_n(
                456,
                if frame % 10 == 0 { 479 } else { 480 },
            ));
            recovery.update(queue.len(), 1_920);
            recovery.render(&mut output, || queue.pop_front().expect("queue underflow"));
            assert!(output.iter().all(|&sample| sample == 456));
        }
        assert!(
            queue.len() > 200 && queue.len() < 2_400,
            "queue: {}",
            queue.len()
        );
        assert!(recovery.correction_ppm() < 0);
    }

    #[test]
    fn tracks_a_faster_input_clock_without_unbounded_growth() {
        let mut recovery = ClockRecovery::default();
        let mut queue = VecDeque::from(vec![456_i16; 1_920]);
        let mut output = [0; 480];
        for frame in 0..30_000 {
            queue.extend(std::iter::repeat_n(
                456,
                if frame % 10 == 0 { 481 } else { 480 },
            ));
            recovery.update(queue.len(), 1_920);
            recovery.render(&mut output, || queue.pop_front().expect("queue underflow"));
            assert!(output.iter().all(|&sample| sample == 456));
        }
        assert!(queue.len() < 4_000, "queue: {}", queue.len());
        assert!(recovery.correction_ppm() > 0);
    }

    #[test]
    fn correction_preserves_a_tone_with_small_interpolation_error() {
        let mut recovery = ClockRecovery::default();
        recovery.update(10_000, 0);
        let mut index = 0_u64;
        let mut output = [0; 48_000];
        let omega = 2.0 * std::f64::consts::PI * 1_500.0 / 48_000.0;
        recovery.render(&mut output, || {
            let value = ((index as f64 * omega).sin() * 20_000.0) as i16;
            index += 1;
            value
        });
        let mse = output
            .iter()
            .enumerate()
            .map(|(n, &sample)| {
                let expected = (n as f64 * 1.001 * omega).sin() * 20_000.0;
                (f64::from(sample) - expected).powi(2)
            })
            .sum::<f64>()
            / output.len() as f64;
        assert!(mse.sqrt() < 80.0, "rms interpolation error: {}", mse.sqrt());
    }
}
