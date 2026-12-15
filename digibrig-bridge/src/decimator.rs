//! Fixed-ratio, streaming 48 kHz to 12 kHz decimation for the FT8 decoder.
//! The low-pass filter removes frequencies that would alias into the FT8 band.

use std::f64::consts::PI;

const TAPS: usize = 127;
const RATIO: usize = 4;
const CUTOFF_HZ: f64 = 4_800.0;

pub struct Decimator {
    coefficients: [f32; TAPS],
    history: [f32; TAPS],
    position: usize,
    phase: usize,
}

impl Default for Decimator {
    fn default() -> Self {
        let mut coefficients = [0.0; TAPS];
        let center = (TAPS - 1) as f64 / 2.0;
        let cutoff = CUTOFF_HZ / 48_000.0;
        for (i, coefficient) in coefficients.iter_mut().enumerate() {
            let offset = i as f64 - center;
            let ideal = if offset == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * offset).sin() / (PI * offset)
            };
            let phase = 2.0 * PI * i as f64 / (TAPS - 1) as f64;
            let blackman = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
            *coefficient = (ideal * blackman) as f32;
        }
        let sum: f32 = coefficients.iter().sum();
        for coefficient in &mut coefficients {
            *coefficient /= sum;
        }
        Self {
            coefficients,
            history: [0.0; TAPS],
            position: 0,
            phase: 0,
        }
    }
}

impl Decimator {
    pub fn process(&mut self, samples: &[i16], output: &mut Vec<f32>) {
        for &sample in samples {
            self.history[self.position] = sample as f32 / 32768.0;
            self.position = (self.position + 1) % TAPS;
            self.phase = (self.phase + 1) % RATIO;
            if self.phase != 0 {
                continue;
            }
            let mut sum = 0.0;
            let mut index = self.position;
            for &coefficient in &self.coefficients {
                index = (index + TAPS - 1) % TAPS;
                sum += coefficient * self.history[index];
            }
            output.push(sum);
        }
    }
}
