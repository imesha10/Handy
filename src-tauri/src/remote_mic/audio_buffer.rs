use std::collections::VecDeque;
use std::sync::Mutex;

/// Incoming audio sample rate from the phone (48 kHz mono).
pub const SAMPLE_RATE_48K: usize = 48_000;
/// One 20 ms frame at 48 kHz mono.
pub const FRAME_SAMPLES_48K: usize = 960;
/// Target playout depth (~40 ms at 48 kHz) used when trimming drift.
pub const TARGET_BUFFER_SAMPLES: usize = 1_920;
/// Hard ceiling (80 ms at 48 kHz). Exceeding this drops oldest samples down to
/// `TARGET_BUFFER_SAMPLES` so hardware clock drift never causes latency creep.
pub const MAX_BUFFER_SAMPLES: usize = 3_840;

/// Thread-safe bounded ring buffer holding 48 kHz mono `f32` samples.
pub struct AudioRingBuffer {
    samples: Mutex<VecDeque<f32>>,
}

impl AudioRingBuffer {
    pub fn new() -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(
                MAX_BUFFER_SAMPLES + FRAME_SAMPLES_48K,
            )),
        }
    }

    /// Appends signed 16-bit little-endian PCM bytes (`i16le`) converted to
    /// normalized `f32` samples in `[-1.0, 1.0)`. Drops oldest samples back to
    /// `TARGET_BUFFER_SAMPLES` if the buffer exceeds `MAX_BUFFER_SAMPLES`.
    pub fn push_pcm_i16le(&self, bytes: &[u8]) {
        if bytes.len() < 2 {
            return;
        }
        let mut queue = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        for chunk in bytes.chunks_exact(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            queue.push_back(f32::from(sample) / 32768.0);
        }

        if queue.len() > MAX_BUFFER_SAMPLES {
            let excess = queue.len().saturating_sub(TARGET_BUFFER_SAMPLES);
            queue.drain(..excess);
        }
    }

    /// Pops one 20 ms (`960`-sample) 48 kHz frame into `out`, or fills `out`
    /// with digital silence (`0.0`) when fewer than `960` samples are queued.
    pub fn pop_frame_or_silence(&self, out: &mut [f32; FRAME_SAMPLES_48K]) {
        let mut queue = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if queue.len() < FRAME_SAMPLES_48K {
            out.fill(0.0);
            return;
        }

        for slot in out.iter_mut() {
            *slot = queue.pop_front().unwrap_or(0.0);
        }
    }

    /// Clears all queued audio (for example on mute or disconnect) so stale
    /// syllables are never replayed later.
    pub fn clear(&self) {
        let mut queue = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl Default for AudioRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_i16le_to_f32_and_pops_frame() {
        let buf = AudioRingBuffer::new();
        let mut bytes = Vec::with_capacity(FRAME_SAMPLES_48K * 2);
        for i in 0..FRAME_SAMPLES_48K {
            let sample: i16 = if i % 2 == 0 { 16384 } else { -16384 };
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        buf.push_pcm_i16le(&bytes);

        let mut out = [0.0f32; FRAME_SAMPLES_48K];
        buf.pop_frame_or_silence(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);

        // Next pop with empty buffer yields silence.
        buf.pop_frame_or_silence(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn clock_drift_guard_trims_to_target_depth() {
        let buf = AudioRingBuffer::new();
        // Push 100 ms (4800 samples) -> exceeds 80 ms ceiling (3840).
        let bytes = vec![0u8; 4800 * 2];
        buf.push_pcm_i16le(&bytes);
        assert_eq!(buf.len(), TARGET_BUFFER_SAMPLES);
    }
}
