//! Bounded, adaptive 10 ms packet buffer. Missing audio is replaced by silence.

use crate::{PCM_BYTES, sequence_is_newer};

const CAPACITY: usize = 16;
const MIN_TARGET: usize = 2;
const MAX_TARGET: usize = 12;
const START_TARGET: usize = 4;
const STABLE_FRAMES: u32 = 3_000;
/// Empty ticks after which the stream counts as stopped (the app sends audio only while keyed).
const IDLE_FRAMES: u32 = 30;

#[derive(Debug, Default, Clone, Copy)]
pub struct JitterStats {
    pub received: u64,
    pub rendered: u64,
    pub late: u64,
    pub duplicates: u64,
    pub missing: u64,
    pub rebuffering: u64,
    pub resyncs: u64,
}

pub struct JitterBuffer {
    slots: Vec<Option<(u32, [u8; PCM_BYTES])>>,
    next: Option<u32>,
    buffered: usize,
    target: usize,
    startup: usize,
    primed: bool,
    stable: u32,
    idle: u32,
    stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self {
            slots: vec![None; CAPACITY],
            next: None,
            buffered: 0,
            target: START_TARGET,
            startup: START_TARGET,
            primed: false,
            stable: 0,
            idle: 0,
            stats: JitterStats::default(),
        }
    }
}

impl JitterBuffer {
    /// A buffer that can hold `frames` packets ahead of playback. The default (16) suits live
    /// TX audio; a receiver that may be frozen for a second (a backgrounded Android app) needs
    /// room to catch up without resyncing and dropping the backlog.
    pub fn with_capacity(frames: usize) -> Self {
        Self { slots: vec![None; frames.max(CAPACITY)], ..Self::default() }
    }

    // A reliable sender builds its lead at twice playback speed. Only wait
    // for the larger margin at startup, never after a mid-stream gap.
    pub fn set_startup(&mut self, frames: usize) {
        assert!(frames <= self.slots.len());
        self.startup = frames;
        self.target = frames;
    }

    pub fn push(&mut self, sequence: u32, pcm: &[u8]) -> bool {
        let Ok(frame) = <[u8; PCM_BYTES]>::try_from(pcm) else {
            return false;
        };
        self.stats.received += 1;
        let next = *self.next.get_or_insert(sequence);
        if sequence != next && !sequence_is_newer(sequence, next) {
            self.stats.late += 1;
            return false;
        }
        if sequence.wrapping_sub(next) as usize >= self.slots.len() {
            self.slots.fill(None);
            self.buffered = 0;
            self.next = Some(sequence);
            self.primed = false;
            self.stable = 0;
            self.target = (self.target + 1).min(MAX_TARGET);
            self.stats.resyncs += 1;
        }
        let index = sequence as usize % self.slots.len();
        if self.slots[index].is_some() {
            self.stats.duplicates += 1;
            return false;
        }
        self.slots[index] = Some((sequence, frame));
        self.buffered += 1;
        self.idle = 0;
        true
    }

    /// Return one frame on the playback clock; `None` means output silence.
    pub fn next_frame(&mut self) -> Option<[u8; PCM_BYTES]> {
        let next = self.next?;
        if !self.primed {
            if self.buffered < self.target {
                self.stats.rebuffering += 1;
                // Count every silent wait, not only an empty buffer: a stream can end with a lost
                // frame and fewer than `target` frames after it, which would otherwise never play.
                self.idle += 1;
                if self.idle >= IDLE_FRAMES {
                    self.end_of_stream();
                }
                return None;
            }
            self.primed = true;
            if self.target > MAX_TARGET { self.target = START_TARGET; }
        }
        let index = next as usize % self.slots.len();
        let slot = self.slots[index].take();
        self.next = Some(next.wrapping_add(1));
        if let Some((sequence, frame)) = slot {
            debug_assert_eq!(sequence, next);
            self.buffered -= 1;
            self.stats.rendered += 1;
            self.idle = 0;
            self.stable += 1;
            if self.stable >= STABLE_FRAMES {
                self.target = self.target.saturating_sub(1).max(MIN_TARGET);
                self.stable = 0;
            }
            Some(frame)
        } else {
            self.stats.missing += 1;
            self.idle += 1;
            self.target = (self.target + 1).min(MAX_TARGET);
            self.stable = 0;
            self.primed = false;
            None
        }
    }

    /// The stream stopped rather than stalled: the next push starts a new one at its own sequence.
    /// Each FT8/FT4 transmission is shorter than STABLE_FRAMES, so a target raised by one
    /// transmission's losses or resyncs would never come back down; start every stream afresh.
    /// Drop queued audio: a cancelled transmission must not play into the next one.
    pub fn reset(&mut self) {
        self.end_of_stream();
        self.primed = false;
    }

    fn end_of_stream(&mut self) {
        self.slots.fill(None);
        self.buffered = 0;
        self.next = None;
        self.target = self.startup;
        self.idle = 0;
        self.stable = 0;
    }

    pub fn target_frames(&self) -> usize {
        self.target
    }
    pub fn buffered_frames(&self) -> usize {
        self.buffered
    }
    pub fn stats(&self) -> JitterStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::{IDLE_FRAMES, JitterBuffer, MAX_TARGET, PCM_BYTES, STABLE_FRAMES};

    #[test]
    fn a_leading_sender_rides_out_a_second_long_freeze_without_a_gap() {
        let lead = crate::TX_LEAD_MS / 10;
        let mut jitter = JitterBuffer::with_capacity(crate::TX_LEAD_CAPACITY);
        let total = 1_264_u32; // one FT8 transmission
        let (mut sent, mut played) = (0, Vec::new());
        for tick in 0..total + 100 {
            let frozen = (400..550).contains(&tick); // the sender stalls for 1.5 s
            while !frozen && sent < total && sent < tick + lead {
                assert!(jitter.push(sent, &(sent as u16).to_le_bytes().repeat(PCM_BYTES / 2)));
                sent += 1;
            }
            if let Some(frame) = jitter.next_frame() {
                played.push(u16::from_le_bytes([frame[0], frame[1]]) as u32);
                if played.len() == total as usize {
                    // Checked here: the empty slot after the last frame counts as missing too.
                    assert_eq!((jitter.stats().missing, jitter.stats().resyncs), (0, 0));
                }
            }
        }
        assert_eq!(played, (0..total).collect::<Vec<_>>());
    }

    #[test]
    fn a_leading_sender_rides_out_two_back_to_back_launch_boosts() {
        // One UI restricts background apps for 1.5 s while another app launches; two launches
        // half a second apart took 3 s from a transmission (2026-12-17). The client starts with
        // the staged prefix and builds its lead at twice real time, as FT8YL does.
        let lead = crate::TX_LEAD_MS / 10;
        let mut jitter = JitterBuffer::with_capacity(crate::TX_LEAD_CAPACITY);
        let total = 1_264_u32;
        let (mut sent, mut played) = (0, Vec::new());
        while sent < crate::wire::TX_PREFIX_FRAMES as u32 {
            assert!(jitter.push(sent, &(sent as u16).to_le_bytes().repeat(PCM_BYTES / 2)));
            sent += 1;
        }
        for tick in 0..total + 100 {
            let frozen = (700..850).contains(&tick) || (900..1_050).contains(&tick);
            let mut burst = 0;
            while !frozen && burst < 2 && sent < total && sent < tick + lead {
                assert!(jitter.push(sent, &(sent as u16).to_le_bytes().repeat(PCM_BYTES / 2)));
                sent += 1;
                burst += 1;
            }
            if let Some(frame) = jitter.next_frame() {
                played.push(u16::from_le_bytes([frame[0], frame[1]]) as u32);
                if played.len() == total as usize {
                    assert_eq!((jitter.stats().missing, jitter.stats().resyncs), (0, 0));
                }
            }
        }
        assert_eq!(played, (0..total).collect::<Vec<_>>());
    }

    #[test]
    fn a_launch_boost_as_playback_starts_is_covered_by_the_staged_prefix() {
        // One UI restricted FT8YL for 1.5 s just after GO (2026-12-18), before twice-real-time
        // sending had built any lead: the staged prefix alone must cover it.
        let lead = crate::TX_LEAD_MS / 10;
        let mut jitter = JitterBuffer::with_capacity(crate::TX_LEAD_CAPACITY);
        let total = 1_264_u32;
        let (mut sent, mut played) = (0, Vec::new());
        while sent < crate::wire::TX_PREFIX_FRAMES as u32 {
            assert!(jitter.push(sent, &(sent as u16).to_le_bytes().repeat(PCM_BYTES / 2)));
            sent += 1;
        }
        for tick in 0..total + 100 {
            let frozen = (0..150).contains(&tick);
            let mut burst = 0;
            while !frozen && burst < 2 && sent < total && sent < tick + lead {
                assert!(jitter.push(sent, &(sent as u16).to_le_bytes().repeat(PCM_BYTES / 2)));
                sent += 1;
                burst += 1;
            }
            if let Some(frame) = jitter.next_frame() {
                played.push(u16::from_le_bytes([frame[0], frame[1]]) as u32);
                if played.len() == total as usize {
                    assert_eq!((jitter.stats().missing, jitter.stats().resyncs), (0, 0));
                }
            }
        }
        assert_eq!(played, (0..total).collect::<Vec<_>>());
    }

    #[test]
    fn reset_drops_a_cancelled_transmissions_queue() {
        let mut jitter = JitterBuffer::with_capacity(crate::TX_LEAD_CAPACITY);
        for seq in 0..150 {
            assert!(jitter.push(seq, &[1_u8; PCM_BYTES])); // still queued when TX was cancelled
        }
        assert!(jitter.next_frame().is_some());
        jitter.reset();
        assert_eq!(jitter.buffered_frames(), 0);
        for seq in 150..160 {
            assert!(jitter.push(seq, &[2_u8; PCM_BYTES]));
        }
        let played: Vec<u8> = std::iter::from_fn(|| jitter.next_frame()).map(|f| f[0]).collect();
        assert_eq!(played, [2; 10]);
    }

    #[test]
    fn a_large_buffer_plays_out_a_frozen_receivers_backlog() {
        let mut jitter = JitterBuffer::with_capacity(300);
        let frame = [5_u8; PCM_BYTES];
        for seq in 0..150 {
            assert!(jitter.push(seq, &frame)); // 1.5 s that queued up while the app was frozen
        }
        let played = std::iter::from_fn(|| jitter.next_frame()).count();
        assert_eq!(played, 150);
        assert_eq!(jitter.stats().resyncs, 0);
    }

    #[test]
    fn a_burst_that_resyncs_does_not_raise_the_next_streams_target() {
        let mut jitter = JitterBuffer::default();
        let frame = [5_u8; PCM_BYTES];
        for seq in 0..100 {
            jitter.push(seq, &frame); // a one-second burst after a phone stall
        }
        assert!(jitter.stats().resyncs > 0);
        while jitter.next_frame().is_some() {}
        for _ in 0..IDLE_FRAMES + 1 {
            jitter.next_frame();
        }
        assert_eq!(jitter.target_frames(), 4);
    }

    #[test]
    fn a_stream_ending_with_a_partial_buffer_still_resets() {
        let mut jitter = JitterBuffer::default();
        let frame = [5_u8; PCM_BYTES];
        for seq in 0..10 {
            assert!(jitter.push(seq, &frame));
        }
        assert!(jitter.push(11, &frame)); // frame 10 lost, then the stream ends
        for _ in 0..10 {
            assert!(jitter.next_frame().is_some());
        }
        for _ in 0..IDLE_FRAMES + 1 {
            assert_eq!(jitter.next_frame(), None);
        }
        assert_eq!(jitter.target_frames(), 4);
        assert!(jitter.push(500, &frame));
        assert_eq!(jitter.stats().resyncs, 0);
    }

    #[test]
    fn a_stopped_stream_restarts_without_growing_the_target() {
        let mut jitter = JitterBuffer::default();
        let frame = [5_u8; PCM_BYTES];
        let mut seq = 0;
        for _ in 0..3 {
            for _ in 0..10 {
                assert!(jitter.push(seq, &frame));
                seq += 1;
            }
            while jitter.next_frame().is_some() {}
            for _ in 0..IDLE_FRAMES {
                assert_eq!(jitter.next_frame(), None);
            }
            assert_eq!(jitter.target_frames(), 4);
        }
        assert_eq!(jitter.stats().late, 0);
    }

    #[test]
    fn buffers_reorders_and_inserts_silence_for_a_gap() {
        let mut jitter = JitterBuffer::default();
        let frame = [7_u8; PCM_BYTES];
        for n in [10, 12, 11] {
            assert!(jitter.push(n, &frame));
        }
        assert_eq!(jitter.next_frame(), None);
        assert!(jitter.push(13, &frame));
        for _ in 10..14 {
            assert_eq!(jitter.next_frame(), Some(frame));
        }
        assert_eq!(jitter.next_frame(), None);
        assert_eq!(jitter.target_frames(), 5);
        assert_eq!(jitter.stats().missing, 1);
        assert!(!jitter.push(14, &frame));
        assert_eq!(jitter.stats().late, 1);
    }

    #[test]
    fn wraps_sequence_and_rejects_duplicates() {
        let mut jitter = JitterBuffer::default();
        let frame = [3_u8; PCM_BYTES];
        for n in [u32::MAX - 1, u32::MAX, 0, 1] {
            assert!(jitter.push(n, &frame));
        }
        assert!(!jitter.push(0, &frame));
        for _ in 0..4 {
            assert_eq!(jitter.next_frame(), Some(frame));
        }
        assert_eq!(jitter.stats().duplicates, 1);
    }

    #[test]
    fn bounds_future_packets_and_decays_target_after_stability() {
        let mut jitter = JitterBuffer::default();
        let frame = [0_u8; PCM_BYTES];
        assert!(jitter.push(1, &frame));
        assert!(jitter.push(1_000, &frame));
        assert_eq!(jitter.stats().resyncs, 1);
        for seq in 1_001..1_005 {
            jitter.push(seq, &frame);
        }
        for seq in 1_005..(1_005 + STABLE_FRAMES) {
            assert!(jitter.next_frame().is_some());
            assert!(jitter.push(seq, &frame));
        }
        assert_eq!(jitter.target_frames(), 4);
        assert!(jitter.target_frames() <= MAX_TARGET);
    }

    #[test]
    fn reliable_startup_is_restored_after_release() {
        let mut buffer = JitterBuffer::with_capacity(264);
        buffer.set_startup(24);
        for _ in 0..2 {
            for i in 0..23 {
                buffer.push(i, &[7; PCM_BYTES]);
                assert!(buffer.next_frame().is_none());
            }
            buffer.push(23, &[7; PCM_BYTES]);
            assert_eq!(buffer.next_frame(), Some([7; PCM_BYTES]));
            buffer.reset();
        }
    }
}
