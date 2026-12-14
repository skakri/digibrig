"""Generate a receiver-specific display profile from radio-off 96 kHz S24_3LE stereo."""
import argparse
from pathlib import Path
import numpy as np


def profile(data, n):
    blocks = data[:len(data) // n * n].reshape(-1, n)
    window = np.hanning(n + 1)[:-1]
    fft = np.fft.fft((blocks - blocks.mean(axis=1, keepdims=True)) * window)
    levels = 20 * np.log10(np.maximum(np.abs(np.fft.fftshift(fft, axes=1)) * 2 / n, 1e-12))
    hz = np.abs(np.fft.fftshift(np.fft.fftfreq(n, 1/96000)))
    # Require a reproducible excess in both halves. Smooth the broadband
    # floor separately so isolated FFT fluctuations do not become stripes.
    def excess(part):
        median = np.median(part, axis=0)
        base = np.percentile(median[hz < 40000], 25)
        smooth = np.median(np.lib.stride_tricks.sliding_window_view(
            np.pad(median, 8, mode='edge'), 17), axis=1)
        return np.where(median > smooth + 5, median, smooth) - base
    first, second = np.array_split(levels, 2)
    stable = np.minimum(excess(first), excess(second))
    correction = np.where((stable >= 3) & (hz < 40000), stable - 1, 0)
    return np.clip(np.rint(2 * correction), 0, 80).astype('u1').tobytes()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recording", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    pcm = np.fromfile(args.recording, dtype='u1').reshape(-1, 2, 3).astype('i4')
    samples = ((pcm[:, :, 0] << 8) | (pcm[:, :, 1] << 16) | (pcm[:, :, 2] << 24)) / 2**31
    if len(samples) < 960000 or np.max(np.abs(samples)) >= .999 or np.min(samples.std(axis=0)) < 1e-7:
        parser.error("need at least ten seconds of unclipped stereo noise")
    z = samples[19200:, 0] - 1j * samples[19200:, 1]
    args.output.write_bytes(b'IQN1' + profile(z, 8192) + profile(z, 16384))


if __name__ == '__main__':
    main()
